use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const APP_VERSION: &str = env!("REMOTO_APP_VERSION");
const LATEST_MANIFEST_URL: &str =
    "https://github.com/AdaSeraph/RemoteControl/releases/latest/download/latest.json";
const GITHUB_API_LATEST_URL: &str =
    "https://api.github.com/repos/AdaSeraph/RemoteControl/releases/latest";

#[derive(Debug, Clone, Default)]
pub struct UpdateConfig {
    pub manifest_url: String,
    pub github_token: String,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct UpdateInfo {
    pub version: String,
    pub tag: String,
    pub notes: String,
    pub download_url: String,
    pub sha256: Option<String>,
    pub published_at: String,
    /// When true, download uses GitHub Asset API (`Accept: application/octet-stream` + Bearer token)
    pub use_github_asset_api: bool,
}

#[derive(Debug, Clone)]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate,
    Available(UpdateInfo),
    Downloading {
        info: UpdateInfo,
        downloaded: u64,
        total: Option<u64>,
    },
    ReadyToRestart {
        info: UpdateInfo,
        staged_path: PathBuf,
    },
    Error(String),
}

#[derive(Debug, Deserialize)]
struct LatestManifest {
    version: String,
    #[serde(default)]
    tag: String,
    #[serde(default)]
    published_at: String,
    #[serde(default)]
    notes: String,
    download_url: String,
    #[serde(default)]
    sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    url: String,
    browser_download_url: String,
}

pub struct AutoUpdater {
    state: Arc<Mutex<UpdateState>>,
    config: Arc<Mutex<UpdateConfig>>,
    handle: tokio::runtime::Handle,
}

impl AutoUpdater {
    pub fn new(handle: tokio::runtime::Handle, initial_cfg: UpdateConfig) -> Self {
        Self {
            state: Arc::new(Mutex::new(UpdateState::Idle)),
            config: Arc::new(Mutex::new(initial_cfg)),
            handle,
        }
    }

    pub fn update_config(&self, cfg: UpdateConfig) {
        *self.config.lock().unwrap() = cfg;
    }

    pub fn state(&self) -> UpdateState {
        self.state.lock().unwrap().clone()
    }

    pub fn check_for_updates(&self, silent: bool) {
        {
            let mut st = self.state.lock().unwrap();
            if matches!(
                *st,
                UpdateState::Checking
                    | UpdateState::Downloading { .. }
                    | UpdateState::ReadyToRestart { .. }
            ) {
                return;
            }
            if !silent {
                *st = UpdateState::Checking;
            }
        }

        let state = self.state.clone();
        let cfg = self.config.lock().unwrap().clone();
        self.handle.spawn(async move {
            match fetch_latest_update(&cfg).await {
                Ok(info) => {
                    let mut st = state.lock().unwrap();
                    if is_newer(&info.version, APP_VERSION) {
                        tracing::info!(
                            "New version available: {} (current: {})",
                            info.version,
                            APP_VERSION
                        );
                        *st = UpdateState::Available(info);
                    } else if !silent {
                        *st = UpdateState::UpToDate;
                    }
                }
                Err(e) => {
                    tracing::warn!("Update check failed: {e:#}");
                    let mut st = state.lock().unwrap();
                    if silent {
                        if matches!(*st, UpdateState::Checking) {
                            *st = UpdateState::Idle;
                        }
                    } else {
                        *st = UpdateState::Error(format!("检查更新失败: {e}"));
                    }
                }
            }
        });
    }

    pub fn start_download(&self, info: UpdateInfo) {
        {
            let mut st = self.state.lock().unwrap();
            if matches!(
                *st,
                UpdateState::Downloading { .. } | UpdateState::ReadyToRestart { .. }
            ) {
                return;
            }
            *st = UpdateState::Downloading {
                info: info.clone(),
                downloaded: 0,
                total: None,
            };
        }

        let state = self.state.clone();
        let cfg = self.config.lock().unwrap().clone();
        self.handle.spawn(async move {
            match download_and_verify(&info, &cfg, &state).await {
                Ok(staged_path) => {
                    let mut st = state.lock().unwrap();
                    *st = UpdateState::ReadyToRestart { info, staged_path };
                }
                Err(e) => {
                    tracing::error!("Update download failed: {e:#}");
                    let mut st = state.lock().unwrap();
                    *st = UpdateState::Error(format!("下载更新失败: {e}"));
                }
            }
        });
    }

    /// Swaps the current running `.exe` with the verified staged binary and spawns the new process
    /// with `--wait-pid <current_pid>`. Caller should immediately exit cleanly after `Ok(())`.
    pub fn apply_update_and_spawn_new(&self) -> Result<()> {
        let staged_path = {
            let st = self.state.lock().unwrap();
            match &*st {
                UpdateState::ReadyToRestart { staged_path, .. } => staged_path.clone(),
                _ => bail!("当前没有已就绪的更新包"),
            }
        };

        if !staged_path.exists() {
            bail!("更新临时文件不存在: {}", staged_path.display());
        }

        let current_exe = std::env::current_exe().context("无法获取当前程序路径")?;
        let backup_exe = append_suffix(&current_exe, ".old");

        if backup_exe.exists() {
            let _ = std::fs::remove_file(&backup_exe);
        }

        std::fs::rename(&current_exe, &backup_exe).with_context(|| {
            format!(
                "无法备份当前程序 {} -> {}",
                current_exe.display(),
                backup_exe.display()
            )
        })?;

        if let Err(e) = std::fs::rename(&staged_path, &current_exe) {
            let _ = std::fs::rename(&backup_exe, &current_exe);
            return Err(e).with_context(|| {
                format!(
                    "无法替换程序 {} -> {}",
                    staged_path.display(),
                    current_exe.display()
                )
            });
        }

        let mut cmd = std::process::Command::new(&current_exe);
        cmd.arg("--wait-pid").arg(std::process::id().to_string());
        cmd.spawn()
            .with_context(|| format!("启动新版本失败: {}", current_exe.display()))?;

        Ok(())
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn build_http_client(timeout_secs: u64) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(format!("RemotoControl/{APP_VERSION}"))
        .timeout(Duration::from_secs(timeout_secs))
        .build()
        .context("创建 HTTP 客户端失败")
}

async fn fetch_manifest_url(client: &reqwest::Client, url: &str) -> Result<UpdateInfo> {
    let resp = client.get(url).send().await.context("连接更新源失败")?;
    if !resp.status().is_success() {
        bail!("更新源返回状态码 {}", resp.status());
    }
    let manifest: LatestManifest = resp.json().await.context("解析 latest.json 失败")?;
    let version = manifest.version.trim().trim_start_matches('v').to_string();
    let tag = if manifest.tag.is_empty() {
        format!("v{version}")
    } else {
        manifest.tag
    };
    Ok(UpdateInfo {
        version,
        tag,
        notes: manifest.notes,
        download_url: manifest.download_url,
        sha256: manifest.sha256.filter(|s| !s.trim().is_empty()),
        published_at: manifest.published_at,
        use_github_asset_api: false,
    })
}

async fn fetch_latest_update(cfg: &UpdateConfig) -> Result<UpdateInfo> {
    let client = build_http_client(15)?;
    let custom_url = cfg.manifest_url.trim();
    let token = cfg.github_token.trim();

    // 1. Custom self-hosted / mirror update manifest URL (fastest in China & works for private repos!)
    if !custom_url.is_empty() {
        return fetch_manifest_url(&client, custom_url).await;
    }

    // 2. Public GitHub Releases direct static manifest (only when no private token is configured)
    if token.is_empty()
        && let Ok(info) = fetch_manifest_url(&client, LATEST_MANIFEST_URL).await
    {
        return Ok(info);
    }

    // 3. GitHub Releases REST API (supports both public repos and private repos with Bearer token)
    let mut req = client
        .get(GITHUB_API_LATEST_URL)
        .header("Accept", "application/vnd.github+json");
    if !token.is_empty() {
        req = req.header("Authorization", format!("Bearer {token}"));
    }
    let resp = req.send().await.context("连接 GitHub 失败")?;

    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        if token.is_empty() {
            bail!("GitHub 返回 404（仓库为私有或无公开 Release）：请将仓库设为 Public，或在下方填写 GitHub Token / 自建更新源");
        } else {
            bail!("GitHub 返回 404：请检查 Token 是否具备 repo 读取权限，或仓库是否已有 Release");
        }
    }
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        bail!("GitHub Token 无效或已过期 (401)");
    }
    if !resp.status().is_success() {
        bail!("GitHub 返回状态码 {}", resp.status());
    }

    let release: GitHubRelease = resp.json().await.context("解析 GitHub Release 失败")?;
    let exe_asset = release
        .assets
        .iter()
        .find(|a| a.name.to_ascii_lowercase().ends_with(".exe"))
        .context("最新 Release 中未找到 .exe 安装包")?;

    // If latest.json exists in the release, try fetching its SHA-256 (even for private repos via Asset API!)
    let mut sha256: Option<String> = None;
    let mut notes = release.body.unwrap_or_default();
    if let Some(manifest_asset) = release.assets.iter().find(|a| a.name == "latest.json") {
        let mut mreq = client.get(if token.is_empty() {
            &manifest_asset.browser_download_url
        } else {
            &manifest_asset.url
        });
        if !token.is_empty() {
            mreq = mreq
                .header("Authorization", format!("Bearer {token}"))
                .header("Accept", "application/octet-stream");
        }
        if let Ok(mresp) = mreq.send().await
            && mresp.status().is_success()
            && let Ok(m) = mresp.json::<LatestManifest>().await
        {
            sha256 = m.sha256.filter(|s| !s.trim().is_empty());
            if !m.notes.trim().is_empty() {
                notes = m.notes;
            }
        }
    }

    let version = release
        .tag_name
        .trim()
        .trim_start_matches('v')
        .to_string();
    let use_asset_api = !token.is_empty();

    Ok(UpdateInfo {
        version,
        tag: release.tag_name,
        notes,
        download_url: if use_asset_api {
            exe_asset.url.clone()
        } else {
            exe_asset.browser_download_url.clone()
        },
        sha256,
        published_at: release.published_at.unwrap_or_default(),
        use_github_asset_api: use_asset_api,
    })
}

async fn download_and_verify(
    info: &UpdateInfo,
    cfg: &UpdateConfig,
    state: &Arc<Mutex<UpdateState>>,
) -> Result<PathBuf> {
    let client = build_http_client(300)?;
    let mut req = client.get(&info.download_url);
    let token = cfg.github_token.trim();
    if info.use_github_asset_api && !token.is_empty() {
        req = req
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/octet-stream");
    }
    let resp = req.send().await.context("下载请求失败")?;

    if !resp.status().is_success() {
        bail!("下载返回状态码 {}", resp.status());
    }

    let total = resp.content_length();
    let current_exe = std::env::current_exe().context("无法获取当前程序路径")?;
    let staged_path = append_suffix(&current_exe, ".new");

    if staged_path.exists() {
        let _ = std::fs::remove_file(&staged_path);
    }

    let mut file = tokio::fs::File::create(&staged_path)
        .await
        .with_context(|| format!("无法创建临时文件 {}", staged_path.display()))?;

    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut stream = resp.bytes_stream();

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.context("读取下载数据流失败")?;
        hasher.update(&chunk);
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
            .await
            .context("写入临时文件失败")?;
        downloaded += chunk.len() as u64;

        let mut st = state.lock().unwrap();
        *st = UpdateState::Downloading {
            info: info.clone(),
            downloaded,
            total,
        };
    }

    tokio::io::AsyncWriteExt::flush(&mut file).await?;
    drop(file);

    if let Some(expected) = &info.sha256 {
        let actual_hex: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if !actual_hex.eq_ignore_ascii_case(expected.trim()) {
            let _ = std::fs::remove_file(&staged_path);
            bail!(
                "SHA-256 校验失败 (期望 {}, 实际 {})",
                expected.trim(),
                actual_hex
            );
        }
    }

    Ok(staged_path)
}

/// Called at the very start of `main()`, before acquiring the single-instance mutex.
/// Waits for the previous process to exit when launched via `--wait-pid <pid>`,
/// and cleans up leftover `.old` / `.new` update files.
pub fn handle_startup_update_cleanup() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(pos) = args.iter().position(|a| a == "--wait-pid")
        && let Some(pid_str) = args.get(pos + 1)
        && let Ok(pid) = pid_str.parse::<u32>()
    {
        wait_for_process_exit(pid, 10_000);
    }

    if let Ok(current_exe) = std::env::current_exe() {
        let old_path = append_suffix(&current_exe, ".old");
        if old_path.exists() {
            for _ in 0..5 {
                if std::fs::remove_file(&old_path).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        let new_path = append_suffix(&current_exe, ".new");
        if new_path.exists() {
            let _ = std::fs::remove_file(&new_path);
        }
    }
}

#[cfg(windows)]
fn wait_for_process_exit(pid: u32, timeout_ms: u32) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    unsafe {
        if let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            let _ = WaitForSingleObject(handle, timeout_ms);
            let _ = CloseHandle(handle);
        }
    }
}

#[cfg(not(windows))]
fn wait_for_process_exit(_pid: u32, _timeout_ms: u32) {}

fn parse_version(v: &str) -> Vec<u64> {
    v.trim()
        .trim_start_matches(['v', 'V'])
        .split(['-', '+'])
        .next()
        .unwrap_or("")
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

pub fn is_newer(remote: &str, local: &str) -> bool {
    let r = parse_version(remote);
    let l = parse_version(local);
    let len = r.len().max(l.len());
    for i in 0..len {
        let rv = r.get(i).copied().unwrap_or(0);
        let lv = l.get(i).copied().unwrap_or(0);
        if rv != lv {
            return rv > lv;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_version_comparison() {
        assert!(is_newer("2.2.1", "2.2.0"));
        assert!(is_newer("v2.2.10", "2.2.2"));
        assert!(is_newer("2.3.0", "2.2.99"));
        assert!(is_newer("3.0.0", "2.9.9"));
        assert!(!is_newer("2.2.0", "2.2.0"));
        assert!(!is_newer("v2.2.0", "2.2.0"));
        assert!(!is_newer("2.1.9", "2.2.0"));
    }
}
