#!/usr/bin/env python3
"""Measure rpi local Host mode (`rpi --host <area> --mode rpc`) vs plain RPC.

Host mode: one long-lived `__rpi_local_host` daemon per area serves N RPC
sessions, so the client processes are thin adapters. We compare:
  plain  : N independent `rpi --mode rpc` processes (each owns a full runtime)
  host   : N `rpi --host <area> --mode rpc` clients sharing 1 host daemon
plus a sequential-reuse scenario (4 sessions one after another in one host)
to show the startup-amortisation gain.

All measurement stays in one cgroup v2 leaf per run; the host daemon inherits
the leaf from the client that spawned it.
"""
from __future__ import annotations

import json
import os
import pathlib
import subprocess
import sys
import threading
import time
import uuid

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from core import CgroupV2, RPI_150, clean_env, descendants, mib, read_proc
from harness import PROMPT, OUT, TreeSampler, prep_root, verify_shop, save
from drivers.rpi import RpcSession, summarize_events


def _host_pids(area_tag: str) -> list[int]:
    """Find host daemons whose cmdline mentions the area tag (isolated by unique agent dir)."""
    out = []
    for d in pathlib.Path("/proc").iterdir():
        if not d.name.isdigit():
            continue
        try:
            cmd = (d / "cmdline").read_bytes().replace(b"\0", b" ").decode(errors="replace")
        except Exception:
            continue
        if "__rpi_local_host" in cmd and area_tag in cmd:
            out.append(int(d.name))
    return out


class HostRpcSet:
    """N host-mode RPC clients sharing one daemon (area = unique per run)."""

    def __init__(self, label, rounds_dir, env, cg, area):
        self.label = label
        self.env = env
        self.cg = cg
        self.area = area
        self.clients: list[RpcSession] = []
        self.procs: list[pathlib.Path] = []

    def start_n(self, projs: list[pathlib.Path], n: int):
        for i in range(n):
            argv = [RPI_150, "--host", self.area, "--mode", "rpc"]
            s = RpcSession(argv, projs[i], self.env)
            s.start(self.cg)
            self.clients.append(s)
            self.procs.append(projs[i])

    def ready_all(self, timeout=60):
        """Wait for `ready` frame on every client (host RPC still emits ready)."""
        for s in self.clients:
            if not s.wait_ready(timeout=timeout):
                raise RuntimeError("host client did not become ready")


def run_plain(label: str, episodes: int, mode: str = "teleai-noext") -> dict:
    ctx = prep_root(label, mode=mode, episodes=episodes)
    env = clean_env(ctx["adir"])
    cg = CgroupV2(label)
    sessions: list[tuple[RpcSession, pathlib.Path]] = []
    results: list[dict | None] = [None] * episodes
    threads: list[threading.Thread] = []
    try:
        t_all = time.time()
        for i in range(episodes):
            argv = [RPI_150, "--mode", "rpc", "--no-extensions", "--provider", "teleai",
                    "--model", "Xing4.1-Preview", "--thinking", "low"]
            s = RpcSession(argv, ctx["projs"][i], env)
            s.start(cg)
            sessions.append((s, ctx["projs"][i]))
        sampler = TreeSampler(cg, lambda: [s.proc.pid for s, _ in sessions if s.proc])
        sampler.start()
        for s, _ in sessions:
            s.wait_ready()
        ready_ms = round((time.time() - t_all) * 1000, 1)

        def worker(i, s, proj):
            r = s.prompt_and_wait(PROMPT, timeout=420)
            ok, detail = verify_shop(proj)
            results[i] = {"wall_s": r["wall_s"], "ok": ok, "verify_detail": detail}

        for i, (s, proj) in enumerate(sessions):
            th = threading.Thread(target=worker, args=(i, s, proj), daemon=True)
            th.start()
            threads.append(th)
        for th in threads:
            th.join(timeout=450)
        wall = round(time.time() - t_all, 1)
        time.sleep(0.4)
        sampler.stop()
        time.sleep(0.2)
        out = {
            "entry": "rpi-rpc-plain", "label": label, "mode": mode, "episodes": episodes,
            "ready_ms": ready_ms, "wall_s": wall,
            "success_verified": all((r or {}).get("ok") for r in results),
            "per_session_wall_s": [(r or {}).get("wall_s") for r in results],
            "memory": sampler.summary(), "root_dir": str(ctx["root"]),
        }
    finally:
        for s, _ in sessions:
            s.close()
        time.sleep(0.3)
        cg.cleanup()
    save(label, out)
    m = out["memory"]
    print(f"[{label}] ok={out['success_verified']} wall={wall}s ready={ready_ms}ms "
          f"rss={m.get('tree_rss_max_mib')} cg={m.get('cg_peak_mib')}", flush=True)
    return out


def run_host(label: str, episodes: int, mode: str = "teleai-noext") -> dict:
    ctx = prep_root(label, mode=mode, episodes=episodes)
    env = clean_env(ctx["adir"])
    area = "b" + uuid.uuid4().hex[:8]
    cg = CgroupV2(label)
    sessions: list[tuple[RpcSession, pathlib.Path]] = []
    results: list[dict | None] = [None] * episodes
    threads: list[threading.Thread] = []
    try:
        t_all = time.time()
        for i in range(episodes):
            argv = [RPI_150, "--host", area, "--mode", "rpc"]
            s = RpcSession(argv, ctx["projs"][i], env)
            s.start(cg)
            sessions.append((s, ctx["projs"][i]))

        def roots():
            pids = [s.proc.pid for s, _ in sessions if s.proc]
            if pids:
                pids += [p for p in descendants(pids[0])] if False else []
            hp = _host_pids(area)
            return pids + hp

        sampler = TreeSampler(cg, roots)
        sampler.start()
        for s, _ in sessions:
            s.wait_ready()
        ready_ms = round((time.time() - t_all) * 1000, 1)

        def worker(i, s, proj):
            r = s.prompt_and_wait(PROMPT, timeout=420)
            ok, detail = verify_shop(proj)
            results[i] = {"wall_s": r["wall_s"], "ok": ok, "verify_detail": detail}

        for i, (s, proj) in enumerate(sessions):
            th = threading.Thread(target=worker, args=(i, s, proj), daemon=True)
            th.start()
            threads.append(th)
        for th in threads:
            th.join(timeout=450)
        wall = round(time.time() - t_all, 1)
        time.sleep(0.4)
        sampler.stop()
        time.sleep(0.2)
        out = {
            "entry": "rpi-rpc-host", "label": label, "mode": mode, "episodes": episodes,
            "area": area, "ready_ms": ready_ms, "wall_s": wall,
            "success_verified": all((r or {}).get("ok") for r in results),
            "per_session_wall_s": [(r or {}).get("wall_s") for r in results],
            "memory": sampler.summary(), "root_dir": str(ctx["root"]),
        }
    finally:
        for s, _ in sessions:
            s.close()
        for hp in _host_pids(area):
            try:
                os.kill(hp, 15)
            except Exception:
                pass
        time.sleep(0.4)
        cg.cleanup()
    save(label, out)
    m = out["memory"]
    print(f"[{label}] ok={out['success_verified']} wall={wall}s ready={ready_ms}ms "
          f"rss={m.get('tree_rss_max_mib')} cg={m.get('cg_peak_mib')}", flush=True)
    return out


def run_host_sequential(label: str, sessions_n: int = 4, mode: str = "teleai-noext") -> dict:
    """One host, N sessions one after another (measures steady-state per-session cost)."""
    ctx = prep_root(label, mode=mode, episodes=sessions_n)
    env = clean_env(ctx["adir"])
    area = "s" + uuid.uuid4().hex[:8]
    cg = CgroupV2(label)
    per = []
    try:
        t_all = time.time()
        # warm the host with the first session; measure each session sequentially
        sampler = TreeSampler(cg, lambda: _host_pids(area))
        sampler.start()
        for i in range(sessions_n):
            t0 = time.time()
            s = RpcSession([RPI_150, "--host", area, "--mode", "rpc"], ctx["projs"][i], env)
            s.start(cg)
            s.wait_ready()
            ready = round((time.time() - t0) * 1000, 1)
            t1 = time.time()
            r = s.prompt_and_wait(PROMPT, timeout=420)
            ok, detail = verify_shop(ctx["projs"][i])
            per.append({"i": i, "ready_ms": ready, "wall_s": round(time.time() - t1, 1),
                        "ok": ok})
            s.close()
        wall = round(time.time() - t_all, 1)
        time.sleep(0.3)
        sampler.stop()
        time.sleep(0.2)
        out = {
            "entry": "rpi-rpc-host-seq", "label": label, "mode": mode, "episodes": sessions_n,
            "area": area, "wall_s": wall,
            "success_verified": all(p["ok"] for p in per),
            "per_session": per,
            "memory": sampler.summary(), "root_dir": str(ctx["root"]),
        }
    finally:
        for hp in _host_pids(area):
            try:
                os.kill(hp, 15)
            except Exception:
                pass
        time.sleep(0.4)
        cg.cleanup()
    save(label, out)
    m = out["memory"]
    print(f"[{label}] ok={out['success_verified']} wall={wall}s rss={m.get('tree_rss_max_mib')} "
          f"cg={m.get('cg_peak_mib')} per={per}", flush=True)
    return out


if __name__ == "__main__":
    spec = json.loads(sys.argv[1]) if len(sys.argv) > 1 else [
        {"kind": "host", "episodes": 1, "rounds": 3},
    ]
    for item in spec:
        kind = item["kind"]
        for r in range(1, int(item.get("rounds", 1)) + 1):
            base = item.get("label") or f"host-{kind}-e{item.get('episodes', 1)}"
            label = base.replace("X", str(r)) if "X" in base else f"{base}-r{r}"
            if kind == "host":
                run_host(label, item.get("episodes", 1))
            elif kind == "plain":
                run_plain(label, item.get("episodes", 1))
            elif kind == "host-seq":
                run_host_sequential(label, item.get("sessions", 4))
