#!/usr/bin/env python3
"""Squash-merge one release PR, verify it landed, then tag that exact commit.

Release tags are immutable (the Protect-release-tags ruleset forbids deletion,
update, and non-fast-forward with an empty bypass list), so a tag pinned to the
wrong commit burns the version number permanently. That happened twice on
2026-12-21: a chained `git tag origin/main` ran past a failed `gh pr merge`
(TLS timeout), pinning v2.3.6 to the pre-merge tree.

This script makes the unsafe sequence impossible:
  1. the PR must be open and mergeable before anything runs;
  2. merge, fetch, then require the new origin/main tip to carry "(#<pr>)" —
     proof the merge actually landed, not that the command merely exited;
  3. refuse if the tag already exists locally or on origin;
  4. tag the explicit resolved SHA (never a symbolic ref), push it.
"""
from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys

PR_IN_SUBJECT = re.compile(r"\(#(\d+)\)$")


def run(*cmd: str) -> str:
    result = subprocess.run(cmd, capture_output=True, text=True)
    if result.returncode != 0:
        raise SystemExit(
            f"[error] {' '.join(cmd)} failed ({result.returncode}):\n{result.stderr.strip()}"
        )
    return result.stdout.strip()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pr", type=int, help="the release PR number to squash-merge")
    parser.add_argument("tag", help="the release tag to create (vX.Y.Z or sdk-vX.Y.Z)")
    parser.add_argument("--message", help="annotated tag message (default: the PR title)")
    args = parser.parse_args()

    pr_state = run("gh", "pr", "view", str(args.pr), "--json", "state,mergeable")
    state = json.loads(pr_state)
    if state["state"] != "OPEN":
        raise SystemExit(f"[error] PR #{args.pr} is {state['state']}, expected OPEN")
    if not state["mergeable"]:
        raise SystemExit(f"[error] PR #{args.pr} is not mergeable")

    remote_tag = run("git", "ls-remote", "origin", f"refs/tags/{args.tag}")
    if remote_tag:
        raise SystemExit(
            f"[error] tag {args.tag} already exists on origin and release tags are immutable; "
            "use the next version number"
        )
    if run("git", "tag", "--list", args.tag):
        raise SystemExit(f"[error] tag {args.tag} already exists locally; delete it first or pick another")

    run("gh", "pr", "merge", str(args.pr), "--squash")
    run("git", "fetch", "origin", "main")

    tip = run("git", "rev-parse", "origin/main")
    subject = run("git", "log", "-1", "--format=%s", "origin/main")
    matched = PR_IN_SUBJECT.search(subject)
    if not matched or int(matched.group(1)) != args.pr:
        raise SystemExit(
            f"[error] origin/main tip {tip[:10]} is {subject!r}, which does not carry PR #{args.pr}. "
            "The merge did not land (transient gh/API failure?); NOTHING was tagged — "
            "investigate, then re-run this script."
        )
    print(f"[ok] merge verified: origin/main {tip[:10]} = {subject!r}")

    run("git", "tag", args.tag, tip, "-m", args.message or subject)
    run("git", "push", "origin", f"refs/tags/{args.tag}")
    print(f"[ok] {args.tag} -> {tip[:10]} pushed")


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        sys.exit(130)
