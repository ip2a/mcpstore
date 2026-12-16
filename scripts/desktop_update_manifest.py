"""Build and validate the static Tauri updater manifest."""
from __future__ import annotations

import argparse
import json
import re
from datetime import datetime, timezone
from pathlib import Path
from urllib.parse import quote, urlsplit

ROOT = Path(__file__).resolve().parents[1]
NOTES_PATH = ROOT / "release" / "desktop-notes.json"
STABLE_TAG = re.compile(r"v\d+\.\d+\.\d+")
PUB_DATE = re.compile(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z")

# Multiple installer types on one platform must update like-for-like.
# Keep the original macOS lookup key for already-installed clients.
FORMATS = {
    "darwin-aarch64": {"": ".app.tar.gz"},
    "windows-x86_64": {"msi": ".msi", "nsis": ".exe"},
    "linux-x86_64": {"deb": ".deb", "appimage": ".AppImage"},
    "linux-aarch64": {"deb": ".deb", "appimage": ".AppImage"},
}
PLATFORM_KEYS = {
    f"{platform}-{installer}" if installer else platform
    for platform, formats in FORMATS.items()
    for installer in formats
}


def installer_names(version: str) -> dict[str, str]:
    # Keep the signed desktop client's exact target-to-filename contract.
    return {
        "darwin-aarch64": "mcpstore.app.tar.gz",
        "windows-x86_64-msi": f"mcpstore_{version}_x64_en-US.msi",
        "windows-x86_64-nsis": f"mcpstore_{version}_x64-setup.exe",
        "linux-x86_64-deb": f"mcpstore_{version}_amd64.deb",
        "linux-aarch64-deb": f"mcpstore_{version}_arm64.deb",
        "linux-x86_64-appimage": f"mcpstore_{version}_amd64.AppImage",
        "linux-aarch64-appimage": f"mcpstore_{version}_aarch64.AppImage",
    }


def _validate_notes(notes: dict[str, list[str]]) -> dict[str, list[str]]:
    if not isinstance(notes, dict) or set(notes) != {"zh", "en"}:
        raise ValueError("Release notes must contain exactly zh and en")
    for language, entries in notes.items():
        if not isinstance(entries, list) or not 1 <= len(entries) <= 5:
            raise ValueError(f"{language} release notes must contain 1-5 entries")
        for entry in entries:
            if (
                not isinstance(entry, str)
                or not entry.strip()
                or entry != entry.strip()
                or len(entry) > 140
                or "\n" in entry
                or "\r" in entry
            ):
                raise ValueError(
                    f"Invalid {language} release note: expected one non-empty plain-text line of at most 140 characters"
                )
    return notes


def _validate_pub_date(value: str) -> None:
    if not isinstance(value, str) or not PUB_DATE.fullmatch(value):
        raise ValueError("pub_date must be a UTC RFC3339 timestamp with seconds and Z suffix")
    try:
        datetime.strptime(value, "%Y-%m-%dT%H:%M:%SZ")
    except ValueError as error:
        raise ValueError(f"Invalid pub_date: {value}") from error


def load_notes(tag: str, path: Path = NOTES_PATH) -> dict[str, list[str]]:
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or set(data) != {"version", "zh", "en"}:
        raise ValueError("Desktop notes must contain exactly version, zh, and en")
    if not STABLE_TAG.fullmatch(tag) or data["version"] != tag.removeprefix("v"):
        raise ValueError(f"Desktop notes version {data['version']!r} does not match stable App tag {tag!r}")
    return _validate_notes({"zh": data["zh"], "en": data["en"]})


def validate_manifest(manifest: dict, tag: str | None = None) -> None:
    """Accept both legacy manifests and manifests with optional release metadata."""
    if not isinstance(manifest, dict):
        raise ValueError("Updater manifest must be a JSON object")
    version = manifest.get("version")
    if not isinstance(version, str) or not re.fullmatch(r"\d+\.\d+\.\d+", version):
        raise ValueError("Updater manifest version must be X.Y.Z")
    if tag is not None and version != tag.removeprefix("v"):
        raise ValueError(f"Updater manifest version {version} does not match {tag}")
    if "notes" in manifest and not isinstance(manifest["notes"], str):
        raise ValueError("Updater manifest notes must be a string")
    if "notes_i18n" in manifest:
        _validate_notes(manifest["notes_i18n"])
    if "pub_date" in manifest:
        _validate_pub_date(manifest["pub_date"])
    platforms = manifest.get("platforms")
    if not isinstance(platforms, dict) or set(platforms) != PLATFORM_KEYS:
        raise ValueError("Updater manifest must contain exactly the seven desktop platform keys")
    expected = installer_names(version)
    for key, platform in platforms.items():
        if not isinstance(platform, dict):
            raise ValueError(f"Invalid platform entry: {key}")
        url = platform.get("url")
        parsed = urlsplit(url) if isinstance(url, str) else None
        if parsed is None or parsed.scheme != "https" or not parsed.netloc:
            raise ValueError(f"Platform {key} requires an absolute HTTPS URL")
        if parsed.path.rsplit("/", 1)[-1] != expected[key] or parsed.query or parsed.fragment:
            raise ValueError(f"Unexpected installer for {key}: expected {expected[key]}")
        if not isinstance(platform.get("signature"), str) or not platform["signature"].strip():
            raise ValueError(f"Platform {key} requires a non-empty signature")


def build_manifest(
    dist: Path,
    tag: str,
    repo_url: str,
    *,
    notes: dict[str, list[str]],
    published_at: str,
) -> dict:
    if not STABLE_TAG.fullmatch(tag):
        raise ValueError(f"Updater manifests require a stable App tag, received {tag!r}")
    notes = _validate_notes(notes)
    _validate_pub_date(published_at)
    platforms = {}
    names = set()
    for platform, formats in FORMATS.items():
        directory = dist / f"mcpstore-desktop-{platform}"
        for asset in directory.iterdir():
            if asset.name in names:
                raise ValueError(f"Duplicate release asset name: {asset.name}")
            names.add(asset.name)
        for installer, suffix in formats.items():
            matches = list(directory.glob(f"*{suffix}"))
            if len(matches) != 1:
                raise ValueError(f"Expected one *{suffix} in {directory}, found {len(matches)}")
            asset = matches[0]
            signature = asset.with_name(asset.name + ".sig").read_text(encoding="utf-8").strip()
            if not signature:
                raise ValueError(f"Empty updater signature for {asset}")
            key = f"{platform}-{installer}" if installer else platform
            platforms[key] = {
                "url": f"{repo_url}/releases/download/{tag}/{quote(asset.name)}",
                "signature": signature,
            }
    manifest = {
        "version": tag.removeprefix("v"),
        "notes": "\n".join(notes["en"]),
        "notes_i18n": notes,
        "pub_date": published_at,
        "platforms": platforms,
    }
    validate_manifest(manifest, tag)
    return manifest


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dist", nargs="?", type=Path)
    parser.add_argument("tag", nargs="?")
    parser.add_argument("repo_url", nargs="?")
    parser.add_argument("--check-notes", metavar="TAG", help="validate release/desktop-notes.json without building")
    args = parser.parse_args()
    if args.check_notes:
        if any(value is not None for value in (args.dist, args.tag, args.repo_url)):
            parser.error("--check-notes does not accept positional arguments")
        load_notes(args.check_notes)
        print(f"[ok] desktop release notes match {args.check_notes}")
        return
    if args.dist is None or args.tag is None or args.repo_url is None:
        parser.error("dist, tag, and repo_url are required unless --check-notes is used")
    notes = load_notes(args.tag)
    published_at = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    manifest = build_manifest(args.dist, args.tag, args.repo_url, notes=notes, published_at=published_at)
    output = args.dist / "latest.json"
    output.write_text(json.dumps(manifest, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(f"[ok] wrote {output}")


if __name__ == "__main__":
    main()
