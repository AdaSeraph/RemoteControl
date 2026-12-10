#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod client;
mod config;
mod host;
mod mesh_engine;
mod theme;
mod tray;
mod updater;

use client::{ClientController, ConnectTarget};
use config::{AppConfig, CloseBehavior, parse_device_code, smoltcp_proxy_ipv4_for_code};
use display_vdd::{
    DisplayInfo, list_displays, list_supported_modes, set_autostart_enabled, set_display_mode,
};
use eframe::egui::{self, Align, Color32, CornerRadius, Layout, Margin, RichText, Stroke, Vec2};
use game_input::{InputEvent, MouseBtn, get_clipboard_text, is_vigembus_installed};
use host::HostController;
use mesh_engine::{DiscoveredDevice, EmbeddedMeshEngine, HOST_STREAM_PORT};
use net_bypass_p2p::select_best_physical_nic;
use remoto_proto::WireMessage;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use tray::{TrayController, TrayEvent};
use updater::{APP_VERSION, AutoUpdater, UpdateConfig, UpdateState};
use video_zerocopy::{CursorKind, EncoderConfig, QualityPreset, VideoCodec};

#[derive(PartialEq, Eq, Clone)]
enum NavPage {
    DeviceDetail(u32), // raw 9-digit device_code
    AllDevices,
    RemoteAssist,
    Settings,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum SettingsTab {
    General,
    Security,
    Keyboard,
    Network,
}

struct RemotoApp {
    _runtime: tokio::runtime::Runtime,
    cfg: AppConfig,
    nav: NavPage,
    settings_tab: SettingsTab,
    sidebar_devices_open: bool,
    sidebar_assist_open: bool,

    // Onboarding
    onboarding_passphrase: String,

    // Engines
    host: Arc<HostController>,
    client: Arc<ClientController>,
    mesh: Arc<EmbeddedMeshEngine>,
    tray: TrayController,
    updater: AutoUpdater,
    gpu_short_name: String,
    displays: Vec<DisplayInfo>,
    supported_modes: Vec<(u32, u32, u32)>,

    // Window / tray / async dialog state
    window_hidden: bool,
    is_maximized: bool,
    allow_exit: bool,
    show_close_dialog: bool,
    close_dialog_remember: bool,
    dwm_rounded_applied: bool,
    file_pick_rx: Option<mpsc::Receiver<Option<Vec<PathBuf>>>>,

    // Remote Assist inputs
    assist_target: String,
    assist_password: String,
    show_local_password: bool,

    // Remote session state
    remote_texture: Option<egui::TextureHandle>,
    fps_relative_mouse: bool,
    last_sent_norm: Option<(f32, f32)>,
    loopback_allow_input: bool,
    remote_privacy_on: bool,
    local_privacy_active: bool,
    remote_super_screen_on: bool,
    super_screen_auto_applied: bool,
    is_fullscreen: bool,
    topbar_collapsed: bool,
    gaming_mode_active: bool,

    // Client-side pressed key/modifier tracking (prevents stuck keys on focus loss / disconnect)
    pressed_remote_keys: HashSet<u16>,
    pressed_remote_buttons: HashSet<MouseBtn>,
    last_mod_ctrl: bool,
    last_mod_shift: bool,
    last_mod_alt: bool,
    was_focused: bool,

    // Toast
    toast: Option<(String, Instant)>,
}

impl RemotoApp {
    fn new(cc: &eframe::CreationContext<'_>, start_minimized: bool) -> Self {
        let cfg = AppConfig::load();
        theme::apply_uu_theme(&cc.egui_ctx, cfg.dark_mode);

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("Failed to create Tokio runtime");
        let handle = runtime.handle().clone();

        let displays = list_displays();
        let supported_modes = displays
            .first()
            .map(|d| list_supported_modes(&d.device_name))
            .unwrap_or_default();
        let gpu_short_name = displays
            .first()
            .map(|d| shorten_gpu_name(&d.adapter_string))
            .unwrap_or_else(|| "Windows PC".into());

        let host = Arc::new(HostController::new(handle.clone()));
        host.set_auto_privacy(cfg.auto_privacy_on_controlled);
        let client = Arc::new(ClientController::new(handle.clone(), cc.egui_ctx.clone()));
        let mesh = Arc::new(EmbeddedMeshEngine::new(handle.clone()));
        let updater = AutoUpdater::new(
            handle,
            UpdateConfig {
                manifest_url: cfg.update_manifest_url.clone(),
                github_token: cfg.update_github_token.clone(),
            },
        );
        updater.check_for_updates(true);
        let quit_client = client.clone();
        let quit_host = host.clone();
        let quit_mesh = mesh.clone();
        let tray = TrayController::start(
            cc.egui_ctx.clone(),
            Arc::new(move || {
                quit_client.disconnect();
                quit_host.stop();
                quit_mesh.stop_blocking();
            }),
        );
        let initial_code = cfg.device_code;

        let mut app = Self {
            _runtime: runtime,
            onboarding_passphrase: cfg.passphrase.clone(),
            gaming_mode_active: cfg.quality_preset != QualityPreset::OfficeLowBandwidth,
            cfg,
            nav: NavPage::DeviceDetail(initial_code),
            settings_tab: SettingsTab::General,
            sidebar_devices_open: true,
            sidebar_assist_open: true,
            host,
            client,
            mesh,
            tray,
            updater,
            gpu_short_name,
            displays,
            supported_modes,
            window_hidden: start_minimized,
            is_maximized: false,
            allow_exit: false,
            show_close_dialog: false,
            close_dialog_remember: false,
            dwm_rounded_applied: false,
            file_pick_rx: None,
            assist_target: String::new(),
            assist_password: String::new(),
            show_local_password: false,
            remote_texture: None,
            fps_relative_mouse: false,
            last_sent_norm: None,
            loopback_allow_input: false,
            remote_privacy_on: false,
            local_privacy_active: false,
            remote_super_screen_on: false,
            super_screen_auto_applied: false,
            is_fullscreen: false,
            topbar_collapsed: false,
            pressed_remote_keys: HashSet::new(),
            pressed_remote_buttons: HashSet::new(),
            last_mod_ctrl: false,
            last_mod_shift: false,
            last_mod_alt: false,
            was_focused: true,
            toast: None,
        };

        if !app.cfg.passphrase.trim().is_empty() {
            app.start_background_services();
        }
        app
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn release_all_remote_inputs(&mut self) {
        for vk in self.pressed_remote_keys.drain() {
            self.client.send_input(InputEvent::Key {
                vk,
                scan: 0,
                pressed: false,
            });
        }
        for button in self.pressed_remote_buttons.drain() {
            self.client
                .send_input(InputEvent::MouseButton { button, pressed: false });
        }
        if self.last_mod_ctrl {
            self.last_mod_ctrl = false;
            self.client.send_input(InputEvent::Key {
                vk: 0xA2,
                scan: 0,
                pressed: false,
            });
        }
        if self.last_mod_shift {
            self.last_mod_shift = false;
            self.client.send_input(InputEvent::Key {
                vk: 0xA0,
                scan: 0,
                pressed: false,
            });
        }
        if self.last_mod_alt {
            self.last_mod_alt = false;
            self.client.send_input(InputEvent::Key {
                vk: 0xA4,
                scan: 0,
                pressed: false,
            });
        }
    }

    fn all_devices(&self) -> Vec<DiscoveredDevice> {
        let mut list: Vec<DiscoveredDevice> = self
            .mesh
            .status
            .lock()
            .unwrap()
            .devices
            .iter()
            .filter(|d| d.same_passphrase)
            .cloned()
            .collect();
        list.push(DiscoveredDevice {
            name: self.cfg.device_name.clone(),
            raw_device_code: self.cfg.device_code,
            device_code: self.cfg.formatted_device_code(),
            gpu_label: self.gpu_short_name.clone(),
            mesh_proxy_ip: None,
            lan_ip: Some(std::net::Ipv4Addr::LOCALHOST),
            rtt_ms: 0.5,
            is_p2p: true,
            is_self: true,
            same_passphrase: true,
        });
        list
    }

    fn build_encoder_config(&self) -> EncoderConfig {
        let (nw, nh) = self
            .displays
            .first()
            .map(|d| (d.width, d.height))
            .unwrap_or((1920, 1080));

        match self.cfg.quality_preset {
            QualityPreset::OfficeLowBandwidth => {
                let mut c = EncoderConfig::from_preset(QualityPreset::OfficeLowBandwidth, nw, nh);
                c.codec = self.cfg.codec;
                c
            }
            QualityPreset::GamingHighBitrate => {
                let mut c = EncoderConfig::from_preset(QualityPreset::GamingHighBitrate, nw, nh);
                c.codec = self.cfg.codec;
                c
            }
            QualityPreset::Custom => EncoderConfig {
                width: nw,
                height: nh,
                fps: self.cfg.fps,
                bitrate_mbps: self.cfg.bitrate_mbps,
                bitrate_bps_override: None,
                codec: self.cfg.codec,
                low_latency: true,
                zero_b_frames: true,
                gop_frames: u32::MAX,
                display_index: 0,
            },
        }
    }

    fn restart_host_only(&mut self) {
        if self.cfg.allow_remote_control {
            let enc_cfg = self.build_encoder_config();
            self.host.start(
                format!("0.0.0.0:{HOST_STREAM_PORT}"),
                self.cfg.effective_password(),
                enc_cfg,
                self.cfg.allow_file_transfer,
            );
        } else {
            self.host.stop();
        }
    }

    fn start_background_services(&mut self) {
        self.mesh
            .start_or_restart(&self.cfg, self.gpu_short_name.clone());
        self.restart_host_only();
    }

    fn connect_to_device(&mut self, dev: &DiscoveredDevice) {
        if !dev.is_self && !dev.same_passphrase {
            self.assist_target = dev.device_code.clone();
            self.assist_password.clear();
            self.nav = NavPage::RemoteAssist;
            self.show_toast(format!("「{}」口令不同，请输入对方口令后连接", dev.name));
            return;
        }
        let nic = if self.cfg.bypass_vpn {
            select_best_physical_nic().ok()
        } else {
            None
        };
        let target = if dev.is_self {
            ConnectTarget::DirectAddr(format!("127.0.0.1:{HOST_STREAM_PORT}"))
        } else {
            ConnectTarget::Smart {
                lan_ip: dev.lan_ip,
                mesh_proxy_ip: dev.mesh_proxy_ip,
                port: HOST_STREAM_PORT,
            }
        };
        let relay_capped = !dev.is_self && dev.lan_ip.is_none() && !dev.is_p2p;
        let enc_cfg = self.build_encoder_config();
        self.mesh.set_session_active(true);
        self.client.connect(
            target,
            dev.name.clone(),
            self.cfg.effective_password(),
            nic,
            self.cfg.gamepad_enabled,
            relay_capped,
            self.cfg.device_code,
            if dev.is_self { None } else { Some(dev.raw_device_code) },
            self.mesh.status.clone(),
            enc_cfg.bitrate_bps(),
            enc_cfg.fps,
        );
    }

    fn connect_assist(&mut self) {
        let raw = self.assist_target.trim().to_string();
        if raw.is_empty() {
            self.show_toast("请输入伙伴的设备ID或局域网 IP");
            return;
        }
        // Save to recent_connections (keep favorites pinned + latest 8 total)
        let compact = raw.replace(' ', "");
        self.cfg.recent_connections.retain(|x| x != &compact);
        let fav_count = self
            .cfg
            .recent_connections
            .iter()
            .filter(|x| self.cfg.favorite_connections.contains(x))
            .count();
        if self.cfg.favorite_connections.contains(&compact) {
            self.cfg.recent_connections.insert(0, compact);
        } else {
            self.cfg
                .recent_connections
                .insert(fav_count.min(self.cfg.recent_connections.len()), compact);
        }
        self.cfg.recent_connections.truncate(8);
        let _ = self.cfg.save();

        let pwd = if self.assist_password.trim().is_empty() {
            self.cfg.effective_password()
        } else {
            self.assist_password.trim().to_string()
        };
        let nic = if self.cfg.bypass_vpn {
            select_best_physical_nic().ok()
        } else {
            None
        };

        let (target, label) = if let Some(code) = parse_device_code(&raw) {
            if code == self.cfg.device_code {
                (
                    ConnectTarget::DirectAddr(format!("127.0.0.1:{HOST_STREAM_PORT}")),
                    format!("本机 ({raw})"),
                )
            } else {
                let lan_ip = self.mesh.find_lan_ip_for_code(code);
                let proxy_ip = smoltcp_proxy_ipv4_for_code(code);
                (
                    ConnectTarget::Smart {
                        lan_ip,
                        mesh_proxy_ip: Some(proxy_ip),
                        port: HOST_STREAM_PORT,
                    },
                    format!("设备 {raw}"),
                )
            }
        } else {
            let addr = if raw.contains(':') {
                raw.clone()
            } else {
                format!("{raw}:{HOST_STREAM_PORT}")
            };
            (ConnectTarget::DirectAddr(addr.clone()), addr)
        };

        let target_code = parse_device_code(&raw).filter(|&c| c != self.cfg.device_code);
        let relay_capped = target_code.is_some_and(|code| !self.mesh.is_peer_direct_p2p(code));
        let enc_cfg = self.build_encoder_config();
        self.mesh.set_session_active(true);
        self.client.connect(
            target,
            label,
            pwd,
            nic,
            self.cfg.gamepad_enabled,
            relay_capped,
            self.cfg.device_code,
            target_code,
            self.mesh.status.clone(),
            enc_cfg.bitrate_bps(),
            enc_cfg.fps,
        );
    }

    fn send_file_from_path(&mut self, path: PathBuf) {
        self.client.send_file_async(path);
    }

    fn set_fps_mouse_locked(&mut self, ctx: &egui::Context, locked: bool) {
        self.fps_relative_mouse = locked;
        self.last_sent_norm = None;
        let _ = self.client.send_message(WireMessage::SetCursorOverlay(locked));
        ctx.send_viewport_cmd(egui::ViewportCommand::CursorGrab(if locked {
            egui::CursorGrab::Locked
        } else {
            egui::CursorGrab::None
        }));
        ctx.send_viewport_cmd(egui::ViewportCommand::CursorVisible(!locked));
    }

    fn request_close_action(&mut self, ctx: &egui::Context) {
        match self.cfg.close_behavior {
            CloseBehavior::Ask => {
                self.close_dialog_remember = false;
                self.show_close_dialog = true;
            }
            CloseBehavior::MinimizeToTray => self.hide_to_tray(ctx),
            CloseBehavior::Quit => self.quit_app_cleanly(ctx),
        }
    }

    fn quit_app_cleanly(&mut self, _ctx: &egui::Context) {
        self.allow_exit = true;
        self.show_close_dialog = false;
        if self.local_privacy_active {
            self.local_privacy_active = false;
            display_vdd::set_monitor_privacy_blank(false);
        }
        self.release_all_remote_inputs();
        self.client.disconnect();
        self.host.stop();
        self.mesh.stop_blocking();
        self.tray.remove_icon_now();
        // Exit process cleanly right after stopping child processes & removing tray icon,
        // guaranteeing zero lingering zombie processes or ghost tray icons!
        std::process::exit(0);
    }

    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        self.release_all_remote_inputs();
        self.set_fps_mouse_locked(ctx, false);
        if self.is_fullscreen {
            self.is_fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        self.window_hidden = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    }

    fn show_from_tray(&mut self, ctx: &egui::Context) {
        self.window_hidden = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    fn toggle_boss_key(&mut self, ctx: &egui::Context) {
        if self.window_hidden {
            self.show_from_tray(ctx);
            self.client.set_muted(false);
        } else {
            self.client.set_muted(true);
            self.hide_to_tray(ctx);
        }
    }

    // ==================== First-Launch Welcome Screen ====================
    fn ui_onboarding(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(theme::bg_sidebar()))
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(110.0);
                    theme::uu_card().show(ui, |ui| {
                        ui.set_width(400.0);
                        ui.vertical_centered(|ui| {
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new("Remoto 远程")
                                    .size(26.0)
                                    .strong()
                                    .color(theme::text_primary()),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("低延迟高码率 · 办公与游戏远程控制")
                                    .size(13.0)
                                    .color(theme::text_secondary()),
                            );
                            ui.add_space(24.0);
                        });

                        ui.label(RichText::new("设置个人同步口令").size(14.0).strong());
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("两台电脑输入相同口令即可自动发现并绕过全局 VPN 直连。")
                                .size(12.0)
                                .color(theme::text_secondary()),
                        );
                        ui.add_space(12.0);

                        let edit_resp = ui.add(
                            egui::TextEdit::singleline(&mut self.onboarding_passphrase)
                                .hint_text("例如：MyHome2026!（建议 8 位以上，最少 6 位）")
                                .desired_width(f32::INFINITY)
                                .margin(Vec2::new(12.0, 9.0)),
                        );
                        ui.add_space(18.0);

                        let submit = ui
                            .add(theme::primary_button(
                                "立即开启",
                                Vec2::new(ui.available_width(), 40.0),
                            ))
                            .clicked()
                            || (edit_resp.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter)));

                        if submit {
                            let p = self.onboarding_passphrase.trim().to_string();
                            if p.len() < 6 {
                                self.show_toast("为保障端到端加密安全，口令长度至少 6 位");
                            } else {
                                self.cfg.passphrase = p;
                                let _ = self.cfg.save();
                                self.start_background_services();
                                self.show_toast("初始化完成，已开启独立加密隔离 P2P 引擎");
                            }
                        }
                    });
                });
            });
    }

    // ==================== 1:1 UU-Remote Integrated Borderless Titlebar ====================
    fn ui_custom_titlebar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("uu_custom_titlebar")
            .exact_height(44.0)
            .frame(
                egui::Frame::NONE
                    .fill(theme::bg_sidebar())
                    .inner_margin(Margin::symmetric(14, 0)),
            )
            .show(ctx, |ui| {
                let bar_rect = ui.max_rect();
                // Allow dragging the window from the titlebar background
                let drag_resp = ui.interact(
                    bar_rect,
                    egui::Id::new("uu_titlebar_drag"),
                    egui::Sense::click_and_drag(),
                );
                if drag_resp.drag_started_by(egui::PointerButton::Primary) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                if drag_resp.double_clicked() {
                    self.is_maximized = !self.is_maximized;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(self.is_maximized));
                }

                ui.horizontal_centered(|ui| {
                    // Left: 2-tone prism brand logo + Remoto远程
                    let (r, _) = ui.allocate_exact_size(Vec2::splat(22.0), egui::Sense::hover());
                    theme::paint_brand_logo(ui.painter(), r.center());
                    ui.label(
                        RichText::new("Remoto远程")
                            .size(14.0)
                            .strong()
                            .color(theme::text_primary()),
                    );
                    ui.label(
                        RichText::new(format!("v{APP_VERSION}"))
                            .size(11.5)
                            .color(theme::text_secondary()),
                    );
                    match self.updater.state() {
                        UpdateState::Available(info) => {
                            let btn = egui::Button::new(
                                RichText::new(format!("新版本 v{}", info.version))
                                    .size(11.5)
                                    .color(Color32::WHITE),
                            )
                            .fill(theme::ACCENT_BLUE)
                            .corner_radius(CornerRadius::same(10));
                            if ui.add(btn).on_hover_text("点击前往设置更新").clicked() {
                                self.nav = NavPage::Settings;
                                self.settings_tab = SettingsTab::General;
                            }
                        }
                        UpdateState::Downloading { downloaded, total, .. } => {
                            let pct = total
                                .filter(|&t| t > 0)
                                .map(|t| format!("下载更新 {:.0}%", (downloaded as f64 / t as f64) * 100.0))
                                .unwrap_or_else(|| {
                                    format!("下载更新 {:.1}MB", downloaded as f64 / (1024.0 * 1024.0))
                                });
                            ui.label(
                                RichText::new(pct)
                                    .size(11.5)
                                    .color(theme::ACCENT_BLUE),
                            );
                        }
                        UpdateState::ReadyToRestart { info, .. } => {
                            let btn = egui::Button::new(
                                RichText::new(format!("重启更新 v{}", info.version))
                                    .size(11.5)
                                    .color(Color32::WHITE),
                            )
                            .fill(theme::ACCENT_GREEN)
                            .corner_radius(CornerRadius::same(10));
                            if ui.add(btn).clicked() {
                                match self.updater.apply_update_and_spawn_new() {
                                    Ok(()) => self.quit_app_cleanly(ctx),
                                    Err(e) => self.show_toast(format!("应用更新失败: {e}")),
                                }
                            }
                        }
                        _ => {}
                    }

                    // Right: Close-to-tray (×), Maximize/Restore (□), Minimize (—)
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;

                        // Close button (×) -> hides to system tray so unattended host stays online
                        let (cr, close_resp) =
                            ui.allocate_exact_size(Vec2::new(36.0, 30.0), egui::Sense::click());
                        if close_resp.hovered() {
                            ui.painter().rect_filled(cr, CornerRadius::same(6), theme::ACCENT_RED);
                        }
                        let ccol = if close_resp.hovered() {
                            Color32::WHITE
                        } else {
                            theme::text_primary()
                        };
                        let cc = cr.center();
                        let cs = Stroke::new(1.4_f32, ccol);
                        ui.painter().line_segment(
                            [egui::pos2(cc.x - 4.5, cc.y - 4.5), egui::pos2(cc.x + 4.5, cc.y + 4.5)],
                            cs,
                        );
                        ui.painter().line_segment(
                            [egui::pos2(cc.x + 4.5, cc.y - 4.5), egui::pos2(cc.x - 4.5, cc.y + 4.5)],
                            cs,
                        );
                        if close_resp
                            .on_hover_text("关闭窗口")
                            .clicked()
                        {
                            self.request_close_action(ctx);
                        }

                        // Maximize / Restore button (□)
                        let (xr, max_resp) =
                            ui.allocate_exact_size(Vec2::new(36.0, 30.0), egui::Sense::click());
                        if max_resp.hovered() {
                            ui.painter().rect_filled(
                                xr,
                                CornerRadius::same(6),
                                theme::bg_sidebar_active(),
                            );
                        }
                        let xc = xr.center();
                        let box_rect = egui::Rect::from_center_size(xc, Vec2::splat(9.0));
                        ui.painter().rect_stroke(
                            box_rect,
                            CornerRadius::same(1),
                            Stroke::new(1.3_f32, theme::text_primary()),
                            egui::StrokeKind::Middle,
                        );
                        if max_resp.clicked() {
                            self.is_maximized = !self.is_maximized;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(
                                self.is_maximized,
                            ));
                        }

                        // Minimize button (—)
                        let (mr, min_resp) =
                            ui.allocate_exact_size(Vec2::new(36.0, 30.0), egui::Sense::click());
                        if min_resp.hovered() {
                            ui.painter().rect_filled(
                                mr,
                                CornerRadius::same(6),
                                theme::bg_sidebar_active(),
                            );
                        }
                        let mc = mr.center();
                        ui.painter().line_segment(
                            [egui::pos2(mc.x - 5.0, mc.y), egui::pos2(mc.x + 5.0, mc.y)],
                            Stroke::new(1.4_f32, theme::text_primary()),
                        );
                        if min_resp.clicked() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                        }

                        // Dark / Light theme quick toggle button
                        let (tr, theme_resp) =
                            ui.allocate_exact_size(Vec2::new(34.0, 30.0), egui::Sense::click());
                        if theme_resp.hovered() {
                            ui.painter().rect_filled(
                                tr,
                                CornerRadius::same(6),
                                theme::bg_sidebar_active(),
                            );
                        }
                        theme::paint_theme_icon(
                            ui.painter(),
                            tr.center(),
                            self.cfg.dark_mode,
                            theme::text_primary(),
                        );
                        let theme_tip = if self.cfg.dark_mode {
                            "切换浅色模式"
                        } else {
                            "切换黑夜模式"
                        };
                        if theme_resp.on_hover_text(theme_tip).clicked() {
                            self.cfg.dark_mode = !self.cfg.dark_mode;
                            theme::apply_uu_theme(ctx, self.cfg.dark_mode);
                            let _ = self.cfg.save();
                        }
                    });
                });
            });
    }

    /// Enables smooth 4-edge & 4-corner resizing on our borderless window.
    fn handle_borderless_resize(&self, ctx: &egui::Context) {
        if self.is_fullscreen || self.is_maximized {
            return;
        }
        let screen_rect = ctx.screen_rect();
        let edge = 6.0_f32;
        if let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) {
            let left = pos.x <= screen_rect.left() + edge;
            let right = pos.x >= screen_rect.right() - edge;
            let top = pos.y <= screen_rect.top() + edge;
            let bottom = pos.y >= screen_rect.bottom() - edge;

            let dir = match (left, right, top, bottom) {
                (true, _, true, _) => Some((egui::ResizeDirection::NorthWest, egui::CursorIcon::ResizeNwSe)),
                (_, true, true, _) => Some((egui::ResizeDirection::NorthEast, egui::CursorIcon::ResizeNeSw)),
                (true, _, _, true) => Some((egui::ResizeDirection::SouthWest, egui::CursorIcon::ResizeNeSw)),
                (_, true, _, true) => Some((egui::ResizeDirection::SouthEast, egui::CursorIcon::ResizeNwSe)),
                (true, _, _, _) => Some((egui::ResizeDirection::West, egui::CursorIcon::ResizeHorizontal)),
                (_, true, _, _) => Some((egui::ResizeDirection::East, egui::CursorIcon::ResizeHorizontal)),
                (_, _, true, _) => Some((egui::ResizeDirection::North, egui::CursorIcon::ResizeVertical)),
                (_, _, _, true) => Some((egui::ResizeDirection::South, egui::CursorIcon::ResizeVertical)),
                _ => None,
            };

            if let Some((resize_dir, cursor)) = dir {
                ctx.set_cursor_icon(cursor);
                if ctx.input(|i| i.pointer.primary_pressed()) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(resize_dir));
                }
            }
        }
    }

    // ==================== 1:1 UU-Remote Left Sidebar ====================
    fn ui_sidebar(&mut self, ctx: &egui::Context, devices: &[DiscoveredDevice]) {
        egui::SidePanel::left("uu_left_sidebar")
            .resizable(false)
            .exact_width(216.0)
            .frame(
                egui::Frame::NONE
                    .fill(theme::bg_sidebar())
                    .inner_margin(Margin::symmetric(12, 8)),
            )
            .show(ctx, |ui| {
                // Section 1: 我的设备 (with vector monitor icon + vector chevron)
                let (h1_rect, h1_resp) = ui.allocate_exact_size(
                    Vec2::new(ui.available_width(), 32.0),
                    egui::Sense::click(),
                );
                if h1_resp.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                theme::paint_devices_icon(
                    ui.painter(),
                    egui::pos2(h1_rect.left() + 10.0, h1_rect.center().y),
                    theme::text_primary(),
                );
                ui.painter().text(
                    egui::pos2(h1_rect.left() + 26.0, h1_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    "我的设备",
                    egui::FontId::proportional(14.0),
                    theme::text_primary(),
                );
                theme::paint_chevron(
                    ui.painter(),
                    egui::pos2(h1_rect.right() - 10.0, h1_rect.center().y),
                    self.sidebar_devices_open,
                    theme::text_secondary(),
                );
                if h1_resp.clicked() {
                    self.sidebar_devices_open = !self.sidebar_devices_open;
                }

                if self.sidebar_devices_open {
                    ui.add_space(2.0);
                    for dev in devices {
                        let label = if dev.is_self {
                            format!("{} (本机)", dev.name)
                        } else {
                            dev.name.clone()
                        };
                        let selected = self.nav == NavPage::DeviceDetail(dev.raw_device_code);
                        if theme::sidebar_item(ui, selected, Some(true), false, &label).clicked() {
                            self.nav = NavPage::DeviceDetail(dev.raw_device_code);
                        }
                    }
                    let all_sel = self.nav == NavPage::AllDevices;
                    if theme::sidebar_item(ui, all_sel, None, false, "全部设备").clicked() {
                        self.nav = NavPage::AllDevices;
                    }
                }

                ui.add_space(12.0);

                // Section 2: 远程协助 (with vector 4-square icon + vector chevron)
                let (h2_rect, h2_resp) = ui.allocate_exact_size(
                    Vec2::new(ui.available_width(), 32.0),
                    egui::Sense::click(),
                );
                if h2_resp.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                theme::paint_assist_icon(
                    ui.painter(),
                    egui::pos2(h2_rect.left() + 10.0, h2_rect.center().y),
                    theme::text_primary(),
                );
                ui.painter().text(
                    egui::pos2(h2_rect.left() + 26.0, h2_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    "远程协助",
                    egui::FontId::proportional(14.0),
                    theme::text_primary(),
                );
                theme::paint_chevron(
                    ui.painter(),
                    egui::pos2(h2_rect.right() - 10.0, h2_rect.center().y),
                    self.sidebar_assist_open,
                    theme::text_secondary(),
                );
                if h2_resp.clicked() {
                    self.sidebar_assist_open = !self.sidebar_assist_open;
                }

                if self.sidebar_assist_open {
                    ui.add_space(2.0);
                    let assist_sel = self.nav == NavPage::RemoteAssist;
                    if theme::sidebar_item(ui, assist_sel, None, false, "开始协助").clicked() {
                        self.nav = NavPage::RemoteAssist;
                    }
                }

                // Bottom pinned: 设置 (with vector gear icon)
                ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
                    let set_sel = self.nav == NavPage::Settings;
                    if theme::sidebar_item(ui, set_sel, None, true, "设置").clicked() {
                        self.nav = NavPage::Settings;
                    }
                    ui.add_space(6.0);
                    let (sep_r, _) = ui.allocate_exact_size(
                        Vec2::new(ui.available_width(), 1.0),
                        egui::Sense::hover(),
                    );
                    ui.painter().rect_filled(sep_r, CornerRadius::ZERO, theme::border_light());
                });
            });
    }

    // ==================== View 1: Selected Device Detail (UU Hero Card) ====================
    fn ui_device_detail_page(&mut self, ui: &mut egui::Ui, dev: &DiscoveredDevice) {
        let client_st = self.client.stats.lock().unwrap().clone();

        // Top row: real online status pill + Big Bold Device Name + subtle GPU/RTT metadata
        let is_online = if dev.is_self {
            self.cfg.allow_remote_control
        } else {
            dev.lan_ip.is_some() || dev.mesh_proxy_ip.is_some()
        };
        ui.horizontal(|ui| {
            theme::status_pill(ui, is_online);
            ui.add_space(4.0);
            ui.label(
                RichText::new(&dev.name)
                    .size(22.0)
                    .strong()
                    .color(theme::text_primary()),
            );
            ui.add_space(8.0);
            let meta = if dev.is_self {
                format!("{} · 本机回环测试", dev.gpu_label)
            } else if dev.lan_ip.is_some() {
                format!("{} · 局域网直连 <1ms", dev.gpu_label)
            } else if dev.is_p2p {
                format!("{} · P2P直连 {:.0}ms", dev.gpu_label, dev.rtt_ms)
            } else {
                format!("{} · 智能中继 {:.0}ms", dev.gpu_label, dev.rtt_ms)
            };
            ui.label(RichText::new(meta).size(12.0).color(theme::text_secondary()));
        });

        ui.add_space(18.0);

        // Main Hero Preview Card (matches UU-Remote screenshot 1 & 2)
        let card_width = ui.available_width().min(700.0);
        let mut clicked_enter = false;

        egui::Frame::NONE
            .fill(theme::bg_card())
            .stroke(Stroke::new(1.0_f32, theme::border_light()))
            .corner_radius(CornerRadius::same(10))
            .show(ui, |ui| {
                ui.set_width(card_width);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::ZERO;

                    // Top wallpaper banner (clickable -> 进入桌面)
                    let banner_h = 260.0_f32;
                    let (rect, resp) = ui.allocate_exact_size(
                        Vec2::new(card_width, banner_h),
                        egui::Sense::click(),
                    );
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    paint_uu_hero_banner(ui.painter(), rect, dev.is_self, resp.hovered());
                    if resp.clicked() {
                        clicked_enter = true;
                    }

                    // Bottom action bar inside hero card
                    egui::Frame::NONE
                        .fill(theme::bg_card())
                        .inner_margin(Margin::symmetric(16, 12))
                        .show(ui, |ui| {
                            ui.set_width(card_width - 32.0);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 18.0;

                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("进入桌面")
                                                .size(14.0)
                                                .color(theme::text_primary()),
                                        )
                                        .fill(Color32::TRANSPARENT)
                                        .stroke(Stroke::NONE),
                                    )
                                    .clicked()
                                {
                                    clicked_enter = true;
                                }

                                ui.separator();

                                let preset_txt = if self.cfg.quality_preset
                                    == QualityPreset::OfficeLowBandwidth
                                {
                                    "当前模式：办公流畅 (60fps)"
                                } else {
                                    "当前模式：游戏超清 (120fps)"
                                };
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new(preset_txt)
                                                .size(14.0)
                                                .color(theme::text_primary()),
                                        )
                                        .fill(Color32::TRANSPARENT)
                                        .stroke(Stroke::NONE),
                                    )
                                    .on_hover_text("点击切换默认画质模式")
                                    .clicked()
                                {
                                    self.cfg.quality_preset = if self.cfg.quality_preset
                                        == QualityPreset::OfficeLowBandwidth
                                    {
                                        QualityPreset::GamingHighBitrate
                                    } else {
                                        QualityPreset::OfficeLowBandwidth
                                    };
                                    self.gaming_mode_active =
                                        self.cfg.quality_preset != QualityPreset::OfficeLowBandwidth;
                                    let _ = self.cfg.save();
                                    self.restart_host_only();
                                }

                                ui.separator();

                                ui.label(
                                    RichText::new(format!("设备ID：{}", dev.device_code))
                                        .size(13.0)
                                        .color(theme::text_secondary()),
                                );
                            });
                        });
                });
            });

        if let Some(err) = &client_st.last_error {
            ui.add_space(12.0);
            ui.colored_label(theme::ACCENT_RED, format!("连接失败：{err}"));
        } else if client_st.connecting {
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(&client_st.status_text).color(theme::text_secondary()));
                if ui.small_button("取消连接").clicked() {
                    self.client.disconnect();
                }
            });
        } else if !client_st.status_text.is_empty() && !client_st.connected {
            ui.add_space(10.0);
            ui.label(RichText::new(&client_st.status_text).color(theme::text_secondary()));
        }

        if clicked_enter {
            self.connect_to_device(dev);
        }
    }

    // ==================== View 2: All Devices Grid ====================
    fn ui_all_devices_page(&mut self, ui: &mut egui::Ui, devices: &[DiscoveredDevice]) {
        ui.label(
            RichText::new("全部设备")
                .size(22.0)
                .strong()
                .color(theme::text_primary()),
        );
        ui.add_space(16.0);

        let mut connect_req: Option<DiscoveredDevice> = None;
        let avail_w = ui.available_width();
        let card_w = 320.0_f32;
        let cols = ((avail_w + 16.0) / (card_w + 16.0)).floor().max(1.0) as usize;

        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("uu_all_devices_grid")
                .num_columns(cols)
                .spacing(Vec2::new(16.0, 16.0))
                .show(ui, |ui| {
                    for (idx, dev) in devices.iter().enumerate() {
                        theme::uu_card().show(ui, |ui| {
                            ui.set_width(card_w - 36.0);
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                                ui.horizontal(|ui| {
                                    theme::status_pill(ui, true);
                                    ui.label(
                                        RichText::new(&dev.name)
                                            .size(16.0)
                                            .strong()
                                            .color(theme::text_primary()),
                                    );
                                });
                                ui.label(
                                    RichText::new(format!(
                                        "{} · ID {}",
                                        dev.gpu_label, dev.device_code
                                    ))
                                    .size(12.0)
                                    .color(theme::text_secondary()),
                                );
                                ui.add_space(6.0);
                                if ui
                                    .add(theme::primary_button(
                                        if dev.is_self {
                                            "本机回环测试"
                                        } else {
                                            "进入桌面"
                                        },
                                        Vec2::new(ui.available_width(), 36.0),
                                    ))
                                    .clicked()
                                {
                                    connect_req = Some(dev.clone());
                                }
                            });
                        });
                        if (idx + 1) % cols == 0 {
                            ui.end_row();
                        }
                    }
                });
        });

        if let Some(dev) = connect_req {
            self.connect_to_device(&dev);
        }
    }

    // ==================== View 3: Remote Assist (1:1 UU Screenshot 3) ====================
    fn ui_remote_assist_page(&mut self, ui: &mut egui::Ui) {
        let client_st = self.client.stats.lock().unwrap().clone();
        ui.label(
            RichText::new("远程协助")
                .size(22.0)
                .strong()
                .color(theme::text_primary()),
        );
        ui.add_space(16.0);

        let content_w = ui.available_width().min(720.0);

        // Card 1: 本设备
        theme::uu_card().show(ui, |ui| {
            ui.set_width(content_w - 36.0);
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("本设备").size(15.0).strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let mut allow = self.cfg.allow_remote_control;
                        if theme::uu_toggle(ui, &mut allow).changed() {
                            self.cfg.allow_remote_control = allow;
                            let _ = self.cfg.save();
                            self.start_background_services();
                        }
                        ui.label(
                            RichText::new("允许他人远程协助")
                                .size(13.0)
                                .color(theme::text_primary()),
                        );
                    });
                });

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(10.0);

                ui.horizontal(|ui| {
                    // Left column: 本设备ID
                    ui.vertical(|ui| {
                        ui.set_min_width(210.0);
                        ui.label(
                            RichText::new("本设备ID")
                                .size(12.0)
                                .color(theme::text_secondary()),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(self.cfg.formatted_device_code())
                                .size(24.0)
                                .strong()
                                .color(theme::text_primary()),
                        );
                    });

                    // Middle column: 连接口令
                    ui.vertical(|ui| {
                        ui.set_min_width(220.0);
                        ui.label(
                            RichText::new("连接口令（同个人口令）")
                                .size(12.0)
                                .color(theme::text_secondary()),
                        );
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            let pwd_display = if self.show_local_password {
                                self.cfg.effective_password()
                            } else {
                                "••••••••".to_string()
                            };
                            ui.label(
                                RichText::new(pwd_display)
                                    .size(20.0)
                                    .strong()
                                    .color(theme::text_primary()),
                            );
                            if ui
                                .button(if self.show_local_password { "隐藏" } else { "显示" })
                                .clicked()
                            {
                                self.show_local_password = !self.show_local_password;
                            }
                        });
                    });

                    // Right: 复制并分享
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add_sized(Vec2::new(110.0, 34.0), egui::Button::new("复制并分享"))
                            .clicked()
                        {
                            let share = format!(
                                "设备ID: {}  口令: {}",
                                self.cfg.formatted_device_code(),
                                self.cfg.effective_password()
                            );
                            ui.ctx().copy_text(share);
                            if self.cfg.unattended_password.trim().is_empty() {
                                self.show_toast("已复制设备ID与口令（提示：建议在「安全」设置独立无人值守密码）");
                            } else {
                                self.show_toast("已复制设备ID与独立访问口令");
                            }
                        }
                    });
                });
            });
        });

        ui.add_space(14.0);

        // Card 2: 远控伙伴设备
        theme::uu_card().show(ui, |ui| {
            ui.set_width(content_w - 36.0);
            ui.vertical(|ui| {
                ui.label(RichText::new("远控伙伴设备").size(15.0).strong());
                ui.add_space(2.0);
                ui.label(
                    RichText::new("通过其他设备的【设备ID】及【连接口令】启动远程控制")
                        .size(12.0)
                        .color(theme::text_secondary()),
                );
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(10.0);

                ui.label(
                    RichText::new("伙伴的设备ID / 局域网IP")
                        .size(12.0)
                        .color(theme::text_secondary()),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let target_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.assist_target)
                            .hint_text("请输入设备ID 或 粘贴分享文本")
                            .desired_width(220.0)
                            .margin(Vec2::new(10.0, 8.0)),
                    );
                    if target_resp.changed()
                        && let Some((parsed_id, parsed_pwd)) = parse_shared_invite(&self.assist_target)
                        {
                            self.assist_target = parsed_id;
                            self.assist_password = parsed_pwd;
                            self.show_toast("已自动识别设备ID与口令，点击「连接」即可");
                        }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.assist_password)
                            .password(true)
                            .hint_text("对方口令（留空用本机口令）")
                            .desired_width(210.0)
                            .margin(Vec2::new(10.0, 8.0)),
                    );
                    let has_input = !self.assist_target.trim().is_empty();
                    let btn = if has_input {
                        theme::primary_button("连接", Vec2::new(110.0, 34.0))
                    } else {
                        theme::disabled_button("连接", Vec2::new(110.0, 34.0))
                    };
                    if ui.add(btn).clicked() && has_input {
                        self.connect_assist();
                    }
                });

                if let Some(err) = &client_st.last_error {
                    ui.add_space(10.0);
                    ui.colored_label(theme::ACCENT_RED, format!("连接失败：{err}"));
                } else if !client_st.status_text.is_empty() && !client_st.connected {
                    ui.add_space(8.0);
                    ui.label(RichText::new(&client_st.status_text).color(theme::text_secondary()));
                }

                // Recent connections chips
                if !self.cfg.recent_connections.is_empty() {
                    ui.add_space(14.0);
                    ui.separator();
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("最近连接")
                                .size(12.0)
                                .color(theme::text_secondary()),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("清除记录")
                                            .size(12.0)
                                            .color(theme::text_secondary()),
                                    )
                                    .fill(Color32::TRANSPARENT)
                                    .stroke(Stroke::NONE),
                                )
                                .clicked()
                            {
                                // Keep favorited entries, clear only non-favorited history
                                let favs = &self.cfg.favorite_connections;
                                self.cfg.recent_connections.retain(|x| favs.contains(x));
                                let _ = self.cfg.save();
                            }
                        });
                    });
                    ui.add_space(6.0);

                    let mut fill_target: Option<String> = None;
                    let mut remove_idx: Option<usize> = None;
                    let mut toggle_fav_item: Option<String> = None;
                    let cols = 4usize;
                    let gap_x = 12.0_f32;
                    let gap_y = 10.0_f32;
                    let avail_w = ui.available_width();
                    let chip_w = ((avail_w - gap_x * (cols as f32 - 1.0)) / cols as f32)
                        .clamp(120.0, 168.0);
                    let chip_h = 34.0_f32;

                    egui::Grid::new("uu_recent_connections_grid")
                        .num_columns(cols)
                        .spacing(Vec2::new(gap_x, gap_y))
                        .show(ui, |ui| {
                            for (idx, item) in self.cfg.recent_connections.iter().enumerate() {
                                let is_fav = self.cfg.favorite_connections.contains(item);
                                let (rect, resp) = ui.allocate_exact_size(
                                    Vec2::new(chip_w, chip_h),
                                    egui::Sense::click(),
                                );
                                let star_rect = egui::Rect::from_min_max(
                                    rect.min,
                                    egui::pos2(rect.left() + 28.0, rect.bottom()),
                                );
                                let close_rect = egui::Rect::from_min_max(
                                    egui::pos2(rect.right() - 28.0, rect.top()),
                                    rect.max,
                                );
                                let hover_pos = ui.input(|i| i.pointer.hover_pos());
                                let over_star =
                                    hover_pos.is_some_and(|p| star_rect.contains(p));
                                let over_close =
                                    hover_pos.is_some_and(|p| close_rect.contains(p));
                                if resp.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                }

                                let bg = if resp.hovered() {
                                    theme::bg_sidebar_active()
                                } else {
                                    theme::bg_card()
                                };
                                ui.painter().rect(
                                    rect,
                                    CornerRadius::same(6),
                                    bg,
                                    Stroke::new(1.0_f32, theme::border_light()),
                                    egui::StrokeKind::Inside,
                                );

                                // Left Favorite star (clickable to pin/unpin!)
                                let (star_glyph, star_col) = if is_fav {
                                    ("★", Color32::from_rgb(245, 166, 35))
                                } else if over_star {
                                    ("☆", Color32::from_rgb(245, 166, 35))
                                } else {
                                    ("☆", theme::text_muted())
                                };
                                ui.painter().text(
                                    egui::pos2(rect.left() + 14.0, rect.center().y),
                                    egui::Align2::CENTER_CENTER,
                                    star_glyph,
                                    egui::FontId::proportional(14.0),
                                    star_col,
                                );

                                // Center-left device ID / IP text
                                ui.painter().text(
                                    egui::pos2(rect.left() + 28.0, rect.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    item,
                                    egui::FontId::proportional(13.0),
                                    theme::text_primary(),
                                );

                                // Right crisp painted × button
                                let xc = egui::pos2(rect.right() - 14.0, rect.center().y);
                                let x_col = if over_close {
                                    theme::text_primary()
                                } else {
                                    theme::text_muted()
                                };
                                let xs = Stroke::new(1.2_f32, x_col);
                                ui.painter().line_segment(
                                    [
                                        egui::pos2(xc.x - 3.5, xc.y - 3.5),
                                        egui::pos2(xc.x + 3.5, xc.y + 3.5),
                                    ],
                                    xs,
                                );
                                ui.painter().line_segment(
                                    [
                                        egui::pos2(xc.x + 3.5, xc.y - 3.5),
                                        egui::pos2(xc.x - 3.5, xc.y + 3.5),
                                    ],
                                    xs,
                                );

                                if resp.clicked() {
                                    let ptr = resp.interact_pointer_pos();
                                    if ptr.is_some_and(|p| star_rect.contains(p)) {
                                        toggle_fav_item = Some(item.clone());
                                    } else if ptr.is_some_and(|p| close_rect.contains(p)) {
                                        remove_idx = Some(idx);
                                    } else {
                                        fill_target = Some(item.clone());
                                    }
                                }

                                if (idx + 1) % cols == 0 {
                                    ui.end_row();
                                }
                            }
                        });
                    if let Some(fav_item) = toggle_fav_item {
                        if let Some(pos) = self
                            .cfg
                            .favorite_connections
                            .iter()
                            .position(|x| x == &fav_item)
                        {
                            self.cfg.favorite_connections.remove(pos);
                            self.show_toast(format!("已取消收藏 {fav_item}"));
                        } else {
                            self.cfg.favorite_connections.push(fav_item.clone());
                            // Float newly favorited item to the front
                            self.cfg.recent_connections.retain(|x| x != &fav_item);
                            self.cfg.recent_connections.insert(0, fav_item.clone());
                            self.show_toast(format!("已收藏并置顶 {fav_item}"));
                        }
                        let _ = self.cfg.save();
                    }
                    if let Some(t) = fill_target {
                        self.assist_target = t;
                    }
                    if let Some(i) = remove_idx {
                        let removed = self.cfg.recent_connections.remove(i);
                        self.cfg.favorite_connections.retain(|x| x != &removed);
                        let _ = self.cfg.save();
                    }
                }
            });
        });
    }

    // ==================== View 4: Settings (1:1 UU Screenshots 4-7) ====================
    fn ui_settings_page(&mut self, ui: &mut egui::Ui) {
        let mesh_st = self.mesh.status.lock().unwrap().clone();
        ui.label(
            RichText::new("设置")
                .size(22.0)
                .strong()
                .color(theme::text_primary()),
        );
        ui.add_space(14.0);

        // 4 Horizontal Text Tabs with UU blue underline
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 24.0;
            for (tab, label) in [
                (SettingsTab::General, "常规"),
                (SettingsTab::Security, "安全"),
                (SettingsTab::Keyboard, "键盘"),
                (SettingsTab::Network, "网络"),
            ] {
                let selected = self.settings_tab == tab;
                let resp = ui.vertical(|ui| {
                    let lbl = ui
                        .add(
                            egui::Label::new(
                                RichText::new(label)
                                    .size(14.0)
                                    .strong()
                                    .color(if selected {
                                        theme::text_primary()
                                    } else {
                                        theme::text_secondary()
                                    }),
                            )
                            .selectable(false)
                            .sense(egui::Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    ui.add_space(4.0);
                    let (bar_r, _) =
                        ui.allocate_exact_size(Vec2::new(28.0, 2.5), egui::Sense::hover());
                    if selected {
                        ui.painter()
                            .rect_filled(bar_r, CornerRadius::same(2), theme::ACCENT_BLUE);
                    }
                    lbl
                });
                if resp.inner.clicked() {
                    self.settings_tab = tab;
                }
            }
        });

        ui.add_space(12.0);
        let content_w = ui.available_width().min(720.0);
        let mut changed = false;
        let mut restart = false;

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.set_width(content_w);
            match self.settings_tab {
                SettingsTab::General => {
                    // Row 1: 开机自动启动
                    theme::uu_setting_row().show(ui, |ui| {
                        ui.set_width(content_w - 36.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("开机自动启动").size(14.0));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if theme::uu_toggle_with_label(ui, &mut self.cfg.autostart)
                                    .changed()
                                {
                                    changed = true;
                                    if let Ok(exe) = std::env::current_exe() {
                                        let _ = set_autostart_enabled(&exe, self.cfg.autostart);
                                    }
                                }
                            });
                        });
                    });
                    ui.add_space(10.0);

                    // Row 1b: 超级屏（被控端多屏自动合单屏，断开自动还原）
                    theme::uu_setting_row().show(ui, |ui| {
                        ui.set_width(content_w - 36.0);
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(RichText::new("超级屏（多屏自动切换为单屏）").size(14.0));
                                ui.label(
                                    RichText::new("当被控端为多屏幕且本机为单屏幕时，连接后自动合并为单屏，断开自动原样还原多屏")
                                        .size(12.0)
                                        .color(theme::text_secondary()),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if theme::uu_toggle_with_label(
                                    ui,
                                    &mut self.cfg.super_screen_auto_single,
                                )
                                .changed()
                                {
                                    changed = true;
                                }
                            });
                        });
                    });
                    ui.add_space(10.0);

                    // Row 2: 默认画质与编码
                    theme::uu_setting_row().show(ui, |ui| {
                        ui.set_width(content_w - 36.0);
                        ui.vertical(|ui| {
                            ui.label(RichText::new("默认画质与硬件编码").size(14.0));
                            ui.label(
                                RichText::new("支持最高 120FPS 与 80Mbps，优先使用 NVIDIA/AMD/Intel 硬件编码")
                                    .size(12.0)
                                    .color(theme::text_secondary()),
                            );
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if ui
                                    .radio_value(
                                        &mut self.cfg.quality_preset,
                                        QualityPreset::GamingHighBitrate,
                                        "游戏超清 (120fps / 50M)",
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .changed()
                                {
                                    changed = true;
                                    restart = true;
                                }
                                if ui
                                    .radio_value(
                                        &mut self.cfg.quality_preset,
                                        QualityPreset::OfficeLowBandwidth,
                                        "办公流畅 (60fps / 6M)",
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .changed()
                                {
                                    changed = true;
                                    restart = true;
                                }
                                if ui
                                    .radio_value(
                                        &mut self.cfg.quality_preset,
                                        QualityPreset::Custom,
                                        "自定义",
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .changed()
                                {
                                    changed = true;
                                }
                            });
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("编码格式：").size(12.0).color(theme::text_secondary()));
                                for (c, lbl) in [
                                    (VideoCodec::H264, "H.264"),
                                    (VideoCodec::Hevc, "H.265 (HEVC)"),
                                    (VideoCodec::Av1, "AV1"),
                                ] {
                                    if ui
                                        .radio_value(&mut self.cfg.codec, c, lbl)
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .changed()
                                    {
                                        changed = true;
                                        restart = true;
                                    }
                                }
                            });
                            if self.cfg.quality_preset == QualityPreset::Custom {
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    if ui
                                        .add(egui::Slider::new(&mut self.cfg.fps, 30..=120).text("FPS"))
                                        .changed()
                                    {
                                        changed = true;
                                    }
                                    if ui
                                        .add(
                                            egui::Slider::new(&mut self.cfg.bitrate_mbps, 2..=80)
                                                .text("Mbps"),
                                        )
                                        .changed()
                                    {
                                        changed = true;
                                    }
                                });
                            }
                        });
                    });
                    ui.add_space(10.0);

                    // Row 3: XInput 手柄透传（真实 ViGEmBus 驱动检测与注入）
                    theme::uu_setting_row().show(ui, |ui| {
                        ui.set_width(content_w - 36.0);
                        let vigem_ok = is_vigembus_installed();
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(RichText::new("XInput 游戏手柄透传").size(14.0));
                                let desc = if vigem_ok {
                                    "已检测到 ViGEmBus 虚拟手柄驱动 · 被控端支持原生 Xbox 360 手柄注入"
                                } else {
                                    "本机未安装 ViGEmBus 驱动（作为主控端可正常采集手柄；作为被控端需安装 ViGEmBus）"
                                };
                                ui.label(
                                    RichText::new(desc)
                                        .size(12.0)
                                        .color(if vigem_ok {
                                            theme::ACCENT_GREEN
                                        } else {
                                            theme::text_secondary()
                                        }),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if theme::uu_toggle_with_label(
                                    ui,
                                    &mut self.cfg.gamepad_enabled,
                                )
                                .changed()
                                {
                                    changed = true;
                                }
                            });
                        });
                    });
                    ui.add_space(10.0);

                    // Row 3.5: 关闭主窗口行为
                    theme::uu_setting_row().show(ui, |ui| {
                        ui.set_width(content_w - 36.0);
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(RichText::new("关闭主窗口时").size(14.0));
                                ui.label(
                                    RichText::new("可选择每次询问、最小化到托盘保持无人值守，或直接彻底退出进程")
                                        .size(12.0)
                                        .color(theme::text_secondary()),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                for (mode, lbl) in [
                                    (CloseBehavior::Quit, "彻底退出"),
                                    (CloseBehavior::MinimizeToTray, "最小化到托盘"),
                                    (CloseBehavior::Ask, "每次询问"),
                                ] {
                                    if ui
                                        .selectable_label(self.cfg.close_behavior == mode, lbl)
                                        .clicked()
                                    {
                                        self.cfg.close_behavior = mode;
                                        changed = true;
                                    }
                                }
                            });
                        });
                    });
                    ui.add_space(10.0);

                    // Row 4: 主显示器分辨率快捷切换（真实枚举显卡支持模式并经 CDS_TEST 校验）
                    if let Some(d) = self.displays.first().cloned() {
                        theme::uu_setting_row().show(ui, |ui| {
                            ui.set_width(content_w - 36.0);
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.label(RichText::new("本机显示器分辨率").size(14.0));
                                    ui.label(
                                        RichText::new(format!(
                                            "{} ({}x{} @{}Hz)",
                                            d.adapter_string, d.width, d.height, d.refresh_hz
                                        ))
                                        .size(12.0)
                                        .color(theme::text_secondary()),
                                    );
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let cur_label =
                                        format!("{}x{} @{}Hz", d.width, d.height, d.refresh_hz);
                                    let mut apply_mode: Option<(u32, u32, u32)> = None;
                                    egui::ComboBox::from_id_salt("local_display_mode_combo")
                                        .selected_text(cur_label)
                                        .width(170.0)
                                        .show_ui(ui, |ui| {
                                            for &(w, h, hz) in self.supported_modes.iter().take(24)
                                            {
                                                let selected = w == d.width
                                                    && h == d.height
                                                    && hz == d.refresh_hz;
                                                let txt = format!("{w}x{h} @{hz}Hz");
                                                if ui.selectable_label(selected, txt).clicked() {
                                                    apply_mode = Some((w, h, hz));
                                                }
                                            }
                                        });
                                    if let Some((w, h, hz)) = apply_mode {
                                        match set_display_mode(&d.device_name, w, h, hz) {
                                            Ok(()) => {
                                                self.displays = list_displays();
                                                self.show_toast(format!(
                                                    "已切换分辨率至 {w}x{h} @{hz}Hz"
                                                ));
                                            }
                                            Err(e) => {
                                                self.show_toast(format!("分辨率切换失败: {e}"));
                                            }
                                        }
                                    }
                                });
                            });
                        });
                        ui.add_space(10.0);
                    }

                    // Row 4.5: 外观主题（黑夜模式）
                    theme::uu_setting_row().show(ui, |ui| {
                        ui.set_width(content_w - 36.0);
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(RichText::new("黑夜模式（深色主题）").size(14.0));
                                ui.label(
                                    RichText::new("护眼深色界面，也可随时点击右上角日月图标一键切换")
                                        .size(12.0)
                                        .color(theme::text_secondary()),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if theme::uu_toggle_with_label(ui, &mut self.cfg.dark_mode)
                                    .changed()
                                {
                                    theme::apply_uu_theme(ui.ctx(), self.cfg.dark_mode);
                                    changed = true;
                                }
                            });
                        });
                    });
                    ui.add_space(10.0);

                    // Row 5: 软件版本与自动更新 (GitHub Releases / 自建镜像)
                    let update_state = self.updater.state();
                    theme::uu_setting_row().show(ui, |ui| {
                        ui.set_width(content_w - 36.0);
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.set_max_width((content_w - 210.0).max(220.0));
                                    ui.label(RichText::new("软件版本与自动更新").size(14.0));
                                    let sub_text = match &update_state {
                                        UpdateState::Idle => format!("当前版本 v{APP_VERSION}"),
                                        UpdateState::Checking => {
                                            format!("当前版本 v{APP_VERSION} · 正在检查更新...")
                                        }
                                        UpdateState::UpToDate => {
                                            format!("当前版本 v{APP_VERSION} · 已是最新版本")
                                        }
                                        UpdateState::Available(info) => {
                                            if info.notes.trim().is_empty() {
                                                format!(
                                                    "当前版本 v{APP_VERSION} · 发现新版本 v{}",
                                                    info.version
                                                )
                                            } else {
                                                format!(
                                                    "当前版本 v{APP_VERSION} · 新版本 v{}: {}",
                                                    info.version,
                                                    info.notes.lines().next().unwrap_or("").trim()
                                                )
                                            }
                                        }
                                        UpdateState::Downloading {
                                            info,
                                            downloaded,
                                            total,
                                        } => {
                                            let mb = *downloaded as f64 / (1024.0 * 1024.0);
                                            if let Some(t) = total.filter(|&t| t > 0) {
                                                let total_mb = t as f64 / (1024.0 * 1024.0);
                                                let pct = (*downloaded as f64 / t as f64) * 100.0;
                                                format!(
                                                    "正在下载 v{} ({mb:.1}/{total_mb:.1} MB, {pct:.0}%)",
                                                    info.version
                                                )
                                            } else {
                                                format!("正在下载 v{} ({mb:.1} MB)", info.version)
                                            }
                                        }
                                        UpdateState::ReadyToRestart { info, .. } => {
                                            format!(
                                                "新版本 v{} 已下载并校验完成，点击重启即可生效",
                                                info.version
                                            )
                                        }
                                        UpdateState::Error(msg) => {
                                            format!("当前版本 v{APP_VERSION} · {msg}")
                                        }
                                    };
                                    let sub_color = match &update_state {
                                        UpdateState::Error(_) => theme::ACCENT_RED,
                                        UpdateState::Available(_)
                                        | UpdateState::ReadyToRestart { .. } => theme::ACCENT_BLUE,
                                        _ => theme::text_secondary(),
                                    };
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(sub_text).size(12.0).color(sub_color),
                                        )
                                        .wrap(),
                                    );
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    match &update_state {
                                        UpdateState::Idle
                                        | UpdateState::UpToDate
                                        | UpdateState::Error(_) => {
                                            if ui.button("检查更新").clicked() {
                                                self.updater.update_config(UpdateConfig {
                                                    manifest_url: self
                                                        .cfg
                                                        .update_manifest_url
                                                        .clone(),
                                                    github_token: self
                                                        .cfg
                                                        .update_github_token
                                                        .clone(),
                                                });
                                                self.updater.check_for_updates(false);
                                            }
                                        }
                                        UpdateState::Checking => {
                                            ui.add_enabled(false, egui::Button::new("检查中..."));
                                        }
                                        UpdateState::Available(info) => {
                                            let info_clone = info.clone();
                                            let btn = egui::Button::new(
                                                RichText::new(format!("更新至 v{}", info.version))
                                                    .color(Color32::WHITE),
                                            )
                                            .fill(theme::ACCENT_BLUE);
                                            if ui.add(btn).clicked() {
                                                self.updater.start_download(info_clone);
                                            }
                                        }
                                        UpdateState::Downloading {
                                            downloaded, total, ..
                                        } => {
                                            let frac = total
                                                .filter(|&t| t > 0)
                                                .map(|t| {
                                                    (*downloaded as f32 / t as f32).clamp(0.0, 1.0)
                                                })
                                                .unwrap_or(0.0);
                                            ui.add(
                                                egui::ProgressBar::new(frac)
                                                    .desired_width(140.0)
                                                    .show_percentage(),
                                            );
                                        }
                                        UpdateState::ReadyToRestart { .. } => {
                                            let btn = egui::Button::new(
                                                RichText::new("立即重启更新")
                                                    .color(Color32::WHITE),
                                            )
                                            .fill(theme::ACCENT_GREEN);
                                            if ui.add(btn).clicked() {
                                                let ctx = ui.ctx().clone();
                                                match self.updater.apply_update_and_spawn_new() {
                                                    Ok(()) => self.quit_app_cleanly(&ctx),
                                                    Err(e) => {
                                                        self.show_toast(format!(
                                                            "应用更新失败: {e}"
                                                        ));
                                                    }
                                                }
                                            }
                                        }
                                    }
                                });
                            });
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("更新源(选填):")
                                        .size(12.0)
                                        .color(theme::text_secondary()),
                                );
                                let url_changed = ui
                                    .add(
                                        egui::TextEdit::singleline(
                                            &mut self.cfg.update_manifest_url,
                                        )
                                        .hint_text("留空默认 GitHub，或填自建 latest.json 地址")
                                        .desired_width(240.0),
                                    )
                                    .changed();
                                ui.label(
                                    RichText::new("GitHub Token:")
                                        .size(12.0)
                                        .color(theme::text_secondary()),
                                );
                                let tok_changed = ui
                                    .add(
                                        egui::TextEdit::singleline(
                                            &mut self.cfg.update_github_token,
                                        )
                                        .password(true)
                                        .hint_text("私有仓库选填")
                                        .desired_width(140.0),
                                    )
                                    .changed();
                                if url_changed || tok_changed {
                                    self.updater.update_config(UpdateConfig {
                                        manifest_url: self.cfg.update_manifest_url.clone(),
                                        github_token: self.cfg.update_github_token.clone(),
                                    });
                                    changed = true;
                                }
                            });
                        });
                    });
                }

                SettingsTab::Security => {
                    theme::uu_setting_row().show(ui, |ui| {
                        ui.set_width(content_w - 36.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("允许同口令控制本设备").size(14.0));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if theme::uu_toggle_with_label(
                                    ui,
                                    &mut self.cfg.allow_remote_control,
                                )
                                .changed()
                                {
                                    changed = true;
                                    restart = true;
                                }
                            });
                        });
                    });
                    ui.add_space(10.0);

                    // Host-side Auto Privacy Mode (被远控端防窥黑屏)
                    theme::uu_setting_row().show(ui, |ui| {
                        ui.set_width(content_w - 36.0);
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(RichText::new("被远控时自动防窥黑屏").size(14.0));
                                ui.label(
                                    RichText::new("他人控制本机时自动遮蔽本机物理屏幕（远控画面不受影响，断开自动恢复）")
                                        .size(12.0)
                                        .color(theme::text_secondary()),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if theme::uu_toggle_with_label(
                                    ui,
                                    &mut self.cfg.auto_privacy_on_controlled,
                                )
                                .changed()
                                {
                                    self.host
                                        .set_auto_privacy(self.cfg.auto_privacy_on_controlled);
                                    changed = true;
                                }
                                ui.add_space(8.0);
                                let lbl = if self.local_privacy_active {
                                    "关闭本机防窥"
                                } else {
                                    "测试防窥"
                                };
                                if ui.button(lbl).clicked() {
                                    self.local_privacy_active = !self.local_privacy_active;
                                    self.host.set_local_privacy_blank(self.local_privacy_active);
                                    self.show_toast(if self.local_privacy_active {
                                        "已开启本机防窥黑屏（再次点击或按退出可恢复）"
                                    } else {
                                        "已关闭本机防窥黑屏"
                                    });
                                }
                            });
                        });
                    });
                    ui.add_space(10.0);

                    theme::uu_setting_row().show(ui, |ui| {
                        ui.set_width(content_w - 36.0);
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(RichText::new("允许远程传入文件").size(14.0));
                                ui.label(
                                    RichText::new("开启后允许对方拖拽发送文件至本机 Downloads\\RemotoControl（单文件上限 10GB）")
                                        .size(12.0)
                                        .color(theme::text_secondary()),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if theme::uu_toggle_with_label(
                                    ui,
                                    &mut self.cfg.allow_file_transfer,
                                )
                                .changed()
                                {
                                    changed = true;
                                    restart = true;
                                }
                            });
                        });
                    });
                    ui.add_space(10.0);

                    theme::uu_setting_row().show(ui, |ui| {
                        ui.set_width(content_w - 36.0);
                        ui.vertical(|ui| {
                            ui.label(RichText::new("个人同步口令与设备名").size(14.0));
                            ui.label(
                                RichText::new("相同口令的设备自动加入私有加密网络并互相发现")
                                    .size(12.0)
                                    .color(theme::text_secondary()),
                            );
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                ui.label("本机名称:");
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(&mut self.cfg.device_name)
                                            .desired_width(160.0),
                                    )
                                    .changed()
                                {
                                    changed = true;
                                }
                                ui.label("个人口令:");
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(&mut self.cfg.passphrase)
                                            .password(true)
                                            .desired_width(160.0),
                                    )
                                    .changed()
                                {
                                    changed = true;
                                }
                                if ui.button("应用并重连").clicked() {
                                    restart = true;
                                }
                            });
                        });
                    });
                    ui.add_space(10.0);

                    theme::uu_setting_row().show(ui, |ui| {
                        ui.set_width(content_w - 36.0);
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(RichText::new("自定义无人值守密码").size(14.0));
                                ui.label(
                                    RichText::new("留空时默认使用个人同步口令进行端到端加密鉴权")
                                        .size(12.0)
                                        .color(theme::text_secondary()),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(
                                            &mut self.cfg.unattended_password,
                                        )
                                        .password(true)
                                        .hint_text("选填")
                                        .desired_width(180.0),
                                    )
                                    .changed()
                                {
                                    changed = true;
                                }
                            });
                        });
                    });
                }

                SettingsTab::Keyboard => {
                    theme::uu_card().show(ui, |ui| {
                        ui.set_width(content_w - 36.0);
                        ui.vertical(|ui| {
                            ui.label(RichText::new("功能快捷键").size(15.0).strong());
                            ui.label(
                                RichText::new("按下以下快捷键时，仅在控制端本地触发对应功能，不会发送到被控端。")
                                    .size(12.0)
                                    .color(theme::text_secondary()),
                            );
                            ui.add_space(8.0);
                            for (desc, keys) in [
                                ("使用被控端 FPS 相对鼠标 / 解锁鼠标", vec!["Ctrl", "Alt", "G"]),
                                ("老板键快速隐藏窗口并静音", vec!["Ctrl", "Alt", "H"]),
                                ("远控窗口全屏 / 窗口化", vec!["Ctrl", "Alt", "F"]),
                                ("切换上一个屏幕", vec!["Ctrl", "Alt", "←"]),
                                ("切换下一个屏幕", vec!["Ctrl", "Alt", "→"]),
                            ] {
                                ui.separator();
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(desc).size(14.0));
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        for k in keys.iter().rev() {
                                            theme::keycap_pill(ui, k);
                                        }
                                    });
                                });
                                ui.add_space(6.0);
                            }
                        });
                    });
                }

                SettingsTab::Network => {
                    theme::uu_setting_row().show(ui, |ui| {
                        ui.set_width(content_w - 36.0);
                        ui.vertical(|ui| {
                            ui.label(RichText::new("自建中继 / 引导服务器（跨公网推荐）").size(14.0));
                            ui.label(
                                RichText::new("填写你的云服务器地址（如 1.2.3.4:11010 或 tcp://1.2.3.4:11010），支持逗号分隔多个节点")
                                    .size(12.0)
                                    .color(theme::text_secondary()),
                            );
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(
                                            &mut self.cfg.custom_relay_server,
                                        )
                                        .hint_text("服务器地址，如 123.45.67.89:11010")
                                        .desired_width(250.0)
                                        .margin(Vec2::new(10.0, 7.0)),
                                    )
                                    .changed()
                                {
                                    changed = true;
                                }
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(
                                            &mut self.cfg.relay_server_key,
                                        )
                                        .password(true)
                                        .hint_text("服务器密钥 Key（防白嫖鉴权）")
                                        .desired_width(190.0)
                                        .margin(Vec2::new(10.0, 7.0)),
                                    )
                                    .changed()
                                {
                                    changed = true;
                                }
                                if ui
                                    .add(theme::primary_button(
                                        "保存并重连",
                                        Vec2::new(100.0, 32.0),
                                    ))
                                    .clicked()
                                {
                                    changed = true;
                                    restart = true;
                                }
                            });
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("类似 RustDesk 的服务器 Key：服务端启用密钥白名单后，客户端必须填写一致的 Key 才能连接该中继服务器。")
                                    .size(11.5)
                                    .color(theme::text_muted()),
                            );
                        });
                    });
                    ui.add_space(10.0);

                    theme::uu_setting_row().show(ui, |ui| {
                        ui.set_width(content_w - 36.0);
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(RichText::new("自动绕过全局 VPN / TUN 代理").size(14.0));
                                ui.label(
                                    RichText::new(format!(
                                        "当前物理出口：{}（无 TUN 模式，不冲突 QuickQ / Clash）",
                                        if mesh_st.bypass_nic_label.is_empty() {
                                            "自动检测中"
                                        } else {
                                            &mesh_st.bypass_nic_label
                                        }
                                    ))
                                    .size(12.0)
                                    .color(theme::text_secondary()),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if theme::uu_toggle_with_label(ui, &mut self.cfg.bypass_vpn)
                                    .changed()
                                {
                                    changed = true;
                                    restart = true;
                                }
                            });
                        });
                    });
                    ui.add_space(10.0);

                    theme::uu_setting_row().show(ui, |ui| {
                        ui.set_width(content_w - 36.0);
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(RichText::new("内置 P2P 穿透引擎状态").size(14.0));
                                ui.label(
                                    RichText::new(&mesh_st.status_summary)
                                        .size(12.0)
                                        .color(theme::text_secondary()),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                theme::status_pill(ui, mesh_st.ready);
                            });
                        });
                    });
                }
            }
        });

        if changed {
            let _ = self.cfg.save();
        }
        if restart {
            self.start_background_services();
            self.show_toast("设置已生效");
        }
    }

    // ==================== Remote Desktop Session View ====================
    fn ui_remote_session(&mut self, ctx: &egui::Context) {
        let stats = self.client.stats.lock().unwrap().clone();

        // Auto-apply UU-style Super Screen once per remote connection if host has multi-monitors & local PC has 1 monitor
        if !self.super_screen_auto_applied
            && self.cfg.super_screen_auto_single
            && !stats.is_loopback
            && stats.displays.len() > 1
            && self.displays.len() <= 1
        {
            self.super_screen_auto_applied = true;
            self.remote_super_screen_on = true;
            self.client.send_message(WireMessage::ToggleSuperScreen(true));
            self.show_toast("超级屏已自动将对方多屏合并为单屏（断开后自动还原）");
        }

        // Drag-and-drop file transfer
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        for p in dropped {
            self.send_file_from_path(p);
        }

        // Update GPU texture and recycle RGBA buffer back to decoder (ping-pong pool!)
        if let Ok(mut slot) = self.client.latest_frame.lock()
            && let Some(frame) = slot.take()
        {
            let img = egui::ColorImage::from_rgba_unmultiplied(
                [frame.width as usize, frame.height as usize],
                &frame.rgba,
            );
            if let Ok(mut r) = self.client.recycle_rgba.lock() {
                *r = Some(frame.rgba);
            }
            match &mut self.remote_texture {
                Some(tex) => tex.set(img, egui::TextureOptions::LINEAR),
                None => {
                    self.remote_texture = Some(ctx.load_texture(
                        "remote_desktop",
                        img,
                        egui::TextureOptions::LINEAR,
                    ));
                }
            }
        }

        // Dark sleek 38px non-overlapping control bar
        if !self.topbar_collapsed {
            egui::TopBottomPanel::top("uu_remote_control_bar")
                .exact_height(38.0)
                .frame(
                    egui::Frame::NONE
                        .fill(Color32::from_rgb(20, 24, 33))
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(42, 50, 66)))
                        .inner_margin(Margin::symmetric(10, 5)),
                )
                .show(ctx, |ui| {
                    ui.style_mut().visuals = egui::Visuals::dark();
                    ui.style_mut().spacing.button_padding = Vec2::new(8.0, 4.0);
                    ui.style_mut().spacing.item_spacing = Vec2::new(6.0, 0.0);

                    ui.horizontal(|ui| {
                        let (r, _) =
                            ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                        ui.painter()
                            .circle_filled(r.center(), 4.0, theme::ACCENT_GREEN);

                        let total_ms =
                            stats.rtt_ms + stats.host_encode_ms + stats.client_decode_ms;
                        let queue_ms = (stats.rtt_ms - stats.base_rtt_ms).max(0.0);
                        let link_tag = if stats.is_relay { "中继 · " } else { "" };
                        let fps_tag = if stats.is_static_saving {
                            "静态省流".to_string()
                        } else {
                            format!("{:.0}FPS", stats.live_fps)
                        };
                        let hud_w = if stats.is_relay { 156.0 } else { 116.0 };
                        let hud_hover = format!(
                            "主机: {}\n网络 RTT: {:.1}ms (基线 {:.1}ms · 排队 +{:.1}ms)\n编码: {:.1}ms | 解码: {:.1}ms\n实时码率: {:.2} Mbps (ABR 目标 {:.1} Mbps)",
                            stats.host_name,
                            stats.rtt_ms,
                            stats.base_rtt_ms,
                            queue_ms,
                            stats.host_encode_ms,
                            stats.client_decode_ms,
                            stats.live_bitrate_mbps,
                            stats.abr_target_mbps
                        );
                        ui.allocate_ui_with_layout(
                            Vec2::new(hud_w, 20.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.set_min_width(hud_w);
                                ui.label(
                                    RichText::new(format!(
                                        "{link_tag}{fps_tag} · {:.1}ms",
                                        total_ms
                                    ))
                                    .size(12.0)
                                    .monospace()
                                    .strong()
                                    .color(Color32::WHITE),
                                )
                                .on_hover_text(hud_hover);
                            },
                        );

                        if !stats.displays.is_empty() {
                            ui.separator();
                            for d in &stats.displays {
                                let label = if d.is_virtual {
                                    format!("虚拟{}", d.index + 1)
                                } else {
                                    format!("屏{}", d.index + 1)
                                };
                                let selected = stats.active_display == d.index;
                                let resp = ui.selectable_label(selected, label).on_hover_text(
                                    format!("{} ({}x{})", d.name, d.width, d.height),
                                );
                                if resp.clicked() && !selected {
                                    self.client.switch_display(d.index);
                                    self.show_toast(format!(
                                        "已切换至 屏幕 {} ({}x{})",
                                        d.index + 1,
                                        d.width,
                                        d.height
                                    ));
                                }
                            }
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.add(theme::danger_button("断开")).clicked() {
                                self.client.disconnect();
                                self.set_fps_mouse_locked(ctx, false);
                                self.remote_super_screen_on = false;
                                self.super_screen_auto_applied = false;
                                if self.is_fullscreen {
                                    self.is_fullscreen = false;
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                                }
                            }
                            if ui.button("收起").clicked() {
                                self.topbar_collapsed = true;
                            }
                            ui.menu_button("更多", |ui| {
                                ui.set_min_width(150.0);
                                if ui.button("同步本机剪贴板").clicked() {
                                    if let Some(txt) = get_clipboard_text() {
                                        if self
                                            .client
                                            .send_message(WireMessage::ClipboardText(txt))
                                        {
                                            self.show_toast("已同步剪贴板至远程主机");
                                        } else {
                                            self.show_toast("剪贴板发送失败：通道繁忙或已断开");
                                        }
                                    }
                                    ui.close_menu();
                                }
                                if ui
                                    .selectable_label(
                                        self.remote_super_screen_on,
                                        "超级屏（多屏合单屏）",
                                    )
                                    .clicked()
                                {
                                    self.remote_super_screen_on = !self.remote_super_screen_on;
                                    self.client.send_message(WireMessage::ToggleSuperScreen(
                                        self.remote_super_screen_on,
                                    ));
                                    self.show_toast(if self.remote_super_screen_on {
                                        "已开启超级屏：对方多屏合并为单屏"
                                    } else {
                                        "已关闭超级屏：对方多屏已还原"
                                    });
                                    ui.close_menu();
                                }
                                if ui
                                    .selectable_label(self.remote_privacy_on, "主机隐私黑屏")
                                    .clicked()
                                {
                                    self.remote_privacy_on = !self.remote_privacy_on;
                                    self.client.send_message(WireMessage::TogglePrivacyScreen(
                                        self.remote_privacy_on,
                                    ));
                                    ui.close_menu();
                                }
                                if ui.button("老板键隐藏 (Ctrl+Alt+H)").clicked() {
                                    self.toggle_boss_key(ctx);
                                    ui.close_menu();
                                }
                                if stats.is_loopback {
                                    ui.separator();
                                    let lbl = if self.loopback_allow_input {
                                        "✓ 本机回环操控: 开"
                                    } else {
                                        "本机回环防抢鼠标 (点此开启)"
                                    };
                                    if ui.button(lbl).clicked() {
                                        self.loopback_allow_input = !self.loopback_allow_input;
                                        ui.close_menu();
                                    }
                                }
                            });
                            if ui.button("传文件").clicked() && self.file_pick_rx.is_none() {
                                // Run native multi-file dialog off the UI thread (supports .sh/.bat/.ps1/.exe/any file!)
                                let (tx, rx) = mpsc::channel();
                                self.file_pick_rx = Some(rx);
                                std::thread::spawn(move || {
                                    let picked = rfd::FileDialog::new()
                                        .set_title("选择要发送至远程电脑的文件或脚本")
                                        .pick_files();
                                    let _ = tx.send(picked);
                                });
                            }
                            let muted = self.client.is_muted();
                            if ui
                                .selectable_label(muted, if muted { "静音" } else { "声音" })
                                .clicked()
                            {
                                self.client.set_muted(!muted);
                            }
                            if ui
                                .selectable_label(self.fps_relative_mouse, "锁鼠标")
                                .clicked()
                            {
                                let next = !self.fps_relative_mouse;
                                self.set_fps_mouse_locked(ctx, next);
                            }
                            if ui.selectable_label(self.is_fullscreen, "全屏").clicked() {
                                self.is_fullscreen = !self.is_fullscreen;
                                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(
                                    self.is_fullscreen,
                                ));
                            }
                            let mode_lbl = if self.gaming_mode_active {
                                "游戏超清"
                            } else {
                                "办公流畅"
                            };
                            if ui.button(mode_lbl).clicked() {
                                self.gaming_mode_active = !self.gaming_mode_active;
                                let preset = if self.gaming_mode_active {
                                    QualityPreset::GamingHighBitrate
                                } else {
                                    QualityPreset::OfficeLowBandwidth
                                };
                                let (nat_w, nat_h) = if stats.native_resolution.0 > 0
                                    && stats.native_resolution.1 > 0
                                {
                                    stats.native_resolution
                                } else {
                                    (stats.resolution.0.max(1920), stats.resolution.1.max(1080))
                                };
                                let mut cfg = EncoderConfig::from_preset(preset, nat_w, nat_h);
                                cfg.codec = stats.codec;
                                cfg.display_index = stats.active_display;
                                if stats.is_relay && cfg.bitrate_mbps > 4 {
                                    cfg.bitrate_mbps = 4;
                                    cfg.bitrate_bps_override = Some(4_000_000);
                                    cfg.fps = cfg.fps.min(60);
                                    self.show_toast("中继模式下已将峰值码率限制在 4Mbps 以防挤占服务器带宽");
                                }
                                self.client.update_quality(cfg);
                            }
                        });
                    });
                });
        }

        // Full-window remote canvas
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(Color32::BLACK))
            .show(ctx, |ui| {
                if let Some(tex) = &self.remote_texture {
                    let avail = ui.available_size();
                    let tex_size = tex.size_vec2();
                    let scale = (avail.x / tex_size.x).min(avail.y / tex_size.y).max(0.1);
                    let draw_size = tex_size * scale;

                    let (rect, response) =
                        ui.allocate_exact_size(avail, egui::Sense::click_and_drag());
                    let img_rect = egui::Rect::from_center_size(rect.center(), draw_size);
                    ui.painter().image(
                        tex.id(),
                        img_rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );

                    let focused = ctx.input(|i| i.focused);
                    if self.was_focused && !focused {
                        self.release_all_remote_inputs();
                        if self.fps_relative_mouse {
                            self.set_fps_mouse_locked(ctx, false);
                        }
                    }
                    self.was_focused = focused;

                    let input_enabled = !stats.is_loopback || self.loopback_allow_input;
                    let pointer_in_collapsed_pill = self.topbar_collapsed
                        && ctx.input(|i| i.pointer.hover_pos()).is_some_and(|p| p.y < 32.0);

                    if input_enabled
                        && focused
                        && (response.hovered() || self.fps_relative_mouse)
                        && !pointer_in_collapsed_pill
                    {
                        // 0ms local hardware cursor separation: mirror remote cursor shape locally!
                        if !self.fps_relative_mouse {
                            ctx.set_cursor_icon(cursor_kind_to_egui(stats.remote_cursor));
                        }
                        let mut pending_events: Vec<InputEvent> = Vec::new();
                        let (cur_ctrl, cur_shift, cur_alt) = ctx.input(|i| {
                            if self.fps_relative_mouse {
                                let motion = i.pointer.motion().unwrap_or(Vec2::ZERO);
                                let dx = motion.x.round() as i32;
                                let dy = motion.y.round() as i32;
                                if dx != 0 || dy != 0 {
                                    pending_events.push(InputEvent::MouseMoveRel { dx, dy });
                                }
                            } else if let Some(pos) = i.pointer.hover_pos()
                                && img_rect.contains(pos) {
                                    let x_norm = ((pos.x - img_rect.left()) / img_rect.width())
                                        .clamp(0.0, 1.0);
                                    let y_norm = ((pos.y - img_rect.top()) / img_rect.height())
                                        .clamp(0.0, 1.0);
                                    let moved = self.last_sent_norm.is_none_or(|(px, py)| {
                                        (x_norm - px).abs() > 0.0005
                                            || (y_norm - py).abs() > 0.0005
                                    });
                                    if moved {
                                        self.last_sent_norm = Some((x_norm, y_norm));
                                        pending_events
                                            .push(InputEvent::MouseMoveAbs { x_norm, y_norm });
                                    }
                                }

                            if i.raw_scroll_delta.y.abs() > 0.1 || i.raw_scroll_delta.x.abs() > 0.1
                            {
                                pending_events.push(InputEvent::MouseWheel {
                                    delta_x: (i.raw_scroll_delta.x * 3.0) as i32,
                                    delta_y: (i.raw_scroll_delta.y * 3.0) as i32,
                                });
                            }

                            for ev in &i.events {
                                match ev {
                                    egui::Event::PointerButton {
                                        button, pressed, ..
                                    } => {
                                        let btn = match button {
                                            egui::PointerButton::Primary => MouseBtn::Left,
                                            egui::PointerButton::Secondary => MouseBtn::Right,
                                            egui::PointerButton::Middle => MouseBtn::Middle,
                                            egui::PointerButton::Extra1 => MouseBtn::X1,
                                            egui::PointerButton::Extra2 => MouseBtn::X2,
                                        };
                                        pending_events.push(InputEvent::MouseButton {
                                            button: btn,
                                            pressed: *pressed,
                                        });
                                    }
                                    egui::Event::Key { key, pressed, .. } => {
                                        if let Some(vk) = egui_key_to_vk(*key) {
                                            pending_events.push(InputEvent::Key {
                                                vk,
                                                scan: 0,
                                                pressed: *pressed,
                                            });
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            (i.modifiers.ctrl, i.modifiers.shift, i.modifiers.alt)
                        });

                        // Sync modifier key transitions (Ctrl / Shift / Alt) so shortcuts & FPS sprint/crouch work!
                        for (prev, cur, vk) in [
                            (&mut self.last_mod_ctrl, cur_ctrl, 0xA2u16),  // VK_LCONTROL
                            (&mut self.last_mod_shift, cur_shift, 0xA0u16), // VK_LSHIFT
                            (&mut self.last_mod_alt, cur_alt, 0xA4u16),    // VK_LMENU
                        ] {
                            if *prev != cur {
                                *prev = cur;
                                self.client.send_input(InputEvent::Key {
                                    vk,
                                    scan: 0,
                                    pressed: cur,
                                });
                            }
                        }

                        for ev in pending_events {
                            match &ev {
                                InputEvent::Key { vk, pressed, .. } => {
                                    if *pressed {
                                        self.pressed_remote_keys.insert(*vk);
                                    } else {
                                        self.pressed_remote_keys.remove(vk);
                                    }
                                }
                                InputEvent::MouseButton { button, pressed } => {
                                    if *pressed {
                                        self.pressed_remote_buttons.insert(*button);
                                    } else {
                                        self.pressed_remote_buttons.remove(button);
                                    }
                                }
                                _ => {}
                            }
                            self.client.send_input(ev);
                        }
                    }
                } else {
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            RichText::new("正在建立低延迟硬件画面...")
                                .size(15.0)
                                .color(Color32::from_rgb(160, 170, 185)),
                        );
                    });
                }
            });

        if self.fps_relative_mouse {
            egui::Area::new(egui::Id::new("uu_fps_lock_hint"))
                .anchor(egui::Align2::CENTER_TOP, Vec2::new(0.0, if self.topbar_collapsed { 36.0 } else { 46.0 }))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(Color32::from_rgba_unmultiplied(20, 24, 33, 210))
                        .stroke(Stroke::new(1.0_f32, theme::ACCENT_BLUE))
                        .corner_radius(CornerRadius::same(14))
                        .inner_margin(Margin::symmetric(12, 4))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("FPS 鼠标已锁定 · 按 Ctrl+Alt+G 解锁")
                                    .size(11.5)
                                    .color(Color32::WHITE),
                            );
                        });
                });
        }

        if self.topbar_collapsed {
            egui::Area::new(egui::Id::new("uu_collapsed_pill"))
                .anchor(egui::Align2::CENTER_TOP, Vec2::new(0.0, 6.0))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(Color32::from_rgba_unmultiplied(20, 24, 33, 220))
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(55, 65, 81)))
                        .corner_radius(CornerRadius::same(16))
                        .inner_margin(Margin::symmetric(12, 4))
                        .show(ui, |ui| {
                            ui.style_mut().visuals = egui::Visuals::dark();
                            ui.horizontal(|ui| {
                                let total_ms = stats.rtt_ms
                                    + stats.host_encode_ms
                                    + stats.client_decode_ms;
                                ui.allocate_ui_with_layout(
                                    Vec2::new(108.0, 18.0),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.set_min_width(108.0);
                                        ui.label(
                                            RichText::new(format!(
                                                "{:.0}FPS · {:.1}ms",
                                                stats.live_fps, total_ms
                                            ))
                                            .size(11.5)
                                            .monospace()
                                            .color(Color32::WHITE),
                                        );
                                    },
                                );
                                if ui.small_button("展开顶栏").clicked() {
                                    self.topbar_collapsed = false;
                                }
                            });
                        });
                });
        }
    }

    fn ui_close_confirm_modal(&mut self, ctx: &egui::Context) {
        if !self.show_close_dialog {
            return;
        }
        // Semi-transparent backdrop
        let screen = ctx.screen_rect();
        egui::Area::new(egui::Id::new("uu_close_backdrop"))
            .fixed_pos(screen.min)
            .order(egui::Order::Middle)
            .show(ctx, |ui| {
                let (r, _) = ui.allocate_exact_size(screen.size(), egui::Sense::click());
                ui.painter()
                    .rect_filled(r, 0.0, Color32::from_rgba_unmultiplied(15, 23, 42, 110));
            });

        egui::Window::new("关闭 Remoto远程")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(360.0, 175.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                ui.add_space(6.0);
                ui.label(
                    RichText::new("点击关闭按钮时，您希望执行以下哪项操作？")
                        .size(14.0)
                        .color(theme::text_primary()),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new("· 最小化到托盘：保持后台无人值守在线，可随时被远程连接\n· 彻底退出：完全关闭主程序与 P2P 引擎进程，不残留后台")
                        .size(12.0)
                        .color(theme::text_secondary()),
                );
                ui.add_space(10.0);
                ui.checkbox(
                    &mut self.close_dialog_remember,
                    RichText::new("记住我的选择（可在 设置 → 常规 中修改）").size(12.5),
                );
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(theme::primary_button(
                            "最小化到托盘",
                            Vec2::new(120.0, 34.0),
                        ))
                        .clicked()
                    {
                        if self.close_dialog_remember {
                            self.cfg.close_behavior = CloseBehavior::MinimizeToTray;
                            let _ = self.cfg.save();
                        }
                        self.show_close_dialog = false;
                        self.hide_to_tray(ctx);
                    }
                    ui.add_space(6.0);
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("彻底退出").size(13.5).color(Color32::WHITE),
                            )
                            .fill(theme::ACCENT_RED)
                            .corner_radius(CornerRadius::same(7))
                            .min_size(Vec2::new(100.0, 34.0)),
                        )
                        .clicked()
                    {
                        if self.close_dialog_remember {
                            self.cfg.close_behavior = CloseBehavior::Quit;
                            let _ = self.cfg.save();
                        }
                        self.quit_app_cleanly(ctx);
                    }
                    ui.add_space(6.0);
                    if ui
                        .add(
                            egui::Button::new(RichText::new("取消").size(13.0))
                                .min_size(Vec2::new(72.0, 34.0)),
                        )
                        .clicked()
                    {
                        self.show_close_dialog = false;
                    }
                });
            });
    }

    fn ui_toast(&mut self, ctx: &egui::Context) {
        if let Some((msg, at)) = &self.toast {
            if at.elapsed() > Duration::from_secs(3) {
                self.toast = None;
                return;
            }
            egui::Area::new(egui::Id::new("uu_toast"))
                .anchor(egui::Align2::CENTER_BOTTOM, Vec2::new(0.0, -24.0))
                .order(egui::Order::Tooltip)
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(Color32::from_rgba_unmultiplied(29, 33, 41, 235))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(16, 9))
                        .show(ui, |ui| {
                            ui.label(RichText::new(msg).size(13.0).color(Color32::WHITE));
                        });
                });
        }
    }
}

impl eframe::App for RemotoApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Apply native Windows 11 DWM rounded corners + shadow to our borderless window once visible
        if !self.dwm_rounded_applied && !self.window_hidden {
            self.dwm_rounded_applied = apply_win11_rounded_corners("Remoto远程");
        }

        // 1. Poll OS-level System Tray & Global Hotkey events
        for ev in self.tray.poll_events() {
            match ev {
                TrayEvent::ShowWindow => self.show_from_tray(ctx),
                TrayEvent::ToggleBossKey => self.toggle_boss_key(ctx),
                TrayEvent::QuitApp => self.quit_app_cleanly(ctx),
            }
        }

        // Intercept OS close (e.g. Alt+F4 / taskbar close) -> follow user close behavior (Ask / Tray / Quit)
        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_exit {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.request_close_action(ctx);
        }

        // Drain background client toasts (e.g., async chunked file transfer status)
        for msg in self.client.take_toasts() {
            self.show_toast(msg);
        }

        // Poll async non-blocking multi-file picker dialog
        if let Some(rx) = &self.file_pick_rx
            && let Ok(picked_opt) = rx.try_recv()
        {
            self.file_pick_rx = None;
            if let Some(paths) = picked_opt {
                for path in paths {
                    self.send_file_from_path(path);
                }
            }
        }

        // Enable 4-edge / 4-corner borderless window resizing
        self.handle_borderless_resize(ctx);

        // Local shortcuts matching Settings -> Keyboard (Global Boss Key also handled by RegisterHotKey!)
        let (boss, rel, fs, prev_mon, next_mon) = ctx.input(|i| {
            let m = i.modifiers.ctrl && i.modifiers.alt;
            (
                m && i.key_pressed(egui::Key::H),
                m && i.key_pressed(egui::Key::G),
                m && i.key_pressed(egui::Key::F),
                m && i.key_pressed(egui::Key::ArrowLeft),
                m && i.key_pressed(egui::Key::ArrowRight),
            )
        });
        if boss {
            self.toggle_boss_key(ctx);
        }
        if self.client.is_connected() {
            if rel {
                let next = !self.fps_relative_mouse;
                self.set_fps_mouse_locked(ctx, next);
            }
            if fs {
                self.is_fullscreen = !self.is_fullscreen;
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.is_fullscreen));
            }
            if prev_mon || next_mon {
                let st = self.client.stats.lock().unwrap().clone();
                if st.displays.len() > 1 {
                    let cur_pos = st
                        .displays
                        .iter()
                        .position(|d| d.index == st.active_display)
                        .unwrap_or(0);
                    let next_pos = if next_mon {
                        (cur_pos + 1) % st.displays.len()
                    } else {
                        (cur_pos + st.displays.len() - 1) % st.displays.len()
                    };
                    self.client.switch_display(st.displays[next_pos].index);
                }
            }
        }

        if self.cfg.passphrase.trim().is_empty() {
            self.ui_custom_titlebar(ctx);
            self.ui_onboarding(ctx);
        } else if self.client.is_connected() {
            self.ui_remote_session(ctx);
        } else {
            let devices = self.all_devices();
            self.ui_custom_titlebar(ctx);
            self.ui_sidebar(ctx, &devices);
            // Outer shell is BG_SIDEBAR (#F3F5F8); inner white sheet has 12px top-left rounded corner (1:1 UU!)
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.fill(theme::bg_sidebar()))
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(theme::bg_main())
                        .stroke(Stroke::new(1.0_f32, theme::border_light()))
                        .corner_radius(CornerRadius {
                            nw: 12,
                            ne: 0,
                            sw: 0,
                            se: 0,
                        })
                        .inner_margin(Margin::symmetric(28, 24))
                        .show(ui, |ui| {
                            ui.set_min_size(ui.available_size());
                            match self.nav.clone() {
                                NavPage::DeviceDetail(code) => {
                                    let chosen = devices
                                        .iter()
                                        .find(|d| d.raw_device_code == code)
                                        .or_else(|| devices.first())
                                        .cloned();
                                    if let Some(dev) = chosen {
                                        self.ui_device_detail_page(ui, &dev);
                                    }
                                }
                                NavPage::AllDevices => self.ui_all_devices_page(ui, &devices),
                                NavPage::RemoteAssist => self.ui_remote_assist_page(ui),
                                NavPage::Settings => self.ui_settings_page(ui),
                            }
                        });
                });
        }

        self.ui_close_confirm_modal(ctx);
        self.ui_toast(ctx);

        let is_connected = self.client.is_connected();
        self.mesh.set_session_active(is_connected);

        if is_connected {
            // Decode thread already wakes us immediately via ctx.request_repaint() on every new frame!
            // Avoid unconditional busy-spin under vsync:false while keeping HUD/input responsive.
            let interacted = ctx.input(|i| {
                i.pointer.any_pressed()
                    || i.pointer.any_released()
                    || i.pointer.delta() != Vec2::ZERO
                    || !i.events.is_empty()
            });
            if interacted {
                ctx.request_repaint();
            } else {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        } else {
            let interacted = ctx.input(|i| {
                i.pointer.any_pressed()
                    || i.pointer.any_released()
                    || !i.events.is_empty()
            });
            if interacted {
                ctx.request_repaint();
            } else {
                ctx.request_repaint_after(Duration::from_secs(1));
            }
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.release_all_remote_inputs();
        self.client.disconnect();
        self.host.stop();
        self.mesh.stop_blocking();
        self.tray.remove_icon_now();
    }
}

/// Paints a fast, sleek UU-style Windows 11 desktop preview card with centered `进入桌面 ->`.
fn paint_uu_hero_banner(painter: &egui::Painter, rect: egui::Rect, is_self: bool, hovered: bool) {
    let painter = painter.with_clip_rect(rect);
    let base_col = if is_self {
        Color32::from_rgb(92, 152, 236)
    } else {
        Color32::from_rgb(56, 86, 126)
    };
    let top_round = CornerRadius {
        nw: 10,
        ne: 10,
        sw: 0,
        se: 0,
    };
    painter.rect_filled(rect, top_round, base_col);

    // 2 crisp layered translucent blooms (kept inside the rounded top corners so no gray bleed!)
    painter.circle_filled(
        egui::pos2(rect.center().x - 40.0, rect.center().y - 10.0),
        115.0,
        Color32::from_rgba_unmultiplied(150, 205, 255, 55),
    );
    painter.circle_filled(
        egui::pos2(rect.center().x + 55.0, rect.center().y + 20.0),
        100.0,
        Color32::from_rgba_unmultiplied(255, 255, 255, if hovered { 45 } else { 28 }),
    );

    if hovered {
        painter.rect_filled(
            rect,
            top_round,
            Color32::from_rgba_unmultiplied(0, 0, 0, 30),
        );
    }

    let cta_text = if is_self {
        "本机回环测试  →"
    } else {
        "进入桌面  →"
    };
    let cta_rect = egui::Rect::from_center_size(
        egui::pos2(rect.center().x, rect.bottom() - 48.0),
        Vec2::new(150.0, 36.0),
    );
    painter.rect_filled(
        cta_rect,
        CornerRadius::same(18),
        Color32::from_rgba_unmultiplied(0, 0, 0, if hovered { 115 } else { 75 }),
    );
    painter.text(
        cta_rect.center(),
        egui::Align2::CENTER_CENTER,
        cta_text,
        egui::FontId::proportional(14.0),
        Color32::WHITE,
    );
}

/// Parses pasted "复制并分享" text such as `设备ID: 900 729 603  口令: PC1016`
/// into `(device_id, password)` so pasting into the first input auto-fills both boxes!
fn parse_shared_invite(raw: &str) -> Option<(String, String)> {
    let pwd_idx = raw.find("口令")?;
    let id_part = &raw[..pwd_idx];
    let pwd_part = &raw[pwd_idx + "口令".len()..];

    let digits: String = id_part.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() != 9 {
        return None;
    }
    let formatted_id = format!("{} {} {}", &digits[0..3], &digits[3..6], &digits[6..9]);
    let cleaned_pwd = pwd_part
        .trim_start_matches(|c: char| c == ':' || c == '：' || c.is_whitespace())
        .trim()
        .to_string();
    if cleaned_pwd.is_empty() {
        return None;
    }
    Some((formatted_id, cleaned_pwd))
}

#[cfg(windows)]
fn apply_win11_rounded_corners(title: &str) -> bool {
    use windows::Win32::Graphics::Dwm::{
        DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        ChangeWindowMessageFilterEx, FindWindowW, MSGFLT_ALLOW, WM_COPYDATA, WM_DROPFILES,
    };
    use windows::core::PCWSTR;

    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        if let Ok(hwnd) = FindWindowW(PCWSTR::null(), PCWSTR(wide.as_ptr()))
            && !hwnd.0.is_null()
        {
            let pref = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &pref as *const _ as *const std::ffi::c_void,
                std::mem::size_of_val(&pref) as u32,
            );
            // Allow drag-and-drop of scripts/files from Explorer even when running as Administrator (UIPI bypass)
            let _ = ChangeWindowMessageFilterEx(hwnd, WM_DROPFILES, MSGFLT_ALLOW, None);
            let _ = ChangeWindowMessageFilterEx(hwnd, WM_COPYDATA, MSGFLT_ALLOW, None);
            let _ = ChangeWindowMessageFilterEx(hwnd, 0x0049, MSGFLT_ALLOW, None); // WM_COPYGLOBALDATA
            return true;
        }
    }
    false
}

/// Ensures only one RemotoControl instance runs at a time (prevents duplicate tray icons).
/// If an instance already exists, brings its window to the foreground and returns `false`.
#[cfg(windows)]
fn acquire_single_instance_lock() -> Option<windows::Win32::Foundation::HANDLE> {
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
    };
    use windows::core::PCWSTR;

    let name: Vec<u16> = "Local\\RemotoControl_SingleInstance_v2\0"
        .encode_utf16()
        .collect();
    unsafe {
        let handle = CreateMutexW(None, false, PCWSTR(name.as_ptr())).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let title: Vec<u16> = "Remoto远程\0".encode_utf16().collect();
            if let Ok(hwnd) = FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr()))
                && !hwnd.0.is_null()
            {
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
            let _ = windows::Win32::Foundation::CloseHandle(handle);
            return None;
        }
        Some(handle)
    }
}

#[cfg(not(windows))]
fn apply_win11_rounded_corners(_title: &str) -> bool {
    true
}

fn shorten_gpu_name(raw: &str) -> String {
    raw.replace("NVIDIA GeForce ", "")
        .replace("AMD Radeon(TM) ", "Radeon ")
        .replace("Intel(R) ", "Intel ")
        .trim()
        .to_string()
}

fn cursor_kind_to_egui(kind: CursorKind) -> egui::CursorIcon {
    match kind {
        CursorKind::Arrow => egui::CursorIcon::Default,
        CursorKind::IBeam => egui::CursorIcon::Text,
        CursorKind::Hand => egui::CursorIcon::PointingHand,
        CursorKind::Wait => egui::CursorIcon::Progress,
        CursorKind::Crosshair => egui::CursorIcon::Crosshair,
        CursorKind::SizeNS => egui::CursorIcon::ResizeVertical,
        CursorKind::SizeWE => egui::CursorIcon::ResizeHorizontal,
        CursorKind::SizeNWSE => egui::CursorIcon::ResizeNwSe,
        CursorKind::SizeNESW => egui::CursorIcon::ResizeNeSw,
        CursorKind::SizeAll => egui::CursorIcon::Move,
        CursorKind::No => egui::CursorIcon::NotAllowed,
        CursorKind::Hidden => egui::CursorIcon::None,
    }
}

fn egui_key_to_vk(key: egui::Key) -> Option<u16> {
    use egui::Key;
    Some(match key {
        Key::A => 0x41, Key::B => 0x42, Key::C => 0x43, Key::D => 0x44, Key::E => 0x45,
        Key::F => 0x46, Key::G => 0x47, Key::H => 0x48, Key::I => 0x49, Key::J => 0x4A,
        Key::K => 0x4B, Key::L => 0x4C, Key::M => 0x4D, Key::N => 0x4E, Key::O => 0x4F,
        Key::P => 0x50, Key::Q => 0x51, Key::R => 0x52, Key::S => 0x53, Key::T => 0x54,
        Key::U => 0x55, Key::V => 0x56, Key::W => 0x57, Key::X => 0x58, Key::Y => 0x59,
        Key::Z => 0x5A,
        Key::Num0 => 0x30, Key::Num1 => 0x31, Key::Num2 => 0x32, Key::Num3 => 0x33,
        Key::Num4 => 0x34, Key::Num5 => 0x35, Key::Num6 => 0x36, Key::Num7 => 0x37,
        Key::Num8 => 0x38, Key::Num9 => 0x39,
        Key::Enter => 0x0D, Key::Escape => 0x1B, Key::Backspace => 0x08, Key::Tab => 0x09,
        Key::Space => 0x20,
        Key::PageUp => 0x21, Key::PageDown => 0x22, Key::End => 0x23, Key::Home => 0x24,
        Key::ArrowLeft => 0x25, Key::ArrowUp => 0x26, Key::ArrowRight => 0x27,
        Key::ArrowDown => 0x28, Key::Insert => 0x2D, Key::Delete => 0x2E,
        // Punctuation & symbols (US-ANSI OEM virtual keys)
        Key::Semicolon => 0xBA, Key::Colon => 0xBA,
        Key::Equals => 0xBB, Key::Plus => 0xBB,
        Key::Comma => 0xBC,
        Key::Minus => 0xBD,
        Key::Period => 0xBE,
        Key::Slash => 0xBF, Key::Questionmark => 0xBF,
        Key::Backtick => 0xC0,
        Key::OpenBracket => 0xDB, Key::OpenCurlyBracket => 0xDB,
        Key::Backslash => 0xDC, Key::Pipe => 0xDC,
        Key::CloseBracket => 0xDD, Key::CloseCurlyBracket => 0xDD,
        Key::Quote => 0xDE,
        Key::F1 => 0x70, Key::F2 => 0x71, Key::F3 => 0x72, Key::F4 => 0x73,
        Key::F5 => 0x74, Key::F6 => 0x75, Key::F7 => 0x76, Key::F8 => 0x77,
        Key::F9 => 0x78, Key::F10 => 0x79, Key::F11 => 0x7A, Key::F12 => 0x7B,
        Key::F13 => 0x7C, Key::F14 => 0x7D, Key::F15 => 0x7E, Key::F16 => 0x7F,
        Key::F17 => 0x80, Key::F18 => 0x81, Key::F19 => 0x82, Key::F20 => 0x83,
        _ => return None,
    })
}

fn main() -> eframe::Result<()> {
    updater::handle_startup_update_cleanup();

    #[cfg(windows)]
    let _single_instance_guard = match acquire_single_instance_lock() {
        Some(h) => h,
        None => return Ok(()),
    };

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let start_minimized = std::env::args().any(|a| a == "--minimized");

    let app_icon = egui::IconData {
        rgba: tray::render_brand_icon_rgba(64),
        width: 64,
        height: 64,
    };

    let native_options = eframe::NativeOptions {
        hardware_acceleration: eframe::HardwareAcceleration::Preferred,
        // Disable VSync to eliminate 16.7~33.3ms SwapChain queue latency during remote streaming!
        vsync: false,
        viewport: egui::ViewportBuilder::default()
            .with_decorations(false)
            .with_visible(!start_minimized)
            .with_inner_size([1020.0, 680.0])
            .with_min_inner_size([860.0, 560.0])
            .with_icon(Arc::new(app_icon))
            .with_title("Remoto远程"),
        ..Default::default()
    };

    eframe::run_native(
        "RemotoControl",
        native_options,
        Box::new(move |cc| Ok(Box::new(RemotoApp::new(cc, start_minimized)))),
    )
}
