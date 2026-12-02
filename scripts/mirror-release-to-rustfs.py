#!/usr/bin/env python3
"""Mirror one verified rpi CLI release to an optional S3-compatible RustFS bucket."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
from urllib.parse import urlparse

REQUIRED = (
    "RPI_RUSTFS_ENDPOINT",
    "RPI_RUSTFS_BUCKET",
    "RPI_RUSTFS_ACCESS_KEY",
    "RPI_RUSTFS_SECRET_KEY",
)


def digest(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def config(environ=None):
    env = os.environ if environ is None else environ
    values = {key: env.get(key, "").strip() for key in REQUIRED}
    public = env.get("RPI_CDN_BASE_URL", "").strip().rstrip("/")
    if not any(values.values()):
        return None
    missing = [key for key, value in values.items() if not value]
    if missing:
        raise ValueError("RustFS mirror is partially configured; missing " + ", ".join(missing))
    endpoint = urlparse(values["RPI_RUSTFS_ENDPOINT"])
    if (endpoint.scheme not in ("http", "https") or not endpoint.netloc
            or endpoint.username or endpoint.password or endpoint.query or endpoint.fragment):
        raise ValueError("RPI_RUSTFS_ENDPOINT must be an HTTP(S) URL without credentials or query")
    public_url = urlparse(public) if public else None
    if public_url and (public_url.scheme != "https" or not public_url.netloc
                       or public_url.username or public_url.password
                       or public_url.query or public_url.fragment):
        raise ValueError("RPI_CDN_BASE_URL must be an HTTPS URL without credentials or query")
    values["RPI_CDN_BASE_URL"] = public
    return values


def files(directory: Path, manifest: str):
    manifest_path = directory / manifest
    if not manifest_path.is_file():
        raise ValueError(f"missing release manifest: {manifest_path}")
    selected = sorted(directory.glob("rpi-*.tar.gz"))
    selected += sorted(directory.glob("rpi-*.zip"))
    selected += sorted(directory.glob("rpi-*.tar.gz.sha256"))
    selected += sorted(directory.glob("rpi-*.zip.sha256"))
    selected = [path for path in selected if path.is_file() and path != manifest_path]
    if not any(path.name.endswith((".tar.gz", ".zip")) for path in selected):
        raise ValueError("no release archives found")
    return [*selected, manifest_path]


def head_command(aws, cfg, key):
    return [aws, "s3api", "head-object", "--bucket", cfg["RPI_RUSTFS_BUCKET"],
            "--key", key, "--endpoint-url", cfg["RPI_RUSTFS_ENDPOINT"],
            "--output", "json", "--no-cli-pager"]


def copy_command(aws, cfg, key, path):
    if path.suffix == ".json":
        content_type = "application/json"
        cache_control = "public,max-age=60,s-maxage=60,must-revalidate"
    elif path.name.endswith(".sha256"):
        content_type = "text/plain"
        cache_control = "public,max-age=31536000,immutable"
    else:
        content_type = "application/octet-stream"
        cache_control = "public,max-age=31536000,immutable"
    return [aws, "s3", "cp", str(path),
            f"s3://{cfg['RPI_RUSTFS_BUCKET']}/{key}",
            "--endpoint-url", cfg["RPI_RUSTFS_ENDPOINT"], "--only-show-errors",
            "--content-type", content_type, "--cache-control", cache_control,
            "--metadata", f"sha256={digest(path)}"]


def head_error_code(result):
    text = result.stderr or result.stdout or ""
    service_error = re.search(r"An error occurred \(([A-Za-z0-9_-]+)\)", text)
    if service_error:
        return service_error.group(1)
    if re.search(r"\bstatus code:\s*404\b", text, re.IGNORECASE):
        return "404"
    return "unknown"


def mirror_file(aws, cfg, env, key, path, *, allow_upload):
    existing = subprocess.run(head_command(aws, cfg, key), env=env,
                              capture_output=True, text=True)
    if existing.returncode == 0:
        try:
            metadata = json.loads(existing.stdout)
        except json.JSONDecodeError as error:
            raise RuntimeError("HeadObject returned invalid JSON") from error
        if not isinstance(metadata, dict):
            raise RuntimeError("HeadObject returned invalid object metadata")
        custom_metadata = metadata.get("Metadata") or {}
        if not isinstance(custom_metadata, dict):
            raise RuntimeError("HeadObject returned invalid custom metadata")
        if metadata.get("ContentLength") != path.stat().st_size:
            raise RuntimeError("existing immutable object has a different size")
        remote = custom_metadata.get("sha256")
        if remote and remote != digest(path):
            raise RuntimeError("existing immutable object has a different hash")
        print(f"Preserving existing immutable object: {key}")
        return

    code = head_error_code(existing)
    if code.lower() not in {"404", "nosuchkey", "notfound"}:
        raise RuntimeError(f"HeadObject returned {code} (AWS CLI exit {existing.returncode})")
    if not allow_upload:
        print(f"Leaving manifest unpublished until all release assets are mirrored: {key}")
        return
    uploaded = subprocess.run(copy_command(aws, cfg, key, path), env=env)
    if uploaded.returncode:
        raise RuntimeError(f"upload failed (AWS CLI exit {uploaded.returncode})")


def mirror(args):
    cfg = config()
    if cfg is None:
        print("RustFS mirror not configured; skipping optional CDN mirror.")
        return 0
    aws = shutil.which("aws")
    if not aws:
        raise RuntimeError("AWS CLI is required when RustFS mirror settings are configured")
    root = Path(args.directory).resolve()
    manifest = root / args.manifest
    selected = files(root, args.manifest)
    env = os.environ.copy()
    env.update({"AWS_ACCESS_KEY_ID": cfg["RPI_RUSTFS_ACCESS_KEY"],
                "AWS_SECRET_ACCESS_KEY": cfg["RPI_RUSTFS_SECRET_KEY"],
                "AWS_EC2_METADATA_DISABLED": "true"})
    base = cfg["RPI_CDN_BASE_URL"]
    if base:
        print(f"Mirroring {len(selected)} rpi release files below {base}/rpi/releases/{args.tag}/")
    else:
        print(f"Mirroring {len(selected)} rpi release files to configured RustFS")
    failures = 0
    for path in selected:
        key = f"rpi/releases/{args.tag}/{path.name}"
        try:
            mirror_file(aws, cfg, env, key, path,
                        allow_upload=path != manifest or failures == 0)
        except (OSError, RuntimeError) as error:
            print(f"error: {key}: {error}", file=sys.stderr)
            failures += 1
    if failures:
        raise RuntimeError(f"RustFS mirror failed for {failures} of {len(selected)} objects")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--directory", required=True)
    parser.add_argument("--manifest", default="rpi-release.json")
    parser.add_argument("--tag", required=True)
    args = parser.parse_args()
    try:
        return mirror(args)
    except (OSError, ValueError, RuntimeError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
