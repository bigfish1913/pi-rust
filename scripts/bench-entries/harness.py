#!/usr/bin/env python3
"""Part C shared harness: cgroup v2 + 200ms process-tree sampling, fixture + verification.

Every entry in the new evaluation is driven through the SAME primitives:
  - an isolated fixture project (shop_tdd by default)
  - an isolated agent/config dir
  - a dedicated cgroup v2 leaf (kernel-exact memory.peak)
  - a 200ms sampler over the entry's process tree (RSS / RssAnon / HWM / threads / FDs)
  - independent pytest verification of the fixture after the run

Measured values are stored as raw (bytes) + MiB so later aggregations (median over
repeated rounds) can be computed without loss.
"""
from __future__ import annotations

import json
import os
import pathlib
import shutil
import subprocess
import sys
import threading
import time
import uuid

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from core import (  # noqa: E402
    CgroupV2,
    NODE22,
    PI_1110_CLI,
    RPI_150,
    RPI_WORK,
    WORKRPI_DESKTOP,
    clean_env,
    descendants,
    make_agent_dir,
    mib,
    read_proc,
)

BASE = pathlib.Path("/home/ubuntu/rpi-perf-eval")
OUT = BASE / "results"
OUT.mkdir(parents=True, exist_ok=True)

# short path is required for unix socket length limits (WorkrPi desktop/Rune)
WORK = pathlib.Path("/tmp/rpi-c")
WORK.mkdir(parents=True, exist_ok=True)

PYBIN = str(BASE / "pyenv/bin/python")
OPCODE_BIN = str(BASE / "opencode/node_modules/.bin/opencode")
RUNE_BIN = str(BASE / "downloads/rune-extract/squashfs-root/usr/bin/opencode-rune")
RUNE_CLI = str(BASE / "downloads/rune-extract/squashfs-root/usr/share/opencode-rune/opencode-cli")

PROMPT = (
    "We have a small Python package `shop` in the current directory (store.py, cart.py) with known bugs. "
    "Read the files and run the test suite using `<BENCH_ROOT>/pyenv/bin/python -m pytest -q` "
    "(ignore any missing dependencies, our tests only use shop package). "
    "Fix ALL bugs in shop/store.py and shop/cart.py so every test in tests/test_shop_spec.py passes. "
    "Do NOT modify tests/test_shop_spec.py. Iterate until tests pass, then reply with a short summary."
)


def build_shop_fixture(proj: pathlib.Path):
    """shop_tdd fixture (identical to Part B)."""
    from part_b1_real_tasks import build_stock_fixture
    proj.mkdir(parents=True, exist_ok=True)
    build_stock_fixture(proj)


def verify_shop(proj: pathlib.Path) -> tuple[bool, list[str]]:
    vr = subprocess.run(
        [PYBIN, "-m", "pytest", "-q", "tests/test_shop_spec.py"],
        cwd=str(proj),
        env={**os.environ, "PYTHONPATH": str(proj)},
        capture_output=True,
        text=True,
        timeout=40,
    )
    return vr.returncode == 0, (vr.stdout + vr.stderr).strip().splitlines()[-3:]


def prep_root(label: str, mode: str = "teleai-noext", episodes: int = 1) -> dict:
    """Create isolated root dirs; `episodes` > 1 prepares N project copies for concurrency."""
    root = WORK / f"{label}-{uuid.uuid4().hex[:6]}"
    root.mkdir(parents=True, exist_ok=True)
    projs = []
    for i in range(episodes):
        p = root / (f"proj{i}" if episodes > 1 else "proj")
        build_shop_fixture(p)
        projs.append(p)
    adir = root / "agent"
    make_agent_dir(adir, mode=mode, thinking="low")
    return {"root": root, "proj": projs[0], "projs": projs, "adir": adir, "mode": mode}


class TreeSampler:
    """200ms process-tree sampler rooted at a PID, with cgroup v2 readings.

    Handles a dead/vanished root gracefully (entry exited). `root_pid_getter`
    returns the root PID (or None). For multi-process entries (e.g. Run+service
    on the same cgroup), set `pid_getter` to return a list of root PIDs.
    """

    def __init__(self, cg: CgroupV2, pid_getter, interval: float = 0.2):
        self.cg = cg
        self.pid_getter = pid_getter
        self.interval = interval
        self.samples: list[dict] = []
        self._stop = False
        self._th: threading.Thread | None = None

    def start(self):
        self._th = threading.Thread(target=self._run, daemon=True)
        self._th.start()

    def stop(self):
        self._stop = True

    def _run(self):
        while not self._stop:
            try:
                roots = self.pid_getter()
                if isinstance(roots, int):
                    roots = [roots]
                roots = [r for r in (roots or []) if r]
                seen: set[int] = set()
                procs = []
                for rpid in roots:
                    for p in [rpid] + descendants(rpid):
                        if p in seen:
                            continue
                        seen.add(p)
                        rp = read_proc(p)
                        if rp:
                            procs.append(rp)
                st = self.cg.read() or {}
                if procs:
                    self.samples.append({
                        "t": time.time(),
                        "n_procs": len(procs),
                        "tree_rss": sum(p["rss"] for p in procs),
                        "tree_anon": sum(p["anon"] for p in procs),
                        "tree_file": sum(p["file"] for p in procs),
                        "tree_pss": sum(p.get("pss") or 0 for p in procs),
                        "max_single_proc_rss": max(p["rss"] for p in procs),
                        "max_single_proc_hwm": max(p.get("hwm", 0) for p in procs),
                        "max_threads": sum(p.get("threads", 0) for p in procs),
                        "max_fds": sum(p.get("fds", 0) for p in procs),
                        "cg_peak": st.get("memory.peak"),
                        "cg_current": st.get("memory.current"),
                        "cg_anon": st.get("memory.stat.anon"),
                        "cg_file": st.get("memory.stat.file"),
                        "cg_cpu_usec": st.get("cpu.usage_usec"),
                        "pids": sorted(seen),
                    })
            except Exception:
                pass
            time.sleep(self.interval)

    def summary(self) -> dict:
        ss = self.samples
        if not ss:
            return {"samples": 0}
        cpu0 = ss[0].get("cg_cpu_usec") or 0
        cpu1 = ss[-1].get("cg_cpu_usec") or 0

        def peak(key):
            return max(ss, key=lambda s: s.get(key) or 0)

        rss_peak = peak("tree_rss")
        anon_peak = peak("tree_anon")
        cg_peak = peak("cg_peak")
        rss_max = rss_peak["tree_rss"]
        anon_max = anon_peak["tree_anon"]
        return {
            "samples": len(ss),
            "interval_s": self.interval,
            "n_procs_first": ss[0]["n_procs"],
            "n_procs_max": max(s["n_procs"] for s in ss),
            "tree_rss_initial": ss[0]["tree_rss"],
            "tree_rss_max": rss_max,
            "tree_rss_final": ss[-1]["tree_rss"],
            "tree_rss_initial_mib": round(mib(ss[0]["tree_rss"]), 2),
            "tree_rss_max_mib": round(mib(rss_max), 2),
            "tree_rss_final_mib": round(mib(ss[-1]["tree_rss"]), 2),
            "tree_anon_initial_mib": round(mib(ss[0]["tree_anon"]), 2),
            "tree_anon_max_mib": round(mib(anon_max), 2),
            "tree_anon_final_mib": round(mib(ss[-1]["tree_anon"]), 2),
            "tree_file_max_mib": round(mib(max(s["tree_file"] for s in ss)), 2),
            "tree_pss_max_mib": round(mib(max(s["tree_pss"] for s in ss)), 2),
            "max_single_proc_rss_mib": round(mib(max(s["max_single_proc_rss"] for s in ss)), 2),
            "max_single_proc_hwm_mib": round(mib(max(s["max_single_proc_hwm"] for s in ss)), 2),
            "max_threads": max(s["max_threads"] for s in ss),
            "max_fds": max(s["max_fds"] for s in ss),
            "cg_peak_mib": round(mib(cg_peak.get("cg_peak") or 0), 2),
            "cg_current_final_mib": round(mib(ss[-1].get("cg_current") or 0), 2),
            "cg_anon_final_mib": round(mib(ss[-1].get("cg_anon") or 0), 2),
            "cg_anon_max_mib": round(mib(max((s.get("cg_anon") or 0) for s in ss)), 2),
            "cg_file_max_mib": round(mib(max((s.get("cg_file") or 0) for s in ss)), 2),
            "cg_cpu_usage_s": round(max(0.0, (cpu1 - cpu0)) / 1e6, 3) if cpu1 else 0.0,
        }


def save(label: str, obj: dict):
    path = OUT / f"c-{label}.json"
    path.write_text(json.dumps(obj, ensure_ascii=False, indent=2))
    return path


def load(label: str) -> dict | None:
    path = OUT / f"c-{label}.json"
    if path.exists():
        return json.loads(path.read_text())
    return None


def summarize_events(events: list[dict]) -> dict:
    """Tool call count from rpi RPC event stream (tool_started / tool_execution_start)."""
    tools: dict[str, int] = {}
    turns = 0
    for e in events:
        t = e.get("type")
        if t in ("tool_started", "tool_execution_start"):
            name = e.get("toolName") or e.get("name") or "?"
            tools[name] = tools.get(name, 0) + 1
        elif t == "message_end":
            m = e.get("message") or {}
            if m.get("role") == "assistant":
                turns += 1
    return {"tool_calls": sum(tools.values()), "tool_breakdown": tools, "assistant_turns": turns}


if __name__ == "__main__":
    # quick self-test
    d = prep_root("selftest")
    ok, detail = verify_shop(d["proj"])
    print("fixture verify (expected False before fix):", ok, detail)
    shutil.rmtree(d["root"], ignore_errors=True)
