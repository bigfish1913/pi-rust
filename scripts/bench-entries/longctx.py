#!/usr/bin/env python3
"""Part C long-context workload runner.

Same task as Part B's long_context: 6 rounds where the agent reads 8 large text
bundles (~400 KB each) into context, then must recall markers without re-reading.
Measures how the entry's memory grows as the conversation context grows.

Supported entries: rpi-rpc, workrpi-headless (the two persistent RPC hosts).
"""
from __future__ import annotations

import json
import pathlib
import sys
import time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from core import work_dir, CgroupV2, RPI_150, clean_env, make_agent_dir, mib  # noqa: E402
from harness import TreeSampler, save  # noqa: E402


def build_longctx(proj: pathlib.Path):
    bundle_dir = proj / "bundles"
    bundle_dir.mkdir(parents=True, exist_ok=True)
    for i in range(8):
        lines = []
        for r in range(2200):
            lines.append(
                f"BUNDLE={i:02d} SEQ={r:04d} STATUS=ok VAL={(r*7919+i*13)%9973} "
                f"NOTE='pipeline stage {i} record {r} checksum {(r*31+i)%65521}'")
        lines.append(f"SPECIAL_MARKER_BUNDLE_{i}=XYZ{i}987")
        (bundle_dir / f"bundle_{i:02d}.txt").write_text("\n".join(lines) + "\n")
    (proj / "markers.json").write_text(json.dumps({f"bundle_{i:02d}.txt": f"XYZ{i}987" for i in range(8)}))


ROUNDS = [[0, 1], [2, 3], [4, 5], [6, 7], [], []]


def round_prompt(bidxs: list[int]) -> str:
    if bidxs:
        files_str = " and ".join(f"`bundles/bundle_{b:02d}.txt`" for b in bidxs)
        return (f"Read ALL contents of {files_str} using your `read` tool (do NOT skim). "
                f"1) Find the exact string `SPECIAL_MARKER_BUNDLE_X=...` line in each file and report its exact value. "
                f"2) For each bundle report how many lines have `VAL=` divisible by 100 (you may run python to count, but read the files first). "
                f"3) Keep answers concise. Do not re-read earlier files unless needed.")
    return ("Without reading any new files, recall and list ALL `SPECIAL_MARKER_BUNDLE_00..07` values you have seen so far "
            "as a single JSON object mapping bundle filename to the marker suffix (e.g. XYZ0987). "
            "Then list 3 patterns in the VAL formula.")


def _rounds_and_verify(send_fn, wait_fn, get_text_fn):
    """Run the 6 rounds and verify marker recall from the final answer."""
    t_all = time.time()
    per_round = []
    final_text = ""
    for bidxs in ROUNDS:
        pr = round_prompt(bidxs)
        t0 = time.time()
        send_fn(pr)
        res = wait_fn()
        per_round.append(round(time.time() - t0, 1))
        if res.get("text"):
            final_text = res["text"]
    text = get_text_fn() or final_text
    hits = sum(1 for i in range(8) if f"XYZ{i}987" in text)
    return {
        "wall_s": round(time.time() - t_all, 1),
        "per_round_s": per_round,
        "markers_recalled": hits,
        "total_markers": 8,
        "success_verified": hits >= 6,
    }


def run_longctx_rpc(label: str, mode: str = "teleai-noext") -> dict:
    from drivers.rpi import RpcSession, rpi_flags
    root = work_dir()
    proj = root / "proj"
    build_longctx(proj)
    adir = root / "agent"
    make_agent_dir(adir, mode=mode, thinking="low")
    env = clean_env(adir)
    argv = [RPI_150, "--mode", "rpc"] + rpi_flags(mode)
    cg = CgroupV2(label)
    sess = RpcSession(argv, proj, env)
    try:
        sess.start(cg)
        sampler = TreeSampler(cg, lambda: sess.proc.pid if sess.proc else None)
        sampler.start()
        sess.wait_ready()

        n_settle = 0

        def send(pr):
            nonlocal n_settle
            with sess.lock:
                n_settle = sum(e.get("type") == "agent_settled" for e in sess.q_events)
            if not sess.request("prompt", {"message": pr}).get("success"):
                raise RuntimeError("long-context prompt rejected")

        def wait():
            # wait until this round settles (new agent_settled appears)
            t0 = time.time()
            while time.time() - t0 < 420:
                with sess.lock:
                    cur = sum(1 for e in sess.q_events if e.get("type") == "agent_settled")
                    if cur > n_settle:
                        return {}
                time.sleep(0.15)
            raise TimeoutError("RPC settlement")

        def latest_text():
            with sess.lock:
                for e in reversed(sess.q_events):
                    if e.get("type") == "message_end":
                        m = e.get("message") or {}
                        if m.get("role") == "assistant":
                            parts = [c.get("text", "") for c in (m.get("content") or [])
                                     if isinstance(c, dict) and c.get("type") == "text"]
                            return "\n".join(parts)
            return ""

        r = _rounds_and_verify(send, wait, latest_text)
        out = {"entry": "rpi-rpc", "label": label, "mode": mode, "workload": "long_context",
               **r, "memory": sampler.summary(), "root_dir": str(root)}
        sampler.stop()
    except Exception as e:
        import traceback
        out = {"entry": "rpi-rpc", "label": label, "error": str(e), "traceback": traceback.format_exc()[-1200:]}
    finally:
        sess.close()
        time.sleep(0.3)
        cg.cleanup()
    save(label, out)
    print(f"[{label}] longctx ok={out.get('success_verified')} wall={out.get('wall_s')}s "
          f"rssMax={out.get('memory',{}).get('tree_rss_max_mib')} cgPeak={out.get('memory',{}).get('cg_peak_mib')}", flush=True)
    return out


def run_longctx_workrpi(label: str, mode: str = "teleai-noext") -> dict:
    from drivers.others import WorkRpiHeadless
    import urllib.request
    svc = WorkRpiHeadless(mode=mode)
    try:
        svc.start(label)
        svc.login()
        # replace project with long-context fixture (svc.start built shop fixture; rebuild)
        proj = svc.proj
        build_longctx(proj)
        p = svc.req("POST", "/api/v1/projects", {"name": f"{label}", "path": str(proj), "initGit": False})
        pid_ = p.get("id") or (p.get("project") or {}).get("id") or p.get("projectId")
        s = svc.req("POST", "/api/v1/sessions", {"projectId": pid_})
        sid = s.get("sessionId") or s.get("id")
        svc.req("POST", f"/api/v1/sessions/{sid}/open", {})

        prior = None

        def send(pr):
            nonlocal prior
            prior = svc.req("GET", f"/api/v1/sessions/{sid}/snapshot", timeout=20).get("latestSettlement")
            svc.req("POST", f"/api/v1/sessions/{sid}/commands", {"type": "prompt", "message": pr})

        def wait():
            t0 = time.time()
            while time.time() - t0 < 420:
                snap = svc.req("GET", f"/api/v1/sessions/{sid}/snapshot", timeout=20)
                ls = snap.get("latestSettlement")
                if snap.get("status") in ("idle", "ready", "settled") and ls and ls != prior:
                    return {"text": (ls.get("finalText") or "") if isinstance(ls, dict) else ""}
                time.sleep(1.0)
            raise TimeoutError("WorkrPi settlement")

        r = _rounds_and_verify(send, wait, lambda: "")
        svc.sampler.stop()
        time.sleep(0.3)
        out = {"entry": "workrpi-headless", "label": label, "mode": mode, "workload": "long_context",
               **r, "memory": svc.sampler.summary(), "root_dir": str(svc.root)}
    except Exception as e:
        import traceback
        out = {"entry": "workrpi-headless", "label": label, "error": str(e), "traceback": traceback.format_exc()[-1200:]}
    finally:
        svc.stop()
    save(label, out)
    print(f"[{label}] longctx ok={out.get('success_verified')} wall={out.get('wall_s')}s "
          f"rssMax={out.get('memory',{}).get('tree_rss_max_mib')} cgPeak={out.get('memory',{}).get('cg_peak_mib')}", flush=True)
    return out


if __name__ == "__main__":
    which = sys.argv[1] if len(sys.argv) > 1 else "rpi-rpc,workrpi-headless"
    for w in which.split(","):
        lbl = f"longctx-{w}"
        if w == "rpi-rpc":
            run_longctx_rpc(lbl)
        elif w == "workrpi-headless":
            run_longctx_workrpi(lbl)
