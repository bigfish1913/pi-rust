#!/usr/bin/env python3
"""Shared measurement utilities for rpi / WorkrPi real-task performance evaluation.

Memory layers:
1. Per-process (/proc/<pid>/status + smaps_rollup): VmRSS, VmHWM, RssAnon, RssFile,
   VmSize, Threads, FDs, Private_Dirty, Pss, Pss_Anon, VmSwap, utime/stime jiffies.
2. Process-tree sums following PPID edges from the measured root ONLY (never
   touches unrelated user/system processes).
3. Dedicated cgroup v2 leaf inside a cgroup delegated to the invoking user
   (never a setuid helper; the leaf is created, joined and removed with the
   caller's own credentials) -> kernel-exact memory.peak, memory.current,
   memory.stat (anon/file), cpu.stat (usage/user/system). The Python supervisor
   itself stays OUTSIDE the measured cgroup, so zero supervisor overhead is
   counted.

Secrets (API keys, passwords) are never written into results.
"""
from __future__ import annotations

import json
import os
import pathlib
import shutil
import shlex
import tempfile
import subprocess
import threading
import time
from typing import Any, Callable, Iterable

CLK_TCK = os.sysconf("SC_CLK_TCK")
PAGE_SIZE = os.sysconf("SC_PAGE_SIZE")

# Root of the local benchmark fixtures and results. Override with BENCH_ROOT.
BENCH_ROOT = pathlib.Path(os.environ.get("BENCH_ROOT", pathlib.Path.home() / "rpi-perf-eval")).resolve()

RPI_140 = str(BENCH_ROOT / "bin/rpi-1.4.0")
RPI_150 = str(BENCH_ROOT / "bin/rpi-1.5.0")
RPI_WORK = str(BENCH_ROOT / "workrpi-0.1.79/rpi-work")
WORKRPI_DESKTOP = str(BENCH_ROOT / "workrpi-desktop-0.1.79/WorkrPi")
NODE22 = str(BENCH_ROOT / "node22/bin/node")
PI_1110_CLI = str(BENCH_ROOT / "pi-latest/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js")
USER_MODELS_JSON = str(pathlib.Path.home() / ".rpi/agent/models.json")


def work_dir() -> pathlib.Path:
    """Short, private workspace for temporary provider files and sockets."""
    return pathlib.Path(tempfile.mkdtemp(prefix="rpi-b-"))


def install_rg_shim(bin_dir: pathlib.Path) -> None:
    command = shlex.join([str(BENCH_ROOT / "pyenv/bin/python"),
                          str(pathlib.Path(__file__).resolve().with_name("rg_shim.py"))])
    rg = bin_dir / "rg"
    rg.write_text(f'#!/bin/sh\nexec {command} "$@"\n')
    rg.chmod(0o700)


def load_teleai_provider() -> dict:
    data = json.loads(pathlib.Path(USER_MODELS_JSON).read_text())
    return data["providers"]["teleai"]


def redact(obj: Any) -> Any:
    if isinstance(obj, dict):
        out = {}
        for k, v in obj.items():
            if k.lower() in ("apikey", "api_key", "token", "password", "authorization") or k in ("apiKey",):
                out[k] = "***REDACTED***"
            elif k in ("maxTokens", "maxTokensField", "max_tokens"):
                out[k] = redact(v)
            else:
                out[k] = redact(v)
        return out
    if isinstance(obj, list):
        return [redact(x) for x in obj]
    if isinstance(obj, str) and obj.startswith("sk-") and len(obj) > 15:
        return "sk-***REDACTED***"
    return obj


def make_agent_dir(
    root: pathlib.Path,
    mode: str = "clean",
    model_id: str = "Xing4.1-Preview",
    thinking: str = "low",
) -> pathlib.Path:
    """Create an isolated RPI_CODING_AGENT_DIR.

    mode:
      - 'clean-offline': placeholder anthropic key, no custom providers (official bench style)
      - 'teleai-noext': only teleai provider configured (caller still passes --no-extensions if desired)
      - 'teleai-ext': teleai provider + symlink global extensions into extensions/ (real plugin set)
      - 'user-full': copy user models.json/settings.json + symlink extensions/
    """
    root = pathlib.Path(root)
    root.mkdir(parents=True, exist_ok=True)
    os.chmod(root, 0o700)
    if mode == "clean-offline":
        # Write models.json for anthropic built-in? Official script relies on ANTHROPIC_API_KEY env.
        (root / "settings.json").write_text(json.dumps({"defaultThinkingLevel": "off"}))
        return root

    providers = load_teleai_provider()
    (root / "models.json").write_text(json.dumps({"providers": {"teleai": providers}}, ensure_ascii=False))
    os.chmod(root / "models.json", 0o600)
    settings = {
        "defaultProvider": "teleai",
        "defaultModel": model_id,
        "defaultThinkingLevel": thinking,
        "theme": "dark",
    }
    (root / "settings.json").write_text(json.dumps(settings, indent=2))

    if mode in ("teleai-ext", "user-full"):
        ext_dst = root / "extensions"
        ext_dst.mkdir(exist_ok=True)
        user_ext = pathlib.Path.home() / ".rpi/agent/extensions"
        for so in sorted(user_ext.glob("*.so")):
            dst = ext_dst / so.name
            if not dst.exists():
                dst.symlink_to(so)
        # Also copy native-packages.json so plugin registry is consistent if consulted
        np_src = pathlib.Path.home() / ".rpi/agent/native-packages.json"
        if np_src.exists() and mode == "user-full":
            shutil.copy2(np_src, root / "native-packages.json")
    return root


def read_proc(pid: int) -> dict[str, Any] | None:
    try:
        st = pathlib.Path(f"/proc/{pid}/status").read_text()
    except Exception:
        return None
    kv: dict[str, str] = {}
    for line in st.splitlines():
        if ":" in line:
            k, v = line.split(":", 1)
            kv[k] = v.strip()

    def kib(key: str) -> int:
        v = kv.get(key, "0").split()
        return int(v[0]) * 1024 if v else 0

    out: dict[str, Any] = {
        "pid": pid,
        "rss": kib("VmRSS"),
        "hwm": kib("VmHWM"),
        "anon": kib("RssAnon"),
        "file": kib("RssFile"),
        "shmem": kib("RssShmem"),
        "vmsize": kib("VmSize"),
        "swap": kib("VmSwap"),
        "threads": int(kv.get("Threads", "0").split()[0] or 0),
        "ppid": int(kv.get("PPid", "0")),
    }
    try:
        stat_parts = pathlib.Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        # stat after ')': field 3 is index 0 -> utime is field 14 (index 11), stime field 15 (index 12)
        out["utime_s"] = int(stat_parts[11]) / CLK_TCK
        out["stime_s"] = int(stat_parts[12]) / CLK_TCK
    except Exception:
        out["utime_s"] = 0.0
        out["stime_s"] = 0.0
    try:
        out["fds"] = len(os.listdir(f"/proc/{pid}/fd"))
    except Exception:
        out["fds"] = 0
    try:
        sr = pathlib.Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines()
        sm: dict[str, int] = {}
        for line in sr:
            if ":" in line:
                k, v = line.split(":", 1)
                parts = v.strip().split()
                if parts and parts[0].isdigit():
                    sm[k] = int(parts[0]) * 1024
        out["pss"] = sm.get("Pss", 0)
        out["pss_anon"] = sm.get("Pss_Anon", 0)
        out["private_dirty"] = sm.get("Private_Dirty", 0)
        out["private_clean"] = sm.get("Private_Clean", 0)
    except Exception:
        out["pss"] = None
        out["pss_anon"] = None
        out["private_dirty"] = None
        out["private_clean"] = None
    return out


def children_map() -> dict[int, list[int]]:
    cm: dict[int, list[int]] = {}
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        try:
            txt = pathlib.Path(f"/proc/{entry}/stat").read_text()
            rest = txt.rsplit(")", 1)[1].split()
            ppid = int(rest[1])  # field 4
            cm.setdefault(ppid, []).append(int(entry))
        except Exception:
            continue
    return cm


def descendants(root_pid: int) -> list[int]:
    cm = children_map()
    result = []
    stack = [root_pid]
    seen = set()
    while stack:
        cur = stack.pop()
        if cur in seen:
            continue
        seen.add(cur)
        if pathlib.Path(f"/proc/{cur}").exists():
            result.append(cur)
        stack.extend(cm.get(cur, []))
    return result


def tree_sample(root_pid: int, include_cmd: bool = False) -> dict[str, Any]:
    procs = []
    for pid in descendants(root_pid):
        p = read_proc(pid)
        if p is None:
            continue
        if include_cmd:
            try:
                p["cmd"] = pathlib.Path(f"/proc/{pid}/cmdline").read_bytes().replace(b"\0", b" ").decode()[:160]
                p["exe"] = os.readlink(f"/proc/{pid}/exe")
            except Exception:
                p["cmd"] = ""
                p["exe"] = ""
        procs.append(p)
    # Remove nested child root duplicates? No, each pid appears once.
    totals = {
        "n_procs": len(procs),
        "rss": sum(p["rss"] for p in procs),
        "anon": sum(p["anon"] for p in procs),
        "file": sum(p["file"] for p in procs),
        "vmsize": sum(p["vmsize"] for p in procs),
        "swap": sum(p["swap"] for p in procs),
        "threads": sum(p["threads"] for p in procs),
        "fds": sum(p["fds"] for p in procs),
        "pss": sum(p["pss"] or 0 for p in procs) if all(p["pss"] is not None for p in procs) else None,
        "private_dirty": sum(p["private_dirty"] or 0 for p in procs) if all(p["private_dirty"] is not None for p in procs) else None,
        "cpu_s": round(sum(p["utime_s"] + p["stime_s"] for p in procs), 3),
        "max_proc_hwm": max((p["hwm"] for p in procs), default=0),
    }
    return {"totals": totals, "procs": procs}


class CgroupV2:
    """Dedicated cgroup v2 leaf with exact kernel memory.peak accounting.

    The leaf is created inside a cgroup v2 subtree that is already delegated to
    the invoking user (a writable ancestor of the caller's current cgroup, or
    ``BENCH_CGROUP_ROOT``). No setuid helper and no sudo are involved: the leaf
    is created, populated and removed with the caller's own credentials.
    """

    @classmethod
    def _can_host_leaf(cls, base: pathlib.Path) -> bool:
        """True when `base` is writable and children of it get the memory controller."""
        try:
            if not base.is_dir() or not os.access(base, os.W_OK | os.X_OK):
                return False
            if not (base / "cgroup.procs").exists():
                return False
            controllers = (base / "cgroup.controllers").read_text().split()
            subtree = (base / "cgroup.subtree_control").read_text().split()
        except OSError:
            return False
        return "memory" in controllers and "memory" in subtree

    @classmethod
    def _find_base(cls, explicit: str | None = None) -> pathlib.Path:
        if explicit:
            base = pathlib.Path(explicit).resolve()
            if not cls._can_host_leaf(base):
                raise RuntimeError(
                    f"BENCH_CGROUP_ROOT must be a writable cgroup v2 directory whose "
                    f"children get the memory controller (memory in cgroup.controllers "
                    f"and cgroup.subtree_control): {base}")
            return base
        if cls.BASE_OVERRIDE is not None:
            return cls.BASE_OVERRIDE
        try:
            rel = pathlib.Path("/proc/self/cgroup").read_text().strip().split("::", 1)[1]
        except Exception:
            rel = "/"
        here = pathlib.Path("/sys/fs/cgroup") / rel.lstrip("/")
        while True:
            if cls._can_host_leaf(here):
                return here
            if here == pathlib.Path("/sys/fs/cgroup") or here.parent == here:
                break
            here = here.parent
        raise RuntimeError(
            "no writable cgroup v2 subtree with the memory controller delegated to this user; "
            "run inside a delegated cgroup (for example a user slice/scope that enables "
            "memory in cgroup.subtree_control) or set BENCH_CGROUP_ROOT")

    BASE_OVERRIDE: pathlib.Path | None = None

    def __init__(self, name: str):
        self.name = "".join(c if c.isalnum() or c in "-_" else "_" for c in name)[:80]
        base = self._find_base(os.environ.get("BENCH_CGROUP_ROOT"))
        self.path = base / f"{self.name}-{os.getpid()}-{int(time.time()*1000)}"
        self.path.mkdir()
        if not (self.path / "memory.peak").exists():
            try:
                self.path.rmdir()
            except OSError:
                pass
            raise RuntimeError(
                f"created cgroup leaf {self.path} does not expose memory.peak; "
                "the parent must enable the memory controller in cgroup.subtree_control")
        self.enabled = False

    def popen(self, argv: list[str], **kwargs) -> subprocess.Popen:
        """Spawn argv placed directly in this leaf cgroup with same PID (no wrapper procs).

        The shell writes its own PID into this leaf's cgroup.procs and execs the
        target, so the resulting process keeps its PID and there is no wrapper
        process left in the tree. Runs with the caller's own privileges.
        """
        self.enabled = True
        procs = str(self.path / "cgroup.procs")
        # A rejected move must never launch an unmeasured workload.
        wrapped = ["/bin/sh", "-c", 'echo $$ > "$1" || exit 125; shift; exec "$@"', "sh", procs] + list(argv)
        return subprocess.Popen(wrapped, **kwargs)

    def read(self) -> dict[str, Any]:
        # All these files are 0444 in 0755 dirs: read directly with zero subprocess overhead.
        out: dict[str, Any] = {"memory.current": None, "memory.peak": None,
                              "memory.stat.anon": None, "memory.stat.file": None,
                              "cpu.usage_usec": None, "cpu.user_usec": None, "cpu.system_usec": None,
                              "procs": []}
        try:
            out["memory.current"] = int((self.path / "memory.current").read_text().strip())
            out["memory.peak"] = int((self.path / "memory.peak").read_text().strip())
            for line in (self.path / "memory.stat").read_text().splitlines():
                k, v = line.split()
                if k in ("anon", "file"):
                    out[f"memory.stat.{k}"] = int(v)
            for line in (self.path / "cpu.stat").read_text().splitlines():
                k, v = line.split()
                if k in ("usage_usec", "user_usec", "system_usec"):
                    out[f"cpu.{k}"] = int(v)
            out["procs"] = [int(x) for x in (self.path / "cgroup.procs").read_text().split()]
        except Exception as e:
            out["error"] = str(e)
        return out

    def cleanup(self):
        # Let the kernel target only this dedicated leaf. A PID read from
        # cgroup.procs can exit and be reused before a userspace kill.
        try:
            (self.path / "cgroup.kill").write_text("1")
        except FileNotFoundError:
            pass  # Older kernels can still remove an already empty leaf.
        for attempt in range(30):
            try:
                self.path.rmdir()
                return
            except FileNotFoundError:
                return
            except OSError:
                if attempt == 29:
                    raise
                time.sleep(0.01)


class TreeMonitor:
    """Background sampler over a root PID's process tree + optional cgroup."""

    def __init__(self, root_pid: int, interval_s: float = 0.2, cgroup: CgroupV2 | None = None, proc_filter: Callable[[str], bool] | None = None):
        self.root_pid = root_pid
        self.interval_s = interval_s
        self.cgroup = cgroup
        self.proc_filter = proc_filter  # if set, only include procs whose exe/cmd matches predicate (e.g. exclude Xvfb)
        self.samples: list[dict[str, Any]] = []
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None

    def _snapshot(self) -> dict[str, Any]:
        s = tree_sample(self.root_pid)
        if self.proc_filter:
            keep = [p for p in s["procs"] if self._match(p["pid"])]
            t = {
                "n_procs": len(keep),
                "rss": sum(p["rss"] for p in keep),
                "anon": sum(p["anon"] for p in keep),
                "vmsize": sum(p["vmsize"] for p in keep),
                "swap": sum(p["swap"] for p in keep),
                "threads": sum(p["threads"] for p in keep),
                "fds": sum(p["fds"] for p in keep),
                "pss": sum(p["pss"] or 0 for p in keep) if all(p["pss"] is not None for p in keep) else None,
                "private_dirty": sum(p["private_dirty"] or 0 for p in keep) if all(p["private_dirty"] is not None for p in keep) else None,
                "cpu_s": round(sum(p["utime_s"] + p["stime_s"] for p in keep), 3),
                "max_proc_hwm": max((p["hwm"] for p in keep), default=0),
            }
            s = {"totals": t, "procs": keep}
        row = {"t": time.monotonic(), "wall": time.time(), "tree": s["totals"]}
        if self.cgroup is not None:
            c = self.cgroup.read()
            row["cg"] = {k: c.get(k) for k in ("memory.current", "memory.peak", "memory.stat.anon", "memory.stat.file", "cpu.usage_usec")}
        return row

    def _match(self, pid: int) -> bool:
        try:
            exe = os.readlink(f"/proc/{pid}/exe")
            cmd = pathlib.Path(f"/proc/{pid}/cmdline").read_bytes().replace(b"\0", b" ").decode()
        except Exception:
            return False
        return bool(self.proc_filter(exe + "\n" + cmd))

    def mark(self, label: str, extra: dict[str, Any] | None = None) -> dict[str, Any]:
        row = self._snapshot()
        row["mark"] = label
        if extra:
            row["extra"] = extra
        # detailed per-process at marks
        tree = tree_sample(self.root_pid, include_cmd=True)
        if self.proc_filter:
            tree["procs"] = [p for p in tree["procs"] if self._match(p["pid"])]
        row["procs_detail"] = [
            {k: p.get(k) for k in ("pid", "rss", "anon", "hwm", "pss", "private_dirty", "threads", "fds", "exe", "cmd")}
            for p in tree["procs"]
        ]
        self.samples.append(row)
        return row

    def start(self):
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def _run(self):
        while not self._stop.is_set():
            try:
                self.samples.append(self._snapshot())
            except Exception:
                pass
            self._stop.wait(self.interval_s)

    def stop(self):
        self._stop.set()
        if self._thread:
            self._thread.join(timeout=5)

    def summary(self) -> dict[str, Any]:
        nonmark = [s for s in self.samples if "mark" not in s] or self.samples
        marks = [s for s in self.samples if "mark" in s]
        def peak_of(key_fn):
            vals = [key_fn(s) for s in nonmark if key_fn(s) is not None]
            return max(vals) if vals else 0

        cg_peaks = [s["cg"].get("memory.peak") for s in nonmark + marks if s.get("cg") and s["cg"].get("memory.peak") is not None]
        cg_curr = [s["cg"].get("memory.current") for s in nonmark + marks if s.get("cg") and s["cg"].get("memory.current") is not None]
        last = nonmark[-1]["tree"] if nonmark else {}
        return {
            "interval_s": self.interval_s,
            "n_samples": len(nonmark),
            "sampled_tree_peak_rss_bytes": peak_of(lambda s: s["tree"]["rss"]),
            "sampled_tree_peak_anon_bytes": peak_of(lambda s: s["tree"]["anon"]),
            "sampled_tree_peak_pss_bytes": peak_of(lambda s: s["tree"].get("pss")),
            "sampled_tree_peak_private_dirty_bytes": peak_of(lambda s: s["tree"].get("private_dirty")),
            "max_threads": peak_of(lambda s: s["tree"]["threads"]),
            "max_fds": peak_of(lambda s: s["tree"]["fds"]),
            "max_processes": peak_of(lambda s: s["tree"]["n_procs"]),
            "max_swap_bytes": peak_of(lambda s: s["tree"].get("swap")),
            "cgroup_peak_bytes": max(cg_peaks) if cg_peaks else None,
            "cgroup_current_last_bytes": cg_curr[-1] if cg_curr else None,
            "cgroup_last_anon_bytes": next((s["cg"]["memory.stat.anon"] for s in reversed(nonmark + marks) if s.get("cg") and s["cg"].get("memory.stat.anon") is not None), None),
            "cgroup_last_file_bytes": next((s["cg"]["memory.stat.file"] for s in reversed(nonmark + marks) if s.get("cg") and s["cg"].get("memory.stat.file") is not None), None),
            "last_tree": last,
            "marks": marks,
        }


def mib(b: int | float | None) -> float | None:
    if b is None:
        return None
    return round(b / 1048576, 2)


def median(vals: Iterable[float]) -> float:
    s = sorted(vals)
    n = len(s)
    if n == 0:
        return 0.0
    return s[n // 2] if n % 2 else (s[n // 2 - 1] + s[n // 2]) / 2


def p95(vals: list[float]) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, int(round(0.95 * (len(s) - 1))))
    return s[idx]


def clean_env(agent_dir: str | pathlib.Path | None = None, extra: dict[str, str] | None = None, strip_pi: bool = True) -> dict[str, str]:
    env = {}
    for k, v in os.environ.items():
        if strip_pi and (k.startswith("RPI_") or k.startswith("PI_")):
            continue
        if k in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"):
            continue
        env[k] = v
    env["PATH"] = f"{pathlib.Path.home()}/.cargo/bin:{pathlib.Path.home()}/.local/bin:/usr/local/bin:/usr/bin:/bin"
    env["NO_PROXY"] = "127.0.0.1,localhost"
    env["no_proxy"] = "127.0.0.1,localhost"
    if agent_dir is not None:
        env["RPI_CODING_AGENT_DIR"] = str(agent_dir)
    if extra:
        env.update(extra)
    return env
