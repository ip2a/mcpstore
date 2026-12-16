import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase, main

from desktop_update_manifest import build_manifest, load_notes, validate_manifest

FILES = {
    "darwin-aarch64": "mcpstore.app.tar.gz",
    "windows-x86_64-msi": "mcpstore_1.2.3_x64_en-US.msi",
    "windows-x86_64-nsis": "mcpstore_1.2.3_x64-setup.exe",
    "linux-x86_64-deb": "mcpstore_1.2.3_amd64.deb",
    "linux-x86_64-appimage": "mcpstore_1.2.3_amd64.AppImage",
    "linux-aarch64-deb": "mcpstore_1.2.3_arm64.deb",
    "linux-aarch64-appimage": "mcpstore_1.2.3_aarch64.AppImage",
}
REPO = "https://example.org/repo"
TAG = "v1.2.3"
PUBLISHED_AT = "2026-12-16T04:05:06Z"
NOTES = {
    "zh": ["修复连接实例时的服务列表卡顿。", "Windows 旧版用户更新前请保存工作。"],
    "en": ["Fix service-list stalls while connecting instances.", "Windows users on older versions should save work before updating."],
}


def make_dist(dist: Path) -> dict:
    expected = {}
    for key, name in FILES.items():
        platform = "-".join(key.split("-")[:2])
        directory = dist / f"mcpstore-desktop-{platform}"
        directory.mkdir(exist_ok=True)
        (directory / name).write_bytes(key.encode())
        (directory / f"{name}.sig").write_text(f"{key}\n")
        expected[key] = {"url": f"{REPO}/releases/download/{TAG}/{name}", "signature": key}
    return expected


def build(dist: Path) -> dict:
    return build_manifest(dist, TAG, REPO, notes=NOTES, published_at=PUBLISHED_AT)


class DesktopUpdateTest(TestCase):
    def test_installers_update_like_for_like_with_release_metadata(self):
        with TemporaryDirectory() as temp:
            dist = Path(temp)
            expected = make_dist(dist)
            self.assertEqual(
                build(dist),
                {
                    "version": "1.2.3",
                    "notes": "\n".join(NOTES["en"]),
                    "notes_i18n": NOTES,
                    "pub_date": PUBLISHED_AT,
                    "platforms": expected,
                },
            )

    def test_legacy_and_extended_manifest_schemas_are_compatible(self):
        with TemporaryDirectory() as temp:
            dist = Path(temp)
            platforms = make_dist(dist)
            legacy = {"version": "1.2.3", "platforms": platforms}
            validate_manifest(legacy, TAG)
            wrong = dict(legacy, platforms=dict(platforms, **{"linux-aarch64-deb": platforms["linux-x86_64-deb"]}))
            with self.assertRaisesRegex(ValueError, "Unexpected installer"):
                validate_manifest(wrong, TAG)

            extended = build(dist)
            validate_manifest(extended, TAG)
            # tauri-plugin-updater 2.x reads these fields and ignores unknown
            # top-level fields such as notes_i18n.
            legacy_view = {
                key: extended[key]
                for key in ("version", "notes", "pub_date", "platforms")
            }
            self.assertEqual(legacy_view["version"], legacy["version"])
            self.assertEqual(legacy_view["platforms"], legacy["platforms"])
            self.assertEqual(legacy_view["notes"], "\n".join(NOTES["en"]))
            self.assertEqual(legacy_view["pub_date"], PUBLISHED_AT)

    def test_bad_assets_stop_manifest_generation(self):
        with TemporaryDirectory() as temp:
            dist = Path(temp)
            make_dist(dist)
            missing = dist / "mcpstore-desktop-windows-x86_64/mcpstore_1.2.3_x64_en-US.msi.sig"
            missing.unlink()
            with self.assertRaises(FileNotFoundError):
                build(dist)

        with TemporaryDirectory() as temp:
            dist = Path(temp)
            make_dist(dist)
            empty = dist / "mcpstore-desktop-windows-x86_64/mcpstore_1.2.3_x64-setup.exe.sig"
            empty.write_text(" \n")
            with self.assertRaisesRegex(ValueError, "Empty updater signature"):
                build(dist)

        with TemporaryDirectory() as temp:
            dist = Path(temp)
            make_dist(dist)
            duplicate = dist / "mcpstore-desktop-windows-x86_64/second.msi"
            duplicate.touch()
            with self.assertRaisesRegex(ValueError, "Expected one"):
                build(dist)

        with TemporaryDirectory() as temp:
            dist = Path(temp)
            make_dist(dist)
            old = dist / "mcpstore-desktop-linux-x86_64/mcpstore_1.2.3_amd64.deb"
            new = dist / "mcpstore-desktop-linux-x86_64/mcpstore_1.2.3_arm64.deb"
            old.rename(new)
            old.with_name(old.name + ".sig").rename(new.with_name(new.name + ".sig"))
            with self.assertRaisesRegex(ValueError, "Duplicate release asset name"):
                build(dist)

    def test_notes_match_the_stable_app_tag_and_are_bounded(self):
        with TemporaryDirectory() as temp:
            path = Path(temp) / "desktop-notes.json"
            path.write_text(json.dumps({"version": "1.2.3", **NOTES}))
            self.assertEqual(load_notes(TAG, path), NOTES)
            for bad_tag in ("v1.2.4", "v1.2.3-rc.1", "sdk-v1.2.3"):
                with self.subTest(tag=bad_tag), self.assertRaisesRegex(ValueError, "does not match"):
                    load_notes(bad_tag, path)

            for bad_notes in (
                {"zh": [], "en": ["English"]},
                {"zh": ["中文"], "en": ["English"] * 6},
                {"zh": ["中文"], "en": ["x" * 141]},
                {"zh": ["中文"], "en": ["two\nlines"]},
                {"zh": ["中文"], "en": [""]},
            ):
                with self.subTest(notes=bad_notes):
                    path.write_text(json.dumps({"version": "1.2.3", **bad_notes}))
                    with self.assertRaises(ValueError):
                        load_notes(TAG, path)

    def test_prerelease_and_invalid_dates_cannot_create_public_manifests(self):
        with TemporaryDirectory() as temp:
            dist = Path(temp)
            make_dist(dist)
            with self.assertRaisesRegex(ValueError, "stable App tag"):
                build_manifest(dist, "v1.2.3-rc.1", REPO, notes=NOTES, published_at=PUBLISHED_AT)
            for date in ("2026-12-16", "2026-12-16T04:05:06+00:00", "2026-02-30T04:05:06Z"):
                with self.subTest(date=date), self.assertRaises(ValueError):
                    build_manifest(dist, TAG, REPO, notes=NOTES, published_at=date)


if __name__ == "__main__":
    main()
