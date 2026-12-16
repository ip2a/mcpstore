#!/usr/bin/env python3
"""Mirror one public stable desktop release to R2, publishing latest.json last."""
from __future__ import annotations

import argparse
import copy
import hashlib
import json
import os
import re
import subprocess
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Callable
from urllib.parse import quote, unquote, urlsplit

from desktop_update_manifest import STABLE_TAG, validate_manifest

ASSET_CACHE = "public, max-age=31536000, immutable"
MANIFEST_CACHE = "public, max-age=300"


class AwsR2Store:
    def __init__(self, bucket: str, account_id: str):
        if not re.fullmatch(r"[a-z0-9][a-z0-9-]{1,61}[a-z0-9]", bucket):
            raise ValueError("Invalid R2 bucket name")
        if not re.fullmatch(r"[0-9a-f]{32}", account_id):
            raise ValueError("Invalid Cloudflare account ID")
        self.bucket = bucket
        self.endpoint = f"https://{account_id}.r2.cloudflarestorage.com"

    def put(self, key: str, source: Path, *, cache_control: str, content_type: str) -> None:
        subprocess.run(
            [
                "aws", "s3api", "put-object",
                "--bucket", self.bucket,
                "--key", key,
                "--body", str(source),
                "--cache-control", cache_control,
                "--content-type", content_type,
                "--endpoint-url", self.endpoint,
            ],
            check=True,
        )

    def fetch(self, key: str, destination: Path) -> None:
        subprocess.run(
            [
                "aws", "s3api", "get-object",
                "--bucket", self.bucket,
                "--key", key,
                "--endpoint-url", self.endpoint,
                str(destination),
            ],
            check=True,
        )


def require_latest_release(release: dict, tag: str) -> None:
    if not STABLE_TAG.fullmatch(tag):
        raise ValueError(f"R2 sync requires a stable App tag, received {tag!r}")
    if (
        release.get("tagName") != tag
        or release.get("isDraft") is not False
        or release.get("isPrerelease") is not False
    ):
        raise ValueError(f"Refusing to sync {tag}: it is not the current public stable latest release")


def confirm_latest_release(tag: str) -> None:
    result = subprocess.run(
        ["gh", "release", "view", "--json", "tagName,isDraft,isPrerelease"],
        check=True,
        capture_output=True,
        text=True,
    )
    require_latest_release(json.loads(result.stdout), tag)


def _base_url(value: str, *, root_only: bool = False) -> str:
    parsed = urlsplit(value)
    if (
        parsed.scheme != "https"
        or not parsed.netloc
        or parsed.query
        or parsed.fragment
        or (root_only and parsed.path not in ("", "/"))
    ):
        raise ValueError(f"Expected an absolute HTTPS URL without query or fragment: {value!r}")
    return value.rstrip("/")


def _asset_name(url: str, source_prefix: str) -> str:
    if not url.startswith(source_prefix):
        raise ValueError(f"Updater URL is outside the fixed source release: {url}")
    encoded = url[len(source_prefix):]
    name = unquote(encoded)
    if (
        not name
        or name in (".", "..", "latest.json")
        or "/" in name
        or "\\" in name
        or quote(name) != encoded
    ):
        raise ValueError(f"Invalid updater asset name: {name!r}")
    return name


def _nonempty_file(path: Path) -> Path:
    if not path.is_file() or path.stat().st_size == 0:
        raise ValueError(f"Missing or empty desktop release asset: {path}")
    return path


def collect_assets(source: Path, manifest: dict, tag: str, repo_url: str) -> tuple[dict[str, Path], dict[str, str]]:
    source_prefix = f"{repo_url}/releases/download/{tag}/"
    assets: dict[str, Path] = {}
    installer_names: dict[str, str] = {}
    for platform in sorted(manifest["platforms"]):
        entry = manifest["platforms"][platform]
        name = _asset_name(entry["url"], source_prefix)
        if name in assets or (name + ".sig") in assets:
            raise ValueError(f"Duplicate desktop release asset: {name}")
        package = _nonempty_file(source / name)
        signature_path = source / f"{name}.sig"
        signature = signature_path.read_text(encoding="utf-8").strip()
        if not signature or signature != entry["signature"]:
            raise ValueError(f"Source signature does not match the fixed manifest for {name}")
        assets[name] = package
        assets[name + ".sig"] = _nonempty_file(signature_path)
        installer_names[platform] = name
    manual_installers = sorted(source.glob("*.dmg"))
    if len(manual_installers) != 1:
        raise ValueError(f"Expected one macOS DMG for manual installation, found {len(manual_installers)}")
    dmg = _nonempty_file(manual_installers[0])
    if dmg.name in assets:
        raise ValueError(f"Duplicate desktop release asset: {dmg.name}")
    assets[dmg.name] = dmg
    return assets, installer_names


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as file:
        for block in iter(lambda: file.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def _verify_readback(source: Path, downloaded: Path, key: str) -> None:
    source_hash = _sha256(source)
    if source.stat().st_size != downloaded.stat().st_size or source_hash != _sha256(downloaded):
        raise ValueError(f"R2 readback length or SHA-256 mismatch for {key}")
    print(f"[ok] {key}: {source.stat().st_size} bytes, sha256 {source_hash}")


def sync_downloads(
    source: Path,
    tag: str,
    repo_url: str,
    base_url: str,
    store,
    confirm_latest: Callable[[str], None],
) -> dict:
    require_latest_release({"tagName": tag, "isDraft": False, "isPrerelease": False}, tag)
    repo_url = _base_url(repo_url)
    base_url = _base_url(base_url, root_only=True)
    manifest = json.loads((source / "latest.json").read_text(encoding="utf-8"))
    validate_manifest(manifest, tag)
    assets, installer_names = collect_assets(source, manifest, tag, repo_url)
    confirm_latest(tag)

    with TemporaryDirectory() as temp:
        readback = Path(temp)
        for index, name in enumerate(sorted(assets)):
            key = f"releases/download/{tag}/{name}"
            local = assets[name]
            store.put(key, local, cache_control=ASSET_CACHE, content_type="application/octet-stream")
            downloaded = readback / f"asset-{index}"
            store.fetch(key, downloaded)
            _verify_readback(local, downloaded, key)

        # A queued older run must not replace a newer release's pointer.
        confirm_latest(tag)
        mirrored = copy.deepcopy(manifest)
        for platform, name in installer_names.items():
            mirrored["platforms"][platform]["url"] = (
                f"{base_url}/releases/download/{tag}/{quote(name)}"
            )
        validate_manifest(mirrored, tag)
        local_manifest = readback / "latest.json"
        local_manifest.write_text(json.dumps(mirrored, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        store.put("latest.json", local_manifest, cache_control=MANIFEST_CACHE, content_type="application/json")
        downloaded_manifest = readback / "latest-readback.json"
        store.fetch("latest.json", downloaded_manifest)
        _verify_readback(local_manifest, downloaded_manifest, "latest.json")
    return mirrored


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="flat directory downloaded from one fixed GitHub release tag")
    parser.add_argument("tag")
    parser.add_argument("repo_url")
    parser.add_argument("base_url", help="configured public HTTPS origin for the R2 bucket")
    parser.add_argument("--bucket", required=True)
    parser.add_argument("--account-id", required=True)
    args = parser.parse_args()
    for name in ("AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"):
        if not os.environ.get(name):
            raise SystemExit(f"[error] {name} is required for the explicitly configured R2 sync")
    store = AwsR2Store(args.bucket, args.account_id)
    sync_downloads(args.source, args.tag, args.repo_url, args.base_url, store, confirm_latest_release)
    print(f"[ok] synchronized {args.tag}; latest.json was published last")


if __name__ == "__main__":
    main()
