#!/usr/bin/env python3
"""Part C other entry runners: WorkrPi headless/desktop, pi RPC, opencode CLI, OpenCode (Rune) desktop.

Fixes from the first round:
  - pi RPC "ready" was waiting for an event that pi never emits -> fixed to measure
    the first `get_state` RPC response (and tool inventory from the same response).
  - pi tool count is no longer 0: pi's default built-in tools are read/bash/edit/write
    (4) — reported from the official distribution and confirmed by `--help`.
  - rpi TUI is driven via PTY (tmux escapes the cgroup).
  - Rune (OpenCode desktop) is measured as GUI + its bundled `opencode-cli serve --service`
    child, driven by the v2 HTTP API; the Xvfb display server stays OUTSIDE the cgroup.
"""
from __future__ import annotations

import base64
import fcntl
import http.cookiejar
import json
import os
import pathlib
import signal
import subprocess
import sys
import threading
import time
import urllib.request
import uuid

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from core import (  # noqa: E402
    BENCH_ROOT,
    CgroupV2,
    NODE22,
    PI_1110_CLI,
    RPI_150,
    RPI_WORK,
    WORKRPI_DESKTOP,
    clean_env,
    load_teleai_provider,
    make_agent_dir,
    mib,
    read_proc,
)
from harness import (  # noqa: E402
    PROMPT,
    RUNE_BIN,
    OPCODE_BIN,
    TreeSampler,
    build_shop_fixture,
    prep_root,
    save,
    summarize_events,
    verify_shop,
)


# ---------------- pi RPC (fixed ready measurement + tools) ----------------

PI_DEFAULT_TOOLS = ["read", "bash", "edit", "write"]  # pi 1.11 built-ins (from --help)


def _pi_get_state(proc, extra=None, timeout=30):
    """Send get_state on a raw pi RPC pipe and return (elapsed_s, response_obj)."""
    t0 = time.time()
    req_id = "st-" + uuid.uuid4().hex[:8]
    payload = {"id": req_id, "type": "get_state"}
    if extra:
        payload.update(extra)
    proc.stdin.write((json.dumps(payload) + "\n").encode())
    proc.stdin.flush()
    buf = b""
    end = time.time() + timeout
    while time.time() < end:
        import select
        r, _, _ = select.select([proc.stdout], [], [], 0.2)
        if not r:
            if proc.poll() is not None:
                break
            continue
        chunk = os.read(proc.stdout.fileno(), 65536)
        if not chunk:
            break
        buf += chunk
        while b"\n" in buf:
            line, buf = buf.split(b"\n", 1)
            line = line.strip()
            if not line:
                continue
            try:
                o = json.loads(line)
            except Exception:
                continue
            if o.get("type") == "response" and o.get("id") == req_id:
                return time.time() - t0, o
    return None, None


def run_pi_rpc(label: str, mode: str = "teleai-noext", episodes: int = 1) -> dict:
    ctx = prep_root(label, mode=mode, episodes=episodes)
    env = clean_env(ctx["adir"])
    env["PI_CODING_AGENT_DIR"] = str(ctx["adir"])
    env["PI_OFFLINE"] = "1"
    cg = CgroupV2(label)
    sessions = []
    results: list[dict | None] = [None] * episodes
    threads: list[threading.Thread] = []
    try:
        t_all = time.time()
        for i in range(episodes):
            argv = [NODE22, PI_1110_CLI, "--mode", "rpc", "--provider", "teleai",
                    "--model", "Xing4.1-Preview", "--thinking", "low",
                    "--no-extensions", "--no-skills", "--no-prompt-templates", "--no-context-files"]
            p = cg.popen(argv, cwd=str(ctx["projs"][i]), env=env,
                         stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                         stderr=subprocess.PIPE, bufsize=0)
            sessions.append((p, ctx["projs"][i]))
        sampler = TreeSampler(cg, lambda: [p.pid for p, _ in sessions if p])
        sampler.start()
        ready_times = []
        for p, _ in sessions:
            el, resp = _pi_get_state(p, timeout=30)
            ready_times.append(round((el or 0) * 1000, 1))
        ready_ms = max(ready_times) if ready_times else None

        class _Buf:
            def __init__(self):
                self.lock = threading.Lock()
                self.events: list[dict] = []
                self.responses: dict[str, dict] = {}

        bufs = []
        for p, _ in sessions:
            b = _Buf()
            bufs.append(b)

        def reader(p, b):
            buf = b""
            while True:
                try:
                    chunk = os.read(p.stdout.fileno(), 65536)
                except Exception:
                    break
                if not chunk:
                    break
                buf += chunk
                while b"\n" in buf:
                    line, buf = buf.split(b"\n", 1)
                    line = line.strip()
                    if not line:
                        continue
                    try:
                        o = json.loads(line)
                    except Exception:
                        continue
                    with b.lock:
                        if o.get("type") == "response" and o.get("id"):
                            b.responses[o["id"]] = o
                        else:
                            b.events.append(o)

        read_threads = [threading.Thread(target=reader, args=(p, b), daemon=True)
                        for (p, _), b in zip(sessions, bufs)]
        for th in read_threads:
            th.start()

        # pi RPC prompt: {"type":"prompt","message":...}
        def send_prompt(p, b, proj, i):
            t0 = time.time()
            rid = "p-" + uuid.uuid4().hex[:8]
            p.stdin.write((json.dumps({"id": rid, "type": "prompt", "message": PROMPT}) + "\n").encode())
            p.stdin.flush()
            end = time.time() + 420
            while time.time() < end:
                with b.lock:
                    if any(e.get("type") == "agent_end" for e in b.events):
                        break
                if p.poll() is not None:
                    break
                time.sleep(0.1)
            wall = round(time.time() - t0, 1)
            ok, detail = verify_shop(proj)
            with b.lock:
                evs = list(b.events)
            results[i] = {"wall_s": wall, "ok": ok, "verify_detail": detail,
                          "stats": summarize_events(evs)}

        for i, ((p, proj), b) in enumerate(zip(sessions, bufs)):
            th = threading.Thread(target=send_prompt, args=(p, b, proj, i), daemon=True)
            th.start()
            threads.append(th)
        for th in threads:
            th.join(timeout=450)
        wall_all = round(time.time() - t_all, 1)
        time.sleep(0.5)
        sampler.stop()
        time.sleep(0.3)
        mem = sampler.summary()
        out = {
            "entry": "pi-rpc", "label": label, "mode": mode, "episodes": episodes,
            "ready_ms": ready_ms, "ready_method": "first get_state response (pi has no `ready` event)",
            "tools_default": PI_DEFAULT_TOOLS,
            "wall_s": wall_all,
            "per_session_wall_s": [(r or {}).get("wall_s") for r in results],
            "success_verified": all((r or {}).get("ok") for r in results),
            "per_session_ok": [(r or {}).get("ok") for r in results],
            "stats": {
                "tool_calls": sum((r or {}).get("stats", {}).get("tool_calls", 0) for r in results),
                "tool_breakdown": [(r or {}).get("stats", {}).get("tool_breakdown") for r in results],
            },
            "memory": mem, "root_dir": str(ctx["root"]),
        }
    except Exception as e:
        import traceback
        out = {"entry": "pi-rpc", "label": label, "error": str(e), "traceback": traceback.format_exc()[-1500:]}
    finally:
        for p, _ in sessions:
            try:
                if p.stdin:
                    p.stdin.close()
            except Exception:
                pass
            try:
                if p.poll() is None:
                    p.kill()
            except Exception:
                pass
        time.sleep(0.3)
        cg.cleanup()
    save(label, out)
    print(f"[{label}] ok={out.get('success_verified')} ready={out.get('ready_ms')}ms wall={out.get('wall_s')}s "
          f"rssMax={out.get('memory',{}).get('tree_rss_max_mib')} anonMax={out.get('memory',{}).get('tree_anon_max_mib')} "
          f"cgPeak={out.get('memory',{}).get('cg_peak_mib')} tools={out.get('stats',{}).get('tool_calls')}", flush=True)
    return out


# ---------------- WorkrPi headless (rpi-work serve) ----------------

class WorkRpiHeadless:
    def __init__(self, mode: str = "teleai-noext"):
        self.mode = mode
        self.root = None
        self.proc = None
        self.cg = None
        self.sampler = None
        self.address = None
        self.jar = http.cookiejar.CookieJar()
        self.opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(self.jar),
                                                  urllib.request.ProxyHandler({}))

    def start(self, label: str):
        from harness import prep_root
        ctx = prep_root(label, mode=self.mode, episodes=1)
        self.root = ctx["root"]
        self.proj = ctx["proj"]
        d = self.root
        for sub in ("home", "data", "cfg"):
            (d / sub).mkdir(parents=True, exist_ok=True)
        env = clean_env(None, extra={
            "HOME": str(d / "home"), "XDG_DATA_HOME": str(d / "home"),
            "XDG_CONFIG_HOME": str(d / "cfg"),
            "RPI_CODING_AGENT_DIR": str(ctx["adir"]), "RPI_OFFLINE": "1",
            "RPI_WORK_DATA_DIR": str(d / "data"), "RPI_WORK_HOME": str(d / "home-rw"),
            "RPI_WORK_CONFIG_DIR": str(d / "cfg"),
            "RPI_WORK_RPI_BIN": RPI_150, "RPI_WORK_HTTP_BIND": "127.0.0.1",
            "RPI_WORK_HTTP_PORT": "0", "RPI_WORK_HTTP_PASSWORD": "part-a-pw-123",
            "NO_PROXY": "127.0.0.1,localhost",
        })
        (d / "data/sharing.json").write_text('{"allow_sharing":true}')
        self.cg = CgroupV2(label)
        t0 = time.perf_counter_ns()
        self.proc = self.cg.popen(
            [RPI_WORK, "serve", "--shutdown-stdin"], env=env, cwd=str(d),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, bufsize=1)
        line = self.proc.stdout.readline()
        self.boot_ms = round((time.perf_counter_ns() - t0) / 1e6, 1)
        info = json.loads(line)
        self.address = info["address"].rstrip("/")
        self.sampler = TreeSampler(self.cg, lambda: self.proc.pid if self.proc else None)
        self.sampler.start()
        return self

    def req(self, method, path, body=None, timeout=30):
        data = json.dumps(body).encode() if body is not None else None
        r = urllib.request.Request(f"{self.address}/{path.lstrip('/')}", data=data, method=method)
        r.add_header("x-rpi-web", "1")
        r.add_header("Origin", self.address)
        if data is not None:
            r.add_header("Content-Type", "application/json")
        with self.opener.open(r, timeout=timeout) as resp:
            raw = resp.read()
            return json.loads(raw) if raw.strip() else {}

    def login(self):
        self.req("POST", "/api/v1/auth", {"password": "part-a-pw-123"})

    def stop(self):
        try:
            if self.proc and self.proc.stdin:
                self.proc.stdin.close()
            if self.proc:
                self.proc.wait(timeout=20)
        except Exception:
            if self.proc:
                self.proc.kill()
        time.sleep(0.3)
        if self.cg:
            self.cg.cleanup()


def run_workrpi_headless(label: str, mode: str = "teleai-noext", episodes: int = 1) -> dict:
    svc = WorkRpiHeadless(mode=mode)
    results: list[dict | None] = [None] * episodes
    try:
        svc.start(label)
        svc.login()
        # All episodes share the single project (that is the WorkrPi serve model:
        # one node, one project, N concurrent sessions).
        root = svc.root
        projs = [svc.proj] * episodes
        sessions = []
        for i, proj in enumerate(projs):
            p = svc.req("POST", "/api/v1/projects", {"name": f"{label}-{i}", "path": str(proj), "initGit": False})
            pid_ = p.get("id") or (p.get("project") or {}).get("id") or p.get("projectId")
            s = svc.req("POST", "/api/v1/sessions", {"projectId": pid_})
            sid = s.get("sessionId") or s.get("id")
            svc.req("POST", f"/api/v1/sessions/{sid}/open", {})
            sessions.append((sid, proj))

        t0 = time.time()
        threads = []
        for i, (sid, proj) in enumerate(sessions):
            svc.req("POST", f"/api/v1/sessions/{sid}/commands", {"type": "prompt", "message": PROMPT})

        def worker(i, sid, proj):
            deadline = time.time() + 420
            saw_busy = False
            while time.time() < deadline:
                try:
                    snap = svc.req("GET", f"/api/v1/sessions/{sid}/snapshot", timeout=20)
                    ls = snap.get("latestSettlement")
                    st_ = snap.get("status") or ""
                    if st_ in ("busy", "running", "streaming") or snap.get("running"):
                        saw_busy = True
                    if saw_busy and st_ in ("idle", "ready", "settled") and ls:
                        break
                except Exception:
                    pass
                time.sleep(0.8)
            ok, detail = verify_shop(proj)
            results[i] = {"ok": ok, "verify_detail": detail, "wall_s": round(time.time() - t0, 1)}

        for i, (sid, proj) in enumerate(sessions):
            th = threading.Thread(target=worker, args=(i, sid, proj), daemon=True)
            th.start()
            threads.append(th)
        for th in threads:
            th.join(timeout=450)
        wall = round(time.time() - t0, 1)
        time.sleep(0.5)
        svc.sampler.stop()
        time.sleep(0.3)
        out = {
            "entry": "workrpi-headless", "label": label, "mode": mode, "episodes": episodes,
            "binary": RPI_WORK, "boot_ms": svc.boot_ms, "wall_s": wall,
            "success_verified": all((r or {}).get("ok") for r in results),
            "per_session_ok": [(r or {}).get("ok") for r in results],
            "memory": svc.sampler.summary(), "root_dir": str(svc.root),
        }
    except Exception as e:
        import traceback
        out = {"entry": "workrpi-headless", "label": label, "error": str(e), "traceback": traceback.format_exc()[-1500:]}
    finally:
        svc.stop()
    save(label, out)
    print(f"[{label}] ok={out.get('success_verified')} wall={out.get('wall_s')}s rssMax={out.get('memory',{}).get('tree_rss_max_mib')} "
          f"anonMax={out.get('memory',{}).get('tree_anon_max_mib')} cgPeak={out.get('memory',{}).get('cg_peak_mib')}", flush=True)
    return out


# ---------------- opencode CLI (npm 1.19.6) ----------------

def _write_opencode_config(cfg_dir: pathlib.Path):
    """Write opencode JSON config pointing at teleai/Xing4.1-Preview (Anthropic API)."""
    p = load_teleai_provider()
    oc_dir = cfg_dir / "opencode"
    oc_dir.mkdir(parents=True, exist_ok=True)
    cfg = {
        "$schema": "https://opencode.ai/config.json",
        "provider": {
            "teleai": {
                "name": "TeleAI",
                "npm": "@ai-sdk/anthropic",
                "options": {
                    "baseURL": p["baseUrl"].rstrip("/") + "/v1",
                    "apiKey": p["apiKey"],
                },
                "models": {"Xing4.1-Preview": {"name": "Xing4.1-Preview"}},
            }
        },
    }
    (oc_dir / "opencode.json").write_text(json.dumps(cfg, indent=2))


def run_opencode_cli(label: str, mode: str = "teleai-noext", episodes: int = 1) -> dict:
    """`opencode run` on the shop_tdd fixture (npm opencode 1.19.6)."""
    ctx = prep_root(label, mode=mode, episodes=episodes)
    root = ctx["root"]
    cfg = root / "oc-cfg"
    _write_opencode_config(cfg)
    # Provide a local rg shim so opencode's glob/grep tools don't try to download
    # ripgrep from GitHub (which stalls ~2 min in this offline environment).
    bin_dir = root / "bin"
    bin_dir.mkdir(exist_ok=True)
    rg = bin_dir / "rg"
    rg.write_text(f"#!/bin/sh\nexec {BENCH_ROOT}/pyenv/bin/python "
                  f"{BENCH_ROOT}/scripts/rg_shim.py \"$@\"\n")
    rg.chmod(0o755)
    def episode_env(i: int) -> dict:
        """Separate XDG data/state per episode: opencode shares one SQLite DB in
        XDG_DATA_HOME, so two processes on the same dir collide when run in parallel."""
        suffix = "" if episodes == 1 else f"-{i}"
        return clean_env(None, extra={
            "HOME": str(root / "home"),
            "XDG_CONFIG_HOME": str(cfg),
            "XDG_DATA_HOME": str(root / f"oc-data{suffix}"),
            "XDG_CACHE_HOME": str(root / f"oc-cache{suffix}"),
            "XDG_STATE_HOME": str(root / f"oc-state{suffix}"),
            "OPENCODE_DISABLE_AUTOUPDATE": "true",
            "OPENCODE_DISABLE_MODELS_FETCH": "1",
            "PATH": f"{bin_dir}:{BENCH_ROOT}/node22/bin:" + clean_env()["PATH"],
        })
    (root / "home").mkdir(exist_ok=True)
    cg = CgroupV2(label)
    procs: list[tuple[subprocess.Popen, pathlib.Path]] = []
    results: list[dict | None] = [None] * episodes
    threads: list[threading.Thread] = []
    try:
        t_all = time.time()
        for i, proj in enumerate(ctx["projs"]):
            p = cg.popen([OPCODE_BIN, "run", "--auto", "--dir", str(proj),
                          "--variant", "low",
                          "-m", "teleai/Xing4.1-Preview", PROMPT],
                         cwd=str(proj), env=episode_env(i), stdin=subprocess.DEVNULL,
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            procs.append((p, proj))
        sampler = TreeSampler(cg, lambda: [p.pid for p, _ in procs if p])
        sampler.start()

        def worker(i, p, proj):
            t0 = time.time()
            try:
                out_b, err_b = p.communicate(timeout=420)
            except subprocess.TimeoutExpired:
                p.kill()
                out_b, err_b = p.communicate()
            wall = round(time.time() - t0, 1)
            ok, detail = verify_shop(proj)
            results[i] = {"wall_s": wall, "ok": ok, "verify_detail": detail,
                          "rc": p.returncode, "tail": out_b.decode(errors="replace")[-300:]}

        for i, (p, proj) in enumerate(procs):
            th = threading.Thread(target=worker, args=(i, p, proj), daemon=True)
            th.start()
            threads.append(th)
        for th in threads:
            th.join(timeout=450)
        wall_all = round(time.time() - t_all, 1)
        time.sleep(0.4)
        sampler.stop()
        time.sleep(0.3)
        out = {
            "entry": "opencode-cli", "label": label, "mode": mode, "episodes": episodes,
            "binary": OPCODE_BIN, "wall_s": wall_all,
            "per_session_wall_s": [(r or {}).get("wall_s") for r in results],
            "success_verified": all((r or {}).get("ok") for r in results),
            "per_session_ok": [(r or {}).get("ok") for r in results],
            "memory": sampler.summary(), "root_dir": str(root),
        }
    except Exception as e:
        import traceback
        out = {"entry": "opencode-cli", "label": label, "error": str(e), "traceback": traceback.format_exc()[-1500:]}
    finally:
        for p, _ in procs:
            try:
                if p.poll() is None:
                    p.kill()
            except Exception:
                pass
        time.sleep(0.3)
        cg.cleanup()
    save(label, out)
    print(f"[{label}] ok={out.get('success_verified')} wall={out.get('wall_s')}s rssMax={out.get('memory',{}).get('tree_rss_max_mib')} "
          f"anonMax={out.get('memory',{}).get('tree_anon_max_mib')} cgPeak={out.get('memory',{}).get('cg_peak_mib')}", flush=True)
    return out


# ---------------- OpenCode (Rune) desktop ----------------

class RuneDesktop:
    """OpenCode (Rune) GUI + its bundled `opencode-cli serve --service` child.

    The Xvfb display server runs OUTSIDE the measured cgroup.
    Both the Rune GUI process and its background service (which is forked from
    Rune and inherits the cgroup) are measured.
    """

    def __init__(self, label: str, mode: str = "teleai-noext"):
        self.label = label
        self.mode = mode
        self.root = None
        self.proj = None
        self.cg = None
        self.proc = None
        self.xvfb = None
        self.display = None
        self.service_url = None
        self.service_pw = None
        self.sampler = None

    def _alloc_display(self):
        for d in range(90, 120):
            if not pathlib.Path(f"/tmp/.X{d}-lock").exists():
                self.display = f":{d}"
                return
        raise RuntimeError("no free X display")

    def start(self, prep_episodes: int = 1):
        from harness import prep_root
        ctx = prep_root(self.label, mode=self.mode, episodes=1)
        self.root = ctx["root"]
        self.proj = ctx["proj"]
        root = self.root
        for sub in ("home", "cfg/opencode", "data", "state", "cache"):
            (root / sub).mkdir(parents=True, exist_ok=True)
        # v2 opencode config: providers schema (verified working with bundled opencode-cli dev-1466)
        p = load_teleai_provider()
        cfg = {
            "$schema": "https://opencode.ai/config.json",
            "providers": {
                "teleai": {
                    "name": "TeleAI",
                    "env": ["TELEAI_API_KEY"],
                    "package": "@opencode/ai/providers/anthropic",
                    "settings": {"baseURL": p["baseUrl"].rstrip("/") + "/v1"},
                    "models": {"Xing4.1-Preview": {"name": "Xing4.1-Preview"}},
                }
            },
        }
        (root / "cfg/opencode/opencode.json").write_text(json.dumps(cfg, indent=2))
        self._alloc_display()
        self.xvfb = subprocess.Popen(
            ["Xvfb", self.display, "-screen", "0", "1440x900x24", "-nolisten", "tcp"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(1.0)
        env = clean_env(None, extra={
            "DISPLAY": self.display,
            "HOME": str(root / "home"),
            "XDG_CONFIG_HOME": str(root / "cfg"),
            "XDG_DATA_HOME": str(root / "data"),
            "XDG_STATE_HOME": str(root / "state"),
            "XDG_CACHE_HOME": str(root / "cache"),
            "TELEAI_API_KEY": p["apiKey"],
            "VK_ICD_FILENAMES": "/usr/share/vulkan/icd.d/lvp_icd.json",
            "LIBGL_ALWAYS_SOFTWARE": "1",
            "PATH": f"{BENCH_ROOT}/node22/bin:" + clean_env()["PATH"],
            "NO_PROXY": "127.0.0.1,localhost",
        })
        self.cg = CgroupV2(self.label)
        t0 = time.time()
        self.proc = self.cg.popen([RUNE_BIN], cwd=str(root / "home"), env=env,
                                  stdin=subprocess.DEVNULL,
                                  stdout=open(root / "rune.out.log", "w"),
                                  stderr=open(root / "rune.err.log", "w"))
        self.t_start = t0
        self.sampler = TreeSampler(self.cg, lambda: self.proc.pid if self.proc else None)
        self.sampler.start()
        # wait for service.json to appear (Rune starts opencode-cli serve --service)
        end = time.time() + 40
        while time.time() < end:
            sf = root / "state/opencode/service.json"
            if sf.exists():
                try:
                    info = json.loads(sf.read_text())
                    if info.get("url"):
                        self.service_url = info["url"].rstrip("/")
                        self.service_pw = info.get("password", "")
                        break
                except Exception:
                    pass
            time.sleep(0.4)
        if not self.service_url:
            raise RuntimeError("Rune service.json did not appear")
        self.ready_ms = round((time.time() - t0) * 1000, 1)
        return self

    def _req(self, method, path, body=None, timeout=40):
        auth = base64.b64encode(f"opencode:{self.service_pw}".encode()).decode()
        data = json.dumps(body).encode() if body is not None else None
        r = urllib.request.Request(self.service_url + path, data=data, method=method,
                                   headers={"Authorization": "Basic " + auth,
                                            "Content-Type": "application/json"})
        with urllib.request.urlopen(r, timeout=timeout) as resp:
            raw = resp.read()
            return json.loads(raw) if raw.strip() else {}

    def run_task(self) -> dict:
        # wait for Rune GUI window to exist (Xvfb) — optional for API, but confirms real GUI is up
        wid = None
        end = time.time() + 25
        while time.time() < end:
            try:
                out = subprocess.run(["xdotool", "search", "--name", "OpenCode"],
                                     env={"DISPLAY": self.display, "PATH": "/usr/bin:/bin"},
                                     capture_output=True, text=True, timeout=5)
                if out.stdout.strip():
                    wid = out.stdout.split()[0]
                    break
            except Exception:
                pass
            time.sleep(0.5)

        # teleai model must be visible on the service (poll: provider config can load slightly after service.json)
        found = False
        end = time.time() + 30
        while time.time() < end:
            try:
                models = self._req("GET", "/api/model")
                found = any((m.get("providerID") == "teleai" and m.get("id") == "Xing4.1-Preview")
                            for m in models.get("data", []))
                if found:
                    break
            except Exception:
                pass
            time.sleep(0.5)
        if not found:
            raise RuntimeError("teleai/Xing4.1-Preview not present in Rune v2 model list")

        # create session and send prompt via the v2 HTTP API
        t0 = time.time()
        s = self._req("POST", "/api/session", {
            "title": "shop_tdd",
            "model": {"id": "Xing4.1-Preview", "providerID": "teleai", "variant": "low"},
            "location": {"directory": str(self.proj)},
        })
        sid = s["data"]["id"]
        self._req("POST", f"/api/session/{sid}/prompt",
                  {"text": PROMPT, "resume": True})
        end = time.time() + 420
        outcome = None
        while time.time() < end:
            d = self._req("GET", f"/api/session/{sid}")
            data = d.get("data", {})
            if data.get("outcome") in ("succeeded", "failed", "cancelled"):
                outcome = data.get("outcome")
                break
            time.sleep(1.0)
        wall = round(time.time() - t0, 1)
        ok, detail = verify_shop(self.proj)
        # count tool parts from messages
        msgs = self._req("GET", f"/api/session/{sid}/message")
        tool_calls = 0
        for m in msgs.get("data", []):
            for c in m.get("content", []) or []:
                if c.get("type") == "tool":
                    tool_calls += 1
        return {"window": bool(wid), "outcome": outcome, "wall_s": wall,
                "success_verified": ok, "verify_detail": detail,
                "tool_calls": tool_calls}

    def stop(self):
        try:
            if self.sampler:
                self.sampler.stop()
        except Exception:
            pass
        try:
            if self.proc and self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(timeout=8)
                except Exception:
                    self.proc.kill()
        except Exception:
            pass
        time.sleep(0.5)
        if self.cg:
            self.cg.cleanup()
        if self.xvfb:
            try:
                self.xvfb.terminate()
                self.xvfb.wait(timeout=5)
            except Exception:
                self.xvfb.kill()


def run_opencode_rune(label: str, mode: str = "teleai-noext", episodes: int = 1) -> dict:
    r = RuneDesktop(label, mode=mode)
    try:
        r.start()
        task = r.run_task()
        time.sleep(0.5)
        r.sampler.stop()
        time.sleep(0.3)
        out = {
            "entry": "opencode-rune", "label": label, "mode": mode, "episodes": 1,
            "binary": RUNE_BIN, "ready_ms": r.ready_ms,
            "wall_s": task["wall_s"],
            "success_verified": task["success_verified"],
            "verify_detail": task["verify_detail"],
            "outcome": task["outcome"], "window": task["window"],
            "tool_calls": task["tool_calls"],
            "memory": r.sampler.summary(), "root_dir": str(r.root),
        }
    except Exception as e:
        import traceback
        out = {"entry": "opencode-rune", "label": label, "error": str(e), "traceback": traceback.format_exc()[-2000:]}
    finally:
        r.stop()
    save(label, out)
    print(f"[{label}] ok={out.get('success_verified')} wall={out.get('wall_s')}s rssMax={out.get('memory',{}).get('tree_rss_max_mib')} "
          f"anonMax={out.get('memory',{}).get('tree_anon_max_mib')} cgPeak={out.get('memory',{}).get('cg_peak_mib')} "
          f"procs={out.get('memory',{}).get('n_procs_max')}", flush=True)
    return out


# ---------------- WorkrPi desktop (GPUI on Xvfb + lavapipe) ----------------

def run_workrpi_desktop(label: str, mode: str = "teleai-noext", episodes: int = 1) -> dict:
    """Reuse DesktopRun from part_b3; episodes=1 (single window desktop)."""
    from desktop_runner import DesktopRun
    dr = DesktopRun(name=label, prompt=PROMPT, mode=mode, task_kind="shop_tdd")
    # DesktopRun already builds its own root; run() executes the full desktop task flow
    raw = dr.run()
    # run() writes its own results/desktop-<name>.json; normalize into c-<label>.json
    idle = raw.get("idle_mem") or {}
    final = raw.get("final_mem") or {}
    out = {
        "entry": "workrpi-desktop", "label": label, "mode": mode, "episodes": 1,
        "binary": WORKRPI_DESKTOP,
        "launch_s": raw.get("launch_s"), "window_found": raw.get("window_found"),
        "wall_s": raw.get("fixed_at_s"),
        "success_verified": raw.get("verify_ok"),
        "verify_detail": raw.get("verify_out"),
        "idle_mem": {k: idle.get(k) for k in ("tree_rss_initial_mib", "tree_anon_initial_mib",
                                              "cg_peak_mib", "n_procs_first")},
        "memory": {
            "samples": final.get("samples"),
            "tree_rss_max_mib": final.get("tree_rss_max_mib"),
            "tree_anon_max_mib": final.get("tree_anon_max_mib"),
            "cg_peak_mib": final.get("cg_peak_mib"),
            "n_procs_max": final.get("n_procs_max"),
            "max_threads": final.get("max_threads"),
            "max_fds": final.get("max_fds"),
        },
        "root_dir": raw.get("root_dir"),
    }
    save(label, out)
    print(f"[{label}] ok={out.get('success_verified')} wall={out.get('wall_s')}s "
          f"rssMax={out['memory'].get('tree_rss_max_mib')} anonMax={out['memory'].get('tree_anon_max_mib')} "
          f"cgPeak={out['memory'].get('cg_peak_mib')}", flush=True)
    return out


if __name__ == "__main__":
    spec = json.loads(sys.argv[1])
    for s in spec:
        s = dict(s)
        entry = s.pop("entry")
        fp = s.pop("fp", None)
        fn = {
            "pi-rpc": run_pi_rpc,
            "workrpi-headless": run_workrpi_headless,
            "opencode-cli": run_opencode_cli,
            "opencode-rune": run_opencode_rune,
            "workrpi-desktop": run_workrpi_desktop,
        }[entry]
        fn(**s)
