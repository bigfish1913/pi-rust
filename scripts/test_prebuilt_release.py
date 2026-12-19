"""Offline tests for release assembly and mirroring."""
import argparse
import contextlib
import importlib.util
import io
import json
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import threading
import unittest
from unittest import mock
import zipfile

sys.dont_write_bytecode = True

spec = importlib.util.spec_from_file_location("prebuilt", Path(__file__).with_name("prebuilt-release.py"))
prebuilt = importlib.util.module_from_spec(spec)
spec.loader.exec_module(prebuilt)

mirror_spec = importlib.util.spec_from_file_location(
    "rustfs_mirror", Path(__file__).with_name("mirror-release-to-rustfs.py"))
rustfs_mirror = importlib.util.module_from_spec(mirror_spec)
mirror_spec.loader.exec_module(rustfs_mirror)


class ShellInstallerOptionTests(unittest.TestCase):
    def run_installer(self, *args):
        return subprocess.run(
            ["sh", str(Path(__file__).with_name("install.sh")), *args],
            capture_output=True, text=True, timeout=10,
        )

    def test_missing_empty_and_option_shaped_values(self):
        for option, message in [
            ("--version", "requires a value"),
            ("--dir", "requires a path"),
            ("--cdn", "requires a URL"),
        ]:
            for args in [(option,), (option + "=",), (option, ""), (option, "--without-tui")]:
                with self.subTest(args=args):
                    result = self.run_installer("--version=1.3.0", "--dry-run", *args)
                    self.assertNotEqual(result.returncode, 0, result.stderr)
                    self.assertIn(f"error: {option} {message}", result.stderr)

    def test_version_must_be_a_single_release_tag(self):
        for version in ["v1.3", "x\n1.3.0", "1.3.0\nx"]:
            with self.subTest(version=version):
                result = self.run_installer("--dry-run", f"--version={version}")
                self.assertNotEqual(result.returncode, 0, result.stderr)
                self.assertIn("requires a release version", result.stderr)
        result = self.run_installer("--dry-run", "--version=v1.3.0-rc.1+build.5", "--dir=-test-dir")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("/v1.3.0-rc.1+build.5/", result.stderr)


class ReleaseManifestTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        for target in prebuilt.TARGETS:
            windows = "windows" in target
            filename = "rpi.exe" if windows else "rpi"
            asset = self.root / f"rpi-v1.2.3-{target}.{'zip' if windows else 'tar.gz'}"
            binary = b"test executable " + target.encode()
            if windows:
                with zipfile.ZipFile(asset, "w") as package:
                    package.writestr(filename, binary)
            else:
                with tarfile.open(asset, "w:gz") as package:
                    entry = tarfile.TarInfo("./" + filename)
                    entry.size = len(binary)
                    entry.mode = 0o755
                    package.addfile(entry, io.BytesIO(binary))
            row = prebuilt.describe(asset, target, "1.2.3", "a" * 40)
            asset.with_name(asset.name + ".prebuilt.json").write_text(json.dumps(row))
            asset.with_name(asset.name + ".sha256").write_text(f"{row['distribution']['sha256']}  {asset.name}\n")

    def test_six_targets_have_archive_and_executable_checksums(self):
        manifest = prebuilt.assemble(self.root, "v1.2.3", "a" * 40)
        self.assertEqual(set(manifest["targets"]), prebuilt.TARGETS)
        self.assertEqual(manifest["name"], "rpi-cli")
        self.assertEqual(manifest["tag"], "v1.2.3")
        for target, row in manifest["targets"].items():
            self.assertEqual(row["binary"]["path"], "rpi.exe" if "windows" in target else "rpi")
            self.assertEqual(len(row["binary"]["sha256"]), 64)

    def test_missing_platform_is_not_a_ready_release(self):
        next(self.root.glob("*.prebuilt.json")).unlink()
        with self.assertRaisesRegex(ValueError, "six target"):
            prebuilt.assemble(self.root, "v1.2.3", "a" * 40)

    def test_mixed_source_commits_are_rejected(self):
        path = next(self.root.glob("*.prebuilt.json"))
        row = json.loads(path.read_text())
        row["source_commit"] = "b" * 40
        path.write_text(json.dumps(row))
        with self.assertRaisesRegex(ValueError, "source commit"):
            prebuilt.assemble(self.root, "v1.2.3", "a" * 40)

    def test_corrupt_archive_and_legacy_checksum_are_rejected(self):
        path = next(self.root.glob("*.sha256"))
        path.write_text("0" * 64 + "  " + path.name.removesuffix(".sha256"))
        with self.assertRaisesRegex(ValueError, "checksum"):
            prebuilt.assemble(self.root, "v1.2.3", "a" * 40)
        next(self.root.glob("*.zip")).write_bytes(b"corrupt")
        with self.assertRaises((ValueError, zipfile.BadZipFile)):
            prebuilt.assemble(self.root, "v1.2.3", "a" * 40)


class RustfsMirrorTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.manifest = "rpi-release.json"
        self.assets = set()
        for target in prebuilt.TARGETS:
            extension = ".zip" if "windows" in target else ".tar.gz"
            archive = f"rpi-v1.2.3-{target}{extension}"
            self.assets.update((archive, archive + ".sha256"))
        for name in self.assets | {self.manifest}:
            (self.root / name).write_text(name)

        self.heads = []
        self.uploads = []
        self.objects = {}
        self.head_errors = {}
        self.upload_errors = set()
        settings = {
            "RPI_RUSTFS_ENDPOINT": "https://storage.example",
            "RPI_RUSTFS_BUCKET": "test-bucket",
            "RPI_RUSTFS_ACCESS_KEY": "test-access-key",
            "RPI_RUSTFS_SECRET_KEY": "test-secret-key",
            "RPI_CDN_BASE_URL": "",
        }
        self.enterContext(mock.patch.object(rustfs_mirror, "config", return_value=settings))
        self.enterContext(mock.patch.object(rustfs_mirror.shutil, "which", return_value="aws"))
        self.aws_run = self.enterContext(mock.patch.object(rustfs_mirror.subprocess, "run", side_effect=self.aws))
        self.sleep = self.enterContext(mock.patch.object(rustfs_mirror.time, "sleep"))
        self.enterContext(contextlib.redirect_stdout(io.StringIO()))

    def aws(self, command, **kwargs):
        if command[1:3] == ["s3api", "head-object"]:
            name = Path(command[command.index("--key") + 1]).name
            self.heads.append(name)
            if name in self.objects and name not in self.head_errors:
                return subprocess.CompletedProcess(command, 0, json.dumps(self.objects[name]), "")
            code = self.head_errors.get(name, "404")
            return subprocess.CompletedProcess(
                command, 254, "", f"An error occurred ({code}) when calling the HeadObject operation")
        self.assertEqual(command[1:3], ["s3", "cp"])
        path = Path(command[3])
        self.uploads.append(path.name)
        if path.name in self.upload_errors:
            return subprocess.CompletedProcess(command, 1)
        self.objects[path.name] = {
            "ContentLength": path.stat().st_size,
            "Metadata": {"sha256": rustfs_mirror.digest(path)},
        }
        return subprocess.CompletedProcess(command, 0)

    def mirror(self):
        return rustfs_mirror.mirror(argparse.Namespace(
            directory=self.root, manifest=self.manifest, tag="v1.2.3"))

    def test_checks_all_objects_and_uploads_the_manifest_last(self):
        expected = self.assets | {self.manifest}
        self.assertEqual(self.mirror(), 0)
        self.assertCountEqual(self.heads, expected)
        self.assertCountEqual(self.uploads, expected)
        self.assertEqual(self.uploads[-1], self.manifest)

        self.heads.clear()
        self.uploads.clear()
        self.assertEqual(self.mirror(), 0)
        self.assertCountEqual(self.heads, expected)
        self.assertEqual(self.uploads, [])

        missing_archive = next(name for name in sorted(self.assets) if name.endswith(".tar.gz"))
        del self.objects[missing_archive]
        self.heads.clear()
        self.assertEqual(self.mirror(), 0)
        self.assertCountEqual(self.heads, expected)
        self.assertEqual(self.uploads, [missing_archive])

    def test_client_is_isolated_and_uploads_overlap_before_manifest(self):
        workers = threading.Barrier(2, timeout=5)
        pair = set(sorted(self.assets, key=lambda name: (len(name), name))[:2])
        config_files = set()

        def check(command, **kwargs):
            config_path = Path(kwargs["env"]["AWS_CONFIG_FILE"])
            config_files.add(config_path)
            self.assertIn("preferred_transfer_client = classic", config_path.read_text())
            if command[1] == "s3":
                name = Path(command[3]).name
                if name in pair:
                    workers.wait()
                if name == self.manifest:
                    self.assertEqual(set(self.objects), self.assets)
            return self.aws(command, **kwargs)

        self.aws_run.side_effect = check
        self.assertEqual(self.mirror(), 0)
        self.assertEqual(len(config_files), 1)
        self.assertFalse(config_files.pop().exists())

    def test_timeout_after_success_checks_remote_instead_of_replacing(self):
        archive = next(name for name in self.assets if name.endswith(".zip"))
        (self.root / archive).write_bytes(bytes(1024 * 1024))

        def timeout(command, **kwargs):
            result = self.aws(command, **kwargs)
            if command[1] == "s3" and Path(command[3]).name == archive:
                self.assertEqual(kwargs["timeout"], 240)
                raise subprocess.TimeoutExpired(command, 240)
            return result

        self.aws_run.side_effect = timeout
        with contextlib.redirect_stderr(io.StringIO()) as diagnostics:
            self.assertEqual(self.mirror(), 0)
        self.assertNotIn("storage.example", diagnostics.getvalue())
        self.assertEqual(self.uploads.count(archive), 1)
        self.assertEqual(self.heads.count(archive), 2)
        self.sleep.assert_called_once_with(2)

    def test_transient_upload_errors_are_bounded_and_do_not_leak_endpoints(self):
        archive = next(name for name in self.assets if name.endswith(".zip"))
        def fail(command, **kwargs):
            if command[1] == "s3" and Path(command[3]).name == archive:
                return subprocess.CompletedProcess(command, 1, "", "AWS_ERROR_HTTP_CHANNEL_THROUGHPUT_FAILURE private-host")
            return self.aws(command, **kwargs)

        self.aws_run.side_effect = fail
        with contextlib.redirect_stderr(io.StringIO()) as diagnostics:
            with self.assertRaisesRegex(RuntimeError, "failed for 1 of 13"):
                self.mirror()
        self.assertNotIn("private-host", diagnostics.getvalue())
        self.assertEqual(self.heads.count(archive), 3)
        self.assertEqual(self.sleep.call_args_list, [mock.call(2), mock.call(4)])
        self.assertEqual(set(self.uploads), self.assets - {archive})

    def test_temporary_head_error_recovers_and_missing_digest_fails_closed(self):
        archive = next(name for name in self.assets if name.endswith(".zip"))
        self.head_errors[archive] = "503"
        def once(command, **kwargs):
            result = self.aws(command, **kwargs)
            if command[1] == "s3api" and Path(command[command.index("--key") + 1]).name == archive:
                self.head_errors.clear()
            return result

        self.aws_run.side_effect = once
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(self.mirror(), 0)
            self.sleep.assert_called_once_with(2)
            self.objects[archive]["Metadata"] = {}
            del self.objects[self.manifest]
            self.uploads.clear()
            with self.assertRaisesRegex(RuntimeError, "failed for 1 of 13"):
                self.mirror()
            self.assertEqual(self.uploads, [])

    def test_checks_other_objects_after_failures_and_keeps_manifest_unpublished(self):
        failed_head, failed_upload, wrong_hash, *others = sorted(self.assets)
        self.head_errors[failed_head] = "403"
        self.upload_errors.add(failed_upload)
        self.objects[wrong_hash] = {
            "ContentLength": (self.root / wrong_hash).stat().st_size,
            "Metadata": {"sha256": "0" * 64},
        }
        with contextlib.redirect_stderr(io.StringIO()) as diagnostics:
            with self.assertRaisesRegex(RuntimeError, "failed for 3 of 13 objects"):
                self.mirror()
        self.assertIn(f"{failed_head}: HeadObject returned 403", diagnostics.getvalue())
        self.assertIn(f"{failed_upload}: upload failed", diagnostics.getvalue())
        self.assertIn(f"{wrong_hash}: existing immutable object has a different hash", diagnostics.getvalue())
        self.assertCountEqual(self.heads, self.assets | {self.manifest})
        self.assertCountEqual(self.uploads, [failed_upload, *others])


if __name__ == "__main__":
    unittest.main()
