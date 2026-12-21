//! Automatic physical-NIC binding on Windows (IPv4 + IPv6 dual-stack via `GetAdaptersAddresses`)
//! to bypass active global VPN / TUN adapters (e.g. QuickQ, Clash TUN, v2rayN TUN, WireGuard,
//! OpenVPN) without requiring administrator privileges or manual routing table edits.
//!
//! Improvements over legacy `GetAdaptersInfo`:
//! - Strictly checks `OperStatus == IfOperStatusUp` (ignores disconnected adapters).
//! - Checks `DadState == IpDadStatePreferred (4)` before selecting any unicast address.
//! - Supports IPv4-only, IPv6-only, and dual-stack physical NICs (`IP_UNICAST_IF` / `IPV6_UNICAST_IF`).
//! - Exempts private/CGNAT/ULA destinations (`10/8`, `172.16/12`, `192.168/16`, `100.64/10`, `fc00::/7`)
//!   so self-hosted servers inside Tailscale/ZeroTier/corporate VPNs remain reachable.
//! - Respects UI setting `remoto-vpn-bypass` (`"N"` disables bypass completely).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub const IP_DAD_STATE_PREFERRED: u32 = 4;

const IF_OPER_STATUS_UP: u32 = 1;
const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
const IF_TYPE_IEEE80211: u32 = 71;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalNic {
    pub index: u32,
    pub ip: Ipv4Addr,
    pub ipv6_index: u32,
    pub ipv6: Option<Ipv6Addr>,
}

impl PhysicalNic {
    pub fn ipv4(&self) -> Option<Ipv4Addr> {
        (!self.ip.is_unspecified()).then_some(self.ip)
    }

    pub fn has_ipv4(&self) -> bool {
        !self.ip.is_unspecified()
    }
}

#[derive(Debug, Clone)]
struct AdapterCandidate {
    if_index: u32,
    ipv6_if_index: u32,
    if_type: u32,
    oper_status: u32,
    has_gateway: bool,
    desc_lower: String,
    friendly_lower: String,
    v4: Option<Ipv4Addr>,
    v6: Option<Ipv6Addr>,
}

fn is_valid_unicast_v4(ip: Ipv4Addr, dad_state: Option<u32>) -> bool {
    if let Some(dad) = dad_state {
        if dad != IP_DAD_STATE_PREFERRED {
            return false;
        }
    }
    !ip.is_unspecified() && !ip.is_loopback() && !ip.is_link_local()
}

fn is_valid_unicast_v6(ip: Ipv6Addr, dad_state: Option<u32>) -> bool {
    if let Some(dad) = dad_state {
        if dad != IP_DAD_STATE_PREFERRED {
            return false;
        }
    }
    let seg0 = ip.segments()[0];
    !ip.is_unspecified()
        && !ip.is_loopback()
        && (seg0 & 0xffc0) != 0xfe80 // not link-local
        && (seg0 & 0xfe00) != 0xfc00 // not ULA
        && (seg0 & 0xff00) != 0xff00 // not multicast
}

fn is_virtual_adapter_name(desc_lower: &str, friendly_lower: &str) -> bool {
    VIRTUAL_KEYWORDS
        .iter()
        .any(|kw| desc_lower.contains(kw) || friendly_lower.contains(kw))
}

fn select_best_physical_nic(
    candidates: impl IntoIterator<Item = AdapterCandidate>,
) -> Option<PhysicalNic> {
    let mut best: Option<(i32, PhysicalNic)> = None;
    for c in candidates {
        if c.oper_status != IF_OPER_STATUS_UP {
            continue;
        }
        if c.if_type != IF_TYPE_ETHERNET_CSMACD && c.if_type != IF_TYPE_IEEE80211 {
            continue;
        }
        if !c.has_gateway {
            continue;
        }
        if is_virtual_adapter_name(&c.desc_lower, &c.friendly_lower) {
            continue;
        }
        if c.v4.is_none() && c.v6.is_none() {
            continue;
        }
        let v6_idx = if c.ipv6_if_index != 0 {
            c.ipv6_if_index
        } else {
            c.if_index
        };
        if c.v4.is_none() && v6_idx == 0 {
            continue;
        }

        let mut score = if c.if_type == IF_TYPE_ETHERNET_CSMACD {
            100
        } else {
            50
        };
        if c.v4.is_some() {
            score += 20;
        }
        if c.v6.is_some() {
            score += 10;
        }
        let cand = PhysicalNic {
            index: if c.v4.is_some() { c.if_index } else { 0 },
            ip: c.v4.unwrap_or(Ipv4Addr::UNSPECIFIED),
            ipv6_index: if c.v6.is_some() { v6_idx } else { 0 },
            ipv6: c.v6,
        };
        if best.map_or(true, |(s, _)| score > s) {
            best = Some((score, cand));
        }
    }
    best.map(|(_, nic)| nic)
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
    use super::{
        is_valid_unicast_v4, is_valid_unicast_v6, select_best_physical_nic, AdapterCandidate,
        PhysicalNic,
    };
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    const AF_UNSPEC: u32 = 0;
    const AF_INET: u16 = 2;
    const AF_INET6: u16 = 23;
    const GAA_FLAG_INCLUDE_GATEWAYS: u32 = 0x0080;
    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    const IPPROTO_IP: i32 = 0;
    const IP_UNICAST_IF: i32 = 31;
    const IPPROTO_IPV6: i32 = 41;
    const IPV6_UNICAST_IF: i32 = 31;

    #[repr(C)]
    pub(super) struct SockAddr {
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
    pub(super) struct SocketAddress {
        lp_sockaddr: *const SockAddr,
        i_sockaddr_length: i32,
    }

    #[repr(C)]
    pub(super) struct IpAdapterUnicastAddressLh {
        pub length: u32,
        pub flags: u32,
        pub next: *const IpAdapterUnicastAddressLh,
        pub address: SocketAddress,
        pub prefix_origin: u32,
        pub suffix_origin: u32,
        pub dad_state: u32,
        pub valid_lifetime: u32,
        pub preferred_lifetime: u32,
        pub lease_lifetime: u32,
        pub on_link_prefix_length: u8,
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
        let min_dad_len =
            std::mem::offset_of!(IpAdapterUnicastAddressLh, dad_state) + std::mem::size_of::<u32>();
        let mut best_v4 = None;
        let mut best_v6 = None;
        while !cur.is_null() {
            let item = &*cur;
            cur = item.next;
            let sa = item.address.lp_sockaddr;
            if sa.is_null() {
                continue;
            }
            let dad_state = if (item.length as usize) >= min_dad_len {
                Some(item.dad_state)
            } else {
                None
            };
            let family = (*sa).sa_family;
            if family == AF_INET && best_v4.is_none() {
                let sin = &*(sa as *const SockAddrIn);
                let ip = Ipv4Addr::from(sin.sin_addr);
                if is_valid_unicast_v4(ip, dad_state) {
                    best_v4 = Some(ip);
                }
            } else if family == AF_INET6 && best_v6.is_none() {
                let sin6 = &*(sa as *const SockAddrIn6);
                let ip = Ipv6Addr::from(sin6.sin6_addr);
                if is_valid_unicast_v6(ip, dad_state) {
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

        let mut candidates = Vec::new();
        let mut cur = buf.as_ptr() as *const IpAdapterAddressesLh;
        while !cur.is_null() {
            let info = unsafe { &*cur };
            cur = info.next;

            let desc_lower = unsafe { wide_ptr_to_string(info.description) }.to_ascii_lowercase();
            let friendly_lower =
                unsafe { wide_ptr_to_string(info.friendly_name) }.to_ascii_lowercase();
            let (v4, v6) = unsafe { extract_ips(info.first_unicast_address) };
            candidates.push(AdapterCandidate {
                if_index: info.if_index,
                ipv6_if_index: info.ipv6_if_index,
                if_type: info.if_type,
                oper_status: info.oper_status,
                has_gateway: !info.first_gateway_address.is_null(),
                desc_lower,
                friendly_lower,
                v4,
                v6,
            });
        }
        select_best_physical_nic(candidates)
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

/// Returns the best active physical NIC (IPv4-only, IPv6-only, or dual-stack), ignoring VPN/TUN adapters.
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
                    if !nic.ip.is_unspecified()
                        && nic.index != 0
                        && win::set_ip_unicast_if(raw_socket, nic.index)
                    {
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

    fn base_candidate() -> AdapterCandidate {
        AdapterCandidate {
            if_index: 12,
            ipv6_if_index: 12,
            if_type: IF_TYPE_ETHERNET_CSMACD,
            oper_status: IF_OPER_STATUS_UP,
            has_gateway: true,
            desc_lower: "intel(r) ethernet controller".to_string(),
            friendly_lower: "ethernet".to_string(),
            v4: None,
            v6: None,
        }
    }

    #[test]
    fn exempt_destinations_detected() {
        assert!(is_exempt_destination("127.0.0.1".parse().unwrap()));
        assert!(is_exempt_destination("192.168.1.10".parse().unwrap()));
        assert!(is_exempt_destination("10.0.0.5".parse().unwrap()));
        assert!(is_exempt_destination("100.100.1.2".parse().unwrap())); // Tailscale CGNAT
        assert!(is_exempt_destination("::1".parse().unwrap()));
        assert!(is_exempt_destination("fd00::1".parse().unwrap()));
        assert!(is_exempt_destination("fe80::1".parse().unwrap()));
        assert!(!is_exempt_destination("1.1.1.1".parse().unwrap()));
        assert!(!is_exempt_destination("2408:8207::1".parse().unwrap()));
    }

    #[test]
    fn selects_ipv6_only_physical_nic() {
        let mut c = base_candidate();
        let v6: Ipv6Addr = "2408:8207:100::42".parse().unwrap();
        c.v4 = None;
        c.v6 = Some(v6);

        let nic = select_best_physical_nic([c]).expect("IPv6-only physical NIC should be selected");
        assert_eq!(nic.ipv4(), None);
        assert!(!nic.has_ipv4());
        assert_eq!(nic.ip, Ipv4Addr::UNSPECIFIED);
        assert_eq!(nic.index, 0);
        assert_eq!(nic.ipv6, Some(v6));
        assert_eq!(nic.ipv6_index, 12);
    }

    #[test]
    fn prefers_dual_stack_and_ethernet_over_single_stack_or_wifi() {
        let mut wifi_dual = base_candidate();
        wifi_dual.if_index = 20;
        wifi_dual.ipv6_if_index = 20;
        wifi_dual.if_type = IF_TYPE_IEEE80211;
        wifi_dual.desc_lower = "intel wi-fi 6".to_string();
        wifi_dual.v4 = Some("192.168.1.50".parse().unwrap());
        wifi_dual.v6 = Some("2408:8207::50".parse().unwrap());

        let mut eth_v6_only = base_candidate();
        eth_v6_only.if_index = 10;
        eth_v6_only.ipv6_if_index = 10;
        eth_v6_only.v4 = None;
        eth_v6_only.v6 = Some("2408:8207::10".parse().unwrap());

        let nic = select_best_physical_nic([wifi_dual.clone(), eth_v6_only.clone()]).unwrap();
        assert_eq!(nic.ipv6_index, 10);
        assert_eq!(nic.ipv4(), None);

        let mut eth_dual = eth_v6_only;
        eth_dual.v4 = Some("192.168.1.10".parse().unwrap());
        let nic2 = select_best_physical_nic([wifi_dual, eth_dual]).unwrap();
        assert_eq!(nic2.index, 10);
        assert_eq!(nic2.ipv4(), Some("192.168.1.10".parse().unwrap()));
    }

    #[test]
    fn rejects_non_preferred_dad_state_addresses() {
        let v4: Ipv4Addr = "192.168.1.25".parse().unwrap();
        let v6: Ipv6Addr = "2408:8207::25".parse().unwrap();

        for bad_dad in [0u32, 1, 2, 3] {
            assert!(!is_valid_unicast_v4(v4, Some(bad_dad)));
            assert!(!is_valid_unicast_v6(v6, Some(bad_dad)));
        }
        assert!(is_valid_unicast_v4(v4, Some(IP_DAD_STATE_PREFERRED)));
        assert!(is_valid_unicast_v6(v6, Some(IP_DAD_STATE_PREFERRED)));
        assert!(!is_valid_unicast_v6(
            "fe80::1".parse().unwrap(),
            Some(IP_DAD_STATE_PREFERRED)
        ));
        assert!(!is_valid_unicast_v6(
            "fd12::1".parse().unwrap(),
            Some(IP_DAD_STATE_PREFERRED)
        ));
        assert!(!is_valid_unicast_v4(
            "169.254.1.2".parse().unwrap(),
            Some(IP_DAD_STATE_PREFERRED)
        ));
    }

    #[test]
    fn rejects_virtual_and_inactive_or_gatewayless_adapters() {
        let mut vpn = base_candidate();
        vpn.desc_lower = "wintun userspace tunnel".to_string();
        vpn.v4 = Some("10.0.0.2".parse().unwrap());

        let mut down = base_candidate();
        down.oper_status = 2;
        down.v4 = Some("192.168.1.2".parse().unwrap());

        let mut no_gw = base_candidate();
        no_gw.has_gateway = false;
        no_gw.v6 = Some("2408:8207::2".parse().unwrap());

        assert_eq!(select_best_physical_nic([vpn, down, no_gw]), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_unicast_struct_abi_layout() {
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(
                std::mem::offset_of!(win::IpAdapterUnicastAddressLh, dad_state),
                40
            );
            assert_eq!(std::mem::size_of::<win::IpAdapterUnicastAddressLh>(), 64);
        }
        #[cfg(target_pointer_width = "32")]
        {
            assert_eq!(
                std::mem::offset_of!(win::IpAdapterUnicastAddressLh, dad_state),
                24
            );
        }
    }

    #[test]
    fn detects_physical_nic() {
        let nic = best_physical_nic();
        println!("Detected physical NIC (dual-stack): {:?}", nic);
        if let Some(nic) = nic {
            assert!(
                nic.ipv4().is_some() || nic.ipv6.is_some(),
                "detected NIC must expose at least one preferred unicast IP"
            );
            if nic.ipv4().is_some() {
                assert_ne!(nic.index, 0);
            }
            if nic.ipv6.is_some() {
                assert_ne!(nic.ipv6_index, 0);
            }
        } else if cfg!(windows) && std::env::var_os("CI").is_none() {
            panic!("expected an active physical NIC on Windows");
        }
    }
}
