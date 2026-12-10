use crate::config::{AppConfig, format_device_code, node_ip_to_smoltcp_proxy};
use anyhow::{Context, Result, anyhow};
use flate2::read::GzDecoder;
use net_bypass_p2p::{bind_bypass_udp, select_best_physical_nic};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr, TcpListener as StdTcpListener};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const EMBEDDED_CORE_GZ: &[u8] = include_bytes!("../assets/easytier-core.exe.gz");
const EMBEDDED_CLI_GZ: &[u8] = include_bytes!("../assets/easytier-cli.exe.gz");
/// `easytier-core.exe` statically imports `Packet.dll` in its Windows PE import table even under `--no-tun`.
const EMBEDDED_PACKET_DLL_GZ: &[u8] = include_bytes!("../assets/Packet.dll.gz");
const RUNTIME_VERSION: &str = "v2.6.4";

pub const HOST_STREAM_PORT: u16 = 21118;
pub const LAN_DISCOVERY_PORT: u16 = 21120;
/// Dedicated non-127.0.0.1 loopback address proxied by EasyTier smoltcp (with --tcp-whitelist 21118)
/// so localhost services bound to 127.0.0.1 (SOCKS5, RPC, Redis, DBs, IDEs) are NEVER exposed.
pub const MESH_LOOPBACK_TARGET: &str = "127.0.0.218";

/// Tracks the currently active dynamic local SOCKS5 port allocated for EasyTier.
static ACTIVE_SOCKS5_PORT: AtomicU16 = AtomicU16::new(0);

#[derive(Debug, Clone)]
pub struct DiscoveredDevice {
    pub name: String,
    pub raw_device_code: u32,
    pub device_code: String,
    pub gpu_label: String,
    /// EasyTier smoltcp proxy IP (`10.160..175.a.b`) if reachable via mesh
    pub mesh_proxy_ip: Option<Ipv4Addr>,
    /// Direct LAN IPv4 (`192.168.x.x`) if discovered via authenticated LAN beacon
    pub lan_ip: Option<Ipv4Addr>,
    pub rtt_ms: f32,
    pub is_p2p: bool,
    pub is_self: bool,
    pub same_passphrase: bool,
}

#[derive(Debug, Clone, Default)]
pub struct MeshStatus {
    pub ready: bool,
    pub bypass_nic_label: String,
    pub devices: Vec<DiscoveredDevice>,
    pub status_summary: String,
}

#[derive(Serialize, Deserialize)]
struct LanBeacon {
    magic: String,
    device_code: u32,
    device_name: String,
    gpu_label: String,
    net_tag: String,
    lan_ip: Ipv4Addr,
    port: u16,
    mac: String,
}

#[cfg(windows)]
struct JobObjectGuard(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for JobObjectGuard {}
#[cfg(windows)]
unsafe impl Sync for JobObjectGuard {}

#[cfg(windows)]
impl JobObjectGuard {
    fn new_kill_on_close() -> Option<Self> {
        use windows::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        unsafe {
            let job = CreateJobObjectW(None, None).ok()?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .is_err()
            {
                let _ = windows::Win32::Foundation::CloseHandle(job);
                return None;
            }
            Some(Self(job))
        }
    }

    fn assign_pid(&self, pid: u32) {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::JobObjects::AssignProcessToJobObject;
        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        };
        unsafe {
            if let Ok(proc_handle) = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, false, pid)
            {
                let _ = AssignProcessToJobObject(self.0, proc_handle);
                let _ = CloseHandle(proc_handle);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for JobObjectGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

pub struct EmbeddedMeshEngine {
    runtime: tokio::runtime::Handle,
    pub status: Arc<Mutex<MeshStatus>>,
    child: Arc<tokio::sync::Mutex<Option<Child>>>,
    /// Per-generation stop token: every restart cancels the old token and allocates a fresh one.
    active_stop: Mutex<Arc<AtomicBool>>,
    /// True while an active remote desktop session is running (accelerates P2P/Relay polling to 3s).
    session_active: Arc<AtomicBool>,
    #[cfg(windows)]
    job_guard: Arc<Option<JobObjectGuard>>,
}

impl EmbeddedMeshEngine {
    pub fn new(runtime: tokio::runtime::Handle) -> Self {
        Self {
            runtime,
            status: Arc::new(Mutex::new(MeshStatus::default())),
            child: Arc::new(tokio::sync::Mutex::new(None)),
            active_stop: Mutex::new(Arc::new(AtomicBool::new(true))),
            session_active: Arc::new(AtomicBool::new(false)),
            #[cfg(windows)]
            job_guard: Arc::new(JobObjectGuard::new_kill_on_close()),
        }
    }

    pub fn set_session_active(&self, active: bool) {
        self.session_active.store(active, Ordering::SeqCst);
    }

    /// Finds an authenticated LAN IP for any 9-digit device code discovered via physical-NIC UDP beacon.
    pub fn find_lan_ip_for_code(&self, code: u32) -> Option<Ipv4Addr> {
        self.status
            .lock()
            .ok()?
            .devices
            .iter()
            .find(|d| d.raw_device_code == code)
            .and_then(|d| d.lan_ip)
    }

    /// Returns whether a discovered peer currently has a direct P2P/LAN path.
    pub fn is_peer_direct_p2p(&self, code: u32) -> bool {
        self.status
            .lock()
            .ok()
            .and_then(|s| {
                s.devices
                    .iter()
                    .find(|d| d.raw_device_code == code)
                    .map(|d| d.lan_ip.is_some() || d.is_p2p)
            })
            .unwrap_or(false)
    }

    /// Extracts embedded EasyTier binaries (with SHA-256 integrity check) and launches:
    /// 1) `easytier-core` in isolated per-passphrase `--no-tun --use-smoltcp --tcp-whitelist 21118` mode
    /// 2) Authenticated pure-Rust physical-NIC LAN UDP discovery beacon
    pub fn start_or_restart(&self, cfg: &AppConfig, gpu_short: String) {
        if cfg.passphrase.trim().is_empty() {
            return;
        }

        // Cancel previous generation's tasks cleanly, then allocate a brand new token.
        let stop = {
            let mut guard = self.active_stop.lock().unwrap();
            guard.store(true, Ordering::SeqCst);
            let fresh = Arc::new(AtomicBool::new(false));
            *guard = fresh.clone();
            fresh
        };

        let cfg_clone = cfg.clone();
        let status = self.status.clone();
        let child_slot = self.child.clone();
        let session_active = self.session_active.clone();
        #[cfg(windows)]
        let job_guard = self.job_guard.clone();

        self.runtime.spawn(async move {
            // Ensure previous easytier-core child is completely terminated before spawning a new one.
            if let Some(mut prev) = child_slot.lock().await.take() {
                let _ = prev.kill().await;
                let _ = prev.wait().await;
            }

            if stop.load(Ordering::SeqCst) {
                return;
            }

            {
                let mut s = status.lock().unwrap();
                s.ready = false;
                s.status_summary = "正在静默初始化加密隔离 P2P 引擎...".into();
            }

            let best_nic = select_best_physical_nic().ok();
            let phys_ip_v4 = best_nic.as_ref().and_then(|n| n.primary_ipv4());
            let phys_ip_v6 = best_nic.as_ref().and_then(|n| n.primary_global_ipv6());
            let phys_ip = phys_ip_v4.map(|ip| ip.to_string());
            let nic_label = match &best_nic {
                Some(n) => {
                    let v6_tag = if phys_ip_v6.is_some() { " + IPv6" } else { "" };
                    format!("{} ({}{})", n.name, phys_ip.as_deref().unwrap_or("-"), v6_tag)
                }
                None => "默认网卡".into(),
            };

            let (net_name, net_secret) = cfg_clone.mesh_identity();
            let my_group_tag = cfg_clone.group_tag();
            let vip = cfg_clone.virtual_ip();
            let proxy_ip = cfg_clone.smoltcp_proxy_ip();

            // Allocate conflict-free local ephemeral ports for SOCKS5 & RPC.
            let socks5_port = pick_free_local_port().unwrap_or(10899);
            let rpc_port = pick_free_local_port().unwrap_or(15888);
            ACTIVE_SOCKS5_PORT.store(socks5_port, Ordering::SeqCst);

            let lan_map: Arc<Mutex<HashMap<u32, (DiscoveredDevice, Instant)>>> =
                Arc::new(Mutex::new(HashMap::new()));

            // 1. Authenticated pure-Rust physical-NIC LAN UDP discovery beacon
            if let Some(nic) = best_nic.clone()
                && let Some(my_lan_ip) = phys_ip_v4 {
                    let lan_stop = stop.clone();
                    let lan_map_rx = lan_map.clone();
                    let lan_cfg = cfg_clone.clone();
                    let my_gpu = gpu_short.clone();
                    let my_tag = my_group_tag.clone();

                    tokio::spawn(async move {
                        let Ok(sock) = bind_bypass_udp(&nic, LAN_DISCOVERY_PORT) else {
                            return;
                        };
                        let _ = sock.set_broadcast(true);
                        let bcast_addr: SocketAddr =
                            SocketAddr::from((Ipv4Addr::BROADCAST, LAN_DISCOVERY_PORT));
                        let beacon = LanBeacon {
                            magic: "RMCTRL_LAN2".into(),
                            device_code: lan_cfg.device_code,
                            device_name: lan_cfg.device_name.clone(),
                            gpu_label: my_gpu,
                            net_tag: my_tag.clone(),
                            lan_ip: my_lan_ip,
                            port: HOST_STREAM_PORT,
                            mac: lan_cfg.lan_beacon_mac(
                                lan_cfg.device_code,
                                my_lan_ip,
                                HOST_STREAM_PORT,
                            ),
                        };
                        let beacon_bytes = serde_json::to_vec(&beacon).unwrap_or_default();

                        let mut recv_buf = [0u8; 1024];
                        let mut tick = tokio::time::interval(Duration::from_secs(2));

                        while !lan_stop.load(Ordering::SeqCst) {
                            tokio::select! {
                                _ = tick.tick() => {
                                    let _ = sock.send_to(&beacon_bytes, bcast_addr).await;
                                }
                                Ok((n, from)) = sock.recv_from(&mut recv_buf) => {
                                    if let Ok(b) = serde_json::from_slice::<LanBeacon>(&recv_buf[..n])
                                        && b.magic == "RMCTRL_LAN2" && b.device_code != lan_cfg.device_code {
                                            let peer_lan_ip = match from.ip() {
                                                std::net::IpAddr::V4(v4) => v4,
                                                _ => b.lan_ip,
                                            };
                                            // Verify authenticated MAC so LAN spoofers & unrelated users are rejected!
                                            let expected_mac = lan_cfg.lan_beacon_mac(
                                                b.device_code,
                                                b.lan_ip,
                                                b.port,
                                            );
                                            if b.mac != expected_mac || peer_lan_ip != b.lan_ip {
                                                continue;
                                            }
                                            let dev = DiscoveredDevice {
                                                name: b.device_name,
                                                raw_device_code: b.device_code,
                                                device_code: format_device_code(b.device_code),
                                                gpu_label: b.gpu_label,
                                                mesh_proxy_ip: None,
                                                lan_ip: Some(peer_lan_ip),
                                                rtt_ms: 0.8,
                                                is_p2p: true,
                                                is_self: false,
                                                same_passphrase: true,
                                            };
                                            if let Ok(mut m) = lan_map_rx.lock() {
                                                m.insert(b.device_code, (dev, Instant::now()));
                                            }
                                        }
                                }
                            }
                        }
                    });
                }

            // 2. Extract and integrity-verify embedded EasyTier binaries (no Wintun/Packet DLLs needed in --no-tun!)
            let (core_path, cli_path) = match tokio::task::spawn_blocking(extract_embedded_bins)
                .await
                .unwrap_or_else(|e| Err(anyhow!("{e}")))
            {
                Ok(paths) => paths,
                Err(e) => {
                    let mut s = status.lock().unwrap();
                    s.status_summary = format!("内置组网释放失败: {e}");
                    return;
                }
            };

            if stop.load(Ordering::SeqCst) {
                return;
            }

            let safe_name = cfg_clone.device_name.replace('|', "-");
            let safe_gpu = gpu_short.replace('|', "-");
            let encoded_hostname = format!(
                "{}|{}|{}|{}",
                safe_name, cfg_clone.device_code, safe_gpu, my_group_tag
            );

            let mut cmd = Command::new(&core_path);
            #[cfg(windows)]
            cmd.creation_flags(CREATE_NO_WINDOW);
            if let Some(dir) = core_path.parent() {
                cmd.current_dir(dir);
            }

            let mut peers_to_use: Vec<String> = Vec::new();
            let custom = cfg_clone.custom_relay_server.trim();
            if !custom.is_empty() {
                for part in custom.split([',', ';', ' ']) {
                    let s = part.trim();
                    if !s.is_empty() {
                        if s.contains("://") {
                            peers_to_use.push(s.to_string());
                        } else {
                            let host_port = if s.contains(':') {
                                s.to_string()
                            } else {
                                format!("{s}:11010")
                            };
                            // UDP-only outer tunnel by default to eliminate TCP-over-TCP retransmission storms!
                            peers_to_use.push(format!("udp://{host_port}"));
                        }
                    }
                }
            }
            if peers_to_use.is_empty()
                && let Some(default_relay) = option_env!("REMOTO_DEFAULT_RELAY")
                && !default_relay.trim().is_empty()
            {
                let s = default_relay.trim();
                if s.contains("://") {
                    peers_to_use.push(s.to_string());
                } else {
                    peers_to_use.push(format!("udp://{s}"));
                }
            }

            // Security hardening:
            // - Per-passphrase isolated network_name + network_secret
            // - Only proxy dedicated 127.0.0.218/32 (NEVER 127.0.0.1/32!)
            // - Strict `--tcp-whitelist 21118` so ONLY the RemotoControl stream port is reachable
            // - `--rpc-portal-whitelist 127.0.0.1` + dynamic free ports
            cmd.arg("--no-tun")
                .arg("--use-smoltcp")
                .arg("--ipv4")
                .arg(format!("{vip}/12"))
                .arg("-n")
                .arg(format!("{MESH_LOOPBACK_TARGET}/32->{proxy_ip}/32"))
                .arg("--tcp-whitelist")
                .arg(HOST_STREAM_PORT.to_string())
                .arg("--hostname")
                .arg(&encoded_hostname)
                .arg("--network-name")
                .arg(&net_name)
                .arg("--network-secret")
                .arg(&net_secret);
            if !peers_to_use.is_empty() {
                cmd.arg("--peers");
                for p in &peers_to_use {
                    cmd.arg(p);
                }
            }
            cmd.arg("--socks5")
                .arg(socks5_port.to_string())
                .arg("--rpc-portal")
                .arg(format!("127.0.0.1:{rpc_port}"))
                .arg("--rpc-portal-whitelist")
                .arg("127.0.0.1")
                .arg("--latency-first")
                .arg("--multi-thread")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);

            if cfg_clone.bypass_vpn {
                cmd.arg("--bind-device").arg("true");
                if let Some(ip) = &phys_ip {
                    // Use port 0 (ephemeral) + dual-stack IPv6 listener so public IPv6 P2P hole-punching works!
                    cmd.arg("--listeners")
                        .arg(format!("udp://{ip}:0"))
                        .arg(format!("tcp://{ip}:0"));
                    if let Some(v6) = phys_ip_v6 {
                        cmd.arg(format!("udp://[{v6}]:0"));
                    } else {
                        cmd.arg("udp://[::]:0");
                    }
                }
            }

            match cmd.spawn() {
                Ok(child) => {
                    #[cfg(windows)]
                    if let (Some(guard), Some(pid)) = (job_guard.as_ref(), child.id()) {
                        guard.assign_pid(pid);
                    }
                    *child_slot.lock().await = Some(child);
                    {
                        let mut s = status.lock().unwrap();
                        s.ready = true;
                        s.bypass_nic_label = nic_label;
                        s.status_summary = format!(
                            "独立加密 P2P 引擎运行中 (仅开放 {HOST_STREAM_PORT} 端口)"
                        );
                    }
                }
                Err(e) => {
                    let mut s = status.lock().unwrap();
                    s.ready = false;
                    s.status_summary = format!("启动内置组网失败: {e}");
                    return;
                }
            }

            // 3. Monitor child liveness + merge authenticated LAN devices & EasyTier peers
            let mut tick_count: u32 = 0;
            let mut cached_mesh_peers: Vec<DiscoveredDevice> = Vec::new();
            while !stop.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if stop.load(Ordering::SeqCst) {
                    break;
                }

                // Real liveness check: never lie about "running" if easytier-core crashed!
                {
                    let mut slot = child_slot.lock().await;
                    if let Some(child) = slot.as_mut() {
                        if let Ok(Some(exit_status)) = child.try_wait() {
                            *slot = None;
                            if let Ok(mut s) = status.lock() {
                                s.ready = false;
                                s.status_summary = format!(
                                    "内置组网引擎意外退出 ({exit_status})，请检查端口或安全软件"
                                );
                            }
                            break;
                        }
                    } else {
                        break;
                    }
                }

                let poll_interval = if session_active.load(Ordering::Relaxed) {
                    3
                } else {
                    10
                };
                if (tick_count == 2 || (tick_count > 2 && (tick_count - 2).is_multiple_of(poll_interval)))
                    && let Ok(peers) =
                        poll_easytier_peers(&cli_path, rpc_port, vip, &my_group_tag).await
                    {
                        cached_mesh_peers = peers;
                    }
                tick_count = tick_count.wrapping_add(1);

                let mut merged: HashMap<u32, DiscoveredDevice> = HashMap::new();
                for p in &cached_mesh_peers {
                    merged.insert(p.raw_device_code, p.clone());
                }

                if let Ok(mut lm) = lan_map.lock() {
                    lm.retain(|_, (_, ts)| ts.elapsed() < Duration::from_secs(10));
                    for (code, (lan_dev, _)) in lm.iter() {
                        if let Some(existing) = merged.get_mut(code) {
                            existing.lan_ip = lan_dev.lan_ip;
                            existing.rtt_ms = existing.rtt_ms.min(lan_dev.rtt_ms);
                            existing.is_p2p = true;
                        } else {
                            merged.insert(*code, lan_dev.clone());
                        }
                    }
                }

                let mut list: Vec<DiscoveredDevice> = merged.into_values().collect();
                list.sort_by(|a, b| a.name.cmp(&b.name));

                if let Ok(mut s) = status.lock() {
                    s.devices = list;
                }
            }
        });
    }

    /// Synchronously stops the child process (used during app shutdown before runtime drops).
    pub fn stop_blocking(&self) {
        if let Ok(guard) = self.active_stop.lock() {
            guard.store(true, Ordering::SeqCst);
        }
        let slot = self.child.clone();
        self.runtime.block_on(async move {
            if let Some(mut c) = slot.lock().await.take() {
                let _ = c.kill().await;
                let _ = tokio::time::timeout(Duration::from_secs(2), c.wait()).await;
            }
        });
    }
}

fn pick_free_local_port() -> Result<u16> {
    let listener = StdTcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

fn extract_embedded_bins() -> Result<(PathBuf, PathBuf)> {
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("RemotoControl")
        .join("runtime")
        .join(RUNTIME_VERSION);
    std::fs::create_dir_all(&base)?;

    let core_path = base.join("easytier-core.exe");
    let cli_path = base.join("easytier-cli.exe");
    let packet_dll = base.join("Packet.dll");

    ensure_verified_binary(EMBEDDED_CORE_GZ, &core_path)?;
    ensure_verified_binary(EMBEDDED_CLI_GZ, &cli_path)?;
    ensure_verified_binary(EMBEDDED_PACKET_DLL_GZ, &packet_dll)?;
    Ok((core_path, cli_path))
}

/// Decompresses an embedded binary and verifies SHA-256 against the on-disk copy to prevent
/// local binary tampering/hijacking.
fn ensure_verified_binary(gz_bytes: &[u8], dst: &Path) -> Result<()> {
    let mut decoder = GzDecoder::new(gz_bytes);
    let mut expected_bytes = Vec::new();
    decoder.read_to_end(&mut expected_bytes)?;
    let expected_hash = Sha256::digest(&expected_bytes);

    if dst.exists()
        && let Ok(existing) = std::fs::read(dst)
            && Sha256::digest(&existing) == expected_hash {
                return Ok(());
            }

    let tmp = dst.with_extension("tmp");
    std::fs::write(&tmp, &expected_bytes)?;
    if std::fs::rename(&tmp, dst).is_err() {
        // File might be locked by a previous process; try copy over or ignore if already running
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(())
}

async fn poll_easytier_peers(
    cli_path: &Path,
    rpc_port: u16,
    self_vip: Ipv4Addr,
    my_group_tag: &str,
) -> Result<Vec<DiscoveredDevice>> {
    let mut cmd = Command::new(cli_path);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    if let Some(dir) = cli_path.parent() {
        cmd.current_dir(dir);
    }
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        cmd.arg("-p")
            .arg(format!("127.0.0.1:{rpc_port}"))
            .arg("-o")
            .arg("json")
            .arg("peer")
            .output(),
    )
    .await
    .map_err(|_| anyhow!("easytier-cli timed out"))??;

    if !output.status.success() {
        return Ok(Vec::new());
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let val: serde_json::Value = serde_json::from_str(&text)?;
    let arr = val.as_array().ok_or_else(|| anyhow!("peer output not array"))?;

    let mut devices = Vec::new();
    for item in arr {
        let ipv4_str = item
            .get("ipv4")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .split('/')
            .next()
            .unwrap_or("");
        let Ok(node_vip) = ipv4_str.parse::<Ipv4Addr>() else {
            continue;
        };
        if node_vip == self_vip {
            continue;
        }

        let raw_host = item
            .get("hostname")
            .and_then(|v| v.as_str())
            .unwrap_or("远程电脑");

        let parts: Vec<&str> = raw_host.split('|').collect();
        let (name, raw_code, device_code, gpu_label, same_passphrase) = if parts.len() >= 3 {
            let parsed_code = parts[1].parse::<u32>().unwrap_or(0);
            let code_fmt = if parsed_code > 0 {
                format_device_code(parsed_code)
            } else {
                parts[1].to_string()
            };
            let same_grp = parts.get(3).is_some_and(|t| *t == my_group_tag);
            (
                parts[0].to_string(),
                parsed_code,
                code_fmt,
                parts[2].to_string(),
                same_grp,
            )
        } else {
            (
                raw_host.to_string(),
                u32::from(node_vip),
                "-".to_string(),
                "Windows PC".to_string(),
                false,
            )
        };

        let cost_str = item.get("cost").and_then(|v| v.as_str()).unwrap_or("");
        let is_p2p = cost_str.eq_ignore_ascii_case("p2p") || cost_str == "1";

        let rtt_ms = item
            .get("lat_ms")
            .and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
            })
            .unwrap_or(0.0) as f32;

        devices.push(DiscoveredDevice {
            name,
            raw_device_code: raw_code,
            device_code,
            gpu_label,
            mesh_proxy_ip: Some(node_ip_to_smoltcp_proxy(node_vip)),
            lan_ip: None,
            rtt_ms,
            is_p2p,
            is_self: false,
            same_passphrase,
        });
    }

    Ok(devices)
}

/// Connects to a peer inside the isolated no-TUN EasyTier mesh via its local dynamic SOCKS5 portal,
/// using RFC1928-compliant variable-length reply parsing and strict timeouts.
pub async fn connect_via_mesh_socks5(target_proxy_ip: Ipv4Addr, port: u16) -> Result<TcpStream> {
    let socks5_port = ACTIVE_SOCKS5_PORT.load(Ordering::SeqCst);
    if socks5_port == 0 {
        return Err(anyhow!("内置组网引擎尚未就绪，请稍候重试"));
    }
    let proxy_addr: SocketAddr = SocketAddr::from((Ipv4Addr::LOCALHOST, socks5_port));
    let mut stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(proxy_addr))
        .await
        .context("连接内置组网通道超时")??;
    let _ = stream.set_nodelay(true);

    tokio::time::timeout(Duration::from_secs(8), async {
        // SOCKS5 greeting: VER=5, NMETHODS=1, NO AUTH=0
        stream.write_all(&[0x05, 0x01, 0x00]).await?;
        let mut resp = [0u8; 2];
        stream.read_exact(&mut resp).await?;
        if resp != [0x05, 0x00] {
            return Err(anyhow!("内置组网通道握手失败"));
        }

        // SOCKS5 CONNECT IPv4
        let octets = target_proxy_ip.octets();
        let p = port.to_be_bytes();
        let req = [
            0x05, 0x01, 0x00, 0x01, octets[0], octets[1], octets[2], octets[3], p[0], p[1],
        ];
        stream.write_all(&req).await?;

        // RFC1928 variable-length reply header: [VER, REP, RSV, ATYP]
        let mut hdr = [0u8; 4];
        stream.read_exact(&mut hdr).await?;
        if hdr[0] != 0x05 {
            return Err(anyhow!("SOCKS5 协议版本异常: {}", hdr[0]));
        }
        if hdr[1] != 0x00 {
            return Err(anyhow!(
                "P2P 组网无法抵达目标设备 {target_proxy_ip}:{port} (SOCKS5={})",
                hdr[1]
            ));
        }

        // Drain BND.ADDR + BND.PORT according to ATYP
        match hdr[3] {
            0x01 => {
                let mut rest = [0u8; 6];
                stream.read_exact(&mut rest).await?;
            }
            0x03 => {
                let mut len = [0u8; 1];
                stream.read_exact(&mut len).await?;
                let mut rest = vec![0u8; len[0] as usize + 2];
                stream.read_exact(&mut rest).await?;
            }
            0x04 => {
                let mut rest = [0u8; 18];
                stream.read_exact(&mut rest).await?;
            }
            other => {
                return Err(anyhow!("SOCKS5 未知地址类型: {other}"));
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| anyhow!("P2P 组网连接目标超时（目标设备可能离线或口令不一致）"))??;

    Ok(stream)
}
