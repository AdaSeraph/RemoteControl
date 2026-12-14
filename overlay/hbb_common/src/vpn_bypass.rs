//! Automatic physical-NIC binding on Windows (IPv4 + IPv6 dual-stack via `GetAdaptersAddresses`)
//! to bypass active global VPN / TUN adapters (e.g. QuickQ, Clash TUN, v2rayN TUN, WireGuard,
//! OpenVPN) without requiring administrator privileges or manual routing table edits.
//!
//! Improvements over legacy `GetAdaptersInfo`:
//! - Strictly checks `OperStatus == IfOperStatusUp` (ignores disconnected adapters).
//! - Supports both IPv4 (`IP_UNICAST_IF`) and global IPv6 (`IPV6_UNICAST_IF`) P2P/relay.
//! - Exempts private/CGNAT/ULA destinations (`10/8`, `172.16/12`, `192.168/16`, `100.64/10`, `fc00::/7`)
//!   so self-hosted servers inside Tailscale/ZeroTier/corporate VPNs remain reachable.
//! - Respects UI setting `remoto-vpn-bypass` (`"N"` disables bypass completely).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

#[derive(Debug, Clone, Copy)]
pub struct PhysicalNic {
    pub index: u32,
    pub ip: Ipv4Addr,
    pub ipv6_index: u32,
    pub ipv6: Option<Ipv6Addr>,
}

/// Returns true if the user has enabled VPN bypass (enabled by default unless `"N"`).
pub fn is_vpn_bypass_enabled() -> bool {
    crate::config::Config::get_option("remoto-vpn-bypass") != "N"
}

/// Returns true for private LAN / CGNAT (Tailscale/ZeroTier) / ULA / loopback addresses
/// that should follow the OS routing table instead of forcing physical-NIC bypass.
pub fn is_exempt_destination(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || (o[0] == 100 && (o[1] & 0b1100_0000) == 64) // 100.64.0.0/10 CGNAT / Tailscale
        }
        IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            v6.is_loopback()
                || (seg0 & 0xfe00) == 0xfc00 // fc00::/7 Unique Local (ULA)
                || (seg0 & 0xffc0) == 0xfe80 // fe80::/10 Link-Local
        }
    }
}

#[cfg(windows)]
mod win {
    use super::PhysicalNic;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    const AF_UNSPEC: u32 = 0;
    const AF_INET: u16 = 2;
    const AF_INET6: u16 = 23;
    const GAA_FLAG_INCLUDE_GATEWAYS: u32 = 0x0080;
    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    const IF_OPER_STATUS_UP: u32 = 1;
    const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
    const IF_TYPE_IEEE80211: u32 = 71;
    const IPPROTO_IP: i32 = 0;
    const IP_UNICAST_IF: i32 = 31;
    const IPPROTO_IPV6: i32 = 41;
    const IPV6_UNICAST_IF: i32 = 31;

    const VIRTUAL_KEYWORDS: &[&str] = &[
        "wintun",
        "wireguard",
        "quickq",
        "letsvpn",
        "clash",
        "mihomo",
        "sing-box",
        "singbox",
        "v2ray",
        "xray",
        "nekoray",
        "flclash",
        "tap-win",
        "tap-windows",
        "openvpn",
        "tailscale",
        "zerotier",
        "easytier",
        "vpn",
        "ppp",
        "wan miniport",
        "hyper-v",
        "vethernet",
        "wsl",
        "vmware",
        "virtualbox",
        "vbox",
        "virtual",
        "docker",
        "npcap",
        "loopback",
        "bluetooth",
        "teredo",
        "isatap",
    ];

    #[repr(C)]
    struct SockAddr {
        sa_family: u16,
        sa_data: [u8; 14],
    }

    #[repr(C)]
    struct SockAddrIn {
        sin_family: u16,
        sin_port: u16,
        sin_addr: [u8; 4],
        sin_zero: [u8; 8],
    }

    #[repr(C)]
    struct SockAddrIn6 {
        sin6_family: u16,
        sin6_port: u16,
        sin6_flowinfo: u32,
        sin6_addr: [u8; 16],
        sin6_scope_id: u32,
    }

    #[repr(C)]
    struct SocketAddress {
        lp_sockaddr: *const SockAddr,
        i_sockaddr_length: i32,
    }

    #[repr(C)]
    struct IpAdapterUnicastAddressLh {
        length: u32,
        flags: u32,
        next: *const IpAdapterUnicastAddressLh,
        address: SocketAddress,
        // remaining fields omitted
    }

    #[repr(C)]
    struct IpAdapterGatewayAddressLh {
        length: u32,
        reserved: u32,
        next: *const IpAdapterGatewayAddressLh,
        address: SocketAddress,
    }

    #[repr(C)]
    struct IpAdapterAddressesLh {
        length: u32,
        if_index: u32,
        next: *const IpAdapterAddressesLh,
        adapter_name: *const u8,
        first_unicast_address: *const IpAdapterUnicastAddressLh,
        first_anycast_address: *const std::ffi::c_void,
        first_multicast_address: *const std::ffi::c_void,
        first_dns_server_address: *const std::ffi::c_void,
        dns_suffix: *const u16,
        description: *const u16,
        friendly_name: *const u16,
        physical_address: [u8; 8],
        physical_address_length: u32,
        flags: u32,
        mtu: u32,
        if_type: u32,
        oper_status: u32,
        ipv6_if_index: u32,
        zone_indices: [u32; 16],
        first_prefix: *const std::ffi::c_void,
        transmit_link_speed: u64,
        receive_link_speed: u64,
        first_wins_server_address: *const std::ffi::c_void,
        first_gateway_address: *const IpAdapterGatewayAddressLh,
    }

    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetAdaptersAddresses(
            family: u32,
            flags: u32,
            reserved: *const std::ffi::c_void,
            adapter_addresses: *mut IpAdapterAddressesLh,
            size_pointer: *mut u32,
        ) -> u32;
    }

    #[link(name = "ws2_32")]
    extern "system" {
        fn setsockopt(
            s: usize,
            level: i32,
            optname: i32,
            optval: *const u8,
            optlen: i32,
        ) -> i32;
    }

    unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while *ptr.add(len) != 0 && len < 512 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }

    unsafe fn extract_ips(
        mut cur: *const IpAdapterUnicastAddressLh,
    ) -> (Option<Ipv4Addr>, Option<Ipv6Addr>) {
        let mut best_v4 = None;
        let mut best_v6 = None;
        while !cur.is_null() {
            let item = &*cur;
            cur = item.next;
            let sa = item.address.lp_sockaddr;
            if sa.is_null() {
                continue;
            }
            let family = (*sa).sa_family;
            if family == AF_INET && best_v4.is_none() {
                let sin = &*(sa as *const SockAddrIn);
                let ip = Ipv4Addr::from(sin.sin_addr);
                if !ip.is_unspecified() && !ip.is_loopback() && !ip.is_link_local() {
                    best_v4 = Some(ip);
                }
            } else if family == AF_INET6 && best_v6.is_none() {
                let sin6 = &*(sa as *const SockAddrIn6);
                let ip = Ipv6Addr::from(sin6.sin6_addr);
                let seg0 = ip.segments()[0];
                let is_global = !ip.is_unspecified()
                    && !ip.is_loopback()
                    && (seg0 & 0xffc0) != 0xfe80 // not link-local
                    && (seg0 & 0xfe00) != 0xfc00; // not ULA
                if is_global {
                    best_v6 = Some(ip);
                }
            }
        }
        (best_v4, best_v6)
    }

    fn detect_physical_nic_uncached() -> Option<PhysicalNic> {
        let mut buf_len: u32 = 32 * 1024;
        let mut buf = vec![0u8; buf_len as usize];
        let mut ret = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC,
                GAA_FLAG_INCLUDE_GATEWAYS,
                std::ptr::null(),
                buf.as_mut_ptr() as *mut IpAdapterAddressesLh,
                &mut buf_len,
            )
        };
        if ret == ERROR_BUFFER_OVERFLOW && buf_len > 0 {
            buf.resize(buf_len as usize, 0);
            ret = unsafe {
                GetAdaptersAddresses(
                    AF_UNSPEC,
                    GAA_FLAG_INCLUDE_GATEWAYS,
                    std::ptr::null(),
                    buf.as_mut_ptr() as *mut IpAdapterAddressesLh,
                    &mut buf_len,
                )
            };
        }
        if ret != 0 {
            return None;
        }

        let mut best: Option<(i32, PhysicalNic)> = None;
        let mut cur = buf.as_ptr() as *const IpAdapterAddressesLh;
        while !cur.is_null() {
            let info = unsafe { &*cur };
            cur = info.next;

            if info.oper_status != IF_OPER_STATUS_UP {
                continue;
            }
            if info.if_type != IF_TYPE_ETHERNET_CSMACD && info.if_type != IF_TYPE_IEEE80211 {
                continue;
            }
            if info.first_gateway_address.is_null() {
                continue;
            }

            let desc = unsafe { wide_ptr_to_string(info.description) }.to_ascii_lowercase();
            let friendly = unsafe { wide_ptr_to_string(info.friendly_name) }.to_ascii_lowercase();
            if VIRTUAL_KEYWORDS
                .iter()
                .any(|kw| desc.contains(kw) || friendly.contains(kw))
            {
                continue;
            }

            let (v4_opt, v6_opt) = unsafe { extract_ips(info.first_unicast_address) };
            let Some(ip) = v4_opt else {
                continue;
            };

            let mut score = if info.if_type == IF_TYPE_ETHERNET_CSMACD {
                100
            } else {
                50
            };
            if v6_opt.is_some() {
                score += 10;
            }
            let cand = PhysicalNic {
                index: info.if_index,
                ip,
                ipv6_index: info.ipv6_if_index,
                ipv6: v6_opt,
            };
            if best.map_or(true, |(s, _)| score > s) {
                best = Some((score, cand));
            }
        }
        best.map(|(_, nic)| nic)
    }

    static CACHE: Mutex<Option<(Instant, Option<PhysicalNic>)>> = Mutex::new(None);

    pub fn detect_physical_nic() -> Option<PhysicalNic> {
        if let Ok(mut guard) = CACHE.lock() {
            if let Some((ts, cached)) = *guard {
                if ts.elapsed() < Duration::from_secs(5) {
                    return cached;
                }
            }
            let nic = detect_physical_nic_uncached();
            *guard = Some((Instant::now(), nic));
            return nic;
        }
        detect_physical_nic_uncached()
    }

    pub fn set_ip_unicast_if(raw_socket: usize, if_index: u32) -> bool {
        let be = if_index.to_be().to_ne_bytes();
        let rc = unsafe { setsockopt(raw_socket, IPPROTO_IP, IP_UNICAST_IF, be.as_ptr(), 4) };
        rc == 0
    }

    pub fn set_ipv6_unicast_if(raw_socket: usize, if_index: u32) -> bool {
        let ne = if_index.to_ne_bytes();
        let rc = unsafe { setsockopt(raw_socket, IPPROTO_IPV6, IPV6_UNICAST_IF, ne.as_ptr(), 4) };
        rc == 0
    }
}

/// Returns the best active physical NIC (IPv4 + optional global IPv6), ignoring VPN/TUN adapters.
pub fn best_physical_nic() -> Option<PhysicalNic> {
    if !is_vpn_bypass_enabled() {
        return None;
    }
    #[cfg(windows)]
    {
        win::detect_physical_nic()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Apply `IP_UNICAST_IF` (IPv4) or `IPV6_UNICAST_IF` (IPv6) on a raw Windows socket handle
/// and return the physical local `SocketAddr` to bind to (preserving `addr.port()`).
pub fn apply_to_raw_socket(raw_socket: usize, addr: SocketAddr) -> SocketAddr {
    if !is_vpn_bypass_enabled() {
        return addr;
    }
    #[cfg(windows)]
    {
        match addr {
            SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
                if let Some(nic) = win::detect_physical_nic() {
                    if win::set_ip_unicast_if(raw_socket, nic.index) {
                        return SocketAddr::new(IpAddr::V4(nic.ip), v4.port());
                    }
                }
            }
            SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
                if let Some(nic) = win::detect_physical_nic() {
                    if let Some(ipv6) = nic.ipv6 {
                        if nic.ipv6_index != 0 && win::set_ipv6_unicast_if(raw_socket, nic.ipv6_index)
                        {
                            return SocketAddr::new(IpAddr::V6(ipv6), v6.port());
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let _ = raw_socket;
    addr
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exempt_destinations_detected() {
        assert!(is_exempt_destination("127.0.0.1".parse().unwrap()));
        assert!(is_exempt_destination("192.168.1.10".parse().unwrap()));
        assert!(is_exempt_destination("10.0.0.5".parse().unwrap()));
        assert!(is_exempt_destination("100.100.1.2".parse().unwrap())); // Tailscale CGNAT
        assert!(!is_exempt_destination("1.1.1.1".parse().unwrap()));
        assert!(!is_exempt_destination("2408:8207::1".parse().unwrap()));
    }

    #[test]
    fn detects_physical_nic() {
        let nic = best_physical_nic();
        println!("Detected physical NIC (dual-stack): {:?}", nic);
        #[cfg(windows)]
        assert!(nic.is_some(), "expected an active physical NIC on Windows");
    }
}
