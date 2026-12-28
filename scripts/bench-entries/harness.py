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

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from core import (  # noqa: E402
    BENCH_ROOT,
    work_dir,
    redact,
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

BASE = BENCH_ROOT
OUT = BASE / "results"
OUT.mkdir(parents=True, exist_ok=True)

PYBIN = str(BASE / "pyenv/bin/python")
OPCODE_BIN = str(BASE / "opencode/node_modules/.bin/opencode")
RUNE_BIN = str(BASE / "downloads/rune-extract/squashfs-root/usr/bin/opencode-rune")
RUNE_CLI = str(BASE / "downloads/rune-extract/squashfs-root/usr/share/opencode-rune/opencode-cli")

PROMPT = (
    "We have a small Python package `shop` in the current directory (store.py, cart.py) with known bugs. "
    f"Read the files and run the test suite using `{BASE}/pyenv/bin/python -m pytest -q` "
    "(ignore any missing dependencies, our tests only use shop package). "
    "Fix ALL bugs in shop/store.py and shop/cart.py so every test in tests/test_shop_spec.py passes. "
    "Do NOT modify tests/test_shop_spec.py. Iterate until tests pass, then reply with a short summary."
)


def build_stock_fixture(d: pathlib.Path, with_bugs: bool = True):
    """Create a small multi-module Python project for bug-fix / TDD tasks."""
    (d / "shop").mkdir(parents=True, exist_ok=True)
    (d / "shop/__init__.py").write_text("from .store import Store\nfrom .cart import Cart\n")
    (d / "shop/store.py").write_text('''import json
from pathlib import Path

class Store:
    def __init__(self, path):
        self.path = Path(path)
        self.items = {}
        if self.path.exists():
            self.items = json.loads(self.path.read_text())

    def add_item(self, sku, name, price, stock=0):
        if sku in self.items:
            raise ValueError(f"duplicate sku: {sku}")
        self.items[sku] = {"name": name, "price": price, "stock": stock}
        self._save()

    def _save(self):
        self.path.write_text(json.dumps(self.items, indent=2, sort_keys=True))

    def discount(self, percent):
        """Apply percentage discount in-place to all item prices. BUG: negative discount increases."""
        for item in self.items.values():
            item["price"] = round(item["price"] * (1 - percent / 100), 2)
        self._save()

    def total_value(self):
        return sum(i["price"] * i["stock"] for i in self.items.values())
''')
    (d / "shop/cart.py").write_text('''from .store import Store

class Cart:
    def __init__(self, store: Store):
        self.store = store
        self.lines = {}

    def add(self, sku, qty=1):
        # BUG: does not validate stock or qty > 0
        self.lines[sku] = self.lines.get(sku, 0) + qty

    def remove(self, sku, qty=1):
        self.lines[sku] = self.lines.get(sku, 0) - qty
        if self.lines[sku] <= 0:
            self.lines.pop(sku, None)

    def subtotal(self):
        return round(sum(self.store.items[sku]["price"] * qty for sku, qty in self.lines.items()), 2)

    def checkout(self):
        """BUG: reduces stock AFTER saving nothing or in wrong order and double-charges on retries. Fix atomicity: validate all lines first; if any line fails (missing sku, insufficient stock, qty<=0), leave store and cart unchanged and raise ValueError. Otherwise persist stock decrement to disk via store._save() and clear cart. Return total price."""
        total = self.subtotal()
        for sku, qty in self.lines.items():
            item = self.store.items[sku]
            item["stock"] -= qty
        self.store._save()
        self.lines.clear()
        return total
''')
    (d / "tests").mkdir(exist_ok=True)
    (d / "tests/test_shop_spec.py").write_text('''import json, pytest
from shop.store import Store
from shop.cart import Cart

def test_discount_rejects_negative(tmp_path):
    s = Store(tmp_path / "s.json")
    s.add_item("A", "Apple", 10.0, 5)
    with pytest.raises(ValueError):
        s.discount(-10)
    assert s.items["A"]["price"] == 10.0

def test_discount_range(tmp_path):
    s = Store(tmp_path / "s.json")
    s.add_item("A", "Apple", 100.0, 2)
    s.discount(25)
    assert s.items["A"]["price"] == 75.0
    with pytest.raises(ValueError):
        s.discount(150)

def test_cart_rejects_overstock_and_nonpositive(tmp_path):
    s = Store(tmp_path / "s.json")
    s.add_item("A", "Apple", 3.5, 2)
    c = Cart(s)
    with pytest.raises(ValueError):
        c.add("A", 5)
    with pytest.raises(ValueError):
        c.add("A", 0)
    with pytest.raises(ValueError):
        c.add("MISSING", 1)
    c.add("A", 2)
    assert c.subtotal() == 7.0

def test_checkout_atomic_failure(tmp_path):
    s = Store(tmp_path / "s.json")
    s.add_item("A", "Apple", 5.0, 2)
    s.add_item("B", "Banana", 2.0, 5)
    c = Cart(s)
    c.lines["A"] = 1
    c.lines["B"] = 10  # too many!
    with pytest.raises(ValueError):
        c.checkout()
    # Store on disk must still have 2 A and 5 B, and cart must be unchanged
    s2 = Store(tmp_path / "s.json")
    assert s2.items["A"]["stock"] == 2
    assert s2.items["B"]["stock"] == 5
    assert c.lines == {"A": 1, "B": 10}

def test_checkout_success_and_persistence(tmp_path):
    s = Store(tmp_path / "s.json")
    s.add_item("A", "Apple", 5.0, 3)
    c = Cart(s)
    c.add("A", 2)
    total = c.checkout()
    assert total == 10.0
    assert c.lines == {}
    assert Store(tmp_path / "s.json").items["A"]["stock"] == 1
''')


def build_shop_fixture(proj: pathlib.Path):
    """shop_tdd fixture (identical to Part B)."""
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
    root = work_dir()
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
        ss = self.samples.copy()
        # The kernel retains memory.peak after exit. A short process can
        # finish between samples or before /proc is observed even once.
        peak_bytes = self.cg.read().get("memory.peak")
        peak_mib = round(mib(peak_bytes), 2) if peak_bytes is not None else None
        if not ss:
            return {"samples": 0, "cg_peak_mib": peak_mib}
        cpu0 = ss[0].get("cg_cpu_usec") or 0
        cpu1 = ss[-1].get("cg_cpu_usec") or 0

        def peak(key):
            return max(ss, key=lambda s: s.get(key) or 0)

        rss_peak = peak("tree_rss")
        anon_peak = peak("tree_anon")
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
            "cg_peak_mib": peak_mib,
            "cg_current_final_mib": round(mib(ss[-1].get("cg_current") or 0), 2),
            "cg_anon_final_mib": round(mib(ss[-1].get("cg_anon") or 0), 2),
            "cg_anon_max_mib": round(mib(max((s.get("cg_anon") or 0) for s in ss)), 2),
            "cg_file_max_mib": round(mib(max((s.get("cg_file") or 0) for s in ss)), 2),
            "cg_cpu_usage_s": round(max(0.0, (cpu1 - cpu0)) / 1e6, 3) if cpu1 else 0.0,
        }


def save(label: str, obj: dict):
    path = OUT / f"c-{label}.json"
    path.write_text(json.dumps(redact(obj), ensure_ascii=False, indent=2))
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
