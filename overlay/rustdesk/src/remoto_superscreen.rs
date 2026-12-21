//! UU-Style Super-Screen ("超级屏"):
//! - Snapshots exact multi-monitor `QueryDisplayConfig` topology (paths + modes).
//! - Atomically persists snapshot to `C:\ProgramData\RemotoControl\topology_backup.bin`
//!   (both directly and via SYSTEM service IPC) so crashes, network drops, `taskkill /F`,
//!   or unexpected reboots ALWAYS self-heal back to the original multi-monitor layout.
//! - Collapses active monitors to the single primary display via `SetDisplayConfig`,
//!   automatically gathering all secondary-screen windows onto the primary screen.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

static SUPER_SCREEN_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn is_super_screen_active() -> bool {
    SUPER_SCREEN_ACTIVE.load(Ordering::SeqCst)
}

pub fn topology_backup_path() -> PathBuf {
    #[cfg(windows)]
    {
        let base = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".to_string());
        PathBuf::from(base)
            .join("RemotoControl")
            .join("topology_backup.bin")
    }
    #[cfg(not(windows))]
    {
        std::env::temp_dir().join("remoto_topology_backup.bin")
    }
}

#[cfg(windows)]
mod win {
    use super::{topology_backup_path, SUPER_SCREEN_ACTIVE};
    use hbb_common::log;
    use std::sync::atomic::Ordering;
    use std::sync::{Mutex, OnceLock};

    const QDC_ONLY_ACTIVE_PATHS: u32 = 0x0000_0002;
    const SDC_USE_SUPPLIED_DISPLAY_CONFIG: u32 = 0x0000_0020;
    const SDC_APPLY: u32 = 0x0000_0080;
    const SDC_ALLOW_CHANGES: u32 = 0x0000_0400;
    const ERROR_SUCCESS: i32 = 0;

    // Exact ABI-sized opaque structs for Win32 DisplayConfig APIs:
    // DISPLAYCONFIG_PATH_INFO is 72 bytes; DISPLAYCONFIG_MODE_INFO is 64 bytes on x86_64/x86.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct RawPathInfo {
        // adapterId (8) + id (4) + modeInfoIdx (4) + statusFlags (4) = 20 bytes
        source_adapter_luid: [u32; 2],
        source_id: u32,
        source_mode_info_idx: u32,
        source_status_flags: u32,
        // targetInfo (48 bytes) + flags (4 bytes) = 52 bytes -> total 72 bytes
        rest: [u8; 52],
    }

    impl Default for RawPathInfo {
        fn default() -> Self {
            Self {
                source_adapter_luid: [0; 2],
                source_id: 0,
                source_mode_info_idx: 0,
                source_status_flags: 0,
                rest: [0u8; 52],
            }
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct RawModeInfo {
        info_type: u32, // 1 = SOURCE, 2 = TARGET
        id: u32,
        adapter_luid: [u32; 2],
        // For SOURCE mode: width(4), height(4), pixelFormat(4), position.x(4), position.y(4)
        payload: [i32; 12], // 48 bytes -> total 64 bytes
    }

    impl Default for RawModeInfo {
        fn default() -> Self {
            Self {
                info_type: 0,
                id: 0,
                adapter_luid: [0; 2],
                payload: [0; 12],
            }
        }
    }

    #[link(name = "user32")]
    extern "system" {
        fn GetDisplayConfigBufferSizes(
            flags: u32,
            num_path_array_elements: *mut u32,
            num_mode_info_array_elements: *mut u32,
        ) -> i32;
        fn QueryDisplayConfig(
            flags: u32,
            num_path_array_elements: *mut u32,
            path_array: *mut RawPathInfo,
            num_mode_info_array_elements: *mut u32,
            mode_info_array: *mut RawModeInfo,
            current_topology_id: *mut u32,
        ) -> i32;
        fn SetDisplayConfig(
            num_path_array_elements: u32,
            path_array: *const RawPathInfo,
            num_mode_info_array_elements: u32,
            mode_info_array: *const RawModeInfo,
            flags: u32,
        ) -> i32;
    }

    const MAGIC: &[u8; 4] = b"RMTP";

    fn encode_snapshot(paths: &[RawPathInfo], modes: &[RawModeInfo]) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            12 + paths.len() * std::mem::size_of::<RawPathInfo>()
                + modes.len() * std::mem::size_of::<RawModeInfo>(),
        );
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(paths.len() as u32).to_le_bytes());
        out.extend_from_slice(&(modes.len() as u32).to_le_bytes());
        let p_bytes = unsafe {
            std::slice::from_raw_parts(
                paths.as_ptr() as *const u8,
                paths.len() * std::mem::size_of::<RawPathInfo>(),
            )
        };
        let m_bytes = unsafe {
            std::slice::from_raw_parts(
                modes.as_ptr() as *const u8,
                modes.len() * std::mem::size_of::<RawModeInfo>(),
            )
        };
        out.extend_from_slice(p_bytes);
        out.extend_from_slice(m_bytes);
        out
    }

    fn decode_snapshot(data: &[u8]) -> Option<(Vec<RawPathInfo>, Vec<RawModeInfo>)> {
        if data.len() < 12 || &data[0..4] != MAGIC {
            return None;
        }
        let p_len = u32::from_le_bytes(data[4..8].try_into().ok()?) as usize;
        let m_len = u32::from_le_bytes(data[8..12].try_into().ok()?) as usize;
        let p_size = p_len.checked_mul(std::mem::size_of::<RawPathInfo>())?;
        let m_size = m_len.checked_mul(std::mem::size_of::<RawModeInfo>())?;
        if data.len() != 12 + p_size + m_size {
            return None;
        }
        let mut paths = vec![RawPathInfo::default(); p_len];
        let mut modes = vec![RawModeInfo::default(); m_len];
        unsafe {
            std::ptr::copy_nonoverlapping(
                data[12..12 + p_size].as_ptr(),
                paths.as_mut_ptr() as *mut u8,
                p_size,
            );
            std::ptr::copy_nonoverlapping(
                data[12 + p_size..].as_ptr(),
                modes.as_mut_ptr() as *mut u8,
                m_size,
            );
        }
        Some((paths, modes))
    }

    fn saved_slot() -> &'static Mutex<Option<Vec<u8>>> {
        static SLOT: OnceLock<Mutex<Option<Vec<u8>>>> = OnceLock::new();
        SLOT.get_or_init(|| Mutex::new(None))
    }

    pub fn write_snapshot_to_disk(bytes: &[u8]) {
        let path = topology_backup_path();
        if let Some(parent) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                log::warn!("Failed to create topology backup dir {:?}: {e}", parent);
                return;
            }
        }
        let tmp = path.with_extension("bin.tmp");
        if let Err(e) = std::fs::write(&tmp, bytes) {
            log::warn!("Failed to write topology backup temp file {:?}: {e}", tmp);
            return;
        }
        if let Err(e) = std::fs::rename(&tmp, &path) {
            log::warn!(
                "Failed to finalize topology backup file {:?} -> {:?}: {e}",
                tmp,
                path
            );
            let _ = std::fs::remove_file(&tmp);
        }
    }

    pub fn clear_snapshot_on_disk() {
        let path = topology_backup_path();
        if let Err(e) = std::fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                log::warn!("Failed to remove topology backup {:?}: {e}", path);
            }
        }
    }

    /// Restores display topology from an on-disk snapshot (used by Session 1+ `--server`
    /// on crash recovery / startup, and on session disconnect).
    pub fn restore_from_disk_snapshot() -> bool {
        let path = topology_backup_path();
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(e) => {
                log::warn!("Failed to read topology backup {:?}: {e}", path);
                return false;
            }
        };
        let Some((paths, modes)) = decode_snapshot(&bytes) else {
            log::error!(
                "Corrupt display topology snapshot at {:?}; removing invalid backup",
                path
            );
            clear_snapshot_on_disk();
            return false;
        };
        let res = unsafe {
            SetDisplayConfig(
                paths.len() as u32,
                paths.as_ptr(),
                modes.len() as u32,
                modes.as_ptr(),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        if res == ERROR_SUCCESS {
            clear_snapshot_on_disk();
            SUPER_SCREEN_ACTIVE.store(false, Ordering::SeqCst);
            if let Ok(mut g) = saved_slot().lock() {
                *g = None;
            }
            std::thread::spawn(|| {
                if let Ok(rt) = hbb_common::tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    let res = rt.block_on(async {
                        let mut conn = crate::ipc::connect_service(1000).await?;
                        conn.send(&crate::ipc::Data::ClearDisplayTopologySnapshot)
                            .await
                    });
                    if let Err(e) = res {
                        log::warn!("Failed to clear service topology snapshot via IPC: {e}");
                    }
                }
            });
            log::info!("Restored multi-monitor topology from disk snapshot (rc={res})");
            true
        } else {
            log::error!(
                "SetDisplayConfig restore from disk snapshot failed (rc={res}); keeping {:?} intact",
                path
            );
            false
        }
    }

    /// Returns number of active physical display paths.
    pub fn active_display_count() -> usize {
        unsafe {
            let mut p_cnt = 0u32;
            let mut m_cnt = 0u32;
            if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut p_cnt, &mut m_cnt)
                == ERROR_SUCCESS
            {
                p_cnt as usize
            } else {
                1
            }
        }
    }

    /// Collapses a multi-monitor host into a single primary display, backing up the exact
    /// original topology in memory AND on disk (plus notifying SYSTEM service).
    pub fn enable_super_screen() -> Result<bool, String> {
        if SUPER_SCREEN_ACTIVE.load(Ordering::SeqCst) {
            return Ok(true);
        }
        unsafe {
            let mut path_count = 0u32;
            let mut mode_count = 0u32;
            let err =
                GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count);
            if err != ERROR_SUCCESS {
                return Err(format!("GetDisplayConfigBufferSizes failed: {err}"));
            }
            if path_count <= 1 {
                return Ok(false);
            }
            let mut paths = vec![RawPathInfo::default(); path_count as usize];
            let mut modes = vec![RawModeInfo::default(); mode_count as usize];
            let err = QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                std::ptr::null_mut(),
            );
            if err != ERROR_SUCCESS {
                return Err(format!("QueryDisplayConfig failed: {err}"));
            }
            paths.truncate(path_count as usize);
            modes.truncate(mode_count as usize);
            if paths.len() <= 1 {
                return Ok(false);
            }

            let snap = encode_snapshot(&paths, &modes);
            write_snapshot_to_disk(&snap);
            if let Ok(mut g) = saved_slot().lock() {
                *g = Some(snap.clone());
            }

            // Locate primary display (sourceMode position == (0, 0))
            let primary_idx = paths
                .iter()
                .position(|p| {
                    let idx = p.source_mode_info_idx as usize;
                    modes.get(idx).is_some_and(|m| {
                        m.info_type == 1 && m.payload[3] == 0 && m.payload[4] == 0
                    })
                })
                .unwrap_or(0);

            let single = [paths[primary_idx]];
            let res = SetDisplayConfig(
                single.len() as u32,
                single.as_ptr(),
                modes.len() as u32,
                modes.as_ptr(),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            );
            if res != ERROR_SUCCESS {
                // Roll back both in-memory saved display config and on-disk backup on apply failure.
                if let Ok(mut g) = saved_slot().lock() {
                    *g = None;
                }
                SUPER_SCREEN_ACTIVE.store(false, Ordering::SeqCst);
                clear_snapshot_on_disk();
                log::error!("SetDisplayConfig(single) failed: {res}; rolled back snapshot");
                return Err(format!("SetDisplayConfig(single) failed: {res}"));
            }

            // Notify SYSTEM service asynchronously to persist the backup after successful apply.
            let snap_for_svc = snap;
            std::thread::spawn(move || {
                match hbb_common::tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => {
                        let res = rt.block_on(async {
                            let mut conn = crate::ipc::connect_service(1500).await?;
                            conn.send(&crate::ipc::Data::SaveDisplayTopologySnapshot(snap_for_svc))
                                .await
                        });
                        if let Err(e) = res {
                            log::warn!(
                                "Failed to persist display topology snapshot to service via IPC: {e}"
                            );
                        }
                    }
                    Err(e) => {
                        log::warn!("Failed to build tokio runtime for topology snapshot IPC: {e}");
                    }
                }
            });

            SUPER_SCREEN_ACTIVE.store(true, Ordering::SeqCst);
            log::info!("UU Super-Screen enabled: collapsed {} displays to primary", paths.len());
            Ok(true)
        }
    }

    pub fn restore_super_screen_if_active() {
        let mem_snap = saved_slot().lock().ok().and_then(|mut g| g.take());
        if let Some(bytes) = mem_snap {
            if let Some((paths, modes)) = decode_snapshot(&bytes) {
                let res = unsafe {
                    SetDisplayConfig(
                        paths.len() as u32,
                        paths.as_ptr(),
                        modes.len() as u32,
                        modes.as_ptr(),
                        SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
                    )
                };
                if res == ERROR_SUCCESS {
                    clear_snapshot_on_disk();
                    SUPER_SCREEN_ACTIVE.store(false, Ordering::SeqCst);
                    log::info!("UU Super-Screen restored from memory snapshot (rc={res})");
                    std::thread::spawn(|| {
                        match hbb_common::tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        {
                            Ok(rt) => {
                                let res = rt.block_on(async {
                                    let mut conn = crate::ipc::connect_service(1000).await?;
                                    conn.send(&crate::ipc::Data::ClearDisplayTopologySnapshot)
                                        .await
                                });
                                if let Err(e) = res {
                                    log::warn!(
                                        "Failed to clear display topology snapshot via service IPC: {e}"
                                    );
                                }
                            }
                            Err(e) => {
                                log::warn!(
                                    "Failed to build tokio runtime for clear-topology IPC: {e}"
                                );
                            }
                        }
                    });
                } else {
                    log::error!(
                        "UU Super-Screen SetDisplayConfig restore from memory snapshot failed (rc={res}); rolling back SAVED_DISPLAY_CONFIG"
                    );
                    if let Ok(mut g) = saved_slot().lock() {
                        if g.is_none() {
                            *g = Some(bytes);
                        }
                    }
                }
                return;
            } else {
                log::error!("In-memory display topology snapshot failed decode; falling back to disk snapshot");
            }
        }
        if topology_backup_path().exists() {
            let _ = restore_from_disk_snapshot();
        } else {
            SUPER_SCREEN_ACTIVE.store(false, Ordering::SeqCst);
        }
    }
}

pub fn active_display_count() -> usize {
    #[cfg(windows)]
    {
        win::active_display_count()
    }
    #[cfg(not(windows))]
    {
        1
    }
}

pub fn enable_super_screen() -> Result<bool, String> {
    #[cfg(windows)]
    {
        win::enable_super_screen()
    }
    #[cfg(not(windows))]
    {
        Ok(false)
    }
}

pub fn restore_super_screen_if_active() {
    #[cfg(windows)]
    {
        win::restore_super_screen_if_active();
    }
}

#[cfg(windows)]
pub use win::{clear_snapshot_on_disk, restore_from_disk_snapshot, write_snapshot_to_disk};
