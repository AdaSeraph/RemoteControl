use crate::mesh_engine::{MeshStatus, connect_via_mesh_socks5};
use eframe::egui;
use game_audio::WasapiAudioPlayer;
use game_input::{InputEvent, poll_xinput_gamepad, set_clipboard_text};
use net_bypass_p2p::{NetworkInterface, connect_bypass_tcp};
use rand::Rng;
use remoto_proto::{
    ClientHelloConfig, FILE_CHUNK_BYTES, RemoteDisplayInfo, SessionWelcome, WireMessage,
    handshake_as_client,
};
use std::collections::VecDeque;
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use video_zerocopy::{CursorKind, DecodedFrame, EncoderConfig, MfVideoDecoder, VideoCodec};

#[derive(Debug, Clone)]
pub enum ConnectTarget {
    /// Smart multi-path: tries direct physical-NIC LAN first (<1ms), falls back to no-TUN smoltcp mesh
    Smart {
        lan_ip: Option<Ipv4Addr>,
        mesh_proxy_ip: Option<Ipv4Addr>,
        port: u16,
    },
    /// Direct TCP connection (with physical NIC VPN bypass if non-loopback)
    DirectAddr(String),
}

#[derive(Debug, Clone, Default)]
pub struct ClientStats {
    pub connecting: bool,
    pub connected: bool,
    pub is_loopback: bool,
    pub is_relay: bool,
    pub host_name: String,
    pub encoder_name: String,
    pub zero_copy_gpu: bool,
    pub codec: VideoCodec,
    pub native_resolution: (u32, u32),
    pub resolution: (u32, u32),
    pub displays: Vec<RemoteDisplayInfo>,
    pub active_display: u32,
    pub live_fps: f32,
    pub live_bitrate_mbps: f32,
    pub abr_target_mbps: f32,
    pub rtt_ms: f32,
    pub base_rtt_ms: f32,
    pub host_encode_ms: f32,
    pub client_decode_ms: f32,
    pub is_static_saving: bool,
    pub remote_cursor: CursorKind,
    pub status_text: String,
    pub last_error: Option<String>,
}

struct OutboundChannels {
    reliable: mpsc::Sender<WireMessage>,
    volatile: mpsc::Sender<WireMessage>,
}

/// Bottleneck-aware RTT-gradient ABR controller (eliminates sawtooth oscillation on 1-2Mbps relays!).
struct AbrController {
    rtt_window: VecDeque<(Instant, f32)>,
    base_rtt_ms: f32,
    cur_bitrate_bps: u32,
    cur_fps: u32,
    ceiling_bitrate_bps: u32,
    learned_ceiling_bps: u32,
    hold_until: Instant,
    ceiling_fps: u32,
    floor_bitrate_bps: u32,
    last_adjust: Instant,
    good_since: Option<Instant>,
}

impl AbrController {
    fn new(start_bps: u32, start_fps: u32, ceiling_bps: u32, ceiling_fps: u32) -> Self {
        let now = Instant::now();
        let floor = 350_000;
        let cap = ceiling_bps.max(floor);
        Self {
            rtt_window: VecDeque::with_capacity(128),
            base_rtt_ms: 0.0,
            cur_bitrate_bps: start_bps.clamp(floor, cap),
            cur_fps: start_fps.clamp(20, ceiling_fps.max(20)),
            ceiling_bitrate_bps: cap,
            learned_ceiling_bps: cap,
            hold_until: now,
            ceiling_fps: ceiling_fps.max(20),
            floor_bitrate_bps: floor,
            last_adjust: now,
            good_since: None,
        }
    }

    fn set_ceiling(&mut self, ceiling_bps: u32, ceiling_fps: u32) -> Option<(u32, u32, u16)> {
        self.ceiling_bitrate_bps = ceiling_bps.max(self.floor_bitrate_bps);
        self.learned_ceiling_bps = self.ceiling_bitrate_bps;
        self.ceiling_fps = ceiling_fps.max(20);
        if self.cur_bitrate_bps > self.ceiling_bitrate_bps || self.cur_fps > self.ceiling_fps {
            self.cur_bitrate_bps = self.cur_bitrate_bps.min(self.ceiling_bitrate_bps);
            self.cur_fps = self.cur_fps.min(self.ceiling_fps);
            self.last_adjust = Instant::now();
            self.good_since = None;
            return Some((self.cur_bitrate_bps, self.cur_fps, 0));
        }
        None
    }

    /// Feeds a fresh RTT sample (every 250ms) and returns `Some((new_bps, new_fps, pause_ms))`.
    fn on_rtt_sample(&mut self, rtt_ms: f32) -> Option<(u32, u32, u16)> {
        let now = Instant::now();
        self.rtt_window.push_back((now, rtt_ms));
        while let Some((ts, _)) = self.rtt_window.front() {
            if now.duration_since(*ts) > Duration::from_secs(30) {
                self.rtt_window.pop_front();
            } else {
                break;
            }
        }
        let min_rtt = self
            .rtt_window
            .iter()
            .map(|(_, r)| *r)
            .fold(f32::INFINITY, f32::min);
        if min_rtt.is_finite() {
            self.base_rtt_ms = min_rtt;
        }
        if self.rtt_window.len() < 3 {
            return None;
        }

        let delta = rtt_ms - self.base_rtt_ms;

        // Severe queue buildup (> +80ms above baseline): sharp drop + 100ms drain pause + 20s ceiling lock!
        if delta > 80.0 && self.last_adjust.elapsed() >= Duration::from_millis(450) {
            self.good_since = None;
            let safe_cap = ((self.cur_bitrate_bps as f64 * 0.75) as u32).max(self.floor_bitrate_bps);
            self.learned_ceiling_bps = self.learned_ceiling_bps.min(safe_cap);
            self.hold_until = now + Duration::from_secs(20);

            let next_bps = ((self.cur_bitrate_bps as f64 * 0.55) as u32).max(self.floor_bitrate_bps);
            let next_fps = if next_bps <= 500_000 { 20 } else { 24 };
            self.cur_bitrate_bps = next_bps;
            self.cur_fps = next_fps;
            self.last_adjust = now;
            return Some((self.cur_bitrate_bps, self.cur_fps, 100));
        }

        // Moderate congestion (> +28ms above baseline): multiplicative decrease + lock bottleneck ceiling!
        // Protects against shared-peak cloud server throttling during evening peak hours.
        if delta > 28.0 && self.last_adjust.elapsed() >= Duration::from_millis(600) {
            self.good_since = None;
            let safe_cap = ((self.cur_bitrate_bps as f64 * 0.80) as u32).max(self.floor_bitrate_bps);
            self.learned_ceiling_bps = self.learned_ceiling_bps.min(safe_cap);
            self.hold_until = now + Duration::from_secs(15);

            let next_bps = ((self.cur_bitrate_bps as f64 * 0.70) as u32).max(self.floor_bitrate_bps);
            let next_fps = if next_bps >= 3_500_000 {
                self.cur_fps.min(60)
            } else {
                self.cur_fps.min(30)
            };
            if next_bps != self.cur_bitrate_bps || next_fps != self.cur_fps {
                self.cur_bitrate_bps = next_bps;
                self.cur_fps = next_fps;
                self.last_adjust = now;
                return Some((self.cur_bitrate_bps, self.cur_fps, 40));
            }
            return None;
        }

        // Clean link (< +12ms above baseline): ramp up aggressively using proportional steps
        // (+20% per step, 500kbps..4Mbps) to squeeze 200Mbps peak servers within ~15-20s,
        // while still respecting the 15s hold after peak-hour throttling.
        if delta < 12.0 {
            let start = *self.good_since.get_or_insert(now);
            let effective_cap = if now >= self.hold_until {
                self.ceiling_bitrate_bps
            } else {
                self.learned_ceiling_bps
            };
            if now.duration_since(start) >= Duration::from_secs(2)
                && self.last_adjust.elapsed() >= Duration::from_millis(1500)
                && self.cur_bitrate_bps < effective_cap
            {
                let step = if self.ceiling_bitrate_bps >= 10_000_000 {
                    ((self.cur_bitrate_bps as f64 * 0.20) as u32).clamp(500_000, 4_000_000)
                } else {
                    250_000
                };
                let next_bps = self.cur_bitrate_bps.saturating_add(step).min(effective_cap);
                let next_fps = if next_bps >= 12_000_000 {
                    self.ceiling_fps
                } else if next_bps >= 3_500_000 {
                    60.min(self.ceiling_fps)
                } else if next_bps >= 1_200_000 {
                    30.min(self.ceiling_fps)
                } else {
                    24.min(self.ceiling_fps)
                };
                if next_bps != self.cur_bitrate_bps || next_fps != self.cur_fps {
                    self.cur_bitrate_bps = next_bps;
                    self.cur_fps = next_fps;
                    if now >= self.hold_until {
                        self.learned_ceiling_bps = self.learned_ceiling_bps.max(next_bps);
                    }
                    self.last_adjust = now;
                    self.good_since = Some(now);
                    return Some((self.cur_bitrate_bps, self.cur_fps, 0));
                }
            }
        } else {
            self.good_since = None;
        }

        None
    }
}

pub struct ClientController {
    runtime: tokio::runtime::Handle,
    egui_ctx: egui::Context,
    /// Per-generation stop token so reconnects never race with previous sessions.
    active_stop: std::sync::Mutex<Arc<AtomicBool>>,
    muted_flag: Arc<AtomicBool>,
    out_tx: Arc<std::sync::Mutex<Option<OutboundChannels>>>,
    pub latest_frame: Arc<std::sync::Mutex<Option<DecodedFrame>>>,
    /// Ping-pong RGBA buffer recycled from UI thread back to decoder thread (zero per-frame 8.3MB alloc!)
    pub recycle_rgba: Arc<std::sync::Mutex<Option<Vec<u8>>>>,
    pub stats: Arc<std::sync::Mutex<ClientStats>>,
    pub pending_toasts: Arc<std::sync::Mutex<Vec<String>>>,
}

impl ClientController {
    pub fn new(runtime: tokio::runtime::Handle, egui_ctx: egui::Context) -> Self {
        Self {
            runtime,
            egui_ctx,
            active_stop: std::sync::Mutex::new(Arc::new(AtomicBool::new(true))),
            muted_flag: Arc::new(AtomicBool::new(false)),
            out_tx: Arc::new(std::sync::Mutex::new(None)),
            latest_frame: Arc::new(std::sync::Mutex::new(None)),
            recycle_rgba: Arc::new(std::sync::Mutex::new(None)),
            stats: Arc::new(std::sync::Mutex::new(ClientStats::default())),
            pending_toasts: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    pub fn is_connected(&self) -> bool {
        self.stats.lock().map(|s| s.connected).unwrap_or(false)
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted_flag.store(muted, Ordering::SeqCst);
    }

    pub fn is_muted(&self) -> bool {
        self.muted_flag.load(Ordering::SeqCst)
    }

    pub fn take_toasts(&self) -> Vec<String> {
        self.pending_toasts
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }

    fn push_toast(slot: &Arc<std::sync::Mutex<Vec<String>>>, msg: String) {
        if let Ok(mut q) = slot.lock() {
            q.push(msg);
        }
    }

    /// Sends a reliable control/input message (never dropped by mouse move bursts).
    /// Returns `true` if successfully queued, `false` if disconnected or backpressured.
    pub fn send_message(&self, msg: WireMessage) -> bool {
        if let Ok(guard) = self.out_tx.lock()
            && let Some(ch) = guard.as_ref()
        {
            return ch.reliable.try_send(msg).is_ok();
        }
        false
    }

    /// Routes high-frequency mouse moves to the volatile lane and key/button events to the reliable lane.
    pub fn send_input(&self, ev: InputEvent) {
        let is_volatile = matches!(
            ev,
            InputEvent::MouseMoveAbs { .. } | InputEvent::MouseMoveRel { .. }
        );
        if let Ok(guard) = self.out_tx.lock()
            && let Some(ch) = guard.as_ref()
        {
            if is_volatile {
                let _ = ch.volatile.try_send(WireMessage::Input(ev));
            } else {
                let _ = ch.reliable.try_send(WireMessage::Input(ev));
            }
        }
    }

    /// Streams any file (including >32MB) off the UI thread in 256 KB chunks without blocking video/input.
    pub fn send_file_async(&self, path: PathBuf) {
        let tx = {
            let guard = self.out_tx.lock().ok();
            guard.and_then(|g| g.as_ref().map(|c| c.reliable.clone()))
        };
        let Some(tx) = tx else {
            Self::push_toast(&self.pending_toasts, "尚未连接，无法发送文件".into());
            return;
        };
        let toasts = self.pending_toasts.clone();
        let stop = self
            .active_stop
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| Arc::new(AtomicBool::new(true)));

        self.runtime.spawn(async move {
            let filename = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file.bin")
                .to_string();
            let meta = match std::fs::metadata(&path) {
                Ok(m) => m,
                Err(e) => {
                    Self::push_toast(&toasts, format!("读取文件失败: {e}"));
                    return;
                }
            };
            let total_size = meta.len();
            let transfer_id: u64 = rand::thread_rng().r#gen();

            Self::push_toast(
                &toasts,
                format!(
                    "正在传输 {} ({:.2} MB)...",
                    filename,
                    total_size as f64 / (1024.0 * 1024.0)
                ),
            );

            let res = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                let mut file = std::fs::File::open(&path)?;
                let mut buf = vec![0u8; FILE_CHUNK_BYTES];
                let mut offset = 0u64;
                if total_size == 0 {
                    tx.blocking_send(WireMessage::FileChunk {
                        transfer_id,
                        filename: filename.clone(),
                        offset: 0,
                        total_size: 0,
                        data: Vec::new(),
                    })
                    .map_err(|_| anyhow::anyhow!("连接已断开"))?;
                    return Ok(());
                }
                loop {
                    if stop.load(Ordering::SeqCst) {
                        return Err(anyhow::anyhow!("传输已取消"));
                    }
                    let n = file.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    tx.blocking_send(WireMessage::FileChunk {
                        transfer_id,
                        filename: filename.clone(),
                        offset,
                        total_size,
                        data: buf[..n].to_vec(),
                    })
                    .map_err(|_| anyhow::anyhow!("连接已断开"))?;
                    offset += n as u64;
                }
                Ok(())
            })
            .await;

            match res {
                Ok(Ok(())) => Self::push_toast(
                    &toasts,
                    "文件已发送至对方，正在等待落盘确认...".into(),
                ),
                Ok(Err(e)) => Self::push_toast(&toasts, format!("文件传输失败: {e}")),
                Err(e) => Self::push_toast(&toasts, format!("文件传输异常: {e}")),
            }
        });
    }

    pub fn update_quality(&self, cfg: EncoderConfig) {
        let _ = self.send_message(WireMessage::UpdateQuality(cfg));
    }

    pub fn switch_display(&self, display_index: u32) {
        if let Ok(mut s) = self.stats.lock() {
            s.active_display = display_index;
        }
        let _ = self.send_message(WireMessage::SwitchDisplay(display_index));
    }

    pub fn disconnect(&self) {
        if let Ok(guard) = self.active_stop.lock() {
            guard.store(true, Ordering::SeqCst);
        }
        if let Ok(mut guard) = self.out_tx.lock() {
            *guard = None;
        }
        if let Ok(mut s) = self.stats.lock() {
            s.connecting = false;
            s.connected = false;
            s.status_text = "已断开连接".into();
        }
        self.egui_ctx.request_repaint();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn connect(
        &self,
        target: ConnectTarget,
        display_label: String,
        password: String,
        bypass_nic: Option<NetworkInterface>,
        gamepad_enabled: bool,
        relay_capped: bool,
        my_device_code: u32,
        target_device_code: Option<u32>,
        mesh_status: Arc<std::sync::Mutex<MeshStatus>>,
        p2p_max_bitrate_bps: u32,
        p2p_max_fps: u32,
    ) {
        // Cancel previous generation cleanly and allocate a fresh stop token!
        let stop = {
            let mut guard = self.active_stop.lock().unwrap();
            guard.store(true, Ordering::SeqCst);
            let fresh = Arc::new(AtomicBool::new(false));
            *guard = fresh.clone();
            fresh
        };
        if let Ok(mut guard) = self.out_tx.lock() {
            *guard = None;
        }

        let muted = self.muted_flag.clone();
        let out_tx_slot = self.out_tx.clone();
        let latest_frame = self.latest_frame.clone();
        let recycle_rgba = self.recycle_rgba.clone();
        let stats = self.stats.clone();
        let egui_ctx = self.egui_ctx.clone();

        let is_loopback = matches!(
            &target,
            ConnectTarget::DirectAddr(a) if a.starts_with("127.0.0.1") || a.starts_with("localhost")
        );

        if let Ok(mut s) = stats.lock() {
            s.connecting = true;
            s.connected = false;
            s.is_loopback = is_loopback;
            s.is_relay = false;
            s.is_static_saving = false;
            s.remote_cursor = CursorKind::Arrow;
            s.base_rtt_ms = 0.0;
            s.abr_target_mbps = 0.0;
            s.status_text = format!("正在连接 {display_label} ...");
            s.last_error = None;
        }
        egui_ctx.request_repaint();

        let toasts_slot = self.pending_toasts.clone();

        self.runtime.spawn(async move {
            let mut used_mesh = false;
            let stream_res = match target {
                ConnectTarget::Smart {
                    lan_ip,
                    mesh_proxy_ip,
                    port,
                } => {
                    let mut last_err = anyhow::anyhow!("未找到可用的连接路径");
                    let mut connected_stream = None;

                    if let Some(ip) = lan_ip {
                        if stop.load(Ordering::SeqCst) {
                            return;
                        }
                        let addr = SocketAddr::from((ip, port));
                        let lan_res = if let Some(nic) = bypass_nic.as_ref() {
                            connect_bypass_tcp(nic, addr, Duration::from_secs(2))
                                .await
                                .map_err(|e| anyhow::anyhow!("局域网直连({addr})失败: {e}"))
                        } else {
                            tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(addr))
                                .await
                                .map_err(|_| anyhow::anyhow!("局域网直连({addr})超时"))
                                .and_then(|r| {
                                    r.map_err(|e| anyhow::anyhow!("局域网直连({addr})失败: {e}"))
                                })
                        };
                        match lan_res {
                            Ok(s) => connected_stream = Some(s),
                            Err(e) => last_err = e,
                        }
                    }

                    if connected_stream.is_none()
                        && !stop.load(Ordering::SeqCst)
                        && let Some(proxy_ip) = mesh_proxy_ip
                    {
                        match connect_via_mesh_socks5(proxy_ip, port).await {
                            Ok(s) => {
                                used_mesh = true;
                                connected_stream = Some(s);
                            }
                            Err(e) => {
                                last_err = anyhow::anyhow!(
                                    "{last_err}；且无 TUN 组网({proxy_ip}:{port})失败: {e}"
                                );
                            }
                        }
                    }

                    connected_stream.ok_or(last_err)
                }
                ConnectTarget::DirectAddr(target_addr) => {
                    let resolved: Option<SocketAddr> = tokio::net::lookup_host(&target_addr)
                        .await
                        .ok()
                        .and_then(|mut it| it.find(|a| a.is_ipv4()));
                    match resolved {
                        None => Err(anyhow::anyhow!("无法解析地址: {target_addr}")),
                        Some(addr) => {
                            if let Some(nic) = bypass_nic.filter(|_| !addr.ip().is_loopback()) {
                                connect_bypass_tcp(&nic, addr, Duration::from_secs(5))
                                    .await
                                    .map_err(|e| anyhow::anyhow!("{e}"))
                            } else {
                                tokio::time::timeout(
                                    Duration::from_secs(5),
                                    TcpStream::connect(addr),
                                )
                                .await
                                .map_err(|_| anyhow::anyhow!("连接超时"))
                                .and_then(|r| r.map_err(Into::into))
                            }
                        }
                    }
                }
            };

            if stop.load(Ordering::SeqCst) {
                return;
            }

            let stream = match stream_res {
                Ok(s) => s,
                Err(e) => {
                    if let Ok(mut s) = stats.lock() {
                        s.connecting = false;
                        s.last_error = Some(format!("连接失败: {e}"));
                        s.status_text = "连接失败".into();
                    }
                    egui_ctx.request_repaint();
                    return;
                }
            };

            let initial_is_relay = used_mesh && relay_capped;
            // High-bandwidth peak relay mode: start crisp at 6 Mbps / 60fps and let ABR probe up to 60 Mbps / 120fps,
            // while braking immediately if the shared-peak server throttles during busy hours.
            let relay_ceiling_bps = p2p_max_bitrate_bps.clamp(8_000_000, 60_000_000);
            let relay_ceiling_fps = p2p_max_fps.clamp(60, 120);
            let start_bps = if initial_is_relay {
                6_000_000.min(relay_ceiling_bps)
            } else {
                p2p_max_bitrate_bps.clamp(2_000_000, 80_000_000)
            };
            let start_fps = if initial_is_relay {
                60.min(relay_ceiling_fps)
            } else {
                p2p_max_fps.clamp(30, 144)
            };
            let hello = ClientHelloConfig {
                is_relay: initial_is_relay,
                max_bitrate_bps: start_bps,
                max_fps: start_fps,
                device_code: my_device_code,
            };

            let (welcome, mut reader, mut writer): (SessionWelcome, _, _) =
                match handshake_as_client(stream, &password, &hello).await {
                    Ok(res) => res,
                    Err(e) => {
                        if let Ok(mut s) = stats.lock() {
                            s.connecting = false;
                            s.last_error = Some(format!("鉴权失败: {e}"));
                            s.status_text = "鉴权失败".into();
                        }
                        egui_ctx.request_repaint();
                        return;
                    }
                };

            if stop.load(Ordering::SeqCst) {
                return;
            }

            {
                let mut s = stats.lock().unwrap();
                s.connecting = false;
                s.connected = true;
                s.is_relay = initial_is_relay;
                s.abr_target_mbps = start_bps as f32 / 1_000_000.0;
                s.host_name = welcome.host_name.clone();
                s.encoder_name = welcome.encoder_info.name.clone();
                s.zero_copy_gpu = welcome.encoder_info.zero_copy_gpu;
                s.codec = welcome.codec;
                s.native_resolution = (welcome.width, welcome.height);
                s.resolution = (welcome.width, welcome.height);
                s.displays = welcome.displays.clone();
                s.active_display = welcome.active_display;
                s.status_text = format!(
                    "已连接至 {} ({}x{})",
                    welcome.host_name, welcome.width, welcome.height
                );
                s.last_error = None;
            }
            egui_ctx.request_repaint();

            let (reliable_tx, mut reliable_rx) = mpsc::channel::<WireMessage>(256);
            let (volatile_tx, mut volatile_rx) = mpsc::channel::<WireMessage>(32);
            if initial_is_relay {
                Self::push_toast(
                    &toasts_slot,
                    format!(
                        "当前走高速中继（ABR 自动探测最高 {:.0}Mbps，高峰丢包自动急刹）",
                        relay_ceiling_bps as f32 / 1_000_000.0
                    ),
                );
            }
            {
                let mut slot = out_tx_slot.lock().unwrap();
                *slot = Some(OutboundChannels {
                    reliable: reliable_tx.clone(),
                    volatile: volatile_tx.clone(),
                });
            }

            // Depth-1 Latest-Wins decoder channel (zero FIFO buildup!)
            let (vid_in_tx, mut vid_in_rx) =
                mpsc::channel::<(Vec<u8>, u64, u64, u32, u32, VideoCodec)>(1);
            let dec_stop = stop.clone();
            let dec_frame_slot = latest_frame.clone();
            let dec_recycle = recycle_rgba.clone();
            let dec_stats = stats.clone();
            let dec_ctx = egui_ctx.clone();
            let init_codec = welcome.codec;
            let init_w = welcome.width;
            let init_h = welcome.height;
            let dec_thread = std::thread::spawn(move || {
                let mut decoder = match MfVideoDecoder::new(init_codec, init_w, init_h) {
                    Ok(d) => d,
                    Err(e) => {
                        tracing::error!("Failed to init MfVideoDecoder: {e}");
                        return;
                    }
                };

                let mut cur_codec = init_codec;
                let mut cur_w = init_w;
                let mut cur_h = init_h;
                let mut fps_start = Instant::now();
                let mut fps_count = 0u32;
                let mut bytes_accum = 0usize;

                while !dec_stop.load(Ordering::SeqCst) {
                    let Some(mut item) = vid_in_rx.blocking_recv() else {
                        break;
                    };

                    // Decode current frame (and immediately drain any newer queued frame while
                    // preserving decoder reference state, handing ONLY the freshest frame to UI!)
                    let mut freshest_decoded: Option<(DecodedFrame, u64)> = None;
                    loop {
                        let (data, pts_us, enc_us, w, h, frame_codec) = item;
                        if w > 0
                            && h > 0
                            && (w != cur_w || h != cur_h || frame_codec != cur_codec)
                            && let Ok(new_dec) = MfVideoDecoder::new(frame_codec, w, h)
                        {
                            decoder = new_dec;
                            cur_codec = frame_codec;
                            cur_w = w;
                            cur_h = h;
                            if let Ok(mut s) = dec_stats.lock() {
                                s.resolution = (w, h);
                                s.codec = frame_codec;
                            }
                        }
                        bytes_accum += data.len();
                        let recycled = dec_recycle.lock().ok().and_then(|mut g| g.take());
                        if let Ok(Some(decoded)) = decoder.decode_into(&data, pts_us, recycled) {
                            fps_count += 1;
                            // If we already had a decoded frame in this burst, recycle its buffer immediately
                            if let Some((prev, _)) = freshest_decoded.replace((decoded, enc_us))
                                && let Ok(mut g) = dec_recycle.lock()
                            {
                                *g = Some(prev.rgba);
                            }
                        }

                        match vid_in_rx.try_recv() {
                            Ok(newer) => item = newer,
                            Err(_) => break,
                        }
                    }

                    if let Some((decoded, enc_us)) = freshest_decoded {
                        let dec_ms = decoded.decode_time_us as f32 / 1000.0;
                        let enc_ms = enc_us as f32 / 1000.0;
                        if let Ok(mut slot) = dec_frame_slot.lock() {
                            if let Some(old) = slot.replace(decoded)
                                && let Ok(mut g) = dec_recycle.lock()
                            {
                                *g = Some(old.rgba);
                            }
                        }
                        if let Ok(mut s) = dec_stats.lock() {
                            s.is_static_saving = false;
                            s.host_encode_ms = enc_ms;
                            s.client_decode_ms = dec_ms;
                        }
                        // Wake UI thread IMMEDIATELY (<0.2ms) instead of waiting for next VSync tick!
                        dec_ctx.request_repaint();

                        let elapsed = fps_start.elapsed().as_secs_f32();
                        if elapsed >= 1.0 {
                            if let Ok(mut s) = dec_stats.lock() {
                                s.live_fps = fps_count as f32 / elapsed;
                                s.live_bitrate_mbps =
                                    (bytes_accum as f32 * 8.0) / (elapsed * 1_000_000.0);
                            }
                            fps_start = Instant::now();
                            fps_count = 0;
                            bytes_accum = 0;
                        }
                    }
                }
            });

            // Audio playback thread (Opus decode + 25ms WASAPI buffer + 1.05x watermark catch-up)
            let (aud_tx, mut aud_rx) = mpsc::channel::<game_audio::AudioPacket>(8);
            let aud_stop = stop.clone();
            let aud_muted = muted.clone();
            let aud_thread = std::thread::spawn(move || {
                if let Ok(mut player) = WasapiAudioPlayer::new() {
                    while !aud_stop.load(Ordering::SeqCst) {
                        let Some(pkt) = aud_rx.blocking_recv() else {
                            break;
                        };
                        player.muted = aud_muted.load(Ordering::SeqCst);
                        let _ = player.play_packet(&pkt);
                    }
                }
            });

            // Priority-ordered writer task (reliable control/keys/files always ahead of mouse move bursts)
            let w_stop = stop.clone();
            let writer_task = tokio::spawn(async move {
                let mut stop_poll = tokio::time::interval(Duration::from_millis(100));
                loop {
                    if w_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let msg = tokio::select! {
                        biased;
                        Some(m) = reliable_rx.recv() => m,
                        Some(m) = volatile_rx.recv() => m,
                        _ = stop_poll.tick() => continue,
                        else => break,
                    };
                    if writer.send(&msg).await.is_err() {
                        break;
                    }
                }
                w_stop.store(true, Ordering::SeqCst);
            });

            // 250ms RTT Ping task + Gamepad polling task
            let p_stop = stop.clone();
            let p_rel = reliable_tx.clone();
            let ping_task = tokio::spawn(async move {
                let mut last_gp = None;
                let mut tick = 0u32;
                while !p_stop.load(Ordering::SeqCst) {
                    // Send Ping every 250ms on reliable lane so mouse bursts never distort RTT probes!
                    if tick.is_multiple_of(25) {
                        let now_us = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_micros() as u64)
                            .unwrap_or(0);
                        let _ = p_rel.try_send(WireMessage::Ping(now_us));
                    }
                    if gamepad_enabled
                        && let Some(gp) = poll_xinput_gamepad(0)
                        && last_gp != Some(gp)
                    {
                        last_gp = Some(gp);
                        let _ = p_rel.try_send(WireMessage::Input(InputEvent::Gamepad(gp)));
                    }
                    tick = tick.wrapping_add(1);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            });

            // Initialize ABR controller + 3-second dynamic relay/P2P link monitor
            let mut active_is_relay = initial_is_relay;
            let mut abr = AbrController::new(
                start_bps,
                start_fps,
                if active_is_relay {
                    relay_ceiling_bps
                } else {
                    p2p_max_bitrate_bps
                },
                if active_is_relay {
                    relay_ceiling_fps
                } else {
                    p2p_max_fps
                },
            );
            let mut last_link_check = Instant::now();

            // Reader loop
            while !stop.load(Ordering::SeqCst) {
                // Every 3 seconds during mesh session, check if EasyTier upgraded to P2P or degraded to Relay!
                if used_mesh
                    && let Some(code) = target_device_code
                    && last_link_check.elapsed() >= Duration::from_secs(3)
                {
                    last_link_check = Instant::now();
                    let now_p2p = mesh_status
                        .lock()
                        .ok()
                        .and_then(|ms| {
                            ms.devices
                                .iter()
                                .find(|d| d.raw_device_code == code)
                                .map(|d| d.lan_ip.is_some() || d.is_p2p)
                        })
                        .unwrap_or(!active_is_relay);
                    let now_relay = !now_p2p;
                    if now_relay != active_is_relay {
                        active_is_relay = now_relay;
                        if let Ok(mut s) = stats.lock() {
                            s.is_relay = active_is_relay;
                        }
                        if active_is_relay {
                            // Degraded P2P -> Relay: immediately enforce relay cap so we never saturate relay!
                            if let Some((bps, fps, pause_ms)) =
                                abr.set_ceiling(relay_ceiling_bps, relay_ceiling_fps)
                            {
                                let _ = reliable_tx.try_send(WireMessage::UpdateBitrate {
                                    bitrate_bps: bps,
                                    fps,
                                    pause_ms,
                                });
                                if let Ok(mut s) = stats.lock() {
                                    s.abr_target_mbps = bps as f32 / 1_000_000.0;
                                }
                            }
                            Self::push_toast(
                                &toasts_slot,
                                "链路切换为服务器中继，ABR 已自动限流保障流畅".into(),
                            );
                        } else {
                            // Upgraded Relay -> P2P: lift ABR ceiling!
                            let _ = abr.set_ceiling(p2p_max_bitrate_bps, p2p_max_fps);
                            Self::push_toast(
                                &toasts_slot,
                                "P2P 直连打洞成功！已自动放开画质与帧率上限".into(),
                            );
                        }
                        egui_ctx.request_repaint();
                    }
                }

                match reader.recv().await {
                    Ok(WireMessage::VideoFrame {
                        pts_us,
                        encode_time_us,
                        width,
                        height,
                        codec,
                        data,
                        ..
                    }) => {
                        if vid_in_tx
                            .send((data, pts_us, encode_time_us, width, height, codec))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(WireMessage::AudioFrame(pkt)) => {
                        let _ = aud_tx.try_send(pkt);
                    }
                    Ok(WireMessage::CursorShape(kind)) => {
                        if let Ok(mut s) = stats.lock()
                            && s.remote_cursor != kind
                        {
                            s.remote_cursor = kind;
                            egui_ctx.request_repaint();
                        }
                    }
                    Ok(WireMessage::StaticKeepalive) => {
                        if let Ok(mut s) = stats.lock()
                            && !s.is_static_saving
                        {
                            s.is_static_saving = true;
                            egui_ctx.request_repaint();
                        }
                    }
                    Ok(WireMessage::ClipboardText(text)) => {
                        let _ = set_clipboard_text(&text);
                    }
                    Ok(WireMessage::FileTransferAck { ok, message, .. }) => {
                        let prefix = if ok { "✅ " } else { "⚠ " };
                        Self::push_toast(&toasts_slot, format!("{prefix}{message}"));
                        egui_ctx.request_repaint();
                    }
                    Ok(WireMessage::Pong(sent_us)) => {
                        let now_us = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_micros() as u64)
                            .unwrap_or(sent_us);
                        let rtt_ms = now_us.saturating_sub(sent_us) as f32 / 1000.0;
                        if let Some((new_bps, new_fps, pause_ms)) = abr.on_rtt_sample(rtt_ms) {
                            let _ = reliable_tx.try_send(WireMessage::UpdateBitrate {
                                bitrate_bps: new_bps,
                                fps: new_fps,
                                pause_ms,
                            });
                            if let Ok(mut s) = stats.lock() {
                                s.abr_target_mbps = new_bps as f32 / 1_000_000.0;
                            }
                        }
                        if let Ok(mut s) = stats.lock() {
                            s.rtt_ms = rtt_ms;
                            s.base_rtt_ms = abr.base_rtt_ms;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }

            stop.store(true, Ordering::SeqCst);
            drop(vid_in_tx);
            drop(aud_tx);
            if let Ok(mut slot) = out_tx_slot.lock() {
                *slot = None;
            }
            let _ = writer_task.await;
            let _ = ping_task.await;
            let _ = dec_thread.join();
            let _ = aud_thread.join();

            if let Ok(mut s) = stats.lock() {
                s.connecting = false;
                s.connected = false;
                s.status_text = "连接已关闭".into();
            }
            egui_ctx.request_repaint();
        });
    }
}
