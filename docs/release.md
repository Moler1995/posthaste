# Building a release

Releases are published automatically: pushing a `v*` tag that matches the
workspace package version builds the portable Windows x86_64 zip, the per-user
installer, and a universal unsigned macOS app zip, and creates a GitHub Release
containing every artifact and a release-level `SHA256SUMS`. The tag steps are in
[Releasing](../CONTRIBUTING.md#releasing).

This page covers the same artifacts built locally, their contents, checksum
verification, the unsigned-binary status, and regenerating the icon.

## Prerequisites

- Windows x86_64.
- Rust 1.99.1 through rustup (see
  [Prerequisites](../CONTRIBUTING.md#prerequisites)).
- MinGW-w64 on `PATH`, providing `windres`, `x86_64-w64-mingw32-gcc`, and `ld`.
  The MSYS2 installation at `C:\msys64\mingw64\bin` is one source; put whichever
  `bin` directory your installation uses first on `PATH`:

  ```powershell
  $env:PATH = "C:\msys64\mingw64\bin;$env:PATH"
  ```

- NSIS 3 for the installer. `scripts/build-installer.ps1` finds `makensis` on
  `PATH`, in the directory named by `NSIS_DIR`, in `D:\tools\nsis`, or in the
  default `%ProgramFiles(x86)%\NSIS` installation:

  ```powershell
  winget install NSIS.NSIS
  ```

  `choco install nsis` works too. Both install into Program Files and need
  administrator rights; a standard user can instead unpack the official NSIS
  zip anywhere and point `NSIS_DIR` at the unpacked directory, for example:

  ```powershell
  $env:NSIS_DIR = 'D:\tools\nsis'
  ```

  The release workflow installs NSIS with Chocolatey when the runner does not
  already provide `makensis`.

## Build the archive

From the repository root:

```powershell
pwsh scripts/build-dist.ps1
```

The script:

1. checks the toolchain and resolves a shader compiler: an existing
   `GPUI_FXC_PATH`, then `fxc.exe` on `PATH`, then builds `tools/fxc-shim`;
2. reads the version from `Cargo.toml` via `cargo metadata`;
3. runs the `dist` profile for `x86_64-pc-windows-gnu`;
4. stages `posthaste.exe`, `README.md`, and `OFL.txt`, writes `SHA256SUMS`, and
   creates `dist/posthaste-<version>-windows-x86_64.zip`.

The archive contains exactly these files:

```
posthaste.exe
README.md
OFL.txt
SHA256SUMS
```

The archive's `SHA256SUMS` lists `posthaste.exe` and `OFL.txt`, one per line,
in the standard `<lowercase-sha256>  <name>` form. It is an archive member, not
the release-level checksum described below.

## Build the installer

The installer is compiled from the staging directory that `build-dist.ps1`
leaves at `target/dist-staging`, so build the archive first. From the
repository root:

```powershell
pwsh scripts/build-dist.ps1
pwsh scripts/build-installer.ps1
```

`build-installer.ps1`:

1. resolves `makensis` from `PATH`, `NSIS_DIR`, `D:\tools\nsis`, then
   `%ProgramFiles(x86)%\NSIS`;
2. reads the package version from `Cargo.toml` via `cargo metadata`;
3. copies the project `LICENSE` into `target/dist-staging` and compiles
   `resources/installer/posthaste.nsi` with that version and
   `resources/icons/posthaste.ico`;
4. writes `dist/posthaste-<version>-windows-x86_64-setup.exe` and the
   release-level `dist/SHA256SUMS`.

The installer is a per-user installation: it requests no administrator rights
and puts `posthaste.exe`, `README.md`, `LICENSE`, `OFL.txt`, and
`Uninstall.exe` under `%LOCALAPPDATA%\Programs\Posthaste`. It creates a Start
Menu shortcut and one Add/Remove Programs entry named **Posthaste** showing the
package version and application icon. Running a newer installer over an
existing installation replaces the files and updates that entry in place, so
only one `Posthaste` entry remains.

```powershell
# PowerShell does not wait for a GUI-subsystem executable, so start the
# installer and uninstaller explicitly and wait for each to finish.
Start-Process .\posthaste-<version>-windows-x86_64-setup.exe -ArgumentList '/S' -Wait
Start-Process "$env:LOCALAPPDATA\Programs\Posthaste\Uninstall.exe" -ArgumentList '/S' -Wait
```

The first command installs silently and the second uninstalls silently. If
`posthaste.exe` is running, the installer reports that it must be closed and
does not modify the installation; the silent flow exits non-zero instead.
Uninstalling removes the installed files, the Start Menu shortcut, and the
Add/Remove Programs entry. It does not touch the workspace under
`%APPDATA%\Posthaste`, machine-local secrets, the cookie jar, preferences,
history, or cache data, so reinstalling finds them unchanged.

The installer is unsigned; see [Unsigned binaries](#unsigned-binaries).

## Build the macOS archive

The macOS build is produced on a macOS host. From the repository root:

```sh
sh scripts/build-macos-dist.sh
```

The script:

1. reads the package version from `Cargo.toml` via `cargo metadata`;
2. builds `posthaste-app` with the `dist` profile for both
   `aarch64-apple-darwin` and `x86_64-apple-darwin`;
3. `lipo`s the two binaries into one universal executable;
4. assembles `Posthaste.app` with `Info.plist` and an `.icns` generated from
   the brand seal (the small cut below 128 px, the detailed seal above it);
5. ad-hoc signs the bundle and zips it with `ditto` as
   `dist/posthaste-<version>-macos-universal.zip`.

The app is ad-hoc signed, **not** Developer ID signed or notarized. Gatekeeper
warns after a download; the release notes explain the right-click Open and
`xattr` bypass. macOS 11 or newer is required.

`sh scripts/build-macos-dist.sh --package-only <binary>` packages an existing
executable without building, which is useful for checking the bundle layout.

## Update manifest and signing

Every release also publishes `update-manifest.json` and a detached 64-byte
Ed25519 signature `update-manifest.sig`. The manifest lists the release
version, notes URL, and each platform asset URL, SHA-256, and byte size. The
app embeds the raw public key (`UPDATE_PUBLIC_KEY_BASE64` in
`crates/posthaste-core/src/update.rs`) and verifies the signature over the
exact manifest bytes before trusting the manifest.

The `publish` job requires an `UPDATE_SIGNING_KEY` Actions secret containing
the PEM private key. Generate a key pair once:

```sh
openssl genpkey -algorithm ED25519 -out update-key.pem
openssl pkey -in update-key.pem -pubout -outform DER | tail -c 32 | base64
```

Put the PEM text in the repository secret `UPDATE_SIGNING_KEY`, and put the
base64 raw public key in `UPDATE_PUBLIC_KEY_BASE64`. A missing secret fails the
publish job before any release is created.

To verify a downloaded manifest locally:

```sh
openssl pkeyutl -verify -rawin -pubin -inkey update-public.pem \
  -in update-manifest.json -sigfile update-manifest.sig
```

`update-manifest.sig` is 64 raw bytes; the app checks the signature first, then
validates the schema, version, release URLs, asset sizes, and SHA-256 digests.
See `scripts/generate-update-manifest.py` for the exact manifest shape.

## Shader compilation without the Windows SDK

In release mode gpui precompiles its HLSL shaders during the build. Its build
script looks for `fxc.exe`; when none is installed, `scripts/build-dist.ps1`
builds `tools/fxc-shim`, a small tool that compiles through the system
`d3dcompiler_47.dll`. The generated shader byte arrays are linked into
`posthaste.exe`, so the released executable never reads HLSL from the build
machine. If you have the Windows SDK, set `GPUI_FXC_PATH` to your `fxc.exe`
to use it instead.

## Verify the download

Download the portable zip, the installer, the macOS zip, and the release-level
`SHA256SUMS` into one folder. That file lists every download; it is not the
same file as the `SHA256SUMS` inside the Windows zip, which covers the extracted
archive members. With Git Bash or macOS:

```bash
sha256sum -c SHA256SUMS
```

On PowerShell, compare the values manually:

```powershell
Get-Content .\SHA256SUMS
Get-FileHash .\posthaste-<version>-windows-x86_64.zip -Algorithm SHA256
Get-FileHash .\posthaste-<version>-windows-x86_64-setup.exe -Algorithm SHA256
Get-FileHash .\posthaste-<version>-macos-universal.zip -Algorithm SHA256
```

Check the archive's own checksum after extracting it:

```bash
sha256sum -c SHA256SUMS
```

Either extract the zip and run `posthaste.exe` from that folder, or run the
installer. The executable needs only Windows system DLLs and does not write a
workspace next to itself; the workspace lives under
`%APPDATA%\Posthaste\workspace` unless `POSTHASTE_WORKSPACE` is set.

## Unsigned binaries

The Windows executable and installer are not code-signed. Windows SmartScreen
may warn on first launch or install, especially after downloading a file from
the browser, and the project provides no way to bypass that warning. Signing
would need an Authenticode code-signing certificate from a public certificate
authority, a `signtool` step with a timestamp server before the zip and the
installer are packaged, and the certificate stored as a release secret. None of
that is configured; see
[Signing status](../CONTRIBUTING.md#signing-status).

The macOS app is ad-hoc signed only, not Developer ID signed or notarized.
Gatekeeper may refuse the first launch after download. Right-click → Open, or
run `xattr -dr com.apple.quarantine /Applications/Posthaste.app`. Removing the
warning for everyone needs an Apple Developer ID certificate, `codesign` with
the hardened runtime, `notarytool` notarization, and a stapled ticket, all
stored as release secrets.

## Regenerate the icon

`resources/icons/posthaste.ico` is committed, so building does not require
Python. The installer uses the same icon for its executable, the Start Menu
shortcut, and the Add/Remove Programs entry. To repack it after a change to the
brand ladder, install Pillow and run the packer:

```powershell
python -m pip install pillow
python scripts/generate-icon.py
```

The script does not draw: it packs the transparent **C3 / THE WAX** seal into
16, 24, 32, 48, 64, 128, and 256 px ICO frames, and writes the 36×36 in-app mark
to `resources/icons/posthaste-mark.png` (override with `--mark-out`), which the
sidebar's brand row draws at 18 logical px. It packs from two transparent
renders, both LANCZOS-reduced from 1024 px and both without the badge
background: the detailed `resources/brand/brand-mark/seal.png` for the 128 and
256 px frames, and the character-only `seal-small.png` for every frame below
128 px and for the in-app mark. The ring text does not survive the smaller
sizes — at 32 px it lands on two pixels and turns the face into dark specks —
so the small cut keeps the wax and its hare but drops the inscription, and the
hare is scaled up to fill the face.

The small sizes take a shared treatment: at a 256 px working size, the rim
silhouette is rebuilt from the blurred, thresholded alpha so the deep notches
and detached droplets no longer collapse into dark specks, and the hare is
enlarged about 12% and darkened. The face's shading, grain, and wax red keep
the shipped render's values; only the silhouette changes. The treated cut is
reduced to 36×36 for the in-app mark, twice its drawn size, and to every ICO
frame below 128 px. The 128 and 256 px frames keep the detailed seal with its
ring inscription.

All ICO frames, the detailed ones included, are enlarged about 8% about the
seal's visible centre before the LANCZOS reduction, so the wax fills more of
the icon cell and the taskbar icon reads at the same weight as its neighbours;
the contact shadow runs off the frame edge.

It prints which source fed each frame, and fails if a frame comes from the
wrong cut, if the 16 px frame no longer shows the red wax, or if the mark is not
a 36×36 RGBA image. See the module docstring in `scripts/generate-icon.py` for
details.

The three window-control glyphs live next to it as hand-written SVGs in
`resources/icons/window/` (`minimize.svg`, `maximize.svg`, `restore.svg`,
`close.svg`). They are embedded into the binary through
`crates/posthaste-app/src/assets.rs`, so rebuild the app after editing one; no
generator step is involved because gpui has no canvas rotation for the close
cross.
