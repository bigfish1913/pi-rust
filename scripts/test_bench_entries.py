#!/usr/bin/env python3
"""Offline regressions for the entry memory/concurrency benchmark harness.

python3 -B -m unittest discover -s scripts -p test_bench_entries.py -v
"""
import ast
import importlib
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

    def test_popen_uses_shell_recording_without_privilege_switch(self):
        # The wrapper writes $$ to cgroup.procs and execs the target; no uid/gid args.
        text = (BENCH_DIR / "core.py").read_text()
        self.assertIn('echo $$ > "$1"; shift; exec "$@"', text)
        self.assertNotIn('"sudo"', text)


class BenchRootTests(unittest.TestCase):
    def test_bench_root_honors_environment(self):
        with mock.patch.dict(os.environ, {"BENCH_ROOT": "/tmp/custom-bench-root"}):
            core = importlib.reload(load_core())
            self.assertEqual(str(core.BENCH_ROOT), "/tmp/custom-bench-root")
            self.assertEqual(core.RPI_150, "/tmp/custom-bench-root/bin/rpi-1.5.0")
        core = importlib.reload(load_core())
        self.assertEqual(str(core.BENCH_ROOT), str(Path.home() / "rpi-perf-eval"))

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
