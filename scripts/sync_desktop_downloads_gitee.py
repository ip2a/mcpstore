#!/usr/bin/env python3
"""Mirror one public stable desktop release to Gitee, publishing latest.json last."""
from __future__ import annotations

import argparse
import base64
import copy
import json
import os
import re
import subprocess
import time
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Callable
from urllib.parse import quote

from desktop_update_manifest import STABLE_TAG, validate_manifest
from sync_desktop_downloads import (
    _base_url,
    _verify_readback,
    collect_assets,
    confirm_latest_release,
)

UPDATER_BRANCH = "updater"
UPDATER_PATH = "latest.json"


def _mirrors_via_gitee(platform: str) -> bool:
    # AppImage targets stay GitHub-only: they are not uploaded to the Gitee
    # release, so their updater URLs and signatures pass through unchanged.
    return not platform.endswith("-appimage")


class GiteeError(RuntimeError):
    def __init__(self, status: int, method: str, url: str):
        super().__init__(f"Gitee {method} {url} answered HTTP {status}")
        self.status = status


class GiteeRepo:
    """Thin Gitee v5 client. The access token travels only in a request
    header: never in a URL, a payload, or an error message."""

    def __init__(self, repo: str, token: str):
        if repo != "ip2a/mcpstore":
            raise ValueError("Invalid Gitee repository, expected owner/name")
        if not token:
            raise ValueError("A Gitee access token is required")
        self.repo = repo
        self.api = f"https://gitee.com/api/v5/repos/{repo}"
        self.download_prefix = f"https://gitee.com/{repo}/releases/download/"
        if "\n" in token or "\r" in token:
            raise ValueError("Invalid token")
        self._header = f"Authorization: Bearer {token}\n"

    def _request(
        self,
        url: str,
        *,
        method: str = "GET",
        authed: bool = False,
        json_body: dict | None = None,
        form_file: Path | None = None,
    ):
        if not url.startswith(self.api + "/") or "access_token" in url:
            raise ValueError("Refusing unexpected Gitee API URL")
        with TemporaryDirectory() as temp:
            body = Path(temp) / "body"
            args = [
                "curl", "-q", "-sS", "--max-time", "600", "-X", method,
                "-o", str(body), "-w", "%{http_code}", url,
            ]
            if authed:
                args += ["--header", "@-"]
            if json_body is not None:
                payload = Path(temp) / "payload.json"
                payload.write_text(json.dumps(json_body), encoding="utf-8")
                args += ["-H", "Content-Type: application/json", "--data-binary", f"@{payload}"]
            if form_file is not None:
                args += ["--form", f"file=@{form_file}"]
            result = subprocess.run(args, input=self._header if authed else None, capture_output=True, text=True)
            if result.returncode != 0:
                raise RuntimeError(f"Gitee {method} {url} failed (curl {result.returncode})")
            status = int(result.stdout.strip())
            payload = body.read_text(encoding="utf-8", errors="replace") if body.exists() else ""
        if not 200 <= status < 300:
            raise GiteeError(status, method, url)
        return status, json.loads(payload) if payload else None

    def check_commit(self, tag: str, expected: str) -> None:
        _, commit = self._request(f"{self.api}/commits/{quote(tag)}")
        if not isinstance(commit, dict) or commit.get("sha") != expected:
            raise ValueError(f"Sync the Gitee source tag {tag} to the GitHub commit before mirroring")

    def get_release_by_tag(self, tag: str) -> dict | None:
        # Gitee answers HTTP 200 with a null body when the tag has no release.
        _, body = self._request(f"{self.api}/releases/tags/{quote(tag)}")
        return body if isinstance(body, dict) else None

    def create_release(self, tag: str, *, body: str, commit: str) -> dict:
        payload = {
            "tag_name": tag,
            "name": tag,
            "body": body,
            "prerelease": False,
            "target_commitish": commit,
        }
        _, created = self._request(f"{self.api}/releases", method="POST", authed=True, json_body=payload)
        return created

    def list_attachments(self, release_id: int) -> list[dict]:
        _, listed = self._request(f"{self.api}/releases/{release_id}/attach_files")
        if not isinstance(listed, list):
            raise ValueError("Invalid Gitee attachment list")
        return listed

    def upload_attachment(self, release_id: int, path: Path) -> None:
        self._request(
            f"{self.api}/releases/{release_id}/attach_files",
            method="POST",
            authed=True,
            form_file=path,
        )

    def branch_exists(self) -> bool:
        try:
            self._request(f"{self.api}/branches/{UPDATER_BRANCH}")
            return True
        except GiteeError as error:
            if error.status == 404:
                return False
            raise

    def create_branch(self, refs: str) -> None:
        payload = {"branch_name": UPDATER_BRANCH, "refs": refs}
        self._request(f"{self.api}/branches", method="POST", authed=True, json_body=payload)

    def get_file(self, ref: str, path: str) -> dict | None:
        try:
            _, body = self._request(f"{self.api}/contents/{path}?ref={quote(ref)}")
            return body if isinstance(body, dict) else None
        except GiteeError as error:
            if error.status == 404:
                return None
            raise

    def create_file(self, path: str, *, branch: str, content: str, message: str) -> None:
        payload = {"content": content, "branch": branch, "message": message}
        self._request(f"{self.api}/contents/{path}", method="POST", authed=True, json_body=payload)

    def update_file(self, path: str, *, branch: str, content: str, sha: str, message: str) -> None:
        payload = {"content": content, "branch": branch, "sha": sha, "message": message}
        self._request(f"{self.api}/contents/{path}", method="PUT", authed=True, json_body=payload)

    def download(self, url: str, destination: Path) -> None:
        if not url.startswith("https://gitee.com/") or "access_token" in url:
            raise ValueError("Refusing to download from an unexpected URL")
        subprocess.run(
            ["curl", "-q", "-sS", "-L", "--proto", "=https", "--max-time", "600", "--fail", "--output", str(destination), url],
            check=True,
        )

    def raw_url(self) -> str:
        return f"https://gitee.com/{self.repo}/raw/{UPDATER_BRANCH}/{UPDATER_PATH}"


def _verify_gitee_release(release: dict, tag: str, expected: str) -> None:
    commit = release.get("target_commitish")
    if (
        release.get("tag_name") != tag
        or release.get("prerelease") is not False
        or commit != expected or not isinstance(commit, str)
        or not re.fullmatch(r"[0-9a-f]{40}", commit)
    ):
        raise ValueError(f"Gitee release for {tag} is not a public stable release on a concrete commit")
    print(f"[ok] Gitee release {tag} at commit {commit}")


def _no_duplicate_attachment_names(attachments: list[dict], upload_names: set[str]) -> None:
    seen = set()
    for entry in attachments:
        name = entry.get("name")
        if name in upload_names:
            if name in seen:
                raise ValueError(f"Duplicate Gitee release attachment name: {name}")
            seen.add(name)


def _reconcile_attachments(
    gitee: GiteeRepo,
    tag: str,
    release_id: int,
    upload_names: set[str],
    assets: dict[str, Path],
    readback: Path,
    *,
    verify_bytes: bool = True,
) -> dict[str, str]:
    """Upload missing attachments; never overwrite. Existing attachment names
    are verified byte-identical by anonymous readback instead of re-uploaded,
    so reruns neither duplicate nor replace what is already published."""
    listed = gitee.list_attachments(release_id)
    _no_duplicate_attachment_names(listed, upload_names)
    attachments = {entry["name"]: entry for entry in listed}
    for name in sorted(upload_names):
        if name not in attachments:
            print(f"[..] uploading {name}")
            gitee.upload_attachment(release_id, assets[name])
    listed = gitee.list_attachments(release_id)
    _no_duplicate_attachment_names(listed, upload_names)
    attachments = {entry["name"]: entry for entry in listed}
    urls = {}
    for index, name in enumerate(sorted(upload_names)):
        entry = attachments.get(name)
        if entry is None:
            raise ValueError(f"Gitee release {tag} is still missing attachment {name} after upload")
        url = entry["browser_download_url"]
        if url != f"{gitee.download_prefix}{tag}/{quote(name)}":
            raise ValueError(f"Unexpected Gitee attachment URL for {name}: {url!r}")
        urls[name] = url
        if verify_bytes:
            downloaded = readback / f"asset-{index}"
            gitee.download(url, downloaded)
            _verify_readback(assets[name], downloaded, name)
    return urls


def _version_tuple(version: str) -> tuple[int, ...]:
    if not isinstance(version, str) or not STABLE_TAG.fullmatch("v" + version):
        raise ValueError(f"Invalid updater manifest version: {version!r}")
    return tuple(map(int, version.split(".")))


def _pointer_version(entry: dict) -> tuple[int, ...]:
    """Read the version of the manifest already published on the updater branch."""
    content = entry.get("content")
    if not isinstance(content, str):
        raise ValueError("Existing updater pointer has no content to compare against")
    try:
        published = json.loads(base64.b64decode("".join(content.split())))
    except Exception as error:
        raise ValueError(f"Existing updater pointer is not valid JSON: {error}") from None
    return _version_tuple(published.get("version") if isinstance(published, dict) else None)


def _publish_updater_pointer(gitee: GiteeRepo, tag: str, manifest: dict) -> None:
    if not gitee.branch_exists():
        gitee.create_branch(refs=tag)
    payload = json.dumps(manifest, indent=2, ensure_ascii=False) + "\n"
    encoded = base64.b64encode(payload.encode("utf-8")).decode("ascii")
    message = f"Update desktop updater manifest to {tag}"
    current = gitee.get_file(UPDATER_BRANCH, UPDATER_PATH)
    if current is None:
        gitee.create_file(UPDATER_PATH, branch=UPDATER_BRANCH, content=encoded, message=message)
    else:
        published = _pointer_version(current)
        if published > _version_tuple(manifest["version"]):
            raise ValueError(
                f"Refusing to overwrite the newer updater pointer "
                f"{'.'.join(map(str, published))} with {tag.removeprefix('v')}"
            )
        if published == _version_tuple(manifest["version"]):
            if "".join(current["content"].split()) != encoded:
                raise ValueError(f"Conflicting updater manifest for {tag}")
            return
        gitee.update_file(
            UPDATER_PATH, branch=UPDATER_BRANCH, content=encoded, sha=current["sha"], message=message,
        )


def _verify_raw_manifest(
    gitee: GiteeRepo,
    expected: bytes,
    *,
    attempts: int = 5,
    sleep: Callable[[float], None] = time.sleep,
) -> None:
    url = gitee.raw_url()
    for attempt in range(1, attempts + 1):
        with TemporaryDirectory() as temp:
            downloaded = Path(temp) / "latest.json"
            gitee.download(url, downloaded)
            if downloaded.read_bytes() == expected:
                print(f"[ok] {url} serves the new manifest")
                return
        if attempt < attempts:
            # Gitee's raw CDN caches for minutes; only ref-level checks are
            # instant, so poll the URL until the cache turns over.
            print(f"[wait] {url} still serves the previous manifest; retrying")
            sleep(20 * attempt)
    raise ValueError(f"Gitee raw readback at {url} never matched the published manifest")


def sync_downloads_gitee(
    source: Path,
    tag: str,
    repo_url: str,
    gitee: GiteeRepo,
    confirm_latest: Callable[[str], None],
    *,
    commit: str,
    verify_bytes: bool = True,
    raw_attempts: int = 5,
    sleep: Callable[[float], None] = time.sleep,
) -> dict:
    if not STABLE_TAG.fullmatch(tag) or not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise ValueError("Expected a stable App tag and its full GitHub commit")
    repo_url = _base_url(repo_url)
    manifest = json.loads((source / "latest.json").read_text(encoding="utf-8"))
    validate_manifest(manifest, tag)
    assets, installer_names = collect_assets(source, manifest, tag, repo_url)
    confirm_latest(tag)
    gitee.check_commit(tag, commit)

    release = gitee.get_release_by_tag(tag)
    if release is None:
        release = gitee.create_release(
            tag,
            commit=commit,
            body=(
                f"Desktop installers mirrored from {repo_url}/releases/tag/{tag}; "
                "see the GitHub release for the full notes."
            ),
        )
    _verify_gitee_release(release, tag, commit)

    installer_files = {name for base in installer_names.values() for name in (base, base + ".sig")}
    upload_names = set(assets) - installer_files  # exactly one DMG for manual installs
    for platform, name in installer_names.items():
        if _mirrors_via_gitee(platform):
            upload_names.update({name, name + ".sig"})

    with TemporaryDirectory() as temp:
        urls = _reconcile_attachments(
            gitee, tag, release["id"], upload_names, assets, Path(temp),
            verify_bytes=verify_bytes,
        )
        # A queued older run must not replace a newer release's pointer.
        confirm_latest(tag)
        mirrored = copy.deepcopy(manifest)
        for platform, name in installer_names.items():
            if _mirrors_via_gitee(platform):
                mirrored["platforms"][platform]["url"] = urls[name]
        validate_manifest(mirrored, tag)
        _publish_updater_pointer(gitee, tag, mirrored)

    expected = (json.dumps(mirrored, indent=2, ensure_ascii=False) + "\n").encode("utf-8")
    if verify_bytes:
        _verify_raw_manifest(gitee, expected, attempts=raw_attempts, sleep=sleep)
    else:
        # Gitee throttles anonymous release downloads from datacenter IPs, so a
        # runner cannot read the assets back. Runner mode only re-checks the
        # pointer through the API; full byte-level acceptance runs from a China
        # network with the same script and no --ci.
        published = gitee.get_file(UPDATER_BRANCH, UPDATER_PATH)
        if published is None or base64.b64decode(
            "".join(published["content"].split())
        ) != expected:
            raise ValueError("The Gitee updater pointer does not serve the expected manifest")
        print(f"[ok] {gitee.raw_url()} serves the new manifest (API readback)")
    return mirrored


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="flat directory downloaded from one fixed GitHub release tag")
    parser.add_argument("tag")
    parser.add_argument("repo_url", help="GitHub repository URL the release was downloaded from")
    parser.add_argument("gitee_repo", help="Gitee repository to mirror into, as owner/name")
    parser.add_argument("commit", help="GitHub commit resolved from this stable tag")
    parser.add_argument(
        "--ci",
        action="store_true",
        help="runner mode: Gitee throttles anonymous release downloads from "
        "datacenter IPs, so skip byte readbacks and only re-check the updater "
        "pointer through the API; full anonymous readback acceptance runs from "
        "a China network with the same script and no --ci",
    )
    token = os.environ.pop("GITEE_TOKEN", None)
    if not token:
        raise SystemExit("[error] GITEE_TOKEN is required for the explicitly configured Gitee mirror")
    args = parser.parse_args()
    gitee = GiteeRepo(args.gitee_repo, token)
    sync_downloads_gitee(
        args.source, args.tag, args.repo_url, gitee, confirm_latest_release,
        commit=args.commit, verify_bytes=not args.ci,
    )
    print(f"[ok] synchronized {args.tag} to gitee.com/{gitee.repo}; {gitee.raw_url()} was published last")


if __name__ == "__main__":
    main()
