use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use video_zerocopy::{QualityPreset, VideoCodec};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CloseBehavior {
    #[default]
    Ask,
    MinimizeToTray,
    Quit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// Personal sync passphrase; empty on first launch to trigger the clean welcome screen.
    pub passphrase: String,
    /// Permanent 9-digit device code (100_000_000..=999_999_999)
    pub device_code: u32,
    /// Friendly display name shown on device cards
    pub device_name: String,
    /// Automatic duplex mode: allow this PC to be controlled when app is open
    pub allow_remote_control: bool,
    /// Allow remote clients to transfer files into Downloads\RemotoControl (security toggle)
    #[serde(default = "default_true")]
    pub allow_file_transfer: bool,
    /// Optional custom unattended password (if empty, derived securely from passphrase)
    pub unattended_password: String,
    pub quality_preset: QualityPreset,
    pub codec: VideoCodec,
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub bypass_vpn: bool,
    pub gamepad_enabled: bool,
    pub autostart: bool,
    /// Behavior when clicking window close (×): Ask, MinimizeToTray, or Quit
    #[serde(default)]
    pub close_behavior: CloseBehavior,
    /// UU-style Super Screen: collapse multi-monitor host to 1 screen on connect (default OFF to never blank physical monitors unexpectedly)
    #[serde(default)]
    pub super_screen_auto_single: bool,
    /// Custom self-hosted or community EasyTier bootstrap/relay server URI (e.g. "1.2.3.4:11010" or "tcp://1.2.3.4:11010")
    #[serde(default)]
    pub custom_relay_server: String,
    /// Relay Server Key (RustDesk-style server authentication key so unauthorized clients cannot freeload the relay)
    #[serde(default)]
    pub relay_server_key: String,
    /// Dark mode UI theme toggle
    #[serde(default)]
    pub dark_mode: bool,
    /// Host-side auto privacy curtain: automatically blank physical monitors when remotely controlled
    #[serde(default)]
    pub auto_privacy_on_controlled: bool,
    /// Optional custom auto-update manifest URL (e.g. "https://your-server.example/latest.json")
    #[serde(default)]
    pub update_manifest_url: String,
    /// Optional GitHub Personal Access Token for private repository auto-updates
    #[serde(default)]
    pub update_github_token: String,
    #[serde(default)]
    pub recent_connections: Vec<String>,
    #[serde(default)]
    pub favorite_connections: Vec<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        let mut rng = rand::thread_rng();
        let code: u32 = rng.gen_range(100_000_000..=999_999_999);
        let device_name =
            std::env::var("COMPUTERNAME").unwrap_or_else(|_| format!("PC-{}", code % 10000));
        Self {
            passphrase: String::new(),
            device_code: code,
            device_name,
            allow_remote_control: true,
            allow_file_transfer: true,
            unattended_password: String::new(),
            quality_preset: QualityPreset::GamingHighBitrate,
            codec: VideoCodec::H264,
            fps: 120,
            bitrate_mbps: 50,
            bypass_vpn: true,
            gamepad_enabled: true,
            autostart: false,
            close_behavior: CloseBehavior::Ask,
            super_screen_auto_single: false,
            custom_relay_server: option_env!("REMOTO_DEFAULT_RELAY")
                .unwrap_or("")
                .to_string(),
            relay_server_key: option_env!("REMOTO_DEFAULT_RELAY_KEY")
                .unwrap_or("")
                .to_string(),
            dark_mode: false,
            auto_privacy_on_controlled: false,
            update_manifest_url: option_env!("REMOTO_DEFAULT_UPDATE_URL")
                .unwrap_or("")
                .to_string(),
            update_github_token: String::new(),
            recent_connections: Vec::new(),
            favorite_connections: Vec::new(),
        }
    }
}

impl AppConfig {
    pub fn config_path() -> PathBuf {
        let base = std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."));
        base.join("RemotoControl").join("config.toml")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(content) = std::fs::read_to_string(&path)
            && let Ok(cfg) = toml::from_str::<AppConfig>(&content) {
                return cfg;
            }
        let cfg = Self::default();
        let _ = cfg.save();
        cfg
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let content = toml::to_string_pretty(self)?;
        std::fs::write(path, content)?;
        Ok(())
    }

    pub fn formatted_device_code(&self) -> String {
        format_device_code(self.device_code)
    }

    pub fn virtual_ip(&self) -> Ipv4Addr {
        virtual_ipv4_for_code(self.device_code)
    }

    pub fn smoltcp_proxy_ip(&self) -> Ipv4Addr {
        smoltcp_proxy_ipv4_for_code(self.device_code)
    }

    pub fn effective_password(&self) -> String {
        if !self.unattended_password.trim().is_empty() {
            self.unattended_password.trim().to_string()
        } else {
            self.passphrase.trim().to_string()
        }
    }

    /// Short hash tag of the personal passphrase so "My Devices" only shows your own PCs.
    pub fn group_tag(&self) -> String {
        derive_hex(&format!("grp:{}", self.passphrase.trim()), 8)
    }

    /// Per-passphrase + per-relay-key isolated EasyTier mesh identity.
    /// When `relay_server_key` is set, the network name carries a cryptographic `key_tag` prefix
    /// (`rmctrl-<key_tag>-<pw_hash>`) that must match the server's `--relay-network-whitelist`,
    /// preventing unauthorized clients from using the relay server (RustDesk-style server Key auth).
    pub fn mesh_identity(&self) -> (String, String) {
        let pw = self.passphrase.trim();
        let rk = self.relay_server_key.trim();
        let net_name = if rk.is_empty() {
            format!("rmctrl-{}", derive_hex(&format!("et-net-v2:{pw}"), 16))
        } else {
            let key_tag = derive_hex(&format!("remoto-relay-key:{rk}"), 12);
            format!(
                "rmctrl-{key_tag}-{}",
                derive_hex(&format!("et-net-v2:{pw}"), 16)
            )
        };
        let net_secret = derive_hex(&format!("et-sec-v2:{pw}"), 32);
        (net_name, net_secret)
    }

    /// Computes an authenticated MAC for LAN UDP discovery beacons so spoofing is impossible.
    pub fn lan_beacon_mac(&self, device_code: u32, lan_ip: Ipv4Addr, port: u16) -> String {
        derive_hex(
            &format!(
                "lan-mac-v2:{}:{}:{}:{}",
                self.passphrase.trim(),
                device_code,
                lan_ip,
                port
            ),
            24,
        )
    }
}

pub fn format_device_code(code: u32) -> String {
    let s = format!("{:09}", code);
    format!("{} {} {}", &s[0..3], &s[3..6], &s[6..9])
}

pub fn parse_device_code(input: &str) -> Option<u32> {
    let digits: String = input.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() == 9 {
        digits.parse::<u32>().ok()
    } else {
        None
    }
}

/// Deterministically maps any 9-digit device code into a virtual IPv4 inside `10.144..159.1..254.2..254` (/12, >1M IPs).
pub fn virtual_ipv4_for_code(code: u32) -> Ipv4Addr {
    let hash = Sha256::digest(format!("vip-v2:{code}").as_bytes());
    let octet2 = 144 + (hash[0] % 16);
    let octet3 = (hash[1] % 254) + 1;
    let octet4 = (hash[2] % 253) + 2;
    Ipv4Addr::new(10, octet2, octet3, octet4)
}

/// Maps any 9-digit device code into its `--no-tun --use-smoltcp` proxy IP (`10.160..175.a.b`).
pub fn smoltcp_proxy_ipv4_for_code(code: u32) -> Ipv4Addr {
    node_ip_to_smoltcp_proxy(virtual_ipv4_for_code(code))
}

/// Converts a peer's `10.144..159.a.b` node IP into its `10.160..175.a.b` smoltcp proxy IP.
pub fn node_ip_to_smoltcp_proxy(node_ip: Ipv4Addr) -> Ipv4Addr {
    let o = node_ip.octets();
    let mapped_o2 = if (144..=159).contains(&o[1]) {
        o[1] + 16
    } else {
        160
    };
    Ipv4Addr::new(10, mapped_o2, o[2], o[3])
}

fn default_true() -> bool {
    true
}

fn derive_hex(input: &str, len: usize) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut s = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s.truncate(len);
    s
}
