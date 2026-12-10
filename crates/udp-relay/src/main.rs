//! Pure-UDP relay for the modified RustDesk client.
//!
//! Wire protocol (must match `rustdesk/src/kcp_stream.rs::udp_relay`):
//!   hello : "RDUR" | role:u8 (0=controller,1=controlled) | uuid | 0x00 | key
//!   ack   : "RDUA"            (sent to both sides once paired)
//! After pairing, every other datagram from one side is forwarded verbatim to the
//! other side. No buffering, no retransmission: lost packets stay lost.

use anyhow::Result;
use clap::Parser;
use std::{
    collections::HashMap,
    net::SocketAddr,
    time::{Duration, Instant},
};
use tokio::net::UdpSocket;

const HELLO: &[u8; 4] = b"RDUR";
const ACK: &[u8; 4] = b"RDUA";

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
}

struct Pending {
    addr: SocketAddr,
    role: u8,
    since: Instant,
}

struct Session {
    peer: SocketAddr,
    last: Instant,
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
    let sock = UdpSocket::bind(&args.listen).await?;
    tracing::info!("udp-relay listening on {}", args.listen);

    let idle = Duration::from_secs(args.idle);
    let mut pending: HashMap<Vec<u8>, Pending> = HashMap::new();
    let mut sessions: HashMap<SocketAddr, Session> = HashMap::new();
    let mut buf = vec![0u8; 65536];
    let mut last_gc = Instant::now();

    loop {
        let (n, from) = sock.recv_from(&mut buf).await?;
        let data = &buf[..n];
        let now = Instant::now();

        if n > 5 && &data[..4] == HELLO {
            let role = data[4];
            let rest = &data[5..];
            let (uuid, key) = match rest.iter().position(|&b| b == 0) {
                Some(i) => (&rest[..i], &rest[i + 1..]),
                None => (rest, &[][..]),
            };
            if !args.key.is_empty() && key != args.key.as_bytes() {
                tracing::warn!("rejecting {from}: bad key");
                continue;
            }
            if uuid.is_empty() || uuid.len() > 64 {
                continue;
            }
            // Already paired: just re-ack (the earlier ack may have been lost).
            if sessions.contains_key(&from) {
                sock.send_to(ACK, from).await.ok();
                continue;
            }
            match pending.remove(uuid) {
                Some(p) if p.addr != from && p.role != role => {
                    sessions.insert(from, Session { peer: p.addr, last: now });
                    sessions.insert(p.addr, Session { peer: from, last: now });
                    sock.send_to(ACK, from).await.ok();
                    sock.send_to(ACK, p.addr).await.ok();
                    tracing::info!(
                        "paired {} <-> {} ({})",
                        from,
                        p.addr,
                        String::from_utf8_lossy(uuid)
                    );
                }
                Some(p) if p.addr == from => {
                    pending.insert(uuid.to_vec(), p);
                }
                _ => {
                    pending.insert(uuid.to_vec(), Pending { addr: from, role, since: now });
                }
            }
            continue;
        }

        if let Some(s) = sessions.get_mut(&from) {
            s.last = now;
            let peer = s.peer;
            sock.send_to(data, peer).await.ok();
        }

        if now.duration_since(last_gc) > Duration::from_secs(5) {
            last_gc = now;
            pending.retain(|_, p| now.duration_since(p.since) < Duration::from_secs(30));
            let before = sessions.len();
            let dead: Vec<SocketAddr> = sessions
                .iter()
                .filter(|(_, s)| now.duration_since(s.last) > idle)
                .map(|(a, _)| *a)
                .collect();
            for a in dead {
                sessions.remove(&a);
            }
            if sessions.len() != before {
                tracing::info!("gc: {} active endpoints", sessions.len());
            }
        }
    }
}
