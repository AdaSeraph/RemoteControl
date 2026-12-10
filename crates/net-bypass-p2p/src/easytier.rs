use crate::nic::NetworkInterface;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

#[derive(Debug, Error)]
pub enum MeshError {
    #[error("Failed to serialize EasyTier config: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("easytier-core binary not found at '{0}'. Download from https://github.com/EasyTier/EasyTier/releases or pass --easytier-bin")]
    BinaryNotFound(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeRole {
    /// Home gaming/workstation host running RustDesk host & video encoder
    Host,
    /// Office/mobile client connecting to the host
    Client,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortForwardRule {
    pub proto: String,
    pub bind_addr: String,
    pub dst_addr: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshNodeConfig {
    pub role: NodeRole,
    pub hostname: String,
    /// Private EasyTier network name for personal isolation
    pub network_name: String,
    /// Strong pre-shared secret for end-to-end encryption & isolation
    pub network_secret: String,
    /// Virtual IPv4 inside the no-TUN userspace mesh (e.g. "10.144.144.10")
    pub virtual_ipv4: String,
    /// Target host virtual IPv4 (used on Client to generate port forwards)
    pub host_virtual_ipv4: String,
    /// Public shared EasyTier relay/discovery nodes (used for P2P signaling & fallback relay)
    pub public_peers: Vec<String>,
    /// Local physical NIC IPv4 used to bind listeners & bypass global VPN/TUN
    pub physical_bind_ip: Option<String>,
    /// Local port for RustDesk direct access (default 21118)
    pub rustdesk_port: u16,
    /// Local port for M3 low-latency game input channel (default 21119)
    pub game_input_port: u16,
    /// Enable KCP proxy for lossy corporate networks
    pub enable_kcp_proxy: bool,
    /// Enable latency-first routing (always prefer lowest-RTT P2P path)
    pub latency_first: bool,
}

impl MeshNodeConfig {
    pub fn default_public_peers() -> Vec<String> {
        vec![
            "tcp://public.easytier.cn:11010".to_string(),
            "tcp://public.easytier.top:11010".to_string(),
        ]
    }

    pub fn new(
        role: NodeRole,
        network_name: impl Into<String>,
        network_secret: impl Into<String>,
        physical_nic: Option<&NetworkInterface>,
    ) -> Self {
        let (hostname, virtual_ipv4) = match role {
            NodeRole::Host => ("remoto-home-host".to_string(), "10.144.144.10".to_string()),
            NodeRole::Client => ("remoto-office-client".to_string(), "10.144.144.20".to_string()),
        };

        let physical_bind_ip = physical_nic
            .and_then(|n| n.primary_ipv4())
            .map(|ip| ip.to_string());

        Self {
            role,
            hostname,
            network_name: network_name.into(),
            network_secret: network_secret.into(),
            virtual_ipv4,
            host_virtual_ipv4: "10.144.144.10".to_string(),
            public_peers: Self::default_public_peers(),
            physical_bind_ip,
            rustdesk_port: 21118,
            game_input_port: 21119,
            enable_kcp_proxy: true,
            latency_first: true,
        }
    }

    /// Renders a complete EasyTier TOML configuration configured strictly in `--no-tun`
    /// userspace mode so it NEVER creates a conflicting TUN interface alongside global VPNs.
    pub fn to_easytier_toml(&self) -> Result<String, MeshError> {
        let bind_host = self
            .physical_bind_ip
            .as_deref()
            .unwrap_or("0.0.0.0");

        let listeners = vec![
            format!("udp://{bind_host}:11010"),
            format!("tcp://{bind_host}:11010"),
            format!("wg://{bind_host}:11011"),
        ];

        let mut port_forwards = Vec::new();
        if self.role == NodeRole::Client {
            // Forward local loopback ports into the home host's virtual IP inside EasyTier userspace
            port_forwards.push(EasyTierPortForward {
                proto: "tcp".into(),
                bind_addr: format!("127.0.0.1:{}", self.rustdesk_port),
                dst_addr: format!("{}:{}", self.host_virtual_ipv4, self.rustdesk_port),
            });
            port_forwards.push(EasyTierPortForward {
                proto: "udp".into(),
                bind_addr: format!("127.0.0.1:{}", self.rustdesk_port),
                dst_addr: format!("{}:{}", self.host_virtual_ipv4, self.rustdesk_port),
            });
            port_forwards.push(EasyTierPortForward {
                proto: "udp".into(),
                bind_addr: format!("127.0.0.1:{}", self.game_input_port),
                dst_addr: format!("{}:{}", self.host_virtual_ipv4, self.game_input_port),
            });
        }

        let doc = EasyTierToml {
            hostname: self.hostname.clone(),
            ipv4: self.virtual_ipv4.clone(),
            dhcp: false,
            listeners,
            network_identity: EasyTierIdentity {
                network_name: self.network_name.clone(),
                network_secret: self.network_secret.clone(),
            },
            peer: self
                .public_peers
                .iter()
                .map(|uri| EasyTierPeer { uri: uri.clone() })
                .collect(),
            port_forward: port_forwards,
            flags: EasyTierFlags {
                no_tun: true,
                enable_encryption: true,
                enable_ipv6: true,
                latency_first: self.latency_first,
                bind_device: true,
                enable_kcp_proxy: self.enable_kcp_proxy,
                multi_thread: true,
                disable_p2p: false,
            },
        };

        Ok(toml::to_string_pretty(&doc)?)
    }

    pub fn write_toml_file(&self, path: &Path) -> Result<(), MeshError> {
        let content = self.to_easytier_toml()?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        std::fs::write(path, content)?;
        Ok(())
    }
}

#[derive(Serialize)]
struct EasyTierToml {
    hostname: String,
    ipv4: String,
    dhcp: bool,
    listeners: Vec<String>,
    network_identity: EasyTierIdentity,
    peer: Vec<EasyTierPeer>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    port_forward: Vec<EasyTierPortForward>,
    flags: EasyTierFlags,
}

#[derive(Serialize)]
struct EasyTierIdentity {
    network_name: String,
    network_secret: String,
}

#[derive(Serialize)]
struct EasyTierPeer {
    uri: String,
}

#[derive(Serialize)]
struct EasyTierPortForward {
    proto: String,
    bind_addr: String,
    dst_addr: String,
}

#[derive(Serialize)]
struct EasyTierFlags {
    no_tun: bool,
    enable_encryption: bool,
    enable_ipv6: bool,
    latency_first: bool,
    bind_device: bool,
    enable_kcp_proxy: bool,
    multi_thread: bool,
    disable_p2p: bool,
}

/// Supervises a no-TUN `easytier-core` userspace process for zero-conflict P2P tunneling.
pub struct EasyTierSupervisor {
    binary_path: PathBuf,
    config_path: PathBuf,
    child: Option<Child>,
}

impl EasyTierSupervisor {
    pub fn new(binary_path: impl Into<PathBuf>, config_path: impl Into<PathBuf>) -> Self {
        Self {
            binary_path: binary_path.into(),
            config_path: config_path.into(),
            child: None,
        }
    }

    pub async fn start(&mut self) -> Result<(), MeshError> {
        if !self.binary_path.exists() {
            return Err(MeshError::BinaryNotFound(
                self.binary_path.display().to_string(),
            ));
        }

        let mut cmd = Command::new(&self.binary_path);
        cmd.arg("-c")
            .arg(&self.config_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn()?;
        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    tracing::info!(target: "easytier", "{line}");
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    tracing::warn!(target: "easytier", "{line}");
                }
            });
        }

        self.child = Some(child);
        Ok(())
    }

    pub async fn stop(&mut self) -> Result<(), MeshError> {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_no_tun_client_config_with_rustdesk_and_game_port_forwards() {
        let cfg = MeshNodeConfig::new(NodeRole::Client, "my-private-net", "super-secret-key", None);
        let toml_str = cfg.to_easytier_toml().unwrap();

        assert!(toml_str.contains("no_tun = true"));
        assert!(toml_str.contains("bind_device = true"));
        assert!(toml_str.contains("latency_first = true"));
        assert!(toml_str.contains("127.0.0.1:21118"));
        assert!(toml_str.contains("10.144.144.10:21118"));
        assert!(toml_str.contains("127.0.0.1:21119"));
    }

    #[test]
    fn host_config_omits_client_port_forwards() {
        let cfg = MeshNodeConfig::new(NodeRole::Host, "my-private-net", "super-secret-key", None);
        let toml_str = cfg.to_easytier_toml().unwrap();

        assert!(toml_str.contains("no_tun = true"));
        assert!(toml_str.contains("ipv4 = \"10.144.144.10\""));
        assert!(!toml_str.contains("[[port_forward]]"));
    }
}
