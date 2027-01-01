Unofficial builds published from the tagged source. These binaries are **not
code-signed or notarized**.

## Downloads

- `posthaste-<version>-windows-x86_64.zip` — portable Windows build
- `posthaste-<version>-windows-x86_64-setup.exe` — per-user Windows installer
- `posthaste-<version>-macos-universal.zip` — macOS app for Apple Silicon and
  Intel, macOS 11 or newer
- `SHA256SUMS` — checksums for every downloadable asset
- `update-manifest.json` and `update-manifest.sig` — signed update metadata used by the in-app updater

## macOS first launch

The macOS app is ad-hoc signed only. After downloading it, macOS may report
that the developer cannot be verified, or that the app is damaged. To open it:

1. Unzip the archive and move `Posthaste.app` to Applications.
2. Right-click the app and choose **Open**, then confirm **Open**.
3. If macOS still blocks it, run:

   ```bash
   xattr -dr com.apple.quarantine /Applications/Posthaste.app
   ```

   and open it again.

This bypass is only needed once. A future signed and notarized build will not
need it.

## Windows first launch

The executable and installer are unsigned; Windows SmartScreen may warn on
first launch or install. Choose **More info → Run anyway** if you trust the
download.

## Verify the download

```bash
sha256sum -c SHA256SUMS
```
