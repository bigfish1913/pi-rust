#!/usr/bin/env python3
"""Desktop-entry concurrency: WorkRPi desktop (GUI + local-service + host) and
OpenCode (Rune) desktop.

WorkRPi desktop:
  Start the GUI exactly as in the main matrix. The GUI starts
  `WorkRPi --rpi-work-local-service`, which spawns `host-supervisor` -> 
  `rpi __rpi_local_host workrpi-<hash>` and writes `host.json` with that area.
  We then attach N `rpi --host <area> --mode rpc` clients (same RPI_CODING_AGENT_DIR)
  to drive N concurrent sessions *through the desktop's own host* while the GUI
  stays up. Everything (GUI + local-service + host + N clients) is in one cgroup.

OpenCode (Rune) desktop:
  Rune is a single-window app; concurrency is tested by opening N sessions in
  its bundled v2 service (`/api/session` x N) and prompting them concurrently.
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
from core import BENCH_ROOT, CgroupV2, RPI_150, descendants, mib, read_proc
from harness import PROMPT, OUT, TreeSampler, build_shop_fixture, verify_shop, save
from drivers.rpi import RpcSession


class ProcTimeline:
    """200ms sample with per-PID cmdline / rss / anon."""

    def __init__(self, cg, roots_fn, interval=0.2):
        self.cg = cg
        self.roots_fn = roots_fn
        self.interval = interval
        self.samples = []
        self._stop = False

    def start(self):
        threading.Thread(target=self._run, daemon=True).start()

    def stop(self):
        self._stop = True

    def _run(self):
        while not self._stop:
            try:
                roots = self.roots_fn()
                if isinstance(roots, int):
                    roots = [roots]
                pids = []
                for r in roots or []:
                    if r:
                        pids += [r] + descendants(r)
                pids = sorted(set(pids))
                procs = []
                for p in pids:
                    rp = read_proc(p)
                    if rp:
                        try:
                            cmd = pathlib.Path(f"/proc/{p}/cmdline").read_bytes().replace(b"\0", b" ").decode(errors="replace").strip()
                        except Exception:
                            cmd = ""
                        procs.append({"pid": p, "rss": rp["rss"], "anon": rp["anon"],
                                      "file": rp["file"], "cmd": cmd[:220]})
                st = self.cg.read() or {}
                self.samples.append({
                    "t": round(time.time(), 3),
                    "procs": procs,
                    "cg_peak": st.get("memory.peak"),
                    "cg_current": st.get("memory.current"),
                })
            except Exception:
                pass
            time.sleep(self.interval)

    def write(self, path: pathlib.Path):
        # compact: keep only peak sample + every 2s + first/last
        ss = self.samples
        if not ss:
            path.write_text("{}")
            return
        pk = max(ss, key=lambda s: sum(p["rss"] for p in s["procs"]))
        idx = {0, len(ss) - 1, ss.index(pk)}
        for i in range(0, len(ss), 10):
            idx.add(i)
        slim = []
        for i in sorted(idx):
            s = ss[i]
            slim.append({
                "t": round(s["t"] - ss[0]["t"], 2),
                "rss_mib": round(mib(sum(p["rss"] for p in s["procs"])), 2),
                "anon_mib": round(mib(sum(p["anon"] for p in s["procs"])), 2),
                "cg_peak_mib": round(mib(s["cg_peak"] or 0), 2),
                "cg_current_mib": round(mib(s["cg_current"] or 0), 2),
                "procs": [
                    {"pid": p["pid"], "rss_mib": round(mib(p["rss"]), 2),
                     "anon_mib": round(mib(p["anon"]), 2), "cmd": p["cmd"]}
                    for p in sorted(s["procs"], key=lambda x: -x["rss"])[:8]
                ],
            })
        path.write_text(json.dumps({
            "samples": len(ss), "duration_s": round(ss[-1]["t"] - ss[0]["t"], 2),
            "peak_rss_mib": round(mib(sum(p["rss"] for p in pk["procs"])), 2),
            "peak_anon_mib": round(mib(sum(p["anon"] for p in pk["procs"])), 2),
            "cg_peak_mib": round(mib(max((s["cg_peak"] or 0) for s in ss)), 2),
            "timeline": slim,
        }, ensure_ascii=False, indent=1))



def _wait_for(cond, timeout=40, step=0.4):
    end = time.time() + timeout
    while time.time() < end:
        try:
            v = cond()
            if v:
                return v
        except Exception:
            pass
        time.sleep(step)
    return None


class DesktopConcurrent:
    """WorkRPi desktop GUI + its local-service host + N host-RPC clients."""

    def __init__(self, label: str, episodes: int, mode: str = "teleai-noext"):
        self.label = label
        self.episodes = episodes
        self.mode = mode
        self.root = None
        self.cg = None
        self.gui = None
        self.xvfb = None
        self.display = None
        self.clients: list[tuple[RpcSession, pathlib.Path]] = []
        self.sampler = None
        self.area = None

    def _start_xvfb(self):
        for d in range(90, 120):
            if not pathlib.Path(f"/tmp/.X{d}-lock").exists():
                self.display = f":{d}"
                break
        self.xvfb = subprocess.Popen(["Xvfb", self.display, "-screen", "0", "1440x900x24",
                                      "-nolisten", "tcp"],
                                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(1.0)

    def run(self) -> dict:
        from desktop_runner import DesktopRun
        # Reuse DesktopRun._prepare only for home/project/host.json registration;
        # we launch the GUI ourselves inside our own cgroup.
        prep = DesktopRun(f"desk-conc-{self.label}", prompt=None, mode=self.mode,
                          task_kind="shop_tdd")
        # give N projects (one per episode)
        short = "c" + uuid.uuid4().hex[:8]
        root = pathlib.Path("/tmp/wrpi-b3") / short
        self.root = root
        prep.root = root
        prep._prepare()
        # extra project copies for episodes 2..N (first one already built by _prepare)
        projs = [root / "proj"]
        for i in range(1, self.episodes):
            p = root / f"proj{i}"
            build_shop_fixture(p)
            projs.append(p)
        self._start_xvfb()
        env = {
            "DISPLAY": self.display, "HOME": str(root / "home"),
            "XDG_CACHE_HOME": str(root / "xdg"), "XDG_CONFIG_HOME": str(root / "xdg"),
            "XDG_DATA_HOME": str(root / "xdg"),
            "PATH": f"{pathlib.Path.home()}/.cargo/bin:{pathlib.Path.home()}/.local/bin:/usr/bin:/bin",
            "RPI_CODING_AGENT_DIR": str(root / "home/.rpi/agent"),
            "VK_ICD_FILENAMES": "/usr/share/vulkan/icd.d/lvp_icd.json",
            "LIBGL_ALWAYS_SOFTWARE": "1",
            "RPI_WORK_RPI_BIN": RPI_150, "NO_PROXY": "127.0.0.1,localhost",
            "LANG": "C.UTF-8",
        }
        cg = CgroupV2(f"dconc-{self.label}")
        self.cg = cg
        results: list[dict | None] = [None] * self.episodes
        try:
            t_all = time.time()
            gui_bin = str(BENCH_ROOT / "workrpi-desktop-0.1.79/WorkrPi")
            self.gui = cg.popen([gui_bin], cwd=str(projs[0]), env=env,
                                stdin=subprocess.DEVNULL,
                                stdout=open(root / "gui.out.log", "w"),
                                stderr=open(root / "gui.err.log", "w"))
            def roots():
                out = [self.gui.pid] if self.gui else []
                out += [s.proc.pid for s, _ in self.clients if s.proc]
                return out
            self.sampler = TreeSampler(cg, roots)
            self.sampler.start()

            # wait for host.json (desktop local-service started its host)
            def got_area():
                f = root / "home/.rpi/agent/host.json"
                if f.exists():
                    d = json.loads(f.read_text())
                    areas = list((d.get("areas") or {}).keys())
                    if areas:
                        return areas[0]
                return None
            self.area = _wait_for(got_area, timeout=45, step=0.5)
            if not self.area:
                raise RuntimeError("desktop host.json area not found")
            boot_ms = round((time.time() - t_all) * 1000, 1)

            # attach N host-RPC clients (same RPI_CODING_AGENT_DIR => same host)
            for i in range(self.episodes):
                s = RpcSession([RPI_150, "--host", self.area, "--mode", "rpc"], projs[i], env)
                s.start(cg)
                self.clients.append((s, projs[i]))
            for s, _ in self.clients:
                if not s.wait_ready(timeout=60):
                    raise RuntimeError("host rpc client not ready")
            ready_ms = round((time.time() - t_all) * 1000, 1)

            def worker(i, s, proj):
                r = s.prompt_and_wait(PROMPT, timeout=420)
                ok, detail = verify_shop(proj)
                results[i] = {"wall_s": r["wall_s"], "ok": ok, "verify_detail": detail}

            threads = []
            for i, (s, proj) in enumerate(self.clients):
                th = threading.Thread(target=worker, args=(i, s, proj), daemon=True)
                th.start()
                threads.append(th)
            for th in threads:
                th.join(timeout=450)
            wall = round(time.time() - t_all, 1)
            time.sleep(0.5)
            self.sampler.stop()
            time.sleep(0.3)
            mem = self.sampler.summary()
            out = {
                "entry": "workrpi-desktop", "label": self.label, "mode": self.mode,
                "episodes": self.episodes, "binary": gui_bin,
                "boot_ms": boot_ms, "ready_ms": ready_ms, "wall_s": wall,
                "per_session_wall_s": [(r or {}).get("wall_s") for r in results],
                "success_verified": all((r or {}).get("ok") for r in results),
                "per_session_ok": [(r or {}).get("ok") for r in results],
                "area": self.area, "memory": mem, "root_dir": str(root),
            }
        finally:
            for s, _ in self.clients:
                s.close()
            try:
                if self.gui and self.gui.poll() is None:
                    self.gui.terminate()
                    try:
                        self.gui.wait(timeout=8)
                    except Exception:
                        self.gui.kill()
            except Exception:
                pass
            time.sleep(0.5)
            try:
                cg.cleanup()
            except Exception:
                pass
            if self.xvfb:
                try:
                    self.xvfb.terminate()
                    self.xvfb.wait(timeout=5)
                except Exception:
                    self.xvfb.kill()
        save(self.label, out)
        m = out["memory"]
        print(f"[{self.label}] ok={out['success_verified']} wall={out['wall_s']}s "
              f"rss={m.get('tree_rss_max_mib')} anon={m.get('tree_anon_max_mib')} "
              f"cg={m.get('cg_peak_mib')} nprocs={m.get('n_procs_max')}", flush=True)
        return out


class RuneConcurrent:
    """OpenCode (Rune) desktop: N sessions in the one bundled v2 service."""

    def __init__(self, label: str, episodes: int):
        self.label = label
        self.episodes = episodes
        self.r = None

    def run(self) -> dict:
        from drivers.others import RuneDesktop
        r = RuneDesktop(f"rune-conc-{self.label}", mode="teleai-noext")
        self.r = r
        results = [None] * self.episodes
        try:
            r.start()
            # separate project copy per session
            from harness import build_shop_fixture
            projs = [r.proj]
            for i in range(1, self.episodes):
                p = r.root / f"proj{i}"
                build_shop_fixture(p)
                projs.append(p)
            # sandbox: each session gets its own directory location
            # wait for models as in run_task
            models = None
            end = time.time() + 30
            sid_list = []
            t0 = time.time()
            for i in range(self.episodes):
                s = r._req("POST", "/api/session", {
                    "title": f"shop_tdd-{i}",
                    "model": {"id": "Xing4.1-Preview", "providerID": "teleai", "variant": "low"},
                    "location": {"directory": str(projs[i])},
                })
                sid_list.append(s["data"]["id"])
            # send all prompts at once
            for sid in sid_list:
                r._req("POST", f"/api/session/{sid}/prompt", {"text": PROMPT, "resume": True})
            # poll all sessions for terminal outcome
            done = {}
            end = time.time() + 420
            while time.time() < end and len(done) < self.episodes:
                for i, sid in enumerate(sid_list):
                    if sid in done:
                        continue
                    d = r._req("GET", f"/api/session/{sid}")
                    if d.get("data", {}).get("outcome") in ("succeeded", "failed", "cancelled"):
                        done[sid] = d["data"].get("outcome")
                time.sleep(1.0)
            wall = round(time.time() - t0, 1)
            time.sleep(0.4)
            r.sampler.stop()
            time.sleep(0.3)

            for i, sid in enumerate(sid_list):
                ok, detail = verify_shop(projs[i])
                results[i] = {"ok": ok, "outcome": done.get(sid), "verify_detail": detail}
            out = {
                "entry": "opencode-rune", "label": self.label, "mode": "teleai-noext",
                "episodes": self.episodes, "binary": r.__class__.__module__,
                "ready_ms": r.ready_ms, "wall_s": wall,
                "success_verified": all((x or {}).get("ok") for x in results),
                "per_session_ok": [(x or {}).get("ok") for x in results],
                "memory": r.sampler.summary(), "root_dir": str(r.root),
            }
        finally:
            r.stop()
        save(self.label, out)
        m = out["memory"]
        print(f"[{self.label}] ok={out['success_verified']} wall={out['wall_s']}s "
              f"rss={m.get('tree_rss_max_mib')} cg={m.get('cg_peak_mib')} "
              f"nprocs={m.get('n_procs_max')}", flush=True)
        return out


# ---------------- Rune strict-env concurrency (consistent with recheck) ----------------

def rune_strict_concurrent(label: str, episodes: int) -> dict:
    from drivers.others import RuneDesktop
    from harness import prep_root
    from core import load_teleai_provider, CgroupV2, mib

    MINIMAL = {
        "PATH": f"{BENCH_ROOT}/node22/bin:/usr/local/bin:/usr/bin:/bin",
        "LANG": "C.UTF-8", "NO_PROXY": "127.0.0.1,localhost", "no_proxy": "127.0.0.1,localhost",
    }
    tag = "rconc" + uuid.uuid4().hex[:6]
    r = RuneDesktop(f"rconc-{label}")
    ctx = prep_root(r.label, mode="teleai-noext", episodes=episodes)
    root = ctx["root"]
    r.root = root
    r.proj = ctx["proj"]
    projs = [ctx["proj"]] + [ctx["projs"][i] if i < len(ctx["projs"]) else None for i in range(1, episodes)]
    # prep_root(episodes=N) already builds N project copies under root
    projs = [ctx["projs"][i] if i < len(ctx["projs"]) else ctx["proj"] for i in range(episodes)]
    for sub in ("home", "cfg/opencode", "data", "state", "cache"):
        (root / sub).mkdir(parents=True, exist_ok=True)
    p = load_teleai_provider()
    cfg = {
        "$schema": "https://opencode.ai/config.json",
        "providers": {"teleai": {
            "name": "TeleAI", "env": ["TELEAI_API_KEY"],
            "package": "@opencode/ai/providers/anthropic",
            "settings": {"baseURL": p["baseUrl"].rstrip("/") + "/v1"},
            "models": {"Xing4.1-Preview": {"name": "Xing4.1-Preview"}}}},
    }
    (root / "cfg/opencode/opencode.json").write_text(json.dumps(cfg, indent=2))
    r._alloc_display()
    r.xvfb = subprocess.Popen(["Xvfb", r.display, "-screen", "0", "1440x900x24", "-nolisten", "tcp"],
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(1.0)
    env = dict(MINIMAL)
    env.update({"HOME": str(root / "home"), "XDG_CONFIG_HOME": str(root / "cfg"),
                "XDG_DATA_HOME": str(root / "data"), "XDG_CACHE_HOME": str(root / "cache"),
                "XDG_STATE_HOME": str(root / "state"),
                "OPENCODE_DISABLE_AUTOUPDATE": "true", "OPENCODE_DISABLE_MODELS_FETCH": "1",
                "DISPLAY": r.display, "TELEAI_API_KEY": p["apiKey"],
                "VK_ICD_FILENAMES": "/usr/share/vulkan/icd.d/lvp_icd.json",
                "LIBGL_ALWAYS_SOFTWARE": "1"})
    r.cg = CgroupV2(r.label)
    t0 = time.time()
    r.proc = r.cg.popen([__import__("harness").RUNE_BIN], cwd=str(root / "home"), env=env,
                        stdin=subprocess.DEVNULL,
                        stdout=open(root / "rune.out.log", "w"),
                        stderr=open(root / "rune.err.log", "w"))
    r.ready_ms = round((time.time() - t0) * 1000, 1)
    tl = ProcTimeline(r.cg, lambda: r.proc.pid)
    tl.start()
    end = time.time() + 40
    while time.time() < end:
        sf = root / "state/opencode/service.json"
        if sf.exists():
            try:
                info = json.loads(sf.read_text())
                if info.get("url"):
                    r.service_url = info["url"].rstrip("/")
                    r.service_pw = info.get("password", "")
                    break
            except Exception:
                pass
        time.sleep(0.4)
    results = [None] * episodes
    try:
        if not r.service_url:
            raise RuntimeError("service.json not found")
        # wait for teleai model
        found = False
        end = time.time() + 30
        while time.time() < end:
            try:
                models = r._req("GET", "/api/model")
                found = any((m.get("providerID") == "teleai" and m.get("id") == "Xing4.1-Preview")
                            for m in models.get("data", []))
                if found:
                    break
            except Exception:
                pass
            time.sleep(0.5)
        if not found:
            raise RuntimeError("teleai model not listed")
        t_task = time.time()
        sids = []
        for i in range(episodes):
            s = r._req("POST", "/api/session", {
                "title": f"shop_tdd-{i}",
                "model": {"id": "Xing4.1-Preview", "providerID": "teleai", "variant": "low"},
                "location": {"directory": str(projs[i])},
            })
            sids.append(s["data"]["id"])
        for sid in sids:
            r._req("POST", f"/api/session/{sid}/prompt", {"text": PROMPT, "resume": True})
        done = {}
        end = time.time() + 420
        while time.time() < end and len(done) < episodes:
            for sid in sids:
                if sid in done:
                    continue
                d = r._req("GET", f"/api/session/{sid}")
                if d.get("data", {}).get("outcome") in ("succeeded", "failed", "cancelled"):
                    done[sid] = d["data"]["outcome"]
            time.sleep(1.0)
        wall = round(time.time() - t_task, 1)
        time.sleep(0.4)
        tl.stop()
        time.sleep(0.2)
        for i, sid in enumerate(sids):
            ok, detail = verify_shop(projs[i])
            results[i] = {"ok": ok, "outcome": done.get(sid), "verify_detail": detail}
        out = {
            "entry": "opencode-rune", "label": label, "mode": "teleai-noext",
            "episodes": episodes, "ready_ms": r.ready_ms, "wall_s": wall,
            "success_verified": all((x or {}).get("ok") for x in results),
            "per_session_ok": [(x or {}).get("ok") for x in results],
            "memory": {
                "tree_rss_max_mib": round(max((sum(x["rss"] for x in s["procs"]) for s in tl.samples), default=0) / 1048576, 2),
                "tree_anon_max_mib": round(max((sum(x["anon"] for x in s["procs"]) for s in tl.samples), default=0) / 1048576, 2),
                "cg_peak_mib": round(mib(max((s["cg_peak"] or 0) for s in tl.samples)), 2),
                "n_procs_max": max((len(s["procs"]) for s in tl.samples), default=0),
                "samples": len(tl.samples),
            },
            "root_dir": str(root),
        }
    finally:
        try:
            tl.stop()
        except Exception:
            pass
        # Kill the whole Rune subtree (GUI + bundled opencode-cli serve + pty daemon)
        try:
            if r.proc:
                kids = [p for p in [r.proc.pid] + descendants(r.proc.pid)]
                for pid in kids:
                    try:
                        os.kill(pid, 15)
                    except Exception:
                        pass
                time.sleep(0.6)
                for pid in kids:
                    try:
                        os.kill(pid, 9)
                    except Exception:
                        pass
        except Exception:
            pass
        time.sleep(0.4)
        try:
            if r.cg:
                r.cg.cleanup()
        except Exception:
            pass
        if r.xvfb:
            try:
                r.xvfb.terminate(); r.xvfb.wait(timeout=5)
            except Exception:
                r.xvfb.kill()
    save(label, out)
    m = out["memory"]
    print(f"[{label}] ok={out['success_verified']} wall={out['wall_s']}s rss={m.get('tree_rss_max_mib')} "
          f"anon={m.get('tree_anon_max_mib')} cg={m.get('cg_peak_mib')} nprocs={m.get('n_procs_max')}", flush=True)
    return out


if __name__ == "__main__":
    spec = json.loads(sys.argv[1]) if len(sys.argv) > 1 else [
        {"kind": "workrpi-desktop", "episodes": 2},
        {"kind": "rune", "episodes": 2},
    ]
    for item in spec:
        kind = item["kind"]
        eps = item.get("episodes", 1)
        for r in range(1, int(item.get("rounds", 1)) + 1):
            label = item.get("label") or f"conc{eps}-{kind}-r{r}"
            if kind == "workrpi-desktop":
                DesktopConcurrent(label, eps).run()
            elif kind == "rune":
                RuneConcurrent(label, eps).run()
            elif kind == "rune-strict":
                rune_strict_concurrent(label, eps)


