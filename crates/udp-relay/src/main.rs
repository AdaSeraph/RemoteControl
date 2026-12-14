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

use anyhow::Result;
use clap::Parser;
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    collections::HashMap,
    net::SocketAddr,
    time::{Duration, Instant},
};
use tokio::net::UdpSocket;

pub const HELLO: &[u8; 4] = b"RDUR";
pub const ACK: &[u8; 4] = b"RDUA";
pub const MAX_PENDING: usize = 4096;
pub const PENDING_TTL: Duration = Duration::from_secs(30);
const SOCKET_BUF_BYTES: usize = 16 * 1024 * 1024;

#[derive(Parser)]
struct Args {
    /// Listen address
    #[arg(long, default_value = "0.0.0.0:21117")]
    listen: String,
    /// Required key (same as hbbs `-k`). Empty = no auth.
    #[arg(short, long, default_value = "")]
    key: String,
    /// Idle seconds before a session is dropped
    #[arg(long, default_value_t = 60)]
    idle: u64,
    /// Allow legacy plaintext key authentication for older clients during migration
    #[arg(long, default_value_t = false)]
    allow_legacy_key: bool,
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

pub enum Action {
    None,
    SendOne(SocketAddr, Vec<u8>),
    SendTwo((SocketAddr, Vec<u8>), (SocketAddr, Vec<u8>)),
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

    pub fn handle_datagram(&mut self, data: &[u8], from: SocketAddr, now: Instant) -> Action {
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
                    return Action::SendOne(from, ACK.to_vec());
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
                    return Action::SendTwo((from, ACK.to_vec()), (p.addr, ACK.to_vec()));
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
            return Action::SendOne(peer, data.to_vec());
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

fn bind_large_udp_socket(listen: &str) -> Result<UdpSocket> {
    let addr: SocketAddr = listen.parse()?;
    let domain = if addr.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_recv_buffer_size(SOCKET_BUF_BYTES);
    let _ = sock.set_send_buffer_size(SOCKET_BUF_BYTES);
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    let std_sock: std::net::UdpSocket = sock.into();
    Ok(UdpSocket::from_std(std_sock)?)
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
    let sock = bind_large_udp_socket(&args.listen)?;
    tracing::info!(
        "udp-relay listening on {} (hmac_auth={}, legacy_key={}, idle={}s)",
        args.listen,
        !args.key.is_empty(),
        args.allow_legacy_key,
        args.idle
    );

    let mut state = RelayState::new(args.key, args.allow_legacy_key, Duration::from_secs(args.idle));
    let mut buf = vec![0u8; 65536];
    let mut last_gc = Instant::now();

    loop {
        let (n, from) = sock.recv_from(&mut buf).await?;
        let now = Instant::now();

        match state.handle_datagram(&buf[..n], from, now) {
            Action::None => {}
            Action::SendOne(dst, payload) => {
                sock.send_to(&payload, dst).await.ok();
            }
            Action::SendTwo((d1, p1), (d2, p2)) => {
                sock.send_to(&p1, d1).await.ok();
                sock.send_to(&p2, d2).await.ok();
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
    fn pairs_with_hmac_and_forwards() {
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

        // Forward data a -> b
        match st.handle_datagram(b"video-frame", a, now) {
            Action::SendOne(dst, payload) => {
                assert_eq!(dst, b);
                assert_eq!(payload, b"video-frame");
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
}
