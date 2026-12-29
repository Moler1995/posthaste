//! Signed update manifests, asset verification, and platform-independent
//! update state types.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use ring::signature::{ED25519, UnparsedPublicKey};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;

/// Repository update-manifest endpoint for the latest stable release.
pub const UPDATE_MANIFEST_URL: &str =
    "https://github.com/Moler1995/posthaste/releases/latest/download/update-manifest.json";
/// Repository detached-signature endpoint paired with the manifest.
pub const UPDATE_SIGNATURE_URL: &str =
    "https://github.com/Moler1995/posthaste/releases/latest/download/update-manifest.sig";
/// Base64 raw Ed25519 public key compiled into the app.
pub const UPDATE_PUBLIC_KEY_BASE64: &str = "7Np+gKGHvO4N8NP8PN0fqK9UJs51W1FSt/eJ5ONBicI=";
/// Manifest schema version this build understands.
pub const UPDATE_MANIFEST_SCHEMA: u32 = 1;

const RELEASE_DOWNLOAD_BASE: &str = "https://github.com/Moler1995/posthaste/releases/download/";
const RELEASE_TAG_BASE: &str = "https://github.com/Moler1995/posthaste/releases/tag/";

/// Platform named by an update asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdatePlatform {
    Windows,
    Macos,
}

/// Installation kind of an update asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateAssetKind {
    Installer,
    Portable,
    AppZip,
}

/// One platform asset listed in a signed update manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateAsset {
    pub platform: UpdatePlatform,
    pub arch: String,
    pub kind: UpdateAssetKind,
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

/// The parsed, verified update manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    pub schema: u32,
    pub version: String,
    pub published_at: String,
    pub notes_url: String,
    pub assets: Vec<UpdateAsset>,
}

/// Failures verifying a manifest or downloaded asset.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpdateError {
    #[error("update manifest is malformed: {0}")]
    MalformedManifest(String),
    #[error("update manifest signature is invalid")]
    InvalidSignature,
    #[error("update manifest schema {0} is not supported")]
    UnsupportedSchema(u32),
    #[error("update version is invalid: {0}")]
    InvalidVersion(String),
    #[error("no update asset is available for this platform")]
    MissingAsset,
    #[error("update asset URL is not a trusted release URL")]
    InvalidAssetUrl,
    #[error("update asset digest or size does not match the manifest")]
    AssetMismatch,
}

/// Outcome stored by the post-exit installer helper and read on next launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UpdateResultOutcome {
    Success,
    Failed { message: String },
}

/// Marker written after an out-of-process install attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateResultMarker {
    pub version: String,
    #[serde(flatten)]
    pub outcome: UpdateResultOutcome,
}

/// File name of the post-exit result marker inside the updates directory.
pub const UPDATE_RESULT_FILE: &str = "update-result.json";
/// Prefix used for unique update temporary directories.
pub const UPDATE_TEMP_PREFIX: &str = "posthaste-update-";

/// Path of the per-user result marker.
pub fn result_marker_path(home: &Path) -> PathBuf {
    home.join("updates").join(UPDATE_RESULT_FILE)
}

/// Writes the result marker atomically.
pub fn write_result_marker(home: &Path, marker: &UpdateResultMarker) -> io::Result<()> {
    let path = result_marker_path(home);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec(marker).map_err(io::Error::other)?;
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, &path)
}

/// Reads and removes the result marker; malformed leftovers are discarded.
pub fn take_result_marker(home: &Path) -> Option<UpdateResultMarker> {
    let path = result_marker_path(home);
    let bytes = fs::read(&path).ok()?;
    let _ = fs::remove_file(&path);
    serde_json::from_slice(&bytes).ok()
}

/// Creates a uniquely named update temporary directory below `base`.
pub fn create_update_temp_dir(base: &Path) -> io::Result<TempDir> {
    fs::create_dir_all(base)?;
    tempfile::Builder::new()
        .prefix(UPDATE_TEMP_PREFIX)
        .tempdir_in(base)
}

/// Removes stale update temporary directories left below `base`.
pub fn cleanup_stale_update_dirs(base: &Path) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(UPDATE_TEMP_PREFIX) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Verifies the detached Ed25519 signature over the exact manifest bytes with
/// the production public key, then validates and returns the manifest.
pub fn verify_manifest(bytes: &[u8], signature: &[u8]) -> Result<UpdateManifest, UpdateError> {
    verify_manifest_with_key(bytes, signature, UPDATE_PUBLIC_KEY_BASE64)
}

/// Like [`verify_manifest`] with an explicit base64 raw Ed25519 public key.
pub fn verify_manifest_with_key(
    bytes: &[u8],
    signature: &[u8],
    public_key_base64: &str,
) -> Result<UpdateManifest, UpdateError> {
    let key = base64::engine::general_purpose::STANDARD
        .decode(public_key_base64.trim())
        .map_err(|_| UpdateError::InvalidSignature)?;
    if key.len() != 32 || signature.len() != 64 {
        return Err(UpdateError::InvalidSignature);
    }
    UnparsedPublicKey::new(&ED25519, key)
        .verify(bytes, signature)
        .map_err(|_| UpdateError::InvalidSignature)?;
    let manifest: UpdateManifest = serde_json::from_slice(bytes)
        .map_err(|error| UpdateError::MalformedManifest(error.to_string()))?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

fn validate_manifest(manifest: &UpdateManifest) -> Result<(), UpdateError> {
    if manifest.schema != UPDATE_MANIFEST_SCHEMA {
        return Err(UpdateError::UnsupportedSchema(manifest.schema));
    }
    let version = parse_version(&manifest.version)?;
    if manifest.published_at.trim().is_empty() {
        return Err(UpdateError::MalformedManifest(
            "published_at is required".to_owned(),
        ));
    }
    let expected_tag = format!("{RELEASE_TAG_BASE}v{}", version);
    if manifest.notes_url != expected_tag {
        return Err(UpdateError::MalformedManifest(
            "notes_url does not name this release".to_owned(),
        ));
    }
    if manifest.assets.is_empty() {
        return Err(UpdateError::MalformedManifest(
            "assets must not be empty".to_owned(),
        ));
    }
    let release_base = format!("{RELEASE_DOWNLOAD_BASE}v{}/", version);
    let mut seen = std::collections::HashSet::new();
    for asset in &manifest.assets {
        if asset.arch.trim().is_empty() || !asset.url.starts_with(&release_base) {
            return Err(UpdateError::InvalidAssetUrl);
        }
        if asset.sha256.len() != 64
            || !asset.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
            || asset.size == 0
        {
            return Err(UpdateError::MalformedManifest(
                "asset digest or size is invalid".to_owned(),
            ));
        }
        if !seen.insert((asset.platform, asset.arch.as_str(), asset.kind)) {
            return Err(UpdateError::MalformedManifest(
                "duplicate platform asset".to_owned(),
            ));
        }
    }
    Ok(())
}

/// Parses a SemVer version.
pub fn parse_version(value: &str) -> Result<Version, UpdateError> {
    Version::parse(value.trim().trim_start_matches('v'))
        .map_err(|_| UpdateError::InvalidVersion(value.to_owned()))
}

/// Whether `candidate` is strictly newer than `current`.
pub fn is_newer(candidate: &str, current: &str) -> Result<bool, UpdateError> {
    Ok(parse_version(candidate)? > parse_version(current)?)
}

/// Selects the asset matching a platform, architecture, and kind.
pub fn select_asset<'a>(
    manifest: &'a UpdateManifest,
    platform: UpdatePlatform,
    arch: &str,
    kind: UpdateAssetKind,
) -> Option<&'a UpdateAsset> {
    manifest.assets.iter().find(|asset| {
        asset.platform == platform && asset.arch.eq_ignore_ascii_case(arch) && asset.kind == kind
    })
}

/// Lowercase hex SHA-256 digest of bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Checks a downloaded asset's size and digest summary against the manifest.
pub fn verify_asset_summary(
    asset: &UpdateAsset,
    size: u64,
    sha256: &str,
) -> Result<(), UpdateError> {
    if size != asset.size || !sha256.eq_ignore_ascii_case(&asset.sha256) {
        return Err(UpdateError::AssetMismatch);
    }
    Ok(())
}

/// Checks an in-memory downloaded asset against the manifest.
pub fn verify_asset_bytes(asset: &UpdateAsset, bytes: &[u8]) -> Result<(), UpdateError> {
    verify_asset_summary(asset, bytes.len() as u64, &sha256_hex(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE_MANIFEST: &[u8] = br#"{"schema":1,"version":"0.3.0","published_at":"2026-12-26T12:00:00Z","notes_url":"https://github.com/Moler1995/posthaste/releases/tag/v0.3.0","assets":[{"platform":"windows","arch":"x86_64","kind":"installer","url":"https://github.com/Moler1995/posthaste/releases/download/v0.3.0/posthaste-0.3.0-windows-x86_64-setup.exe","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","size":100},{"platform":"windows","arch":"x86_64","kind":"portable","url":"https://github.com/Moler1995/posthaste/releases/download/v0.3.0/posthaste-0.3.0-windows-x86_64.zip","sha256":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","size":101},{"platform":"macos","arch":"universal","kind":"app_zip","url":"https://github.com/Moler1995/posthaste/releases/download/v0.3.0/posthaste-0.3.0-macos-universal.zip","sha256":"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc","size":102}]}"#;
    const FIXTURE_SIGNATURE_BASE64: &str =
        "/qRiW9jkbz5tFgvjxjlw81/idV4DBYMye6L7KbjVXtf4MIIweeL8o+nADRiLlTLDzC4hjBzyQm4heuSuXb8HDQ==";

    fn fixture_signature() -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode(FIXTURE_SIGNATURE_BASE64)
            .expect("fixture signature")
    }

    #[test]
    fn signed_manifest_round_trips_and_selects_assets() {
        let manifest =
            verify_manifest(FIXTURE_MANIFEST, &fixture_signature()).expect("valid fixture");
        assert_eq!(manifest.version, "0.3.0");
        assert_eq!(manifest.assets.len(), 3);
        assert_eq!(
            select_asset(
                &manifest,
                UpdatePlatform::Windows,
                "x86_64",
                UpdateAssetKind::Installer
            )
            .expect("installer")
            .size,
            100
        );
        assert_eq!(
            select_asset(
                &manifest,
                UpdatePlatform::Macos,
                "universal",
                UpdateAssetKind::AppZip
            )
            .expect("app zip")
            .size,
            102
        );
    }

    #[test]
    fn tampered_or_unsigned_manifest_is_rejected() {
        let mut tampered = FIXTURE_MANIFEST.to_vec();
        tampered.extend_from_slice(b" ");
        assert_eq!(
            verify_manifest(&tampered, &fixture_signature()),
            Err(UpdateError::InvalidSignature)
        );
        assert_eq!(
            verify_manifest(FIXTURE_MANIFEST, b"short"),
            Err(UpdateError::InvalidSignature)
        );
    }

    #[test]
    fn malformed_schema_and_versions_are_rejected() {
        let manifest: UpdateManifest = serde_json::from_slice(FIXTURE_MANIFEST).expect("parse");
        let mut bad = manifest.clone();
        bad.schema = 2;
        assert_eq!(
            validate_manifest(&bad),
            Err(UpdateError::UnsupportedSchema(2))
        );
        bad = manifest.clone();
        bad.version = "not-semver".to_owned();
        assert!(matches!(
            validate_manifest(&bad),
            Err(UpdateError::InvalidVersion(_))
        ));
        bad = manifest;
        bad.assets[0].url = "https://evil.example/file.exe".to_owned();
        assert_eq!(validate_manifest(&bad), Err(UpdateError::InvalidAssetUrl));
    }

    #[test]
    fn version_comparison_rejects_same_and_older() {
        assert!(is_newer("0.3.0", "0.2.0").expect("newer"));
        assert!(!is_newer("0.3.0", "0.3.0").expect("same"));
        assert!(!is_newer("0.2.9", "0.3.0").expect("older"));
        assert!(!is_newer("v0.3.0", "0.3.0").expect("v-prefixed same"));
    }

    #[test]
    fn asset_summary_and_bytes_must_match_manifest() {
        let asset = UpdateAsset {
            platform: UpdatePlatform::Macos,
            arch: "universal".to_owned(),
            kind: UpdateAssetKind::AppZip,
            url: "https://github.com/Moler1995/posthaste/releases/download/v0.3.0/posthaste-0.3.0-macos-universal.zip".to_owned(),
            sha256: sha256_hex(b"payload"),
            size: 7,
        };
        assert!(verify_asset_bytes(&asset, b"payload").is_ok());
        assert_eq!(
            verify_asset_bytes(&asset, b"payloaD"),
            Err(UpdateError::AssetMismatch)
        );
        assert_eq!(
            verify_asset_summary(&asset, 6, &asset.sha256),
            Err(UpdateError::AssetMismatch)
        );
    }

    #[test]
    fn result_marker_round_trips_and_is_consumed() {
        let dir = tempfile::tempdir().expect("temp");
        assert_eq!(take_result_marker(dir.path()), None);
        let marker = UpdateResultMarker {
            version: "0.3.0".to_owned(),
            outcome: UpdateResultOutcome::Failed {
                message: "installer failed".to_owned(),
            },
        };
        write_result_marker(dir.path(), &marker).expect("write marker");
        assert_eq!(take_result_marker(dir.path()), Some(marker));
        assert_eq!(take_result_marker(dir.path()), None);
    }

    #[test]
    fn update_temp_dirs_are_unique_and_cleaned() {
        let dir = tempfile::tempdir().expect("temp");
        let first = create_update_temp_dir(dir.path()).expect("first temp");
        let second = create_update_temp_dir(dir.path()).expect("second temp");
        assert_ne!(first.path(), second.path());
        drop(first);
        drop(second);
        let _ = create_update_temp_dir(dir.path())
            .expect("third temp")
            .keep();
        cleanup_stale_update_dirs(dir.path());
        assert_eq!(std::fs::read_dir(dir.path()).expect("read dir").count(), 0);
    }
}
