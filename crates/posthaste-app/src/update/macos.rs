//! macOS bundle discovery, extraction validation, staging, and post-exit swap.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use posthaste_core::update::{create_update_temp_dir, result_marker_path};

const BUNDLE_ID: &str = "io.github.moler1995.posthaste";

/// Preparation failure, including the verified archive path for read-only
/// install locations so the UI can point to manual installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MacPrepareError {
    Failed(String),
    ReadOnly { archive: PathBuf },
}

impl fmt::Display for MacPrepareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(message) => f.write_str(message),
            Self::ReadOnly { archive } => write!(
                f,
                "the application folder is not writable; install manually from {}",
                archive.display()
            ),
        }
    }
}

/// A verified macOS update staged beside the running bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedMacUpdate {
    pub app_path: PathBuf,
    pub staged_app: PathBuf,
    pub version: String,
    pub home: PathBuf,
}

/// Finds the enclosing `.app` bundle for an executable path.
pub fn app_bundle_for(exe: &Path) -> Option<PathBuf> {
    exe.ancestors()
        .find(|ancestor| ancestor.extension().is_some_and(|ext| ext == "app"))
        .map(Path::to_path_buf)
}

/// Reads a string value from a simple XML Info.plist document.
pub fn plist_value(plist: &str, key: &str) -> Option<String> {
    let key_tag = format!("<key>{key}</key>");
    let after = plist.split_once(&key_tag)?.1;
    let start = after.find("<string>")? + "<string>".len();
    let rest = &after[start..];
    let end = rest.find("</string>")?;
    Some(rest[..end].trim().to_owned())
}

/// Returns the running application's `.app` bundle when it has the expected
/// bundle identifier.
pub fn current_app_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let bundle = app_bundle_for(&exe)?;
    let plist = fs::read_to_string(bundle.join("Contents/Info.plist")).ok()?;
    (plist_value(&plist, "CFBundleIdentifier").as_deref() == Some(BUNDLE_ID)).then_some(bundle)
}

fn is_writable_dir(dir: &Path) -> bool {
    let probe = dir.join(format!(".posthaste-write-probe-{}", std::process::id()));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(probe);
            true
        }
        Err(_) => false,
    }
}

fn extract_zip(zip: &Path, destination: &Path) -> Result<(), MacPrepareError> {
    let status = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(zip)
        .arg(destination)
        .status()
        .map_err(|error| MacPrepareError::Failed(error.to_string()))?;
    if !status.success() {
        return Err(MacPrepareError::Failed(
            "could not extract the macOS update archive".to_owned(),
        ));
    }
    Ok(())
}

fn read_bundle_version(app: &Path) -> Result<String, MacPrepareError> {
    let plist = fs::read_to_string(app.join("Contents/Info.plist"))
        .map_err(|error| MacPrepareError::Failed(error.to_string()))?;
    if plist_value(&plist, "CFBundleIdentifier").as_deref() != Some(BUNDLE_ID) {
        return Err(MacPrepareError::Failed(
            "update bundle has an unexpected identifier".to_owned(),
        ));
    }
    plist_value(&plist, "CFBundleShortVersionString")
        .ok_or_else(|| MacPrepareError::Failed("update bundle has no version".to_owned()))
}

/// Verifies and extracts the downloaded archive, then stages the new bundle
/// beside `app_path` when that directory is writable.
pub fn prepare_with_app(
    archive: &Path,
    version: &str,
    home: &Path,
    app_path: &Path,
) -> Result<PreparedMacUpdate, MacPrepareError> {
    let parent = app_path
        .parent()
        .ok_or_else(|| MacPrepareError::Failed("application path has no parent".to_owned()))?;
    if !is_writable_dir(parent) {
        return Err(MacPrepareError::ReadOnly {
            archive: archive.to_path_buf(),
        });
    }
    let temp = create_update_temp_dir(&home.join("updates"))
        .map_err(|error| MacPrepareError::Failed(error.to_string()))?;
    extract_zip(archive, temp.path())?;
    let extracted = temp.path().join("Posthaste.app");
    if !extracted.is_dir() {
        return Err(MacPrepareError::Failed(
            "update archive does not contain Posthaste.app".to_owned(),
        ));
    }
    let extracted_version = read_bundle_version(&extracted)?;
    if extracted_version != version {
        return Err(MacPrepareError::Failed(format!(
            "update bundle version {extracted_version} does not match {version}"
        )));
    }
    let staged_app = parent.join(format!(".Posthaste.app.update-{}", std::process::id()));
    if staged_app.exists() {
        let _ = fs::remove_dir_all(&staged_app);
    }
    let status = Command::new("/usr/bin/ditto")
        .arg(&extracted)
        .arg(&staged_app)
        .status()
        .map_err(|error| MacPrepareError::Failed(error.to_string()))?;
    if !status.success() || !staged_app.is_dir() {
        let _ = fs::remove_dir_all(&staged_app);
        return Err(MacPrepareError::Failed(
            "could not stage the macOS update bundle".to_owned(),
        ));
    }
    let _ = temp.keep();
    Ok(PreparedMacUpdate {
        app_path: app_path.to_path_buf(),
        staged_app,
        version: version.to_owned(),
        home: home.to_path_buf(),
    })
}

/// Verifies and extracts the downloaded archive for the running app bundle.
pub fn prepare(
    archive: &Path,
    version: &str,
    home: &Path,
) -> Result<PreparedMacUpdate, MacPrepareError> {
    let app_path = current_app_bundle().ok_or_else(|| {
        MacPrepareError::Failed("could not locate the running Posthaste.app bundle".to_owned())
    })?;
    prepare_with_app(archive, version, home, &app_path)
}

/// The shell script run after the app exits: wait for the old PID, swap the
/// bundle with backup/rollback, clear quarantine, write a result marker, and
/// relaunch.
pub fn swap_helper_script() -> &'static str {
    r#"#!/bin/sh
pid="$1"
app="$2"
staged="$3"
backup="$4"
marker="$5"
version="$6"
while kill -0 "$pid" 2>/dev/null; do sleep 0.2; done
if [ -d "$staged" ] && [ -d "$app" ]; then
  if mv "$app" "$backup"; then
    if mv "$staged" "$app"; then
      /usr/bin/xattr -dr com.apple.quarantine "$app" >/dev/null 2>&1 || true
      if /usr/bin/open -n "$app"; then
        /usr/bin/printf '{"version":"%s","status":"success"}' "$version" > "$marker"
        rm -rf "$backup"
        exit 0
      fi
      mv "$app" "$staged" 2>/dev/null || true
    fi
    mv "$backup" "$app" 2>/dev/null || true
  fi
fi
/usr/bin/printf '{"version":"%s","status":"failed","message":"bundle replacement failed"}' "$version" > "$marker"
if [ -d "$app" ]; then /usr/bin/open -n "$app" >/dev/null 2>&1 || true; fi
exit 1
"#
}

/// Writes the swap helper and spawns it detached. The caller must flush pending
/// state and exit after this succeeds.
pub fn launch(prepared: &PreparedMacUpdate) -> Result<PathBuf, String> {
    use std::os::unix::process::CommandExt as _;
    let updates_dir = prepared.home.join("updates");
    fs::create_dir_all(&updates_dir).map_err(|error| error.to_string())?;
    let marker = result_marker_path(&prepared.home);
    let parent = prepared
        .app_path
        .parent()
        .ok_or_else(|| "application path has no parent".to_owned())?;
    let backup = parent.join(format!(
        ".{}.old-{}",
        prepared
            .app_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Posthaste.app"),
        std::process::id()
    ));
    let script_path = updates_dir.join(format!("update-helper-{}.sh", std::process::id()));
    fs::write(&script_path, swap_helper_script()).map_err(|error| error.to_string())?;
    Command::new("/bin/sh")
        .arg(&script_path)
        .arg(std::process::id().to_string())
        .arg(&prepared.app_path)
        .arg(&prepared.staged_app)
        .arg(&backup)
        .arg(&marker)
        .arg(&prepared.version)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|error| error.to_string())?;
    Ok(script_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_fake_bundle(dir: &Path, name: &str, version: &str) -> PathBuf {
        let app = dir.join(name);
        fs::create_dir_all(app.join("Contents/MacOS")).expect("bundle dirs");
        fs::write(
            app.join("Contents/Info.plist"),
            format!(
                "<plist><dict>\n<key>CFBundleIdentifier</key><string>{BUNDLE_ID}</string>\n<key>CFBundleShortVersionString</key><string>{version}</string>\n</dict></plist>"
            ),
        )
        .expect("plist");
        fs::write(app.join("Contents/MacOS/posthaste"), b"binary").expect("binary");
        app
    }

    #[test]
    fn bundle_discovery_walks_to_the_app_ancestor() {
        let path = Path::new("/Applications/Posthaste.app/Contents/MacOS/posthaste");
        assert_eq!(
            app_bundle_for(path),
            Some(PathBuf::from("/Applications/Posthaste.app"))
        );
        assert_eq!(app_bundle_for(Path::new("/tmp/posthaste")), None);
    }

    #[test]
    fn plist_parser_reads_identifier_and_version() {
        let plist = "<plist><dict><key>CFBundleIdentifier</key><string>io.github.moler1995.posthaste</string><key>CFBundleShortVersionString</key><string>0.3.0</string></dict></plist>";
        assert_eq!(
            plist_value(plist, "CFBundleIdentifier").as_deref(),
            Some(BUNDLE_ID)
        );
        assert_eq!(
            plist_value(plist, "CFBundleShortVersionString").as_deref(),
            Some("0.3.0")
        );
        assert_eq!(plist_value(plist, "Missing"), None);
    }

    #[test]
    fn swap_script_has_rollback_quarantine_and_marker() {
        let script = swap_helper_script();
        assert!(script.contains("while kill -0"));
        assert!(script.contains("xattr -dr com.apple.quarantine"));
        assert!(script.contains("mv \"$backup\" \"$app\""));
        assert!(script.contains("status\":\"failed\""));
        assert!(script.contains("/usr/bin/open -n"));
    }

    #[test]
    fn read_only_parent_reports_archive_path() {
        let dir = tempfile::tempdir().expect("temp");
        let parent = dir.path().join("readonly");
        fs::create_dir_all(&parent).expect("parent");
        let app = write_fake_bundle(&parent, "Posthaste.app", "0.2.0");
        let archive = dir.path().join("update.zip");
        fs::write(&archive, b"zip").expect("archive");
        // Make the parent read-only for the current user.
        let mut permissions = fs::metadata(&parent).expect("metadata").permissions();
        use std::os::unix::fs::PermissionsExt as _;
        permissions.set_mode(0o555);
        fs::set_permissions(&parent, permissions).expect("chmod");
        let result = prepare_with_app(&archive, "0.3.0", dir.path(), &app);
        let mut restore = fs::metadata(&parent).expect("metadata").permissions();
        restore.set_mode(0o755);
        let _ = fs::set_permissions(&parent, restore);
        assert_eq!(result, Err(MacPrepareError::ReadOnly { archive }));
    }

    #[test]
    fn extracts_and_validates_bundle_version() {
        let dir = tempfile::tempdir().expect("temp");
        let app_parent = dir.path().join("apps");
        fs::create_dir_all(&app_parent).expect("apps");
        let existing = write_fake_bundle(&app_parent, "Posthaste.app", "0.2.0");
        let source_parent = dir.path().join("source");
        fs::create_dir_all(&source_parent).expect("source parent");
        let new_app = write_fake_bundle(&source_parent, "Posthaste.app", "0.3.0");
        let archive = dir.path().join("update.zip");
        let status = Command::new("/usr/bin/ditto")
            .args(["-c", "-k", "--keepParent"])
            .arg(&new_app)
            .arg(&archive)
            .status()
            .expect("ditto zip");
        assert!(status.success());
        let prepared =
            prepare_with_app(&archive, "0.3.0", dir.path(), &existing).expect("prepared update");
        assert_eq!(prepared.version, "0.3.0");
        assert!(prepared.staged_app.is_dir());
        assert_eq!(
            read_bundle_version(&prepared.staged_app).as_deref(),
            Ok("0.3.0")
        );
        let mismatch = prepare_with_app(&archive, "0.4.0", dir.path(), &existing);
        assert!(matches!(mismatch, Err(MacPrepareError::Failed(_))));
    }
}
