#!/usr/bin/env python3
"""WorkRPi desktop GUI runner (GPUI on Xvfb + lavapipe) for entry benchmarks.

The whole product process tree (GUI, local-service, host-supervisor, rpi
sessions and tool subprocesses) runs inside one cgroup v2 leaf created with the
caller's own credentials (see core.CgroupV2). Xvfb stays outside the leaf.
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

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from harness import build_stock_fixture  # noqa: E402
from core import (  # noqa: E402
    BENCH_ROOT,
    CgroupV2,
    RPI_150,
    WORKRPI_DESKTOP,
    clean_env,
    descendants,
    load_teleai_provider,
    mib,
    read_proc,
)

BASE = BENCH_ROOT
WORK = pathlib.Path("/tmp/wrpi-b3")
OUT = BASE / "results"
RPI_BIN = RPI_150
DESKTOP = WORKRPI_DESKTOP
PYBIN = str(BASE / "pyenv/bin/python")
WORK.mkdir(parents=True, exist_ok=True)
OUT.mkdir(parents=True, exist_ok=True)


class DesktopRun:
    def __init__(self, name: str, prompt: str | None = None, mode: str = "teleai-noext",
                 keep_s: int = 0, timeout_s: int = 180, task_kind: str = "calc"):
        self.name = name
        # Keep the on-disk path SHORT: WorkrPi's unix sockets fail silently when
        # the root directory name is long (label "main-r1-workrpi-desktop" made
        # new-session creation fail with "新建结果未知" while short labels worked).
        short = "d" + uuid.uuid4().hex[:8]
        self.root = WORK / short
        self.mode = mode
        self.prompt = prompt
        self.keep_s = keep_s
        self.timeout_s = timeout_s
        self.task_kind = task_kind
        self.cg: CgroupV2 | None = None
        self.proc: subprocess.Popen | None = None
        self.cg_peak_samples: list[int] = []
        self.proc_samples: list[dict] = []
        self.xvfb_proc: subprocess.Popen | None = None
        self.display = None
        self._stop = False
        self.baseline_t = 0.0

    def _prepare(self):
        root = self.root
        (root / "home/.rpi/agent").mkdir(parents=True, exist_ok=True)
        (root / "xdg").mkdir(exist_ok=True)
        (root / "proj").mkdir(exist_ok=True)
        # teleai model config (isolated, no global plugins to keep WorkrPi clean)
        provider = load_teleai_provider()
        mj = {"providers": {"teleai": provider}}
        p = root / "home/.rpi/agent/models.json"
        p.write_text(json.dumps(mj, ensure_ascii=False))
        os.chmod(p, 0o600)
        (root / "home/.rpi/agent/settings.json").write_text(json.dumps({
            "defaultProvider": "teleai", "defaultModel": "Xing4.1-Preview",
            "defaultThinkingLevel": "low", "theme": "dark",
        }))
        if self.mode == "teleai-ext":
            # load the same extension set as the other entries' teleai-ext mode
            ext_dst = root / "home/.rpi/agent/extensions"
            ext_dst.mkdir(parents=True, exist_ok=True)
            user_ext = pathlib.Path.home() / ".rpi/agent/extensions"
            for so in sorted(user_ext.glob("*.so")):
                dst = ext_dst / so.name
                if not dst.exists():
                    dst.symlink_to(so)
        # fixture project
        if self.task_kind == "shop_tdd":
            build_stock_fixture(root / "proj")
        else:
            (root / "proj/calc.py").write_text("def add(a, b):\n    return a - b  # BUG\n")
            (root / "proj/test_calc.py").write_text(
                "from calc import add\nassert add(2, 3) == 5, f'got {add(2,3)}'\nprint('TEST PASSED')\n")
        # project registration through headless serve on WorkrPi's default data dir
        data_dir = root / "home/.rpi/workrpi/data/node"
        data_dir.mkdir(parents=True, exist_ok=True)
        (data_dir / "sharing.json").write_text('{"allow_sharing":true}')
        self._register_project(root, data_dir)

    def _register_project(self, root: pathlib.Path, data_dir: pathlib.Path):
        """Pre-register the project via headless serve on the same data dir
        (avoids GTK folder-picker dialogs during GUI driving)."""
        import urllib.request, http.cookiejar
        pw = "prep-pw-" + uuid.uuid4().hex[:8]
        env = clean_env(None, extra={
            "HOME": str(root / "home"), "XDG_DATA_HOME": str(root / "xdg"),
            "XDG_CONFIG_HOME": str(root / "xdg"), "XDG_CACHE_HOME": str(root / "xdg"),
            "RPI_CODING_AGENT_DIR": str(root / "home/.rpi/agent"), "RPI_OFFLINE": "1",
            "RPI_WORK_RPI_BIN": RPI_BIN,
            "RPI_WORK_HTTP_BIND": "127.0.0.1", "RPI_WORK_HTTP_PORT": str(13200 + (os.getpid() % 200)),
            "RPI_WORK_HTTP_PASSWORD": pw, "NO_PROXY": "127.0.0.1,localhost",
        })
        cli = BENCH_ROOT / "workrpi-0.1.79/rpi-work"
        p = subprocess.Popen([str(cli), "serve", "--shutdown-stdin"], env=env,
                             cwd=str(root), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                             stderr=subprocess.PIPE, text=True)
        try:
            info = json.loads(p.stdout.readline())
            addr = info["address"].rstrip("/")
            cj = http.cookiejar.CookieJar()
            op = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(cj),
                                             urllib.request.ProxyHandler({}))
            def req(path, body=None):
                r = urllib.request.Request(
                    addr + "/" + path.lstrip("/"),
                    data=None if body is None else json.dumps(body).encode(),
                    headers={"Content-Type": "application/json", "Origin": addr, "x-rpi-web": "1"},
                    method="POST" if body is not None else "GET")
                with op.open(r, timeout=30) as resp:
                    raw = resp.read()
                    return json.loads(raw) if raw.strip() else None
            req("api/v1/auth", {"password": pw})
            proj = req("api/v1/projects", {"name": "calc-demo", "path": str(root / "proj"), "initGit": False})
            proj_id = (proj or {}).get("id") or ((proj or {}).get("project") or {}).get("id")
            sess = req("api/v1/sessions", {"projectId": proj_id})
            sid = (sess or {}).get("sessionId") or (sess or {}).get("id")
            if sid:
                # mark this session as the last active one, so the GUI restores it
                # (and thereby starts its host-supervisor + rpi local host) at startup
                lm = data_dir / "rpc/last-user-message.json"
                lm.parent.mkdir(parents=True, exist_ok=True)
                lm.write_text(json.dumps({sid: int(time.time() * 1000)}))
        finally:
            try:
                p.stdin.close()
                p.wait(timeout=15)
            except Exception:
                p.kill()

    def _start_xvfb(self):
        # pick a free display
        for d in range(99, 120):
            if not pathlib.Path(f"/tmp/.X{d}-lock").exists():
                self.display = f":{d}"
                break
        self.xvfb_proc = subprocess.Popen(
            ["Xvfb", self.display, "-screen", "0", "1440x900x24", "-nolisten", "tcp"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(1.0)

    def _sample(self):
        while not self._stop:
            try:
                if self.proc:
                    t0 = time.monotonic()
                    procs = []
                    seen = set()
                    for pid in [self.proc.pid] + descendants(self.proc.pid):
                        if pid in seen:
                            continue
                        seen.add(pid)
                        p = read_proc(pid)
                        if p:
                            try:
                                cmd = pathlib.Path(f"/proc/{pid}/cmdline").read_bytes().replace(b"\0", b" ").decode()[:120]
                            except Exception:
                                cmd = ""
                            procs.append({"pid": pid, "rss": p["rss"], "anon": p["anon"],
                                          "hwm": p.get("hwm", 0), "threads": p.get("threads", 0),
                                          "fds": p.get("fds", 0), "cmd": cmd})
                    st = self.cg.read() if self.cg else {}
                    self.proc_samples.append({
                        "t": time.time(),
                        "n_procs": len(procs),
                        "tree_rss": sum(p["rss"] for p in procs),
                        "tree_anon": sum(p["anon"] for p in procs),
                        "tree_hwm_max": max((p["hwm"] for p in procs), default=0),
                        "max_threads": sum(p["threads"] for p in procs),
                        "max_fds": sum(p["fds"] for p in procs),
                        "cg_peak": st.get("memory.peak"),
                        "cg_current": st.get("memory.current"),
                        "procs": procs,
                    })
            except Exception:
                pass
            time.sleep(0.2)

    def run(self) -> dict:
        self._prepare()
        self._start_xvfb()
        try:
            root = self.root
            env = clean_env(None, extra={
                "DISPLAY": self.display,
                "HOME": str(root / "home"), "XDG_CACHE_HOME": str(root / "xdg"),
                "XDG_CONFIG_HOME": str(root / "xdg"), "XDG_DATA_HOME": str(root / "xdg"),
                "PATH": str(pathlib.Path.home() / ".cargo/bin") + ":" + str(pathlib.Path.home() / ".local/bin") + ":/usr/bin:/bin",
                "RPI_CODING_AGENT_DIR": str(root / "home/.rpi/agent"),
                "VK_ICD_FILENAMES": "/usr/share/vulkan/icd.d/lvp_icd.json",
                "LIBGL_ALWAYS_SOFTWARE": "1",
                "RPI_WORK_RPI_BIN": RPI_BIN,
                "NO_PROXY": "127.0.0.1,localhost",
            })
            self.cg = CgroupV2(f"desk-{self.name}")
            t0 = time.time()
            out_f = open(root / "gui.out.log", "w")
            err_f = open(root / "gui.err.log", "w")
            self.proc = self.cg.popen(
                [DESKTOP], cwd=str(root / "proj"), env=env,
                stdin=subprocess.DEVNULL, stdout=out_f, stderr=err_f)
            th = threading.Thread(target=self._sample, daemon=True)
            th.start()

            wid = None
            deadline = time.time() + 40
            while time.time() < deadline:
                try:
                    out = subprocess.run(["xdotool", "search", "--name", "^WorkrPi$"],
                                         env={"DISPLAY": self.display, "PATH": "/usr/bin:/bin"},
                                         capture_output=True, text=True, timeout=5)
                    ids = [x for x in out.stdout.split() if x.strip()]
                    if ids:
                        wid = ids[0]
                        break
                except Exception:
                    pass
                time.sleep(0.5)
            launch_s = round(time.time() - t0, 1)
            # let GUI finish initial paint / local-service start before the idle baseline
            time.sleep(8.0)
            self.baseline_t = time.time()
            time.sleep(1.5)
            idle_mem = self.summarize(since_t=self.baseline_t)

            task = {"launch_s": launch_s, "window_found": bool(wid), "idle_mem": idle_mem}
            if wid:
                denv = {"DISPLAY": self.display, "PATH": "/usr/bin:/bin"}
                def xdo(*args):
                    subprocess.run(["xdotool", *args], env=denv, capture_output=True, timeout=10)
                xdo("windowmove", wid, "0", "0")
                xdo("windowsize", wid, "1440", "900")
                time.sleep(0.6)
                xdo("windowfocus", wid)
                # dismiss the first-launch changelog modal
                xdo("mousemove", "--window", wid, "1034", "345")
                xdo("click", "1")
                time.sleep(0.6)
                xdo("key", "Escape")
                time.sleep(0.4)

            if self.prompt and wid:
                denv = {"DISPLAY": self.display, "PATH": "/usr/bin:/bin"}
                def xdo2(*args):
                    subprocess.run(["xdotool", *args], env=denv, capture_output=True, timeout=60)
                # open a fresh conversation from the sidebar so the composer is a real session
                xdo2("mousemove", "--window", wid, "90", "98")
                xdo2("click", "1")
                time.sleep(2.0)
                # the new-session dialog asks which directory to use: pick "使用当前项目目录"
                xdo2("mousemove", "--window", wid, "720", "537")
                xdo2("click", "1")
                time.sleep(2.0)
                xdo2("mousemove", "--window", wid, "850", "780")
                xdo2("click", "1")
                time.sleep(0.5)
                xdo2("type", "--window", wid, "--delay", "12", self.prompt)
                time.sleep(1.0)
                t_send = time.time()
                xdo2("key", "--window", wid, "Return")
                # wait for the task to be objectively complete
                fixed_at = None
                end = time.time() + self.timeout_s
                while time.time() < end:
                    if self.task_kind == "shop_tdd":
                        vr = subprocess.run(
                            ["PYBIN", "-m", "pytest", "-q",
                             "tests/test_shop_spec.py"],
                            cwd=str(root / "proj"),
                            env={**os.environ, "PYTHONPATH": str(root / "proj")},
                            capture_output=True, text=True, timeout=30)
                        if vr.returncode == 0:
                            fixed_at = round(time.time() - t_send, 1)
                            break
                    else:
                        if "return a + b" in (root / "proj/calc.py").read_text():
                            fixed_at = round(time.time() - t_send, 1)
                            break
                    time.sleep(1.0)
                task["prompt_sent"] = True
                task["fixed_at_s"] = fixed_at
                time.sleep(2.0)
                # objective verification
                if self.task_kind == "shop_tdd":
                    vr = subprocess.run(
                        ["PYBIN", "-m", "pytest", "-q",
                         "tests/test_shop_spec.py"],
                        cwd=str(root / "proj"),
                        env={**os.environ, "PYTHONPATH": str(root / "proj")},
                        capture_output=True, text=True, timeout=30)
                    task["verify_rc"] = vr.returncode
                    task["verify_out"] = (vr.stdout + vr.stderr).strip().splitlines()[-3:]
                    task["verify_ok"] = vr.returncode == 0
                else:
                    vr = subprocess.run([sys.executable, "test_calc.py"], cwd=str(root / "proj"),
                                        capture_output=True, text=True, timeout=20)
                    task["verify_rc"] = vr.returncode
                    task["verify_out"] = (vr.stdout + vr.stderr).strip()[:200]
                    task["verify_ok"] = vr.returncode == 0 and "TEST PASSED" in vr.stdout
                # screenshot for evidence
                try:
                    subprocess.run(["import", "-display", self.display, "-window", wid,
                                    str(root / "final.png")], capture_output=True, timeout=20)
                except Exception:
                    pass

            time.sleep(2.0)
            task["final_mem"] = self.summarize(since_t=self.baseline_t)
            task["whole_run_mem"] = self.summarize()
            task["root_dir"] = str(self.root)
            (OUT / f"desktop-{self.name}.json").write_text(
                json.dumps(task, ensure_ascii=False, indent=2))
            print(f"[DONE {self.name}] window={bool(wid)} launch={launch_s}s "
                  f"idle_rss={task['idle_mem'].get('tree_rss_initial_mib')}MiB "
                  f"max_rss={task['final_mem'].get('tree_rss_max_mib')}MiB "
                  f"anonMax={task['final_mem'].get('tree_anon_max_mib')}MiB "
                  f"cg_peak={task['final_mem'].get('cg_peak_mib')}MiB "
                  f"verify={task.get('verify_ok')} fixed_at={task.get('fixed_at_s')}s", flush=True)
            return task
        finally:
            self._stop = True
            try:
                if self.proc:
                    self.proc.send_signal(signal.SIGTERM)
                    try:
                        self.proc.wait(timeout=8)
                    except Exception:
                        self.proc.kill()
            except Exception:
                pass
            time.sleep(0.5)
            if self.cg:
                self.cg.cleanup()
            if self.xvfb_proc:
                try:
                    self.xvfb_proc.terminate()
                    self.xvfb_proc.wait(timeout=5)
                except Exception:
                    self.xvfb_proc.kill()

    def summarize(self, since_t: float = 0.0) -> dict:
        ss = [s for s in self.proc_samples
              if s["t"] >= since_t and s["procs"] and s["tree_rss"] > 0
              and all(p["rss"] > 0 for p in s["procs"])]
        if not ss:
            return {"samples": 0}
        worlds = []
        init = ss[0]
        # exclude transient tool children from "WorkrPi product procs" view
        def is_product(p):
            c = p["cmd"]
            return ("WorkrPi" in c) or c.startswith("rpi ") or "__rpi_local_host" in c or "/rpi-1.5.0" in c
        prod_init = [p for p in init["procs"] if is_product(p)]
        last = ss[-1]
        prod_last = [p for p in last["procs"] if is_product(p)]
        max_single = max((p["rss"] for s in ss for p in s["procs"]), default=0)
        return {
            "samples": len(ss),
            "n_procs_first": init["n_procs"],
            "n_procs_max": max(s["n_procs"] for s in ss),
            "tree_rss_initial_mib": round(mib(init["tree_rss"]), 2),
            "tree_rss_max_mib": round(mib(max(s["tree_rss"] for s in ss)), 2),
            "tree_rss_final_mib": round(mib(last["tree_rss"]), 2),
            "tree_anon_initial_mib": round(mib(init["tree_anon"]), 2),
            "tree_anon_max_mib": round(mib(max(s["tree_anon"] for s in ss)), 2),
            "tree_anon_final_mib": round(mib(last["tree_anon"]), 2),
            "product_procs_initial": len(prod_init),
            "product_procs_last": len(prod_last),
            "product_rss_initial_mib": round(mib(sum(p["rss"] for p in prod_init)), 2),
            "product_rss_final_mib": round(mib(sum(p["rss"] for p in prod_last)), 2),
            "product_anon_initial_mib": round(mib(sum(p["anon"] for p in prod_init)), 2),
            "product_anon_final_mib": round(mib(sum(p["anon"] for p in prod_last)), 2),
            "max_single_proc_rss_mib": round(mib(max_single), 2),
            "max_threads": max(s["max_threads"] for s in ss),
            "max_fds": max(s["max_fds"] for s in ss),
            "cg_peak_mib": round(mib(max((s["cg_peak"] or 0) for s in ss)), 2),
            "cg_current_final_mib": round(mib(last["cg_current"] or 0), 2),
            "initial_proc_breakdown": [
                {"cmd": p["cmd"][:90], "rss_mib": round(mib(p["rss"]), 2),
                 "anon_mib": round(mib(p["anon"]), 2)} for p in init["procs"]],
            "final_proc_breakdown": [
                {"cmd": p["cmd"][:90], "rss_mib": round(mib(p["rss"]), 2),
                 "anon_mib": round(mib(p["anon"]), 2)} for p in last["procs"]],
        }
