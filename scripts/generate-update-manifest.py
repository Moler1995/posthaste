#!/usr/bin/env python3
"""Generate and sign the auto-update manifest for a release directory.

Usage:
  scripts/generate-update-manifest.py --tag v0.3.0 --assets-dir release-assets \
      --signing-key /path/to/update-key.pem

The manifest is signed as exact bytes with OpenSSL Ed25519; the app embeds the
matching raw public key and verifies update-manifest.sig before trusting any
manifest field.
"""
import argparse
import hashlib
import json
import os
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path

REPO = "Moler1995/posthaste"
ASSETS = [
    ("windows", "x86_64", "installer", "posthaste-{version}-windows-x86_64-setup.exe"),
    ("windows", "x86_64", "portable", "posthaste-{version}-windows-x86_64.zip"),
    ("macos", "universal", "app_zip", "posthaste-{version}-macos-universal.zip"),
]


def sha256_size(path: Path):
    digest = hashlib.sha256()
    size = 0
    with path.open("rb") as handle:
        while True:
            chunk = handle.read(1024 * 1024)
            if not chunk:
                break
            digest.update(chunk)
            size += len(chunk)
    return digest.hexdigest(), size


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--tag", required=True, help="release tag, e.g. v0.3.0")
    parser.add_argument("--assets-dir", required=True)
    parser.add_argument("--signing-key", required=True)
    parser.add_argument("--published-at", default=None)
    args = parser.parse_args()

    tag = args.tag.strip()
    if not tag.startswith("v"):
        raise SystemExit(f"release tag must start with v: {tag!r}")
    version = tag[1:]
    assets_dir = Path(args.assets_dir)
    key = Path(args.signing_key)
    if not key.is_file():
        raise SystemExit(f"signing key does not exist: {key}")
    published_at = args.published_at or os.environ.get("POSTHASTE_RELEASE_TIMESTAMP")
    if not published_at:
        published_at = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")

    assets = []
    for platform, arch, kind, template in ASSETS:
        name = template.format(version=version)
        path = assets_dir / name
        if not path.is_file():
            raise SystemExit(f"release asset is missing: {path}")
        digest, size = sha256_size(path)
        if size <= 0:
            raise SystemExit(f"release asset is empty: {path}")
        assets.append(
            {
                "platform": platform,
                "arch": arch,
                "kind": kind,
                "url": f"https://github.com/{REPO}/releases/download/{tag}/{name}",
                "sha256": digest,
                "size": size,
            }
        )

    manifest = {
        "schema": 1,
        "version": version,
        "published_at": published_at,
        "notes_url": f"https://github.com/{REPO}/releases/tag/{tag}",
        "assets": assets,
    }
    manifest_path = assets_dir / "update-manifest.json"
    manifest_bytes = json.dumps(manifest, separators=(",", ":"), sort_keys=True).encode("utf-8")
    manifest_path.write_bytes(manifest_bytes)
    signature_path = assets_dir / "update-manifest.sig"
    subprocess.run(
        [
            "openssl",
            "pkeyutl",
            "-sign",
            "-rawin",
            "-inkey",
            str(key),
            "-in",
            str(manifest_path),
            "-out",
            str(signature_path),
        ],
        check=True,
    )
    if signature_path.stat().st_size != 64:
        raise SystemExit("openssl did not produce a 64-byte Ed25519 signature")
    print(manifest_bytes.decode("utf-8"))


if __name__ == "__main__":
    main()
