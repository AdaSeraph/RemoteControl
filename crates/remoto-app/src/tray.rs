use eframe::egui;
use std::sync::{Arc, mpsc};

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
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
    };
    use windows::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW, IDI_APPLICATION, LoadIconW,
        MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassW, SW_RESTORE,
        SW_SHOW, SetForegroundWindow, ShowWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD,
        TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE,
        WM_DESTROY, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP, WNDCLASSW,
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

            // Install Windows System Tray Icon
            let hicon = LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
            let mut tip_buf = [0u16; 128];
            let tip_str: Vec<u16> = "Remoto远程 — 后台运行中（右键可彻底退出）"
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
        }
    }
}
