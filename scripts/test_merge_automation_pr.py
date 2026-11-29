import importlib.util
import os
from pathlib import Path
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "merge_automation_pr", Path(__file__).with_name("merge-automation-pr.py")
)
merge_pr = importlib.util.module_from_spec(spec)
spec.loader.exec_module(merge_pr)
BASE = "a" * 40
HEAD = "b" * 40


class ScopeTests(unittest.TestCase):
    def test_scope_rejects_out_of_date_base_unexpected_paths_and_mode_changes(self):
        for actual_base, change, entry in (
            ("c" * 40, "M\tREADME.md", "100644 blob "),
            (BASE, "M\t.github/workflows/ci.yml", "100644 blob "),
            (BASE, "T\tREADME.md", "120000 blob "),
            (BASE, "M\tREADME.md", "100755 blob "),
        ):
            with self.subTest(change=change, entry=entry), patch.object(
                merge_pr, "git", side_effect=[actual_base, change, entry, entry]
            ):
                with self.assertRaises(ValueError):
                    merge_pr.validate_scope(BASE, HEAD, merge_pr.IMAGE_FILES)

    def test_images_only_accept_matching_cache_dates(self):
        def readme(day):
            url = f"{merge_pr.images.WECHAT_URL}?date={day}"
            return f'<a href="{url}"><img src="{url}"></a>\n'

        contents = {BASE: readme("2026-11-28"), HEAD: readme("2026-11-29")}
        with patch.object(merge_pr, "validate_scope", return_value=merge_pr.IMAGE_FILES), \
                patch.object(merge_pr, "blob", side_effect=lambda sha, path: contents[sha]):
            merge_pr.validate_images(BASE, HEAD)
            contents[HEAD] += "unrelated text"
            with self.assertRaisesRegex(ValueError, "Only the WeChat image cache date"):
                merge_pr.validate_images(BASE, HEAD)

    def test_release_fixture_lock_can_only_bump_the_local_sdk(self):
        previous = """
version = 4
[[package]]
name = "rpi-plugin-sdk"
version = "0.32.0"
dependencies = ["serde_json"]
[[package]]
name = "serde_json"
version = "1.0.150"
source = "registry+https://github.com/rust-lang/crates.io-index"
"""
        updated = previous.replace('"0.32.0"', '"0.33.0"')
        self.assertIn(merge_pr.PARITY_LOCK, merge_pr.RELEASE_FILES)
        with patch.object(merge_pr, "blob", side_effect=[previous, updated]):
            merge_pr.validate_parity_lock(BASE, HEAD, "0.33.0")
        for invalid in (previous, updated.replace('"1.0.150"', '"1.0.151"')):
            with self.subTest(invalid=invalid), \
                    patch.object(merge_pr, "blob", side_effect=[previous, invalid]):
                with self.assertRaisesRegex(ValueError, "only update the local rpi-plugin-sdk"):
                    merge_pr.validate_parity_lock(BASE, HEAD, "0.33.0")


class MergeTests(unittest.TestCase):
    def setUp(self):
        self.pr = {"number": 42, "state": "open", "draft": False,
                   "base": {"ref": "main", "repo": {"full_name": merge_pr.REPOSITORY}},
                   "head": {"ref": "release-plz-example", "sha": HEAD,
                            "repo": {"full_name": merge_pr.REPOSITORY}}}
        environment = {"GITHUB_REPOSITORY": merge_pr.REPOSITORY, "GITHUB_REF": "refs/heads/main",
                       "GITHUB_EVENT_NAME": "schedule"}
        self.addCleanup(patch.stopall)
        patch.dict(os.environ, environment).start()
        self.validate_release = patch.object(merge_pr, "validate_release", return_value="0.32.1").start()

    def test_merge_pins_head_and_sets_a_clean_squash_message(self):
        responses = [self.pr, {"object": {"sha": BASE}}, {"merged": True, "sha": "c" * 40}]
        with patch.object(merge_pr.release, "api", side_effect=responses) as api, \
                patch.object(merge_pr, "git", side_effect=["", HEAD, BASE]):
            merge_pr.merge("release", HEAD, 42)
        self.validate_release.assert_called_once_with(BASE, HEAD)
        args = api.call_args.args
        self.assertEqual(args[:3], (f"repos/{merge_pr.REPOSITORY}/pulls/42/merge", "--method", "PUT"))
        self.assertIn(f"sha={HEAD}", args)
        self.assertIn("merge_method=squash", args)
        self.assertIn("commit_title=chore(release): prepare 0.32.1 (#42)", args)

    def test_changed_main_stops_before_merge(self):
        responses = [self.pr, {"object": {"sha": "c" * 40}}]
        with patch.object(merge_pr.release, "api", side_effect=responses) as api, \
                patch.object(merge_pr, "git", side_effect=["", HEAD, BASE]):
            with self.assertRaisesRegex(ValueError, "main advanced"):
                merge_pr.merge("release", HEAD, 42)
        self.assertEqual(api.call_count, 2)

    def test_draft_wrong_head_and_fork_stop_before_fetch_or_merge(self):
        for pr in (self.pr | {"draft": True},
                   self.pr | {"head": self.pr["head"] | {"sha": BASE}},
                   self.pr | {"head": self.pr["head"] | {"repo": {"full_name": "fork/pi-rust"}}}):
            with self.subTest(pr=pr), patch.object(merge_pr.release, "api", return_value=pr) as api, \
                    patch.object(merge_pr, "git") as git:
                with self.assertRaises(ValueError):
                    merge_pr.merge("release", HEAD, 42)
                self.assertEqual(api.call_count, 1)
                git.assert_not_called()

    def test_untrusted_event_never_calls_github(self):
        with patch.dict(os.environ, {"GITHUB_EVENT_NAME": "pull_request"}), \
                patch.object(merge_pr.release, "api") as api:
            with self.assertRaises(ValueError):
                merge_pr.merge("release", HEAD, 42)
            api.assert_not_called()


if __name__ == "__main__":
    unittest.main()
