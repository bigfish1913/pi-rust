#!/usr/bin/env python3
"""Offline regressions for the entry memory/concurrency benchmark harness.

python3 -B -m unittest discover -s scripts -p test_bench_entries.py -v
"""
import ast
import importlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

sys.dont_write_bytecode = True

HERE = Path(__file__).resolve().parent
BENCH_DIR = HERE / "bench-entries"
sys.path.insert(0, str(BENCH_DIR))


def load_core():
    import core
    return core


@unittest.skipUnless(os.name == "posix", "Linux benchmark utilities")
class CgroupBaseSelectionTests(unittest.TestCase):
    """`CgroupV2` must accept only delegated cgroup v2 subtrees that expose memory."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.core = load_core()

    def make_cgroup(self, path: Path, controllers="cpu memory pids", subtree="cpu memory pids"):
        path.mkdir(parents=True, exist_ok=True)
        (path / "cgroup.procs").write_text("")
        (path / "cgroup.controllers").write_text(controllers + "\n")
        (path / "cgroup.subtree_control").write_text(subtree + "\n")
        return path

    def test_explicit_root_accepted_with_memory_controller(self):
        base = self.make_cgroup(self.root / "delegated")
        self.assertEqual(self.core.CgroupV2._find_base(str(base)), base)

    def test_explicit_root_rejected_without_memory_controller(self):
        base = self.make_cgroup(self.root / "no-memory", controllers="cpu pids", subtree="cpu pids")
        with self.assertRaises(RuntimeError):
            self.core.CgroupV2._find_base(str(base))

    def test_explicit_root_rejected_when_subtree_lacks_memory(self):
        base = self.make_cgroup(self.root / "no-subtree", subtree="cpu pids")
        with self.assertRaises(RuntimeError):
            self.core.CgroupV2._find_base(str(base))

    def test_current_cgroup_walk_skips_parent_without_memory_controller(self):
        # current child lacks memory in cgroup.subtree_control while its delegated
        # parent provides it; the predicate must prefer the parent.
        top = self.make_cgroup(self.root / "top")
        child = self.make_cgroup(top / "rpi-agent.service", controllers="cpu memory pids",
                                 subtree="cpu pids")
        self.assertFalse(self.core.CgroupV2._can_host_leaf(child))
        self.assertTrue(self.core.CgroupV2._can_host_leaf(top))

    def test_created_leaf_without_memory_peak_is_refused(self):
        base = self.make_cgroup(self.root / "leaf-check")
        # A leaf without memory.peak must not be used for measurement.
        self.core.CgroupV2.BASE_OVERRIDE = base
        self.addCleanup(setattr, self.core.CgroupV2, "BASE_OVERRIDE", None)
        with mock.patch.object(self.core.CgroupV2, "_find_base", return_value=base):
            with self.assertRaises(RuntimeError):
                self.core.CgroupV2("missing-memory-peak")


class NoPrivilegedHelperTests(unittest.TestCase):
    """The harness must not ship or invoke a setuid/sudo helper."""

    def test_cg_launch_source_removed(self):
        self.assertFalse((BENCH_DIR / "cg_launch.c").exists())

    def test_no_sudo_or_setuid_invocation_in_sources(self):
        offenders = []
        for path in sorted(BENCH_DIR.rglob("*.py")):
            text = path.read_text(errors="replace")
            for token in ('"sudo"', "'sudo'", "setuid(", "setgid(", "cg-launch", "cg_launch"):
                if token in text:
                    offenders.append(f"{path.name}: {token}")
        self.assertEqual(offenders, [])

    @unittest.skipUnless(os.name == "posix", "requires a POSIX shell")
    def test_rejected_join_does_not_run_the_workload(self):
        core = load_core()
        with tempfile.TemporaryDirectory() as tmp:
            leaf = object.__new__(core.CgroupV2)
            leaf.path = Path(tmp)
            (leaf.path / "cgroup.procs").mkdir()
            with leaf.popen([sys.executable, "-c", "open('ran','w').close()"],
                            cwd=tmp, stderr=subprocess.DEVNULL) as proc:
                self.assertEqual(proc.wait(timeout=5), 125)
            self.assertFalse((leaf.path / "ran").exists())

    @unittest.skipUnless(os.name == "posix", "requires a POSIX shell")
    def test_join_preserves_pid_and_argv(self):
        core = load_core()
        with tempfile.TemporaryDirectory(prefix="bench test ") as tmp:
            leaf = object.__new__(core.CgroupV2)
            leaf.path = Path(tmp)
            procs = leaf.path / "cgroup.procs"
            procs.touch()
            with leaf.popen([sys.executable, "-c", "import os,sys; print(os.getpid(),sys.argv[1])", "a b"],
                            stdout=subprocess.PIPE, text=True) as proc:
                output, _ = proc.communicate(timeout=5)
                self.assertEqual(proc.returncode, 0)
                self.assertEqual(procs.read_text().strip(), str(proc.pid))
                self.assertEqual(output.strip(), f"{proc.pid} a b")


class OfflineReportTests(unittest.TestCase):
    def test_partial_results_preserve_measured_medians_without_recheck_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = dict(os.environ, BENCH_ROOT=tmp, HOME=tmp, TMPDIR=tmp)
            def render():
                for script in ("aggregate.py", "report.py"):
                    subprocess.run([sys.executable, "-B", str(BENCH_DIR / script)],
                                   check=True, env=env, capture_output=True, timeout=10)
                return (root / "rpi-entries-compare-v2.html").read_text()
            self.assertNotIn("0/0", render())
            for n, value in enumerate([88.5, 110.0, 99.5]):
                (root / "results" / f"c-main-r{n}-opencode-cli.json").write_text(json.dumps({
                    "entry": "opencode-cli", "success_verified": True, "stats": {"tool_calls": 0},
                    "memory": {"tree_rss_max_mib": value},
                }))
            html = render()
            self.assertIn("99.5 MiB", html)
            self.assertIn("3/3", html)
            summary = json.loads((root / "results/bench_entries_summary.json").read_text())
            self.assertEqual(summary["main"]["opencode-cli"]["tools_median"], 0)


@unittest.skipUnless(os.name == "posix", "Linux benchmark utilities")
class BenchRootTests(unittest.TestCase):
    def test_bench_root_honors_environment(self):
        with tempfile.TemporaryDirectory() as tmp:
            with mock.patch.dict(os.environ, {"BENCH_ROOT": tmp}):
                core = importlib.reload(load_core())
                self.assertEqual(core.BENCH_ROOT, Path(tmp).resolve())
                self.assertEqual(core.RPI_150, str(Path(tmp).resolve() / "bin/rpi-1.5.0"))
        core = importlib.reload(load_core())
        self.assertEqual(core.BENCH_ROOT, Path(os.environ.get("BENCH_ROOT", Path.home() / "rpi-perf-eval")).resolve())

    def test_fixture_and_driver_imports_without_a_provider(self):
        with tempfile.TemporaryDirectory() as tmp:
            env = dict(os.environ, BENCH_ROOT=tmp, HOME=tmp, TMPDIR=tmp)
            code = """
import harness, longctx, desktop_runner, desktop_conc, drivers.host, run
from unittest.mock import Mock
cg = Mock()
cg.read.return_value = {"memory.peak": 5 * 2**20}
assert harness.TreeSampler(cg, lambda: None).summary() == {"samples": 0, "cg_peak_mib": 5.0}
ctx = harness.prep_root('offline', mode='clean-offline', episodes=2)
assert ctx['root'].stat().st_mode & 0o077 == 0
assert len(ctx['projs']) == 2
assert not (ctx['adir'] / 'models.json').exists()
for proj in ctx['projs']:
    for name in ('shop/store.py', 'shop/cart.py', 'tests/test_shop_spec.py'):
        compile((proj / name).read_text(), name, 'exec')
"""
            subprocess.run([sys.executable, "-B", "-c", code], cwd=BENCH_DIR, env=env, check=True, timeout=15)
            subprocess.run([sys.executable, "-B", "drivers/host.py", "[]"], cwd=BENCH_DIR, env=env, check=True, timeout=15)

    def test_no_placeholder_left_in_tree(self):
        offenders = []
        for path in sorted(BENCH_DIR.rglob("*.py")):
            if "<BENCH_ROOT>" in path.read_text(errors="replace"):
                offenders.append(path.name)
        self.assertEqual(offenders, [])


class TopLevelImportTests(unittest.TestCase):
    def test_all_scripts_and_drivers_parse(self):
        for path in sorted(BENCH_DIR.rglob("*.py")):
            ast.parse(path.read_text())


if __name__ == "__main__":
    unittest.main()
