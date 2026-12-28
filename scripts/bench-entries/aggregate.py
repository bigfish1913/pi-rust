#!/usr/bin/env python3
"""Aggregate Part C results (c-*.json) into one summary JSON for the HTML report.

Rules:
  - main: 3 rounds per entry -> median of wall/RSS/Anon/cgroup (+ min/max range)
  - idle: single sample per persistent entry (steady-state median of last 30%)
  - conc2/conc4: single run per entry per level
  - plugin: single run per entry with teleai-ext (9 plugins loaded)
  - longctx: single run per entry
"""
from __future__ import annotations

import glob
import json
import os
import pathlib
import statistics as st

BASE = pathlib.Path(os.environ.get("BENCH_ROOT", pathlib.Path.home() / "rpi-perf-eval"))
RES = BASE / "results"
OUT = RES / "bench_entries_summary.json"


def load(pattern: str) -> list[dict]:
    out = []
    for f in sorted(glob.glob(str(RES / pattern))):
        try:
            d = json.loads(pathlib.Path(f).read_text())
        except Exception:
            continue
        out.append(d)
    return out


def med(vals):
    v = [x for x in vals if x is not None]
    return round(st.median(v), 2) if v else None


def rng(vals):
    v = [x for x in vals if x is not None]
    return [round(min(v), 2), round(max(v), 2)] if v else None


def mem(d: dict, k: str):
    return (d.get("memory") or {}).get(k)


ENTRY_ORDER = ["rpi-web", "rpi-rpc", "rpi-cli", "rpi-tui",
               "workrpi-headless", "workrpi-desktop",
               "pi-rpc", "opencode-cli", "opencode-rune"]


def aggregate_main():
    by = {e: [] for e in ENTRY_ORDER}
    for d in load("c-main-r*-*.json"):
        e = d.get("entry")
        if e in by:
            by[e].append(d)
    rows = {}
    for e, ds in by.items():
        ds = sorted(ds, key=lambda x: x.get("label", ""))
        rows[e] = {
            "rounds": len(ds),
            "ok_count": sum(1 for d in ds if d.get("success_verified")),
            "wall_s_median": med([d.get("wall_s") for d in ds]),
            "wall_s_range": rng([d.get("wall_s") for d in ds]),
            "rss_mib_median": med([mem(d, "tree_rss_max_mib") for d in ds]),
            "rss_mib_range": rng([mem(d, "tree_rss_max_mib") for d in ds]),
            "anon_mib_median": med([mem(d, "tree_anon_max_mib") for d in ds]),
            "anon_mib_range": rng([mem(d, "tree_anon_max_mib") for d in ds]),
            "cg_mib_median": med([mem(d, "cg_peak_mib") for d in ds]),
            "cg_mib_range": rng([mem(d, "cg_peak_mib") for d in ds]),
            "ready_ms_median": med([d.get("ready_ms") if d.get("ready_ms") is not None
                                    else d.get("boot_ms") if d.get("boot_ms") is not None
                                    else (d.get("launch_s") * 1000 if d.get("launch_s") is not None else None)
                                    for d in ds]),
            "ready_ms_range": rng([d.get("ready_ms") if d.get("ready_ms") is not None
                                   else d.get("boot_ms") if d.get("boot_ms") is not None
                                   else (d.get("launch_s") * 1000 if d.get("launch_s") is not None else None)
                                   for d in ds]),
            "max_procs": max([mem(d, "n_procs_max") or 0 for d in ds], default=None),
            "tools_median": med([(d.get("stats") or {}).get("tool_calls", d.get("tool_calls")) for d in ds]),
            "per_round": [
                {"label": d.get("label"), "ok": d.get("success_verified"),
                 "wall_s": d.get("wall_s"), "rss": mem(d, "tree_rss_max_mib"),
                 "anon": mem(d, "tree_anon_max_mib"), "cg": mem(d, "cg_peak_mib"),
                 "ready_ms": d.get("ready_ms"), "boot_ms": d.get("boot_ms"),
                 "launch_s": d.get("launch_s"), "tools": (d.get("stats") or {}).get("tool_calls", d.get("tool_calls")),
                 "outcome": d.get("outcome")}
                for d in ds
            ],
        }
    return rows


def aggregate_idle():
    rows = {}
    for d in load("c-idle-*.json"):
        e = d.get("entry")
        if e in ("rpi-rpc", "rpi-web", "rpi-tui", "workrpi-headless",
                 "workrpi-desktop", "pi-rpc", "opencode-serve", "opencode-rune"):
            rows[e] = {
                "rss_mib": d.get("tree_rss_mib"), "anon_mib": d.get("tree_anon_mib"),
                "cg_mib": d.get("cg_peak_mib"), "n_procs": d.get("n_procs"),
                "ready_ms": d.get("ready_ms"), "boot_ms": d.get("boot_ms"),
                "samples": d.get("samples"),
            }
    return rows


def aggregate_conc():
    rows: dict = {}
    for d in load("c-conc*-*.json"):
        lbl = d.get("label", "")
        # label: conc<N>-<entry>
        try:
            n = int(lbl.split("-")[0].replace("conc", ""))
        except Exception:
            continue
        e = d.get("entry")
        rows.setdefault(e, {})[str(n)] = {
            "ok": d.get("success_verified"),
            "wall_s": d.get("wall_s"),
            "rss_mib": mem(d, "tree_rss_max_mib"),
            "anon_mib": mem(d, "tree_anon_max_mib"),
            "cg_mib": mem(d, "cg_peak_mib"),
            "n_procs": mem(d, "n_procs_max"),
        }
    return rows


def aggregate_plugins():
    rows = {}
    for d in load("c-plugin-*.json"):
        e = d.get("entry")
        rows[e] = {
            "ok": d.get("success_verified"), "wall_s": d.get("wall_s"),
            "rss_mib": mem(d, "tree_rss_max_mib"),
            "anon_mib": mem(d, "tree_anon_max_mib"),
            "cg_mib": mem(d, "cg_peak_mib"),
            "ready_ms": d.get("ready_ms") or d.get("boot_ms"),
            "tools": (d.get("stats") or {}).get("tool_calls", d.get("tool_calls")),
        }
    return rows


def aggregate_longctx():
    rows = {}
    for d in load("c-longctx-*.json"):
        e = d.get("entry")
        rows[e] = {
            "ok": d.get("success_verified"),
            "wall_s": d.get("wall_s"),
            "markers_recalled": d.get("markers_recalled"),
            "total_markers": d.get("total_markers"),
            "rss_mib": mem(d, "tree_rss_max_mib"),
            "anon_mib": mem(d, "tree_anon_max_mib"),
            "cg_mib": mem(d, "cg_peak_mib"),
            "per_round_s": d.get("per_round_s"),
        }
    return rows



def aggregate_desktop_conc():
    """Desktop concurrency (WorkRPi desktop via desktop host, Rune v2 multi-session)."""
    rows: dict = {}
    for f in sorted(glob.glob(str(RES / "c-dconc*.json"))):
        try:
            d = json.loads(pathlib.Path(f).read_text())
        except Exception:
            continue
        lbl = d.get("label", "")
        # label: dconc<N>-<entry>[-smoke...]
        head = lbl.split("-")[0]
        if not head.startswith("dconc"):
            continue
        try:
            n = int(head.replace("dconc", ""))
        except Exception:
            continue
        e = d.get("entry")
        if not e:
            continue
        rows.setdefault(e, {})[str(n)] = {
            "ok": d.get("success_verified"),
            "wall_s": d.get("wall_s"),
            "rss_mib": mem(d, "tree_rss_max_mib"),
            "anon_mib": mem(d, "tree_anon_max_mib"),
            "cg_mib": mem(d, "cg_peak_mib"),
            "n_procs": mem(d, "n_procs_max"),
            "per_session_wall_s": d.get("per_session_wall_s"),
            "label": lbl,
        }
    return rows


def aggregate_host():
    """rpi local Host mode vs plain RPC (3 rounds each, 1/2/4 sessions) + host idle/seq."""
    out = {"plain": {}, "host": {}, "host_idle": {}, "host_seq": {}, "host_breakdown": {}}
    for kind in ("plain", "host"):
        for e in (1, 2, 4):
            ds = [json.loads(pathlib.Path(f).read_text())
                  for f in sorted(glob.glob(str(RES / f"c-hcmp-{kind}-e{e}-r*.json")))]
            if not ds:
                continue
            out[kind][str(e)] = {
                "rounds": len(ds),
                "ok_count": sum(1 for d in ds if d.get("success_verified")),
                "rss_mib_median": med([mem(d, "tree_rss_max_mib") for d in ds]),
                "rss_mib_range": rng([mem(d, "tree_rss_max_mib") for d in ds]),
                "anon_mib_median": med([mem(d, "tree_anon_max_mib") for d in ds]),
                "cg_mib_median": med([mem(d, "cg_peak_mib") for d in ds]),
                "cg_mib_range": rng([mem(d, "cg_peak_mib") for d in ds]),
                "ready_ms_median": med([d.get("ready_ms") for d in ds]),
                "wall_s_median": med([d.get("wall_s") for d in ds]),
                "n_procs_max": max([mem(d, "n_procs_max") or 0 for d in ds], default=None),
            }
    for f in sorted(glob.glob(str(RES / "c-host-idle-r*.json"))):
        d = json.loads(pathlib.Path(f).read_text())
        out["host_idle"].setdefault("rounds", []).append({
            "rss_mib": mem(d, "tree_rss_max_mib"), "anon_mib": mem(d, "tree_anon_max_mib"),
            "cg_mib": mem(d, "cg_peak_mib"), "n_procs": mem(d, "n_procs_max"),
        })
    hi = out["host_idle"].get("rounds") or []
    if hi:
        out["host_idle"].update({
            "rss_mib": med([x["rss_mib"] for x in hi]),
            "anon_mib": med([x["anon_mib"] for x in hi]),
            "cg_mib": med([x["cg_mib"] for x in hi]),
        })
    for f in sorted(glob.glob(str(RES / "c-hcmp-host-seq*.json"))):
        d = json.loads(pathlib.Path(f).read_text())
        out["host_seq"] = {"ok": d.get("success_verified"),
                           "per_session": d.get("per_session"),
                           "rss_mib": mem(d, "tree_rss_max_mib"),
                           "cg_mib": mem(d, "cg_peak_mib")}
    for e in (1, 4):
        f = RES / f"c-hostbd-e{e}.json"
        if f.exists():
            d = json.loads(f.read_text())
            snap = d.get("peak_snapshot") or {}
            host = [p for p in snap.get("procs", []) if "__rpi_local_host" in p.get("cmd", "")]
            clients = [p for p in snap.get("procs", []) if "--host" in p.get("cmd", "") and "__rpi_local_host" not in p.get("cmd", "")]
            tot = sum(p["rss_mib"] for p in snap.get("procs", []))
            out["host_breakdown"][str(e)] = {
                "host_rss_mib": round(sum(p["rss_mib"] for p in host), 2),
                "clients_rss_mib": round(sum(p["rss_mib"] for p in clients), 2),
                "client_count": len(clients),
                "total_rss_mib": round(tot, 2),
                "host_share_pct": round(100 * sum(p["rss_mib"] for p in host) / tot, 1) if tot else None,
                "cg_peak_mib": d.get("cg_peak_mib"),
            }
    return out

def main():
    RES.mkdir(parents=True, exist_ok=True)
    summary = {
        "generated_at": __import__("datetime").datetime.now().isoformat(timespec="seconds"),
        "entry_order": ENTRY_ORDER,
        "main": aggregate_main(),
        "idle": aggregate_idle(),
        "conc": aggregate_conc(),
        "plugins": aggregate_plugins(),
        "longctx": aggregate_longctx(),
        "desktop_conc": aggregate_desktop_conc(),
        "host": aggregate_host(),
    }
    OUT.write_text(json.dumps(summary, ensure_ascii=False, indent=2))
    print("wrote", OUT)
    # console check
    for e in ENTRY_ORDER:
        r = summary["main"].get(e)
        if r:
            print(f"{e:18} ok {r['ok_count']}/{r['rounds']} wall {r['wall_s_median']}s "
                  f"rss {r['rss_mib_median']} anon {r['anon_mib_median']} cg {r['cg_mib_median']} "
                  f"ready {r['ready_ms_median']} tools {r['tools_median']}")
    print("idle:", json.dumps(summary["idle"], ensure_ascii=False)[:600])
    print("conc:", json.dumps(summary["conc"], ensure_ascii=False)[:800])
    print("plugins:", json.dumps(summary["plugins"], ensure_ascii=False)[:600])
    print("longctx:", json.dumps(summary["longctx"], ensure_ascii=False)[:400])
    print("desktop_conc:", json.dumps(summary["desktop_conc"], ensure_ascii=False)[:600])
    print("host:", json.dumps(summary["host"], ensure_ascii=False)[:900])


if __name__ == "__main__":
    main()
