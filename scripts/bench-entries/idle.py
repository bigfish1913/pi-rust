#!/usr/bin/env python3
"""Part C idle baselines: start each persistent entry, wait until ready, sit idle ~5 s, sample.

For one-shot entries (rpi -p, opencode run) there is no idle state and this
module records NOT_APPLICABLE (no process stays alive).

Idle entries measured (teleai-noext by default):
  rpi RPC        : --mode rpc, after first `ready` event
  rpi web        : --webserver, after /api/v1/health 200
  rpi TUI        : --native-tui in a PTY, after first frame
  WorkrPi headless: rpi-work serve, after stdout ready banner
  WorkrPi desktop : WorkrPi GUI (Xvfb), after window appears + 8s warm-up
  pi RPC         : --mode rpc, after first get_state response
  opencode serve : `opencode serve` (the Node/Bun CLI server used by the CLI)
  OpenCode Rune  : Rune GUI + bundled opencode-cli serve --service (v2)
"""
from __future__ import annotations

import json
import os
import pathlib
import select
import subprocess
import sys
import time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from core import BENCH_ROOT, CgroupV2, NODE22, PI_1110_CLI, RPI_150, RPI_WORK, WORKRPI_DESKTOP, clean_env  # noqa: E402
from harness import (  # noqa: E402
    OPCODE_BIN,
    RUNE_BIN,
    TreeSampler,
    prep_root,
    save,
)


def _idle_stats(sampler):
    """Idle reading: median of the last 30% of samples (steady state, not the spawn instant)."""
    ss = sampler.samples
    if not ss:
        return {}
    tail = ss[max(0, int(len(ss) * 0.7)):]
    rss = sorted(s["tree_rss"] for s in tail)
    anon = sorted(s["tree_anon"] for s in tail)
    cg = sorted((s.get("cg_current") or 0) for s in tail)
    cg_peak = max((s.get("cg_peak") or 0) for s in ss)
    procs = max(s["n_procs"] for s in tail) if tail else 0
    def med(a):
        return a[len(a) // 2] if a else 0
    from core import mib
    return {
        "tree_rss_mib": round(mib(med(rss) / 1024), 2) if False else round(med(rss) / 1048576, 2),
        "tree_anon_mib": round(med(anon) / 1048576, 2),
        "cg_peak_mib": round(cg_peak / 1048576, 2),
        "cg_current_mib": round(med(cg) / 1048576, 2),
        "n_procs": procs,
        "samples": len(ss),
    }


def _idle_out(label, entry, rss, anon, cg, procs, extra=None):
    out = {"entry": entry, "label": label, "idle": True,
           "tree_rss_mib": rss, "tree_anon_mib": anon, "cg_peak_mib": cg,
           "n_procs": procs, "samples": (extra or {}).get("samples")}
    if extra:
        out.update(extra)
    return out


def idle_rpi_rpc(label: str, mode: str = "teleai-noext") -> dict:
    from drivers.rpi import RpcSession, rpi_flags
    ctx = prep_root(label, mode=mode, episodes=1)
    env = clean_env(ctx["adir"])
    cg = CgroupV2(label)
    argv = [RPI_150, "--mode", "rpc"] + rpi_flags(mode)
    s = RpcSession(argv, ctx["proj"], env)
    try:
        s.start(cg)
        sampler = TreeSampler(cg, lambda: s.proc.pid if s.proc else None)
        sampler.start()
        s.wait_ready()
        time.sleep(4.0)
        sampler.stop()
        time.sleep(0.3)
        st = _idle_stats(sampler)
        out = _idle_out(label, "rpi-rpc", st.get("tree_rss_mib"), st.get("tree_anon_mib"),
                        st.get("cg_peak_mib"), st.get("n_procs"),
                        {"mode": mode, "samples": st.get("samples"),
                         "cg_current_mib": st.get("cg_current_mib")})
    except Exception as e:
        out = {"entry": "rpi-rpc", "label": label, "error": str(e)}
    finally:
        s.close()
        time.sleep(0.3)
        cg.cleanup()
    save(label, out)
    print(f"[{label}] idle rss={out.get('tree_rss_mib')} anon={out.get('tree_anon_mib')} cg={out.get('cg_peak_mib')}", flush=True)
    return out


def idle_rpi_web(label: str, mode: str = "teleai-noext") -> dict:
    import http.cookiejar
    import urllib.request
    ctx = prep_root(label, mode=mode, episodes=1)
    root = ctx["root"]
    ext = ctx["adir"] / "extensions"
    ext.mkdir(parents=True, exist_ok=True)
    so = ext / "rpi-web.so"
    if not so.exists():
        so.symlink_to(pathlib.Path.home() / ".rpi/agent/extensions/rpi-web.so")
    port = 3700 + (os.getpid() % 200)
    addr = f"http://127.0.0.1:{port}"
    env = clean_env(ctx["adir"], extra={
        "HOME": str(root / "home"), "RPI_CODING_AGENT_DIR": str(ctx["adir"]),
        "NO_PROXY": "127.0.0.1,localhost",
    })
    (root / "home").mkdir(exist_ok=True)
    cg = CgroupV2(label)
    cj = http.cookiejar.CookieJar()
    opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(cj), urllib.request.ProxyHandler({}))
    proc = None
    sampler = None
    try:
        proc = cg.popen([RPI_150, "--webserver", "--bind", "127.0.0.1", "--port", str(port),
                         "--project", str(ctx["proj"]), "--no-skills", "--no-prompt-templates",
                         "--no-context-files"],
                        cwd=str(ctx["proj"]), env=env, stdin=subprocess.DEVNULL,
                        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        sampler = TreeSampler(cg, lambda: proc.pid if proc else None)
        sampler.start()
        end = time.time() + 30
        while time.time() < end:
            try:
                r = urllib.request.Request(addr + "/api/v1/health")
                r.add_header("x-rpi-web", "1")
                r.add_header("Origin", addr)
                with opener.open(r, timeout=2) as resp:
                    if resp.status == 200:
                        break
            except Exception:
                pass
            time.sleep(0.25)
        time.sleep(4.0)
        st = _idle_stats(sampler)
        out = _idle_out(label, "rpi-web", st.get("tree_rss_mib"), st.get("tree_anon_mib"),
                        st.get("cg_peak_mib"), st.get("n_procs"),
                        {"mode": mode, "samples": st.get("samples"), "cg_current_mib": st.get("cg_current_mib")})
    except Exception as e:
        out = {"entry": "rpi-web", "label": label, "error": str(e)}
    finally:
        try:
            if proc and proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=6)
                except Exception:
                    proc.kill()
        except Exception:
            pass
        time.sleep(0.3)
        cg.cleanup()
    save(label, out)
    print(f"[{label}] idle rss={out.get('tree_rss_mib')} anon={out.get('tree_anon_mib')} cg={out.get('cg_peak_mib')}", flush=True)
    return out


def idle_rpi_tui(label: str, mode: str = "teleai-noext") -> dict:
    import fcntl
    import pty
    import struct
    import termios
    from drivers.rpi import rpi_flags
    ctx = prep_root(label, mode=mode, episodes=1)
    root = ctx["root"]
    env = clean_env(ctx["adir"], extra={
        "HOME": str(root / "home"), "TERM": "xterm-256color",
        "RPI_CODING_AGENT_DIR": str(ctx["adir"]),
    })
    (root / "home").mkdir(exist_ok=True)
    cg = CgroupV2(label)
    proc = None
    master = None
    try:
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 36, 120, 0, 0))
        proc = cg.popen([RPI_150, "--native-tui"] + rpi_flags(mode), cwd=str(ctx["proj"]), env=env,
                        stdin=slave, stdout=slave, stderr=slave)
        os.close(slave)
        sampler = TreeSampler(cg, lambda: proc.pid if proc else None)
        sampler.start()
        buf = b""
        end = time.time() + 25
        while time.time() < end:
            r, _, _ = select.select([master], [], [], 0.3)
            if r:
                try:
                    buf += os.read(master, 262144)
                except OSError:
                    break
            if b"interactive TUI" in buf:
                break
        time.sleep(4.0)
        st = _idle_stats(sampler)
        out = _idle_out(label, "rpi-tui", st.get("tree_rss_mib"), st.get("tree_anon_mib"),
                        st.get("cg_peak_mib"), st.get("n_procs"),
                        {"mode": mode, "samples": st.get("samples"), "cg_current_mib": st.get("cg_current_mib")})
    except Exception as e:
        out = {"entry": "rpi-tui", "label": label, "error": str(e)}
    finally:
        try:
            if proc and proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except Exception:
                    proc.kill()
        except Exception:
            pass
        try:
            if master is not None:
                os.close(master)
        except Exception:
            pass
        time.sleep(0.3)
        cg.cleanup()
    save(label, out)
    print(f"[{label}] idle rss={out.get('tree_rss_mib')} anon={out.get('tree_anon_mib')} cg={out.get('cg_peak_mib')}", flush=True)
    return out


def idle_workrpi_headless(label: str, mode: str = "teleai-noext") -> dict:
    from drivers.others import WorkRpiHeadless
    svc = WorkRpiHeadless(mode=mode)
    try:
        svc.start(label)
        svc.login()
        time.sleep(4.0)
        svc.sampler.stop()
        time.sleep(0.3)
        st = _idle_stats(svc.sampler)
        out = _idle_out(label, "workrpi-headless", st.get("tree_rss_mib"), st.get("tree_anon_mib"),
                        st.get("cg_peak_mib"), st.get("n_procs"),
                        {"mode": mode, "samples": st.get("samples"), "boot_ms": svc.boot_ms})
    except Exception as e:
        out = {"entry": "workrpi-headless", "label": label, "error": str(e)}
    finally:
        svc.stop()
    save(label, out)
    print(f"[{label}] idle rss={out.get('tree_rss_mib')} anon={out.get('tree_anon_mib')} cg={out.get('cg_peak_mib')}", flush=True)
    return out


def idle_pi_rpc(label: str, mode: str = "teleai-noext") -> dict:
    from drivers.others import _pi_get_state
    ctx = prep_root(label, mode=mode, episodes=1)
    env = clean_env(ctx["adir"])
    env["PI_CODING_AGENT_DIR"] = str(ctx["adir"])
    env["PI_OFFLINE"] = "1"
    cg = CgroupV2(label)
    proc = None
    try:
        argv = [NODE22, PI_1110_CLI, "--mode", "rpc", "--provider", "teleai",
                "--model", "Xing4.1-Preview", "--thinking", "low",
                "--no-extensions", "--no-skills", "--no-prompt-templates", "--no-context-files"]
        proc = cg.popen(argv, cwd=str(ctx["proj"]), env=env, stdin=subprocess.PIPE,
                        stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
        sampler = TreeSampler(cg, lambda: proc.pid if proc else None)
        sampler.start()
        el, _ = _pi_get_state(proc, timeout=30)
        time.sleep(4.0)
        st = _idle_stats(sampler)
        out = _idle_out(label, "pi-rpc", st.get("tree_rss_mib"), st.get("tree_anon_mib"),
                        st.get("cg_peak_mib"), st.get("n_procs"),
                        {"mode": mode, "samples": st.get("samples"),
                         "ready_ms": round((el or 0) * 1000, 1)})
    except Exception as e:
        out = {"entry": "pi-rpc", "label": label, "error": str(e)}
    finally:
        try:
            if proc:
                if proc.stdin:
                    proc.stdin.close()
                if proc.poll() is None:
                    proc.kill()
        except Exception:
            pass
        time.sleep(0.3)
        cg.cleanup()
    save(label, out)
    print(f"[{label}] idle rss={out.get('tree_rss_mib')} anon={out.get('tree_anon_mib')} cg={out.get('cg_peak_mib')}", flush=True)
    return out


def idle_opencode_serve(label: str, mode: str = "teleai-noext") -> dict:
    """opencode CLI server idle (the CLI's own background process model)."""
    from drivers.others import _write_opencode_config
    ctx = prep_root(label, mode=mode, episodes=1)
    root = ctx["root"]
    cfg = root / "oc-cfg"
    _write_opencode_config(cfg)
    bin_dir = root / "bin"
    bin_dir.mkdir(exist_ok=True)
    rg = bin_dir / "rg"
    rg.write_text(f"#!/bin/sh\nexec {BENCH_ROOT}/pyenv/bin/python "
                  f"{BENCH_ROOT}/scripts/rg_shim.py \"$@\"\n")
    rg.chmod(0o755)
    env = clean_env(None, extra={
        "HOME": str(root / "home"), "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(root / "oc-data"), "XDG_CACHE_HOME": str(root / "oc-cache"),
        "XDG_STATE_HOME": str(root / "oc-state"),
        "OPENCODE_DISABLE_AUTOUPDATE": "true", "OPENCODE_DISABLE_MODELS_FETCH": "1",
        "PATH": f"{bin_dir}:{BENCH_ROOT}/node22/bin:" + clean_env()["PATH"],
        "NO_PROXY": "127.0.0.1,localhost",
    })
    (root / "home").mkdir(exist_ok=True)
    port = 4100 + (os.getpid() % 200)
    cg = CgroupV2(label)
    proc = None
    try:
        proc = cg.popen([OPCODE_BIN, "serve", "--port", str(port), "--hostname", "127.0.0.1"],
                        cwd=str(ctx["proj"]), env=env, stdin=subprocess.DEVNULL,
                        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        sampler = TreeSampler(cg, lambda: proc.pid if proc else None)
        sampler.start()
        import urllib.request
        end = time.time() + 30
        while time.time() < end:
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{port}/global/health", timeout=2) as resp:
                    if resp.status == 200:
                        break
            except Exception:
                pass
            time.sleep(0.4)
        time.sleep(4.0)
        st = _idle_stats(sampler)
        out = _idle_out(label, "opencode-serve", st.get("tree_rss_mib"), st.get("tree_anon_mib"),
                        st.get("cg_peak_mib"), st.get("n_procs"),
                        {"mode": mode, "samples": st.get("samples"), "cg_current_mib": st.get("cg_current_mib")})
    except Exception as e:
        out = {"entry": "opencode-serve", "label": label, "error": str(e)}
    finally:
        try:
            if proc and proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=6)
                except Exception:
                    proc.kill()
        except Exception:
            pass
        time.sleep(0.3)
        cg.cleanup()
    save(label, out)
    print(f"[{label}] idle rss={out.get('tree_rss_mib')} anon={out.get('tree_anon_mib')} cg={out.get('cg_peak_mib')}", flush=True)
    return out


def idle_opencode_rune(label: str, mode: str = "teleai-noext", wait_s: float = 12.0) -> dict:
    """Rune desktop idle: GUI + bundled opencode-cli serve, after window & service are up."""
    from drivers.others import RuneDesktop
    r = RuneDesktop(label, mode=mode)
    try:
        r.start()
        # wait until GUI window is mapped
        end = time.time() + 20
        while time.time() < end:
            try:
                out = subprocess.run(["xdotool", "search", "--name", "OpenCode"],
                                     env={"DISPLAY": r.display, "PATH": "/usr/bin:/bin"},
                                     capture_output=True, text=True, timeout=5)
                if out.stdout.strip():
                    break
            except Exception:
                pass
            time.sleep(0.4)
        time.sleep(wait_s)
        r.sampler.stop()
        time.sleep(0.3)
        st = _idle_stats(r.sampler)
        out = _idle_out(label, "opencode-rune", st.get("tree_rss_mib"), st.get("tree_anon_mib"),
                        st.get("cg_peak_mib"), st.get("n_procs"),
                        {"mode": mode, "samples": st.get("samples"), "cg_current_mib": st.get("cg_current_mib")})
    except Exception as e:
        out = {"entry": "opencode-rune", "label": label, "error": str(e)}
    finally:
        r.stop()
    save(label, out)
    print(f"[{label}] idle rss={out.get('tree_rss_mib')} anon={out.get('tree_anon_mib')} cg={out.get('cg_peak_mib')}", flush=True)
    return out


def idle_workrpi_desktop(label: str, mode: str = "teleai-noext") -> dict:
    """Reuse DesktopRun's idle measurement (prepare + launch + 8s settle, no prompt)."""
    from desktop_runner import DesktopRun
    dr = DesktopRun(name=label, prompt=None, mode=mode, task_kind="shop_tdd")
    try:
        raw = dr.run()
        idle = raw.get("idle_mem") or {}
        out = {
            "entry": "workrpi-desktop", "label": label, "idle": True, "mode": mode,
            "launch_s": raw.get("launch_s"), "window_found": raw.get("window_found"),
            "tree_rss_mib": idle.get("tree_rss_initial_mib"),
            "tree_anon_mib": idle.get("tree_anon_initial_mib"),
            "cg_peak_mib": idle.get("cg_peak_mib"),
            "n_procs": idle.get("n_procs_first"),
            "samples": idle.get("samples"),
        }
    except Exception as e:
        out = {"entry": "workrpi-desktop", "label": label, "error": str(e)}
    save(label, out)
    print(f"[{label}] idle rss={out.get('tree_rss_mib')} anon={out.get('tree_anon_mib')} cg={out.get('cg_peak_mib')}", flush=True)
    return out


IDLE_FNS = {
    "rpi-rpc": idle_rpi_rpc,
    "rpi-web": idle_rpi_web,
    "rpi-tui": idle_rpi_tui,
    "workrpi-headless": idle_workrpi_headless,
    "workrpi-desktop": idle_workrpi_desktop,
    "pi-rpc": idle_pi_rpc,
    "opencode-serve": idle_opencode_serve,
    "opencode-rune": idle_opencode_rune,
}


if __name__ == "__main__":
    spec = json.loads(sys.argv[1])
    for s in spec:
        s = dict(s)
        entry = s.pop("entry")
        IDLE_FNS[entry](**s)
