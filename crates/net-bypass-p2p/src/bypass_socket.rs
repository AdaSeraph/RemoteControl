use crate::nic::NetworkInterface;
use rand::RngCore;
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::net::{TcpStream, UdpSocket};

#[derive(Debug, Error)]
pub enum BypassSocketError {
    #[error("Interface '{0}' has no usable IPv4 address")]
    NoIpv4Address(String),
    #[error("Socket I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("Platform socket option failed: {0}")]
    SocketOptionFailed(String),
    #[error("STUN probe failed: {0}")]
    StunFailed(String),
}

/// Applies OS-specific socket options to force egress traffic through a specific
/// physical network interface, bypassing active global VPN/TUN default routes.
pub fn apply_physical_nic_bypass(
    socket: &Socket,
    nic: &NetworkInterface,
) -> Result<(), BypassSocketError> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows::Win32::Networking::WinSock::{
            IP_UNICAST_IF, IPPROTO_IP, SOCKET, SOCKET_ERROR, setsockopt,
        };

        // Per Microsoft Docs: IP_UNICAST_IF expects the 4-byte interface index in network byte order (big-endian).
        let if_index_be: u32 = nic.index.to_be();
        let bytes = if_index_be.to_ne_bytes();
        let raw_sock = SOCKET(socket.as_raw_socket() as usize);

        let res = unsafe {
            setsockopt(
                raw_sock,
                IPPROTO_IP.0,
                IP_UNICAST_IF,
                Some(&bytes),
            )
        };
        if res == SOCKET_ERROR {
            return Err(BypassSocketError::SocketOptionFailed(format!(
                "setsockopt(IP_UNICAST_IF, idx={}) failed: {}",
                nic.index,
                io::Error::last_os_error()
            )));
        }
    }

    #[cfg(target_os = "macos")]
    {
        use std::os::unix::io::AsRawFd;
        const IP_BOUND_IF: libc::c_int = 25;
        let if_index: u32 = nic.index;
        let res = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                IP_BOUND_IF,
                &if_index as *const u32 as *const libc::c_void,
                std::mem::size_of::<u32>() as libc::socklen_t,
            )
        };
        if res != 0 {
            return Err(BypassSocketError::SocketOptionFailed(format!(
                "setsockopt(IP_BOUND_IF, idx={}) failed: {}",
                nic.index,
                io::Error::last_os_error()
            )));
        }
    }

    #[cfg(target_os = "linux")]
    {
        socket.bind_device(Some(nic.name.as_bytes())).map_err(|e| {
            BypassSocketError::SocketOptionFailed(format!(
                "SO_BINDTODEVICE({}) failed: {e}",
                nic.name
            ))
        })?;
    }

    Ok(())
}

/// Creates a Tokio `UdpSocket` bound strictly to the given physical interface,
/// bypassing global VPN/TUN virtual adapters.
pub fn bind_bypass_udp(
    nic: &NetworkInterface,
    local_port: u16,
) -> Result<UdpSocket, BypassSocketError> {
    let local_ip = nic
        .primary_ipv4()
        .ok_or_else(|| BypassSocketError::NoIpv4Address(nic.name.clone()))?;

    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_nonblocking(true)?;
    socket.set_reuse_address(true)?;

    apply_physical_nic_bypass(&socket, nic)?;

    let bind_addr = SocketAddrV4::new(local_ip, local_port);
    socket.bind(&SockAddr::from(bind_addr))?;

    let std_udp: std::net::UdpSocket = socket.into();
    Ok(UdpSocket::from_std(std_udp)?)
}

/// Connects a Tokio `TcpStream` strictly via the given physical interface,
/// bypassing global VPN/TUN virtual adapters.
pub async fn connect_bypass_tcp(
    nic: &NetworkInterface,
    target: SocketAddr,
    timeout: Duration,
) -> Result<TcpStream, BypassSocketError> {
    let local_ip = nic
        .primary_ipv4()
        .ok_or_else(|| BypassSocketError::NoIpv4Address(nic.name.clone()))?;

    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_nonblocking(true)?;
    socket.set_nodelay(true)?;

    apply_physical_nic_bypass(&socket, nic)?;

    let bind_addr = SocketAddrV4::new(local_ip, 0);
    socket.bind(&SockAddr::from(bind_addr))?;

    match socket.connect(&SockAddr::from(target)) {
        Ok(()) => {}
        Err(e)
            if e.kind() == io::ErrorKind::WouldBlock
                || e.raw_os_error() == Some(10035) // WSAEWOULDBLOCK
                || e.raw_os_error() == Some(115) // EINPROGRESS
            => {}
        Err(e) => return Err(BypassSocketError::Io(e)),
    }

    let std_tcp: std::net::TcpStream = socket.into();
    let stream = TcpStream::from_std(std_tcp)?;
    tokio::time::timeout(timeout, stream.writable())
        .await
        .map_err(|_| BypassSocketError::Io(io::Error::new(io::ErrorKind::TimedOut, "TCP connect timed out")))??;

    if let Some(err) = stream.take_error()? {
        return Err(BypassSocketError::Io(err));
    }

    Ok(stream)
}

#[derive(Debug, Clone)]
pub struct StunProbeResult {
    pub stun_server: SocketAddr,
    pub mapped_addr: SocketAddr,
    pub rtt: Duration,
}

const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_SUCCESS: u16 = 0x0101;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// Sends a lightweight RFC 5389 STUN Binding Request over `udp` to observe the external
/// public IP:port and round-trip latency.
pub async fn probe_stun_over_socket(
    udp: &UdpSocket,
    stun_server: SocketAddr,
    timeout: Duration,
) -> Result<StunProbeResult, BypassSocketError> {
    let mut tx_id = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut tx_id);

    let mut req = [0u8; 20];
    req[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    req[2..4].copy_from_slice(&0u16.to_be_bytes());
    req[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    req[8..20].copy_from_slice(&tx_id);

    let start = Instant::now();
    udp.send_to(&req, stun_server).await?;

    let mut buf = [0u8; 512];
    let (n, _from) = tokio::time::timeout(timeout, udp.recv_from(&mut buf))
        .await
        .map_err(|_| BypassSocketError::StunFailed(format!("Timed out waiting for STUN server {stun_server}")))??;
    let rtt = start.elapsed();

    let mapped_addr = parse_stun_response(&buf[..n], &tx_id)?;
    Ok(StunProbeResult {
        stun_server,
        mapped_addr,
        rtt,
    })
}

fn parse_stun_response(packet: &[u8], expected_tx_id: &[u8; 12]) -> Result<SocketAddr, BypassSocketError> {
    if packet.len() < 20 {
        return Err(BypassSocketError::StunFailed("STUN response too short".into()));
    }
    let msg_type = u16::from_be_bytes([packet[0], packet[1]]);
    let msg_len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
    let cookie = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);

    if msg_type != STUN_BINDING_SUCCESS || cookie != STUN_MAGIC_COOKIE {
        return Err(BypassSocketError::StunFailed(format!(
            "Unexpected STUN header: type=0x{msg_type:04x}, cookie=0x{cookie:08x}"
        )));
    }
    if &packet[8..20] != expected_tx_id {
        return Err(BypassSocketError::StunFailed("STUN transaction ID mismatch".into()));
    }

    let end = (20 + msg_len).min(packet.len());
    let mut offset = 20;
    let mut fallback_mapped: Option<SocketAddr> = None;

    while offset + 4 <= end {
        let attr_type = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let attr_len = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]) as usize;
        offset += 4;
        if offset + attr_len > end {
            break;
        }
        let val = &packet[offset..offset + attr_len];

        if attr_type == ATTR_XOR_MAPPED_ADDRESS && val.len() >= 8 && val[1] == 0x01 {
            let xport = u16::from_be_bytes([val[2], val[3]]) ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
            let xip = u32::from_be_bytes([val[4], val[5], val[6], val[7]]) ^ STUN_MAGIC_COOKIE;
            return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(xip)), xport));
        }
        if attr_type == ATTR_MAPPED_ADDRESS && val.len() >= 8 && val[1] == 0x01 {
            let port = u16::from_be_bytes([val[2], val[3]]);
            let ip = Ipv4Addr::new(val[4], val[5], val[6], val[7]);
            fallback_mapped = Some(SocketAddr::new(IpAddr::V4(ip), port));
        }

        // STUN attributes are padded to 4-byte boundaries
        offset += (attr_len + 3) & !3;
    }

    fallback_mapped.ok_or_else(|| {
        BypassSocketError::StunFailed("No XOR-MAPPED-ADDRESS or MAPPED-ADDRESS found".into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xor_mapped_ipv4_stun_response() {
        let tx_id = [1u8; 12];
        let ip = Ipv4Addr::new(114, 114, 114, 114);
        let port: u16 = 54321;

        let xport = port ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
        let xip = u32::from(ip) ^ STUN_MAGIC_COOKIE;

        let mut pkt = Vec::new();
        pkt.extend_from_slice(&STUN_BINDING_SUCCESS.to_be_bytes());
        pkt.extend_from_slice(&12u16.to_be_bytes()); // attr header (4) + val (8)
        pkt.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        pkt.extend_from_slice(&tx_id);
        pkt.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        pkt.extend_from_slice(&8u16.to_be_bytes());
        pkt.push(0);
        pkt.push(0x01); // IPv4
        pkt.extend_from_slice(&xport.to_be_bytes());
        pkt.extend_from_slice(&xip.to_be_bytes());

        let parsed = parse_stun_response(&pkt, &tx_id).unwrap();
        assert_eq!(parsed, SocketAddr::new(IpAddr::V4(ip), port));
    }
}
