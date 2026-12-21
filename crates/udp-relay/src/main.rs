//! Hardened Pure-UDP relay for RemotoControl.
//!
//! Wire protocol (matches `rustdesk/src/kcp_stream.rs::udp_relay`):
//!   hello : "RDUR" | role:u8 (0=controller, 1=controlled) | uuid | 0x00 | auth_token
//!           where `auth_token` = 32-byte raw `HMAC-SHA256(key, role || uuid)` (or legacy plaintext key if `--allow-legacy-key`)
//!   ack   : "RDUA" (sent to both sides once paired)
//!
//! Hardening guarantees:
//!   1. Same-port reconnect checks `session.uuid == uuid`; if different, cleanly tears down
//!      both ends of the stale session and re-pairs with the new uuid.
//!   2. Bidirectional session GC removes both peer entries atomically (zero half-open leaks).
//!   3. Bounded `pending` table (`MAX_PENDING = 4096`) with expired-first eviction prevents memory DoS.
//!   4. HMAC-SHA256 handshake authentication prevents plaintext key exposure over UDP.
//!   5. 16 MB kernel UDP receive/send buffers via `socket2` minimize high-bitrate video packet drops.

use anyhow::{Context, Result};
use clap::Parser;
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::net::UdpSocket;

pub const HELLO: &[u8; 4] = b"RDUR";
pub const ACK: &[u8; 4] = b"RDUA";
pub const MAX_PENDING: usize = 4096;
pub const PENDING_TTL: Duration = Duration::from_secs(30);
const SOCKET_BUF_BYTES: usize = 16 * 1024 * 1024;
pub const ENV_RELAY_KEY: &str = "UDP_RELAY_KEY";

#[derive(Parser)]
struct Args {
    /// Listen address (defaults to dual-stack IPv6+IPv4 wildcard)
    #[arg(long, default_value = "[::]:21117")]
    listen: String,
    /// [DEPRECATED] Required key (same as hbbs `-k`). Prefer --key-file or UDP_RELAY_KEY env var.
    #[arg(short, long, default_value = "")]
    key: String,
    /// Path to file containing the required relay key (trailing CR/LF trimmed)
    #[arg(long)]
    key_file: Option<PathBuf>,
    /// Idle seconds before a session is dropped
    #[arg(long, default_value_t = 60)]
    idle: u64,
    /// Allow legacy plaintext key authentication for older clients during migration
    #[arg(long, default_value_t = false)]
    allow_legacy_key: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    None,
    KeyFile,
    CliArg,
    EnvVar,
}

/// Resolve the relay authentication key with precedence:
/// `--key-file` > `--key` (deprecated CLI flag) > `UDP_RELAY_KEY` env var > empty (no auth).
///
/// If `--key-file` or `UDP_RELAY_KEY` is explicitly provided and resolves to an empty or
/// whitespace-only string, returns an error rather than silently disabling authentication.
pub fn resolve_key(
    key_file: Option<&Path>,
    cli_key: Option<&str>,
    env_key: Option<&str>,
) -> Result<(String, KeySource)> {
    if let Some(path) = key_file {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read relay key file: {}", path.display()))?;
        let trimmed = raw.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.trim().is_empty() {
            anyhow::bail!("relay key file '{}' is empty or whitespace-only", path.display());
        }
        return Ok((trimmed, KeySource::KeyFile));
    }
    if let Some(k) = cli_key.filter(|k| !k.is_empty()) {
        return Ok((k.to_string(), KeySource::CliArg));
    }
    if let Some(k) = env_key {
        if k.trim().is_empty() {
            anyhow::bail!("{ENV_RELAY_KEY} is set but empty or whitespace-only");
        }
        return Ok((k.to_string(), KeySource::EnvVar));
    }
    Ok((String::new(), KeySource::None))
}

/// Pure RFC 2104 HMAC-SHA256 (32-byte output).
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let h = Sha256::digest(key);
        k_block[..32].copy_from_slice(&h);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let out = outer.finalize();
    let mut res = [0u8; 32];
    res.copy_from_slice(&out);
    res
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn verify_auth(expected_key: &str, role: u8, uuid: &[u8], token: &[u8], allow_legacy: bool) -> bool {
    if expected_key.is_empty() {
        return true;
    }
    let mut msg = Vec::with_capacity(1 + uuid.len());
    msg.push(role);
    msg.extend_from_slice(uuid);
    let expected_mac = hmac_sha256(expected_key.as_bytes(), &msg);
    if constant_time_eq(token, &expected_mac) {
        return true;
    }
    allow_legacy && constant_time_eq(token, expected_key.as_bytes())
}

struct Pending {
    addr: SocketAddr,
    role: u8,
    since: Instant,
}

struct Session {
    peer: SocketAddr,
    uuid: Vec<u8>,
    last: Instant,
}

pub struct RelayState {
    key: String,
    allow_legacy_key: bool,
    idle: Duration,
    pending: HashMap<Vec<u8>, Pending>,
    sessions: HashMap<SocketAddr, Session>,
}

pub enum Action<'a> {
    None,
    SendOne(SocketAddr, &'a [u8]),
    SendTwo((SocketAddr, &'a [u8]), (SocketAddr, &'a [u8])),
}

impl RelayState {
    pub fn new(key: String, allow_legacy_key: bool, idle: Duration) -> Self {
        Self {
            key,
            allow_legacy_key,
            idle,
            pending: HashMap::new(),
            sessions: HashMap::new(),
        }
    }

    fn remove_session_pair(&mut self, addr: SocketAddr) {
        if let Some(s) = self.sessions.remove(&addr) {
            if let Some(peer_s) = self.sessions.get(&s.peer) {
                if peer_s.peer == addr {
                    self.sessions.remove(&s.peer);
                }
            }
        }
    }

    fn insert_pending_bounded(&mut self, uuid: Vec<u8>, entry: Pending, now: Instant) {
        if self.pending.len() >= MAX_PENDING && !self.pending.contains_key(&uuid) {
            self.pending.retain(|_, p| now.duration_since(p.since) < PENDING_TTL);
            if self.pending.len() >= MAX_PENDING {
                if let Some(oldest_key) = self
                    .pending
                    .iter()
                    .min_by_key(|(_, p)| p.since)
                    .map(|(k, _)| k.clone())
                {
                    self.pending.remove(&oldest_key);
                }
            }
        }
        self.pending.insert(uuid, entry);
    }

    pub fn handle_datagram<'a>(&mut self, data: &'a [u8], from: SocketAddr, now: Instant) -> Action<'a> {
        if data.len() > 5 && &data[..4] == HELLO {
            let role = data[4];
            let rest = &data[5..];
            let (uuid, token) = match rest.iter().position(|&b| b == 0) {
                Some(i) => (&rest[..i], &rest[i + 1..]),
                None => (rest, &[][..]),
            };
            if uuid.is_empty() || uuid.len() > 64 {
                return Action::None;
            }
            if !verify_auth(&self.key, role, uuid, token, self.allow_legacy_key) {
                tracing::warn!("rejecting {from}: bad auth token");
                return Action::None;
            }

            // If `from` already has a session: re-ack ONLY if uuid matches; otherwise
            // tear down the stale pair so a fast reconnect on the same port never hijacks/stalls.
            if let Some(existing) = self.sessions.get_mut(&from) {
                if existing.uuid.as_slice() == uuid {
                    existing.last = now;
                    return Action::SendOne(from, ACK);
                } else {
                    self.remove_session_pair(from);
                }
            }

            match self.pending.remove(uuid) {
                Some(p) if p.addr != from && p.role != role => {
                    // Ensure neither side holds a stale session entry.
                    self.remove_session_pair(p.addr);
                    let uuid_vec = uuid.to_vec();
                    self.sessions.insert(
                        from,
                        Session {
                            peer: p.addr,
                            uuid: uuid_vec.clone(),
                            last: now,
                        },
                    );
                    self.sessions.insert(
                        p.addr,
                        Session {
                            peer: from,
                            uuid: uuid_vec,
                            last: now,
                        },
                    );
                    tracing::info!(
                        "paired {} <-> {} ({})",
                        from,
                        p.addr,
                        String::from_utf8_lossy(uuid)
                    );
                    return Action::SendTwo((from, ACK), (p.addr, ACK));
                }
                Some(mut p) if p.addr == from => {
                    p.since = now;
                    self.insert_pending_bounded(uuid.to_vec(), p, now);
                }
                _ => {
                    self.insert_pending_bounded(
                        uuid.to_vec(),
                        Pending {
                            addr: from,
                            role,
                            since: now,
                        },
                        now,
                    );
                }
            }
            return Action::None;
        }

        if let Some(s) = self.sessions.get_mut(&from) {
            s.last = now;
            let peer = s.peer;
            if let Some(peer_s) = self.sessions.get_mut(&peer) {
                peer_s.last = now;
            }
            return Action::SendOne(peer, data);
        }
        Action::None
    }

    pub fn gc(&mut self, now: Instant) -> usize {
        self.pending.retain(|_, p| now.duration_since(p.since) < PENDING_TTL);
        let before = self.sessions.len();
        let dead: Vec<SocketAddr> = self
            .sessions
            .iter()
            .filter(|(_, s)| now.duration_since(s.last) > self.idle)
            .map(|(a, _)| *a)
            .collect();
        for a in dead {
            self.remove_session_pair(a);
        }
        before.saturating_sub(self.sessions.len())
    }

    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }
}

pub fn parse_listen_addr(listen: &str) -> Result<SocketAddr> {
    listen
        .parse::<SocketAddr>()
        .with_context(|| format!("invalid listen address '{listen}'"))
}

fn try_bind_udp_socket(addr: SocketAddr) -> Result<UdpSocket> {
    let domain = if addr.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    if let SocketAddr::V6(v6) = addr {
        if v6.ip().is_unspecified() {
            sock.set_only_v6(false)
                .context("failed to enable dual-stack (IPV6_V6ONLY=false) on IPv6 socket")?;
        }
    }
    let _ = sock.set_recv_buffer_size(SOCKET_BUF_BYTES);
    let _ = sock.set_send_buffer_size(SOCKET_BUF_BYTES);
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    let std_sock: std::net::UdpSocket = sock.into();
    Ok(UdpSocket::from_std(std_sock)?)
}

fn bind_large_udp_socket(listen: &str) -> Result<(UdpSocket, SocketAddr, bool)> {
    let addr = parse_listen_addr(listen)?;
    match try_bind_udp_socket(addr) {
        Ok(sock) => {
            let local = sock.local_addr().unwrap_or(addr);
            let dual_stack = matches!(addr, SocketAddr::V6(v6) if v6.ip().is_unspecified());
            Ok((sock, local, dual_stack))
        }
        Err(e) => {
            if let SocketAddr::V6(v6) = addr {
                if v6.ip().is_unspecified() {
                    let fallback = SocketAddr::from(([0, 0, 0, 0], v6.port()));
                    tracing::warn!(
                        "dual-stack IPv6 bind on {addr} failed ({e:#}); falling back to IPv4 {fallback}"
                    );
                    let sock = try_bind_udp_socket(fallback)?;
                    let local = sock.local_addr().unwrap_or(fallback);
                    return Ok((sock, local, false));
                }
            }
            Err(e)
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args = Args::parse();
    let env_key = std::env::var(ENV_RELAY_KEY).ok();
    let (key, key_source) = resolve_key(
        args.key_file.as_deref(),
        if args.key.is_empty() {
            None
        } else {
            Some(args.key.as_str())
        },
        env_key.as_deref(),
    )?;
    if key_source == KeySource::CliArg || !args.key.is_empty() {
        tracing::warn!(
            "--key on the command line is deprecated and exposes the secret in process listings (ps aux); prefer --key-file or {} env var",
            ENV_RELAY_KEY
        );
    }

    let (sock, local_addr, dual_stack) = bind_large_udp_socket(&args.listen)?;
    tracing::info!(
        "udp-relay listening on {} (dual_stack={}, hmac_auth={}, key_source={:?}, legacy_key={}, idle={}s)",
        local_addr,
        dual_stack,
        !key.is_empty(),
        key_source,
        args.allow_legacy_key,
        args.idle
    );

    let mut state = RelayState::new(key, args.allow_legacy_key, Duration::from_secs(args.idle));
    let mut buf = vec![0u8; 65536];
    let mut last_gc = Instant::now();

    loop {
        let (n, from) = sock.recv_from(&mut buf).await?;
        let now = Instant::now();

        match state.handle_datagram(&buf[..n], from, now) {
            Action::None => {}
            Action::SendOne(dst, payload) => {
                sock.send_to(payload, dst).await.ok();
            }
            Action::SendTwo((d1, p1), (d2, p2)) => {
                sock.send_to(p1, d1).await.ok();
                sock.send_to(p2, d2).await.ok();
            }
        }

        if now.duration_since(last_gc) > Duration::from_secs(5) {
            last_gc = now;
            let removed = state.gc(now);
            if removed > 0 {
                tracing::info!("gc: removed {} stale endpoints ({} active)", removed, state.session_count());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_hello(role: u8, uuid: &str, key: &str) -> Vec<u8> {
        let mut msg = Vec::new();
        msg.extend_from_slice(HELLO);
        msg.push(role);
        msg.extend_from_slice(uuid.as_bytes());
        if !key.is_empty() {
            msg.push(0);
            let mut auth_in = Vec::with_capacity(1 + uuid.len());
            auth_in.push(role);
            auth_in.extend_from_slice(uuid.as_bytes());
            let mac = hmac_sha256(key.as_bytes(), &auth_in);
            msg.extend_from_slice(&mac);
        }
        msg
    }

    #[test]
    fn pairs_with_hmac_and_forwards_zero_alloc() {
        let mut st = RelayState::new("secret-key".into(), false, Duration::from_secs(60));
        let now = Instant::now();
        let a: SocketAddr = "10.0.0.1:5000".parse().unwrap();
        let b: SocketAddr = "10.0.0.2:6000".parse().unwrap();

        // Bad key rejected
        let bad = make_hello(0, "u1", "wrong");
        assert!(matches!(st.handle_datagram(&bad, a, now), Action::None));
        assert_eq!(st.pending_count(), 0);

        // Plaintext key rejected when legacy=false
        let mut legacy = b"RDUR\x00u1\x00secret-key".to_vec();
        assert!(matches!(st.handle_datagram(&legacy, a, now), Action::None));
        legacy.clear();

        // Valid HMAC pair
        let ha = make_hello(0, "u1", "secret-key");
        let hb = make_hello(1, "u1", "secret-key");
        assert!(matches!(st.handle_datagram(&ha, a, now), Action::None));
        assert!(matches!(st.handle_datagram(&hb, b, now), Action::SendTwo(_, _)));
        assert_eq!(st.session_count(), 2);

        // Forward data a -> b without copying onto the heap
        let frame = b"video-frame-payload";
        match st.handle_datagram(frame, a, now) {
            Action::SendOne(dst, payload) => {
                assert_eq!(dst, b);
                assert_eq!(payload, frame);
                assert!(std::ptr::eq(payload.as_ptr(), frame.as_ptr()));
            }
            _ => panic!("expected forward to b"),
        }
    }

    #[test]
    fn same_port_reconnect_with_new_uuid_replaces_stale_session() {
        let mut st = RelayState::new("k".into(), false, Duration::from_secs(60));
        let now = Instant::now();
        let a: SocketAddr = "10.0.0.1:5000".parse().unwrap();
        let b_old: SocketAddr = "10.0.0.2:6000".parse().unwrap();
        let b_new: SocketAddr = "10.0.0.3:7000".parse().unwrap();

        st.handle_datagram(&make_hello(0, "old-uuid", "k"), a, now);
        st.handle_datagram(&make_hello(1, "old-uuid", "k"), b_old, now);
        assert_eq!(st.session_count(), 2);

        // Same port `a` reconnects with a brand new uuid -> stale pair must be torn down!
        assert!(matches!(
            st.handle_datagram(&make_hello(0, "new-uuid", "k"), a, now),
            Action::None
        ));
        assert_eq!(st.session_count(), 0);
        assert!(matches!(
            st.handle_datagram(&make_hello(1, "new-uuid", "k"), b_new, now),
            Action::SendTwo(_, _)
        ));
        match st.handle_datagram(b"fresh", a, now) {
            Action::SendOne(dst, _) => assert_eq!(dst, b_new),
            _ => panic!("expected forward to b_new"),
        }
    }

    #[test]
    fn gc_removes_both_peers_atomically() {
        let mut st = RelayState::new("".into(), false, Duration::from_secs(10));
        let t0 = Instant::now();
        let a: SocketAddr = "10.0.0.1:5000".parse().unwrap();
        let b: SocketAddr = "10.0.0.2:6000".parse().unwrap();
        st.handle_datagram(&make_hello(0, "u2", ""), a, t0);
        st.handle_datagram(&make_hello(1, "u2", ""), b, t0);
        assert_eq!(st.session_count(), 2);

        let removed = st.gc(t0 + Duration::from_secs(15));
        assert_eq!(removed, 2);
        assert_eq!(st.session_count(), 0);
    }

    #[test]
    fn pending_table_is_bounded_against_dos() {
        let mut st = RelayState::new("".into(), false, Duration::from_secs(60));
        let now = Instant::now();
        for i in 0..(MAX_PENDING + 200) {
            let addr: SocketAddr = format!("10.0.{}.{}:4000", (i / 250) % 250, i % 250)
                .parse()
                .unwrap();
            let uuid = format!("dos-{i}");
            st.handle_datagram(&make_hello(0, &uuid, ""), addr, now);
        }
        assert!(st.pending_count() <= MAX_PENDING);
    }

    #[test]
    fn resolve_key_prefers_key_file_then_cli_then_env() {
        let unique = format!(
            "udp_relay_test_key_{}_{}.txt",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        );
        let key_path = std::env::temp_dir().join(unique);
        std::fs::write(&key_path, "file-secret-key\r\n").unwrap();

        let (k, src) = resolve_key(Some(&key_path), Some("cli-k"), Some("env-k")).unwrap();
        assert_eq!(k, "file-secret-key");
        assert_eq!(src, KeySource::KeyFile);
        let _ = std::fs::remove_file(&key_path);

        let (k, src) = resolve_key(None, None, Some("env-secret")).unwrap();
        assert_eq!(k, "env-secret");
        assert_eq!(src, KeySource::EnvVar);

        let (k, src) = resolve_key(None, Some("cli-secret"), Some("env-secret")).unwrap();
        assert_eq!(k, "cli-secret");
        assert_eq!(src, KeySource::CliArg);

        let (k, src) = resolve_key(None, Some(""), None).unwrap();
        assert_eq!(k, "");
        assert_eq!(src, KeySource::None);

        let (k, src) = resolve_key(None, None, None).unwrap();
        assert_eq!(k, "");
        assert_eq!(src, KeySource::None);

        let missing = std::env::temp_dir().join("nonexistent_udp_relay_key_file.txt");
        assert!(resolve_key(Some(&missing), None, None).is_err());
    }

    #[test]
    fn resolve_key_rejects_empty_key_file_and_empty_env_var() {
        let unique = format!(
            "udp_relay_empty_key_{}_{}.txt",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        );
        let key_path = std::env::temp_dir().join(unique);

        std::fs::write(&key_path, "").unwrap();
        assert!(resolve_key(Some(&key_path), None, None).is_err());

        std::fs::write(&key_path, "   \r\n").unwrap();
        assert!(resolve_key(Some(&key_path), None, None).is_err());

        let _ = std::fs::remove_file(&key_path);

        assert!(resolve_key(None, None, Some("")).is_err());
        assert!(resolve_key(None, None, Some("   \n")).is_err());
    }

    #[test]
    fn parse_listen_addr_supports_dual_stack_and_ipv4() {
        let v6 = parse_listen_addr("[::]:21117").unwrap();
        assert!(v6.is_ipv6());
        assert!(v6.ip().is_unspecified());
        assert_eq!(v6.port(), 21117);

        let v4 = parse_listen_addr("0.0.0.0:21117").unwrap();
        assert!(v4.is_ipv4());
        assert_eq!(v4.port(), 21117);

        assert!(parse_listen_addr("not-an-addr").is_err());
    }

    #[tokio::test]
    async fn bind_large_udp_socket_dual_stack_and_ipv4_roundtrip() {
        // Bind dual-stack wildcard on ephemeral port (or automatic IPv4 fallback if IPv6 disabled)
        let (server_sock, server_addr, dual_stack) = bind_large_udp_socket("[::]:0").unwrap();
        let port = server_addr.port();
        assert_ne!(port, 0);

        if dual_stack {
            // Verify an IPv4 client can send to the dual-stack IPv6 socket via 127.0.0.1:port
            let client_v4 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let dst_v4: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
            client_v4.send_to(b"ping-v4", dst_v4).await.unwrap();

            let mut buf = [0u8; 64];
            let (n, peer) = tokio::time::timeout(Duration::from_secs(2), server_sock.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&buf[..n], b"ping-v4");
            server_sock.send_to(b"pong-v4", peer).await.unwrap();

            let (n2, _) = tokio::time::timeout(Duration::from_secs(2), client_v4.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&buf[..n2], b"pong-v4");
        } else {
            // Explicit IPv4 bind fallback still works
            let (v4_sock, v4_addr, is_ds) = bind_large_udp_socket("127.0.0.1:0").unwrap();
            assert!(!is_ds);
            assert!(v4_addr.is_ipv4());
            drop(v4_sock);
        }
    }
}
