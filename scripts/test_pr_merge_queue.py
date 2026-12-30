"""Offline checks of the protected PR updater. Never make real API calls."""
import copy
import json
import os
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch

import pr_merge_queue as queue

ROOT = Path(__file__).resolve().parents[1]
REPO = "owner/project"
BASE = "a" * 40


def candidate(number=1):
    sha = f"{number:040x}"
    return dict(number=number, headRefName=f"topic-{number}", headRefOid=sha, isDraft=False,
                isCrossRepository=True, maintainerCanModify=True, author={"login": "contributor"},
                mergeable="MERGEABLE", mergeStateStatus="BEHIND", reviewDecision="APPROVED",
                autoMergeRequest=dict(enabledAt=f"2026-03-01T00:00:{number:02}Z", mergeMethod="SQUASH",
                                      enabledBy={"login": "owner"}),
                latestOpinionatedReviews=dict(pageInfo=dict(hasNextPage=False), nodes=[
                    dict(state="APPROVED", author={"login": "owner"}, commit={"oid": sha})]),
                commits=dict(nodes=[dict(commit=dict(oid=sha, statusCheckRollup=dict(state="SUCCESS")))]))


def snapshot(prs, base=BASE, partial=False):
    return {"data": {"repository": {"ref": {"target": {"oid": base}}, "pullRequests": {
        "pageInfo": {"hasNextPage": partial}, "nodes": prs}}}}


class QueueTests(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch.dict(os.environ, {"GH_TOKEN": "readonly", "SYNC_TOKEN": "fixture"}, clear=True))
        self.enterContext(patch("builtins.print"))
        self.responses = []
        self.current = set()
        self.puts = []
        self.enterContext(patch.object(subprocess, "check_output", self.respond))

    def respond(self, command, *, env, timeout):
        self.assertEqual(command[:2], ["gh", "api"])
        self.assertNotIn("SYNC_TOKEN", env)
        if command[2:4] == ["--method", "PUT"]:
            self.assertEqual(env["GH_TOKEN"], "fixture")
            self.puts.append(command[4:])
            return b'{"message":"Updating pull request branch."}'
        self.assertEqual(env["GH_TOKEN"], "readonly")
        if command[2] == "graphql":
            self.assertNotIn("mutation", command[4])
            return json.dumps(self.responses.pop(0))
        self.assertRegex(command[2], r"^repos/owner/project/compare/[0-9a-f]{40}\.\.\.[0-9a-f]{40}\?per_page=1$")
        sha = command[2].split("...")[1].split("?")[0]
        return json.dumps({"status": "ahead" if sha in self.current else "diverged"})

    def test_two_snapshots_and_exactly_one_guarded_update_in_queue_order(self):
        first, second = candidate(1), candidate(2)
        self.responses = [snapshot([second, first])] * 2
        queue.run(REPO, apply=True)
        self.assertEqual(self.responses, [])
        self.assertEqual(self.puts, [["repos/owner/project/pulls/1/update-branch", "-f",
                                      "expected_head_sha=" + first["headRefOid"]]])

    def test_conflicts_and_ineligible_entries_do_not_block_next_candidate(self):
        for change in (dict(isDraft=True), dict(autoMergeRequest=None), dict(mergeable="CONFLICTING"),
                       dict(mergeStateStatus="DIRTY"), dict(reviewDecision="CHANGES_REQUESTED"),
                       dict(reviewDecision="REVIEW_REQUIRED"), dict(maintainerCanModify=False),
                       dict(headRefName="release-plz-123"), dict(headRefName="automation/readme-images"),
                       dict(headRefName="main"), dict(headRefName="preview")):
            with self.subTest(change=change):
                chosen = queue.select(REPO, BASE, [candidate() | change, candidate(2)])
                self.assertEqual(chosen[0], 2)

    def test_native_opt_in_owner_and_exact_external_review_required(self):
        row = candidate()
        for change in (dict(mergeMethod="MERGE"), dict(enabledBy=None), dict(enabledBy={"login": "other"})):
            pr = row | {"autoMergeRequest": row["autoMergeRequest"] | change}
            self.assertFalse(queue.eligible(pr, "owner"))
        for change in (dict(state="CHANGES_REQUESTED"), dict(author=None), dict(commit=None),
                       dict(author={"login": "other"}), dict(commit={"oid": "b" * 40})):
            pr = copy.deepcopy(row)
            pr["latestOpinionatedReviews"]["nodes"][0].update(change)
            self.assertFalse(queue.eligible(pr, "owner"))
        row["latestOpinionatedReviews"]["nodes"] = []
        self.assertFalse(queue.eligible(row, "owner"))
        row.update(author={"login": "owner"}, reviewDecision=None, maintainerCanModify=False, isCrossRepository=False)
        self.assertTrue(queue.eligible(row, "owner"))
        row["latestOpinionatedReviews"]["pageInfo"]["hasNextPage"] = True
        self.assertFalse(queue.eligible(row, "owner"))

    def test_current_pr_reserves_the_only_slot_until_merge_or_failure(self):
        current = candidate(2)
        self.current.add(current["headRefOid"])
        for status in ["PENDING", "SUCCESS", None, "FAILURE", "ERROR"]:
            current["commits"]["nodes"][0]["commit"]["statusCheckRollup"] = {"state": status} if status else None
            chosen = queue.select(REPO, BASE, [candidate(), current])
            self.assertEqual(chosen is None, status not in ("FAILURE", "ERROR"))

    def test_rechecks_changes_and_fails_closed_on_incomplete_data(self):
        pr = candidate()
        for second in [snapshot([]), snapshot([pr], base="f" * 40), snapshot([candidate(2)]),
                       snapshot([pr | {"headRefOid": "c" * 40}]), snapshot([pr | {"autoMergeRequest": None}]),
                       snapshot([pr | {"reviewDecision": "CHANGES_REQUESTED"}]), snapshot([pr], partial=True),
                       {"errors": [{"message": "denied"}]}]:
            self.responses = [snapshot([pr]), second]
            with self.assertRaises(RuntimeError):
                queue.run(REPO, apply=True)
            self.assertFalse(self.puts)

    def test_dry_run_busy_and_no_token_are_read_only(self):
        self.responses = [snapshot([candidate()])] * 3 + [snapshot([])]
        queue.run(REPO)
        self.assertTrue(queue.run(REPO, busy=True))
        del os.environ["SYNC_TOKEN"]
        with self.assertRaises(RuntimeError):
            queue.run(REPO, apply=True)
        self.assertFalse(queue.run(REPO, busy=True))
        self.assertFalse(self.puts)

    def test_branch_advance_and_api_rejection_do_not_fall_through_to_another_write(self):
        rows = [candidate(), candidate(2)]
        self.responses = [snapshot(rows), snapshot(rows)]
        real_read = self.respond

        def refuse_put(command, **kwargs):
            result = real_read(command, **kwargs)
            if command[2:4] == ["--method", "PUT"]:
                raise subprocess.CalledProcessError(1, command)
            return result

        with patch.object(subprocess, "check_output", refuse_put), self.assertRaises(subprocess.CalledProcessError):
            queue.run(REPO, apply=True)
        self.assertEqual(len(self.puts), 1)

    def test_workflow_uses_only_main_and_never_directly_merges(self):
        workflow = (ROOT / ".github/workflows/pr-merge-queue.yml").read_text()
        for text in ("branches: [main]", "refs/heads/main", "persist-credentials: false",
                     "cancel-in-progress: false", "environment: automation-merge", "auto_merge_enabled",
                     "workflow_run:", "workflow_dispatch:", "python3 -I scripts/pr_merge_queue.py"):
            self.assertIn(text, workflow)
        for text in ("github.event.pull_request.head", "secrets.RPI_AUTOMERGE_APP_PRIVATE_KEY",
                     "contents: write", "--admin", "gh pr merge", "schedule:"):
            self.assertNotIn(text, workflow)


if __name__ == "__main__":
    unittest.main()
