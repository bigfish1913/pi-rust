"""Offline checks for the trusted CI cancellation recovery workflow."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import textwrap
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parent.parent
RECOVERY = ROOT / ".github/workflows/ci-transient-recovery.yml"


class CiTransientRecoveryTests(unittest.TestCase):
    def setUp(self):
        self.workflow = RECOVERY.read_text(encoding="utf-8")

    def test_is_workflow_run_only_and_has_no_untrusted_checkout(self):
        self.assertIn("workflow_run:", self.workflow)
        self.assertIn("types: [completed]", self.workflow)
        self.assertIn("actions: write", self.workflow)
        self.assertIn("contents: read", self.workflow)
        self.assertNotIn("actions/checkout", self.workflow)
        self.assertNotIn("secrets.", self.workflow)

    def test_only_retries_first_trusted_main_run(self):
        for expression in (
            "github.event.workflow_run.conclusion == 'failure'",
            "github.event.workflow_run.run_attempt == 1",
            "github.event.workflow_run.head_branch == 'main'",
            "github.event.workflow_run.head_repository.full_name == github.repository",
            "github.event.workflow_run.event == 'schedule'",
            "github.event.workflow_run.event == 'push'",
            "github.event.workflow_run.event == 'workflow_dispatch'",
        ):
            self.assertIn(expression, self.workflow)

    @unittest.skipUnless(shutil.which("jq"), "jq is required to run the workflow filter")
    def test_extracts_jobs_from_each_rest_api_page(self):
        first = {"name": "Platform startup", "conclusion": "cancelled"}
        second = {"name": "Cargo test", "conclusion": "success"}
        pages = [{"total_count": 2, "jobs": [job]} for job in (first, second)]
        expression = re.search(r"\| jq '([^']+)'\)\"", self.workflow).group(1)
        result = subprocess.run(["jq", expression], input=json.dumps(pages),
                                text=True, capture_output=True, check=True)
        self.assertEqual(json.loads(result.stdout), [first, second])

    @unittest.skipUnless(shutil.which("jq"), "jq is required to run the workflow filter")
    def test_main_retry_recognizes_the_current_msrv_and_rejects_mixed_failures(self):
        ci = RECOVERY.with_name("ci.yml").read_text(encoding="utf-8")
        name = re.search(r"^    name: (Rust [^\n]+)$", ci, re.MULTILINE)[1]
        msrv = name.replace("${{ matrix.os }}", "ubuntu-latest")
        block = self.workflow.split("        run: |\n", 1)[1].split("  retry-pr-validation:", 1)[0]
        script = textwrap.dedent(block)
        mock = 'gh() { if [[ "$1" == api ]]; then echo "$PAGES"; else echo "CALL $*"; fi; }\n'
        platform = {"name": "Platform startup (aarch64-apple-darwin)", "conclusion": "cancelled"}
        for jobs, expected in [([{"name": msrv, "conclusion": "cancelled"}], True),
                               ([platform, {"name": msrv, "conclusion": "failure"}], False),
                               ([platform, {"name": msrv, "conclusion": "success"}], True),
                               ([{"name": msrv, "conclusion": "success"}], False)]:
            with self.subTest(jobs=jobs):
                env = os.environ | {"RUN_ID": "123", "REPOSITORY": "owner/project",
                                    "PAGES": json.dumps([{"jobs": jobs}])}
                result = subprocess.run(["bash"], input=mock + script, env=env,
                                        text=True, capture_output=True, check=True)
                self.assertEqual("CALL run rerun 123 --repo owner/project" in result.stdout, expected)

    def test_only_cancellation_only_validation_failures_retry_the_whole_run(self):
        validation_families = (
            "Rust [0-9]+[.][0-9]+ ",
            "Cargo check",
            "Cargo test",
            "Windows installer",
            "Platform startup",
            "Offline resource regression",
            "Official extension compatibility",
        )
        for family in validation_families:
            self.assertIn(family, self.workflow)
        self.assertIn('conclusion == "cancelled"', self.workflow)
        self.assertIn('conclusion == "failure"', self.workflow)
        self.assertIn('gh run rerun "${RUN_ID}"', self.workflow)
        self.assertIn("run_attempt becomes 2", self.workflow)
        self.assertNotIn("gh run rerun --failed", self.workflow)


class PrRecoveryTests(unittest.TestCase):
    def setUp(self):
        text = RECOVERY.read_text(encoding="utf-8")
        self.block = text.split("  retry-pr-validation:\n", 1)[1]
        self.code = textwrap.dedent(self.block.split("        run: |\n", 1)[1])
        self.run = dict(event="pull_request", status="completed", conclusion="failure", run_attempt=1,
                        path=".github/workflows/ci.yml", head_branch="fix/assets", head_sha="a" * 40,
                        head_repository={"id": 7, "owner": {"login": "fork"}}, pull_requests=[])
        self.pr = dict(state="open", base={"ref": "main"}, head={"repo": {"id": 7},
                       "ref": "fix/assets", "sha": self.run["head_sha"]})
        self.job = dict(name="Platform startup (aarch64-apple-darwin)", id=111, run_id=42,
                        run_attempt=1, head_sha=self.run["head_sha"], conclusion="cancelled",
                        steps=[], runner_name="")
        self.gate = dict(name="Release PR validation", conclusion="failure")
        self.annotation = {"annotation_level": "failure", "message":
                           "The job was not acquired by Runner of type hosted even after multiple attempts"}

    def run_script(self, *, run=None, attempt=1, prs=None, jobs=None, annotations=None, total=None):
        prefix = "repos/owner/project/"
        run = self.run if run is None else run
        jobs = [self.job, self.gate] if jobs is None else jobs
        answers = {
            "actions/runs/42": run,
            "pulls": [self.pr] if prs is None else prs,
            "actions/runs/42/jobs?filter=latest&per_page=100": {
                "total_count": len(jobs) if total is None else total, "jobs": jobs},
        }

        def read(command):
            self.assertEqual(command[:4], ["gh", "api", "--method", "GET"])
            self.assertTrue(command[4].startswith(prefix))
            path = command[4][len(prefix):]
            if path == "pulls":
                self.assertEqual(command[5:], ["-f", "state=open", "-f", "head=fork:" + run["head_branch"]])
            if path.startswith("check-runs/"):
                self.assertRegex(path, r"^check-runs/\d+/annotations$")
                return json.dumps([self.annotation] if annotations is None else annotations)
            return json.dumps(answers[path])

        env = {"GITHUB_REPOSITORY": "owner/project", "RUN_ID": "42", "ATTEMPT": str(attempt)}
        with patch.dict(os.environ, env, clear=True), patch.object(subprocess, "check_output", read), \
                patch.object(subprocess, "run") as post, patch("builtins.print"):
            exec(compile(self.code, str(RECOVERY), "exec"), {})
        if not post.called:
            return None
        self.assertEqual(post.call_count, 1)
        self.assertEqual(post.call_args.kwargs, {"check": True})
        command, = post.call_args.args
        self.assertEqual(command[:4], ["gh", "api", "--method", "POST"])
        self.assertTrue(command[4].startswith(prefix))
        return command[4][len(prefix):]

    def test_pr_job_is_scoped_to_metadata_and_never_checks_out_the_pr(self):
        self.assertIn("github.event.workflow_run.event == 'pull_request'", self.block)
        self.assertIn("github.event.workflow_run.run_attempt <= 2", self.block)
        self.assertIn("pull-requests: read", self.block)
        self.assertIn("checks: read", self.block)
        self.assertNotIn("contents: write", self.block)
        self.assertNotIn("uses:", self.block)
        self.assertNotIn("${{", self.code)
        self.assertNotIn("shell=True", self.code)

    def test_fork_single_job_and_multiple_jobs(self):
        self.assertEqual(self.run_script(), "actions/jobs/111/rerun")
        second = self.job | {"id": 222, "name": "Official extension compatibility (macos-15)"}
        self.assertEqual(self.run_script(jobs=[self.job, second, self.gate]), "actions/runs/42/rerun")
        retry = self.run | {"run_attempt": 2, "path": ".github/workflows/codemode-checks.yml",
                            "conclusion": "cancelled"}
        native = self.job | {"name": "tool-program (macos-15)", "run_attempt": 2}
        self.assertEqual(self.run_script(run=retry, attempt=2, jobs=[native]), "actions/jobs/111/rerun")

    def test_preflight_aggregate_never_hides_an_actual_failed_check(self):
        gate = self.gate | {"name": "Release PR validation (preflight)"}
        self.assertEqual(self.run_script(jobs=[self.job, gate]), "actions/jobs/111/rerun")
        self.assertIsNone(self.run_script(jobs=[self.job, gate, dict(name="Cargo test", conclusion="failure")]))

    def test_stale_run_or_unrelated_pr_cannot_trigger_retry(self):
        for change in (dict(event="push"), dict(status="in_progress"), dict(conclusion="success"),
                       dict(path=".github/workflows/other.yml"), dict(head_repository=None),
                       dict(head_branch="other"), dict(head_sha="b" * 40), dict(run_attempt=2)):
            with self.subTest(change=change):
                self.assertIsNone(self.run_script(run=self.run | change))
        self.assertIsNone(self.run_script(attempt=3, run=self.run | {"run_attempt": 3},
                                          jobs=[self.job | {"run_attempt": 3}]))
        self.assertIsNone(self.run_script(prs=[]))
        for change in (dict(state="closed"), dict(base={"ref": "other"}),
                       dict(head=self.pr["head"] | {"repo": {"id": 8}})):
            self.assertIsNone(self.run_script(prs=[self.pr | change]))

    def test_no_retry_for_ambiguous_cancel_or_real_failure(self):
        for change in (dict(name="Other"), dict(steps=[{"name": "Build"}]), dict(runner_name="runner"),
                       dict(run_id=999), dict(head_sha="other"), dict(run_attempt=2),
                       dict(conclusion="timed_out"), dict(conclusion="failure")):
            with self.subTest(change=change):
                self.assertIsNone(self.run_script(jobs=[self.job | change, self.gate]))
        self.assertIsNone(self.run_script(jobs=[self.gate]))
        self.assertIsNone(self.run_script(jobs=[self.job, dict(name="Cargo test", conclusion="failure")]))
        self.assertIsNone(self.run_script(annotations=[]))
        self.assertIsNone(self.run_script(annotations=[self.annotation | {"message": "cancelled by user"}]))
        self.assertIsNone(self.run_script(total=101))


if __name__ == "__main__":
    unittest.main()
