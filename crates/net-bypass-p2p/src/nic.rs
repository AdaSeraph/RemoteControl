use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum NicError {
    #[error("Failed to enumerate network interfaces: {0}")]
    EnumerationFailed(String),
    #[error("No suitable active physical network interface found")]
    NoPhysicalInterfaceFound,
    #[error("Requested network interface '{0}' not found or has no usable IPv4 address")]
    InterfaceNotFound(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InterfaceKind {
    Ethernet,
    Wifi,
    Tunnel,
    Loopback,
    Virtual,
    Other(u32),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkInterface {
    /// OS interface index (used for IP_UNICAST_IF on Windows, IP_BOUND_IF on macOS)
    pub index: u32,
    /// Friendly/OS name (e.g., "Ethernet", "WLAN", "en0", "eth0")
    pub name: String,
    /// Hardware/driver description (Windows adapter description, or same as name on Unix)
    pub description: String,
    pub kind: InterfaceKind,
    pub is_up: bool,
    pub ipv4_addrs: Vec<Ipv4Addr>,
    pub ipv6_addrs: Vec<Ipv6Addr>,
    pub gateways: Vec<IpAddr>,
    pub is_virtual_or_vpn: bool,
    pub virtual_reason: Option<String>,
    /// Higher is better for physical-NIC VPN bypass selection
    pub priority_score: i32,
}

impl NetworkInterface {
    /// Returns the first non-loopback, non-link-local IPv4 address if available.
    pub fn primary_ipv4(&self) -> Option<Ipv4Addr> {
        self.ipv4_addrs
            .iter()
            .copied()
            .find(|ip| !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified())
    }

    /// Returns the first globally routable unicast IPv6 address (2000::/3) if available.
    /// Critical for direct P2P hole-punching on home/mobile networks behind symmetric IPv4 NAT.
    pub fn primary_global_ipv6(&self) -> Option<Ipv6Addr> {
        self.ipv6_addrs.iter().copied().find(|ip| {
            !ip.is_loopback()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && (ip.segments()[0] & 0xe000) == 0x2000
        })
    }

    /// Returns true if this interface has at least one IPv4 default gateway.
    pub fn has_ipv4_gateway(&self) -> bool {
        self.gateways
            .iter()
            .any(|gw| matches!(gw, IpAddr::V4(v4) if !v4.is_unspecified()))
    }
}

/// Known keywords indicating VPN, TUN/TAP, proxy, hypervisor, or virtual adapters.
const VIRTUAL_KEYWORDS: &[&str] = &[
    "wintun",
    "wireguard",
    "clash",
    "mihomo",
    "sing-box",
    "singbox",
    "v2ray",
    "xray",
    "nekoray",
    "flclash",
    "clash meta",
    "surge",
    "shadowrocket",
    "tap-windows",
    "tap-win",
    "openvpn",
    "tailscale",
    "zerotier",
    "easytier",
    "utun",
    "tun0",
    "tun1",
    "wg0",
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
    "6to4",
    "gameviewer",
    "uu ",
    "uu-",
    "radmin",
    "hamachi",
];

pub fn classify_virtual_adapter(
    name: &str,
    description: &str,
    kind: InterfaceKind,
) -> (bool, Option<String>) {
    match kind {
        InterfaceKind::Tunnel => return (true, Some("Interface type is Tunnel".to_string())),
        InterfaceKind::Loopback => return (true, Some("Interface type is Loopback".to_string())),
        InterfaceKind::Virtual => return (true, Some("Interface type is Virtual".to_string())),
        _ => {}
    }

    let combined = format!("{} {}", name.to_lowercase(), description.to_lowercase());
    for kw in VIRTUAL_KEYWORDS {
        if combined.contains(kw) {
            return (true, Some(format!("Matched virtual/VPN keyword: '{kw}'")));
        }
    }

    // Unix-style virtual prefixes: require either exact match or digits/dash/underscore suffix
    // so English Windows names like "Local Area Connection" never false-match "lo"!
    let name_lower = name.trim().to_lowercase();
    if name_lower == "meta" {
        return (true, Some("Matched virtual/VPN adapter name: 'meta'".to_string()));
    }
    for prefix in [
        "utun", "tun", "tap", "wg", "zt", "ts", "docker", "br-", "veth", "lo", "awdl", "llw",
        "virbr",
    ] {
        if let Some(rest) = name_lower.strip_prefix(prefix)
            && (rest.is_empty()
                || rest
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == '-' || c == '_'))
            {
                return (
                    true,
                    Some(format!("Matched virtual interface prefix: '{prefix}'")),
                );
            }
    }
    if name_lower == "bridge" || name_lower.starts_with("bridge0") {
        return (
            true,
            Some("Matched virtual interface prefix: 'bridge'".to_string()),
        );
    }

    (false, None)
}

pub fn compute_priority_score(nic: &NetworkInterface) -> i32 {
    if !nic.is_up || nic.primary_ipv4().is_none() {
        return -1000;
    }

    let mut score = 0;
    if nic.is_virtual_or_vpn {
        score -= 500;
    } else {
        score += 100;
    }

    match nic.kind {
        InterfaceKind::Ethernet => score += 50,
        InterfaceKind::Wifi => score += 35,
        _ => {}
    }

    if nic.has_ipv4_gateway() {
        score += 40;
    }

    // Prefer RFC1918 private LAN addresses (typical physical router DHCP)
    if let Some(ip) = nic.primary_ipv4()
        && ip.is_private() {
            score += 10;
        }

    score
}

/// Lists all network interfaces sorted by `priority_score` descending.
pub fn list_network_interfaces() -> Result<Vec<NetworkInterface>, NicError> {
    let mut nics = platform::enumerate_interfaces()?;
    for nic in &mut nics {
        nic.priority_score = compute_priority_score(nic);
    }
    nics.sort_by(|a, b| {
        b.priority_score
            .cmp(&a.priority_score)
            .then_with(|| a.index.cmp(&b.index))
    });
    Ok(nics)
}

/// Automatically selects the best active physical network interface (Ethernet preferred over Wi-Fi).
pub fn select_best_physical_nic() -> Result<NetworkInterface, NicError> {
    let nics = list_network_interfaces()?;
    nics.into_iter()
        .find(|n| n.is_up && !n.is_virtual_or_vpn && n.primary_ipv4().is_some())
        .ok_or(NicError::NoPhysicalInterfaceFound)
}

/// Finds a specific network interface by exact name, substring match, or numeric index.
pub fn find_nic_by_selector(selector: &str) -> Result<NetworkInterface, NicError> {
    let nics = list_network_interfaces()?;
    if let Ok(idx) = selector.parse::<u32>()
        && let Some(nic) = nics
            .iter()
            .find(|n| n.index == idx && n.primary_ipv4().is_some())
        {
            return Ok(nic.clone());
        }
    let lower = selector.to_lowercase();
    nics.into_iter()
        .find(|n| {
            n.primary_ipv4().is_some()
                && (n.name.to_lowercase() == lower
                    || n.name.to_lowercase().contains(&lower)
                    || n.description.to_lowercase().contains(&lower))
        })
        .ok_or_else(|| NicError::InterfaceNotFound(selector.to_string()))
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_INCLUDE_GATEWAYS, GetAdaptersAddresses, IF_TYPE_ETHERNET_CSMACD,
        IF_TYPE_IEEE80211, IF_TYPE_PROP_VIRTUAL, IF_TYPE_SOFTWARE_LOOPBACK, IF_TYPE_TUNNEL,
        IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6,
    };

    unsafe fn sockaddr_to_ip(sa: *const SOCKADDR) -> Option<IpAddr> {
        if sa.is_null() {
            return None;
        }
        let family = unsafe { (*sa).sa_family };
        if family == AF_INET {
            let sin = unsafe { &*(sa as *const SOCKADDR_IN) };
            let bytes = unsafe { sin.sin_addr.S_un.S_addr }.to_ne_bytes();
            Some(IpAddr::V4(Ipv4Addr::from(bytes)))
        } else if family == AF_INET6 {
            let sin6 = unsafe { &*(sa as *const SOCKADDR_IN6) };
            let bytes = unsafe { sin6.sin6_addr.u.Byte };
            Some(IpAddr::V6(Ipv6Addr::from(bytes)))
        } else {
            None
        }
    }

    pub fn enumerate_interfaces() -> Result<Vec<NetworkInterface>, NicError> {
        let flags = GAA_FLAG_INCLUDE_GATEWAYS;
        let mut buf_len: u32 = 15 * 1024;
        let mut buf: Vec<u8> = vec![0; buf_len as usize];

        let mut ret = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC.0 as u32,
                flags,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut buf_len,
            )
        };

        if ret == ERROR_BUFFER_OVERFLOW.0 {
            buf.resize(buf_len as usize, 0);
            ret = unsafe {
                GetAdaptersAddresses(
                    AF_UNSPEC.0 as u32,
                    flags,
                    None,
                    Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                    &mut buf_len,
                )
            };
        }

        if ret != ERROR_SUCCESS.0 {
            return Err(NicError::EnumerationFailed(format!(
                "GetAdaptersAddresses failed with error code {ret}"
            )));
        }

        let mut results = Vec::new();
        let mut current = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;

        while !current.is_null() {
            let adapter = unsafe { &*current };
            let index = unsafe { adapter.Anonymous1.Anonymous.IfIndex };
            let name = unsafe { adapter.FriendlyName.to_string() }.unwrap_or_default();
            let description = unsafe { adapter.Description.to_string() }.unwrap_or_default();
            let is_up = adapter.OperStatus == IfOperStatusUp;

            let kind = match adapter.IfType {
                IF_TYPE_ETHERNET_CSMACD => InterfaceKind::Ethernet,
                IF_TYPE_IEEE80211 => InterfaceKind::Wifi,
                IF_TYPE_TUNNEL => InterfaceKind::Tunnel,
                IF_TYPE_SOFTWARE_LOOPBACK => InterfaceKind::Loopback,
                IF_TYPE_PROP_VIRTUAL => InterfaceKind::Virtual,
                other => InterfaceKind::Other(other),
            };

            let mut ipv4_addrs = Vec::new();
            let mut ipv6_addrs = Vec::new();
            let mut unicast = adapter.FirstUnicastAddress;
            while !unicast.is_null() {
                let u = unsafe { &*unicast };
                if let Some(ip) = unsafe { sockaddr_to_ip(u.Address.lpSockaddr) } {
                    match ip {
                        IpAddr::V4(v4) => ipv4_addrs.push(v4),
                        IpAddr::V6(v6) => ipv6_addrs.push(v6),
                    }
                }
                unicast = u.Next;
            }

            let mut gateways = Vec::new();
            let mut gw = adapter.FirstGatewayAddress;
            while !gw.is_null() {
                let g = unsafe { &*gw };
                if let Some(ip) = unsafe { sockaddr_to_ip(g.Address.lpSockaddr) } {
                    gateways.push(ip);
                }
                gw = g.Next;
            }

            let (is_virtual_or_vpn, virtual_reason) =
                classify_virtual_adapter(&name, &description, kind);

            results.push(NetworkInterface {
                index,
                name,
                description,
                kind,
                is_up,
                ipv4_addrs,
                ipv6_addrs,
                gateways,
                is_virtual_or_vpn,
                virtual_reason,
                priority_score: 0,
            });

            current = adapter.Next;
        }

        Ok(results)
    }
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::collections::BTreeMap;
    use std::ffi::CStr;

    pub fn enumerate_interfaces() -> Result<Vec<NetworkInterface>, NicError> {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if unsafe { libc::getifaddrs(&mut ifap) } != 0 {
            return Err(NicError::EnumerationFailed(
                std::io::Error::last_os_error().to_string(),
            ));
        }

        let mut map: BTreeMap<String, NetworkInterface> = BTreeMap::new();
        let mut cur = ifap;
        while !cur.is_null() {
            let ifa = unsafe { &*cur };
            if !ifa.ifa_name.is_null() {
                let name = unsafe { CStr::from_ptr(ifa.ifa_name) }
                    .to_string_lossy()
                    .into_owned();
                let is_up = (ifa.ifa_flags as i32 & libc::IFF_UP) != 0
                    && (ifa.ifa_flags as i32 & libc::IFF_RUNNING) != 0;
                let is_loopback = (ifa.ifa_flags as i32 & libc::IFF_LOOPBACK) != 0;
                let index = unsafe { libc::if_nametoindex(ifa.ifa_name) };

                let kind = if is_loopback {
                    InterfaceKind::Loopback
                } else if name.starts_with("en") || name.starts_with("eth") || name.starts_with("eno")
                {
                    InterfaceKind::Ethernet
                } else if name.starts_with("wl") {
                    InterfaceKind::Wifi
                } else {
                    InterfaceKind::Other(0)
                };

                let entry = map.entry(name.clone()).or_insert_with(|| {
                    let (is_virtual_or_vpn, virtual_reason) =
                        classify_virtual_adapter(&name, &name, kind);
                    NetworkInterface {
                        index,
                        name: name.clone(),
                        description: name.clone(),
                        kind,
                        is_up,
                        ipv4_addrs: Vec::new(),
                        ipv6_addrs: Vec::new(),
                        gateways: Vec::new(),
                        is_virtual_or_vpn,
                        virtual_reason,
                        priority_score: 0,
                    }
                });

                if !ifa.ifa_addr.is_null() {
                    let family = unsafe { (*ifa.ifa_addr).sa_family as i32 };
                    if family == libc::AF_INET {
                        let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                        let v4 = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                        if !entry.ipv4_addrs.contains(&v4) {
                            entry.ipv4_addrs.push(v4);
                        }
                    } else if family == libc::AF_INET6 {
                        let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
                        let v6 = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                        if !entry.ipv6_addrs.contains(&v6) {
                            entry.ipv6_addrs.push(v6);
                        }
                    }
                }
            }
            cur = ifa.ifa_next;
        }

        unsafe { libc::freeifaddrs(ifap) };
        Ok(map.into_values().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_vpn_and_tun_adapters_as_virtual() {
        let (is_v, _) = classify_virtual_adapter(
            "Meta",
            "Wintun Userspace Tunnel",
            InterfaceKind::Other(53),
        );
        assert!(is_v);

        let (is_v, _) = classify_virtual_adapter(
            "Clash",
            "Mihomo TUN Adapter",
            InterfaceKind::Ethernet,
        );
        assert!(is_v);

        let (is_v, _) = classify_virtual_adapter(
            "Ethernet",
            "Realtek PCIe 2.5GbE Family Controller",
            InterfaceKind::Ethernet,
        );
        assert!(!is_v);

        let (is_v, _) = classify_virtual_adapter(
            "Local Area Connection",
            "Intel(R) Ethernet Connection (14) I219-V",
            InterfaceKind::Ethernet,
        );
        assert!(!is_v, "English Windows Local Area Connection must not match 'lo'");

        let (is_v, _) = classify_virtual_adapter("lo0", "lo0", InterfaceKind::Other(0));
        assert!(is_v);
    }

    #[test]
    fn ranks_physical_ethernet_above_wifi_and_vpn() {
        let eth = NetworkInterface {
            index: 1,
            name: "Ethernet".into(),
            description: "Intel I225-V".into(),
            kind: InterfaceKind::Ethernet,
            is_up: true,
            ipv4_addrs: vec![Ipv4Addr::new(192, 168, 1, 100)],
            ipv6_addrs: vec![],
            gateways: vec![IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))],
            is_virtual_or_vpn: false,
            virtual_reason: None,
            priority_score: 0,
        };
        let wifi = NetworkInterface {
            index: 2,
            name: "WLAN".into(),
            description: "Intel Wi-Fi 6E".into(),
            kind: InterfaceKind::Wifi,
            is_up: true,
            ipv4_addrs: vec![Ipv4Addr::new(192, 168, 1, 101)],
            ipv6_addrs: vec![],
            gateways: vec![IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))],
            is_virtual_or_vpn: false,
            virtual_reason: None,
            priority_score: 0,
        };
        let vpn = NetworkInterface {
            index: 3,
            name: "Clash".into(),
            description: "Wintun Userspace Tunnel".into(),
            kind: InterfaceKind::Tunnel,
            is_up: true,
            ipv4_addrs: vec![Ipv4Addr::new(198, 18, 0, 1)],
            ipv6_addrs: vec![],
            gateways: vec![IpAddr::V4(Ipv4Addr::new(198, 18, 0, 2))],
            is_virtual_or_vpn: true,
            virtual_reason: Some("Wintun".into()),
            priority_score: 0,
        };

        assert!(compute_priority_score(&eth) > compute_priority_score(&wifi));
        assert!(compute_priority_score(&wifi) > compute_priority_score(&vpn));
    }
}
