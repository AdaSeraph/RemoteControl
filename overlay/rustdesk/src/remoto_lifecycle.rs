//! RemotoControl process lifecycle, zero-residue shutdown, and 0-UAC service start/stop.

#[cfg(windows)]
mod win {
    use hbb_common::log;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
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
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut std::ffi::c_void;
        fn QueryFullProcessImageNameW(
            process: *mut std::ffi::c_void,
            flags: u32,
            exe_name: *mut u16,
            size: *mut u32,
        ) -> i32;
        fn TerminateProcess(process: *mut std::ffi::c_void, exit_code: u32) -> i32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        fn GetCurrentProcessId() -> u32;
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    fn utf16_z_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    /// Starts the installed Windows service with 0 UAC (relies on Interactive User DACL
    /// granted during installation) if it is currently stopped and remote assist is enabled.
    pub fn ensure_service_running_if_enabled() -> bool {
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
                        log::warn!("StartServiceW failed (may need elevation or service not configured)");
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
                        if QueryServiceStatus(svc, &mut st) == 0 || st.current_state == SERVICE_STOPPED {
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

    /// Terminates any remaining sibling processes (tray, server, cm, multi_window,
    /// RuntimeBroker_remoto.exe) running from the same installation directory, excluding self.
    pub fn terminate_sibling_processes() {
        let my_pid = unsafe { GetCurrentProcessId() };
        let my_dir: Option<PathBuf> = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()));
        let my_dir_lower = my_dir
            .as_ref()
            .map(|d| d.to_string_lossy().to_ascii_lowercase());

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
            if Process32FirstW(snap, &mut entry) != 0 {
                loop {
                    let pid = entry.th32_process_id;
                    if pid != 0 && pid != my_pid {
                        let exe_name = utf16_z_to_string(&entry.sz_exe_file).to_ascii_lowercase();
                        let name_match = exe_name == "remotocontrol.exe"
                            || exe_name == "runtimebroker_remoto.exe"
                            || exe_name == "runtimebroker_rustdesk.exe";
                        if name_match {
                            let h = OpenProcess(
                                PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                                0,
                                pid,
                            );
                            if !h.is_null() {
                                let mut same_dir = true;
                                if let Some(ref target_dir) = my_dir_lower {
                                    let mut path_buf = [0u16; 1024];
                                    let mut len = path_buf.len() as u32;
                                    if QueryFullProcessImageNameW(
                                        h,
                                        0,
                                        path_buf.as_mut_ptr(),
                                        &mut len,
                                    ) != 0
                                    {
                                        let full = String::from_utf16_lossy(
                                            &path_buf[..len as usize],
                                        )
                                        .to_ascii_lowercase();
                                        if !full.starts_with(target_dir)
                                            && exe_name == "remotocontrol.exe"
                                        {
                                            same_dir = false;
                                        }
                                    }
                                }
                                if same_dir {
                                    let _ = TerminateProcess(h, 0);
                                }
                                CloseHandle(h);
                            }
                        }
                    }
                    if Process32NextW(snap, &mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
        }
    }

    pub fn shutdown_and_exit_all() -> ! {
        log::info!("Executing RemotoControl zero-residue shutdown_and_exit_all");

        // 1. Restore any active privacy curtain and super-screen display topology.
        crate::remoto_privacy::deactivate_privacy_curtain();
        crate::remoto_superscreen::restore_super_screen_if_active();

        // 2. Gracefully notify --cm, --server, and --service via IPC.
        let rt = hbb_common::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        if let Ok(rt) = rt {
            rt.block_on(async {
                for postfix in ["_cm", "", crate::POSTFIX_SERVICE] {
                    if let Ok(mut conn) = crate::ipc::connect(400, postfix).await {
                        let _ = conn.send(&crate::ipc::Data::Close).await;
                    }
                }
                hbb_common::tokio::time::sleep(Duration::from_millis(100)).await;
            });
        }

        // 3. Synchronously wait for the Windows service to reach SERVICE_STOPPED.
        let _ = stop_service_sync(Duration::from_secs(4));

        // 4. Clean up any residual sibling processes in the install directory.
        terminate_sibling_processes();

        // 5. Terminate self immediately at OS level (avoids Flutter WM_DESTROY deadlock).
        std::process::exit(0);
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

pub fn shutdown_and_exit_all() {
    #[cfg(windows)]
    {
        win::shutdown_and_exit_all();
    }
    #[cfg(not(windows))]
    {
        std::process::exit(0);
    }
}
