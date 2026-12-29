//! Background update checks, verified downloads, and platform installation.

#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(any(target_os = "windows", test))]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub mod windows;

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
pub use posthaste_core::update::cleanup_stale_update_dirs;
use posthaste_core::update::{
    UpdateAsset, UpdateAssetKind, UpdateError, UpdateManifest, UpdatePlatform,
    create_update_temp_dir, is_newer, select_asset, verify_asset_summary, verify_manifest_with_key,
};
use sha2::{Digest as _, Sha256};

/// Delay before the first automatic update check after startup.
pub const STARTUP_CHECK_DELAY: Duration = Duration::from_secs(3);
/// Log reason used when flushing documents before a platform installer starts.
pub const INSTALL_FLUSH_REASON: &str = "installing an update";
/// Minimum interval between successful scheduled checks within one session.
pub const SCHEDULED_CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// User-visible state of the updater.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available {
        version: String,
        notes_url: String,
    },
    Downloading {
        version: String,
        downloaded: u64,
        total: u64,
    },
    Installing {
        version: String,
    },
    Failed {
        message: String,
    },
}

/// Session-only updater state owned by `AppState`.
#[derive(Debug, Clone, Default)]
pub struct UpdateState {
    pub status: UpdateStatus,
    pub manifest: Option<UpdateManifest>,
    pub asset: Option<UpdateAsset>,
    pub download_path: Option<PathBuf>,
    pub last_scheduled_check: Option<Instant>,
    pub check_in_flight: bool,
    pub download_in_flight: bool,
    pub install_in_flight: bool,
    pub generation: u64,
}

impl UpdateState {
    pub fn is_busy(&self) -> bool {
        self.check_in_flight || self.download_in_flight || self.install_in_flight
    }

    /// Whether a scheduled automatic check should run at `now`.
    pub fn should_scheduled_check(&self, auto_check: bool, now: Instant) -> bool {
        if !auto_check || self.is_busy() {
            return false;
        }
        self.last_scheduled_check
            .is_none_or(|last| now.saturating_duration_since(last) >= SCHEDULED_CHECK_INTERVAL)
    }

    /// Starts a check, returning its generation. Manual checks bypass both the
    /// preference and the 24-hour throttle.
    pub fn begin_check(&mut self, manual: bool, auto_check: bool, now: Instant) -> Option<u64> {
        if !manual && !self.should_scheduled_check(auto_check, now) {
            return None;
        }
        if self.is_busy() {
            return None;
        }
        if !manual {
            self.last_scheduled_check = Some(now);
        }
        self.generation = self.generation.wrapping_add(1);
        self.check_in_flight = true;
        self.manifest = None;
        self.asset = None;
        self.download_path = None;
        self.status = UpdateStatus::Checking;
        Some(self.generation)
    }

    /// Applies a completed check result, ignoring stale generations.
    pub fn finish_check(
        &mut self,
        generation: u64,
        result: Result<UpdateManifest, UpdateCheckFailure>,
        current: &str,
        skipped: Option<&str>,
        manual: bool,
        select: impl FnOnce(&UpdateManifest) -> Option<UpdateAsset>,
    ) {
        if generation != self.generation || !self.check_in_flight {
            return;
        }
        self.check_in_flight = false;
        match result {
            Ok(manifest) => match is_newer(&manifest.version, current) {
                Ok(true) => {
                    if !manual && skipped == Some(manifest.version.as_str()) {
                        self.status = UpdateStatus::Idle;
                        return;
                    }
                    let Some(asset) = select(&manifest) else {
                        self.status = if manual {
                            UpdateStatus::Failed {
                                message: UpdateError::MissingAsset.to_string(),
                            }
                        } else {
                            UpdateStatus::Idle
                        };
                        return;
                    };
                    self.status = UpdateStatus::Available {
                        version: manifest.version.clone(),
                        notes_url: manifest.notes_url.clone(),
                    };
                    self.manifest = Some(manifest);
                    self.asset = Some(asset);
                }
                Ok(false) => {
                    self.status = if manual {
                        UpdateStatus::UpToDate
                    } else {
                        UpdateStatus::Idle
                    };
                }
                Err(error) => {
                    self.status = check_failure_status(error.to_string(), manual);
                }
            },
            Err(error) => {
                self.status = check_failure_status(error.to_string(), manual);
            }
        }
    }

    /// Starts downloading the selected asset for the available manifest.
    pub fn begin_download(&mut self) -> Option<u64> {
        if self.is_busy() {
            return None;
        }
        let asset = self.asset.clone()?;
        let manifest = self.manifest.as_ref()?;
        self.generation = self.generation.wrapping_add(1);
        self.download_in_flight = true;
        self.download_path = None;
        self.status = UpdateStatus::Downloading {
            version: manifest.version.clone(),
            downloaded: 0,
            total: asset.size,
        };
        Some(self.generation)
    }

    pub fn apply_download_progress(&mut self, generation: u64, downloaded: u64, total: u64) {
        if generation != self.generation || !self.download_in_flight {
            return;
        }
        self.status = UpdateStatus::Downloading {
            version: self
                .manifest
                .as_ref()
                .map(|manifest| manifest.version.clone())
                .unwrap_or_default(),
            downloaded: downloaded.min(total),
            total,
        };
    }

    pub fn finish_download(&mut self, generation: u64, result: Result<PathBuf, String>) {
        if generation != self.generation || !self.download_in_flight {
            return;
        }
        self.download_in_flight = false;
        match result {
            Ok(path) => {
                self.download_path = Some(path);
                if let Some(manifest) = self.manifest.as_ref() {
                    self.status = UpdateStatus::Installing {
                        version: manifest.version.clone(),
                    };
                }
            }
            Err(message) => {
                self.status = UpdateStatus::Failed { message };
            }
        }
    }

    pub fn begin_install(&mut self) -> bool {
        if self.install_in_flight || self.download_path.is_none() || self.asset.is_none() {
            return false;
        }
        self.install_in_flight = true;
        if let Some(manifest) = self.manifest.as_ref() {
            self.status = UpdateStatus::Installing {
                version: manifest.version.clone(),
            };
        }
        true
    }

    pub fn install_failed(&mut self, message: String) {
        self.install_in_flight = false;
        self.status = UpdateStatus::Failed { message };
    }

    /// Dismisses the current update offer/result without changing preferences.
    pub fn later(&mut self) {
        if !self.is_busy() {
            self.status = UpdateStatus::Idle;
        }
    }

    /// Skips this version and clears the visible offer.
    pub fn skip(&mut self) {
        if !self.is_busy() {
            self.manifest = None;
            self.asset = None;
            self.download_path = None;
            self.status = UpdateStatus::Idle;
        }
    }
}

fn check_failure_status(message: String, manual: bool) -> UpdateStatus {
    if manual {
        UpdateStatus::Failed { message }
    } else {
        UpdateStatus::Idle
    }
}

/// Failure while fetching or validating the update manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckFailure {
    Network(String),
    Verification(UpdateError),
}

impl fmt::Display for UpdateCheckFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Network(message) => write!(f, "{message}"),
            Self::Verification(error) => error.fmt(f),
        }
    }
}

/// The platform asset selected for this running copy.
pub fn current_platform_asset_kind() -> Option<(UpdatePlatform, &'static str, UpdateAssetKind)> {
    #[cfg(target_os = "windows")]
    {
        let exe = std::env::current_exe().ok()?;
        let kind = match windows::detect_copy(&exe) {
            windows::WindowsCopy::Installed { .. } => UpdateAssetKind::Installer,
            windows::WindowsCopy::Portable { .. } => UpdateAssetKind::Portable,
        };
        return Some((UpdatePlatform::Windows, "x86_64", kind));
    }
    #[cfg(target_os = "macos")]
    {
        return Some((UpdatePlatform::Macos, "universal", UpdateAssetKind::AppZip));
    }
    #[allow(unreachable_code)]
    None
}

/// Selects the asset matching this platform and copy form.
pub fn select_current_asset(manifest: &UpdateManifest) -> Option<UpdateAsset> {
    let (platform, arch, kind) = current_platform_asset_kind()?;
    select_asset(manifest, platform, arch, kind).cloned()
}

/// Progress/finish event sent from a background download task.
#[derive(Debug, Clone)]
pub enum DownloadEvent {
    Progress(u64, u64),
    Finished(Result<PathBuf, String>),
}

/// A verified update prepared by the current platform helper.
pub enum PreparedInstall {
    #[cfg(target_os = "windows")]
    Windows(windows::PreparedWindowsUpdate),
    #[cfg(target_os = "macos")]
    Mac(macos::PreparedMacUpdate),
}

impl PreparedInstall {
    /// Launches the post-exit install helper. State must be flushed and the app
    /// must exit after this returns `Ok`.
    pub fn launch(&self, home: &Path) -> Result<(), String> {
        #[cfg(not(target_os = "windows"))]
        let _ = home;
        match self {
            #[cfg(target_os = "windows")]
            Self::Windows(prepared) => windows::launch(prepared, home),
            #[cfg(target_os = "macos")]
            Self::Mac(prepared) => macos::launch(prepared).map(|_| ()),
            #[allow(unreachable_patterns)]
            _ => Err("automatic installation is not supported on this platform".to_owned()),
        }
    }
}

/// Validates and prepares the downloaded asset for the running platform.
pub fn prepare_current_install(
    asset: &UpdateAsset,
    downloaded: &Path,
    version: &str,
    home: &Path,
) -> Result<PreparedInstall, String> {
    #[cfg(target_os = "windows")]
    {
        return windows::prepare(asset, downloaded, version, home).map(PreparedInstall::Windows);
    }
    #[cfg(target_os = "macos")]
    {
        if asset.kind != UpdateAssetKind::AppZip {
            return Err("update asset is not a macOS application archive".to_owned());
        }
        return macos::prepare(downloaded, version, home)
            .map(PreparedInstall::Mac)
            .map_err(|error| error.to_string());
    }
    #[allow(unreachable_code)]
    {
        let _ = (asset, downloaded, version, home);
        Err("automatic installation is not supported on this platform".to_owned())
    }
}

/// Builds the HTTP client used by update checks and downloads.
pub fn http_client() -> Result<reqwest::Client, UpdateCheckFailure> {
    reqwest::Client::builder()
        .user_agent(concat!("Posthaste/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|error| UpdateCheckFailure::Network(error.to_string()))
}

/// Fetches and verifies the manifest and its detached signature.
pub async fn fetch_manifest(
    client: &reqwest::Client,
    manifest_url: &str,
    signature_url: &str,
    public_key_base64: &str,
) -> Result<UpdateManifest, UpdateCheckFailure> {
    let manifest = client
        .get(manifest_url)
        .send()
        .await
        .map_err(|error| UpdateCheckFailure::Network(error.to_string()))?
        .error_for_status()
        .map_err(|error| UpdateCheckFailure::Network(error.to_string()))?
        .bytes()
        .await
        .map_err(|error| UpdateCheckFailure::Network(error.to_string()))?;
    let signature = client
        .get(signature_url)
        .send()
        .await
        .map_err(|error| UpdateCheckFailure::Network(error.to_string()))?
        .error_for_status()
        .map_err(|error| UpdateCheckFailure::Network(error.to_string()))?
        .bytes()
        .await
        .map_err(|error| UpdateCheckFailure::Network(error.to_string()))?;
    verify_manifest_with_key(&manifest, &signature, public_key_base64)
        .map_err(UpdateCheckFailure::Verification)
}

/// Downloads `asset` into a unique temporary directory, emitting progress as
/// `(downloaded, total)` and verifying the manifest size and SHA-256 before
/// keeping the file. Failures remove the temporary directory.
pub async fn download_asset(
    client: &reqwest::Client,
    asset: &UpdateAsset,
    temp_base: &Path,
    progress: Option<async_channel::Sender<DownloadEvent>>,
) -> Result<PathBuf, String> {
    let response = client
        .get(&asset.url)
        .send()
        .await
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| error.to_string())?;
    let total = response.content_length().unwrap_or(asset.size);
    let dir = create_update_temp_dir(temp_base).map_err(|error| error.to_string())?;
    let name = asset
        .url
        .rsplit('/')
        .next()
        .filter(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        })
        .unwrap_or("posthaste-update.bin");
    let path = dir.path().join(name);
    let mut file = tokio::fs::File::create(&path)
        .await
        .map_err(|error| error.to_string())?;
    use tokio::io::AsyncWriteExt as _;
    let mut stream = response.bytes_stream();
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| error.to_string())?;
        file.write_all(&chunk)
            .await
            .map_err(|error| error.to_string())?;
        hasher.update(&chunk);
        size += chunk.len() as u64;
        if let Some(sender) = progress.as_ref() {
            let _ = sender.try_send(DownloadEvent::Progress(
                size.min(total.max(asset.size)),
                total.max(asset.size),
            ));
        }
    }
    file.flush().await.map_err(|error| error.to_string())?;
    drop(file);
    let digest = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    verify_asset_summary(asset, size, &digest).map_err(|error| error.to_string())?;
    let _ = dir.keep();
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use posthaste_core::update::{UpdateAssetKind, UpdatePlatform};

    fn manifest(version: &str) -> UpdateManifest {
        UpdateManifest {
            schema: 1,
            version: version.to_owned(),
            published_at: "2026-12-26T12:00:00Z".to_owned(),
            notes_url: format!("https://github.com/Moler1995/posthaste/releases/tag/v{version}"),
            assets: vec![UpdateAsset {
                platform: UpdatePlatform::Macos,
                arch: "universal".to_owned(),
                kind: UpdateAssetKind::AppZip,
                url: format!(
                    "https://github.com/Moler1995/posthaste/releases/download/v{version}/posthaste-{version}-macos-universal.zip"
                ),
                sha256: "a".repeat(64),
                size: 10,
            }],
        }
    }

    fn mac_asset(manifest: &UpdateManifest) -> Option<UpdateAsset> {
        Some(manifest.assets[0].clone())
    }

    #[test]
    fn scheduled_checks_are_throttled_and_manual_checks_bypass() {
        let mut state = UpdateState::default();
        let now = Instant::now();
        assert!(state.should_scheduled_check(true, now));
        let generation = state.begin_check(false, true, now).expect("first check");
        state.finish_check(
            generation,
            Ok(manifest("0.3.0")),
            "0.2.0",
            None,
            false,
            mac_asset,
        );
        assert!(matches!(state.status, UpdateStatus::Available { .. }));
        assert!(!state.should_scheduled_check(true, now + Duration::from_secs(60)));
        assert!(state.should_scheduled_check(true, now + SCHEDULED_CHECK_INTERVAL));
        assert!(
            state
                .begin_check(false, true, now + Duration::from_secs(60))
                .is_none()
        );
        assert!(
            state
                .begin_check(true, true, now + Duration::from_secs(60))
                .is_some()
        );
    }

    #[test]
    fn automatic_check_failure_is_quiet_but_manual_marks_failure() {
        let mut state = UpdateState::default();
        let generation = state
            .begin_check(false, true, Instant::now())
            .expect("auto");
        state.finish_check(
            generation,
            Err(UpdateCheckFailure::Network("offline".to_owned())),
            "0.2.0",
            None,
            false,
            mac_asset,
        );
        assert_eq!(
            state.status,
            UpdateStatus::Idle,
            "background failures stay quiet"
        );
        state.status = UpdateStatus::Idle;
        let generation = state
            .begin_check(true, false, Instant::now())
            .expect("manual");
        state.finish_check(
            generation,
            Ok(manifest("0.3.0")),
            "0.2.0",
            Some("0.3.0"),
            true,
            mac_asset,
        );
        assert!(matches!(state.status, UpdateStatus::Available { .. }));
    }

    #[test]
    fn skipped_version_is_suppressed_for_auto_and_reported_manually() {
        let mut state = UpdateState::default();
        let generation = state
            .begin_check(false, true, Instant::now())
            .expect("auto");
        state.finish_check(
            generation,
            Ok(manifest("0.3.0")),
            "0.2.0",
            Some("0.3.0"),
            false,
            mac_asset,
        );
        assert_eq!(state.status, UpdateStatus::Idle);
        let generation = state
            .begin_check(true, true, Instant::now())
            .expect("manual");
        state.finish_check(
            generation,
            Ok(manifest("0.3.0")),
            "0.2.0",
            Some("0.3.0"),
            true,
            mac_asset,
        );
        assert!(matches!(state.status, UpdateStatus::Available { .. }));
    }

    #[test]
    fn up_to_date_and_older_versions_do_not_offer_update() {
        let mut state = UpdateState::default();
        let generation = state
            .begin_check(true, true, Instant::now())
            .expect("manual");
        state.finish_check(
            generation,
            Ok(manifest("0.2.0")),
            "0.2.0",
            None,
            true,
            mac_asset,
        );
        assert_eq!(state.status, UpdateStatus::UpToDate);
        state.status = UpdateStatus::Idle;
        let generation = state
            .begin_check(false, true, Instant::now())
            .expect("auto");
        state.finish_check(
            generation,
            Ok(manifest("0.1.9")),
            "0.2.0",
            None,
            false,
            mac_asset,
        );
        assert_eq!(state.status, UpdateStatus::Idle);
    }

    async fn serve_sequence(responses: Vec<Vec<u8>>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            for body in responses {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
                let mut buffer = [0u8; 4096];
                let _ = socket.read(&mut buffer).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn verified_download_is_kept_and_corrupted_download_is_removed() {
        use posthaste_core::update::sha256_hex;
        let base = tempfile::tempdir().expect("temp base");
        let payload = b"verified update bytes".to_vec();
        let url = serve_sequence(vec![payload.clone()]).await;
        let asset = UpdateAsset {
            platform: UpdatePlatform::Macos,
            arch: "universal".to_owned(),
            kind: UpdateAssetKind::AppZip,
            url,
            sha256: sha256_hex(&payload),
            size: payload.len() as u64,
        };
        let client = http_client().expect("client");
        let (events_tx, events_rx) = async_channel::unbounded();
        let path = download_asset(&client, &asset, base.path(), Some(events_tx))
            .await
            .expect("download");
        assert_eq!(std::fs::read(&path).expect("bytes"), payload);
        assert!(matches!(
            events_rx.recv().await,
            Ok(DownloadEvent::Progress(..))
        ));
        assert!(path.is_file());

        let bad_base = tempfile::tempdir().expect("bad base");
        let bad_url = serve_sequence(vec![b"corrupted".to_vec()]).await;
        let bad_asset = UpdateAsset {
            url: bad_url,
            sha256: sha256_hex(&payload),
            ..asset
        };
        let error = download_asset(&client, &bad_asset, bad_base.path(), None)
            .await
            .expect_err("corrupted download is rejected");
        assert!(
            error.contains("digest") || error.contains("match"),
            "{error}"
        );
        assert_eq!(
            std::fs::read_dir(bad_base.path()).expect("read").count(),
            0,
            "failed download removes its temporary directory"
        );
    }

    #[tokio::test]
    async fn fetch_manifest_verifies_exact_bytes() {
        let manifest = br#"{"schema":1,"version":"0.3.0","published_at":"2026-12-26T12:00:00Z","notes_url":"https://github.com/Moler1995/posthaste/releases/tag/v0.3.0","assets":[{"platform":"windows","arch":"x86_64","kind":"installer","url":"https://github.com/Moler1995/posthaste/releases/download/v0.3.0/posthaste-0.3.0-windows-x86_64-setup.exe","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","size":100},{"platform":"windows","arch":"x86_64","kind":"portable","url":"https://github.com/Moler1995/posthaste/releases/download/v0.3.0/posthaste-0.3.0-windows-x86_64.zip","sha256":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","size":101},{"platform":"macos","arch":"universal","kind":"app_zip","url":"https://github.com/Moler1995/posthaste/releases/download/v0.3.0/posthaste-0.3.0-macos-universal.zip","sha256":"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc","size":102}]}"#;
        use base64::Engine as _;
        let signature = base64::engine::general_purpose::STANDARD
            .decode("/qRiW9jkbz5tFgvjxjlw81/idV4DBYMye6L7KbjVXtf4MIIweeL8o+nADRiLlTLDzC4hjBzyQm4heuSuXb8HDQ==")
            .expect("signature");
        let key = posthaste_core::update::UPDATE_PUBLIC_KEY_BASE64;
        let base = serve_sequence(vec![manifest.to_vec(), signature.clone()]).await;
        let client = http_client().expect("client");
        let verified = fetch_manifest(
            &client,
            &format!("{base}/update-manifest.json"),
            &format!("{base}/update-manifest.sig"),
            key,
        )
        .await
        .expect("verified manifest");
        assert_eq!(verified.version, "0.3.0");

        let tampered_base = serve_sequence(vec![b"{\"schema\":1}".to_vec(), signature]).await;
        let failed = fetch_manifest(
            &client,
            &format!("{tampered_base}/update-manifest.json"),
            &format!("{tampered_base}/update-manifest.sig"),
            key,
        )
        .await
        .expect_err("tampered manifest is rejected");
        assert!(failed.to_string().contains("signature"));
    }

    #[test]
    fn one_operation_at_a_time_and_stale_generations_are_ignored() {
        let mut state = UpdateState::default();
        let first = state
            .begin_check(false, true, Instant::now())
            .expect("first");
        assert!(state.begin_check(true, true, Instant::now()).is_none());
        state.finish_check(
            first,
            Ok(manifest("0.3.0")),
            "0.2.0",
            None,
            false,
            mac_asset,
        );
        let download = state.begin_download().expect("download");
        assert!(state.begin_check(true, true, Instant::now()).is_none());
        state.apply_download_progress(download + 1, 5, 10);
        assert!(matches!(state.status, UpdateStatus::Downloading { .. }));
        state.finish_download(download, Err("network".to_owned()));
        assert!(matches!(state.status, UpdateStatus::Failed { .. }));
    }
}
