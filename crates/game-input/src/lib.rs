use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseBtn {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct GamepadState {
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub thumb_lx: i16,
    pub thumb_ly: i16,
    pub thumb_rx: i16,
    pub thumb_ry: i16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum InputEvent {
    /// Absolute normalized coordinates [0.0, 1.0] for office & desktop use
    MouseMoveAbs { x_norm: f32, y_norm: f32 },
    /// High-polling relative delta for FPS / 3D camera games
    MouseMoveRel { dx: i32, dy: i32 },
    MouseButton { button: MouseBtn, pressed: bool },
    MouseWheel { delta_x: i32, delta_y: i32 },
    /// Virtual key + hardware scancode (scancode used when non-zero for DirectInput games)
    Key { vk: u16, scan: u16, pressed: bool },
    /// Xbox 360 / XInput gamepad state packet
    Gamepad(GamepadState),
}

/// Returns true if a Windows virtual-key code requires `KEYEVENTF_EXTENDEDKEY`
/// (e.g. arrow keys, Insert/Delete/Home/End/PageUp/PageDown, right Ctrl/Alt, Win keys).
/// Without `KEYEVENTF_EXTENDEDKEY`, Windows interprets arrow scancodes as numpad 2/4/6/8!
pub fn is_extended_vk(vk: u16) -> bool {
    matches!(
        vk,
        0x21..=0x28 // PGUP, PGDN, END, HOME, LEFT, UP, RIGHT, DOWN
            | 0x2C  // SNAPSHOT (PrintScreen)
            | 0x2D  // INSERT
            | 0x2E  // DELETE
            | 0x5B  // LWIN
            | 0x5C  // RWIN
            | 0x5D  // APPS (Context Menu)
            | 0x6F  // DIVIDE (Numpad /)
            | 0x90  // NUMLOCK
            | 0xA3  // RCONTROL
            | 0xA5  // RMENU (Right Alt)
    )
}

#[cfg(windows)]
pub mod win {
    use super::*;
    use anyhow::{Result, anyhow};
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MAPVK_VK_TO_VSC_EX, MOUSE_EVENT_FLAGS,
        MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
        MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
        MOUSEEVENTF_XUP, MOUSEINPUT, MapVirtualKeyW, SendInput, VIRTUAL_KEY,
    };
    use windows::Win32::UI::Input::XboxController::{XINPUT_STATE, XInputGetState};
    use windows::Win32::UI::WindowsAndMessaging::SetCursorPos;

    const CF_UNICODETEXT: u32 = 13;

    #[derive(Default)]
    struct ActiveInputs {
        keys: HashSet<(u16, u16)>,
        buttons: HashSet<MouseBtn>,
    }

    fn active_inputs() -> &'static Mutex<ActiveInputs> {
        static STATE: OnceLock<Mutex<ActiveInputs>> = OnceLock::new();
        STATE.get_or_init(|| Mutex::new(ActiveInputs::default()))
    }

    struct VigemState {
        target: Option<vigem_client::Xbox360Wired<vigem_client::Client>>,
        attempted: bool,
    }

    // SAFETY: VigemState is only accessed while holding the global Mutex.
    unsafe impl Send for VigemState {}

    fn vigem_state() -> &'static Mutex<VigemState> {
        static VIGEM: OnceLock<Mutex<VigemState>> = OnceLock::new();
        VIGEM.get_or_init(|| {
            Mutex::new(VigemState {
                target: None,
                attempted: false,
            })
        })
    }

    /// Injects Xbox 360 gamepad state via the real ViGEmBus kernel driver.
    fn inject_vigem_gamepad(gp: &GamepadState) {
        let Ok(mut guard) = vigem_state().lock() else {
            return;
        };
        if guard.target.is_none() && !guard.attempted {
            guard.attempted = true;
            if let Ok(client) = vigem_client::Client::connect() {
                let mut target =
                    vigem_client::Xbox360Wired::new(client, vigem_client::TargetId::XBOX360_WIRED);
                if target.plugin().is_ok() {
                    let _ = target.wait_ready();
                    guard.target = Some(target);
                }
            }
        }
        if let Some(target) = guard.target.as_mut() {
            let report = vigem_client::XGamepad {
                buttons: vigem_client::XButtons(gp.buttons),
                left_trigger: gp.left_trigger,
                right_trigger: gp.right_trigger,
                thumb_lx: gp.thumb_lx,
                thumb_ly: gp.thumb_ly,
                thumb_rx: gp.thumb_rx,
                thumb_ry: gp.thumb_ry,
            };
            let _ = target.update(&report);
        }
    }

    /// Releases every currently held key, mouse button, and virtual gamepad on the host
    /// (called on session disconnect so no key or trigger can ever stay stuck).
    pub fn release_all_inputs() {
        let (keys, buttons) = if let Ok(mut guard) = active_inputs().lock() {
            let k: Vec<(u16, u16)> = guard.keys.drain().collect();
            let b: Vec<MouseBtn> = guard.buttons.drain().collect();
            (k, b)
        } else {
            (Vec::new(), Vec::new())
        };

        for (vk, scan) in keys {
            let _ = inject_input(&InputEvent::Key {
                vk,
                scan,
                pressed: false,
            });
        }
        for button in buttons {
            let _ = inject_input(&InputEvent::MouseButton {
                button,
                pressed: false,
            });
        }
        if let Ok(mut guard) = vigem_state().lock() {
            if let Some(mut target) = guard.target.take() {
                let _ = target.update(&vigem_client::XGamepad::default());
                let _ = target.unplug();
            }
            guard.attempted = false;
        }
    }

    /// Injects mouse/keyboard events into Windows, mapping normalized [0.0, 1.0] coordinates
    /// directly to exact physical pixels `(mon_x + x_norm * mon_w, mon_y + y_norm * mon_h)` via
    /// `SetCursorPos` so high-DPI scaling and multi-monitor layouts never cause cursor overshoot.
    pub fn inject_input_for_monitor(
        ev: &InputEvent,
        mon_x: i32,
        mon_y: i32,
        mon_w: u32,
        mon_h: u32,
    ) -> Result<()> {
        match ev {
            InputEvent::MouseMoveAbs { x_norm, y_norm } => {
                let px_x = mon_x
                    + (x_norm.clamp(0.0, 1.0) * (mon_w.saturating_sub(1) as f32)).round() as i32;
                let px_y = mon_y
                    + (y_norm.clamp(0.0, 1.0) * (mon_h.saturating_sub(1) as f32)).round() as i32;
                unsafe {
                    let _ = SetCursorPos(px_x, px_y);
                }
                Ok(())
            }
            other => inject_input(other),
        }
    }

    /// Injects mouse/keyboard/gamepad events into Windows via `SendInput` & ViGEmBus.
    pub fn inject_input(ev: &InputEvent) -> Result<()> {
        match ev {
            InputEvent::MouseMoveAbs { x_norm, y_norm } => {
                let x = (x_norm.clamp(0.0, 1.0) * 65535.0) as i32;
                let y = (y_norm.clamp(0.0, 1.0) * 65535.0) as i32;
                send_mouse(
                    x,
                    y,
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                );
            }
            InputEvent::MouseMoveRel { dx, dy } => {
                send_mouse(*dx, *dy, 0, MOUSEEVENTF_MOVE);
            }
            InputEvent::MouseButton { button, pressed } => {
                if let Ok(mut guard) = active_inputs().lock() {
                    if *pressed {
                        guard.buttons.insert(*button);
                    } else {
                        guard.buttons.remove(button);
                    }
                }
                let (flags, data) = match (button, pressed) {
                    (MouseBtn::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                    (MouseBtn::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
                    (MouseBtn::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                    (MouseBtn::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
                    (MouseBtn::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                    (MouseBtn::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                    (MouseBtn::X1, true) => (MOUSEEVENTF_XDOWN, 1),
                    (MouseBtn::X1, false) => (MOUSEEVENTF_XUP, 1),
                    (MouseBtn::X2, true) => (MOUSEEVENTF_XDOWN, 2),
                    (MouseBtn::X2, false) => (MOUSEEVENTF_XUP, 2),
                };
                send_mouse(0, 0, data, flags);
            }
            InputEvent::MouseWheel { delta_x, delta_y } => {
                if *delta_y != 0 {
                    send_mouse(0, 0, *delta_y as u32, MOUSEEVENTF_WHEEL);
                }
                if *delta_x != 0 {
                    send_mouse(0, 0, *delta_x as u32, MOUSEEVENTF_HWHEEL);
                }
            }
            InputEvent::Key { vk, scan, pressed } => {
                if let Ok(mut guard) = active_inputs().lock() {
                    if *pressed {
                        guard.keys.insert((*vk, *scan));
                    } else {
                        guard.keys.remove(&(*vk, *scan));
                    }
                }
                let vsc_ex = if *scan != 0 {
                    *scan as u32
                } else {
                    unsafe { MapVirtualKeyW(*vk as u32, MAPVK_VK_TO_VSC_EX) }
                };
                let is_ext = (vsc_ex & 0xFF00) == 0xE000
                    || (vsc_ex & 0xFF00) == 0xE100
                    || is_extended_vk(*vk);
                let sc = (vsc_ex & 0xFF) as u16;

                let mut flags = if sc != 0 {
                    KEYEVENTF_SCANCODE
                } else {
                    Default::default()
                };
                if is_ext {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                if !*pressed {
                    flags |= KEYEVENTF_KEYUP;
                }
                let input = INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: if sc != 0 {
                                VIRTUAL_KEY(0)
                            } else {
                                VIRTUAL_KEY(*vk)
                            },
                            wScan: sc,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                };
                unsafe {
                    SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
                }
            }
            InputEvent::Gamepad(gp) => {
                inject_vigem_gamepad(gp);
            }
        }
        Ok(())
    }

    fn send_mouse(dx: i32, dy: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: mouse_data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        unsafe {
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    }

    /// Polls local XInput controller (slot 0..3) on the client PC for gamepad passthrough.
    pub fn poll_xinput_gamepad(slot: u32) -> Option<GamepadState> {
        let mut state = XINPUT_STATE::default();
        let res = unsafe { XInputGetState(slot, &mut state) };
        if res == 0 {
            let g = state.Gamepad;
            Some(GamepadState {
                buttons: g.wButtons.0,
                left_trigger: g.bLeftTrigger,
                right_trigger: g.bRightTrigger,
                thumb_lx: g.sThumbLX,
                thumb_ly: g.sThumbLY,
                thumb_rx: g.sThumbRX,
                thumb_ry: g.sThumbRY,
            })
        } else {
            None
        }
    }

    /// Checks whether ViGEmBus kernel driver is present on the host Windows machine.
    pub fn is_vigembus_installed() -> bool {
        std::path::Path::new(r"C:\Windows\System32\drivers\ViGEmBus.sys").exists()
    }

    /// RAII guard guaranteeing `CloseClipboard()` is ALWAYS called on every exit/error path,
    /// preventing system-wide Windows clipboard lockups.
    struct ClipboardGuard;

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    /// Reads UTF-16 text from the Windows clipboard.
    pub fn get_clipboard_text() -> Option<String> {
        unsafe {
            if OpenClipboard(None).is_err() {
                return None;
            }
            let _guard = ClipboardGuard;
            let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
            let ptr = GlobalLock(HGLOBAL(handle.0)) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while *ptr.add(len) != 0 && len < 1_000_000 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let s = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(HGLOBAL(handle.0));
            Some(s)
        }
    }

    /// Writes UTF-16 text to the Windows clipboard with leak-free RAII cleanup.
    pub fn set_clipboard_text(text: &str) -> Result<()> {
        let mut utf16: Vec<u16> = text.encode_utf16().collect();
        utf16.push(0);
        let byte_len = utf16.len() * 2;
        unsafe {
            OpenClipboard(None).map_err(|e| anyhow!("OpenClipboard failed: {e}"))?;
            let _guard = ClipboardGuard;
            let _ = EmptyClipboard();
            let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len)?;
            let ptr = GlobalLock(hmem) as *mut u16;
            if ptr.is_null() {
                let _ = GlobalFree(Some(hmem));
                return Err(anyhow!("GlobalLock failed"));
            }
            std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr, utf16.len());
            let _ = GlobalUnlock(hmem);
            if let Err(e) = SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0))) {
                // Only free hmem if SetClipboardData failed (on success, OS owns hmem).
                let _ = GlobalFree(Some(hmem));
                return Err(anyhow!("SetClipboardData failed: {e}"));
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
pub use win::{
    get_clipboard_text, inject_input, inject_input_for_monitor, is_vigembus_installed,
    poll_xinput_gamepad, release_all_inputs, set_clipboard_text,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_vk_marks_arrows_and_nav_keys() {
        assert!(is_extended_vk(0x25)); // Left
        assert!(is_extended_vk(0x26)); // Up
        assert!(is_extended_vk(0x27)); // Right
        assert!(is_extended_vk(0x28)); // Down
        assert!(is_extended_vk(0x2E)); // Delete
        assert!(is_extended_vk(0xA3)); // RControl
        assert!(is_extended_vk(0xA5)); // RAlt
        assert!(!is_extended_vk(b'A' as u16));
        assert!(!is_extended_vk(0x10)); // Shift
    }
}
