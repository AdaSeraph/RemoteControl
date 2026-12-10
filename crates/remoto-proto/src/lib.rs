use std::time::Duration;

use anyhow::{Result, anyhow};
use argon2::{Algorithm, Argon2, Params, Version};
use bincode::Options;
use chacha20poly1305::aead::{Aead, AeadInPlace, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use game_audio::AudioPacket;
use game_input::InputEvent;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use video_zerocopy::{CursorKind, EncoderBackendInfo, EncoderConfig, VideoCodec};
use x25519_dalek::{PublicKey, StaticSecret};

pub const PROTOCOL_MAGIC: &[u8; 8] = b"RMCTRL03";
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024; // 32 MB hard cap per encrypted frame
pub const MAX_WELCOME_BYTES: usize = 1024 * 1024; // 1 MB hard cap for SessionWelcome
pub const MAX_HELLO_BYTES: usize = 64 * 1024; // 64 KB hard cap for ClientHelloConfig
pub const FILE_CHUNK_BYTES: usize = 256 * 1024; // 256 KB per file chunk to avoid HoL blocking
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

fn bincode_codec(limit: u64) -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .reject_trailing_bytes()
        .with_limit(limit)
}

/// Sent encrypted by the client right after mutual authentication, BEFORE the host allocates
/// the video encoder — eliminates the opening 50Mbps burst on relay links!
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientHelloConfig {
    pub is_relay: bool,
    pub max_bitrate_bps: u32,
    pub max_fps: u32,
    pub device_code: u32,
}

impl Default for ClientHelloConfig {
    fn default() -> Self {
        Self {
            is_relay: false,
            max_bitrate_bps: 50_000_000,
            max_fps: 120,
            device_code: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WireMessage {
    VideoFrame {
        pts_us: u64,
        is_keyframe: bool,
        encode_time_us: u64,
        width: u32,
        height: u32,
        codec: VideoCodec,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    AudioFrame(AudioPacket),
    Input(InputEvent),
    ClipboardText(String),
    FileTransfer {
        filename: String,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    FileChunk {
        transfer_id: u64,
        filename: String,
        offset: u64,
        total_size: u64,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    UpdateQuality(EncoderConfig),
    /// Zero-hitch online bitrate/FPS hot update for ABR (no pipeline teardown)
    /// `pause_ms > 0` instructs host to briefly pause video emission to flush relay queue immediately.
    UpdateBitrate {
        bitrate_bps: u32,
        fps: u32,
        pause_ms: u16,
    },
    /// Host -> Client confirmation for completed or rejected file transfer
    FileTransferAck {
        transfer_id: u64,
        ok: bool,
        message: String,
    },
    /// Host -> Client cursor shape update for 0ms local hardware cursor separation
    CursorShape(CursorKind),
    /// Client -> Host toggle whether host composites cursor into video (true only in FPS locked mode)
    SetCursorOverlay(bool),
    /// Host -> Client lightweight signal that desktop is static (so HUD displays "静态省流" instead of fake low FPS)
    StaticKeepalive,
    SwitchDisplay(u32),
    ToggleSuperScreen(bool),
    RequestKeyframe,
    TogglePrivacyScreen(bool),
    Ping(u64),
    Pong(u64),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteDisplayInfo {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub is_primary: bool,
    pub is_virtual: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionWelcome {
    pub host_name: String,
    pub encoder_info: EncoderBackendInfo,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: VideoCodec,
    pub displays: Vec<RemoteDisplayInfo>,
    pub active_display: u32,
}

/// Derive a forward-secret, memory-hard session key combining:
/// 1. Ephemeral X25519 ECDH shared secret (Perfect Forward Secrecy)
/// 2. Argon2id password key derived with per-session nonces (offline brute-force resistance)
/// 3. Full handshake transcript binding (client/host nonces & ephemeral public keys)
fn derive_session_key(
    password: &str,
    shared_secret: &[u8; 32],
    client_pub: &[u8; 32],
    host_pub: &[u8; 32],
    client_nonce: &[u8; 16],
    host_nonce: &[u8; 16],
) -> Result<[u8; 32]> {
    let mut salt_hasher = Sha256::new();
    salt_hasher.update(b"RemotoControl-Argon2Salt-v2:");
    salt_hasher.update(client_nonce);
    salt_hasher.update(host_nonce);
    let salt_full: [u8; 32] = salt_hasher.finalize().into();

    // OWASP interactive parameters: 19 MiB memory, 2 iterations, 1 lane (~30-60ms on desktop CPU)
    let params = Params::new(19 * 1024, 2, 1, Some(32))
        .map_err(|e| anyhow!("Argon2 params error: {e}"))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut pw_key = [0u8; 32];
    argon2
        .hash_password_into(password.as_bytes(), &salt_full[..16], &mut pw_key)
        .map_err(|e| anyhow!("Argon2 KDF failed: {e}"))?;

    let mut hasher = Sha256::new();
    hasher.update(b"RemotoControl-E2E-SessionKey-v2:");
    hasher.update(shared_secret);
    hasher.update(pw_key);
    hasher.update(client_pub);
    hasher.update(host_pub);
    hasher.update(client_nonce);
    hasher.update(host_nonce);
    Ok(hasher.finalize().into())
}

fn compute_auth_tag(
    key: &[u8; 32],
    role_label: &[u8],
    client_pub: &[u8; 32],
    host_pub: &[u8; 32],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(key);
    hasher.update(role_label);
    hasher.update(client_pub);
    hasher.update(host_pub);
    hasher.finalize().into()
}

fn make_nonce(direction: u8, counter: u64) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[0] = direction;
    n[4..12].copy_from_slice(&counter.to_le_bytes());
    n
}

pub struct EncryptedReader {
    reader: OwnedReadHalf,
    cipher: ChaCha20Poly1305,
    recv_dir: u8,
    counter: u64,
    /// Reusable buffer for in-place AEAD decryption (avoids per-frame heap allocation)
    work_buf: Vec<u8>,
}

pub struct EncryptedWriter {
    writer: OwnedWriteHalf,
    cipher: ChaCha20Poly1305,
    send_dir: u8,
    counter: u64,
    /// Reusable buffer for bincode serialization + in-place AEAD encryption
    work_buf: Vec<u8>,
}

impl EncryptedReader {
    pub async fn recv(&mut self) -> Result<WireMessage> {
        let mut len_buf = [0u8; 4];
        self.reader.read_exact(&mut len_buf).await?;
        let len = u32::from_le_bytes(len_buf) as usize;
        if len < 16 || len > MAX_FRAME_BYTES {
            return Err(anyhow!("Invalid encrypted frame length: {len}"));
        }

        // Shrink occasionally if a huge file chunk grew the buffer past 4MB
        if self.work_buf.capacity() > 4 * 1024 * 1024 && len < 256 * 1024 {
            self.work_buf = Vec::with_capacity(256 * 1024);
        }
        self.work_buf.resize(len, 0);
        self.reader.read_exact(&mut self.work_buf).await?;

        let nonce_bytes = make_nonce(self.recv_dir, self.counter);
        self.counter = self
            .counter
            .checked_add(1)
            .ok_or_else(|| anyhow!("Receive nonce counter overflow"))?;
        self.cipher
            .decrypt_in_place(Nonce::from_slice(&nonce_bytes), b"", &mut self.work_buf)
            .map_err(|_| anyhow!("AEAD decryption failed (invalid key or corrupted frame)"))?;

        let msg: WireMessage = bincode_codec(MAX_FRAME_BYTES as u64).deserialize(&self.work_buf)?;
        Ok(msg)
    }
}

impl EncryptedWriter {
    pub async fn send(&mut self, msg: &WireMessage) -> Result<()> {
        if self.work_buf.capacity() > 4 * 1024 * 1024 {
            self.work_buf = Vec::with_capacity(256 * 1024);
        }
        self.work_buf.clear();
        // Reserve 4 bytes at the front for length prefix so we write in a single syscall!
        self.work_buf.extend_from_slice(&[0u8; 4]);
        bincode_codec(MAX_FRAME_BYTES as u64).serialize_into(&mut self.work_buf, msg)?;

        let plain_len = self.work_buf.len() - 4;
        if plain_len + 16 > MAX_FRAME_BYTES {
            return Err(anyhow!(
                "Outbound frame too large ({} bytes > {} max)",
                plain_len + 16,
                MAX_FRAME_BYTES
            ));
        }

        let nonce_bytes = make_nonce(self.send_dir, self.counter);
        self.counter = self
            .counter
            .checked_add(1)
            .ok_or_else(|| anyhow!("Send nonce counter overflow"))?;

        let tag = self
            .cipher
            .encrypt_in_place_detached(
                Nonce::from_slice(&nonce_bytes),
                b"",
                &mut self.work_buf[4..],
            )
            .map_err(|_| anyhow!("AEAD encryption failed"))?;
        self.work_buf.extend_from_slice(tag.as_slice());

        let ct_len = (self.work_buf.len() - 4) as u32;
        self.work_buf[0..4].copy_from_slice(&ct_len.to_le_bytes());
        self.writer.write_all(&self.work_buf).await?;
        Ok(())
    }
}

/// An authenticated host-side TCP stream that has completed X25519 + Argon2id mutual
/// authentication and received `ClientHelloConfig`, before allocating GPU/capture resources.
pub struct AuthenticatedHostStream {
    stream: TcpStream,
    key: [u8; 32],
    pub client_hello: ClientHelloConfig,
}

impl AuthenticatedHostStream {
    pub fn stream_ref(&self) -> &TcpStream {
        &self.stream
    }

    /// Encrypt and transmit `SessionWelcome`, returning the encrypted reader/writer pair.
    pub async fn finish_with_welcome(
        mut self,
        welcome: &SessionWelcome,
    ) -> Result<(EncryptedReader, EncryptedWriter)> {
        let cipher = ChaCha20Poly1305::new_from_slice(&self.key)
            .map_err(|_| anyhow!("Invalid ChaCha20 key length"))?;
        let welcome_plain = bincode_codec(MAX_WELCOME_BYTES as u64).serialize(welcome)?;
        if welcome_plain.len() + 16 > MAX_WELCOME_BYTES {
            return Err(anyhow!("SessionWelcome exceeds maximum size"));
        }
        let welcome_ct = cipher
            .encrypt(
                Nonce::from_slice(&make_nonce(0xFE, 0)),
                welcome_plain.as_ref(),
            )
            .map_err(|_| anyhow!("Welcome encrypt failed"))?;

        tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            self.stream
                .write_all(&(welcome_ct.len() as u32).to_le_bytes())
                .await?;
            self.stream.write_all(&welcome_ct).await?;
            Ok::<(), anyhow::Error>(())
        })
        .await
        .map_err(|_| anyhow!("Timed out sending SessionWelcome"))??;

        let reader_cipher = ChaCha20Poly1305::new_from_slice(&self.key)
            .map_err(|_| anyhow!("Invalid ChaCha20 key length"))?;
        let (r, w) = self.stream.into_split();
        Ok((
            EncryptedReader {
                reader: r,
                cipher: reader_cipher,
                recv_dir: 1, // client -> host
                counter: 0,
                work_buf: Vec::with_capacity(64 * 1024),
            },
            EncryptedWriter {
                writer: w,
                cipher,
                send_dir: 2, // host -> client
                counter: 0,
                work_buf: Vec::with_capacity(128 * 1024),
            },
        ))
    }
}

/// Phase 1 of host handshake: strictly timeout-bounded X25519 + Argon2id authentication +
/// encrypted `ClientHelloConfig`. Performs ZERO GPU/NVENC initialization so unauthenticated
/// clients cannot DoS the host and relay links start at conservative bitrate from frame 0.
pub async fn authenticate_as_host(
    mut stream: TcpStream,
    expected_password: &str,
) -> Result<AuthenticatedHostStream> {
    let _ = stream.set_nodelay(true);
    let expected_pw = expected_password.to_string();

    tokio::time::timeout(HANDSHAKE_TIMEOUT, async move {
        let mut magic = [0u8; 8];
        stream.read_exact(&mut magic).await?;
        if &magic != PROTOCOL_MAGIC {
            return Err(anyhow!("Invalid protocol magic (client/host version mismatch)"));
        }

        let mut client_nonce = [0u8; 16];
        stream.read_exact(&mut client_nonce).await?;

        let mut client_pub_bytes = [0u8; 32];
        stream.read_exact(&mut client_pub_bytes).await?;

        let mut host_nonce = [0u8; 16];
        let mut host_secret_bytes = [0u8; 32];
        {
            let mut rng = rand::thread_rng();
            rng.fill_bytes(&mut host_nonce);
            rng.fill_bytes(&mut host_secret_bytes);
        }
        let host_secret = StaticSecret::from(host_secret_bytes);
        let host_pub = PublicKey::from(&host_secret);
        let host_pub_bytes = *host_pub.as_bytes();

        stream.write_all(&host_nonce).await?;
        stream.write_all(&host_pub_bytes).await?;

        let shared_secret = host_secret
            .diffie_hellman(&PublicKey::from(client_pub_bytes))
            .to_bytes();

        // Offload Argon2id CPU work to blocking pool so async runtime never stalls.
        let key = tokio::task::spawn_blocking(move || {
            derive_session_key(
                &expected_pw,
                &shared_secret,
                &client_pub_bytes,
                &host_pub_bytes,
                &client_nonce,
                &host_nonce,
            )
        })
        .await
        .map_err(|e| anyhow!("KDF task join error: {e}"))??;

        let expected_client_tag =
            compute_auth_tag(&key, b"client-auth-v2", &client_pub_bytes, &host_pub_bytes);

        let mut received_tag = [0u8; 32];
        stream.read_exact(&mut received_tag).await?;
        if !bool::from(received_tag.ct_eq(&expected_client_tag)) {
            let _ = stream.write_all(&[0u8]).await;
            return Err(anyhow!("Authentication failed: wrong password"));
        }

        let host_tag = compute_auth_tag(&key, b"host-auth-v2", &client_pub_bytes, &host_pub_bytes);
        stream.write_all(&[1u8]).await?;
        stream.write_all(&host_tag).await?;

        // Read encrypted ClientHelloConfig so host knows relay/bitrate budget BEFORE starting encoder!
        let mut hlen_buf = [0u8; 4];
        stream.read_exact(&mut hlen_buf).await?;
        let hlen = u32::from_le_bytes(hlen_buf) as usize;
        if hlen < 16 || hlen > MAX_HELLO_BYTES {
            return Err(anyhow!("Invalid ClientHelloConfig size: {hlen}"));
        }
        let mut hello_ct = vec![0u8; hlen];
        stream.read_exact(&mut hello_ct).await?;
        let cipher = ChaCha20Poly1305::new_from_slice(&key)
            .map_err(|_| anyhow!("Invalid ChaCha20 key length"))?;
        let hello_plain = cipher
            .decrypt(Nonce::from_slice(&make_nonce(0xFD, 0)), hello_ct.as_ref())
            .map_err(|_| anyhow!("ClientHelloConfig decrypt failed"))?;
        let client_hello: ClientHelloConfig =
            bincode_codec(MAX_HELLO_BYTES as u64).deserialize(&hello_plain)?;

        Ok(AuthenticatedHostStream {
            stream,
            key,
            client_hello,
        })
    })
    .await
    .map_err(|_| anyhow!("Host handshake timed out"))?
}

/// Convenience wrapper for full host-side authenticated E2E handshake.
pub async fn handshake_as_host(
    stream: TcpStream,
    expected_password: &str,
    welcome: &SessionWelcome,
) -> Result<(EncryptedReader, EncryptedWriter)> {
    let authed = authenticate_as_host(stream, expected_password).await?;
    authed.finish_with_welcome(welcome).await
}

/// Client-side authenticated E2E handshake (X25519 PFS + Argon2id + ClientHelloConfig + timeout).
pub async fn handshake_as_client(
    mut stream: TcpStream,
    password: &str,
    hello: &ClientHelloConfig,
) -> Result<(SessionWelcome, EncryptedReader, EncryptedWriter)> {
    let _ = stream.set_nodelay(true);
    let pw = password.to_string();
    let hello_cfg = hello.clone();

    tokio::time::timeout(HANDSHAKE_TIMEOUT, async move {
        let mut client_nonce = [0u8; 16];
        let mut client_secret_bytes = [0u8; 32];
        {
            let mut rng = rand::thread_rng();
            rng.fill_bytes(&mut client_nonce);
            rng.fill_bytes(&mut client_secret_bytes);
        }
        let client_secret = StaticSecret::from(client_secret_bytes);
        let client_pub = PublicKey::from(&client_secret);
        let client_pub_bytes = *client_pub.as_bytes();

        stream.write_all(PROTOCOL_MAGIC).await?;
        stream.write_all(&client_nonce).await?;
        stream.write_all(&client_pub_bytes).await?;

        let mut host_nonce = [0u8; 16];
        stream.read_exact(&mut host_nonce).await?;

        let mut host_pub_bytes = [0u8; 32];
        stream.read_exact(&mut host_pub_bytes).await?;

        let shared_secret = client_secret
            .diffie_hellman(&PublicKey::from(host_pub_bytes))
            .to_bytes();

        let key = tokio::task::spawn_blocking(move || {
            derive_session_key(
                &pw,
                &shared_secret,
                &client_pub_bytes,
                &host_pub_bytes,
                &client_nonce,
                &host_nonce,
            )
        })
        .await
        .map_err(|e| anyhow!("KDF task join error: {e}"))??;

        let client_tag =
            compute_auth_tag(&key, b"client-auth-v2", &client_pub_bytes, &host_pub_bytes);
        stream.write_all(&client_tag).await?;

        let mut status = [0u8; 1];
        stream.read_exact(&mut status).await?;
        if status[0] != 1 {
            return Err(anyhow!("密码错误或主机拒绝连接"));
        }

        let mut host_tag = [0u8; 32];
        stream.read_exact(&mut host_tag).await?;
        let expected_host_tag =
            compute_auth_tag(&key, b"host-auth-v2", &client_pub_bytes, &host_pub_bytes);
        if !bool::from(host_tag.ct_eq(&expected_host_tag)) {
            return Err(anyhow!("主机身份校验失败"));
        }

        let cipher = ChaCha20Poly1305::new_from_slice(&key)
            .map_err(|_| anyhow!("Invalid ChaCha20 key length"))?;

        // Transmit encrypted ClientHelloConfig immediately before waiting for SessionWelcome
        let hello_plain = bincode_codec(MAX_HELLO_BYTES as u64).serialize(&hello_cfg)?;
        let hello_ct = cipher
            .encrypt(Nonce::from_slice(&make_nonce(0xFD, 0)), hello_plain.as_ref())
            .map_err(|_| anyhow!("ClientHelloConfig encrypt failed"))?;
        stream
            .write_all(&(hello_ct.len() as u32).to_le_bytes())
            .await?;
        stream.write_all(&hello_ct).await?;

        let mut wlen_buf = [0u8; 4];
        stream.read_exact(&mut wlen_buf).await?;
        let wlen = u32::from_le_bytes(wlen_buf) as usize;
        if wlen < 16 || wlen > MAX_WELCOME_BYTES {
            return Err(anyhow!("非法握手响应大小: {wlen} bytes"));
        }
        let mut welcome_ct = vec![0u8; wlen];
        stream.read_exact(&mut welcome_ct).await?;

        let welcome_plain = cipher
            .decrypt(
                Nonce::from_slice(&make_nonce(0xFE, 0)),
                welcome_ct.as_ref(),
            )
            .map_err(|_| anyhow!("Welcome decrypt failed"))?;
        let welcome: SessionWelcome =
            bincode_codec(MAX_WELCOME_BYTES as u64).deserialize(&welcome_plain)?;

        let reader_cipher = ChaCha20Poly1305::new_from_slice(&key)
            .map_err(|_| anyhow!("Invalid ChaCha20 key length"))?;
        let (r, w) = stream.into_split();
        Ok((
            welcome,
            EncryptedReader {
                reader: r,
                cipher: reader_cipher,
                recv_dir: 2, // host -> client
                counter: 0,
                work_buf: Vec::with_capacity(128 * 1024),
            },
            EncryptedWriter {
                writer: w,
                cipher,
                send_dir: 1, // client -> host
                counter: 0,
                work_buf: Vec::with_capacity(64 * 1024),
            },
        ))
    })
    .await
    .map_err(|_| anyhow!("连接握手超时"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn sample_welcome() -> SessionWelcome {
        SessionWelcome {
            host_name: "HomePC".into(),
            encoder_info: EncoderBackendInfo {
                name: "NVENC".into(),
                is_hardware: true,
                codec: VideoCodec::H264,
                zero_copy_gpu: true,
            },
            width: 2560,
            height: 1440,
            fps: 120,
            codec: VideoCodec::H264,
            displays: vec![],
            active_display: 0,
        }
    }

    #[tokio::test]
    async fn e2e_encrypted_handshake_and_message_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let w_clone = sample_welcome();
        let host_task = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let authed = authenticate_as_host(sock, "secret123").await.unwrap();
            assert!(authed.client_hello.is_relay);
            assert_eq!(authed.client_hello.max_bitrate_bps, 2_000_000);
            let (mut r, mut w) = authed.finish_with_welcome(&w_clone).await.unwrap();
            let msg = r.recv().await.unwrap();
            if let WireMessage::Ping(t) = msg {
                w.send(&WireMessage::Pong(t)).await.unwrap();
            }
        });

        let sock = TcpStream::connect(addr).await.unwrap();
        let hello = ClientHelloConfig {
            is_relay: true,
            max_bitrate_bps: 2_000_000,
            max_fps: 30,
            device_code: 123456789,
        };
        let (got_welcome, mut r, mut w) =
            handshake_as_client(sock, "secret123", &hello).await.unwrap();
        assert_eq!(got_welcome.host_name, "HomePC");
        w.send(&WireMessage::Ping(42)).await.unwrap();
        match r.recv().await.unwrap() {
            WireMessage::Pong(v) => assert_eq!(v, 42),
            other => panic!("unexpected {other:?}"),
        }
        host_task.await.unwrap();
    }

    #[tokio::test]
    async fn wrong_password_is_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let host_task = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let res = authenticate_as_host(sock, "correct-horse").await;
            assert!(res.is_err());
        });

        let sock = TcpStream::connect(addr).await.unwrap();
        let res = handshake_as_client(sock, "wrong-password", &ClientHelloConfig::default()).await;
        assert!(res.is_err());
        host_task.await.unwrap();
    }

    #[tokio::test]
    async fn oversized_welcome_length_is_rejected_without_oom() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let host_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut magic = [0u8; 8];
            sock.read_exact(&mut magic).await.unwrap();
            let mut client_nonce = [0u8; 16];
            sock.read_exact(&mut client_nonce).await.unwrap();
            let mut client_pub_bytes = [0u8; 32];
            sock.read_exact(&mut client_pub_bytes).await.unwrap();

            let host_nonce = [7u8; 16];
            let host_secret = StaticSecret::from([9u8; 32]);
            let host_pub_bytes = *PublicKey::from(&host_secret).as_bytes();
            sock.write_all(&host_nonce).await.unwrap();
            sock.write_all(&host_pub_bytes).await.unwrap();

            let shared = host_secret
                .diffie_hellman(&PublicKey::from(client_pub_bytes))
                .to_bytes();
            let key = derive_session_key(
                "pw",
                &shared,
                &client_pub_bytes,
                &host_pub_bytes,
                &client_nonce,
                &host_nonce,
            )
            .unwrap();
            let mut ctag = [0u8; 32];
            sock.read_exact(&mut ctag).await.unwrap();

            let htag = compute_auth_tag(&key, b"host-auth-v2", &client_pub_bytes, &host_pub_bytes);
            sock.write_all(&[1u8]).await.unwrap();
            sock.write_all(&htag).await.unwrap();
            // Drain ClientHelloConfig
            let mut hlen = [0u8; 4];
            sock.read_exact(&mut hlen).await.unwrap();
            let mut hbuf = vec![0u8; u32::from_le_bytes(hlen) as usize];
            sock.read_exact(&mut hbuf).await.unwrap();
            // Malicious 4 GB welcome length!
            sock.write_all(&u32::MAX.to_le_bytes()).await.unwrap();
        });

        let sock = TcpStream::connect(addr).await.unwrap();
        let err = handshake_as_client(sock, "pw", &ClientHelloConfig::default())
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("非法握手响应大小"));
        host_task.await.unwrap();
    }
}
