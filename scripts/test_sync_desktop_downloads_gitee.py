import base64
import json
import shutil
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase, main
from functools import partial
from unittest.mock import patch

from desktop_update_manifest import build_manifest
from sync_desktop_downloads_gitee import (
    UPDATER_BRANCH,
    UPDATER_PATH,
    GiteeRepo,
    sync_downloads_gitee as sync,
)

sync_downloads_gitee = partial(sync, commit="a" * 40)

# Exact release asset name per updater platform target.
FILES = {
    "darwin-aarch64": "mcpstore.app.tar.gz",
    "windows-x86_64-msi": "mcpstore_1.2.3_x64_en-US.msi",
    "windows-x86_64-nsis": "mcpstore_1.2.3_x64-setup.exe",
    "linux-x86_64-deb": "mcpstore_1.2.3_amd64.deb",
    "linux-x86_64-appimage": "mcpstore_1.2.3_amd64.AppImage",
    "linux-aarch64-deb": "mcpstore_1.2.3_arm64.deb",
    "linux-aarch64-appimage": "mcpstore_1.2.3_aarch64.AppImage",
}
DMG = "mcpstore_1.2.3_aarch64.dmg"
GITEE_ASSET_TARGETS = {
    "darwin-aarch64": ("mcpstore.app.tar.gz", "mcpstore.app.tar.gz.sig"),
    "windows-x86_64-msi": ("mcpstore_1.2.3_x64_en-US.msi", "mcpstore_1.2.3_x64_en-US.msi.sig"),
    "windows-x86_64-nsis": ("mcpstore_1.2.3_x64-setup.exe", "mcpstore_1.2.3_x64-setup.exe.sig"),
    "linux-x86_64-deb": ("mcpstore_1.2.3_amd64.deb", "mcpstore_1.2.3_amd64.deb.sig"),
    "linux-x86_64-appimage": (),  # AppImages stay GitHub-only, no Gitee assets
    "linux-aarch64-deb": ("mcpstore_1.2.3_arm64.deb", "mcpstore_1.2.3_arm64.deb.sig"),
    "linux-aarch64-appimage": (),  # AppImages stay GitHub-only, no Gitee assets
    "manual-install": (DMG,),  # not an updater target; mirrored for manual installs
}
EXPECTED_UPLOADS = sorted(
    name for names in GITEE_ASSET_TARGETS.values() for name in names
)
TAG = "v1.2.3"
REPO = "https://github.com/ip2a/mcpstore"
GITEE_REPO = "ip2a/mcpstore"
RAW_URL = f"https://gitee.com/{GITEE_REPO}/raw/{UPDATER_BRANCH}/{UPDATER_PATH}"
NOTES = {"zh": ["修复更新。"], "en": ["Fix updates."]}
DATE = "2026-12-16T04:05:06Z"
OLD_POINTER = b'{"version":"1.2.2","platforms":"previous complete manifest"}\n'


def encode_pointer(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


class FakeGitee:
    def __init__(self):
        self.download_prefix = f"https://gitee.com/{GITEE_REPO}/releases/download/"
        self.releases = {}
        self.attachments = {}
        self.objects = {}
        self.branch = None
        self.branch_refs = None
        self.files = {}
        self.events = []
        self.raw_failures = 0
        self.fail_upload = None

    def check_commit(self, tag, expected):
        assert tag == TAG and expected == "a" * 40

    def get_release_by_tag(self, tag):
        return self.releases.get(tag)

    def create_release(self, tag, *, body, commit):
        assert tag not in self.releases, "would recreate an existing release"
        release = {
            "id": 100 + len(self.releases),
            "tag_name": tag,
            "name": tag,
            "body": body,
            "prerelease": False,
            "target_commitish": commit,
        }
        self.releases[tag] = release
        self.attachments[release["id"]] = []
        self.events.append(f"create-release:{tag}")
        return release

    def list_attachments(self, release_id):
        return [dict(entry) for entry in self.attachments[release_id]]

    def upload_attachment(self, release_id, path):
        if path.name == self.fail_upload:
            raise RuntimeError(f"injected upload failure: {path.name}")
        assert not any(
            entry["name"] == path.name for entry in self.attachments[release_id]
        ), f"would duplicate attachment {path.name}"
        data = path.read_bytes()
        self.objects[path.name] = data
        self.attachments[release_id].append({
            "name": path.name,
            "size": len(data),
            "browser_download_url": f"https://gitee.com/{GITEE_REPO}/releases/download/{TAG}/{path.name}",
        })
        self.events.append(f"upload:{path.name}")

    def branch_exists(self):
        return self.branch is not None

    def create_branch(self, refs):
        assert self.branch is None
        self.branch = UPDATER_BRANCH
        self.branch_refs = refs
        self.events.append(f"create-branch:{refs}")

    def get_file(self, ref, path):
        entry = self.files.get((ref, path))
        return dict(entry) if entry else None

    def create_file(self, path, *, branch, content, message):
        self.branch = branch
        self.files[(branch, path)] = {"sha": f"blob-{len(self.files)}", "content": content}
        self.events.append(f"publish:{path}")

    def update_file(self, path, *, branch, content, sha, message):
        assert self.files[(branch, path)]["sha"] == sha, "stale blob sha"
        self.files[(branch, path)]["content"] = content
        self.events.append(f"publish:{path}")

    def download(self, url, destination):
        if "/raw/" in url:
            branch, path = url.split("/raw/", 1)[1].split("/", 1)
            entry = self.files.get((branch, path))
            data = base64.b64decode(entry["content"]) if entry else b""
            if entry and self.raw_failures:
                self.raw_failures -= 1
                data = b"stale CDN copy of the previous manifest"
            destination.write_bytes(data)
            return
        destination.write_bytes(self.objects[url.rsplit("/", 1)[1]])

    def raw_url(self):
        return RAW_URL

    def published_pointer(self):
        return base64.b64decode(self.files[(UPDATER_BRANCH, UPDATER_PATH)]["content"])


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
    (source / DMG).write_bytes(b"manual macOS installer")
    (source / "latest.json").write_text(json.dumps(manifest), encoding="utf-8")
    return source, manifest


def seed_release(gitee: FakeGitee, source: Path, *, attachments: bool = True):
    gitee.create_release(TAG, body="pre-existing release", commit="a" * 40)
    if attachments:
        for name in EXPECTED_UPLOADS:
            origin = source / name
            gitee.objects[name] = origin.read_bytes()
            gitee.attachments[gitee.releases[TAG]["id"]].append({
                "name": name,
                "size": origin.stat().st_size,
                "browser_download_url": f"https://gitee.com/{GITEE_REPO}/releases/download/{TAG}/{name}",
            })


class SyncDesktopDownloadsGiteeTest(TestCase):
    def setUp(self):
        print_patch = patch("builtins.print")
        print_patch.start()
        self.addCleanup(print_patch.stop)

    def test_mirror_uploads_exact_assets_and_publishes_manifest_last(self):
        with TemporaryDirectory() as temp:
            source, original = make_source(Path(temp))
            gitee = FakeGitee()
            confirmations = []
            mirrored = sync_downloads_gitee(
                source, TAG, REPO, gitee, lambda tag: confirmations.append(tag)
            )

            uploads = [event for event in gitee.events if event.startswith("upload:")]
            self.assertEqual(
                [event.split(":", 1)[1] for event in uploads], EXPECTED_UPLOADS
            )
            for target, names in GITEE_ASSET_TARGETS.items():
                for name in names:
                    self.assertIn(f"upload:{name}", uploads)
                if target.endswith("appimage"):
                    self.assertEqual(names, ())
            self.assertNotIn(f"upload:mcpstore_1.2.3_amd64.AppImage", uploads)
            self.assertNotIn(f"upload:mcpstore_1.2.3_amd64.AppImage.sig", uploads)
            self.assertEqual(gitee.events[-1], f"publish:{UPDATER_PATH}")
            self.assertEqual(gitee.events[0], f"create-release:{TAG}")
            self.assertIn(f"create-branch:{TAG}", gitee.events)
            self.assertEqual(gitee.branch_refs, TAG)
            self.assertEqual(confirmations, [TAG, TAG])

            expected = json.loads(gitee.published_pointer())
            self.assertEqual(mirrored, expected)
            for platform, name in FILES.items():
                entry = mirrored["platforms"][platform]
                self.assertEqual(entry["signature"], f"signature for {platform}")
                if platform.endswith("appimage"):
                    self.assertEqual(
                        entry["url"], f"{REPO}/releases/download/{TAG}/{name}"
                    )
                else:
                    self.assertEqual(
                        entry["url"],
                        f"https://gitee.com/{GITEE_REPO}/releases/download/{TAG}/{name}",
                    )
            self.assertEqual(mirrored["version"], "1.2.3")
            self.assertEqual(mirrored["pub_date"], DATE)

    def test_rerun_skips_existing_attachments_without_duplicates_or_overwrites(self):
        with TemporaryDirectory() as temp:
            source, _ = make_source(Path(temp))
            gitee = FakeGitee()
            seed_release(gitee, source)
            pointer = sync_downloads_gitee(source, TAG, REPO, gitee, lambda _tag: None)
            self.assertEqual(
                [event for event in gitee.events if event.startswith("upload:")], []
            )
            release_id = gitee.releases[TAG]["id"]
            self.assertEqual(
                [entry["name"] for entry in gitee.list_attachments(release_id)],
                EXPECTED_UPLOADS,
            )
            self.assertEqual(json.loads(gitee.published_pointer()), pointer)

    def test_runner_mode_skips_byte_readbacks_but_publishes_the_same_pointer(self):
        with TemporaryDirectory() as temp:
            source, _ = make_source(Path(temp))
            runner = FakeGitee()
            seed_release(runner, source)
            runner.objects = {}  # any byte readback would explode
            pointer = sync_downloads_gitee(
                source, TAG, REPO, runner, lambda _tag: None, verify_bytes=False
            )
            self.assertEqual(
                [event for event in runner.events if event.startswith("upload:")], []
            )
            self.assertEqual(json.loads(runner.published_pointer()), pointer)
            # The runner publishes exactly what a full run publishes, so runs
            # may interleave across modes without a manifest conflict.
            full = FakeGitee()
            seed_release(full, source)
            sync_downloads_gitee(source, TAG, REPO, full, lambda _tag: None)
            self.assertEqual(
                full.published_pointer(), runner.published_pointer()
            )

    def test_runner_mode_still_fails_on_a_tampered_attachment_url(self):
        with TemporaryDirectory() as temp:
            source, _ = make_source(Path(temp))
            gitee = FakeGitee()
            seed_release(gitee, source)
            release_id = gitee.releases[TAG]["id"]
            gitee.attachments[release_id][0]["browser_download_url"] = (
                f"https://gitee.com/{GITEE_REPO}/releases/download/v9.9.9/"
                + gitee.attachments[release_id][0]["name"]
            )
            with self.assertRaisesRegex(ValueError, "Unexpected Gitee attachment URL"):
                sync_downloads_gitee(
                    source, TAG, REPO, gitee, lambda _tag: None, verify_bytes=False
                )
            self.assertNotIn(f"publish:{UPDATER_PATH}", gitee.events)

    def test_existing_attachment_with_different_content_fails_loudly(self):
        with TemporaryDirectory() as temp:
            source, _ = make_source(Path(temp))
            gitee = FakeGitee()
            seed_release(gitee, source)
            gitee.objects["mcpstore_1.2.3_amd64.deb"] = b"tampered bytes"
            with self.assertRaisesRegex(ValueError, "length or SHA-256 mismatch"):
                sync_downloads_gitee(source, TAG, REPO, gitee, lambda _tag: None)
            self.assertNotIn(f"publish:{UPDATER_PATH}", gitee.events)
            self.assertEqual(gitee.objects["mcpstore_1.2.3_amd64.deb"], b"tampered bytes")

    def test_duplicate_existing_attachment_names_stop_the_mirror(self):
        with TemporaryDirectory() as temp:
            source, _ = make_source(Path(temp))
            gitee = FakeGitee()
            seed_release(gitee, source)
            release_id = gitee.releases[TAG]["id"]
            gitee.attachments[release_id].append(dict(gitee.attachments[release_id][0]))
            with self.assertRaisesRegex(ValueError, "Duplicate Gitee release attachment"):
                sync_downloads_gitee(source, TAG, REPO, gitee, lambda _tag: None)
            self.assertEqual(gitee.events, [f"create-release:{TAG}"])

    def test_missing_or_mismatched_source_assets_fail_before_any_gitee_call(self):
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
                gitee = FakeGitee()
                with self.assertRaises((ValueError, FileNotFoundError)):
                    sync_downloads_gitee(source, TAG, REPO, gitee, lambda _tag: None)
                self.assertEqual(gitee.events, [])

    def test_newer_updater_pointer_is_never_rolled_back(self):
        with TemporaryDirectory() as temp:
            source, _ = make_source(Path(temp))
            gitee = FakeGitee()
            sync_downloads_gitee(source, TAG, REPO, gitee, lambda _tag: None)
            newer = json.loads(gitee.published_pointer())
            newer["version"] = "1.3.0"
            gitee.files[(UPDATER_BRANCH, UPDATER_PATH)]["content"] = encode_pointer(
                json.dumps(newer).encode()
            )
            publishes = gitee.events.count(f"publish:{UPDATER_PATH}")
            with self.assertRaisesRegex(ValueError, "newer updater pointer"):
                sync_downloads_gitee(source, TAG, REPO, gitee, lambda _tag: None)
            self.assertEqual(
                gitee.events.count(f"publish:{UPDATER_PATH}"), publishes
            )
            self.assertEqual(
                json.loads(gitee.published_pointer())["version"], "1.3.0"
            )

    def test_interrupted_attachment_upload_keeps_previous_pointer(self):
        with TemporaryDirectory() as temp:
            source, _ = make_source(Path(temp))
            gitee = FakeGitee()
            gitee.create_release(TAG, body="pre-existing release", commit="a" * 40)
            gitee.branch = UPDATER_BRANCH
            gitee.files[(UPDATER_BRANCH, UPDATER_PATH)] = {
                "sha": "blob-old",
                "content": encode_pointer(OLD_POINTER),
            }
            gitee.fail_upload = "mcpstore_1.2.3_amd64.deb"
            with self.assertRaisesRegex(RuntimeError, "injected upload failure"):
                sync_downloads_gitee(source, TAG, REPO, gitee, lambda _tag: None)
            self.assertEqual(gitee.published_pointer(), OLD_POINTER)
            self.assertNotIn(f"publish:{UPDATER_PATH}", gitee.events)

    def test_raw_readback_retries_until_the_gitee_cdn_turns_over(self):
        with TemporaryDirectory() as temp:
            source, _ = make_source(Path(temp))
            gitee = FakeGitee()
            gitee.raw_failures = 2
            waits = []
            sync_downloads_gitee(
                source, TAG, REPO, gitee, lambda _tag: None,
                raw_attempts=3, sleep=waits.append,
            )
            self.assertEqual(waits, [20, 40])
            self.assertEqual(gitee.raw_url(), RAW_URL)

        with TemporaryDirectory() as temp:
            source, _ = make_source(Path(temp))
            gitee = FakeGitee()
            gitee.raw_failures = 10 ** 9
            with self.assertRaisesRegex(ValueError, "never matched the published manifest"):
                sync_downloads_gitee(
                    source, TAG, REPO, gitee, lambda _tag: None,
                    raw_attempts=1, sleep=lambda _s: None,
                )
            # The pointer itself was published; only the CDN readback failed.
            self.assertIn(f"publish:{UPDATER_PATH}", gitee.events)

    def test_prerelease_or_uncommitted_gitee_release_is_refused(self):
        with TemporaryDirectory() as temp:
            source, _ = make_source(Path(temp))
            for field, value in (
                ("prerelease", True),
                ("target_commitish", "abc123"),
                ("target_commitish", "b" * 40),
                ("tag_name", "v9.9.9"),
            ):
                with self.subTest(field=field):
                    gitee = FakeGitee()
                    release = gitee.create_release(TAG, body="broken", commit="a" * 40)
                    release[field] = value
                    with self.assertRaisesRegex(
                        ValueError, "not a public stable release"
                    ):
                        sync_downloads_gitee(source, TAG, REPO, gitee, lambda _tag: None)
                    self.assertNotIn(f"publish:{UPDATER_PATH}", gitee.events)

    def test_authenticated_request_does_not_follow_redirects_or_expose_token(self):
        gitee = GiteeRepo(GITEE_REPO, "test-secret")
        with patch("subprocess.run") as run:
            run.return_value.returncode = 0
            run.return_value.stdout = "302"
            with self.assertRaisesRegex(RuntimeError, "HTTP 302"):
                gitee.create_release(TAG, body="test", commit="a" * 40)
            self.assertNotIn("test-secret", str(run.call_args.args))
            self.assertNotIn("-L", run.call_args.args[0])
            self.assertEqual(run.call_args.kwargs["input"], "Authorization: Bearer test-secret\n")

    def test_same_version_pointer_is_immutable(self):
        with TemporaryDirectory() as temp:
            source, _ = make_source(Path(temp))
            gitee = FakeGitee()
            sync_downloads_gitee(source, TAG, REPO, gitee, lambda _: None)
            events = list(gitee.events)
            sync_downloads_gitee(source, TAG, REPO, gitee, lambda _: None)
            self.assertEqual(events, gitee.events)
            gitee.files[(UPDATER_BRANCH, UPDATER_PATH)]["content"] = encode_pointer(b'{"version":"1.2.3"}')
            with self.assertRaisesRegex(ValueError, "Conflicting updater manifest"):
                sync_downloads_gitee(source, TAG, REPO, gitee, lambda _: None)

    def test_gitee_repo_client_guards_token_and_urls(self):
        with self.assertRaisesRegex(ValueError, "access token is required"):
            GiteeRepo(GITEE_REPO, "")
        with self.assertRaisesRegex(ValueError, "Invalid Gitee repository"):
            GiteeRepo("not-a-repo", "token")
        gitee = GiteeRepo(GITEE_REPO, "token")
        self.assertEqual(gitee.raw_url(), RAW_URL)
        with TemporaryDirectory() as temp:
            with self.assertRaisesRegex(ValueError, "Refusing to download"):
                gitee.download("http://gitee.com/ip2a/mcpstore/raw/updater/latest.json", Path(temp) / "x")
            with self.assertRaisesRegex(ValueError, "Refusing to download"):
                gitee.download(
                    f"{RAW_URL}?access_token=leaked", Path(temp) / "x"
                )


if __name__ == "__main__":
    main()
