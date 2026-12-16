import copy
import json
import shutil
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase, main
from unittest.mock import patch

from desktop_update_manifest import build_manifest
from sync_desktop_downloads import (
    ASSET_CACHE,
    MANIFEST_CACHE,
    require_latest_release,
    sync_downloads,
)

FILES = {
    "darwin-aarch64": "mcpstore.app.tar.gz",
    "windows-x86_64-msi": "mcpstore_1.2.3_x64_en-US.msi",
    "windows-x86_64-nsis": "mcpstore_1.2.3_x64-setup.exe",
    "linux-x86_64-deb": "mcpstore_1.2.3_amd64.deb",
    "linux-x86_64-appimage": "mcpstore_1.2.3_amd64.AppImage",
    "linux-aarch64-deb": "mcpstore_1.2.3_arm64.deb",
    "linux-aarch64-appimage": "mcpstore_1.2.3_aarch64.AppImage",
}
TAG = "v1.2.3"
REPO = "https://example.org/repo"
MIRROR = "https://downloads.example.org"
NOTES = {"zh": ["修复更新。"], "en": ["Fix updates."]}
DATE = "2026-12-16T04:05:06Z"
OLD_MANIFEST = b'{"version":"1.2.2","platforms":"previous complete manifest"}\n'


class FakeStore:
    def __init__(self):
        self.objects = {"latest.json": OLD_MANIFEST}
        self.puts = []
        self.metadata = {}
        self.fail_put = None
        self.corrupt_readback = None

    def put(self, key, source, *, cache_control, content_type):
        self.puts.append(key)
        if key == self.fail_put:
            raise RuntimeError(f"injected put failure: {key}")
        self.objects[key] = source.read_bytes()
        self.metadata[key] = (cache_control, content_type)

    def fetch(self, key, destination):
        data = self.objects[key]
        if key == self.corrupt_readback:
            data += b"corrupt"
        destination.write_bytes(data)


def make_source(root: Path) -> tuple[Path, dict]:
    dist = root / "dist"
    dist.mkdir()
    for key, name in FILES.items():
        platform = "-".join(key.split("-")[:2])
        directory = dist / f"mcpstore-desktop-{platform}"
        directory.mkdir(exist_ok=True)
        (directory / name).write_bytes(f"installer bytes for {key}".encode())
        (directory / f"{name}.sig").write_text(f"signature for {key}\n")
    manifest = build_manifest(dist, TAG, REPO, notes=NOTES, published_at=DATE)
    source = root / "source"
    source.mkdir()
    for directory in dist.iterdir():
        for asset in directory.iterdir():
            shutil.copy(asset, source / asset.name)
    (source / "mcpstore.dmg").write_bytes(b"manual macOS installer")
    (source / "latest.json").write_text(json.dumps(manifest), encoding="utf-8")
    return source, manifest


def confirm_ok(_tag):
    return None


class SyncDesktopDownloadsTest(TestCase):
    def setUp(self):
        print_patch = patch("builtins.print")
        print_patch.start()
        self.addCleanup(print_patch.stop)

    def test_sync_verifies_every_asset_and_publishes_manifest_last(self):
        with TemporaryDirectory() as temp:
            source, original = make_source(Path(temp))
            store = FakeStore()
            confirmations = []
            mirrored = sync_downloads(
                source, TAG, REPO, MIRROR, store, lambda tag: confirmations.append(tag)
            )

            self.assertEqual(confirmations, [TAG, TAG])
            self.assertEqual(len(store.puts), 16)  # 7 installers + 7 signatures + DMG + manifest
            self.assertEqual(store.puts[-1], "latest.json")
            self.assertEqual(store.metadata["latest.json"], (MANIFEST_CACHE, "application/json"))
            asset_key = f"releases/download/{TAG}/mcpstore.app.tar.gz"
            self.assertEqual(store.metadata[asset_key], (ASSET_CACHE, "application/octet-stream"))

            expected = copy.deepcopy(original)
            for platform, entry in expected["platforms"].items():
                name = entry["url"].rsplit("/", 1)[1]
                entry["url"] = f"{MIRROR}/releases/download/{TAG}/{name}"
            self.assertEqual(mirrored, expected)
            self.assertEqual(json.loads(store.objects["latest.json"]), expected)
            for platform in original["platforms"]:
                self.assertEqual(
                    mirrored["platforms"][platform]["signature"],
                    original["platforms"][platform]["signature"],
                )

    def test_interrupted_asset_upload_preserves_previous_manifest(self):
        with TemporaryDirectory() as temp:
            source, _ = make_source(Path(temp))
            store = FakeStore()
            store.fail_put = f"releases/download/{TAG}/mcpstore_1.2.3_x64_en-US.msi"
            with self.assertRaisesRegex(RuntimeError, "injected put failure"):
                sync_downloads(source, TAG, REPO, MIRROR, store, confirm_ok)
            self.assertEqual(store.objects["latest.json"], OLD_MANIFEST)
            self.assertNotIn("latest.json", store.puts)

    def test_readback_corruption_preserves_previous_manifest(self):
        with TemporaryDirectory() as temp:
            source, _ = make_source(Path(temp))
            store = FakeStore()
            store.corrupt_readback = f"releases/download/{TAG}/mcpstore_1.2.3_amd64.deb"
            with self.assertRaisesRegex(ValueError, "length or SHA-256 mismatch"):
                sync_downloads(source, TAG, REPO, MIRROR, store, confirm_ok)
            self.assertEqual(store.objects["latest.json"], OLD_MANIFEST)
            self.assertNotIn("latest.json", store.puts)

    def test_stale_queued_run_cannot_replace_a_newer_manifest(self):
        with TemporaryDirectory() as temp:
            source, _ = make_source(Path(temp))
            store = FakeStore()
            calls = []

            def confirm(tag):
                calls.append(tag)
                if len(calls) == 2:
                    raise ValueError("a newer release became latest")

            with self.assertRaisesRegex(ValueError, "newer release"):
                sync_downloads(source, TAG, REPO, MIRROR, store, confirm)
            self.assertEqual(store.objects["latest.json"], OLD_MANIFEST)
            self.assertNotIn("latest.json", store.puts)

    def test_manifest_upload_failure_keeps_the_complete_previous_pointer(self):
        with TemporaryDirectory() as temp:
            source, _ = make_source(Path(temp))
            store = FakeStore()
            store.fail_put = "latest.json"
            with self.assertRaisesRegex(RuntimeError, "injected put failure"):
                sync_downloads(source, TAG, REPO, MIRROR, store, confirm_ok)
            self.assertEqual(store.objects["latest.json"], OLD_MANIFEST)

    def test_missing_or_mismatched_source_assets_fail_before_upload(self):
        for kind in ("missing", "signature", "version"):
            with self.subTest(kind=kind), TemporaryDirectory() as temp:
                source, manifest = make_source(Path(temp))
                if kind == "missing":
                    (source / "mcpstore_1.2.3_amd64.deb").unlink()
                elif kind == "signature":
                    (source / "mcpstore_1.2.3_amd64.deb.sig").write_text("wrong signature")
                else:
                    manifest["version"] = "1.2.4"
                    (source / "latest.json").write_text(json.dumps(manifest))
                store = FakeStore()
                with self.assertRaises((ValueError, FileNotFoundError)):
                    sync_downloads(source, TAG, REPO, MIRROR, store, confirm_ok)
                self.assertEqual(store.puts, [])
                self.assertEqual(store.objects["latest.json"], OLD_MANIFEST)

    def test_only_current_public_stable_latest_is_eligible(self):
        valid = {"tagName": TAG, "isDraft": False, "isPrerelease": False}
        require_latest_release(valid, TAG)
        invalid_releases = (
            {**valid, "tagName": "v1.2.4"},
            {**valid, "isDraft": True},
            {**valid, "isPrerelease": True},
        )
        for release in invalid_releases:
            with self.subTest(release=release), self.assertRaises(ValueError):
                require_latest_release(release, TAG)
        for tag in ("v1.2.3-rc.1", "sdk-v1.2.3", "latest"):
            with self.subTest(tag=tag), self.assertRaises(ValueError):
                require_latest_release(valid, tag)


if __name__ == "__main__":
    main()
