//! Ed25519-verified, SYSTEM-service-hosted out-of-process updater for RemotoControl.
//!
//! Security & Reliability guarantees:
//! 1. Manifest payload `"{version}|{tag}|{exe_name}|{sha256}"` is verified against the
//!    embedded Ed25519 public key (reusing `hbb_common::sodiumoxide`, zero new crates).
//! 2. Both the UI client AND the SYSTEM service independently verify SHA256 + Ed25519
//!    signature before executing the staged installer (blocks local IPC privilege escalation).
//! 3. The SYSTEM service copies `RemotoControl.exe` to `C:\ProgramData\RemotoControl\staging\updater_agent.exe`
//!    and runs `--run-staged-update` (handled in pure C++ Win32 before loading any DLL),
//!    guaranteeing ZERO file/directory lock contention on `C:\Program Files\RemotoControl\`.

use hbb_common::base64::{self, Engine as _};
use hbb_common::log;
use hbb_common::sodiumoxide::crypto::sign::ed25519;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Embedded Ed25519 public key (32 bytes, Base64).
/// Matching private key is stored exclusively in GitHub Actions secret `REMOTO_UPDATE_SIGNING_KEY`.
pub const REMOTO_UPDATE_PUBKEY_B64: &str = "y4Kgr+WDwZJhkHVhZAILObz4h07wOCiPeVQ6/JA+89k=";

pub fn canonical_manifest_message(
    version: &str,
    tag: &str,
    exe_name: &str,
    sha256: &str,
) -> String {
    format!(
        "{}|{}|{}|{}",
        version.trim(),
        tag.trim(),
        exe_name.trim(),
        sha256.trim().to_ascii_lowercase()
    )
}

/// Verifies the detached Ed25519 signature over `version|tag|exe_name|sha256`.
pub fn verify_manifest_signature(
    version: &str,
    tag: &str,
    exe_name: &str,
    sha256: &str,
    signature_b64: &str,
) -> bool {
    let _ = hbb_common::sodiumoxide::init();
    let Ok(pk_bytes) = base64::engine::general_purpose::STANDARD.decode(REMOTO_UPDATE_PUBKEY_B64)
    else {
        return false;
    };
    let Some(pk) = ed25519::PublicKey::from_slice(&pk_bytes) else {
        return false;
    };
    let Ok(sig_bytes) = base64::engine::general_purpose::STANDARD.decode(signature_b64.trim())
    else {
        return false;
    };
    let Ok(sig) = ed25519::Signature::from_bytes(&sig_bytes) else {
        return false;
    };
    let msg = canonical_manifest_message(version, tag, exe_name, sha256);
    ed25519::verify_detached(&sig, msg.as_bytes(), &pk)
}

/// Computes lowercase hex SHA256 of a file and checks it against `expected_hex`.
pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(_) => return false,
        }
    }
    let digest = hasher.finalize();
    let actual: String = digest.iter().map(|b| format!("{:02x}", b)).collect();
    actual == expected_hex.trim().to_ascii_lowercase()
}

pub fn staging_dir() -> PathBuf {
    #[cfg(windows)]
    {
        let base = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".to_string());
        PathBuf::from(base).join("RemotoControl").join("staging")
    }
    #[cfg(not(windows))]
    {
        std::env::temp_dir().join("remoto_staging")
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const SW_HIDE: i32 = 0;

    #[repr(C)]
    struct ShellExecuteInfoW {
        cb_size: u32,
        f_mask: u32,
        hwnd: *mut std::ffi::c_void,
        lp_verb: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show: i32,
        h_inst_app: *mut std::ffi::c_void,
        lp_id_list: *mut std::ffi::c_void,
        lp_class: *const u16,
        hkey_class: *mut std::ffi::c_void,
        dw_hot_key: u32,
        h_icon_or_monitor: *mut std::ffi::c_void,
        h_process: *mut std::ffi::c_void,
    }

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteExW(p_exec_info: *mut ShellExecuteInfoW) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn ProcessIdToSessionId(pid: u32, session_id: *mut u32) -> i32;
        fn GetCurrentProcessId() -> u32;
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    /// Strips the Windows verbatim path prefix (`\\?\` or `\\?\UNC\`) returned by
    /// `std::fs::canonicalize`, because Win32 `CreateProcessW(lpCurrentDirectory)` and
    /// Inno Setup's `/LOG=` / `/DIR=` switches reject verbatim paths.
    fn strip_verbatim_prefix(path: &Path) -> String {
        let s = path.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{}", rest)
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            rest.to_string()
        } else {
            s.into_owned()
        }
    }

    pub fn current_session_id() -> u32 {
        let mut sid: u32 = 0;
        unsafe {
            let pid = GetCurrentProcessId();
            if ProcessIdToSessionId(pid, &mut sid) != 0 {
                sid
            } else {
                0xFFFF_FFFF
            }
        }
    }

    /// Native Win32 `ShellExecuteExW(L"runas")` fallback for portable (non-service) installs.
    /// Completely avoids hidden `powershell.exe` which triggers AV/EDR false positives.
    pub fn fallback_shell_execute_runas(installer: &Path, work_dir: &Path) -> Result<(), String> {
        let verb = to_wide("runas");
        let file = to_wide(&installer.to_string_lossy());
        let params = to_wide("/VERYSILENT /SUPPRESSMSGBOXES /NORESTART");
        let dir = to_wide(&work_dir.to_string_lossy());
        let mut sei = ShellExecuteInfoW {
            cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
            f_mask: 0x0000_0040, // SEE_MASK_NOCLOSEPROCESS
            hwnd: std::ptr::null_mut(),
            lp_verb: verb.as_ptr(),
            lp_file: file.as_ptr(),
            lp_parameters: params.as_ptr(),
            lp_directory: dir.as_ptr(),
            n_show: SW_HIDE,
            h_inst_app: std::ptr::null_mut(),
            lp_id_list: std::ptr::null_mut(),
            lp_class: std::ptr::null(),
            hkey_class: std::ptr::null_mut(),
            dw_hot_key: 0,
            h_icon_or_monitor: std::ptr::null_mut(),
            h_process: std::ptr::null_mut(),
        };
        let ok = unsafe { ShellExecuteExW(&mut sei) };
        if ok == 0 {
            return Err("UAC elevation cancelled or ShellExecuteExW failed".to_string());
        }
        Ok(())
    }

    /// Called inside the SYSTEM service IPC handler upon receiving `ipc::Data::ApplySignedUpdate`.
    pub fn handle_service_apply_update(
        staged_installer: &str,
        version: &str,
        tag: &str,
        exe_name: &str,
        sha256: &str,
        signature: &str,
        session_id: u32,
    ) -> Result<(), String> {
        let stage = staging_dir();
        let installer_path = PathBuf::from(staged_installer);

        // Security: ensure staged installer resides strictly inside our staging directory.
        let canon_stage = std::fs::canonicalize(&stage)
            .map_err(|e| format!("staging dir error: {e}"))?;
        let canon_inst = std::fs::canonicalize(&installer_path)
            .map_err(|e| format!("installer path error: {e}"))?;
        if !canon_inst.starts_with(&canon_stage) {
            return Err("Rejected staged installer outside staging directory".to_string());
        }

        // Security: independent Ed25519 + SHA256 verification inside SYSTEM service.
        if !verify_manifest_signature(version, tag, exe_name, sha256, signature) {
            log::error!("SYSTEM service rejected update: invalid Ed25519 signature");
            return Err("Invalid Ed25519 signature".to_string());
        }
        if !verify_file_sha256(&canon_inst, sha256) {
            log::error!("SYSTEM service rejected update: SHA256 mismatch");
            return Err("SHA256 mismatch".to_string());
        }

        let current_exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let install_dir = current_exe
            .parent()
            .ok_or_else(|| "missing install dir".to_string())?
            .to_path_buf();

        let clean_inst = strip_verbatim_prefix(&canon_inst);
        let clean_install_dir = strip_verbatim_prefix(&install_dir);

        // Prefer the standalone zero-DLL Win32 `remoto_updater.exe` so the staged agent
        // never fails with STATUS_DLL_NOT_FOUND (0xC0000135) due to Flutter/plugin DLLs.
        // Fallback: copy `RemotoControl.exe` plus its runner DLLs (excluding librustdesk.dll)
        // into `staging\agent\` so the loader resolves every implicit import cleanly.
        let standalone_updater = install_dir.join("remoto_updater.exe");
        let (agent_path, agent_work_dir) = if standalone_updater.exists() {
            let dst = stage.join("updater_agent.exe");
            let dst = if std::fs::copy(&standalone_updater, &dst).is_ok() {
                dst
            } else {
                let alt = stage.join(format!("updater_agent_{}.exe", std::process::id()));
                std::fs::copy(&standalone_updater, &alt)
                    .map_err(|e| format!("copy remoto_updater failed: {e}"))?;
                alt
            };
            (dst, stage.clone())
        } else {
            let agent_dir = stage.join("agent");
            std::fs::create_dir_all(&agent_dir)
                .map_err(|e| format!("create agent staging dir failed: {e}"))?;
            let dst = agent_dir.join("updater_agent.exe");
            std::fs::copy(&current_exe, &dst)
                .map_err(|e| format!("copy fallback updater_agent failed: {e}"))?;
            if let Ok(entries) = std::fs::read_dir(&install_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let is_dll = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.eq_ignore_ascii_case("dll"))
                        .unwrap_or(false);
                    if !is_dll {
                        continue;
                    }
                    let Some(name) = path.file_name() else {
                        continue;
                    };
                    if name.to_string_lossy().eq_ignore_ascii_case("librustdesk.dll") {
                        continue;
                    }
                    let _ = std::fs::copy(&path, agent_dir.join(name));
                }
            }
            (dst, agent_dir)
        };

        log::info!(
            "SYSTEM service launching out-of-process updater agent {:?} for v{} (session {}, installer {})",
            agent_path,
            version,
            session_id,
            clean_inst
        );

        std::process::Command::new(&agent_path)
            .args([
                "--run-staged-update",
                &clean_inst,
                &session_id.to_string(),
                &clean_install_dir,
            ])
            .current_dir(&agent_work_dir)
            .creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("spawn updater_agent failed: {e}"))?;

        Ok(())
    }
}

/// Called from UI FFI after downloading the installer.
/// Verifies Ed25519 + SHA256, stages installer in `C:\ProgramData\RemotoControl\staging\`,
/// dispatches to SYSTEM service (0 UAC), and exits UI immediately so file locks release cleanly.
pub fn trigger_signed_update(
    installer_path: &str,
    version: &str,
    tag: &str,
    exe_name: &str,
    sha256: &str,
    signature_b64: &str,
) -> Result<(), String> {
    let src = PathBuf::from(installer_path);
    if !src.exists() {
        return Err("Installer file does not exist".to_string());
    }
    if !verify_manifest_signature(version, tag, exe_name, sha256, signature_b64) {
        return Err("Ed25519 signature verification failed".to_string());
    }
    if !verify_file_sha256(&src, sha256) {
        return Err("SHA256 verification failed".to_string());
    }

    let stage = staging_dir();
    std::fs::create_dir_all(&stage).map_err(|e| format!("Failed to create staging dir: {e}"))?;
    let safe_ver: String = version
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
        .collect();
    let staged_installer = stage.join(format!(
        "RemotoControl-staged-{}-{}.exe",
        if safe_ver.is_empty() { "update" } else { &safe_ver },
        std::process::id()
    ));
    std::fs::copy(&src, &staged_installer)
        .map_err(|e| format!("Failed to copy installer to staging: {e}"))?;

    #[cfg(windows)]
    {
        let session_id = win::current_session_id();
        let staged_str = staged_installer.to_string_lossy().to_string();
        let ipc_res = hbb_common::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())
            .and_then(|rt| {
                rt.block_on(async {
                    let mut conn = crate::ipc::connect_service(2000)
                        .await
                        .map_err(|e| format!("connect_service: {e}"))?;
                    conn.send(&crate::ipc::Data::ApplySignedUpdate {
                        staged_installer: staged_str.clone(),
                        version: version.to_string(),
                        tag: tag.to_string(),
                        exe_name: exe_name.to_string(),
                        sha256: sha256.to_string(),
                        signature: signature_b64.to_string(),
                        session_id,
                    })
                    .await
                    .map_err(|e| format!("send ApplySignedUpdate: {e}"))?;
                    // Brief wait to allow SYSTEM service to read and spawn updater_agent.
                    hbb_common::tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    Ok::<(), String>(())
                })
            });

        match ipc_res {
            Ok(()) => {
                log::info!("Update handed off to SYSTEM service (0 UAC); exiting UI cleanly");
                crate::remoto_lifecycle::terminate_self_now(0);
            }
            Err(e) => {
                log::warn!("SYSTEM service handoff unavailable ({e}); falling back to native ShellExecuteExW(runas)");
                win::fallback_shell_execute_runas(&staged_installer, &stage)?;
                crate::remoto_lifecycle::terminate_self_now(0);
            }
        }
    }

    #[cfg(not(windows))]
    {
        let _ = staged_installer;
        Ok(())
    }
}

#[cfg(windows)]
pub use win::handle_service_apply_update;
