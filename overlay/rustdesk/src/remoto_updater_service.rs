//! Ed25519-verified, SYSTEM-service-hosted out-of-process updater for RemotoControl.
//!
//! Security & Reliability guarantees:
//! 1. Manifest payload `"{version}|{tag}|{exe_name}|{sha256}"` is verified against the
//!    embedded Ed25519 public key (reusing `hbb_common::sodiumoxide`, zero new crates).
//! 2. Both the UI client AND the SYSTEM service independently verify SHA256 + Ed25519
//!    signature before executing the staged installer (blocks local IPC privilege escalation).
//! 3. To eliminate TOCTOU LPE in the user-writable `staging` dropbox, the SYSTEM service
//!    copies the staged installer into `C:\ProgramData\RemotoControl\trusted_staging`
//!    (protected DACL: `SYSTEM` + `Administrators` only, parent inheritance blocked)
//!    BEFORE running SHA256 verification and spawning `updater_agent.exe` from `trusted_staging`.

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

pub fn trusted_staging_dir() -> PathBuf {
    #[cfg(windows)]
    {
        let base = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".to_string());
        PathBuf::from(base)
            .join("RemotoControl")
            .join("trusted_staging")
    }
    #[cfg(not(windows))]
    {
        std::env::temp_dir().join("remoto_trusted_staging")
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
    const SDDL_REVISION_1: u32 = 1;
    const SE_FILE_OBJECT: u32 = 1;
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;
    const ERROR_SUCCESS: u32 = 0;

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
        fn GetLastError() -> u32;
        fn LocalFree(h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string_sd: *const u16,
            sd_revision: u32,
            sd: *mut *mut std::ffi::c_void,
            sd_size: *mut u32,
        ) -> i32;
        fn GetSecurityDescriptorDacl(
            p_sd: *mut std::ffi::c_void,
            lpb_dacl_present: *mut i32,
            p_dacl: *mut *mut std::ffi::c_void,
            lpb_dacl_defaulted: *mut i32,
        ) -> i32;
        fn SetNamedSecurityInfoW(
            p_object_name: *mut u16,
            object_type: u32,
            security_info: u32,
            psid_owner: *mut std::ffi::c_void,
            psid_group: *mut std::ffi::c_void,
            p_dacl: *mut std::ffi::c_void,
            p_sacl: *mut std::ffi::c_void,
        ) -> u32;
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

    /// Creates `trusted_staging` if needed, rejects reparse-point/symlink hijacks,
    /// and applies a protected DACL granting full control strictly to `SYSTEM` and
    /// `Administrators` (`D:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)`).
    pub fn secure_trusted_staging_dir(dir: &Path) -> Result<(), String> {
        if let Ok(meta) = std::fs::symlink_metadata(dir) {
            if meta.file_type().is_symlink() {
                return Err(format!("Refusing symlinked trusted_staging dir {:?}", dir));
            }
            if !meta.is_dir() {
                std::fs::remove_file(dir)
                    .map_err(|e| format!("Failed to remove non-dir trusted_staging: {e}"))?;
            }
        }
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("Failed to create trusted_staging dir {:?}: {e}", dir))?;
        if let Ok(meta) = std::fs::symlink_metadata(dir) {
            if meta.file_type().is_symlink() {
                return Err(format!("trusted_staging became a symlink: {:?}", dir));
            }
        }

        // Protected DACL: inheritance disabled (P), full access ONLY for SYSTEM (SY) and Builtin Admins (BA).
        let sddl = to_wide("D:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)");
        let mut dir_w = to_wide(&strip_verbatim_prefix(dir));
        unsafe {
            let mut sd: *mut std::ffi::c_void = std::ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            ) == 0
                || sd.is_null()
            {
                return Err(format!(
                    "ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {}",
                    GetLastError()
                ));
            }
            let mut dacl_present: i32 = 0;
            let mut p_dacl: *mut std::ffi::c_void = std::ptr::null_mut();
            let mut dacl_defaulted: i32 = 0;
            let ok = GetSecurityDescriptorDacl(
                sd,
                &mut dacl_present,
                &mut p_dacl,
                &mut dacl_defaulted,
            );
            if ok == 0 || dacl_present == 0 || p_dacl.is_null() {
                LocalFree(sd);
                return Err(format!("GetSecurityDescriptorDacl failed: {}", GetLastError()));
            }
            let rc = SetNamedSecurityInfoW(
                dir_w.as_mut_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                p_dacl,
                std::ptr::null_mut(),
            );
            LocalFree(sd);
            if rc != ERROR_SUCCESS {
                return Err(format!("SetNamedSecurityInfoW(trusted_staging) failed: {rc}"));
            }
        }
        Ok(())
    }

    fn cleanup_staging_dir_entries(dir: &Path, remove_staged_installers: bool) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name == "agent" && path.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
                continue;
            }
            if !path.is_file() {
                continue;
            }
            let is_agent = name.starts_with("updater_agent") && name.ends_with(".exe");
            let is_installer = remove_staged_installers
                && (name.starts_with("remotocontrol-staged-")
                    || name.starts_with("remotocontrol-trusted-"))
                && name.ends_with(".exe");
            if is_agent || is_installer {
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    /// Cleans up stale `updater_agent*.exe` and leftover staged installers on service startup/apply.
    pub fn cleanup_stale_updater_artifacts(remove_untrusted_installers: bool) {
        cleanup_staging_dir_entries(&staging_dir(), remove_untrusted_installers);
        cleanup_staging_dir_entries(&trusted_staging_dir(), true);
    }

    /// Called at `--service` startup to enforce `trusted_staging` ACLs and clean stale artifacts.
    pub fn prepare_trusted_staging_and_cleanup() {
        let trusted = trusted_staging_dir();
        if let Err(e) = secure_trusted_staging_dir(&trusted) {
            log::error!("Failed to secure trusted_staging directory: {e}");
        }
        cleanup_stale_updater_artifacts(true);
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
    /// Eliminates LPE TOCTOU by copying the staged installer into `trusted_staging`
    /// (`SYSTEM`/`Administrators`-only DACL) BEFORE verifying SHA256 and spawning `updater_agent.exe`.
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

        // Security: reject symlinks and ensure staged installer resides inside our staging directory.
        let meta = std::fs::symlink_metadata(&installer_path)
            .map_err(|e| format!("installer metadata error: {e}"))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("Rejected non-regular staged installer".to_string());
        }
        let canon_stage = std::fs::canonicalize(&stage)
            .map_err(|e| format!("staging dir error: {e}"))?;
        let canon_inst = std::fs::canonicalize(&installer_path)
            .map_err(|e| format!("installer path error: {e}"))?;
        if !canon_inst.starts_with(&canon_stage) {
            return Err("Rejected staged installer outside staging directory".to_string());
        }

        // Security: verify Ed25519 manifest signature first.
        if !verify_manifest_signature(version, tag, exe_name, sha256, signature) {
            log::error!("SYSTEM service rejected update: invalid Ed25519 signature");
            return Err("Invalid Ed25519 signature".to_string());
        }

        // Security (LPE TOCTOU fix): lock trusted_staging to SYSTEM/Administrators only,
        // clean stale updater_agent*.exe artifacts, move/copy the installer into trusted_staging,
        // and verify SHA256 *only* on the locked copy inside trusted_staging.
        let trusted_stage = trusted_staging_dir();
        secure_trusted_staging_dir(&trusted_stage)?;
        cleanup_stale_updater_artifacts(false);

        let safe_ver: String = version
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
            .collect();
        let trusted_inst = trusted_stage.join(format!(
            "RemotoControl-trusted-{}-{}.exe",
            if safe_ver.is_empty() { "update" } else { &safe_ver },
            std::process::id()
        ));
        std::fs::copy(&canon_inst, &trusted_inst)
            .map_err(|e| format!("copy installer to trusted_staging failed: {e}"))?;
        let _ = std::fs::remove_file(&canon_inst);

        if !verify_file_sha256(&trusted_inst, sha256) {
            let _ = std::fs::remove_file(&trusted_inst);
            log::error!("SYSTEM service rejected update: SHA256 mismatch in trusted_staging");
            return Err("SHA256 mismatch".to_string());
        }

        let current_exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let install_dir = current_exe
            .parent()
            .ok_or_else(|| "missing install dir".to_string())?
            .to_path_buf();

        let canon_trusted_inst = std::fs::canonicalize(&trusted_inst).unwrap_or(trusted_inst);
        let clean_inst = strip_verbatim_prefix(&canon_trusted_inst);
        let clean_install_dir = strip_verbatim_prefix(&install_dir);

        // Stage `updater_agent.exe` strictly inside `trusted_staging` (never in user-writable `staging`).
        let standalone_updater = install_dir.join("remoto_updater.exe");
        let (agent_path, agent_work_dir) = if standalone_updater.exists() {
            let dst = trusted_stage.join("updater_agent.exe");
            let dst = if std::fs::copy(&standalone_updater, &dst).is_ok() {
                dst
            } else {
                let alt = trusted_stage.join(format!("updater_agent_{}.exe", std::process::id()));
                std::fs::copy(&standalone_updater, &alt)
                    .map_err(|e| format!("copy remoto_updater failed: {e}"))?;
                alt
            };
            (dst, trusted_stage.clone())
        } else {
            let agent_dir = trusted_stage.join("agent");
            std::fs::create_dir_all(&agent_dir)
                .map_err(|e| format!("create trusted agent dir failed: {e}"))?;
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
            "SYSTEM service launching out-of-process updater agent {:?} for v{} (session {}, trusted installer {})",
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
/// dispatches to SYSTEM service (0 UAC), waits for the service IPC ack, and schedules
/// a short deferred UI exit so the FFI/IPC response returns cleanly without mid-write severance.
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
        enum HandoffOutcome {
            Accepted,
            Rejected(String),
            TransportUnavailable(String),
        }

        let session_id = win::current_session_id();
        let staged_str = staged_installer.to_string_lossy().to_string();
        let outcome = match hbb_common::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Err(e) => HandoffOutcome::TransportUnavailable(e.to_string()),
            Ok(rt) => rt.block_on(async {
                let mut conn = match crate::ipc::connect_service(2000).await {
                    Ok(c) => c,
                    Err(e) => return HandoffOutcome::TransportUnavailable(format!("connect_service: {e}")),
                };
                if let Err(e) = conn
                    .send(&crate::ipc::Data::ApplySignedUpdate {
                        staged_installer: staged_str.clone(),
                        version: version.to_string(),
                        tag: tag.to_string(),
                        exe_name: exe_name.to_string(),
                        sha256: sha256.to_string(),
                        signature: signature_b64.to_string(),
                        session_id,
                    })
                    .await
                {
                    return HandoffOutcome::TransportUnavailable(format!("send ApplySignedUpdate: {e}"));
                }
                // Wait for SYSTEM service to complete trusted_staging verification & spawn updater_agent.
                match conn.next_timeout(15_000).await {
                    Ok(Some(crate::ipc::Data::Empty)) => HandoffOutcome::Accepted,
                    Ok(Some(crate::ipc::Data::SecurityConfigError(err))) => {
                        HandoffOutcome::Rejected(err)
                    }
                    Ok(Some(_)) => HandoffOutcome::Accepted,
                    Ok(None) => HandoffOutcome::TransportUnavailable(
                        "Service closed IPC channel before acknowledging ApplySignedUpdate"
                            .to_string(),
                    ),
                    Err(e) => HandoffOutcome::TransportUnavailable(format!(
                        "Timed out waiting for service update ack: {e}"
                    )),
                }
            }),
        };

        match outcome {
            HandoffOutcome::Accepted => {
                log::info!("Update accepted by SYSTEM service (0 UAC); scheduling deferred UI exit");
                std::thread::spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(180));
                    crate::remoto_lifecycle::terminate_self_now(0);
                });
                Ok(())
            }
            HandoffOutcome::Rejected(err) => {
                let _ = std::fs::remove_file(&staged_installer);
                Err(format!("SYSTEM service rejected update: {err}"))
            }
            HandoffOutcome::TransportUnavailable(e) => {
                log::warn!(
                    "SYSTEM service handoff unavailable ({e}); falling back to native ShellExecuteExW(runas)"
                );
                if !verify_file_sha256(&staged_installer, sha256) {
                    let _ = std::fs::remove_file(&staged_installer);
                    return Err("Staged installer SHA256 mismatch before UAC fallback".to_string());
                }
                win::fallback_shell_execute_runas(&staged_installer, &stage)?;
                std::thread::spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(180));
                    crate::remoto_lifecycle::terminate_self_now(0);
                });
                Ok(())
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
pub use win::{handle_service_apply_update, prepare_trusted_staging_and_cleanup};
