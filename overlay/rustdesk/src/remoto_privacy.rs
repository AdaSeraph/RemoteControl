//! RemotoControl Host Privacy Mode:
//! - Fullscreen topmost black curtain with `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`
//!   so physical monitors go pitch black while DXGI Desktop Duplication streams the live desktop.
//! - Subtle drifting anti-burn-in hint: "正在远程防窥控制中 · 本地按 Ctrl + Alt + P 紧急退出防窥"
//! - Low-level physical keyboard & mouse hooks (`WH_KEYBOARD_LL` / `WH_MOUSE_LL`) that block
//!   local physical input (`!(flags & INJECTED)`) while passing remote injected input untouched.
//! - Local emergency exit shortcut `Ctrl + Alt + P` (<200ms restore).

use std::sync::atomic::{AtomicBool, Ordering};

static PRIVACY_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn is_privacy_curtain_active() -> bool {
    PRIVACY_ACTIVE.load(Ordering::SeqCst)
}

#[cfg(windows)]
mod win {
    use super::PRIVACY_ACTIVE;
    use hbb_common::log;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::Ordering;
    use std::sync::{Mutex, OnceLock};

    const WS_POPUP: u32 = 0x8000_0000;
    const WS_EX_TOPMOST: u32 = 0x0000_0008;
    const WS_EX_TRANSPARENT: u32 = 0x0000_0020;
    const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    const WS_EX_LAYERED: u32 = 0x0008_0000;
    const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
    const LWA_ALPHA: u32 = 0x0000_0002;
    const WDA_EXCLUDEFROMCAPTURE: u32 = 0x0000_0011;
    const SW_SHOWNOACTIVATE: i32 = 4;
    const SM_XVIRTUALSCREEN: i32 = 76;
    const SM_YVIRTUALSCREEN: i32 = 77;
    const SM_CXVIRTUALSCREEN: i32 = 78;
    const SM_CYVIRTUALSCREEN: i32 = 79;
    const WM_DESTROY: u32 = 0x0002;
    const WM_PAINT: u32 = 0x000F;
    const WM_CLOSE: u32 = 0x0010;
    const WM_TIMER: u32 = 0x0113;
    const WM_HOTKEY: u32 = 0x0312;
    const WM_KEYDOWN: usize = 0x0100;
    const WM_SYSKEYDOWN: usize = 0x0104;
    const MOD_ALT: u32 = 0x0001;
    const MOD_CONTROL: u32 = 0x0002;
    const VK_P: u32 = 0x50;
    const VK_CONTROL: i32 = 0x11;
    const VK_MENU: i32 = 0x12;
    const WH_KEYBOARD_LL: i32 = 13;
    const WH_MOUSE_LL: i32 = 14;
    const LLKHF_INJECTED: u32 = 0x0000_0010;
    const LLMHF_INJECTED: u32 = 0x0000_0001;
    const BLACK_BRUSH: i32 = 4;
    const TRANSPARENT_BK: i32 = 1;
    const DT_CENTER: u32 = 0x0000_0001;
    const DT_VCENTER: u32 = 0x0000_0004;
    const DT_SINGLELINE: u32 = 0x0000_0020;
    const HOTKEY_ID: i32 = 0x524D;
    const TIMER_DRIFT_ID: usize = 0x524E;

    type Hwnd = *mut std::ffi::c_void;
    type Hinstance = *mut std::ffi::c_void;
    type Hdc = *mut std::ffi::c_void;
    type Hhook = *mut std::ffi::c_void;

    #[repr(C)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct PaintStruct {
        hdc: Hdc,
        f_erase: i32,
        rc_paint: Rect,
        f_restore: i32,
        f_inc_update: i32,
        rgb_reserved: [u8; 32],
    }

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: Hwnd,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt: Point,
        l_private: u32,
    }

    #[repr(C)]
    struct WndClassW {
        style: u32,
        lpfn_wnd_proc: Option<unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize>,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: Hinstance,
        h_icon: *mut std::ffi::c_void,
        h_cursor: *mut std::ffi::c_void,
        hbr_background: *mut std::ffi::c_void,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
    }

    #[repr(C)]
    struct KbdLlHookStruct {
        vk_code: u32,
        scan_code: u32,
        flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    #[repr(C)]
    struct MsLlHookStruct {
        pt: Point,
        mouse_data: u32,
        flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    #[link(name = "user32")]
    extern "system" {
        fn RegisterClassW(wc: *const WndClassW) -> u16;
        fn CreateWindowExW(
            ex_style: u32,
            class_name: *const u16,
            window_name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            parent: Hwnd,
            menu: *mut std::ffi::c_void,
            instance: Hinstance,
            param: *mut std::ffi::c_void,
        ) -> Hwnd;
        fn DefWindowProcW(hwnd: Hwnd, msg: u32, w_param: usize, l_param: isize) -> isize;
        fn DestroyWindow(hwnd: Hwnd) -> i32;
        fn PostMessageW(hwnd: Hwnd, msg: u32, w_param: usize, l_param: isize) -> i32;
        fn PostQuitMessage(exit_code: i32);
        fn GetMessageW(msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32) -> i32;
        fn TranslateMessage(msg: *const Msg) -> i32;
        fn DispatchMessageW(msg: *const Msg) -> isize;
        fn ShowWindow(hwnd: Hwnd, cmd_show: i32) -> i32;
        fn GetSystemMetrics(index: i32) -> i32;
        fn SetLayeredWindowAttributes(hwnd: Hwnd, cr_key: u32, b_alpha: u8, flags: u32) -> i32;
        fn SetWindowDisplayAffinity(hwnd: Hwnd, affinity: u32) -> i32;
        fn RegisterHotKey(hwnd: Hwnd, id: i32, modifiers: u32, vk: u32) -> i32;
        fn UnregisterHotKey(hwnd: Hwnd, id: i32) -> i32;
        fn SetTimer(hwnd: Hwnd, id: usize, elapse: u32, func: *const std::ffi::c_void) -> usize;
        fn KillTimer(hwnd: Hwnd, id: usize) -> i32;
        fn InvalidateRect(hwnd: Hwnd, rect: *const Rect, erase: i32) -> i32;
        fn BeginPaint(hwnd: Hwnd, ps: *mut PaintStruct) -> Hdc;
        fn EndPaint(hwnd: Hwnd, ps: *const PaintStruct) -> i32;
        fn GetClientRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
        fn DrawTextW(hdc: Hdc, text: *const u16, count: i32, rect: *mut Rect, format: u32) -> i32;
        fn FillRect(hdc: Hdc, rect: *const Rect, brush: *mut std::ffi::c_void) -> i32;
        fn SetWindowsHookExW(
            id_hook: i32,
            lpfn: unsafe extern "system" fn(i32, usize, isize) -> isize,
            hmod: Hinstance,
            thread_id: u32,
        ) -> Hhook;
        fn UnhookWindowsHookEx(hhk: Hhook) -> i32;
        fn CallNextHookEx(hhk: Hhook, code: i32, w_param: usize, l_param: isize) -> isize;
        fn GetAsyncKeyState(vkey: i32) -> i16;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn GetStockObject(i: i32) -> *mut std::ffi::c_void;
        fn SetBkMode(hdc: Hdc, mode: i32) -> i32;
        fn SetTextColor(hdc: Hdc, color: u32) -> u32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(module_name: *const u16) -> Hinstance;
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    fn curtain_hwnd_slot() -> &'static Mutex<Option<isize>> {
        static SLOT: OnceLock<Mutex<Option<isize>>> = OnceLock::new();
        SLOT.get_or_init(|| Mutex::new(None))
    }

    static DRIFT_STEP: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

    unsafe extern "system" fn ll_keyboard_proc(code: i32, w_param: usize, l_param: isize) -> isize {
        if code >= 0 && PRIVACY_ACTIVE.load(Ordering::Relaxed) {
            let kb = &*(l_param as *const KbdLlHookStruct);
            let is_injected = (kb.flags & LLKHF_INJECTED) != 0;
            if !is_injected {
                // Allow emergency exit shortcut Ctrl + Alt + P
                let ctrl = (GetAsyncKeyState(VK_CONTROL) as u16 & 0x8000) != 0;
                let alt = (GetAsyncKeyState(VK_MENU) as u16 & 0x8000) != 0;
                if (w_param == WM_KEYDOWN || w_param == WM_SYSKEYDOWN)
                    && kb.vk_code == VK_P
                    && ctrl
                    && alt
                {
                    log::info!("Local emergency shortcut Ctrl+Alt+P pressed: exiting privacy mode");
                    deactivate_privacy_curtain();
                    return 1;
                }
                // Block all other local physical keyboard input
                return 1;
            }
        }
        CallNextHookEx(std::ptr::null_mut(), code, w_param, l_param)
    }

    unsafe extern "system" fn ll_mouse_proc(code: i32, w_param: usize, l_param: isize) -> isize {
        if code >= 0 && PRIVACY_ACTIVE.load(Ordering::Relaxed) {
            let ms = &*(l_param as *const MsLlHookStruct);
            let is_injected = (ms.flags & LLMHF_INJECTED) != 0;
            if !is_injected {
                // Block local physical mouse input while letting remote injected mouse through
                return 1;
            }
        }
        CallNextHookEx(std::ptr::null_mut(), code, w_param, l_param)
    }

    unsafe extern "system" fn curtain_wnd_proc(
        hwnd: Hwnd,
        msg: u32,
        w_param: usize,
        l_param: isize,
    ) -> isize {
        match msg {
            WM_HOTKEY if w_param as i32 == HOTKEY_ID => {
                log::info!("WM_HOTKEY Ctrl+Alt+P received: exiting privacy mode");
                deactivate_privacy_curtain();
                0
            }
            WM_TIMER if w_param == TIMER_DRIFT_ID => {
                DRIFT_STEP.fetch_add(1, Ordering::Relaxed);
                InvalidateRect(hwnd, std::ptr::null(), 1);
                0
            }
            WM_PAINT => {
                let mut ps: PaintStruct = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rc = Rect {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                GetClientRect(hwnd, &mut rc);
                FillRect(hdc, &rc, GetStockObject(BLACK_BRUSH));

                // Subtle anti-burn-in drifting hint text (very low luminance grey)
                let step = DRIFT_STEP.load(Ordering::Relaxed);
                let dx = ((step % 7) - 3) * 28;
                let dy = (((step / 7) % 5) - 2) * 22;
                let mut text_rc = Rect {
                    left: rc.left + dx,
                    top: rc.top + dy,
                    right: rc.right + dx,
                    bottom: rc.bottom + dy,
                };
                SetBkMode(hdc, TRANSPARENT_BK);
                SetTextColor(hdc, 0x0048_4848);
                let hint = to_wide("正在远程防窥控制中 · 本地按 Ctrl + Alt + P 紧急退出防窥");
                DrawTextW(
                    hdc,
                    hint.as_ptr(),
                    (hint.len() - 1) as i32,
                    &mut text_rc,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
                EndPaint(hwnd, &ps);
                0
            }
            WM_CLOSE => {
                let _ = UnregisterHotKey(hwnd, HOTKEY_ID);
                let _ = KillTimer(hwnd, TIMER_DRIFT_ID);
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, w_param, l_param),
        }
    }

    pub fn activate_privacy_curtain(block_local_input: bool) -> bool {
        let Ok(mut slot) = curtain_hwnd_slot().lock() else {
            return false;
        };
        if slot.is_some() {
            PRIVACY_ACTIVE.store(true, Ordering::SeqCst);
            return true;
        }

        let (tx, rx) = std::sync::mpsc::channel::<Option<isize>>();
        std::thread::spawn(move || unsafe {
            let hinst = GetModuleHandleW(std::ptr::null());
            let class_name = to_wide("RemotoPrivacyCurtainWnd");
            let wc = WndClassW {
                style: 0,
                lpfn_wnd_proc: Some(curtain_wnd_proc),
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance: hinst,
                h_icon: std::ptr::null_mut(),
                h_cursor: std::ptr::null_mut(),
                hbr_background: GetStockObject(BLACK_BRUSH),
                lpsz_menu_name: std::ptr::null(),
                lpsz_class_name: class_name.as_ptr(),
            };
            RegisterClassW(&wc);

            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1920);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1080);

            let ex_style = WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_TRANSPARENT
                | WS_EX_NOACTIVATE
                | WS_EX_LAYERED;
            let hwnd = CreateWindowExW(
                ex_style,
                class_name.as_ptr(),
                std::ptr::null(),
                WS_POPUP,
                vx,
                vy,
                vw,
                vh,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinst,
                std::ptr::null_mut(),
            );
            if hwnd.is_null() {
                let _ = tx.send(None);
                return;
            }

            SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
            // Physical monitor sees solid black; DXGI Desktop Duplication captures clean desktop.
            SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            RegisterHotKey(hwnd, HOTKEY_ID, MOD_CONTROL | MOD_ALT, VK_P);
            SetTimer(hwnd, TIMER_DRIFT_ID, 25_000, std::ptr::null());

            let kb_hook = if block_local_input {
                SetWindowsHookExW(WH_KEYBOARD_LL, ll_keyboard_proc, hinst, 0)
            } else {
                std::ptr::null_mut()
            };
            let ms_hook = if block_local_input {
                SetWindowsHookExW(WH_MOUSE_LL, ll_mouse_proc, hinst, 0)
            } else {
                std::ptr::null_mut()
            };

            PRIVACY_ACTIVE.store(true, Ordering::SeqCst);
            let _ = tx.send(Some(hwnd as isize));

            let mut msg: Msg = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            if !kb_hook.is_null() {
                UnhookWindowsHookEx(kb_hook);
            }
            if !ms_hook.is_null() {
                UnhookWindowsHookEx(ms_hook);
            }
            PRIVACY_ACTIVE.store(false, Ordering::SeqCst);
            if let Ok(mut guard) = curtain_hwnd_slot().lock() {
                *guard = None;
            }
        });

        if let Ok(Some(raw)) = rx.recv_timeout(std::time::Duration::from_secs(2)) {
            *slot = Some(raw);
            return true;
        }
        false
    }

    pub fn deactivate_privacy_curtain() {
        PRIVACY_ACTIVE.store(false, Ordering::SeqCst);
        if let Ok(mut slot) = curtain_hwnd_slot().lock() {
            if let Some(raw) = slot.take() {
                unsafe {
                    PostMessageW(raw as Hwnd, WM_CLOSE, 0, 0);
                }
            }
        }
    }
}

pub fn activate_privacy_curtain(block_local_input: bool) -> bool {
    #[cfg(windows)]
    {
        win::activate_privacy_curtain(block_local_input)
    }
    #[cfg(not(windows))]
    {
        let _ = block_local_input;
        false
    }
}

pub fn deactivate_privacy_curtain() {
    #[cfg(windows)]
    {
        win::deactivate_privacy_curtain();
    }
}
