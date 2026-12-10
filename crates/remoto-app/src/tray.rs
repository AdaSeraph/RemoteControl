use eframe::egui;
use std::sync::{Arc, mpsc};

/// Generates an anti-aliased 4x supersampled RGBA brand icon matching `theme::paint_brand_logo`:
/// rounded electric-indigo gradient badge + white remote-link ring + white core + teal accent node.
pub fn render_brand_icon_rgba(size: u32) -> Vec<u8> {
    let mut out = vec![0u8; (size * size * 4) as usize];
    let s = size as f32;
    let half = s * 0.5;
    let pad = s * 0.06;
    let box_half = half - pad;
    let corner_r = s * 0.24;

    // Ring & dot geometry normalized to `size`
    let ring_cx = half - s * 0.04;
    let ring_cy = half + s * 0.02;
    let ring_r = s * 0.24;
    let ring_thick = s * 0.085;
    let core_r = s * 0.085;

    let dot_cx = half + s * 0.22;
    let dot_cy = half - s * 0.20;
    let dot_r = s * 0.125;

    let samples = 4u32;
    let inv_samples = 1.0 / (samples * samples) as f32;

    for y in 0..size {
        for x in 0..size {
            let mut acc_r = 0.0f32;
            let mut acc_g = 0.0f32;
            let mut acc_b = 0.0f32;
            let mut acc_a = 0.0f32;

            for sy in 0..samples {
                for sx in 0..samples {
                    let px = x as f32 + (sx as f32 + 0.5) / samples as f32;
                    let py = y as f32 + (sy as f32 + 0.5) / samples as f32;

                    // Signed distance to rounded rectangle
                    let dx = (px - half).abs() - (box_half - corner_r);
                    let dy = (py - half).abs() - (box_half - corner_r);
                    let dist_rr = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt()
                        + dx.max(dy).min(0.0)
                        - corner_r;

                    if dist_rr > 0.0 {
                        continue;
                    }

                    // Base electric-indigo vertical gradient (#3B82F6 -> #1D4ED8)
                    let t = (py / s).clamp(0.0, 1.0);
                    let mut r = 59.0 * (1.0 - t) + 29.0 * t;
                    let mut g = 130.0 * (1.0 - t) + 78.0 * t;
                    let mut b = 246.0 * (1.0 - t) + 216.0 * t;

                    // White outer link ring + center core dot
                    let d_ring = ((px - ring_cx).powi(2) + (py - ring_cy).powi(2)).sqrt();
                    let on_ring = (d_ring - ring_r).abs() <= ring_thick * 0.5;
                    let on_core = d_ring <= core_r;
                    if on_ring || on_core {
                        r = 255.0;
                        g = 255.0;
                        b = 255.0;
                    }

                    // Teal/mint accent link node on top-right (#38E0C4)
                    let d_dot = ((px - dot_cx).powi(2) + (py - dot_cy).powi(2)).sqrt();
                    if d_dot <= dot_r {
                        r = 56.0;
                        g = 224.0;
                        b = 196.0;
                    }

                    acc_r += r;
                    acc_g += g;
                    acc_b += b;
                    acc_a += 255.0;
                }
            }

            let idx = ((y * size + x) * 4) as usize;
            let a = (acc_a * inv_samples).round().clamp(0.0, 255.0) as u8;
            if a > 0 {
                // Un-premultiply RGB by coverage for crisp non-fringing edges
                let cov = acc_a / 255.0;
                out[idx] = (acc_r / cov).round().clamp(0.0, 255.0) as u8;
                out[idx + 1] = (acc_g / cov).round().clamp(0.0, 255.0) as u8;
                out[idx + 2] = (acc_b / cov).round().clamp(0.0, 255.0) as u8;
                out[idx + 3] = a;
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    ShowWindow,
    ToggleBossKey,
    QuitApp,
}

pub struct TrayController {
    rx: mpsc::Receiver<TrayEvent>,
    #[cfg(windows)]
    msg_hwnd: Arc<std::sync::atomic::AtomicIsize>,
}

impl TrayController {
    pub fn start(ctx: egui::Context, on_quit: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (tx, rx) = mpsc::channel();
        #[cfg(windows)]
        let msg_hwnd = Arc::new(std::sync::atomic::AtomicIsize::new(0));

        #[cfg(windows)]
        {
            let hwnd_slot = msg_hwnd.clone();
            std::thread::spawn(move || {
                win::run_tray_loop(tx, ctx, hwnd_slot, on_quit);
            });
        }

        Self {
            rx,
            #[cfg(windows)]
            msg_hwnd,
        }
    }

    pub fn poll_events(&self) -> Vec<TrayEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }

    /// Synchronously removes the Windows tray icon so no ghost icon lingers after process exit.
    pub fn remove_icon_now(&self) {
        #[cfg(windows)]
        {
            let raw = self.msg_hwnd.swap(0, std::sync::atomic::Ordering::SeqCst);
            if raw != 0 {
                win::delete_tray_icon_sync(raw);
            }
        }
    }
}

impl Drop for TrayController {
    fn drop(&mut self) {
        self.remove_icon_now();
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::{Arc, OnceLock};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
        DeleteObject,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
    };
    use windows::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos,
        GetMessageW, HICON, ICONINFO, IDI_APPLICATION, LoadIconW, MF_SEPARATOR, MF_STRING, MSG,
        PostMessageW, PostQuitMessage, RegisterClassW, SW_RESTORE, SW_SHOW, SetForegroundWindow,
        ShowWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD, TrackPopupMenu,
        TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE, WM_DESTROY, WM_HOTKEY,
        WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP, WNDCLASSW,
    };
    use windows::core::PCWSTR;

    const WM_TRAYICON: u32 = WM_APP + 42;
    const HOTKEY_BOSS_ID: i32 = 1;
    const CMD_SHOW: usize = 1001;
    const CMD_QUIT: usize = 1002;

    struct TrayGlobals {
        tx: mpsc::Sender<TrayEvent>,
        ctx: egui::Context,
        on_quit: Arc<dyn Fn() + Send + Sync>,
    }

    static GLOBALS: OnceLock<TrayGlobals> = OnceLock::new();

    pub fn delete_tray_icon_sync(raw_hwnd: isize) {
        unsafe {
            let hwnd = HWND(raw_hwnd as *mut std::ffi::c_void);
            let _ = UnregisterHotKey(Some(hwnd), HOTKEY_BOSS_ID);
            let nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: 1,
                ..Default::default()
            };
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    /// Directly wakes the hidden Win32 main window so winit/eframe resumes update() immediately.
    fn wake_main_window_win32() {
        let title: Vec<u16> = "Remoto远程\0".encode_utf16().collect();
        unsafe {
            if let Ok(hwnd) = FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr()))
                && !hwnd.0.is_null()
            {
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
        }
    }

    fn emit(ev: TrayEvent) {
        if let Some(g) = GLOBALS.get() {
            let _ = g.tx.send(ev);
            if matches!(ev, TrayEvent::ShowWindow | TrayEvent::ToggleBossKey) {
                wake_main_window_win32();
            }
            g.ctx.request_repaint();
        }
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_HOTKEY => {
                if wparam.0 as i32 == HOTKEY_BOSS_ID {
                    emit(TrayEvent::ToggleBossKey);
                }
                LRESULT(0)
            }
            WM_TRAYICON => {
                let mouse_msg = (lparam.0 & 0xFFFF) as u32;
                if mouse_msg == WM_LBUTTONUP || mouse_msg == WM_LBUTTONDBLCLK {
                    emit(TrayEvent::ShowWindow);
                } else if mouse_msg == WM_RBUTTONUP {
                    unsafe {
                        if let Ok(hmenu) = CreatePopupMenu() {
                            let show_txt: Vec<u16> = "显示 Remoto远程\0".encode_utf16().collect();
                            let quit_txt: Vec<u16> = "彻底退出\0".encode_utf16().collect();
                            let _ = AppendMenuW(
                                hmenu,
                                MF_STRING,
                                CMD_SHOW,
                                PCWSTR(show_txt.as_ptr()),
                            );
                            let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
                            let _ = AppendMenuW(
                                hmenu,
                                MF_STRING,
                                CMD_QUIT,
                                PCWSTR(quit_txt.as_ptr()),
                            );
                            let mut pt = POINT::default();
                            let _ = GetCursorPos(&mut pt);
                            let _ = SetForegroundWindow(hwnd);
                            let cmd = TrackPopupMenu(
                                hmenu,
                                TPM_RETURNCMD | TPM_LEFTALIGN | TPM_BOTTOMALIGN,
                                pt.x,
                                pt.y,
                                Some(0),
                                hwnd,
                                None,
                            );
                            let _ = DestroyMenu(hmenu);
                            if cmd.0 as usize == CMD_SHOW {
                                emit(TrayEvent::ShowWindow);
                            } else if cmd.0 as usize == CMD_QUIT {
                                // Remove tray icon & hotkey synchronously right now, then run full shutdown!
                                delete_tray_icon_sync(hwnd.0 as isize);
                                if let Some(g) = GLOBALS.get() {
                                    let _ = g.tx.send(TrayEvent::QuitApp);
                                    (g.on_quit)();
                                }
                                std::process::exit(0);
                            }
                        }
                    }
                }
                LRESULT(0)
            }
            WM_CLOSE => unsafe {
                let _ = UnregisterHotKey(Some(hwnd), HOTKEY_BOSS_ID);
                let nid = NOTIFYICONDATAW {
                    cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: hwnd,
                    uID: 1,
                    ..Default::default()
                };
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            },
            WM_DESTROY => unsafe {
                PostQuitMessage(0);
                LRESULT(0)
            },
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    /// Builds a crisp 32-bit BGRA transparent Win32 HICON from our anti-aliased brand icon.
    fn create_brand_hicon(size: u32) -> Option<HICON> {
        let rgba = render_brand_icon_rgba(size);
        unsafe {
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: size as i32,
                    biHeight: -(size as i32), // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };

            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let hbm_color = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
            if bits.is_null() {
                let _ = DeleteObject(hbm_color.into());
                return None;
            }

            // Copy RGBA -> premultiplied BGRA for Windows alpha-blended tray icons
            let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (size * size * 4) as usize);
            for i in (0..rgba.len()).step_by(4) {
                let a = rgba[i + 3] as u32;
                dst[i] = ((rgba[i + 2] as u32 * a) / 255) as u8; // B
                dst[i + 1] = ((rgba[i + 1] as u32 * a) / 255) as u8; // G
                dst[i + 2] = ((rgba[i] as u32 * a) / 255) as u8; // R
                dst[i + 3] = a as u8; // A
            }

            let mask_len = (((size + 15) / 16) * 2 * size) as usize;
            let mask_bits = vec![0u8; mask_len];
            let hbm_mask = CreateBitmap(size as i32, size as i32, 1, 1, Some(mask_bits.as_ptr() as _));

            let icon_info = ICONINFO {
                fIcon: true.into(),
                xHotspot: 0,
                yHotspot: 0,
                hbmMask: hbm_mask,
                hbmColor: hbm_color,
            };
            let hicon = CreateIconIndirect(&icon_info).ok();
            let _ = DeleteObject(hbm_color.into());
            let _ = DeleteObject(hbm_mask.into());
            hicon
        }
    }

    pub fn run_tray_loop(
        tx: mpsc::Sender<TrayEvent>,
        ctx: egui::Context,
        hwnd_slot: Arc<AtomicIsize>,
        on_quit: Arc<dyn Fn() + Send + Sync>,
    ) {
        let _ = GLOBALS.set(TrayGlobals { tx, ctx, on_quit });
        unsafe {
            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            let class_name: Vec<u16> = "RemotoTrayHiddenWnd\0".encode_utf16().collect();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(tray_wnd_proc),
                hInstance: hinstance.into(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let Ok(hwnd) = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name.as_ptr()),
                PCWSTR::null(),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance.into()),
                None,
            ) else {
                return;
            };

            hwnd_slot.store(hwnd.0 as isize, Ordering::SeqCst);

            // Register OS-level global Boss Key: Ctrl + Alt + H
            let _ = RegisterHotKey(
                Some(hwnd),
                HOTKEY_BOSS_ID,
                MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
                b'H' as u32,
            );

            // Install crisp 32x32 anti-aliased Windows System Tray Icon (fallback to IDI_APPLICATION)
            let custom_icon = create_brand_hicon(32);
            let hicon = custom_icon
                .unwrap_or_else(|| LoadIconW(None, IDI_APPLICATION).unwrap_or_default());
            let mut tip_buf = [0u16; 128];
            let tip_str: Vec<u16> = format!(
                "Remoto远程 v{} — 后台运行中（右键可彻底退出）",
                crate::updater::APP_VERSION
            )
            .encode_utf16()
            .collect();
            let n = tip_str.len().min(tip_buf.len() - 1);
            tip_buf[..n].copy_from_slice(&tip_str[..n]);

            let nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: 1,
                uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
                uCallbackMessage: WM_TRAYICON,
                hIcon: hicon,
                szTip: tip_buf,
                ..Default::default()
            };
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if let Some(icon) = custom_icon {
                let _ = DestroyIcon(icon);
            }
        }
    }
}
