"""Offline tests for release authorization, retries and channel readiness."""
import copy
import importlib.util
from pathlib import Path
import unittest
from unittest.mock import patch
import os
import subprocess
import sys
import tomllib

sys.dont_write_bytecode = True


def load(name, filename):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(filename))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


automation = load("automation", "release-automation.py")
channels = load("channels", "verify-channel-release.py")


class ReleaseScheduleTests(unittest.TestCase):
    def test_cadence_uses_shanghai_calendar_days_across_months(self):
        cases = {
            "2026-12-07T15:59:59Z": False,
            "2026-12-07T16:00:00Z": True,
            "2026-12-08T16:00:00Z": False,
            "2026-12-09T16:00:00Z": False,
            "2026-12-10T22:30:00Z": True,
            "2026-12-31T16:00:00Z": True,
            "2027-01-01T16:00:00Z": False,
            "2027-01-03T16:00:00Z": True,
        }
        for created_at, due in cases.items():
            with self.subTest(created_at=created_at):
                self.assertEqual(automation.scheduled_release_due(created_at), due)

    def test_rerun_checks_original_run_creation_time(self):
        commit = "a" * 40
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": automation.REPOSITORY,
                                      "GITHUB_EVENT_NAME": "schedule", "GITHUB_REF": "refs/heads/main",
                                      "GITHUB_SHA": commit, "GITHUB_RUN_ID": "42", "GITHUB_RUN_ATTEMPT": "2"}), \
                patch.object(sys, "argv", ["script", "schedule-due"]), \
                patch.object(automation, "run", return_value=commit), \
                patch.object(automation, "api", return_value={"created_at": "2026-12-10T16:00:00Z"}) as api, \
                patch.object(automation, "output") as output:
            automation.main()
            api.assert_called_once_with(f"repos/{automation.REPOSITORY}/actions/runs/42")
            output.assert_called_once_with(due="true")


class ReleaseGateTests(unittest.TestCase):
    def setUp(self):
        self.commit = "a" * 40
        self.pr = {"merged_at": "2026-10-15T00:00:00Z", "merge_commit_sha": self.commit,
                   "head": {"ref": "release-plz-123", "repo": {"full_name": automation.REPOSITORY}},
                   "base": {"ref": "main", "repo": {"full_name": automation.REPOSITORY}}}

    def test_only_merged_upstream_release_pr_authorizes_publishing(self):
        self.assertTrue(automation.release_pr(self.pr, self.commit))
        for field, value in (("merged_at", None), ("merge_commit_sha", "b" * 40)):
            pr = copy.deepcopy(self.pr)
            pr[field] = value
            self.assertFalse(automation.release_pr(pr, self.commit))
        for section, field, value in (("head", "ref", "feature-fix"), ("base", "ref", "dev")):
            pr = copy.deepcopy(self.pr)
            pr[section][field] = value
            self.assertFalse(automation.release_pr(pr, self.commit))

    def test_fork_cannot_spoof_a_release_branch_name(self):
        self.pr["head"]["repo"]["full_name"] = "contributor/pi-rust"
        self.assertFalse(automation.release_pr(self.pr, self.commit))
        self.pr["head"]["repo"] = None
        self.assertFalse(automation.release_pr(self.pr, self.commit))

    def test_new_version_or_identical_commit_retry_but_no_retag_or_downgrade(self):
        automation.check_version("1.3.25", ["v1.3.24"], self.commit)
        automation.check_version("1.3.25", ["v1.3.25"], self.commit, self.commit)
        for version in ("1.3.23", "1.3.24", "1.03.25", "1.3.25-rc1"):
            with self.assertRaises(ValueError):
                automation.check_version(version, ["v1.3.24"], self.commit)
        with self.assertRaisesRegex(ValueError, "another commit"):
            automation.check_version("1.3.25", [], self.commit, "b" * 40)

    def test_fork_and_pull_request_events_are_denied_before_api_access(self):
        for repository, event, ref in (("fork/pi-rust", "push", "refs/heads/main"),
                                       (automation.REPOSITORY, "pull_request", "refs/pull/1/merge"),
                                       (automation.REPOSITORY, "push", "refs/heads/dev")):
            with patch.dict(os.environ, {"GITHUB_REPOSITORY": repository,
                                          "GITHUB_EVENT_NAME": event, "GITHUB_REF": ref}), \
                    patch.object(sys, "argv", ["script", "detect"]), \
                    patch.object(automation, "api") as api:
                with self.assertRaises(ValueError):
                    automation.main()
                api.assert_not_called()

    def test_scheduled_main_run_can_prepare_a_release_pr(self):
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": automation.REPOSITORY,
                                      "GITHUB_EVENT_NAME": "schedule", "GITHUB_REF": "refs/heads/main",
                                      "GITHUB_SHA": self.commit}), \
                patch.object(sys, "argv", ["script", "draft-release-prs"]), \
                patch.object(automation, "run", return_value=self.commit), \
                patch.object(automation, "api", return_value=[[]]), \
                patch.object(automation, "output"):
            automation.main()

    def test_ordinary_merge_skips_release_even_when_a_version_was_edited(self):
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": automation.REPOSITORY,
                                      "GITHUB_EVENT_NAME": "push", "GITHUB_REF": "refs/heads/main",
                                      "GITHUB_SHA": self.commit}), \
                patch.object(sys, "argv", ["script", "detect"]), \
                patch.object(automation, "run", return_value=self.commit), \
                patch.object(automation, "api", side_effect=[[{"number": 1}],
                             {**self.pr, "head": {"ref": "feature", "repo": {"full_name": automation.REPOSITORY}}}]), \
                patch.object(automation, "output") as output:
            automation.main()
            output.assert_called_once_with(release="false")

    def test_release_plz_checks_core_apis_against_the_shared_stable_tag(self):
        root = Path(__file__).resolve().parent.parent
        config = tomllib.loads((root / "release-plz.toml").read_text(encoding="utf-8"))
        for package in config["package"]:
            with self.subTest(package=package["name"]):
                effective = config["workspace"] | package
                self.assertIs(effective.get("git_only"), True)
                self.assertEqual(effective.get("git_tag_name"), "v{{ version }}")
                self.assertIs(effective.get("semver_check", True), True)

    def test_all_core_crates_share_one_release_group(self):
        root = Path(__file__).resolve().parent.parent
        config = tomllib.loads((root / "release-plz.toml").read_text(encoding="utf-8"))
        self.assertFalse(config["workspace"]["release"])
        packages = config["package"]
        workspace = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]
        expected = set()
        for member in workspace["members"]:
            if member.startswith("crates/rpi-"):
                package = tomllib.loads((root / member / "Cargo.toml").read_text(encoding="utf-8"))["package"]
                if package.get("publish", True):
                    expected.add(package["name"])
                    # release-helper validates these pins even when no crate imports them.
                    if package["name"] != "rpi-cli":
                        pin = workspace["dependencies"].get(package["name"])
                        self.assertIsNotNone(pin, f"missing workspace dependency {package['name']}")
                        self.assertEqual(pin["path"], member)
                        self.assertEqual(pin["version"], workspace["package"]["version"])
        self.assertEqual({package["name"] for package in packages}, expected)
        self.assertEqual(len(packages), len(expected))
        self.assertTrue(all(p["release"] and p["version_group"] == "rpi" for p in packages))
        self.assertEqual(sum(p.get("changelog_update", False) for p in packages), 1)

    def test_release_plz_linked_changelog_heading_allows_the_release(self):
        for command in ("detect", "tag"):
            with patch.dict(os.environ, {"GITHUB_REPOSITORY": automation.REPOSITORY,
                                          "GITHUB_EVENT_NAME": "push", "GITHUB_REF": "refs/heads/main",
                                          "GITHUB_SHA": self.commit}), \
                    patch.object(sys, "argv", ["script", command]), \
                    patch.object(automation, "run", side_effect=[self.commit, "v1.3.24"]), \
                    patch.object(automation.Path, "read_text", side_effect=[
                        '[workspace.package]\nversion = "1.3.25"\n',
                        '## [1.3.25](https://github.com/compare/v1.3.24...v1.3.25) - 2026-10-15\n']), \
                    patch.object(automation, "api", side_effect=[[{"number": 1}], self.pr, {}]) as api, \
                    patch.object(automation, "output") as output:
                automation.main()
                output.assert_called_once_with(release="true", version="1.3.25", tag="v1.3.25")
                if command == "tag":
                    self.assertIn("sha=" + self.commit, api.call_args.args)

    def test_checkout_that_differs_from_tested_commit_is_rejected(self):
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": automation.REPOSITORY,
                                      "GITHUB_EVENT_NAME": "push", "GITHUB_REF": "refs/heads/main",
                                      "GITHUB_SHA": "b" * 40}), \
                patch.object(sys, "argv", ["script", "tag"]), \
                patch.object(automation, "run", return_value=self.commit), \
                patch.object(automation, "api") as api:
            with self.assertRaisesRegex(ValueError, "tested main commit"):
                automation.main()
            api.assert_not_called()


class ReleaseVersionTests(unittest.TestCase):
    setUp = ReleaseGateTests.setUp

    def test_patch_and_minor_upgrades_reach_the_release_gate_without_rewriting(self):
        for version in ("1.8.5", "1.9.0"):
            for command in ("detect", "tag"):
                with self.subTest(version=version, command=command), \
                        patch.dict(os.environ, {"GITHUB_REPOSITORY": automation.REPOSITORY,
                                              "GITHUB_EVENT_NAME": "push", "GITHUB_REF": "refs/heads/main",
                                              "GITHUB_SHA": self.commit}), \
                        patch.object(sys, "argv", ["script", command]), \
                        patch.object(automation, "run", side_effect=[self.commit, "v1.8.4"]), \
                        patch.object(automation.Path, "read_text", side_effect=[
                            f'[workspace.package]\nversion = "{version}"\n',
                            f'## [{version}](https://example.test/v1.8.4...v{version})\n']), \
                        patch.object(automation.Path, "write_text") as write, \
                        patch.object(automation, "api", side_effect=[[{"number": 1}], self.pr, {}]) as api, \
                        patch.object(automation, "output") as output:
                    automation.main()
                    output.assert_called_once_with(release="true", version=version, tag=f"v{version}")
                    write.assert_not_called()
                    if command == "tag":
                        self.assertIn(f"ref=refs/tags/v{version}", api.call_args.args)

    def test_cross_series_downgrades_and_retagging_are_still_rejected(self):
        for version, tags in (("0.8.9", ["v0.9.0"]), ("0.9.0", ["v1.0.0"]), ("1.0.0", ["v1.0.0"])):
            with self.subTest(version=version), self.assertRaises(ValueError):
                automation.check_version(version, tags, self.commit)

    def test_workspace_stays_on_host_release_series(self):
        root = Path(__file__).resolve().parent.parent
        workspace = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]
        automation.require_host_series(workspace["package"]["version"])

    def test_disallowed_major_cannot_publish_even_on_same_commit_retry(self):
        for version in ("2.0.0", "2.0.1", "2.9.8", "10.0.0"):
            for existing in (None, self.commit):
                with self.subTest(version=version, existing=existing), self.assertRaisesRegex(ValueError, "1.x"):
                    automation.check_version(version, ["v1.1.1"], self.commit, existing)

    def test_manual_binary_releases_and_previews_require_matching_1x_tags(self):
        root = Path(__file__).resolve().parent.parent
        workflow = (root / ".github/workflows/release-binaries.yml").read_text(encoding="utf-8")
        script = workflow.split("      - name: Resolve version\n", 1)[1].split(
            "        run: |\n", 1)[1].split("\n      - name:", 1)[0]
        script = script.replace("${{ matrix.target }}", "x86_64-unknown-linux-gnu")
        for version, tag, valid in (("1.2.0", "v1.2.0", True),
                                    ("1.2.0-preview.3", "v1.2.0-preview.3", True),
                                    ("1.2.0", "v2.0.0", False),
                                    ("2.0.1", "v2.0.1", False)):
            with self.subTest(version=version, tag=tag):
                result = subprocess.run(["bash", "-ec", script], capture_output=True, text=True,
                                        env=dict(os.environ, REQUESTED_VERSION=version,
                                                 RELEASE_TAG=tag, GITHUB_OUTPUT=os.devnull))
                self.assertEqual(result.returncode == 0, valid, result.stderr)

    def test_local_release_rejects_major_before_any_phase(self):
        root = Path(__file__).resolve().parent.parent
        for args in (["next-version.sh", "major"], ["release.sh", "2.0.1", "--from", "tag", "--dry-run"]):
            result = subprocess.run(["bash", "scripts/" + args[0], *args[1:]], cwd=root,
                                    capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("1.x", result.stderr)


class ChannelReadinessTests(unittest.TestCase):
    def setUp(self):
        self.tag = "v0.3.25"
        self.manifest = {"schema_version": 1, "name": "rpi-cli", "version": "0.3.25",
                         "tag": self.tag, "repository": channels.REPOSITORY,
                         "source_commit": "a" * 40, "targets": {}}
        self.release = {"draft": False, "prerelease": False, "tag_name": self.tag,
                        "assets": [{"name": "rpi-release.json"}]}
        for target in channels.TARGETS:
            extension = "zip" if "windows" in target else "tar.gz"
            name = f"rpi-{self.tag}-{target}.{extension}"
            self.manifest["targets"][target] = {
                "url": f"{channels.REPOSITORY}/releases/download/{self.tag}/{name}",
                "format": extension, "size": 10, "sha256": "b" * 64}
            self.release["assets"] += [{"name": name, "size": 10, "digest": "sha256:" + "b" * 64},
                                       {"name": name + ".sha256"}]

    def test_complete_release_is_ready(self):
        channels.verify(self.tag, self.manifest, self.release)

    def test_partial_release_and_changed_asset_are_rejected(self):
        for asset in self.release["assets"]:
            release = copy.deepcopy(self.release)
            release["assets"].remove(asset)
            with self.assertRaises(ValueError):
                channels.verify(self.tag, self.manifest, release)
        self.release["assets"][1]["digest"] = "sha256:" + "c" * 64
        with self.assertRaises(ValueError):
            channels.verify(self.tag, self.manifest, self.release)

    def test_wrong_publisher_missing_target_and_prerelease_are_rejected(self):
        for field, value in (("repository", "https://github.com/fork/pi-rust"),
                             ("version", "0.3.24"), ("source_commit", "invalid")):
            manifest = copy.deepcopy(self.manifest)
            manifest[field] = value
            with self.assertRaises(ValueError):
                channels.verify(self.tag, manifest, self.release)
        self.manifest["targets"].pop(next(iter(channels.TARGETS)))
        with self.assertRaises(ValueError):
            channels.verify(self.tag, self.manifest, self.release)


if __name__ == "__main__":
    unittest.main()
