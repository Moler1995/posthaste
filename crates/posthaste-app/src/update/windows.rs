//! Windows installed/portable update detection and post-exit helper scripts.

use std::path::{Path, PathBuf};
#[cfg(target_os = "windows")]
use std::process::Command;

use posthaste_core::update::{UpdateAsset, UpdateAssetKind, result_marker_path};

/// Which Windows distribution form is running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowsCopy {
    Installed { install_dir: PathBuf },
    Portable { executable: PathBuf },
}

/// A verified update payload prepared for the post-exit helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedWindowsUpdate {
    pub copy: WindowsCopy,
    pub payload: PathBuf,
    pub version: String,
}

/// Detects whether `current_exe` belongs to an NSIS installation or a portable
/// copy. A sibling `Uninstall.exe` or the per-user uninstall registry entry
/// marks an installed copy.
pub fn detect_copy(current_exe: &Path) -> WindowsCopy {
    let dir = current_exe.parent().unwrap_or_else(|| Path::new("."));
    if dir.join("Uninstall.exe").is_file()
        || registry_install_dir().is_some_and(|install_dir| install_dir == dir)
    {
        WindowsCopy::Installed {
            install_dir: dir.to_path_buf(),
        }
    } else {
        WindowsCopy::Portable {
            executable: current_exe.to_path_buf(),
        }
    }
}

fn registry_install_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        let output = Command::new("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\Posthaste",
                "/v",
                "InstallLocation",
            ])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let line = text.lines().find(|line| line.contains("InstallLocation"))?;
        let value = line.split("REG_SZ").nth(1)?.trim();
        (!value.is_empty()).then(|| PathBuf::from(value))
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Quotes a path as a PowerShell single-quoted literal.
pub fn ps_quote(path: &Path) -> String {
    ps_string(&path.to_string_lossy())
}

fn ps_string(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Builds the PowerShell helper that waits for the app process, runs the NSIS
/// installer silently, writes a result marker, and launches the installed app.
pub fn installer_helper_script(
    installer: &Path,
    install_dir: &Path,
    current_exe: &Path,
    parent_pid: u32,
    version: &str,
    marker: &Path,
) -> String {
    format!(
        r#"$ErrorActionPreference = 'Stop'
$parentPid = {parent_pid}
while (Get-Process -Id $parentPid -ErrorAction SilentlyContinue) {{ Start-Sleep -Milliseconds 200 }}
$marker = {marker}
$version = {version}
$setup = {installer}
$installDir = {install_dir}
$oldExe = {old_exe}
try {{
  if (-not (Test-Path -LiteralPath $setup)) {{ throw 'installer is missing' }}
  $process = Start-Process -FilePath $setup -ArgumentList "/S /D=$installDir" -Wait -PassThru
  if ($process.ExitCode -ne 0) {{ throw "installer exited with code $($process.ExitCode)" }}
  $newExe = Join-Path $installDir 'posthaste.exe'
  if (-not (Test-Path -LiteralPath $newExe)) {{ throw 'installed executable is missing' }}
  [System.IO.File]::WriteAllText($marker, (@{{version=$version;status='success'}} | ConvertTo-Json -Compress))
  Start-Process -FilePath $newExe
}} catch {{
  $message = $_.Exception.Message
  [System.IO.File]::WriteAllText($marker, (@{{version=$version;status='failed';message=$message}} | ConvertTo-Json -Compress))
  try {{ if (Test-Path -LiteralPath $oldExe) {{ Start-Process -FilePath $oldExe }} }} catch {{ }}
}}
"#,
        marker = ps_quote(marker),
        version = ps_string(version),
        installer = ps_quote(installer),
        install_dir = ps_quote(install_dir),
        old_exe = ps_quote(current_exe),
    )
}

/// Builds the PowerShell helper that replaces a portable executable after the
/// old process exits, with backup/rollback and a result marker.
pub fn portable_helper_script(
    new_exe: &Path,
    current_exe: &Path,
    parent_pid: u32,
    version: &str,
    marker: &Path,
) -> String {
    format!(
        r#"$ErrorActionPreference = 'Stop'
$parentPid = {parent_pid}
while (Get-Process -Id $parentPid -ErrorAction SilentlyContinue) {{ Start-Sleep -Milliseconds 200 }}
$marker = {marker}
$version = {version}
$oldExe = {old_exe}
$newExe = {new_exe}
$backup = "$oldExe.old"
try {{
  if (-not (Test-Path -LiteralPath $newExe)) {{ throw 'downloaded executable is missing' }}
  if (Test-Path -LiteralPath $backup) {{ Remove-Item -LiteralPath $backup -Force }}
  Move-Item -LiteralPath $oldExe -Destination $backup -Force
  try {{
    Copy-Item -LiteralPath $newExe -Destination $oldExe -Force
    Start-Process -FilePath $oldExe
    [System.IO.File]::WriteAllText($marker, (@{{version=$version;status='success'}} | ConvertTo-Json -Compress))
    Remove-Item -LiteralPath $backup -Force -ErrorAction SilentlyContinue
  }} catch {{
    try {{ if (Test-Path -LiteralPath $oldExe) {{ Remove-Item -LiteralPath $oldExe -Force }} }} catch {{ }}
    Move-Item -LiteralPath $backup -Destination $oldExe -Force
    throw
  }}
}} catch {{
  $message = $_.Exception.Message
  [System.IO.File]::WriteAllText($marker, (@{{version=$version;status='failed';message=$message}} | ConvertTo-Json -Compress))
  try {{ if (Test-Path -LiteralPath $oldExe) {{ Start-Process -FilePath $oldExe }} }} catch {{ }}
}}
"#,
        marker = ps_quote(marker),
        version = ps_string(version),
        old_exe = ps_quote(current_exe),
        new_exe = ps_quote(new_exe),
    )
}

fn run_powershell(script: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = script;
        Err("Windows updates can only be installed on Windows".to_owned())
    }
}

fn find_portable_exe(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.file_name().is_some_and(|name| name == "posthaste.exe") {
            return Some(path);
        }
    }
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir()
            && let Some(found) = find_portable_exe(&path)
        {
            return Some(found);
        }
    }
    None
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn portable_extract_script(zip: &Path, destination: &Path) -> String {
    format!(
        r#"$ErrorActionPreference = 'Stop'
try {{
  Add-Type -AssemblyName System.IO.Compression.FileSystem
  [System.IO.Compression.ZipFile]::ExtractToDirectory({zip}, {destination})
}} catch {{
  [Console]::Error.WriteLine($_.Exception.Message)
  exit 1
}}
"#,
        zip = ps_quote(zip),
        destination = ps_quote(destination),
    )
}

fn extract_portable_exe(zip: &Path, base: &Path) -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    {
        let dir = posthaste_core::update::create_update_temp_dir(base)
            .map_err(|error| error.to_string())?;
        let destination = dir.path().join("portable");
        std::fs::create_dir_all(&destination).map_err(|error| error.to_string())?;
        let command = portable_extract_script(zip, &destination);
        let output = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &command])
            .output()
            .map_err(|error| error.to_string())?;
        if !output.status.success() {
            let message = String::from_utf8_lossy(&output.stderr);
            let message = message.trim();
            return Err(if message.is_empty() {
                "could not extract the portable archive".to_owned()
            } else {
                format!("could not extract the portable archive: {message}")
            });
        }
        let exe = find_portable_exe(&destination)
            .ok_or_else(|| "portable archive does not contain posthaste.exe".to_owned())?;
        let _ = dir.keep();
        Ok(exe)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (zip, base);
        Err("portable Windows archives can only be extracted on Windows".to_owned())
    }
}

/// Validates the downloaded payload and stages what the helper will install.
pub fn prepare(
    asset: &UpdateAsset,
    downloaded: &Path,
    version: &str,
    home: &Path,
) -> Result<PreparedWindowsUpdate, String> {
    let current_exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let copy = detect_copy(&current_exe);
    let payload = match (&copy, asset.kind) {
        (WindowsCopy::Installed { .. }, UpdateAssetKind::Installer) => downloaded.to_path_buf(),
        (WindowsCopy::Portable { .. }, UpdateAssetKind::Portable) => {
            extract_portable_exe(downloaded, &home.join("updates"))?
        }
        _ => return Err("update asset does not match this Windows installation".to_owned()),
    };
    if !payload.is_file() {
        return Err("downloaded update payload is missing".to_owned());
    }
    Ok(PreparedWindowsUpdate {
        copy,
        payload,
        version: version.to_owned(),
    })
}

/// Launches the detached helper for the prepared update. The caller must flush
/// pending state and exit after this succeeds.
pub fn launch(prepared: &PreparedWindowsUpdate, home: &Path) -> Result<(), String> {
    let current_exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let marker = result_marker_path(home);
    if let Some(parent) = marker.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let pid = std::process::id();
    let script = match &prepared.copy {
        WindowsCopy::Installed { install_dir } => installer_helper_script(
            &prepared.payload,
            install_dir,
            &current_exe,
            pid,
            &prepared.version,
            &marker,
        ),
        WindowsCopy::Portable { executable } => portable_helper_script(
            &prepared.payload,
            executable,
            pid,
            &prepared.version,
            &marker,
        ),
    };
    run_powershell(&script)
}

#[cfg(test)]
mod tests {
    use super::*;
    use posthaste_core::update::{UpdateResultMarker, UpdateResultOutcome, write_result_marker};

    #[test]
    fn installed_copy_is_detected_by_uninstaller() {
        let dir = tempfile::tempdir().expect("temp");
        std::fs::write(dir.path().join("posthaste.exe"), b"exe").expect("exe");
        std::fs::write(dir.path().join("Uninstall.exe"), b"uninstall").expect("uninstaller");
        let exe = dir.path().join("posthaste.exe");
        assert_eq!(
            detect_copy(&exe),
            WindowsCopy::Installed {
                install_dir: dir.path().to_path_buf()
            }
        );
    }

    #[test]
    fn portable_copy_is_detected_without_uninstaller() {
        let dir = tempfile::tempdir().expect("temp");
        let exe = dir.path().join("posthaste.exe");
        std::fs::write(&exe, b"exe").expect("exe");
        assert_eq!(detect_copy(&exe), WindowsCopy::Portable { executable: exe });
    }

    #[test]
    fn helper_scripts_escape_paths_and_encode_results() {
        let marker =
            Path::new(r"C:\Users\O'Neil\AppData\Roaming\Posthaste\updates\update-result.json");
        let installed = Path::new(r"C:\Users\O'Neil\Downloads\posthaste-setup.exe");
        let install_dir = Path::new(r"C:\Users\O'Neil\AppData\Local\Programs\Posthaste");
        let exe = Path::new(r"C:\Users\O'Neil\AppData\Local\Programs\Posthaste\posthaste.exe");
        let script = installer_helper_script(installed, install_dir, exe, 42, "0.3.0", marker);
        assert!(script.contains("Get-Process -Id $parentPid"));
        assert!(script.contains("/D=$installDir"));
        assert!(script.contains("O''Neil"));
        assert!(script.contains("status='success'"));
        assert!(script.contains("status='failed'"));

        let portable = portable_helper_script(installed, exe, 7, "0.3.0", marker);
        assert!(portable.contains("Move-Item -LiteralPath $oldExe -Destination $backup"));
        assert!(portable.contains("Move-Item -LiteralPath $backup -Destination $oldExe"));
        assert!(portable.contains("status='failed'"));
    }

    #[test]
    fn portable_extract_script_stops_on_errors_and_quotes_paths() {
        let script = portable_extract_script(
            Path::new(r"C:\Users\O'Neil\portable.zip"),
            Path::new(r"C:\Users\O'Neil\updates\portable"),
        );
        assert!(script.contains("$ErrorActionPreference = 'Stop'"));
        assert!(script.contains("O''Neil"));
        assert!(script.contains("System.IO.Compression.ZipFile"));
        assert!(script.contains("ExtractToDirectory"));
        assert!(script.contains("exit 1"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn extracts_portable_exe_from_archive() {
        let dir = tempfile::tempdir().expect("temp");
        let stage = dir.path().join("stage");
        std::fs::create_dir_all(&stage).expect("stage");
        std::fs::write(stage.join("posthaste.exe"), b"new exe").expect("exe");
        let zip = dir.path().join("portable.zip");
        let command = format!(
            "$ErrorActionPreference = 'Stop'; Compress-Archive -Path {} -DestinationPath {} -Force",
            ps_quote(&stage.join("posthaste.exe")),
            ps_quote(&zip)
        );
        let status = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &command])
            .status()
            .expect("powershell");
        assert!(status.success());
        let extracted = extract_portable_exe(&zip, dir.path()).expect("extract");
        assert_eq!(std::fs::read(extracted).expect("bytes"), b"new exe");
    }

    #[test]
    fn result_marker_helpers_use_expected_json_shape() {
        let dir = tempfile::tempdir().expect("temp");
        let marker = UpdateResultMarker {
            version: "0.3.0".to_owned(),
            outcome: UpdateResultOutcome::Success,
        };
        write_result_marker(dir.path(), &marker).expect("write");
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(result_marker_path(dir.path())).expect("read"))
                .expect("json");
        assert_eq!(value["version"], "0.3.0");
        assert_eq!(value["status"], "success");
    }
}
