use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub index: u32,
    pub device_name: String,
    pub adapter_string: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub is_primary: bool,
    pub is_virtual_vdd: bool,
}

#[cfg(windows)]
pub mod win {
    use super::*;
    use anyhow::{Result, anyhow};
    use std::collections::BTreeSet;
    use std::path::Path;
    use std::sync::{Mutex, OnceLock};
    use windows::Win32::Devices::Display::{
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, GetDisplayConfigBufferSizes,
        QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig, SDC_ALLOW_CHANGES, SDC_APPLY,
        SDC_USE_SUPPLIED_DISPLAY_CONFIG, SetDisplayConfig,
    };
    use windows::Win32::Foundation::{ERROR_SUCCESS, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BLACK_BRUSH, CDS_TEST, CDS_UPDATEREGISTRY, ChangeDisplaySettingsExW, DEVMODEW,
        DISP_CHANGE_SUCCESSFUL, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_PRIMARY_DEVICE,
        DISPLAY_DEVICEW, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS,
        EnumDisplayDevicesW, EnumDisplaySettingsW, GetStockObject, HBRUSH,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW, RegOpenKeyExW,
        RegSetValueExW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetSystemMetrics, MSG, PostMessageW, PostQuitMessage, RegisterClassW, SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOWNOACTIVATE,
        SetWindowDisplayAffinity, ShowWindow, TranslateMessage, WDA_EXCLUDEFROMCAPTURE, WM_CLOSE,
        WM_DESTROY, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT, WS_POPUP,
    };
    use windows::core::PCWSTR;

    fn utf16_slice_to_string(slice: &[u16]) -> String {
        let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        String::from_utf16_lossy(&slice[..len])
    }

    pub fn list_displays() -> Vec<DisplayInfo> {
        let mut list = Vec::new();
        let mut dev_num = 0u32;
        let mut active_idx = 0u32;

        unsafe {
            loop {
                let mut dd = DISPLAY_DEVICEW {
                    cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
                    ..Default::default()
                };
                if !EnumDisplayDevicesW(PCWSTR::null(), dev_num, &mut dd, 0).as_bool() {
                    break;
                }
                dev_num += 1;

                if (dd.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP).0 == 0 {
                    continue;
                }

                let device_name = utf16_slice_to_string(&dd.DeviceName);
                let adapter_string = utf16_slice_to_string(&dd.DeviceString);
                let is_primary = (dd.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE).0 != 0;

                let mut dm = DEVMODEW {
                    dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                let (width, height, refresh_hz) = if EnumDisplaySettingsW(
                    PCWSTR(dd.DeviceName.as_ptr()),
                    ENUM_CURRENT_SETTINGS,
                    &mut dm,
                )
                .as_bool()
                {
                    (dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency)
                } else {
                    (1920, 1080, 60)
                };

                let lower = adapter_string.to_lowercase();
                let is_virtual_vdd = lower.contains("virtual")
                    || lower.contains("vdd")
                    || lower.contains("idd")
                    || lower.contains("parsec")
                    || lower.contains("gameviewer");

                list.push(DisplayInfo {
                    index: active_idx,
                    device_name,
                    adapter_string,
                    width,
                    height,
                    refresh_hz,
                    is_primary,
                    is_virtual_vdd,
                });
                active_idx += 1;
            }
        }
        list
    }

    /// Enumerates real supported `(width, height, refresh_hz)` modes reported by the display driver,
    /// sorted descending by pixel area and refresh rate.
    pub fn list_supported_modes(device_name: &str) -> Vec<(u32, u32, u32)> {
        let wide: Vec<u16> = device_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut set: BTreeSet<(u32, u32, u32)> = BTreeSet::new();
        let mut idx = 0u32;
        unsafe {
            loop {
                let mut dm = DEVMODEW {
                    dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                if !EnumDisplaySettingsW(
                    PCWSTR(wide.as_ptr()),
                    windows::Win32::Graphics::Gdi::ENUM_DISPLAY_SETTINGS_MODE(idx),
                    &mut dm,
                )
                .as_bool()
                {
                    break;
                }
                idx += 1;
                if dm.dmBitsPerPel >= 32 && dm.dmPelsWidth >= 1280 && dm.dmDisplayFrequency >= 59 {
                    set.insert((dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency));
                }
            }
        }
        let mut modes: Vec<(u32, u32, u32)> = set.into_iter().collect();
        modes.sort_by(|a, b| (b.0 * b.1).cmp(&(a.0 * a.1)).then_with(|| b.2.cmp(&a.2)));
        modes
    }

    /// Switches a display to a validated supported resolution & refresh rate (tests via `CDS_TEST` first).
    pub fn set_display_mode(
        device_name: &str,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<()> {
        let wide: Vec<u16> = device_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        unsafe {
            let mut dm = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            if !EnumDisplaySettingsW(PCWSTR(wide.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm)
                .as_bool()
            {
                return Err(anyhow!("Failed to query display settings for {device_name}"));
            }
            dm.dmPelsWidth = width;
            dm.dmPelsHeight = height;
            dm.dmDisplayFrequency = refresh_hz;
            dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;

            let test_res = ChangeDisplaySettingsExW(
                PCWSTR(wide.as_ptr()),
                Some(&dm),
                None,
                CDS_TEST,
                None,
            );
            if test_res != DISP_CHANGE_SUCCESSFUL {
                return Err(anyhow!(
                    "显示器不支持 {width}x{height}@{refresh_hz}Hz (CDS_TEST={})",
                    test_res.0
                ));
            }

            let res = ChangeDisplaySettingsExW(
                PCWSTR(wide.as_ptr()),
                Some(&dm),
                None,
                CDS_UPDATEREGISTRY,
                None,
            );
            if res != DISP_CHANGE_SUCCESSFUL {
                return Err(anyhow!(
                    "ChangeDisplaySettingsExW({width}x{height}@{refresh_hz}Hz) returned code {}",
                    res.0
                ));
            }
        }
        Ok(())
    }

    // ---- True WDA_EXCLUDEFROMCAPTURE Privacy Curtain Window ----

    fn privacy_hwnd_slot() -> &'static Mutex<Option<isize>> {
        static SLOT: OnceLock<Mutex<Option<isize>>> = OnceLock::new();
        SLOT.get_or_init(|| Mutex::new(None))
    }

    unsafe extern "system" fn privacy_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_CLOSE => unsafe {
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

    /// True privacy screen: displays a fullscreen topmost click-through black curtain on all
    /// physical host monitors with `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` so:
    /// 1) Physical monitors stay pitch black even while remote mouse/keyboard events are injected;
    /// 2) DXGI Desktop Duplication automatically excludes the black curtain, streaming the live desktop!
    pub fn set_monitor_privacy_blank(blank: bool) {
        let Ok(mut slot) = privacy_hwnd_slot().lock() else {
            return;
        };

        if !blank {
            if let Some(raw_hwnd) = slot.take() {
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(raw_hwnd as *mut std::ffi::c_void)),
                        WM_CLOSE,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
            return;
        }

        if slot.is_some() {
            return;
        }

        let (tx, rx) = std::sync::mpsc::channel::<Option<isize>>();
        std::thread::spawn(move || unsafe {
            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            let class_name: Vec<u16> = "RemotoPrivacyCurtainWnd\0".encode_utf16().collect();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(privacy_wnd_proc),
                hInstance: hinstance.into(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1920);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1080);

            let ex_style = WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_TRANSPARENT
                | WS_EX_NOACTIVATE
                | WS_EX_LAYERED;
            let Ok(hwnd) = CreateWindowExW(
                ex_style,
                PCWSTR(class_name.as_ptr()),
                PCWSTR::null(),
                WS_POPUP,
                vx,
                vy,
                vw,
                vh,
                None,
                None,
                Some(hinstance.into()),
                None,
            ) else {
                let _ = tx.send(None);
                return;
            };

            // Fully opaque black for physical viewers, 100% invisible to DXGI Desktop Duplication!
            let _ = windows::Win32::UI::WindowsAndMessaging::SetLayeredWindowAttributes(
                hwnd,
                windows::Win32::Foundation::COLORREF(0),
                255,
                windows::Win32::UI::WindowsAndMessaging::LWA_ALPHA,
            );
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

            let _ = tx.send(Some(hwnd.0 as isize));

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });

        if let Ok(Some(raw_hwnd)) = rx.recv_timeout(std::time::Duration::from_secs(2)) {
            *slot = Some(raw_hwnd);
        }
    }

    /// Registers or removes RemotoControl.exe in HKCU Run for automatic startup.
    pub fn set_autostart_enabled(exe_path: &Path, enabled: bool) -> Result<()> {
        let subkey: Vec<u16> = r"Software\Microsoft\Windows\CurrentVersion\Run"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let val_name: Vec<u16> = "RemotoControl"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        unsafe {
            let mut hkey = Default::default();
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                Some(0),
                KEY_SET_VALUE,
                &mut hkey,
            )
            .ok()?;

            let res = if enabled {
                let cmd = format!("\"{}\" --minimized", exe_path.display());
                let cmd_u16: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
                let bytes = std::slice::from_raw_parts(
                    cmd_u16.as_ptr() as *const u8,
                    cmd_u16.len() * 2,
                );
                RegSetValueExW(hkey, PCWSTR(val_name.as_ptr()), Some(0), REG_SZ, Some(bytes)).ok()
            } else {
                let _ = RegDeleteValueW(hkey, PCWSTR(val_name.as_ptr()));
                Ok(())
            };
            let _ = RegCloseKey(hkey);
            res?;
        }
        Ok(())
    }

    /// RAII guard for UU-style "超级屏": snapshots the host's exact multi-monitor display
    /// topology via `QueryDisplayConfig`, collapses to a single primary display so all windows
    /// gather onto 1 screen, and automatically restores the exact original multi-monitor layout on Drop!
    pub struct DisplayTopologyGuard {
        saved_paths: Vec<DISPLAYCONFIG_PATH_INFO>,
        saved_modes: Vec<DISPLAYCONFIG_MODE_INFO>,
        restored: bool,
    }

    impl DisplayTopologyGuard {
        pub fn collapse_to_single_display() -> Result<Option<Self>> {
            unsafe {
                let mut path_count = 0u32;
                let mut mode_count = 0u32;
                let err = GetDisplayConfigBufferSizes(
                    QDC_ONLY_ACTIVE_PATHS,
                    &mut path_count,
                    &mut mode_count,
                );
                if err != ERROR_SUCCESS {
                    return Err(anyhow!("GetDisplayConfigBufferSizes failed: {:?}", err));
                }
                if path_count <= 1 {
                    return Ok(None);
                }

                let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
                let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
                let err = QueryDisplayConfig(
                    QDC_ONLY_ACTIVE_PATHS,
                    &mut path_count,
                    paths.as_mut_ptr(),
                    &mut mode_count,
                    modes.as_mut_ptr(),
                    None,
                );
                if err != ERROR_SUCCESS {
                    return Err(anyhow!("QueryDisplayConfig failed: {:?}", err));
                }
                paths.truncate(path_count as usize);
                modes.truncate(mode_count as usize);

                if paths.len() <= 1 {
                    return Ok(None);
                }

                let primary_idx = paths
                    .iter()
                    .position(|p| {
                        let m_idx = p.sourceInfo.Anonymous.modeInfoIdx as usize;
                        modes.get(m_idx).is_some_and(|m| {
                            m.Anonymous.sourceMode.position.x == 0
                                && m.Anonymous.sourceMode.position.y == 0
                        })
                    })
                    .unwrap_or(0);

                let single_path = vec![paths[primary_idx]];
                let res = SetDisplayConfig(
                    Some(&single_path),
                    Some(&modes),
                    SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
                );
                if res != ERROR_SUCCESS.0 as i32 {
                    return Err(anyhow!(
                        "SetDisplayConfig(single) returned Windows error {res}"
                    ));
                }

                Ok(Some(Self {
                    saved_paths: paths,
                    saved_modes: modes,
                    restored: false,
                }))
            }
        }

        pub fn restore(&mut self) {
            if self.restored {
                return;
            }
            self.restored = true;
            unsafe {
                let _ = SetDisplayConfig(
                    Some(&self.saved_paths),
                    Some(&self.saved_modes),
                    SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
                );
            }
        }
    }

    impl Drop for DisplayTopologyGuard {
        fn drop(&mut self) {
            self.restore();
        }
    }
}

#[cfg(windows)]
pub use win::{
    DisplayTopologyGuard, list_displays, list_supported_modes, set_autostart_enabled,
    set_display_mode, set_monitor_privacy_blank,
};
