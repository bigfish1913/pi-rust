#!/usr/bin/env python3
"""Mirror one verified rpi CLI release to an optional S3-compatible RustFS bucket."""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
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


# Limit the number of simultaneous requests across both archive workers. The
# CRT throughput monitor has repeatedly closed slow connections to RustFS.
AWS_CONFIG = """[default]
s3 =
    preferred_transfer_client = classic
    max_concurrent_requests = 1
    multipart_threshold = 5MB
    multipart_chunksize = 5MB
"""
ATTEMPTS = 3


class TransientError(RuntimeError):
    pass


def aws_request(command, env, timeout, operation):
    try:
        return subprocess.run(command, env=env, capture_output=True, text=True, timeout=timeout)
    except subprocess.TimeoutExpired:
        # TimeoutExpired includes the command and possibly a private endpoint.
        raise TransientError(f"{operation} timed out after {timeout}s") from None


TRANSIENT_MESSAGES = (
    "aws_error_http_channel_throughput_failure", "aws_error_s3_internal_error",
    "timed out", "timeout", "connection reset", "connection was closed",
    "could not connect to the endpoint", "connection aborted",
)


def aws_error_code(result):
    text = result.stderr or result.stdout or ""
    service_error = re.search(r"An error occurred \(([A-Za-z0-9_-]+)\)", text)
    if service_error:
        return service_error.group(1)
    if re.search(r"\bstatus code:\s*404\b", text, re.IGNORECASE):
        return "404"
    for marker in TRANSIENT_MESSAGES:
        if marker in text.lower():
            return marker
    return "unknown"


def request_failure(operation, code, status):
    transient = code.lower() in {
        "408", "429", "500", "502", "503", "504", "internalerror", "serviceunavailable",
        "slowdown", "requesttimeout", "throttling", *TRANSIENT_MESSAGES,
    }
    error = TransientError if transient else RuntimeError
    return error(f"{operation} {code} (AWS CLI exit {status})")


def mirror_file(aws, cfg, env, key, path, *, allow_upload):
    existing = aws_request(head_command(aws, cfg, key), env, 30, "HeadObject")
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
        # Botocore strips X-Amz-Meta- but preserves the suffix case. RustFS
        # can return X-Amz-Meta-Sha256 even when the upload used sha256.
        hashes = [value for name, value in custom_metadata.items() if name.lower() == "sha256"]
        if not hashes:
            raise RuntimeError("existing immutable object has no SHA-256 metadata")
        expected = digest(path)
        if any(value != expected for value in hashes):
            raise RuntimeError("existing immutable object has a different hash")
        print(f"Preserving existing immutable object: {key}")
        return

    code = aws_error_code(existing)
    if code.lower() not in {"404", "nosuchkey", "notfound"}:
        raise request_failure("HeadObject returned", code, existing.returncode)
    if not allow_upload:
        print(f"Leaving manifest unpublished until all release assets are mirrored: {key}")
        return
    started = time.monotonic()
    size = path.stat().st_size
    limit = 240 if size >= 1024 * 1024 else 45
    uploaded = aws_request(copy_command(aws, cfg, key, path), env, limit, "upload")
    if uploaded.returncode:
        raise request_failure("upload failed", aws_error_code(uploaded), uploaded.returncode)
    elapsed = max(time.monotonic() - started, 0.001)
    print(f"Uploaded {key}: {size} bytes in {elapsed:.1f}s ({size / elapsed / 1024:.1f} KiB/s)")


def sync_object(aws, cfg, env, tag, path, *, allow_upload=True):
    key = f"rpi/releases/{tag}/{path.name}"
    for attempt in range(1, ATTEMPTS + 1):
        started = time.monotonic()
        try:
            # A timed-out PUT may have succeeded. Recheck before every retry.
            mirror_file(aws, cfg, env, key, path, allow_upload=allow_upload)
            return True
        except (OSError, RuntimeError) as error:
            retry = isinstance(error, TransientError) and attempt < ATTEMPTS
            level = "warning" if retry else "error"
            print(f"{level}: {key}: {error} (attempt {attempt}/{ATTEMPTS}, "
                  f"{time.monotonic() - started:.1f}s)", file=sys.stderr)
            if not retry:
                return False
            time.sleep(2 ** attempt)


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
    with tempfile.TemporaryDirectory(prefix="rpi-mirror-") as temp:
        config_path = Path(temp) / "config"
        config_path.write_text(AWS_CONFIG, encoding="utf-8")
        env.update(AWS_CONFIG_FILE=str(config_path), AWS_PROFILE="default",
                   AWS_RETRY_MODE="standard", AWS_MAX_ATTEMPTS="3")
        # Start small objects first. A slow archive must not starve every sidecar.
        assets = sorted(selected[:-1], key=lambda path: path.stat().st_size)
        with ThreadPoolExecutor(max_workers=2) as workers:
            results = workers.map(lambda path: sync_object(aws, cfg, env, args.tag, path), assets)
            failures = sum(not ok for ok in results)
        if not sync_object(aws, cfg, env, args.tag, manifest, allow_upload=failures == 0):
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
