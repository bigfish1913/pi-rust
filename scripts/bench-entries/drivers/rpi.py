#!/usr/bin/env python3
"""Part C: rpi core entry runners (RPC / CLI -p / TUI / web).

Each runner:
  - creates an isolated fixture (shop_tdd) + isolated agent dir (noext or ext)
  - runs the SAME prompt on teleai/Xing4.1-Preview, thinking=low
  - measures the whole process tree in a dedicated cgroup v2 leaf + 200 ms sampler
  - verifies the fixture with an independent pytest run
"""
from __future__ import annotations

import json
import os
import pathlib
import signal
import subprocess
import sys
import threading
import time
import uuid

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))
from core import CgroupV2, RPI_150  # noqa: E402
from harness import (  # noqa: E402
    PROMPT,
    TreeSampler,
    prep_root,
    save,
    summarize_events,
    verify_shop,
)


def rpi_flags(mode: str) -> list[str]:
    argv = ["--provider", "teleai", "--model", "Xing4.1-Preview", "--thinking", "low"]
    if mode == "teleai-ext":
        argv += ["--no-skills", "--no-prompt-templates", "--no-context-files"]
    else:
        argv += ["--no-extensions", "--no-skills", "--no-prompt-templates", "--no-context-files"]
    return argv


class RpcSession:
    """Minimal JSONL RPC client for rpi --mode rpc."""

    def __init__(self, argv, cwd, env):
        self.argv = argv
        self.cwd = cwd
        self.env = env
        self.proc: subprocess.Popen | None = None
        self.buf = b""
        self.q_events: list[dict] = []
        self.responses: dict[str, dict] = {}
        self.lock = threading.Lock()

    def start(self, cg: CgroupV2):
        self.proc = cg.popen(
            self.argv,
            cwd=str(self.cwd),
            env=self.env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            bufsize=0,
        )
        threading.Thread(target=self._read, daemon=True).start()
        threading.Thread(target=self._err, daemon=True).start()

    def _read(self):
        assert self.proc and self.proc.stdout
        while True:
            try:
                chunk = os.read(self.proc.stdout.fileno(), 65536)
            except Exception:
                break
            if not chunk:
                break
            self.buf += chunk
            while b"\n" in self.buf:
                line, self.buf = self.buf.split(b"\n", 1)
                line = line.strip()
                if not line:
                    continue
                try:
                    o = json.loads(line)
                except Exception:
                    continue
                with self.lock:
                    if o.get("type") == "response" and o.get("id"):
                        self.responses[o["id"]] = o
                    else:
                        self.q_events.append(o)

    def _err(self):
        if self.proc and self.proc.stderr:
            for _ in self.proc.stderr:
                pass

    def request(self, cmd_type, extra=None, timeout=30):
        rid = f"r-{uuid.uuid4().hex[:10]}"
        payload = {"id": rid, "type": cmd_type}
        if extra:
            payload.update(extra)
        self.proc.stdin.write((json.dumps(payload) + "\n").encode())
        self.proc.stdin.flush()
        end = time.time() + timeout
        while time.time() < end:
            with self.lock:
                if rid in self.responses:
                    return self.responses.pop(rid)
            time.sleep(0.01)
        raise TimeoutError(cmd_type)

    def wait_ready(self, timeout=30):
        end = time.time() + timeout
        while time.time() < end:
            with self.lock:
                if any(e.get("type") == "ready" for e in self.q_events):
                    return True
            if self.proc.poll() is not None:
                raise RuntimeError(f"early exit rc={self.proc.returncode}")
            time.sleep(0.02)
        return False

    def prompt_and_wait(self, message, timeout=420):
        self.request("prompt", {"message": message})
        t0 = time.time()
        end = t0 + timeout
        while time.time() < end:
            with self.lock:
                for e in reversed(self.q_events):
                    if e.get("type") == "agent_settled":
                        return {"wall_s": round(time.time() - t0, 1), "events": list(self.q_events)}
            if self.proc.poll() is not None and time.time() - t0 > 3:
                return {"wall_s": round(time.time() - t0, 1), "events": list(self.q_events), "exited": True}
            time.sleep(0.1)
        return {"wall_s": round(time.time() - t0, 1), "events": list(self.q_events), "timeout": True}

    def close(self):
        try:
            if self.proc and self.proc.stdin:
                self.proc.stdin.close()
        except Exception:
            pass
        try:
            if self.proc:
                self.proc.wait(timeout=6)
        except Exception:
            if self.proc:
                self.proc.kill()


def run_rpi_rpc(label: str, mode: str = "teleai-noext", episodes: int = 1) -> dict:
    """One RPC session on `episodes` project copies (episodes>1 = concurrent sessions in separate processes)."""
    ctx = prep_root(label, mode=mode, episodes=episodes)
    env = __import__("core").clean_env(ctx["adir"])
    cg = CgroupV2(label)
    sessions: list[tuple[RpcSession, pathlib.Path]] = []
    results: list[dict | None] = [None] * episodes
    threads: list[threading.Thread] = []
    try:
        t_all = time.time()
        for i in range(episodes):
            argv = [RPI_150, "--mode", "rpc"] + rpi_flags(mode)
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
            results[i] = {
                "wall_s": r["wall_s"],
                "ok": ok,
                "verify_detail": detail,
                "stats": summarize_events(r["events"]),
                "timeout": r.get("timeout", False),
            }

        for i, (s, proj) in enumerate(sessions):
            th = threading.Thread(target=worker, args=(i, s, proj), daemon=True)
            th.start()
            threads.append(th)
        for th in threads:
            th.join(timeout=450)
        wall_all = round(time.time() - t_all, 1)
        time.sleep(0.5)
        sampler.stop()
        time.sleep(0.3)
        mem = sampler.summary()
        stats_totals = {
            "tool_calls": sum((r or {}).get("stats", {}).get("tool_calls", 0) for r in results),
            "assistant_turns": sum((r or {}).get("stats", {}).get("assistant_turns", 0) for r in results),
        }
        out = {
            "entry": "rpi-rpc", "label": label, "mode": mode, "episodes": episodes,
            "binary": RPI_150, "ready_ms": ready_ms,
            "wall_s": wall_all,
            "per_session_wall_s": [(r or {}).get("wall_s") for r in results],
            "success_verified": all((r or {}).get("ok") for r in results),
            "per_session_ok": [(r or {}).get("ok") for r in results],
            "stats": stats_totals,
            "tool_breakdown": [(r or {}).get("stats", {}).get("tool_breakdown") for r in results],
            "memory": mem,
            "root_dir": str(ctx["root"]),
        }
    except Exception as e:
        import traceback
        out = {"entry": "rpi-rpc", "label": label, "error": str(e), "traceback": traceback.format_exc()[-1500:]}
    finally:
        for s, _ in sessions:
            s.close()
        time.sleep(0.3)
        cg.cleanup()
    save(label, out)
    print(f"[{label}] ok={out.get('success_verified')} wall={out.get('wall_s')}s rssMax={out.get('memory',{}).get('tree_rss_max_mib')} "
          f"anonMax={out.get('memory',{}).get('tree_anon_max_mib')} cgPeak={out.get('memory',{}).get('cg_peak_mib')} "
          f"procs={out.get('memory',{}).get('n_procs_max')}", flush=True)
    return out


def run_rpi_cli(label: str, mode: str = "teleai-noext", episodes: int = 1) -> dict:
    """`rpi -p` single-shot; episodes>1 spawns that many concurrent CLI processes."""
    ctx = prep_root(label, mode=mode, episodes=episodes)
    env = __import__("core").clean_env(ctx["adir"])
    cg = CgroupV2(label)
    procs: list[tuple[subprocess.Popen, pathlib.Path]] = []
    results: list[dict | None] = [None] * episodes
    threads: list[threading.Thread] = []
    try:
        t_all = time.time()
        argv0 = [RPI_150, "-p"] + rpi_flags(mode) + [PROMPT]
        for i in range(episodes):
            p = cg.popen(argv0, cwd=str(ctx["projs"][i]), env=env, stdin=subprocess.DEVNULL,
                        stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            procs.append((p, ctx["projs"][i]))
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
                          "rc": p.returncode,
                          "final_text": out_b.decode(errors="replace")[-300:]}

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
        mem = sampler.summary()
        out = {
            "entry": "rpi-cli", "label": label, "mode": mode, "episodes": episodes,
            "binary": RPI_150, "wall_s": wall_all,
            "per_session_wall_s": [(r or {}).get("wall_s") for r in results],
            "success_verified": all((r or {}).get("ok") for r in results),
            "per_session_ok": [(r or {}).get("ok") for r in results],
            "memory": mem, "root_dir": str(ctx["root"]),
        }
    except Exception as e:
        import traceback
        out = {"entry": "rpi-cli", "label": label, "error": str(e), "traceback": traceback.format_exc()[-1500:]}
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


def run_rpi_web(label: str, mode: str = "teleai-noext", episodes: int = 1) -> dict:
    """`rpi --webserver` + 1..N concurrent sessions driven via HTTP API."""
    import http.cookiejar
    import urllib.request

    ctx = prep_root(label, mode=mode, episodes=episodes)
    root = ctx["root"]
    # the web entry needs rpi-web.so visible in the isolated agent dir (like part_b5)
    ext = ctx["adir"] / "extensions"
    ext.mkdir(parents=True, exist_ok=True)
    web_so = ext / "rpi-web.so"
    if not web_so.exists():
        web_so.symlink_to(pathlib.Path.home() / ".rpi/agent/extensions/rpi-web.so")
    port = 3400 + (os.getpid() % 300) + int(uuid.uuid4().hex[:2], 16) % 200
    addr = f"http://127.0.0.1:{port}"
    env = __import__("core").clean_env(ctx["adir"], extra={
        "HOME": str(root / "home"),
        "RPI_CODING_AGENT_DIR": str(ctx["adir"]),
        "NO_PROXY": "127.0.0.1,localhost",
    })
    (root / "home").mkdir(exist_ok=True)
    cg = CgroupV2(label)
    proc = None
    cj = http.cookiejar.CookieJar()
    opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(cj), urllib.request.ProxyHandler({}))

    def req(method, path, body=None, timeout=30):
        data = json.dumps(body).encode() if body is not None else None
        r = urllib.request.Request(addr + path, data=data, method=method)
        r.add_header("x-rpi-web", "1")
        r.add_header("Origin", addr)
        if data is not None:
            r.add_header("Content-Type", "application/json")
        with opener.open(r, timeout=timeout) as resp:
            raw = resp.read()
            return resp.status, (json.loads(raw) if raw.strip() else None)

    try:
        t0 = time.time()
        # --no-extensions would also disable the web server extension (rpi-web.so),
        # so the noext baseline is enforced by having ONLY rpi-web.so in the agent dir.
        proc = cg.popen(
            [RPI_150, "--webserver", "--bind", "127.0.0.1", "--port", str(port),
             "--project", str(ctx["proj"]), "--no-skills", "--no-prompt-templates",
             "--no-context-files"],
            cwd=str(ctx["proj"]), env=env, stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        sampler = TreeSampler(cg, lambda: proc.pid if proc else None)
        sampler.start()
        ready = False
        end = time.time() + 30
        while time.time() < end:
            try:
                st, _ = req("GET", "/api/v1/health", timeout=3)
                if st == 200:
                    ready = True
                    break
            except Exception:
                pass
            time.sleep(0.25)
        ready_ms = round((time.time() - t0) * 1000, 1)
        if not ready:
            raise RuntimeError("web server not ready")
        # N concurrent sessions on the server's registered project (same task, same fixture);
        # one pytest verification after all settle (same design as WorkrPi concurrency).
        sids = []
        for i in range(episodes):
            st, sess = req("POST", "/api/v1/sessions", {"project": str(ctx["proj"])})
            sid = (sess or {}).get("sessionId")
            if not sid:
                raise RuntimeError(f"no sessionId: {str(sess)[:200]}")
            sids.append((sid, ctx["proj"]))
            req("POST", f"/api/v1/sessions/{sid}/commands", {"type": "prompt", "message": PROMPT})
        t_prompt = time.time()
        results: list[dict | None] = [None] * episodes

        def worker(i, sid, proj_i):
            deadline = time.time() + 420
            settled = False
            while time.time() < deadline:
                try:
                    st, snap = req("GET", f"/api/v1/sessions/{sid}/snapshot", timeout=10)
                    if isinstance(snap, dict):
                        ls = snap.get("latestSettlement")
                        if isinstance(ls, dict) and ls.get("type") == "agent_settled":
                            settled = True
                            break
                except Exception:
                    pass
                time.sleep(0.6)
            results[i] = {"settled": settled, "wall_s": round(time.time() - t_prompt, 1)}

        threads = [threading.Thread(target=worker, args=(i, sid, proj_i), daemon=True)
                   for i, (sid, proj_i) in enumerate(sids)]
        for th in threads:
            th.start()
        for th in threads:
            th.join(timeout=450)
        wall = round(time.time() - t_prompt, 1)
        ok, detail = verify_shop(ctx["proj"])
        time.sleep(0.5)
        sampler.stop()
        time.sleep(0.3)
        out = {
            "entry": "rpi-web", "label": label, "mode": mode, "episodes": episodes,
            "binary": RPI_150, "ready_ms": ready_ms, "wall_s": wall,
            "success_verified": ok, "verify_detail": detail,
            "per_session_settled": [(r or {}).get("settled") for r in results],
            "per_session_wall_s": [(r or {}).get("wall_s") for r in results],
            "memory": sampler.summary(), "root_dir": str(root),
        }
    except Exception as e:
        import traceback
        out = {"entry": "rpi-web", "label": label, "error": str(e), "traceback": traceback.format_exc()[-1500:]}
    finally:
        try:
            if proc and proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=8)
                except Exception:
                    proc.kill()
        except Exception:
            pass
        time.sleep(0.3)
        cg.cleanup()
    save(label, out)
    print(f"[{label}] ok={out.get('success_verified')} wall={out.get('wall_s')}s rssMax={out.get('memory',{}).get('tree_rss_max_mib')} "
          f"anonMax={out.get('memory',{}).get('tree_anon_max_mib')} cgPeak={out.get('memory',{}).get('cg_peak_mib')}", flush=True)
    return out


def run_rpi_tui(label: str, mode: str = "teleai-noext", episodes: int = 1) -> dict:
    """Real `rpi --native-tui` driven through a PTY inside the measured cgroup (tmux escapes cgroup)."""
    import fcntl
    import pty
    import re
    import select
    import struct
    import termios

    ctx = prep_root(label, mode=mode, episodes=1)
    root = ctx["root"]
    env = __import__("core").clean_env(ctx["adir"], extra={
        "HOME": str(root / "home"), "TERM": "xterm-256color",
        "RPI_CODING_AGENT_DIR": str(ctx["adir"]),
    })
    (root / "home").mkdir(exist_ok=True)
    argv = [RPI_150, "--native-tui"] + rpi_flags(mode)
    cg = CgroupV2(label)
    master = None
    proc = None
    out: dict = {"entry": "rpi-tui", "label": label, "mode": mode, "binary": RPI_150,
                 "root_dir": str(root)}
    try:
        t0 = time.time()
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 36, 120, 0, 0))
        proc = cg.popen(argv, cwd=str(ctx["proj"]), env=env, stdin=slave, stdout=slave, stderr=slave)
        os.close(slave)
        sampler = TreeSampler(cg, lambda: proc.pid if proc else None)
        sampler.start()
        buf = b""
        end = time.time() + 30
        ready = False
        while time.time() < end:
            r, _, _ = select.select([master], [], [], 0.3)
            if r:
                try:
                    buf += os.read(master, 262144)
                except OSError:
                    break
            if b"interactive TUI" in buf:
                ready = True
                break
        ready_ms = round((time.time() - t0) * 1000, 1)
        t_send = time.time()
        os.write(master, PROMPT.encode() + b"\r")
        ok = False
        detail = []
        end = time.time() + 420
        while time.time() < end:
            r, _, _ = select.select([master], [], [], 0.5)
            if r:
                try:
                    buf += os.read(master, 262144)
                except OSError:
                    break
            if time.time() - t_send > 4:
                ok, detail = verify_shop(ctx["proj"])
                if ok:
                    break
        wall = round(time.time() - t_send, 1)
        time.sleep(1.0)
        ok, detail = verify_shop(ctx["proj"])
        text = re.sub(rb"\x1b\[[0-9;?]*[a-zA-Z]", b"", buf).decode(errors="replace")
        out.update({
            "ready_ms": ready_ms, "ready": ready, "wall_s": wall,
            "success_verified": ok, "verify_detail": detail,
            "screen_tail": text[-800:],
            "memory": sampler.summary(),
        })
        sampler.stop()
    except Exception as e:
        import traceback
        out["error"] = str(e)
        out["traceback"] = traceback.format_exc()[-1500:]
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
    print(f"[{label}] ok={out.get('success_verified')} wall={out.get('wall_s')}s rssMax={out.get('memory',{}).get('tree_rss_max_mib')} "
          f"anonMax={out.get('memory',{}).get('tree_anon_max_mib')} cgPeak={out.get('memory',{}).get('cg_peak_mib')}", flush=True)
    return out


if __name__ == "__main__":
    spec = json.loads(sys.argv[1])
    for s in spec:
        s = dict(s)
        entry = s.pop("entry")
        fn = {"rpc": run_rpi_rpc, "cli": run_rpi_cli, "web": run_rpi_web, "tui": run_rpi_tui}[entry]
        fn(**s)
