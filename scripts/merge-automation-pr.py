#!/usr/bin/env python3
"""Validate and squash-merge the exact image refresh or Release PR prepared on main."""

import argparse
from datetime import date
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import tomllib


def load_script(name):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


release = load_script("release-automation")
images = load_script("refresh-readme-images")
REPOSITORY = release.REPOSITORY
IMAGE_BRANCH = "automation/readme-images"
IMAGE_FILES = {"README.md", "README.zh-CN.md"}
RELEASE_READMES = IMAGE_FILES | {"docs/rpi-tool/README.md"}
RELEASE_COPIES = {
    "crates/rpi-cli/embedded-docs/README.md": "docs/rpi-tool/README.md",
    "crates/rpi-cli/embedded-docs/changelog.md": "CHANGELOG.md",
}
PARITY_LOCK = "scripts/fixtures/codemode-parity/Cargo.lock"
RELEASE_FILES = RELEASE_READMES | RELEASE_COPIES.keys() | {"Cargo.toml", "Cargo.lock", "CHANGELOG.md", PARITY_LOCK}
SHA = re.compile(r"[0-9a-f]{40}")
VERSION_ROW = re.compile(r"(?m)^(\| (?:Current release|当前版本) \| \*\*\[)\d+\.\d+\.\d+")


def git(*args):
    return release.run("git", *args)


def blob(commit, path):
    return subprocess.check_output(["git", "show", f"{commit}:{path}"]).decode("utf-8")


def validate_scope(base, head, allowed, required=()):
    if git("merge-base", base, head) != base:
        raise ValueError("The automation PR must be prepared from the selected main commit")
    changes = git("diff", "--name-status", "--no-renames", base, head).splitlines()
    paths = set()
    for change in changes:
        status, path = change.split("\t", 1)
        if status != "M" or path not in allowed:
            raise ValueError(f"Unexpected automation PR change: {change}")
        for commit in (base, head):
            if not git("ls-tree", commit, "--", path).startswith("100644 blob "):
                raise ValueError(f"Expected a regular non-executable file: {path}")
        paths.add(path)
    if not paths or not paths.issuperset(required):
        raise ValueError("The automation PR is missing expected changes")
    return paths


def validate_images(base, head):
    paths = validate_scope(base, head, IMAGE_FILES)
    dates = set()
    for path in IMAGE_FILES:
        updated = blob(head, path)
        urls = images.DATED_URL.findall(updated)
        if len(urls) != 2 or urls[0] != urls[1]:
            raise ValueError(f"Expected two matching WeChat image URLs in {path}")
        day = urls[0].rsplit("=", 1)[1]
        date.fromisoformat(day)
        dates.add(day)
        if path in paths:
            expected, count = images.DATED_URL.subn(urls[0], blob(base, path))
            if count != 2 or expected != updated:
                raise ValueError(f"Only the WeChat image cache date may change in {path}")
    if len(dates) != 1:
        raise ValueError("Both READMEs must use the same WeChat image date")


def validate_parity_lock(base, head, version):
    expected = tomllib.loads(blob(base, PARITY_LOCK))
    sdk_packages = [package for package in expected["package"]
                    if package["name"] == "rpi-plugin-sdk" and "source" not in package]
    if len(sdk_packages) != 1:
        raise ValueError("Expected one local rpi-plugin-sdk package in the parity fixture lock")
    sdk_packages[0]["version"] = version
    if tomllib.loads(blob(head, PARITY_LOCK)) != expected:
        raise ValueError(f"{PARITY_LOCK} must only update the local rpi-plugin-sdk version to {version}")


def validate_release(base, head):
    paths = validate_scope(base, head, RELEASE_FILES, {"Cargo.toml", "Cargo.lock", "CHANGELOG.md"})
    expected = tomllib.loads(blob(base, "Cargo.toml"))
    actual = tomllib.loads(blob(head, "Cargo.toml"))
    previous = expected["workspace"]["package"]["version"]
    version = actual["workspace"]["package"]["version"]
    release.check_version(version, git("tag", "--list").splitlines() + [f"v{previous}"], head)
    expected["workspace"]["package"]["version"] = version
    for dependency in expected["workspace"]["dependencies"].values():
        if isinstance(dependency, dict) and dependency.get("path", "").startswith("crates/"):
            dependency["version"] = version
    if actual != expected:
        raise ValueError("Cargo.toml must only bump workspace and internal dependency versions")
    locked = {package["name"]: package["version"]
              for package in tomllib.loads(blob(head, "Cargo.lock"))["package"]
              if "source" not in package}
    for member in actual["workspace"]["members"]:
        package = tomllib.loads(blob(base, f"{member}/Cargo.toml"))["package"]
        if package["version"] == {"workspace": True} and locked.get(package["name"]) != version:
            raise ValueError(f"Cargo.lock must contain {package['name']} {version}")
    validate_parity_lock(base, head, version)
    if not re.search(rf"^## \[?{re.escape(version)}\]?(?:\(|\s|$)", blob(head, "CHANGELOG.md"), re.M):
        raise ValueError("CHANGELOG.md is missing the release version")
    for path in paths & RELEASE_READMES:
        expected_text = VERSION_ROW.sub(lambda match: match[1] + version, blob(base, path))
        if blob(head, path) != expected_text:
            raise ValueError(f"Only the release badge version may change in {path}")
    for destination, source in RELEASE_COPIES.items():
        if blob(head, destination) != blob(head, source):
            raise ValueError(f"Bundled documentation is out of sync: {destination}")
    return version


def validate_target(pr, kind, head):
    base_repo = (pr["base"]["repo"] or {}).get("full_name")
    head_repo = (pr["head"]["repo"] or {}).get("full_name")
    expected_branch = (pr["head"]["ref"] == IMAGE_BRANCH if kind == "images"
                       else release.upstream_release_branch(pr))
    if (pr["state"] != "open" or pr["draft"] or pr["base"]["ref"] != "main"
            or base_repo != REPOSITORY or head_repo != REPOSITORY
            or not expected_branch or pr["head"]["sha"] != head):
        raise ValueError("PR must be open, ready and match the prepared upstream automation branch and head")


def merge(kind, head, number):
    if (os.environ.get("GITHUB_REPOSITORY") != REPOSITORY
            or os.environ.get("GITHUB_REF") != "refs/heads/main"
            or os.environ.get("GITHUB_EVENT_NAME") not in ("schedule", "workflow_dispatch")):
        raise ValueError("Merges require an upstream main schedule/dispatch run")
    if not SHA.fullmatch(head):
        raise ValueError("Expected the complete SHA of the prepared automation PR")
    if kind == "images":
        owner = REPOSITORY.split("/")[0]
        prs = release.api(f"repos/{REPOSITORY}/pulls?state=open&base=main&head={owner}:{IMAGE_BRANCH}")
        if len(prs) != 1:
            raise ValueError("Expected exactly one open upstream image refresh PR")
        number = prs[0]["number"]
    pr = release.api(f"repos/{REPOSITORY}/pulls/{number}")
    validate_target(pr, kind, head)
    git("fetch", "--no-tags", "origin", f"refs/pull/{number}/head")
    if git("rev-parse", "FETCH_HEAD") != head:
        raise ValueError("The prepared PR head changed before validation")
    base = git("rev-parse", "HEAD")
    if kind == "images":
        validate_images(base, head)
        title = "docs: refresh WeChat group image cache key"
    else:
        title = f"chore(release): prepare {validate_release(base, head)}"
    current = release.api(f"repos/{REPOSITORY}/git/ref/heads/main")["object"]["sha"]
    if current != base:
        raise ValueError("main advanced during preparation; regenerate the PR on the latest main")
    # Pin the PR head and set the squash message explicitly so a PR commit
    # message cannot supply a skip directive and suppress main's CI.
    result = release.api(f"repos/{REPOSITORY}/pulls/{number}/merge", "--method", "PUT",
                         "-f", f"sha={head}", "-f", "merge_method=squash",
                         "-f", f"commit_title={title} (#{number})",
                         "-f", "commit_message=Merged by repository automation.")
    if not result["merged"]:
        raise ValueError(f"GitHub did not merge PR #{number}: {result['message']}")
    print(f"Merged PR #{number} as {result['sha']}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("kind", choices=("images", "release", "release-scope"))
    parser.add_argument("head")
    parser.add_argument("--number", type=int)
    args = parser.parse_args()
    if args.kind == "release-scope":
        if not SHA.fullmatch(args.head):
            raise ValueError("Expected the complete SHA of the Release PR")
        base = os.environ["RELEASE_BASE"]
        if not SHA.fullmatch(base):
            raise ValueError("Expected the complete SHA of the release base")
        validate_scope(base, args.head, RELEASE_FILES,
                       {"Cargo.toml", "Cargo.lock", "CHANGELOG.md"})
        manifest = tomllib.loads(blob(args.head, "Cargo.toml"))
        release.require_host_series(manifest["workspace"]["package"]["version"])
        return
    if args.kind == "release" and (args.number is None or args.number < 1):
        parser.error("release requires --number")
    merge(args.kind, args.head, args.number)


if __name__ == "__main__":
    main()
