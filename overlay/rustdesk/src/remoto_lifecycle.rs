//! RemotoControl process lifecycle, zero-residue shutdown, system tray guardian, and 0-UAC service start/stop.

#[cfg(windows)]
mod win {
    use hbb_common::log;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    const SC_MANAGER_CONNECT: u32 = 0x0001;
    const SERVICE_QUERY_STATUS: u32 = 0x0004;
    const SERVICE_START: u32 = 0x0010;
    const SERVICE_STOP: u32 = 0x0020;
    const SERVICE_CONTROL_STOP: u32 = 0x0000_0001;
    const SERVICE_STOPPED: u32 = 0x0000_0001;
    const SERVICE_RUNNING: u32 = 0x0000_0004;
    const SERVICE_START_PENDING: u32 = 0x0000_0002;
    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const SW_SHOW: i32 = 5;
    const SW_RESTORE: i32 = 9;

    #[repr(C)]
    #[derive(Default)]
    struct ServiceStatus {
        service_type: u32,
        current_state: u32,
        controls_accepted: u32,
        win32_exit_code: u32,
        service_specific_exit_code: u32,
        check_point: u32,
        wait_hint: u32,
    }

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenSCManagerW(
            machine_name: *const u16,
            database_name: *const u16,
            desired_access: u32,
        ) -> *mut std::ffi::c_void;
        fn OpenServiceW(
            sc_manager: *mut std::ffi::c_void,
            service_name: *const u16,
            desired_access: u32,
        ) -> *mut std::ffi::c_void;
        fn StartServiceW(
            service: *mut std::ffi::c_void,
            num_service_args: u32,
            service_arg_vectors: *const *const u16,
        ) -> i32;
        fn ControlService(
            service: *mut std::ffi::c_void,
            control: u32,
            service_status: *mut ServiceStatus,
        ) -> i32;
        fn QueryServiceStatus(
            service: *mut std::ffi::c_void,
            service_status: *mut ServiceStatus,
        ) -> i32;
        fn CloseServiceHandle(sc_object: *mut std::ffi::c_void) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> *mut std::ffi::c_void;
        fn Process32FirstW(snapshot: *mut std::ffi::c_void, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snapshot: *mut std::ffi::c_void, entry: *mut ProcessEntry32W) -> i32;
        fn OpenProcess(
            desired_access: u32,
            inherit_handle: i32,
            process_id: u32,
        ) -> *mut std::ffi::c_void;
        fn QueryFullProcessImageNameW(
            h_process: *mut std::ffi::c_void,
            dw_flags: u32,
            lp_exe_name: *mut u16,
            lpdw_size: *mut u32,
        ) -> i32;
        fn TerminateProcess(process: *mut std::ffi::c_void, exit_code: u32) -> i32;
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn WaitForSingleObject(handle: *mut std::ffi::c_void, milliseconds: u32) -> u32;
        fn OpenMutexW(
            desired_access: u32,
            inherit_handle: i32,
            name: *const u16,
        ) -> *mut std::ffi::c_void;
        fn GetLastError() -> u32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        fn GetCurrentProcessId() -> u32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn FindWindowW(class_name: *const u16, window_name: *const u16) -> *mut std::ffi::c_void;
        fn ShowWindow(hwnd: *mut std::ffi::c_void, cmd_show: i32) -> i32;
        fn IsIconic(hwnd: *mut std::ffi::c_void) -> i32;
        fn SetForegroundWindow(hwnd: *mut std::ffi::c_void) -> i32;
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    fn utf16_z_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    fn normalize_win_dir(dir: &std::path::Path) -> String {
        let raw = dir.to_string_lossy();
        let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{}", rest)
        } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
            rest.to_string()
        } else {
            raw.into_owned()
        };
        let mut norm = stripped.replace('/', "\\").to_ascii_lowercase();
        while norm.len() > 3 && norm.ends_with('\\') {
            norm.pop();
        }
        norm
    }

    /// Checks via the per-session named mutex `Local\<AppName>_tray` (0.01ms) whether
    /// the tray companion process is alive, and spawns `--tray` immediately if not.
    pub fn ensure_tray_running() -> bool {
        if hbb_common::config::Config::get_option("hide-tray") == "Y" {
            return false;
        }
        let mutex_name = to_wide(&format!("Local\\{}_tray", crate::get_app_name()));
        unsafe {
            let h = OpenMutexW(SYNCHRONIZE, 0, mutex_name.as_ptr());
            if !h.is_null() {
                CloseHandle(h);
                return true;
            }
            if GetLastError() == ERROR_ACCESS_DENIED {
                // Already held by an elevated tray instance in this session.
                return true;
            }
        }
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        match std::process::Command::new(&exe)
            .arg("--tray")
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
        {
            Ok(_) => {
                log::info!("Spawned RemotoControl --tray companion process");
                true
            }
            Err(e) => {
                log::warn!("Failed to spawn --tray companion process: {e}");
                false
            }
        }
    }

    /// Restores the hidden/minimized Flutter main window in-place via Win32 (0.05ms),
    /// or launches a fresh main UI process if none exists.
    pub fn restore_or_open_main_window() {
        let class_w = to_wide("FLUTTER_RUNNER_WIN32_WINDOW");
        let title_w = to_wide(&crate::get_app_name());
        unsafe {
            let hwnd = FindWindowW(class_w.as_ptr(), title_w.as_ptr());
            if !hwnd.is_null() {
                let cmd = if IsIconic(hwnd) != 0 {
                    SW_RESTORE
                } else {
                    SW_SHOW
                };
                ShowWindow(hwnd, cmd);
                SetForegroundWindow(hwnd);
                return;
            }
        }
        let _ = crate::run_me::<&str>(vec![]);
    }

    /// Starts the installed Windows service with 0 UAC (relies on Interactive User DACL
    /// granted during installation) if it is currently stopped and remote assist is enabled,
    /// AND always ensures the system tray icon process (`--tray`) is running.
    pub fn ensure_service_running_if_enabled() -> bool {
        crate::remoto_input::install_cursor_safety_hooks();
        let _ = ensure_tray_running();
        if hbb_common::config::Config::get_option("stop-service") == "Y" {
            return false;
        }
        let svc_name = to_wide(&crate::get_app_name());
        unsafe {
            let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
            if scm.is_null() {
                return false;
            }
            let svc = OpenServiceW(scm, svc_name.as_ptr(), SERVICE_QUERY_STATUS | SERVICE_START);
            if svc.is_null() {
                CloseServiceHandle(scm);
                return false;
            }
            let mut st = ServiceStatus::default();
            let mut ok = false;
            if QueryServiceStatus(svc, &mut st) != 0 {
                if st.current_state == SERVICE_RUNNING || st.current_state == SERVICE_START_PENDING {
                    ok = true;
                } else if st.current_state == SERVICE_STOPPED {
                    if StartServiceW(svc, 0, std::ptr::null()) != 0 {
                        log::info!("RemotoControl service auto-started (0 UAC)");
                        ok = true;
                    } else {
                        log::warn!("StartServiceW failed (err={})", GetLastError());
                    }
                }
            }
            CloseServiceHandle(svc);
            CloseServiceHandle(scm);
            ok
        }
    }

    /// Sends STOP to the Windows service and polls until SERVICE_STOPPED (up to `timeout`).
    pub fn stop_service_sync(timeout: Duration) -> bool {
        let svc_name = to_wide(&crate::get_app_name());
        unsafe {
            let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
            if scm.is_null() {
                return false;
            }
            let svc = OpenServiceW(scm, svc_name.as_ptr(), SERVICE_QUERY_STATUS | SERVICE_STOP);
            if svc.is_null() {
                CloseServiceHandle(scm);
                return false;
            }
            let mut st = ServiceStatus::default();
            let mut stopped = false;
            if QueryServiceStatus(svc, &mut st) != 0 {
                if st.current_state == SERVICE_STOPPED {
                    stopped = true;
                } else {
                    let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut st);
                    let start = Instant::now();
                    while start.elapsed() < timeout {
                        std::thread::sleep(Duration::from_millis(80));
                        if QueryServiceStatus(svc, &mut st) == 0
                            || st.current_state == SERVICE_STOPPED
                        {
                            stopped = true;
                            break;
                        }
                    }
                }
            }
            CloseServiceHandle(svc);
            CloseServiceHandle(scm);
            stopped
        }
    }

    /// Waits up to `grace_ms` for a process handle to exit, force-terminates it if still alive,
    /// and closes the handle. Used by `--service` (as SYSTEM) to guarantee `--server` never lingers.
    pub fn wait_and_terminate_handle(handle: *mut std::ffi::c_void, grace_ms: u32) {
        if handle.is_null() {
            return;
        }
        const WAIT_OBJECT_0: u32 = 0;
        unsafe {
            if WaitForSingleObject(handle, grace_ms) != WAIT_OBJECT_0 {
                let _ = TerminateProcess(handle, 0);
                let _ = WaitForSingleObject(handle, 500);
            }
            CloseHandle(handle);
        }
    }

    /// Terminates any lingering SYSTEM-level privacy broker processes (called by `--service`
    /// while it still holds SYSTEM privileges during shutdown).
    pub fn terminate_system_brokers() {
        let my_pid = unsafe { GetCurrentProcessId() };
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap.is_null() || snap as isize == -1 {
                return;
            }
            let mut entry = ProcessEntry32W {
                dw_size: std::mem::size_of::<ProcessEntry32W>() as u32,
                cnt_usage: 0,
                th32_process_id: 0,
                th32_default_heap_id: 0,
                th32_module_id: 0,
                cnt_threads: 0,
                th32_parent_process_id: 0,
                pc_pri_class_base: 0,
                dw_flags: 0,
                sz_exe_file: [0u16; 260],
            };
            let mut handles = Vec::new();
            if Process32FirstW(snap, &mut entry) != 0 {
                loop {
                    let pid = entry.th32_process_id;
                    if pid != 0 && pid != my_pid {
                        let exe_name = utf16_z_to_string(&entry.sz_exe_file).to_ascii_lowercase();
                        if exe_name == "runtimebroker_remoto.exe"
                            || exe_name == "runtimebroker_rustdesk.exe"
                        {
                            let h = OpenProcess(PROCESS_TERMINATE | SYNCHRONIZE, 0, pid);
                            if !h.is_null() {
                                let _ = TerminateProcess(h, 0);
                                handles.push(h);
                            }
                        }
                    }
                    if Process32NextW(snap, &mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
            for h in handles {
                let _ = WaitForSingleObject(h, 300);
                CloseHandle(h);
            }
        }
    }

    /// Terminates all sibling RemotoControl processes (main UI, tray, server, cm, multi_window,
    /// RuntimeBroker_remoto.exe) running from the same installation directory, excluding self
    /// and any active `updater_agent*.exe`.
    pub fn terminate_sibling_processes() {
        let my_pid = unsafe { GetCurrentProcessId() };
        let Ok(my_exe) = std::env::current_exe() else {
            return;
        };
        let Some(my_dir_norm) = my_exe.parent().map(normalize_win_dir) else {
            return;
        };
        let my_exe_name: Option<String> = my_exe
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase());

        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap.is_null() || snap as isize == -1 {
                return;
            }
            let mut entry = ProcessEntry32W {
                dw_size: std::mem::size_of::<ProcessEntry32W>() as u32,
                cnt_usage: 0,
                th32_process_id: 0,
                th32_default_heap_id: 0,
                th32_module_id: 0,
                cnt_threads: 0,
                th32_parent_process_id: 0,
                pc_pri_class_base: 0,
                dw_flags: 0,
                sz_exe_file: [0u16; 260],
            };
            let mut handles = Vec::new();
            if Process32FirstW(snap, &mut entry) != 0 {
                loop {
                    let pid = entry.th32_process_id;
                    if pid != 0 && pid != my_pid {
                        let exe_name = utf16_z_to_string(&entry.sz_exe_file).to_ascii_lowercase();
                        let name_match = exe_name == "remotocontrol.exe"
                            || exe_name == "runtimebroker_remoto.exe"
                            || exe_name == "runtimebroker_rustdesk.exe"
                            || my_exe_name.as_deref() == Some(exe_name.as_str());
                        if name_match && !exe_name.starts_with("updater_agent") {
                            let h = OpenProcess(
                                PROCESS_TERMINATE
                                    | PROCESS_QUERY_LIMITED_INFORMATION
                                    | SYNCHRONIZE,
                                0,
                                pid,
                            );
                            if !h.is_null() {
                                let mut path_buf = [0u16; 1024];
                                let mut path_len = path_buf.len() as u32;
                                let same_dir = if QueryFullProcessImageNameW(
                                    h,
                                    0,
                                    path_buf.as_mut_ptr(),
                                    &mut path_len,
                                ) != 0
                                {
                                    let full = PathBuf::from(String::from_utf16_lossy(
                                        &path_buf[..path_len as usize],
                                    ));
                                    full.parent()
                                        .map(normalize_win_dir)
                                        .as_deref()
                                        == Some(my_dir_norm.as_str())
                                } else {
                                    false
                                };
                                if same_dir {
                                    let _ = TerminateProcess(h, 0);
                                    handles.push(h);
                                } else {
                                    CloseHandle(h);
                                }
                            }
                        }
                    }
                    if Process32NextW(snap, &mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
            for h in handles {
                let _ = WaitForSingleObject(h, 400);
                CloseHandle(h);
            }
        }
    }

    /// Immediate OS-level self-termination bypassing `ExitProcess` / `LdrShutdownProcess`,
    /// which otherwise deadlocks on the Windows PEB loader lock inside Flutter/ANGLE/D3D11 DLLs.
    pub fn terminate_self_now(exit_code: u32) -> ! {
        log::logger().flush();
        unsafe {
            let _ = TerminateProcess(GetCurrentProcess(), exit_code);
        }
        std::process::exit(exit_code as i32);
    }

    pub fn shutdown_and_exit_all() -> ! {
        log::info!("Executing RemotoControl zero-residue shutdown_and_exit_all");

        // 1. Restore any active cursor lock, privacy curtain, super-screen topology, and pressed remote keys.
        crate::remoto_input::emergency_release_cursor_lock();
        crate::remoto_privacy::deactivate_privacy_curtain();
        crate::remoto_superscreen::restore_super_screen_if_active();
        crate::server::input_service::fix_key_down_timeout_at_exit();

        // 2. Gracefully notify external --cm and --service processes via IPC.
        // IMPORTANT: Do NOT send Data::Close to "" here! When the service is stopped, "" is
        // hosted in-process inside the Flutter GUI process, and its Data::Close handler calls
        // std::process::exit(-1) on a background tokio worker thread, deadlocking LdrShutdownProcess.
        let rt = hbb_common::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        if let Ok(rt) = rt {
            rt.block_on(async {
                for postfix in ["_cm", crate::POSTFIX_SERVICE] {
                    if let Ok(mut conn) = crate::ipc::connect(250, postfix).await {
                        let _ = conn.send(&crate::ipc::Data::Close).await;
                    }
                }
                hbb_common::tokio::time::sleep(Duration::from_millis(80)).await;
            });
        }

        // 3. Synchronously wait for the Windows service (and its SYSTEM --server child) to stop.
        let _ = stop_service_sync(Duration::from_secs(5));

        // 4. Clean up all sibling processes twice (catches any racing --tray/--cm respawn).
        terminate_sibling_processes();
        std::thread::sleep(Duration::from_millis(120));
        terminate_sibling_processes();

        // 5. Terminate self directly at kernel level (zero loader-lock deadlock, zero residue).
        terminate_self_now(0);
    }
}

pub fn ensure_tray_running() -> bool {
    #[cfg(windows)]
    {
        win::ensure_tray_running()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub fn restore_or_open_main_window() {
    #[cfg(windows)]
    {
        win::restore_or_open_main_window();
    }
    #[cfg(not(windows))]
    {
        let _ = crate::run_me::<&str>(vec![]);
    }
}

pub fn ensure_service_running_if_enabled() -> bool {
    #[cfg(windows)]
    {
        win::ensure_service_running_if_enabled()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub fn wait_and_terminate_handle(handle: *mut std::ffi::c_void, grace_ms: u32) {
    #[cfg(windows)]
    {
        win::wait_and_terminate_handle(handle, grace_ms);
    }
    #[cfg(not(windows))]
    {
        let _ = (handle, grace_ms);
    }
}

pub fn terminate_system_brokers() {
    #[cfg(windows)]
    {
        win::terminate_system_brokers();
    }
}

pub fn terminate_self_now(exit_code: u32) -> ! {
    #[cfg(windows)]
    {
        win::terminate_self_now(exit_code);
    }
    #[cfg(not(windows))]
    {
        std::process::exit(exit_code as i32);
    }
}

pub fn shutdown_and_exit_all() -> ! {
    crate::remoto_input::emergency_release_cursor_lock();
    #[cfg(windows)]
    {
        win::shutdown_and_exit_all();
    }
    #[cfg(not(windows))]
    {
        std::process::exit(0);
    }
}
