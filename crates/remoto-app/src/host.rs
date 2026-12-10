use anyhow::Result;
use display_vdd::{DisplayTopologyGuard, list_displays, set_monitor_privacy_blank};
use game_audio::WasapiLoopbackCapture;
use game_input::{
    get_clipboard_text, inject_input_for_monitor, release_all_inputs, set_clipboard_text,
};
use remoto_proto::{
    AuthenticatedHostStream, RemoteDisplayInfo, SessionWelcome, WireMessage, authenticate_as_host,
};
use socket2::SockRef;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore, mpsc};
use video_zerocopy::{CursorKind, EncoderBackendInfo, EncoderConfig, ZeroCopyVideoPipeline};

/// Red-team security limits
const MAX_CONCURRENT_HANDSHAKES: usize = 2; // Caps Argon2id memory to 2 * 19 MiB = 38 MiB
const MAX_CONCURRENT_FILE_TRANSFERS: usize = 4;
const MAX_FILE_TRANSFER_BYTES: u64 = 10 * 1024 * 1024 * 1024; // 10 GiB hard cap per file

struct ActiveFileTransfer {
    path: PathBuf,
    expected_offset: u64,
    total_size: u64,
}

#[derive(Debug, Clone, Default)]
pub struct HostStats {
    pub running: bool,
    pub listen_addr: String,
    pub connected_client: Option<String>,
    pub encoder_info: Option<EncoderBackendInfo>,
    pub live_fps: f32,
    pub live_bitrate_mbps: f32,
    pub avg_encode_ms: f32,
    pub last_error: Option<String>,
    pub privacy_blank: bool,
}

pub struct HostController {
    /// Per-generation stop token so `start()` never races with the previous listener!
    active_stop: std::sync::Mutex<Arc<AtomicBool>>,
    /// Handle to the active listener task so a restart awaits socket release before rebinding.
    listener_task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    /// When true, automatically engages `WDA_EXCLUDEFROMCAPTURE` black privacy curtain whenever a remote client connects.
    auto_privacy: Arc<AtomicBool>,
    pub stats: Arc<Mutex<HostStats>>,
    runtime: tokio::runtime::Handle,
}

impl HostController {
    pub fn new(runtime: tokio::runtime::Handle) -> Self {
        Self {
            active_stop: std::sync::Mutex::new(Arc::new(AtomicBool::new(true))),
            listener_task: Arc::new(Mutex::new(None)),
            auto_privacy: Arc::new(AtomicBool::new(false)),
            stats: Arc::new(Mutex::new(HostStats::default())),
            runtime,
        }
    }

    pub fn set_auto_privacy(&self, enabled: bool) {
        self.auto_privacy.store(enabled, Ordering::Relaxed);
    }

    pub fn set_local_privacy_blank(&self, blank: bool) {
        set_monitor_privacy_blank(blank);
        let stats = self.stats.clone();
        self.runtime.spawn(async move {
            let mut s = stats.lock().await;
            s.privacy_blank = blank;
        });
    }

    pub fn start(
        &self,
        bind_addr: String,
        password: String,
        initial_config: EncoderConfig,
        allow_file_transfer: bool,
    ) {
        // Signal previous listener generation to stop and allocate a brand new stop token.
        let my_stop = {
            let mut guard = self.active_stop.lock().unwrap();
            guard.store(true, Ordering::SeqCst);
            let fresh = Arc::new(AtomicBool::new(false));
            *guard = fresh.clone();
            fresh
        };

        let stats = self.stats.clone();
        let listener_slot = self.listener_task.clone();
        let auto_privacy = self.auto_privacy.clone();
        let rt_handle = self.runtime.clone();

        let handle = self.runtime.spawn(async move {
            // Wait for any previous listener task to drop its TcpListener cleanly before rebinding!
            if let Some(prev_handle) = listener_slot.lock().await.take() {
                let _ = tokio::time::timeout(Duration::from_secs(2), prev_handle).await;
            }

            if my_stop.load(Ordering::SeqCst) {
                return;
            }

            {
                let mut s = stats.lock().await;
                s.running = true;
                s.listen_addr = bind_addr.clone();
                s.last_error = None;
            }

            let listener = match TcpListener::bind(&bind_addr).await {
                Ok(l) => l,
                Err(e) => {
                    let mut s = stats.lock().await;
                    s.running = false;
                    s.last_error = Some(format!("监听失败 ({bind_addr}): {e}"));
                    return;
                }
            };

            let active_session_stop: Arc<Mutex<Option<Arc<AtomicBool>>>> =
                Arc::new(Mutex::new(None));
            // Per-IP auth rate limiter: (failure_count, window_start)
            // Note: loopback (127.0.0.1 / ::1) uses progressive backoff instead of global 60s ban
            // so one mistyped password over EasyTier smoltcp never locks out all remote peers!
            let auth_failures: Arc<Mutex<HashMap<IpAddr, (u32, Instant)>>> =
                Arc::new(Mutex::new(HashMap::new()));
            // Strict concurrency cap for Argon2id handshakes (prevents memory OOM DoS)
            let handshake_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_HANDSHAKES));

            loop {
                if my_stop.load(Ordering::SeqCst) {
                    if let Some(prev) = active_session_stop.lock().await.take() {
                        prev.store(true, Ordering::SeqCst);
                    }
                    break;
                }

                let accept_res =
                    tokio::time::timeout(Duration::from_millis(250), listener.accept()).await;
                let (stream, peer_addr) = match accept_res {
                    Ok(Ok(pair)) => pair,
                    Ok(Err(e)) => {
                        let mut s = stats.lock().await;
                        s.last_error = Some(format!("Accept 错误: {e}"));
                        continue;
                    }
                    Err(_) => continue,
                };

                let is_loopback_peer = peer_addr.ip().is_loopback();
                let mut loopback_backoff = Duration::ZERO;

                // Check per-IP brute-force rate limit BEFORE acquiring Argon2id semaphore!
                {
                    let mut map = auth_failures.lock().await;
                    map.retain(|_, (_, ts)| ts.elapsed() < Duration::from_secs(60));
                    if let Some((fails, _)) = map.get(&peer_addr.ip()) {
                        if is_loopback_peer {
                            // Progressive backoff (1s..3s) instead of hard 60s lockout on shared loopback proxy
                            if *fails >= 3 {
                                loopback_backoff =
                                    Duration::from_secs((*fails - 2).min(3) as u64);
                            }
                        } else if *fails >= 5 {
                            tracing::warn!(
                                "Rate-limited auth attempt from {} ({} failures)",
                                peer_addr.ip(),
                                fails
                            );
                            continue;
                        }
                    }
                }

                let pwd_clone = password.clone();
                let cfg_clone = initial_config.clone();
                let stats_clone = stats.clone();
                let global_stop_clone = my_stop.clone();
                let active_slot = active_session_stop.clone();
                let auto_privacy_clone = auto_privacy.clone();
                let fail_map = auth_failures.clone();
                let sem_clone = handshake_sem.clone();
                let session_rt = rt_handle.clone();

                // Authenticate FIRST in an isolated semaphore-bounded task (with 10s timeout,
                // ZERO GPU allocation, and WITHOUT kicking the current legitimate user!).
                tokio::spawn(async move {
                    if !loopback_backoff.is_zero() {
                        tokio::time::sleep(loopback_backoff).await;
                    }

                    // Acquire Argon2id handshake permit (drop connection if overloaded > 3s)
                    let permit = match tokio::time::timeout(
                        Duration::from_secs(3),
                        sem_clone.acquire_owned(),
                    )
                    .await
                    {
                        Ok(Ok(p)) => p,
                        _ => {
                            tracing::warn!("Handshake concurrency limit reached, dropping {peer_addr}");
                            return;
                        }
                    };

                    let authed = match authenticate_as_host(stream, &pwd_clone).await {
                        Ok(a) => {
                            drop(permit);
                            fail_map.lock().await.remove(&peer_addr.ip());
                            a
                        }
                        Err(e) => {
                            drop(permit);
                            {
                                let mut map = fail_map.lock().await;
                                let entry = map
                                    .entry(peer_addr.ip())
                                    .or_insert_with(|| (0, Instant::now()));
                                if entry.1.elapsed() >= Duration::from_secs(60) {
                                    *entry = (1, Instant::now());
                                } else {
                                    entry.0 = entry.0.saturating_add(1);
                                }
                            }
                            let mut s = stats_clone.lock().await;
                            s.last_error = Some(format!("客户端 {peer_addr} 鉴权失败: {e}"));
                            return;
                        }
                    };

                    if global_stop_clone.load(Ordering::SeqCst) {
                        return;
                    }

                    // Auth succeeded! NOW cleanly replace any previous active session.
                    let session_stop = Arc::new(AtomicBool::new(false));
                    {
                        let mut slot = active_slot.lock().await;
                        if let Some(prev) = slot.take() {
                            prev.store(true, Ordering::SeqCst);
                        }
                        *slot = Some(session_stop.clone());
                    }

                    let _ = handle_authenticated_session(
                        authed,
                        peer_addr,
                        cfg_clone,
                        allow_file_transfer,
                        auto_privacy_clone,
                        stats_clone.clone(),
                        global_stop_clone,
                        session_stop,
                        session_rt,
                    )
                    .await;

                    let mut s = stats_clone.lock().await;
                    if s.connected_client.as_deref() == Some(&peer_addr.to_string()) {
                        s.connected_client = None;
                        s.live_fps = 0.0;
                        s.live_bitrate_mbps = 0.0;
                        s.privacy_blank = false;
                    }
                });
            }

            let mut s = stats.lock().await;
            s.running = false;
            s.connected_client = None;
        });

        let slot_store = self.listener_task.clone();
        self.runtime.spawn(async move {
            *slot_store.lock().await = Some(handle);
        });
    }

    pub fn stop(&self) {
        if let Ok(guard) = self.active_stop.lock() {
            guard.store(true, Ordering::SeqCst);
        }
    }
}

/// Sub-millisecond high-resolution waitable timer on Windows (avoids 15.6ms `std::thread::sleep` drift!).
#[cfg(windows)]
struct HighResTimer {
    handle: windows::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl HighResTimer {
    fn new() -> Option<Self> {
        use windows::Win32::System::Threading::{
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW,
        };
        const TIMER_ALL_ACCESS: u32 = 0x001F_0003;
        unsafe {
            let handle = CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
            .ok()?;
            Some(Self { handle })
        }
    }

    fn sleep(&self, dur: Duration) {
        use windows::Win32::System::Threading::{SetWaitableTimer, WaitForSingleObject};
        let due_100ns = -((dur.as_nanos() / 100) as i64).max(1);
        unsafe {
            if SetWaitableTimer(self.handle, &due_100ns, 0, None, None, false).is_ok() {
                let _ = WaitForSingleObject(self.handle, 200);
            } else {
                std::thread::sleep(dur);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for HighResTimer {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_authenticated_session(
    authed: AuthenticatedHostStream,
    peer_addr: SocketAddr,
    mut initial_config: EncoderConfig,
    allow_file_transfer: bool,
    auto_privacy: Arc<AtomicBool>,
    stats: Arc<Mutex<HostStats>>,
    global_stop: Arc<AtomicBool>,
    session_stop: Arc<AtomicBool>,
    rt_handle: tokio::runtime::Handle,
) -> Result<()> {
    let host_name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "RemotoHost".to_string());
    let client_hello = authed.client_hello.clone();
    let is_relay = client_hello.is_relay;

    // Host-side Auto Privacy Mode: automatically blank physical monitors when a remote controller connects
    // (skip pure loopback self-tests so local testing doesn't accidentally black out the user's own screen).
    if auto_privacy.load(Ordering::Relaxed) && !peer_addr.ip().is_loopback() {
        set_monitor_privacy_blank(true);
        let mut s = stats.lock().await;
        s.privacy_blank = true;
    }

    // Apply client's link budget BEFORE creating encoder so opening frames never burst beyond server capacity.
    if is_relay {
        // Support high-bandwidth relay servers (e.g., 200Mbps peak cloud servers) up to 60Mbps / 120fps,
        // while letting client-side RTT-gradient ABR brake immediately during peak-hour throttling.
        let cap_bps = client_hello.max_bitrate_bps.clamp(350_000, 60_000_000);
        initial_config.bitrate_bps_override = Some(cap_bps);
        initial_config.bitrate_mbps = (cap_bps / 1_000_000).max(1);
        initial_config.fps = initial_config.fps.min(client_hello.max_fps.clamp(20, 120));
        // Only downscale resolution when relay budget is genuinely constrained; allow native 2K/4K on high-speed relays!
        if cap_bps <= 1_500_000 {
            if initial_config.width > 1280 || initial_config.width == 0 {
                initial_config.width = 1280;
            }
            if initial_config.height > 720 || initial_config.height == 0 {
                initial_config.height = 720;
            }
        } else if cap_bps <= 6_000_000 {
            if initial_config.width > 1920 || initial_config.width == 0 {
                initial_config.width = 1920;
            }
            if initial_config.height > 1080 || initial_config.height == 0 {
                initial_config.height = 1080;
            }
        }
    } else if client_hello.max_bitrate_bps > 0
        && client_hello.max_bitrate_bps < initial_config.bitrate_bps()
    {
        initial_config.bitrate_bps_override = Some(client_hello.max_bitrate_bps);
        initial_config.bitrate_mbps = (client_hello.max_bitrate_bps / 1_000_000).max(1);
        initial_config.fps = initial_config.fps.min(client_hello.max_fps.max(24));
    }

    // Balance kernel TCP send buffer (SO_SNDBUF):
    // 128KB on high-speed relay sustains ~40-60Mbps at 20-30ms RTT while still capping queue bloat;
    // 512KB on P2P/LAN unlocks full 80Mbps+ bursts.
    {
        let sock_ref = SockRef::from(authed.stream_ref());
        let snd_buf = if is_relay { 128 * 1024 } else { 512 * 1024 };
        let _ = sock_ref.set_send_buffer_size(snd_buf);
    }

    let keyframe_req = Arc::new(AtomicBool::new(true));
    let cursor_overlay_req = Arc::new(AtomicBool::new(false));
    let new_quality_req: Arc<std::sync::Mutex<Option<EncoderConfig>>> =
        Arc::new(std::sync::Mutex::new(None));
    let hot_bitrate_req: Arc<std::sync::Mutex<Option<(u32, u32, u16)>>> =
        Arc::new(std::sync::Mutex::new(None));
    let switch_display_req: Arc<std::sync::Mutex<Option<u32>>> =
        Arc::new(std::sync::Mutex::new(None));
    let monitor_rect = Arc::new(std::sync::Mutex::new((0i32, 0i32, 1920u32, 1080u32)));

    // Depth-1 video channel (Latest-Wins / zero FIFO buildup)
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<WireMessage>(32);
    let (vid_tx, mut vid_rx) = mpsc::channel::<WireMessage>(1);
    let (aud_tx, mut aud_rx) = mpsc::channel::<WireMessage>(4);

    let (ready_tx, ready_rx) =
        tokio::sync::oneshot::channel::<Result<(EncoderBackendInfo, u32, u32)>>();

    let vid_stop = session_stop.clone();
    let vid_global_stop = global_stop.clone();
    let vid_kf = keyframe_req.clone();
    let vid_cursor_overlay = cursor_overlay_req.clone();
    let vid_q = new_quality_req.clone();
    let vid_hot_br = hot_bitrate_req.clone();
    let vid_sw = switch_display_req.clone();
    let vid_mon = monitor_rect.clone();
    let vid_stats = stats.clone();
    let vid_ctrl_tx = ctrl_tx.clone();
    let mut vid_cfg = initial_config.clone();

    let vid_thread = std::thread::spawn(move || {
        #[cfg(windows)]
        let hi_timer = HighResTimer::new();

        let mut pipeline = match ZeroCopyVideoPipeline::new(vid_cfg.clone()) {
            Ok(p) => {
                if let Ok(mut mr) = vid_mon.lock() {
                    *mr = p.monitor_rect();
                }
                let _ = ready_tx.send(Ok((
                    p.backend_info.clone(),
                    p.config().width,
                    p.config().height,
                )));
                p
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                vid_stop.store(true, Ordering::SeqCst);
                return;
            }
        };

        let mut stat_start = Instant::now();
        let mut last_encoded_at = Instant::now();
        let mut last_static_ping = Instant::now();
        let mut frames_in_window = 0u32;
        let mut bytes_in_window = 0usize;
        let mut enc_us_accum = 0u64;
        let mut last_cursor_kind = CursorKind::Arrow;
        let mut cur_cursor_overlay = false;

        while !vid_stop.load(Ordering::SeqCst) && !vid_global_stop.load(Ordering::SeqCst) {
            let loop_start = Instant::now();

            // Sync cursor overlay toggle (true only in FPS locked mode)
            let want_overlay = vid_cursor_overlay.load(Ordering::Relaxed);
            if want_overlay != cur_cursor_overlay {
                cur_cursor_overlay = want_overlay;
                pipeline.set_cursor_overlay(cur_cursor_overlay);
            }

            // Poll cursor shape for 0ms local hardware cursor rendering on client
            if !cur_cursor_overlay {
                let kind = pipeline.poll_cursor_kind();
                if kind != last_cursor_kind {
                    last_cursor_kind = kind;
                    let _ = vid_ctrl_tx.try_send(WireMessage::CursorShape(kind));
                }
            }

            // Hot online bitrate/FPS update from ABR (0ms hitch, optional queue-drain pause!)
            if let Ok(mut guard) = vid_hot_br.lock()
                && let Some((bps, fps, pause_ms)) = guard.take()
            {
                pipeline.update_bitrate_bps(bps, fps);
                vid_cfg = pipeline.config().clone();
                if pause_ms > 0 {
                    let pause = Duration::from_millis((pause_ms as u64).min(250));
                    #[cfg(windows)]
                    if let Some(t) = &hi_timer {
                        t.sleep(pause);
                    } else {
                        std::thread::sleep(pause);
                    }
                    #[cfg(not(windows))]
                    std::thread::sleep(pause);
                }
            }

            // Quality preset update: hot-update if resolution/codec/display unchanged!
            if let Ok(mut guard) = vid_q.lock()
                && let Some(next_cfg) = guard.take()
            {
                let cur = pipeline.config();
                let same_geometry = (next_cfg.width == 0 || next_cfg.width == cur.width)
                    && (next_cfg.height == 0 || next_cfg.height == cur.height)
                    && next_cfg.codec == cur.codec
                    && next_cfg.display_index == cur.display_index;
                if same_geometry {
                    pipeline.update_bitrate_bps(next_cfg.bitrate_bps(), next_cfg.fps);
                    vid_cfg = pipeline.config().clone();
                } else if let Ok(mut new_pipe) = ZeroCopyVideoPipeline::new(next_cfg.clone()) {
                    new_pipe.set_cursor_overlay(cur_cursor_overlay);
                    vid_cfg = new_pipe.config().clone();
                    if let Ok(mut mr) = vid_mon.lock() {
                        *mr = new_pipe.monitor_rect();
                    }
                    pipeline = new_pipe;
                    vid_kf.store(true, Ordering::SeqCst);
                }
            }

            if let Ok(mut guard) = vid_sw.lock()
                && let Some(new_idx) = guard.take()
            {
                let mut next_cfg = vid_cfg.clone();
                next_cfg.display_index = new_idx;
                next_cfg.width = 0;
                next_cfg.height = 0;
                if let Ok(mut new_pipe) = ZeroCopyVideoPipeline::new(next_cfg) {
                    new_pipe.set_cursor_overlay(cur_cursor_overlay);
                    vid_cfg = new_pipe.config().clone();
                    if let Ok(mut mr) = vid_mon.lock() {
                        *mr = new_pipe.monitor_rect();
                    }
                    pipeline = new_pipe;
                    vid_kf.store(true, Ordering::SeqCst);
                }
            }

            let kf_wanted = vid_kf.swap(false, Ordering::SeqCst);
            if kf_wanted {
                pipeline.request_keyframe();
            }

            let target_interval = Duration::from_micros(1_000_000 / vid_cfg.fps.max(1) as u64);
            let cap_timeout_ms = (target_interval.as_millis() as u32).clamp(2, 16);

            // Smart static frame skip: only force-encode on keyframe request (not 1Hz redundant IDR!)
            let force_encode = kf_wanted;

            match pipeline.capture_and_encode(cap_timeout_ms, force_encode) {
                Ok(Some(frame)) => {
                    last_encoded_at = Instant::now();
                    frames_in_window += 1;
                    bytes_in_window += frame.data.len();
                    enc_us_accum += frame.encode_time_us;

                    let msg = WireMessage::VideoFrame {
                        pts_us: frame.pts_us,
                        is_keyframe: frame.is_keyframe,
                        encode_time_us: frame.encode_time_us,
                        width: frame.width,
                        height: frame.height,
                        codec: frame.codec,
                        data: frame.data,
                    };

                    // Bounded 25ms send: if network/socket is congested, drop frame & request fresh IDR
                    // rather than building up a multi-second TCP bufferbloat queue!
                    match vid_tx.try_send(msg) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Closed(_)) => break,
                        Err(mpsc::error::TrySendError::Full(m)) => {
                            let send_res = rt_handle.block_on(async {
                                tokio::time::timeout(Duration::from_millis(25), vid_tx.send(m))
                                    .await
                            });
                            match send_res {
                                Ok(Ok(())) => {}
                                Ok(Err(_)) => break, // channel closed
                                Err(_) => {
                                    // Congestion timeout: drop stale frame and break reference chain with next IDR
                                    vid_kf.store(true, Ordering::SeqCst);
                                }
                            }
                        }
                    }

                    let elapsed = stat_start.elapsed().as_secs_f32();
                    if elapsed >= 1.0 {
                        let fps = frames_in_window as f32 / elapsed;
                        let mbps = (bytes_in_window as f32 * 8.0) / (elapsed * 1_000_000.0);
                        let avg_ms = if frames_in_window > 0 {
                            (enc_us_accum as f32 / frames_in_window as f32) / 1000.0
                        } else {
                            0.0
                        };
                        if let Ok(mut s) = vid_stats.try_lock() {
                            s.live_fps = fps;
                            s.live_bitrate_mbps = mbps;
                            s.avg_encode_ms = avg_ms;
                        }
                        stat_start = Instant::now();
                        frames_in_window = 0;
                        bytes_in_window = 0;
                        enc_us_accum = 0;
                    }
                }
                Ok(None) => {
                    // Desktop is static -> notify client every 500ms so HUD shows "静态省流" instead of fake low FPS
                    if last_encoded_at.elapsed() >= Duration::from_millis(350)
                        && last_static_ping.elapsed() >= Duration::from_millis(500)
                    {
                        last_static_ping = Instant::now();
                        let _ = vid_ctrl_tx.try_send(WireMessage::StaticKeepalive);
                    }
                }
                Err(e) => {
                    tracing::warn!("Video pipeline error ({e}), recreating...");
                    std::thread::sleep(Duration::from_millis(150));
                    if let Ok(mut new_pipe) = ZeroCopyVideoPipeline::new(vid_cfg.clone()) {
                        new_pipe.set_cursor_overlay(cur_cursor_overlay);
                        if let Ok(mut mr) = vid_mon.lock() {
                            *mr = new_pipe.monitor_rect();
                        }
                        pipeline = new_pipe;
                        vid_kf.store(true, Ordering::SeqCst);
                    }
                }
            }

            let spent = loop_start.elapsed();
            if spent < target_interval {
                let remain = target_interval - spent;
                #[cfg(windows)]
                if let Some(t) = &hi_timer {
                    t.sleep(remain);
                } else {
                    std::thread::sleep(remain);
                }
                #[cfg(not(windows))]
                std::thread::sleep(remain);
            }
        }
    });

    let (encoder_info, actual_w, actual_h) = match ready_rx.await? {
        Ok(info) => info,
        Err(e) => {
            session_stop.store(true, Ordering::SeqCst);
            let _ = vid_thread.join();
            return Err(e);
        }
    };

    let displays: Vec<RemoteDisplayInfo> = list_displays()
        .into_iter()
        .map(|d| RemoteDisplayInfo {
            index: d.index,
            name: d.adapter_string,
            width: d.width,
            height: d.height,
            is_primary: d.is_primary,
            is_virtual: d.is_virtual_vdd,
        })
        .collect();

    let welcome = SessionWelcome {
        host_name,
        encoder_info: encoder_info.clone(),
        width: actual_w,
        height: actual_h,
        fps: initial_config.fps,
        codec: initial_config.codec,
        displays,
        active_display: initial_config.display_index,
    };

    let (mut reader, mut writer) = match authed.finish_with_welcome(&welcome).await {
        Ok(rw) => rw,
        Err(e) => {
            session_stop.store(true, Ordering::SeqCst);
            let _ = vid_thread.join();
            return Err(e);
        }
    };

    {
        let mut s = stats.lock().await;
        s.connected_client = Some(peer_addr.to_string());
        s.encoder_info = Some(encoder_info);
        s.last_error = None;
    }

    // Priority-ordered writer task: Control (Pong/Cursor) > Audio (32-48kbps Opus) > Video!
    let writer_stop = session_stop.clone();
    let writer_global_stop = global_stop.clone();
    let writer_task = tokio::spawn(async move {
        let mut stop_poll = tokio::time::interval(Duration::from_millis(100));
        loop {
            if writer_stop.load(Ordering::SeqCst) || writer_global_stop.load(Ordering::SeqCst) {
                break;
            }
            let msg = tokio::select! {
                biased;
                Some(m) = ctrl_rx.recv() => m,
                Some(m) = aud_rx.recv() => m,
                Some(m) = vid_rx.recv() => m,
                _ = stop_poll.tick() => continue,
                else => break,
            };
            if tokio::time::timeout(Duration::from_secs(5), writer.send(&msg))
                .await
                .map_or(true, |r| r.is_err())
            {
                break;
            }
        }
        writer_stop.store(true, Ordering::SeqCst);
    });

    // Bidirectional clipboard sync: watch host clipboard and push changes to client!
    let last_remote_clip = Arc::new(std::sync::Mutex::new(String::new()));
    let clip_stop = session_stop.clone();
    let clip_global_stop = global_stop.clone();
    let clip_ctrl_tx = ctrl_tx.clone();
    let clip_remote_ref = last_remote_clip.clone();
    let clip_task = tokio::spawn(async move {
        let mut last_seen = get_clipboard_text().unwrap_or_default();
        while !clip_stop.load(Ordering::SeqCst) && !clip_global_stop.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(600)).await;
            if let Some(cur) = get_clipboard_text()
                && !cur.is_empty()
                && cur != last_seen
                && cur.len() <= 256 * 1024
            {
                last_seen = cur.clone();
                let from_client = clip_remote_ref
                    .lock()
                    .map(|g| *g == cur)
                    .unwrap_or(false);
                if !from_client {
                    let _ = clip_ctrl_tx.try_send(WireMessage::ClipboardText(cur));
                }
            }
        }
    });

    // WASAPI 10ms Opus loopback audio thread (64kbps stereo + silence skip!)
    let aud_stop = session_stop.clone();
    let aud_global_stop = global_stop.clone();
    let opus_bitrate = 64_000;
    let aud_thread = std::thread::spawn(move || {
        #[cfg(windows)]
        let hi_timer = HighResTimer::new();
        if let Ok(mut cap) = WasapiLoopbackCapture::with_bitrate_bps(opus_bitrate) {
            while !aud_stop.load(Ordering::SeqCst) && !aud_global_stop.load(Ordering::SeqCst) {
                if let Ok(pkts) = cap.poll_packets() {
                    for pkt in pkts {
                        let _ = aud_tx.try_send(WireMessage::AudioFrame(pkt));
                    }
                }
                let wait = Duration::from_millis(10);
                #[cfg(windows)]
                if let Some(t) = &hi_timer {
                    t.sleep(wait);
                } else {
                    std::thread::sleep(wait);
                }
                #[cfg(not(windows))]
                std::thread::sleep(wait);
            }
        }
    });

    let mut super_screen_guard: Option<DisplayTopologyGuard> = None;
    let mut active_file_transfers: HashMap<u64, ActiveFileTransfer> = HashMap::new();

    // Reader loop
    while !session_stop.load(Ordering::SeqCst) && !global_stop.load(Ordering::SeqCst) {
        match reader.recv().await {
            Ok(WireMessage::Input(ev)) => {
                let (mx, my, mw, mh) = monitor_rect
                    .lock()
                    .map(|r| *r)
                    .unwrap_or((0, 0, actual_w, actual_h));
                let _ = inject_input_for_monitor(&ev, mx, my, mw, mh);
            }
            Ok(WireMessage::Ping(ts)) => {
                let _ = ctrl_tx.try_send(WireMessage::Pong(ts));
            }
            Ok(WireMessage::RequestKeyframe) => {
                keyframe_req.store(true, Ordering::SeqCst);
            }
            Ok(WireMessage::SetCursorOverlay(enable)) => {
                cursor_overlay_req.store(enable, Ordering::Relaxed);
            }
            Ok(WireMessage::UpdateBitrate {
                bitrate_bps,
                fps,
                pause_ms,
            }) => {
                if let Ok(mut g) = hot_bitrate_req.lock() {
                    *g = Some((bitrate_bps, fps, pause_ms));
                }
            }
            Ok(WireMessage::UpdateQuality(cfg)) => {
                if let Ok(mut g) = new_quality_req.lock() {
                    *g = Some(cfg);
                }
            }
            Ok(WireMessage::SwitchDisplay(idx)) => {
                if let Ok(mut g) = switch_display_req.lock() {
                    *g = Some(idx);
                }
            }
            Ok(WireMessage::ToggleSuperScreen(enable)) => {
                if enable {
                    if super_screen_guard.is_none()
                        && let Ok(Some(guard)) = DisplayTopologyGuard::collapse_to_single_display()
                    {
                        super_screen_guard = Some(guard);
                        if let Ok(mut g) = switch_display_req.lock() {
                            *g = Some(0);
                        }
                    }
                } else if let Some(mut guard) = super_screen_guard.take() {
                    guard.restore();
                    if let Ok(mut g) = switch_display_req.lock() {
                        *g = Some(0);
                    }
                }
            }
            Ok(WireMessage::ClipboardText(text)) => {
                if let Ok(mut g) = last_remote_clip.lock() {
                    *g = text.clone();
                }
                let _ = set_clipboard_text(&text);
            }
            Ok(WireMessage::FileTransfer { filename, data }) => {
                if !allow_file_transfer || (data.len() as u64) > MAX_FILE_TRANSFER_BYTES {
                    continue;
                }
                if let Ok(dst) = allocate_unique_download_path(&filename) {
                    let _ = std::fs::write(dst, data);
                }
            }
            Ok(WireMessage::FileChunk {
                transfer_id,
                filename,
                offset,
                total_size,
                data,
            }) => {
                if !allow_file_transfer {
                    let _ = ctrl_tx.try_send(WireMessage::FileTransferAck {
                        transfer_id,
                        ok: false,
                        message: "被控端已关闭「允许远程传入文件」安全开关".into(),
                    });
                    continue;
                }
                // Strict red-team bounds: reject oversized files, arbitrary seeks, and transfer flooding
                if total_size > MAX_FILE_TRANSFER_BYTES
                    || offset > total_size
                    || offset.saturating_add(data.len() as u64) > total_size
                {
                    tracing::warn!(
                        "Rejected invalid FileChunk (id={transfer_id}, offset={offset}, len={}, total={total_size})",
                        data.len()
                    );
                    let _ = ctrl_tx.try_send(WireMessage::FileTransferAck {
                        transfer_id,
                        ok: false,
                        message: "文件超出大小限制或偏移非法".into(),
                    });
                    continue;
                }

                let transfer = if let Some(t) = active_file_transfers.get_mut(&transfer_id) {
                    if offset != t.expected_offset || total_size != t.total_size {
                        tracing::warn!(
                            "Rejected non-sequential FileChunk (id={transfer_id}, got offset={offset}, expected={})",
                            t.expected_offset
                        );
                        continue;
                    }
                    t
                } else {
                    if offset != 0 || active_file_transfers.len() >= MAX_CONCURRENT_FILE_TRANSFERS {
                        tracing::warn!(
                            "Rejected new FileChunk (offset={offset}, active={})",
                            active_file_transfers.len()
                        );
                        let _ = ctrl_tx.try_send(WireMessage::FileTransferAck {
                            transfer_id,
                            ok: false,
                            message: "同时传输的文件数过多，请稍候重试".into(),
                        });
                        continue;
                    }
                    let Ok(p) = allocate_unique_download_path(&filename) else {
                        let _ = ctrl_tx.try_send(WireMessage::FileTransferAck {
                            transfer_id,
                            ok: false,
                            message: format!("被控端无法创建保存路径 ({filename})"),
                        });
                        continue;
                    };
                    active_file_transfers.insert(
                        transfer_id,
                        ActiveFileTransfer {
                            path: p,
                            expected_offset: 0,
                            total_size,
                        },
                    );
                    active_file_transfers.get_mut(&transfer_id).unwrap()
                };

                match OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&transfer.path)
                {
                    Ok(mut f) => {
                        if let Err(e) = f.write_all(&data) {
                            let _ = ctrl_tx.try_send(WireMessage::FileTransferAck {
                                transfer_id,
                                ok: false,
                                message: format!("被控端写入失败: {e}"),
                            });
                            active_file_transfers.remove(&transfer_id);
                            continue;
                        }
                        transfer.expected_offset =
                            transfer.expected_offset.saturating_add(data.len() as u64);
                    }
                    Err(e) => {
                        let _ = ctrl_tx.try_send(WireMessage::FileTransferAck {
                            transfer_id,
                            ok: false,
                            message: format!("被控端打开目标文件失败: {e}"),
                        });
                        active_file_transfers.remove(&transfer_id);
                        continue;
                    }
                }
                if transfer.expected_offset >= total_size {
                    let saved = transfer.path.display().to_string();
                    active_file_transfers.remove(&transfer_id);
                    let _ = ctrl_tx.try_send(WireMessage::FileTransferAck {
                        transfer_id,
                        ok: true,
                        message: format!("文件已保存至对方: {saved}"),
                    });
                }
            }
            Ok(WireMessage::TogglePrivacyScreen(blank)) => {
                set_monitor_privacy_blank(blank);
                if let Ok(mut s) = stats.try_lock() {
                    s.privacy_blank = blank;
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }

    // Always restore physical monitor privacy screen, multi-monitor layout, and release stuck keys!
    set_monitor_privacy_blank(false);
    release_all_inputs();
    if let Some(mut guard) = super_screen_guard.take() {
        guard.restore();
    }

    session_stop.store(true, Ordering::SeqCst);
    drop(ctrl_tx);
    let _ = writer_task.await;
    let _ = clip_task.await;
    let _ = vid_thread.join();
    let _ = aud_thread.join();
    Ok(())
}

/// Allocates a safe, non-overwriting path inside `Downloads\RemotoControl\`.
fn allocate_unique_download_path(filename: &str) -> Result<PathBuf> {
    let safe_name = Path::new(filename)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("received_file.bin");
    let dir = std::env::var("USERPROFILE")
        .map(|p| PathBuf::from(p).join("Downloads").join("RemotoControl"))
        .unwrap_or_else(|_| PathBuf::from("RemotoControl_Files"));
    std::fs::create_dir_all(&dir)?;

    let candidate = dir.join(safe_name);
    if !candidate.exists() {
        return Ok(candidate);
    }

    let stem = Path::new(safe_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = Path::new(safe_name).extension().and_then(|s| s.to_str());

    for idx in 1..10_000u32 {
        let numbered = match ext {
            Some(e) => format!("{stem} ({idx}).{e}"),
            None => format!("{stem} ({idx})"),
        };
        let p = dir.join(numbered);
        if !p.exists() {
            return Ok(p);
        }
    }
    Ok(candidate)
}
