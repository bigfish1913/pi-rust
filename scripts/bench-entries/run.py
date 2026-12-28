#!/usr/bin/env python3
"""Part C experiment driver: runs the full matrix (or selected phases).

Phases
------
main      : same shop_tdd task, R rounds, all 9 entries (no-plugin baseline)
idle      : idle power-on baseline for persistent entries
conc      : concurrency 2 and 4 for multi-session entries
plugin    : teleai-ext (9 plugins loaded) for the rpi ecosystem entries
longctx   : long-context workload for representative entries

Results are written per run to results/c-<label>.json and can be aggregated
later by aggregate.py and report.py.
"""
from __future__ import annotations

import json
import pathlib
import sys
import time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import drivers.rpi as R  # noqa: E402
import drivers.others as O  # noqa: E402
import idle as I  # noqa: E402
from harness import OUT  # noqa: E402

RUNNERS = {
    "rpi-rpc": R.run_rpi_rpc,
    "rpi-cli": R.run_rpi_cli,
    "rpi-tui": R.run_rpi_tui,
    "rpi-web": R.run_rpi_web,
    "workrpi-headless": O.run_workrpi_headless,
    "workrpi-desktop": O.run_workrpi_desktop,
    "pi-rpc": O.run_pi_rpc,
    "opencode-cli": O.run_opencode_cli,
    "opencode-rune": O.run_opencode_rune,
}

ALL_ENTRIES = ["rpi-web", "rpi-rpc", "rpi-cli", "rpi-tui",
               "workrpi-headless", "workrpi-desktop",
               "pi-rpc", "opencode-cli", "opencode-rune"]

# desktop apps are single-window products; concurrency is measured only for
# entries that natively host multiple sessions or processes
CONC_ENTRIES = ["rpi-web", "rpi-rpc", "rpi-cli", "workrpi-headless", "pi-rpc", "opencode-cli"]

PLUGIN_ENTRIES = ["rpi-web", "rpi-rpc", "rpi-cli", "rpi-tui",
                  "workrpi-headless", "workrpi-desktop"]

IDLE_ENTRIES = ["rpi-rpc", "rpi-web", "rpi-tui", "workrpi-headless",
                "workrpi-desktop", "pi-rpc", "opencode-serve", "opencode-rune"]

LONGCTX_ENTRIES = ["rpi-rpc", "workrpi-headless"]


def run_main(rounds: int = 3, entries=None):
    entries = entries or ALL_ENTRIES
    for r in range(1, rounds + 1):
        for e in entries:
            label = f"main-r{r}-{e}"
            RUNNERS[e](label=label, mode="teleai-noext")


def run_idle(entries=None):
    for e in entries or IDLE_ENTRIES:
        I.IDLE_FNS[e](label=f"idle-{e}", mode="teleai-noext")


def run_conc(levels=(2, 4), entries=None):
    for n in levels:
        for e in entries or CONC_ENTRIES:
            label = f"conc{n}-{e}"
            RUNNERS[e](label=label, mode="teleai-noext", episodes=n)


def run_plugin(entries=None):
    for e in entries or PLUGIN_ENTRIES:
        label = f"plugin-{e}"
        RUNNERS[e](label=label, mode="teleai-ext")


if __name__ == "__main__":
    if len(sys.argv) < 2 or sys.argv[1] in ("-h", "--help"):
        print(__doc__)
        raise SystemExit(0)
    phase = sys.argv[1]
    extra = sys.argv[2] if len(sys.argv) > 2 else None
    t0 = time.time()
    if phase == "main":
        entries = extra.split(",") if extra else None
        run_main(rounds=3, entries=entries)
    elif phase == "main-r":
        entries = extra.split(",") if extra else []
        run_main(rounds=3, entries=entries)
    elif phase == "idle":
        entries = extra.split(",") if extra else None
        run_idle(entries)
    elif phase == "conc":
        levels = tuple(int(x) for x in extra.split(",")) if extra else (2, 4)
        run_conc(levels=levels)
    elif phase == "conc-entries":
        entries = extra.split(",") if extra else None
        run_conc(levels=(2, 4), entries=entries)
    elif phase == "longctx":
        from longctx import run_longctx_rpc, run_longctx_workrpi
        runners = {"rpi-rpc": run_longctx_rpc, "workrpi-headless": run_longctx_workrpi}
        for entry in extra.split(",") if extra else LONGCTX_ENTRIES:
            runners[entry](label=f"longctx-{entry}")
    elif phase == "plugin":
        entries = extra.split(",") if extra else None
        run_plugin(entries)
    else:
        raise SystemExit(f"unknown phase {phase}")
    print(f"phase {phase} done in {time.time() - t0:.0f}s", flush=True)
