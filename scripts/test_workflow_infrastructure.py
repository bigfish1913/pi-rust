"""Offline regressions for the actual inline CI/recovery workflow scripts.

No apt, sudo, network, PyYAML or GitHub credentials are needed. Recovery checks
out old tags, so release dependency setup must remain inline in its workflow.
"""
from pathlib import Path
import os
import re
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent
CI = ROOT / ".github/workflows/ci.yml"
RELEASE = ROOT / ".github/workflows/release-binaries.yml"


def job(text, name):
    return re.search(rf"^  {name}:\n(.*?)(?=^  [\w-]+:|\Z)", text, re.M | re.S)[1]


def script(text, name):
    block = re.split(r"\n(?:      - |  [\w-]+:)",
                     text.split(f"      - name: {name}\n", 1)[1], maxsplit=1)[0]
    lines = block.split("        run: |\n", 1)[1].splitlines()
    return "\n".join(line[10:] if line.startswith("          ") else line for line in lines) + "\n"


MOCKS = r'''
updates=0
installs=0
compiler_ready=$PREINSTALLED
command() {
  if [[ "$1" == -v && "$2" == musl-gcc ]]; then
    if (( compiler_ready )); then echo mock-musl-gcc; return 0; fi
    return 1
  fi
  builtin command "$@"
}
timeout() {
  [[ "$1" == 120s ]] || exit 90
  shift
  "$@"
}
sudo() { "$@"; }
apt-get() {
  case "$1" in
    update)
      updates=$((updates + 1))
      echo UPDATE
      [[ "$*" == *APT::Update::Error-Mode=any* ]] || exit 91
      if (( updates <= UPDATE_FAILURES )); then return "$FAILURE_CODE"; fi
      ;;
    install)
      installs=$((installs + 1))
      echo INSTALL
      if (( installs <= INSTALL_FAILURES )); then return "$FAILURE_CODE"; fi
      compiler_ready=1
      ;;
    *) exit 92 ;;
  esac
  [[ "$*" == *Acquire::Retries=2* && "$*" == *Acquire::http::Timeout=15* &&
     "$*" == *Acquire::https::Timeout=15* ]] || exit 93
}
sleep() { :; }
musl-gcc() {
  echo LINK_PROBE
  (( PROBE_FAILURE == 0 )) || return 1
  while [[ "$1" != -o ]]; do shift; done
  printf '#!/bin/sh\nexit 0\n' > "$2"
  chmod +x "$2"
}
'''


class AptWorkflowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        ci, release = CI.read_text(encoding="utf-8"), RELEASE.read_text(encoding="utf-8")
        cls.musl = [script(text, "Install musl linker") for text in (ci, release)]
        cls.native = script(ci, "Install Linux native dependencies")

    def execute(self, code, update=0, install=0, preinstalled=0, probe_failure=0, failure_code=100):
        with tempfile.TemporaryDirectory() as directory:
            env = os.environ | {"RUNNER_TEMP": directory.replace("\\", "/"),
                                "UPDATE_FAILURES": str(update), "INSTALL_FAILURES": str(install),
                                "PREINSTALLED": str(preinstalled), "PROBE_FAILURE": str(probe_failure),
                                "FAILURE_CODE": str(failure_code)}
            result = subprocess.run(["bash", "-euo", "pipefail"], input=MOCKS + code,
                                    text=True, capture_output=True, env=env, timeout=15)
            self.assertFalse((Path(directory) / "musl-linker-smoke").exists())
            return result

    def test_ci_and_old_tag_recovery_use_identical_inline_setup(self):
        self.assertEqual(*self.musl)
        self.assertIn("musl-gcc -static -x c -", self.musl[0])
        for path in (CI, RELEASE):
            text = path.read_text(encoding="utf-8")
            block = text.split("      - name: Install musl linker\n", 1)[1].split("\n      - ", 1)[0]
            self.assertIn("timeout-minutes: 15", block)

    def test_bash_syntax(self):
        for code in [*self.musl, self.native]:
            subprocess.run(["bash", "-n"], input=code, text=True, check=True)

    def test_retry_success_and_failure_propagation(self):
        cases = [(0, 0, 0, 1, 1), (2, 0, 0, 3, 1), (0, 2, 0, 3, 3),
                 (99, 0, 1, 3, 0), (0, 99, 1, 3, 3)]
        for index, code in enumerate([*self.musl, self.native]):
            for uf, inf, expected, updates, installs in cases:
                for failure_code in (100, 124):  # apt failure or command timeout
                    with self.subTest(script=index, update=uf, install=inf, code=failure_code):
                        result = self.execute(code, update=uf, install=inf, failure_code=failure_code)
                        self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
                        self.assertEqual(result.stdout.splitlines().count("UPDATE"), updates)
                        self.assertEqual(result.stdout.splitlines().count("INSTALL"), installs)

    def test_preinstalled_compiler_skips_network_but_still_links(self):
        for code in self.musl:
            result = self.execute(code, preinstalled=1, update=99, install=99)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertNotIn("UPDATE", result.stdout)
            self.assertNotIn("INSTALL", result.stdout)
            self.assertIn("LINK_PROBE", result.stdout)

    def test_broken_preinstalled_compiler_is_not_a_success(self):
        for code in self.musl:
            result = self.execute(code, preinstalled=1, probe_failure=1)
            self.assertNotEqual(result.returncode, 0)
            self.assertNotIn("UPDATE", result.stdout)


class ChannelWorkflowTests(unittest.TestCase):
    def test_channel_publication_depends_on_github_release_without_the_mirror(self):
        text = RELEASE.read_text(encoding="utf-8")
        for name in ("mirror", "npm", "channels"):
            self.assertRegex(job(text, name), r"(?m)^    needs: release$")
        self.assertNotIn("RustFS", job(text, "release"))
        self.assertIn("continue-on-error: ${{ inputs.mirror_only != true && "
                      "!(github.event_name == 'schedule' && !inputs.tag) }}", job(text, "mirror"))

    def test_daily_repair_can_only_mirror_an_existing_stable_release(self):
        text = RELEASE.read_text(encoding="utf-8")
        daily = "(github.event_name == 'schedule' && !inputs.tag)"
        self.assertIn("!" + daily, job(text, "build"))
        self.assertIn("||\n        " + daily, job(text, "mirror"))
        resolve = script(text, "Resolve latest stable release for daily mirror repair")
        with tempfile.TemporaryDirectory() as directory:
            for tag, valid in [("v1.4.0", True), ("v1.4.0-preview.1", False), ("v1.4.0\nX=2", False)]:
                output = Path(directory) / "env"
                output.write_text("")
                result = subprocess.run(["bash", "-c", 'gh() { echo "$TEST_TAG"; }\n' + resolve],
                                        env=os.environ | {"TEST_TAG": tag, "GITHUB_REPOSITORY": "test/rpi",
                                                          "GITHUB_ENV": str(output)})
                self.assertEqual(result.returncode == 0, valid)
                self.assertEqual(output.read_text(), f"TAG={tag}\n" if valid else "")

    def test_published_stable_assets_are_never_replaced_on_rerun(self):
        publish = script(RELEASE.read_text(encoding="utf-8"), "Publish to GitHub Release")
        publish = publish.replace("${{ inputs.preview }}", "false")
        mocks = r'''
gh() {
  echo "$*" >> "$LOG"
  case "$1 $2" in
    "release view") echo rpi-release.json ;;
    "release download") return 0 ;;
    *) return 91 ;;
  esac
}
python3() { echo "$*" >> "$LOG"; return "$VERIFY"; }
'''
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "commands"
            for verify in (0, 1):
                log.write_text("")
                result = subprocess.run(["bash", "-c", mocks + publish], cwd=directory,
                                        env=os.environ | {"TAG": "v1.4.0", "RUNNER_TEMP": directory,
                                                          "LOG": str(log), "VERIFY": str(verify)})
                self.assertEqual(result.returncode, verify)
                self.assertIn("verify-channel-release.py", log.read_text())
                self.assertNotIn("release upload", log.read_text())
                self.assertNotIn("release delete-asset", log.read_text())

    def drift_workflow(self):
        return (ROOT / ".github/workflows/release-drift.yml").read_text(encoding="utf-8")

    def step_block(self, text, name):
        return text.split(f"      - name: {name}\n", 1)[1].split("\n      - name:", 1)[0]

    def test_drift_step_feeds_the_token_env_the_monitor_reads(self):
        text = self.drift_workflow()
        monitor = (ROOT / "scripts/check-channel-drift.py").read_text(encoding="utf-8")
        documented = re.search(r'"--token-env", default="([A-Z_]+)"', monitor)[1]
        block = self.step_block(text, "Compare every install channel")
        # release-drift.yml used to export GH_TOKEN for the gh CLI steps only,
        # which left this API call anonymous and turned its 403 into fake drift.
        self.assertIn(f"          {documented}: ${{{{ github.token }}}}", block)

    def test_monitor_error_never_opens_the_drift_issue(self):
        text = self.drift_workflow()
        self.assertIn("if: steps.drift.outputs.outcome == 'drift'",
                      self.step_block(text, "Keep one open issue for the current gap"))
        self.assertIn("if: steps.drift.outputs.outcome == 'clean'",
                      self.step_block(text, "Close the issue once every tracked channel matches"))
        failure = self.step_block(text, "Fail when a channel lags or the monitor breaks")
        self.assertIn("outcome }}\" == 'drift'", failure)
        self.assertIn("could not determine any channel state", failure)

    def test_compare_step_maps_exit_codes_to_distinct_outcomes(self):
        text = self.drift_workflow()
        code = script(text, "Compare every install channel")
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory, "output")
            env = os.environ | {"RUNNER_TEMP": directory.replace("\\", "/"),
                                "GITHUB_OUTPUT": str(output),
                                "GITHUB_STEP_SUMMARY": str(Path(directory, "summary"))}
            for status, expected in ((0, "clean"), (1, "drift"), (2, "error"), (7, "error")):
                with self.subTest(monitor_exit=status):
                    output.write_text("", encoding="utf-8")
                    mock = (f'python3() {{ echo "| npm | 0.22.1 |"; return {status}; }}\n'
                            'tee() { cat; }\n'
                            'echo() { builtin echo "$@"; }\n')
                    result = subprocess.run(["bash"], input=mock + code, text=True,
                                            capture_output=True, env=env, timeout=15)
                    self.assertEqual(result.returncode, status, result.stdout + result.stderr)
                    self.assertIn(f"outcome={expected}", output.read_text(encoding="utf-8"))

    def test_winget_submission_failure_is_not_hidden_by_tee(self):
        text = (ROOT / ".github/workflows/release-channels.yml").read_text(encoding="utf-8")
        name = "Submit or update the Microsoft winget PR"
        block = text.split(f"      - name: {name}\n", 1)[1]
        # GitHub's implicit Linux shell is bash -e, without pipefail. Explicit
        # bash uses bash --noprofile --norc -e -o pipefail {0} instead.
        self.assertIn("        shell: bash\n", block)
        code = script(text, name)
        with tempfile.TemporaryDirectory() as directory:
            env = os.environ | {"RUNNER_TEMP": directory.replace("\\", "/"),
                                "GH_TOKEN": "offline-test", "TAG": "v0.22.1",
                                "GITHUB_STEP_SUMMARY": str(Path(directory) / "summary")}
            for status in (0, 1, 23):
                with self.subTest(submission_exit=status):
                    mock = f'bash() {{ echo "mock submission"; return {status}; }}\n'
                    result = subprocess.run(["bash", "--noprofile", "--norc", "-e", "-o", "pipefail"],
                                            input=mock + code, text=True, capture_output=True,
                                            env=env, timeout=15)
                    self.assertEqual(result.returncode, status, result.stdout + result.stderr)


class ValidationGateTests(unittest.TestCase):
    def setUp(self):
        self.ci = CI.read_text(encoding="utf-8")

    def test_required_aggregate_checks_every_dependency_on_ordinary_prs_too(self):
        block = job(self.ci, "release-validation")
        self.assertIn("if: always()", block)
        condition = " ".join(block.split("        if: >-\n", 1)[1].split("        run: |", 1)[0].split())
        # The aggregate must use the same exception as the validation jobs.
        msrv = job(self.ci, "msrv")
        expected = " ".join(msrv.split("    if: >-\n", 1)[1].split("    runs-on:", 1)[0].split())
        self.assertEqual(condition, expected)
        code = script(self.ci, "Require every validation job to pass")
        fields = re.findall(r"\$\{\{ (needs[^}]+) \}\}", code)
        self.assertEqual(len(fields), 7)
        for failing in [None, *fields]:
            for status in ("failure", "cancelled", "skipped"):
                with self.subTest(failing=failing, status=status):
                    rendered = re.sub(r"\$\{\{ (needs[^}]+) \}\}",
                                      lambda match: status if match[1] == failing else "success", code)
                    result = subprocess.run(["bash"], input=rendered, text=True, capture_output=True,
                                            env=os.environ | {"CI_SCOPE": "full", "SCOPE_RESULT": "success",
                                                              "GITHUB_EVENT_NAME": "pull_request"})
                    self.assertEqual(result.returncode == 0, failing is None)

    def test_docs_gate_requires_classification_and_every_retained_check(self):
        heavy = {"platform-startup", "extension-compatibility", "resources"}
        for name in heavy:
            block = job(self.ci, name)
            self.assertIn("needs: [scope, check, msrv]", block)
            self.assertIn("needs.scope.outputs.preflight != 'true'", block)
            self.assertIn("needs.scope.outputs.mode != 'docs'", block)
        for name in ("check", "test", "msrv", "windows-installer", "windows-plugin-lifecycle"):
            self.assertNotIn("needs.scope", job(self.ci, name))
        gate = job(self.ci, "release-validation")
        self.assertIn("needs: [scope,", gate)
        self.assertIn("CI_SCOPE: ${{ needs.scope.outputs.preflight == 'true' && 'preflight' || needs.scope.outputs.mode }}", gate)
        self.assertIn("name: Release PR validation${{ needs.scope.outputs.preflight == 'true' && ' (preflight)' || '' }}", gate)
        self.assertIn("SCOPE_RESULT: ${{ needs.scope.result }}", gate)
        code = script(self.ci, "Require every validation job to pass")
        fields = re.findall(r"\$\{\{ (needs[^}]+) \}\}", code)
        results = {field: "skipped" if any(name in field for name in heavy) else "success"
                   for field in fields}
        self.assertEqual(list(results.values()).count("skipped"), 3)

        def passes(outcomes, scope="docs", classification="success", event="pull_request"):
            shell = re.sub(r"\$\{\{ (needs[^}]+) \}\}", lambda m: outcomes[m[1]], code)
            env = os.environ | {"CI_SCOPE": scope, "SCOPE_RESULT": classification,
                                "GITHUB_EVENT_NAME": event}
            return subprocess.run(["bash"], input=shell, text=True, env=env).returncode == 0

        self.assertTrue(passes(results))
        self.assertTrue(passes(results, scope="preflight"))
        self.assertFalse(passes(results, scope="preflight", event="push"))
        self.assertFalse(passes(results | {"needs.test.result": "failure"}, scope="preflight"))
        for field in fields:
            for status in ("failure", "cancelled", "skipped", "success"):
                with self.subTest(field=field, status=status):
                    self.assertEqual(passes(results | {field: status}), results[field] == status)
        for invalid in ("failure", "cancelled", "skipped", ""):
            self.assertFalse(passes(results, classification=invalid))
        self.assertFalse(passes(results, scope=""))
        self.assertFalse(passes(results, scope="full"))
        for event in ("push", "workflow_dispatch", "schedule"):
            self.assertFalse(passes(results, event=event))

    def test_only_drafts_and_confirmed_behind_code_use_preflight(self):
        code = script(self.ci, "Select PR validation stage")
        self.assertIn("github.base_ref == 'main' && steps.files.outputs.mode == 'full'", self.ci)
        self.assertIn("cancel-in-progress: ${{ github.event_name == 'pull_request' }}", self.ci)
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "outputs"
            for draft, status, expected in (("false", "ahead", False), ("true", "ahead", True),
                                            ("false", "diverged", True), ("false", "error", False)):
                output.write_bytes(b"")
                env = os.environ | {"DRAFT": draft, "RELATION": status, "GITHUB_OUTPUT": str(output),
                                    "BASE_SHA": "a" * 40, "HEAD_SHA": "b" * 40, "GITHUB_REPOSITORY": "o/r"}
                mock = 'gh() { [[ "$RELATION" != error ]] || return 1; echo "$RELATION"; }\n'
                subprocess.run(["bash"], input=mock + code, env=env, text=True, check=True)
                self.assertEqual(output.read_text().strip(), "preflight=true" if expected else "")

    def test_scope_uses_the_complete_merge_diff_and_both_names_of_renames(self):
        import sys
        code = script(self.ci, "Classify the PR merge tree")
        scope = job(self.ci, "scope")
        self.assertIn("fetch-depth: 2", scope)
        self.assertIn("persist-credentials: false", scope)
        self.assertIn("github.event.pull_request.base.sha", scope)
        self.assertIn("github.event.pull_request.head.sha", scope)
        self.assertIn("steps.files.outputs.mode || 'full'", scope)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            env = os.environ | {"GIT_AUTHOR_NAME": "fixture", "GIT_COMMITTER_NAME": "fixture",
                                "GIT_AUTHOR_EMAIL": "ci@example.test", "GIT_COMMITTER_EMAIL": "ci@example.test"}

            def git(*args):
                return subprocess.check_output(["git", *args], cwd=root, env=env, text=True).strip()

            git("init", "-q")
            (root / "seed").write_bytes(b"fixture\n")
            blob = git("hash-object", "-w", "seed")
            git("update-index", "--add", "--cacheinfo", "100644", blob, "source.rs")
            protocol = "crates/rpi-ai/src/providers/anthropic/build_params.rs"
            compaction = "crates/rpi-harness/src/compaction/compaction.rs"
            guarded = "crates/rpi-ai/src/providers/openai_responses.rs"
            for path in (protocol, compaction):
                git("update-index", "--add", "--cacheinfo", "100644", blob, path)
            (root / "seed").write_bytes(b'#[cfg(target_os = "macos")] fn old() {}')
            git("update-index", "--add", "--cacheinfo", "100644", git("hash-object", "-w", "seed"), guarded)
            base = git("commit-tree", git("write-tree"), "-m", "base")
            output = root / "outputs"

            def classify(paths, *, remove=False, mode="100644", stale=False, content=b"changed\n",
                         event="pull_request", target="main", branch="topic"):
                (root / "seed").write_bytes(content)
                blob = git("hash-object", "-w", "seed")
                git("read-tree", base)
                if remove:
                    git("update-index", "--force-remove", "source.rs")
                for path in paths:
                    git("update-index", "--add", "--cacheinfo", mode, blob, path)
                tree = git("write-tree")
                head = git("commit-tree", tree, "-p", base, "-m", "topic")
                merge = git("commit-tree", tree, "-p", base, "-p", head, "-m", "merge")
                git("update-ref", "HEAD", merge)
                output.write_bytes(b"")
                subprocess.run([sys.executable, "-c", code], cwd=root, check=True, capture_output=True,
                               env=env | {"BASE_SHA": base, "HEAD_SHA": base if stale else head,
                                          "GITHUB_EVENT_NAME": event, "GITHUB_BASE_REF": target,
                                          "GITHUB_HEAD_REF": branch,
                                          "GITHUB_OUTPUT": str(output)})
                return output.read_text().strip()

            self.assertEqual(classify(["AGENTS.md", "AGENTS.en.md", "docs/guides/intro.en.md"]), "mode=docs")
            self.assertEqual(classify(["CONTRIBUTING.zh-CN.md", "SECURITY.zh-CN.md"]), "mode=docs")
            self.assertEqual(classify(["README.md"], remove=True), "mode=full")
            self.assertEqual(classify(["README.md"], stale=True), "mode=full")
            self.assertEqual(classify([]), "mode=full")
            for mode in ("100755", "120000"):
                self.assertEqual(classify(["docs/a.md"], mode=mode), "mode=full")
            for path in ("src/lib.rs", "Cargo.lock", ".github/workflows/ci.yml", "docs/tool.sh",
                         "CHANGELOG.md", "docs/rpi-tool/user-guide.md", "docs/extensions/tool-program.md",
                         "crates/rpi-cli/embedded-docs/user-guide.md", "docs/a\nb.md"):
                with self.subTest(path=path):
                    self.assertEqual(classify(["README.md", path]), "mode=full")

            portable = 'mode=full\nextension_os=["ubuntu-latest","windows-latest"]'
            for paths in ([protocol], [compaction, "README.md"], [protocol, compaction],
                          ["scripts/pr_merge_queue.py", ".github/workflows/readme-images.yml"]):
                self.assertEqual(classify(paths), portable)
            for path in (guarded, "crates/rpi-ai/src/providers/anthropic/cost.rs", "Cargo.toml", "Cargo.lock",
                         "crates/rpi-plugin-sdk/src/lib.rs", "crates/rpi-extensions/src/loader.rs",
                         "crates/rpi-cli/src/install.rs", "scripts/extension-compatibility.py",
                         "docs/rpi-tool/README.md", ".github/workflows/ci.yml", "unknown"):
                with self.subTest(path=path):
                    self.assertEqual(classify([protocol, path]), "mode=full")
            for content in (b'#[cfg(target_os="macos")]', b'#[repr(C)]', b'extern "C" fn run()',
                            b'libloading::Library', b'unsafe { call() }', b'include!("native.rs")', b'\0'):
                with self.subTest(content=content):
                    self.assertEqual(classify([protocol], content=content), "mode=full")
            for change in (dict(remove=True), dict(stale=True), dict(mode="100755"), dict(mode="120000"),
                           dict(branch="release-plz-123"), dict(branch=""), dict(target="preview"),
                           dict(event="push"), dict(event="schedule"), dict(event="workflow_dispatch")):
                with self.subTest(change=change):
                    self.assertEqual(classify([protocol], **change), "mode=full")

    def test_extension_matrix_defaults_to_all_platforms_and_keeps_startup(self):
        self.assertIn("extension_os: ${{ steps.files.outputs.extension_os }}", job(self.ci, "scope"))
        compat = job(self.ci, "extension-compatibility")
        self.assertIn("os: ${{ fromJSON(needs.scope.outputs.extension_os || "
                      "'[\"ubuntu-latest\",\"macos-15\",\"windows-latest\"]') }}", compat)
        self.assertNotIn("continue-on-error", compat)
        self.assertIn("runs-on: ${{ matrix.os }}", compat)
        startup = job(self.ci, "platform-startup")
        self.assertNotIn("extension_os", startup)
        for target in ("aarch64-apple-darwin", "x86_64-apple-darwin"):
            self.assertIn(f"target: {target}", startup)

    def test_performance_and_release_platform_baselines_do_not_drift(self):
        resources = job(self.ci, "resources")
        self.assertIn("runs-on: ubuntu-24.04", resources)
        self.assertIn("--max-ready-ms 4000 --max-single-ready-ms 8000", resources)
        self.assertIn("--max-ready-ms 6000 --max-single-ready-ms 10000", resources)
        self.assertIn("--frames 701000 --entries 21733 --repeats 3", resources)
        self.assertIn("ImageVersion", resources)
        self.assertIn("${{ env.COLD_START_DIAGNOSTICS_NAME }}-environment.txt", resources)
        self.assertNotIn("continue-on-error", resources)
        platform = job(self.ci, "platform-startup")
        for target in ("x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl"):
            self.assertIn(f"- os: ubuntu-24.04\n            target: {target}", platform)
        # Retain rolling compatibility coverage AND branch-protection names.
        self.assertIn("os: [ubuntu-latest, windows-latest]", self.ci)
        self.assertIn("name: Release PR validation", self.ci)


if __name__ == "__main__":
    unittest.main()
