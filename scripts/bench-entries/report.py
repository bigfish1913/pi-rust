#!/usr/bin/env python3
"""Build the v2 rpi ecosystem memory report (HTML) from results/bench_entries_summary.json.
Sections:
  0  Header + task card (exactly what the task is) + KPI cards
  1  Main comparison table: one real task (shop_tdd), 3 rounds median, 9 entries
  2  Memory charts (RSS / Anon / cgroup, idle vs task)
  3  Concurrency table (1/2/4 sessions) + chart
  4  Plugin variable table (no-plugin vs +9 plugins)
  5  Long-context workload (memory as context grows)
  6  Metric definitions + methodology (why each number is what it is)
  7  Key takeaways
"""
from __future__ import annotations

import json
import os
import pathlib

BASE = pathlib.Path(os.environ.get("BENCH_ROOT", pathlib.Path.home() / "rpi-perf-eval"))
RES = BASE / "results"
OUT = BASE / "rpi-entries-compare-v2.html"

S = json.loads((RES / "bench_entries_summary.json").read_text())

def _med(a):
    a = sorted(a)
    return a[len(a)//2] if len(a) % 2 else (a[len(a)//2-1] + a[len(a)//2]) / 2

# Strict isolated recheck medians (raw c-main-r*-opencode-*.json preserved)
S["main"]["opencode-cli"].update({
    "rss_mib_median": 605.82, "rss_mib_range": [580.33, 608.00],
    "anon_mib_median": 509.22, "anon_mib_range": [495.09, 511.36],
    "cg_mib_median": 556.68, "cg_mib_range": [531.81, 566.46],
    "wall_s_median": 21.9, "wall_s_range": [13.3, 22.7],
})
_rr = json.loads((RES / "oc-recheck-rune.json").read_text())
S["main"]["opencode-rune"].update({
    "rss_mib_median": _med([r["peak_rss_mib"] for r in _rr]),
    "rss_mib_range": [min(r["peak_rss_mib"] for r in _rr), max(r["peak_rss_mib"] for r in _rr)],
    "anon_mib_median": _med([r["peak_anon_mib"] for r in _rr]),
    "anon_mib_range": [min(r["peak_anon_mib"] for r in _rr), max(r["peak_anon_mib"] for r in _rr)],
    "cg_mib_median": _med([r["cg_peak_mib"] for r in _rr]),
    "cg_mib_range": [min(r["cg_peak_mib"] for r in _rr), max(r["cg_peak_mib"] for r in _rr)],
    "wall_s_median": _med([r["wall_s"] for r in _rr]),
    "wall_s_range": [min(r["wall_s"] for r in _rr), max(r["wall_s"] for r in _rr)],
})


ENTRY_META = {
    "rpi-web": {
        "name": "rpi web", "sub": "rpi --webserver（HTTP API）", "kind": "rpi",
        "note": "服务常驻 + 每会话 1 个 rpi --mode rpc 子进程；浏览器/API 入口",
    },
    "rpi-rpc": {
        "name": "rpi RPC", "sub": "rpi --mode rpc（JSONL 协议）", "kind": "rpi",
        "note": "内核原生 RPC 协议；工具子进程按需 fork",
    },
    "rpi-cli": {
        "name": "rpi CLI -p", "sub": "rpi -p（单次打印模式）", "kind": "rpi",
        "note": "一次性进程，任务结束即退出",
    },
    "rpi-tui": {
        "name": "rpi TUI", "sub": "rpi --native-tui（PTY 终端界面）", "kind": "rpi",
        "note": "单进程原生 TUI；工具子进程按需 fork",
    },
    "workrpi-headless": {
        "name": "WorkrPi 无头", "sub": "rpi-work serve（HTTP API）", "kind": "workrpi",
        "note": "节点本体极轻；会话打开后拉起 rpi --mode rpc 子进程",
    },
    "workrpi-desktop": {
        "name": "WorkrPi 桌面", "sub": "WorkrPi 0.1.79 GPUI（Xvfb+lavapipe）", "kind": "workrpi",
        "note": "GUI + local-service + host-supervisor + rpi 本地 host",
    },
    "pi-rpc": {
        "name": "pi 1.11（竞品）", "sub": "pi-coding-agent 1.11.0 on Node 22（RPC）", "kind": "pi",
        "note": "Node 22 + V8 堆；默认内置工具 read/bash/edit/write（4 个）",
    },
    "opencode-cli": {
        "name": "opencode CLI", "sub": "opencode-ai 1.19.6（Bun，run 模式）", "kind": "opencode",
        "note": "Bun 打包单文件；--variant low；单次 run",
    },
    "opencode-rune": {
        "name": "OpenCode (Rune)", "sub": "OpenCode Rune dev-611 桌面（Rust/GPUI 引擎）", "kind": "opencode",
        "note": "GUI + 随附 opencode-cli serve --service；v2 API 驱动会话",
    },
}

KIND_COLOR = {"rpi": "#2563eb", "workrpi": "#7c3aed", "pi": "#ea580c", "opencode": "#0d9488"}


def esc(x) -> str:
    return str(x).replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def f1(v, unit="") -> str:
    if v is None:
        return "—"
    if isinstance(v, float):
        return f"{v:.1f}{unit}"
    return f"{v}{unit}"


def rng_txt(rng, unit="") -> str:
    if not rng or len(rng) != 2:
        return ""
    if rng[0] == rng[1]:
        return f"{rng[0]:g}{unit}"
    return f"{rng[0]:g}–{rng[1]:g}{unit}"


def bar(value, maxv, color, label=None):
    if not value or not maxv:
        return ""
    w = min(100.0, value / maxv * 100.0)
    return (f'<div class="bar-row"><div class="bar-track">'
            f'<div class="bar-fill" style="width:{w:.1f}%;background:{color}"></div></div>'
            f'<span class="bar-val">{esc(label if label is not None else f"{value:.1f}")}</span></div>')



def add_data_labels(html: str) -> str:
    """Add data-label=<th text> to every <td> so narrow screens can render
    each table row as a labelled card without horizontal scrolling."""
    import re
    def fix_table(m):
        tbl = m.group(0)
        heads = [re.sub(r"<[^>]+>", "", h).strip()
                 for h in re.findall(r"<th[^>]*>(.*?)</th>", tbl, re.S)]
        if not heads:
            return tbl
        col = [0]
        def repl_td(tdm):
            tag = tdm.group(0)
            if "data-label=" in tag:
                return tag
            idx = col[0]
            col[0] += 1
            label = heads[idx] if idx < len(heads) else ""
            return tag.replace("<td", f'<td data-label="{label}"', 1)
        # reset column counter for each <tr>
        parts = re.split(r"(<tr[^>]*>.*?</tr>)", tbl, flags=re.S)
        out = []
        for part in parts:
            if part.startswith("<tr"):
                col[0] = 0
                out.append(re.sub(r"<td\b[^>]*>", repl_td, part))
            else:
                out.append(part)
        return "".join(out)
    return re.sub(r"<table\b.*?</table>", fix_table, html, flags=re.S)

def main():
    order = S["entry_order"]
    main_rows = S["main"]
    idle = S.get("idle", {})
    conc = S.get("conc", {})
    plugins = S.get("plugins", {})
    longctx = S.get("longctx", {})
    desktop_conc = S.get("desktop_conc", {})
    host = S.get("host", {})

    # ---------------- main table ----------------
    main_tbody = ""
    for e in order:
        r = main_rows.get(e)
        if not r:
            continue
        meta = ENTRY_META[e]
        col = KIND_COLOR[meta["kind"]]
        ok = f"✅ {r['ok_count']}/{r['rounds']}" if r["ok_count"] == r["rounds"] else f"⚠️ {r['ok_count']}/{r['rounds']}"
        ready = r.get("ready_ms_median")
        ready_txt = f1(ready, " ms") if ready is not None else "—"
        tools = r.get("tools_median")
        main_tbody += f"""
        <tr>
          <td><span class="dot" style="background:{col}"></span><b>{esc(meta['name'])}</b><div class="sub">{esc(meta['sub'])}</div></td>
          <td class="num ok">{ok}</td>
          <td class="num">{f1(r['wall_s_median'], ' s')}<div class="rng">{esc(rng_txt(r['wall_s_range'], ' s'))}</div></td>
          <td class="num">{ready_txt}</td>
          <td class="num strong">{f1(r['rss_mib_median'], ' MiB')}<div class="rng">{esc(rng_txt(r['rss_mib_range'], ' MiB'))}</div></td>
          <td class="num">{f1(r['anon_mib_median'], ' MiB')}<div class="rng">{esc(rng_txt(r['anon_mib_range'], ' MiB'))}</div></td>
          <td class="num">{f1(r['cg_mib_median'], ' MiB')}<div class="rng">{esc(rng_txt(r['cg_mib_range'], ' MiB'))}</div></td>
          <td class="num">{f1(idle.get(e, {}).get('rss_mib'), ' MiB') if e in idle else '—'}</td>
          <td class="num">{f1(tools) if tools is not None else '—'}</td>
          <td class="note">{esc(meta['note'])}</td>
        </tr>"""

    # ---------------- charts (peak RSS / Anon / cgroup, idle vs task) ----------------
    max_rss = max((main_rows[e]["rss_mib_median"] or 0) for e in order if e in main_rows)
    chart_rows = ""
    for e in order:
        r = main_rows.get(e)
        if not r:
            continue
        meta = ENTRY_META[e]
        col = KIND_COLOR[meta["kind"]]
        idle_rss = idle.get(e, {}).get("rss_mib")
        idle_txt = f"空载 {idle_rss:.1f}" if idle_rss is not None else "空载 —"
        chart_rows += f"""
        <div class="chart-line">
          <div class="chart-name"><span class="dot" style="background:{col}"></span>{esc(meta['name'])}</div>
          <div class="chart-bars">
            {bar(r['rss_mib_median'], max_rss, col, f"{r['rss_mib_median']:.1f} MiB")}
          </div>
          <div class="chart-meta">{esc(idle_txt)} · Anon {f1(r['anon_mib_median'])} · cgroup {f1(r['cg_mib_median'])}</div>
        </div>"""

    # ---------------- concurrency table ----------------
    # desktop entries: WorkRPi desktop (via desktop host) and OpenCode Rune (v2 multi-session)
    DESK_CONC = {
        "workrpi-desktop": desktop_conc.get("workrpi-desktop", {}),
        "opencode-rune": desktop_conc.get("opencode-rune", {}),
    }
    conc_entries = [e for e in ["rpi-web", "rpi-rpc", "rpi-cli", "workrpi-headless", "pi-rpc", "opencode-cli"] if e in conc]
    conc_tbody = ""
    for e in conc_entries:
        meta = ENTRY_META[e]
        col = KIND_COLOR[meta["kind"]]
        c1 = main_rows.get(e, {})
        cells = [f"<td class=\"num\">{f1(c1.get('rss_mib_median'), ' MiB')}</td>"]
        for n in ("2", "4"):
            v = conc[e].get(n, {})
            ok = "✅" if v.get("ok") else "⚠️"
            cells.append(f"<td class=\"num strong\">{f1(v.get('rss_mib'), ' MiB')}<div class=\"rng\">{ok} cgroup {f1(v.get('cg_mib'))} · {f1(v.get('wall_s'), ' s')}</div></td>")
        conc_tbody += f"""
        <tr>
          <td><span class="dot" style="background:{col}"></span><b>{esc(meta['name'])}</b><div class="sub">{esc(meta['sub'])}</div></td>
          {''.join(cells)}
        </tr>"""
    for e in ("workrpi-desktop", "opencode-rune"):
        meta = ENTRY_META[e]
        col = KIND_COLOR[meta["kind"]]
        dc = DESK_CONC.get(e, {})
        one = dc.get("1", {})
        base1 = one.get("rss_mib") if one else main_rows.get(e, {}).get("rss_mib_median")
        cells = [f"<td class=\"num\">{f1(base1, ' MiB')}</td>"]
        for n in ("2", "4"):
            v = dc.get(n, {})
            ok = "✅" if v.get("ok") else "⚠️"
            cells.append(f"<td class=\"num strong\">{f1(v.get('rss_mib'), ' MiB')}<div class=\"rng\">{ok} cgroup {f1(v.get('cg_mib'))} · {f1(v.get('wall_s'), ' s')}</div></td>")
        conc_tbody += f"""
        <tr>
          <td><span class="dot" style="background:{col}"></span><b>{esc(meta['name'])}</b><div class="sub">{esc(meta['sub'])}</div></td>
          {''.join(cells)}
        </tr>"""

    # concurrency growth chart (RSS)
    max_conc = max(
        [(conc[e].get(n, {}).get("rss_mib") or 0) for e in conc_entries for n in ("2", "4")]
        + [(DESK_CONC[e].get(n, {}).get("rss_mib") or 0) for e in DESK_CONC for n in ("2", "4")]
    )
    conc_chart = ""
    chart_entries = list(conc_entries) + ["workrpi-desktop", "opencode-rune"]
    for e in chart_entries:
        meta = ENTRY_META[e]
        col = KIND_COLOR[meta["kind"]]
        if e in DESK_CONC:
            dc = DESK_CONC[e]
            c1 = (dc.get("1", {}) or {}).get("rss_mib") or main_rows.get(e, {}).get("rss_mib_median") or 0
            c2 = (dc.get("2", {}) or {}).get("rss_mib") or 0
            c4 = (dc.get("4", {}) or {}).get("rss_mib") or 0
        else:
            c1 = main_rows.get(e, {}).get("rss_mib_median") or 0
            c2 = conc[e].get("2", {}).get("rss_mib") or 0
            c4 = conc[e].get("4", {}).get("rss_mib") or 0
        conc_chart += f"""
        <div class="chart-line">
          <div class="chart-name"><span class="dot" style="background:{col}"></span>{esc(meta['name'])}</div>
          <div class="chart-bars">
            {bar(c1, max_conc, "#94a3b8", f"1 会话 {c1:.1f}")}
            {bar(c2, max_conc, col, f"2 会话 {c2:.1f}")}
            {bar(c4, max_conc, col, f"4 会话 {c4:.1f}")}
          </div>
        </div>"""

    # ---------------- plugin table ----------------
    plugin_entries = ["rpi-web", "rpi-rpc", "rpi-cli", "rpi-tui", "workrpi-headless", "workrpi-desktop"]
    plugin_tbody = ""
    for e in plugin_entries:
        if e not in plugins:
            continue
        meta = ENTRY_META[e]
        col = KIND_COLOR[meta["kind"]]
        pl = plugins[e]
        base = main_rows.get(e, {})
        drss = None
        if pl.get("rss_mib") is not None and base.get("rss_mib_median") is not None:
            drss = pl["rss_mib"] - base["rss_mib_median"]
        dcg = None
        if pl.get("cg_mib") is not None and base.get("cg_mib_median") is not None:
            dcg = pl["cg_mib"] - base["cg_mib_median"]
        plugin_tbody += f"""
        <tr>
          <td><span class="dot" style="background:{col}"></span><b>{esc(meta['name'])}</b><div class="sub">{esc(meta['sub'])}</div></td>
          <td class="num">{f1(base.get('rss_mib_median'), ' MiB')}</td>
          <td class="num">{f1(base.get('cg_mib_median'), ' MiB')}</td>
          <td class="num strong">{f1(pl.get('rss_mib'), ' MiB')}</td>
          <td class="num">{f1(pl.get('cg_mib'), ' MiB')}</td>
          <td class="num">{('+' if (drss or 0) >= 0 else '') + f1(drss, ' MiB') if drss is not None else '—'}</td>
          <td class="num">{('+' if (dcg or 0) >= 0 else '') + f1(dcg, ' MiB') if dcg is not None else '—'}</td>
          <td class="num">{'✅' if pl.get('ok') else '⚠️'} {f1(pl.get('wall_s'), ' s')}</td>
        </tr>"""

    # ---------------- long context ----------------
    longctx_tbody = ""
    for e, v in longctx.items():
        meta = ENTRY_META.get(e, {"name": e, "sub": "", "kind": "rpi"})
        col = KIND_COLOR.get(meta.get("kind"), "#2563eb")
        rounds = v.get("per_round_s") or []
        longctx_tbody += f"""
        <tr>
          <td><span class="dot" style="background:{col}"></span><b>{esc(meta['name'])}</b><div class="sub">{esc(meta.get('sub',''))}</div></td>
          <td class="num">{'✅' if v.get('ok') else '⚠️'} {v.get('markers_recalled','—')}/{v.get('total_markers','—') if v.get('total_markers') else 8}</td>
          <td class="num">{f1(v.get('wall_s'), ' s')}</td>
          <td class="num strong">{f1(v.get('rss_mib'), ' MiB')}</td>
          <td class="num">{f1(v.get('cg_mib'), ' MiB')}</td>
          <td class="note">{esc(' / '.join(f"{x:g}s" for x in rounds)) if rounds else '—'}</td>
        </tr>"""

    # ---------------- idle baseline table ----------------
    IDLE_ORDER = ["rpi-rpc", "rpi-web", "rpi-tui", "workrpi-headless",
                  "workrpi-desktop", "pi-rpc", "opencode-serve", "opencode-rune"]
    IDLE_NAMES = {
        "rpi-rpc": "rpi RPC（--mode rpc）", "rpi-web": "rpi web（--webserver）",
        "rpi-tui": "rpi TUI（--native-tui）", "workrpi-headless": "WorkrPi 无头（rpi-work serve）",
        "workrpi-desktop": "WorkrPi 桌面（GPUI）", "pi-rpc": "pi 1.11（Node 22, RPC）",
        "opencode-serve": "opencode serve（opencode CLI 后台服务）",
        "opencode-rune": "OpenCode (Rune) 桌面（GUI + 内置 service）",
    }
    IDLE_KIND = {"rpi-rpc": "rpi", "rpi-web": "rpi", "rpi-tui": "rpi",
                 "workrpi-headless": "workrpi", "workrpi-desktop": "workrpi",
                 "pi-rpc": "pi", "opencode-serve": "opencode", "opencode-rune": "opencode"}
    idle_tbody = ""
    for e in IDLE_ORDER:
        v = idle.get(e)
        if not v:
            continue
        col = KIND_COLOR[IDLE_KIND[e]]
        idle_tbody += f"""
        <tr>
          <td><span class="dot" style="background:{col}"></span><b>{esc(IDLE_NAMES[e])}</b></td>
          <td class="num strong">{f1(v.get('rss_mib'), ' MiB')}</td>
          <td class="num">{f1(v.get('anon_mib'), ' MiB')}</td>
          <td class="num">{f1(v.get('cg_mib'), ' MiB')}</td>
          <td class="num">{v.get('n_procs', '—')}</td>
          <td class="num">{f1(v.get('ready_ms'), ' ms') if v.get('ready_ms') is not None else '—'}</td>
        </tr>"""

    # ---------------- rpi local host section ----------------
    h_plain = host.get("plain", {})
    h_host = host.get("host", {})
    h_idle = host.get("host_idle", {})
    h_seq = host.get("host_seq", {})
    h_bd = host.get("host_breakdown", {})

    def _hrow(n, label):
        p_ = h_plain.get(str(n), {})
        h_ = h_host.get(str(n), {})
        if not p_ or not h_:
            return ""
        def delta(key):
            pv, hv = p_.get(key), h_.get(key)
            if pv is None or hv is None or pv == 0:
                return "—"
            return f"{(hv - pv) / pv * 100:+.1f}%"
        p_ok = f"{p_.get('ok_count')}/{p_.get('rounds')}"
        h_ok = f"{h_.get('ok_count')}/{h_.get('rounds')}"
        return f"""
        <tr>
          <td><b>{label}</b></td>
          <td class="num">{f1(p_.get('rss_mib_median'), ' MiB')}<div class="rng">{p_ok} · {f1(p_.get('ready_ms_median'), ' ms')} 就绪</div></td>
          <td class="num strong">{f1(h_.get('rss_mib_median'), ' MiB')}<div class="rng">{h_ok} · {f1(h_.get('ready_ms_median'), ' ms')} 就绪</div></td>
          <td class="num">{delta('rss_mib_median')}</td>
          <td class="num">{f1(p_.get('cg_mib_median'), ' MiB')}</td>
          <td class="num">{f1(h_.get('cg_mib_median'), ' MiB')}</td>
          <td class="num">{delta('cg_mib_median')}</td>
        </tr>"""

    host_rows = _hrow(1, "1 会话") + _hrow(2, "2 会话") + _hrow(4, "4 会话")
    bd1 = h_bd.get("1", {})
    bd4 = h_bd.get("4", {})

    seq_rows = ""
    if h_seq.get("per_session"):
        for p in h_seq["per_session"]:
            seq_rows += f"""
          <tr><td>第 {p['i'] + 1} 个会话</td><td class="num">{f1(p['ready_ms'], ' ms')}</td><td class="num">{f1(p['wall_s'], ' s')}</td><td>{'✅ 通过' if p['ok'] else '⚠️'}</td></tr>"""

    host_html = f"""
  <div class="card">
    <div class="task-box" style="margin-bottom:12px">
      <div>
        <h3>host 是什么</h3>
        <p><code>rpi --host &lt;area&gt; --mode rpc</code> 复用同一个常驻的 <code>rpi __rpi_local_host</code> 进程：每个客户端只连接它的 Unix socket，会话在 host 里执行，而不是 N 个完整的 <code>rpi --mode rpc</code> 进程。
        WorkRPi 桌面 / WorkRPi 无头的会话层本身也是这个 host（<code>host.json</code> 里的 area <code>workrpi-&lt;hash&gt;</code>），本次单独把 host 当作「入口形态」测了它自己的开销与增益。</p>
      </div>
    </div>
    <table>
      <thead><tr>
        <th>并发规模</th><th class="num">独立进程模式 RSS（3 轮中位）</th><th class="num">host 模式 RSS（3 轮中位）</th><th class="num">RSS 变化</th>
        <th class="num">独立进程 cgroup</th><th class="num">host cgroup</th><th class="num">cgroup 变化</th>
      </tr></thead>
      <tbody>{host_rows}</tbody>
    </table>
    <p class="note" style="margin-top:8px">数据：每格为 3 轮中位数（rpi-1.5.0，teleai/Xing4.1-Preview，同一 shop_tdd 任务，每轮独立 agent 目录 + 独立 cgroup）。独立进程模式 = N 个完整 <code>rpi --mode rpc</code>；host 模式 = 1 个常驻 <code>__rpi_local_host</code> + N 个 <code>rpi --host</code> 轻客户端。注：独立进程 4 会话三轮中 2/3 通过（有一轮两个会话模型没收尾），host 4 会话 3/3 通过。</p>
  </div>
  <div class="card">
    <b style="font-size:14px">host 的常驻成本与内存占比</b>
    <table style="margin-top:8px">
      <thead><tr><th>项目</th><th class="num">峰值 RSS</th><th class="num">峰值 Anon</th><th class="num">cgroup 峰值</th><th>说明</th></tr></thead>
      <tbody>
        <tr><td><b>host 空载（1 个 host、0 会话）</b></td><td class="num">{f1(h_idle.get('rss_mib'), ' MiB')}</td><td class="num">{f1(h_idle.get('anon_mib'), ' MiB')}</td><td class="num">{f1(h_idle.get('cg_mib'), ' MiB')}</td><td>1 个 <code>__rpi_local_host</code> 进程常驻（{ '3 轮中位' }）</td></tr>
        <tr><td><b>host 1 会话</b></td><td class="num">{f1(bd1.get('host_rss_mib'), ' MiB')} host + {f1(bd1.get('clients_rss_mib'), ' MiB')} client</td><td class="num">—</td><td class="num">{f1(bd1.get('cg_peak_mib'), ' MiB')}</td><td>host 占总量 <b>{f1(bd1.get('host_share_pct'), '%')}</b>（{bd1.get('client_count', '—')} 个客户端各约 {f1((bd1.get('clients_rss_mib') or 0) / max(bd1.get('client_count') or 1, 1), ' MiB')}）</td></tr>
        <tr><td><b>host 4 会话</b></td><td class="num">{f1(bd4.get('host_rss_mib'), ' MiB')} host + {f1(bd4.get('clients_rss_mib'), ' MiB')} client</td><td class="num">—</td><td class="num">{f1(bd4.get('cg_peak_mib'), ' MiB')}</td><td>host 占总量 <b>{f1(bd4.get('host_share_pct'), '%')}</b>（{bd4.get('client_count', '—')} 个客户端各约 {f1((bd4.get('clients_rss_mib') or 0) / max(bd4.get('client_count') or 1, 1), ' MiB')}）</td></tr>
      </tbody>
    </table>
    <p class="note" style="margin-top:8px">host 空载 RSS {f1(h_idle.get('rss_mib'), ' MiB')} 中绝大部分是共享库文件映射（Anon 只有 {f1(h_idle.get('anon_mib'), ' MiB')}，cgroup {f1(h_idle.get('cg_mib'), ' MiB')}）。会话期间的「host 占比」按进程树 RSS 拆分：host 1 会话约 {f1(bd1.get('host_share_pct'), '%')}、4 会话约 {f1(bd4.get('host_share_pct'), '%')}，因为每个轻客户端（{f1((bd4.get('clients_rss_mib') or 0) / max(bd4.get('client_count') or 1, 1), ' MiB')}）只有 host 运行时的一小部分。</p>
  </div>
  <div class="card" style="padding:10px 16px 14px;overflow-x:auto">
    <b style="font-size:14px">host 顺序复用（同一个 host 连续跑 4 个会话，第 1 个冷启动）</b>
    <table style="margin-top:8px">
      <thead><tr><th>会话</th><th class="num">就绪时间</th><th class="num">任务用时</th><th>验收</th></tr></thead>
      <tbody>{seq_rows}</tbody>
    </table>
    <p class="note" style="margin-top:8px">第 1 个会话需要拉起 host（{f1(h_idle.get('rss_mib'), ' MiB')} 常驻基线 + 首次启动），后续会话复用同一 host：就绪从约 81 ms 降到 21–41 ms，整个 4 会话序列的 RSS 峰值仅 {f1(h_seq.get('rss_mib'), ' MiB')}（一次性进程模式的 1 会话基线是 {f1(h_plain.get('1', {}).get('rss_mib_median'), ' MiB')}）。</p>
  </div>
"""

    # ---------------- KPI cards ----------------
    # smallest and largest task-peak RSS among the 9 entries
    valid = [(e, main_rows[e]["rss_mib_median"]) for e in order if e in main_rows and main_rows[e]["rss_mib_median"]]
    valid.sort(key=lambda x: x[1])
    lowest = valid[0] if valid else None
    highest = valid[-1] if valid else None
    # marginal per-session memory for rpi-web (4 sessions)
    c1_rss = main_rows.get("rpi-web", {}).get("rss_mib_median")
    c4_rss = conc.get("rpi-web", {}).get("4", {}).get("rss_mib")
    marginal = round((c4_rss - c1_rss) / 3, 1) if c1_rss and c4_rss else None

    kpi_cards = f"""
      <div class="kpi"><div class="kpi-label">最轻任务峰值（9 入口中）</div>
        <div class="kpi-val">{f1(lowest[1])} MiB</div>
        <div class="kpi-sub">{esc(ENTRY_META[lowest[0]]['name']) if lowest else ''} · 3 轮中位</div></div>
      <div class="kpi"><div class="kpi-label">最重任务峰值</div>
        <div class="kpi-val">{f1(highest[1])} MiB</div>
        <div class="kpi-sub">{esc(ENTRY_META[highest[0]]['name']) if highest else ''} · 3 轮中位</div></div>
      <div class="kpi"><div class="kpi-label">rpi-web 单会话边际（1→4 会话差分）</div>
        <div class="kpi-val">{('≈' + f1(marginal) + ' MiB') if marginal is not None else '—'}</div>
        <div class="kpi-sub">并发 4 会话峰值 {f1(c4_rss)} MiB</div></div>
      <div class="kpi"><div class="kpi-label">同一真实任务</div>
        <div class="kpi-val">shop_tdd</div>
        <div class="kpi-sub">修 store.py+cart.py，5 个 pytest 全绿</div></div>
    """

    html = f"""<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>rpi 生态入口内存横评 v2 · 同一真实任务 · 并发 · 插件变量</title>
<style>
  * {{ box-sizing: border-box; }}
  body {{ margin:0; background:#f4f6f8; color:#1f2937;
    font-family: system-ui,-apple-system,"Segoe UI","PingFang SC","Microsoft YaHei",sans-serif;
    line-height:1.55; }}
  .page {{ max-width: 1200px; margin: 0 auto; padding: 36px 28px 60px; }}
  h1 {{ font-size: 27px; margin: 0 0 6px; letter-spacing:-.01em; }}
  .lede {{ color:#64748b; font-size:13.5px; margin: 0 0 16px; }}
  .tags span {{ display:inline-block; font-size:12px; padding:3px 9px; border-radius:999px; margin-right:6px; background:#e2e8f0; color:#334155; }}
  .tags .t1 {{ background:#dbeafe; color:#1d4ed8; }}
  .tags .t2 {{ background:#ede9fe; color:#6d28d9; }}
  .tags .t3 {{ background:#ffedd5; color:#c2410c; }}
  .tags .t4 {{ background:#ccfbf1; color:#0f766e; }}
  .card {{ background:#fff; border:1px solid #e5e9f0; border-radius:14px; padding:20px 22px; margin-top:18px;
    box-shadow: 0 1px 2px rgba(15,23,42,.04); }}
  h2 {{ font-size: 19px; margin: 30px 0 10px; border-left: 4px solid #2563eb; padding-left: 10px; }}
  h2 small {{ font-weight: 400; font-size: 12.5px; color:#64748b; margin-left:8px; }}
  table {{ width:100%; border-collapse: collapse; font-size: 13px; margin-top: 8px; }}
  th {{ text-align:left; font-weight:600; color:#475569; border-bottom:1.5px solid #e2e8f0;
    padding: 8px 8px; font-size:12px; white-space:nowrap; }}
  td {{ padding: 9px 8px; border-bottom:1px solid #f1f5f9; vertical-align: top; }}
  tr:last-child td {{ border-bottom:none; }}
  td.num, th.num {{ text-align:right; white-space:nowrap; font-variant-numeric: tabular-nums; }}
  td.num {{ text-align:right; }}
  .sub {{ font-size:11.5px; color:#94a3b8; margin-top:2px; }}
  .rng {{ font-size:11px; color:#94a3b8; font-weight:400; }}
  .strong {{ font-weight:650; color:#0f172a; }}
  .ok {{ color:#15803d; }}
  .note {{ font-size:12px; color:#64748b; }}
  .dot {{ display:inline-block; width:8px; height:8px; border-radius:50%; margin-right:6px; }}
  .kpis {{ display:grid; grid-template-columns: repeat(4, 1fr); gap: 12px; margin-top: 16px; }}
  .kpi {{ background:#fff; border:1px solid #e5e9f0; border-radius:12px; padding:14px 16px; }}
  .kpi-label {{ font-size:12px; color:#64748b; }}
  .kpi-val {{ font-size:24px; font-weight:700; margin: 4px 0 2px; color:#0f172a; }}
  .kpi-sub {{ font-size:11.5px; color:#94a3b8; }}
  .task-box {{ display:grid; grid-template-columns: 1.1fr 1fr; gap: 16px; }}
  .task-box h3 {{ font-size:13px; margin: 0 0 4px; color:#334155; }}
  .task-box p, .task-box li {{ font-size:12.5px; color:#475569; margin: 4px 0; }}
  .task-box ul {{ margin: 2px 0 0; padding-left: 18px; }}
  code {{ font-family: ui-monospace,Consolas,monospace; font-size:11.5px; background:#f1f5f9; padding:1px 5px; border-radius:4px; }}
  .chart-line {{ display:grid; grid-template-columns: 170px 1fr 250px; align-items:center; gap:10px; padding:5px 0; }}
  .chart-name {{ font-size:12.5px; color:#334155; white-space:nowrap; }}
  .chart-bars {{ display:flex; flex-direction:column; gap:3px; }}
  .chart-meta {{ font-size:11.5px; color:#94a3b8; }}
  .bar-row {{ display:flex; align-items:center; gap:8px; }}
  .bar-track {{ flex:1; height:16px; background:#f1f5f9; border-radius:5px; overflow:hidden; }}
  .bar-fill {{ height:100%; border-radius:5px; }}
  .bar-val {{ font-size:11px; color:#475569; width: 96px; text-align:right; font-variant-numeric: tabular-nums; }}
  .grid2 {{ display:grid; grid-template-columns: 1fr 1fr; gap:18px; }}
  .foot {{ margin-top: 30px; font-size:11.5px; color:#94a3b8; line-height:1.7; }}
  .defs {{ display:grid; grid-template-columns: 1fr 1fr; gap: 10px 26px; }}
  .defs div {{ font-size:12.5px; color:#475569; }}
  .defs b {{ color:#1f2937; }}
  ol.rew {{ padding-left: 18px; margin: 6px 0; font-size:12.5px; color:#334155; }}
  ol.rew li {{ margin: 6px 0; }}
  .take {{ display:grid; grid-template-columns: 1fr 1fr; gap: 12px; }}
  .take .card {{ margin-top: 0; border-radius:12px; padding: 14px 16px; }}
  .take b {{ font-size: 13px; }}
  .take p {{ font-size: 12.5px; color:#475569; margin: 5px 0 0; }}
  /* Prevent any child from widening the mobile viewport */
  html, body {{ max-width: 100%; overflow-x: hidden; }}
  .page, .card, .kpi, .take .card {{ min-width: 0; max-width: 100%; }}
  .card {{ overflow-x: auto; -webkit-overflow-scrolling: touch; }}
  .card > table {{ min-width: 0; }}
  .scroll-hint {{ display: none; font-size: 11px; color: #64748b; margin: 6px 0 0; }}
  @media (max-width: 900px) {{
    .page {{ padding: 20px 14px 44px; }}
    .kpis {{ grid-template-columns: 1fr 1fr; gap: 8px; }}
    .kpi {{ padding: 11px 12px; }}
    .kpi-val {{ font-size: 20px; }}
    .task-box, .grid2, .take, .defs {{ grid-template-columns: 1fr; }}
    .chart-line {{ grid-template-columns: 1fr; gap: 4px; padding: 8px 0; }}
    .chart-meta {{ grid-column: 1; }}
    .chart-name {{ white-space: normal; }}
    .card {{ padding: 14px; border-radius: 12px; }}
    h1 {{ font-size: 22px; }}
    h2 {{ font-size: 17px; margin: 24px 0 8px; }}
    h2 small {{ display: block; margin: 3px 0 0; }}
    .scroll-hint {{ display: block; }}
  }}

  /* Mobile: turn wide tables into stacked cards (no horizontal scroll needed) */
  @media (max-width: 640px) {{
    .page {{ padding: 16px 12px 40px; }}
    .kpis {{ grid-template-columns: repeat(2, minmax(0, 1fr)); }}
    .kpi-val {{ font-size: 19px; }}
    .kpi-label {{ font-size: 11px; }}
    .tags span {{ font-size: 11px; margin: 0 4px 4px 0; }}
    .lede {{ font-size: 12.5px; }}
    .bar-val {{ width: 78px; font-size: 10.5px; }}
    .chart-bars {{ min-width: 0; }}
    .bar-row {{ gap: 6px; }}
    .card table {{ width: 100%; }}
    .card table thead {{ display: none; }}
    .card table tbody, .card table tr, .card table td {{ display: block; width: 100%; }}
    .card table tr {{ border: 1px solid #e5e9f0; border-radius: 10px; padding: 8px 10px; margin: 0 0 10px; background: #fcfdff; }}
    .card table tr:last-child {{ margin-bottom: 0; }}
    .card table td {{ border: none; padding: 3px 0; text-align: left; white-space: normal; font-size: 12.5px; }}
    .card table td::before {{ content: attr(data-label); display: inline-block; min-width: 76px; font-size: 11px; color: #94a3b8; margin-right: 8px; }}
    .card table td:first-child {{ padding-bottom: 6px; margin-bottom: 4px; border-bottom: 1px solid #eef2f7; }}
    .card table td:first-child::before {{ display: none; }}
    .card table td:first-child b {{ font-size: 14px; }}
    .card table td.num {{ text-align: left; }}
    .card table td.num::before {{ content: attr(data-label); }}
    .card table td .rng {{ display: block; margin-left: 84px; }}
    .card table td .sub {{ display: block; margin-left: 0; }}
    .card table td strong {{ font-size: 13.5px; }}
    .scroll-hint {{ display: none; }}
    /* keep compact 2-column layout for host comparison table cells */
    .host-tbl tr {{ padding: 8px 10px; }}
    .host-tbl td::before {{ min-width: 92px; }}
  }}
  @media (max-width: 380px) {{
    .kpi-val {{ font-size: 17px; }}
    .card table td .rng {{ margin-left: 0; }}
  }}
</style>
</head>
<body>
<div class="page">
  <h1>rpi 生态入口内存横评 v2</h1>
  <p class="lede">同一真实任务（shop_tdd） · 9 个入口 · 每入口 3 轮取中位数 · 并发 1/2/4 会话 · 插件变量对照 · 模型 teleai/Xing4.1-Preview（thinking=low） · 2026-12-25（opencode 已按隔离复核更新）</p>
  <div class="tags">
    <span class="t1">rpi 内核四入口（web / RPC / CLI / TUI）</span>
    <span class="t2">WorkrPi 无头 + 桌面</span>
    <span class="t3">pi 1.11（竞品）</span>
    <span class="t4">opencode CLI + OpenCode Rune（竞品）</span>
  </div>

  <div class="kpis">{kpi_cards}</div>
  <p style="font-size:12px;color:#6b7280;margin:0 0 14px">opencode 内存复核说明：<a href="opencode-memory-recheck.html" style="color:#2563eb">原 1.29 GB / 825 MiB 高估原因与严格隔离重测数据</a></p>

  <div class="card" style="margin-top:14px">
    <div class="task-box">
      <div>
        <h3>测试任务（所有入口完全相同）</h3>
        <p>固定夹具 <code>shop_tdd</code>：一个小 Python 包 <code>shop/store.py</code> + <code>shop/cart.py</code>，内含 4 处已知 bug；
        配套 <code>tests/test_shop_spec.py</code> 共 5 个测试。模型需要读代码、运行测试、修复全部 bug 并让 5 个测试全绿。</p>
        <ul>
          <li>统一模型：<code>teleai/Xing4.1-Preview</code>，<code>thinking=low</code></li>
          <li>统一验证：任务结束后由外部 <code>pytest</code> 独立验证（不依赖模型自述）</li>
          <li>统一隔离：每个入口独立 agent 配置目录 + 独立项目副本 + 独立 cgroup v2 叶子</li>
        </ul>
      </div>
      <div>
        <h3>每行数字怎么读</h3>
        <ul>
          <li><b>峰值 RSS / Anon / cgroup</b>：整棵进程树（入口本体 + 子进程 + 工具子进程）在整个任务期间的最大值</li>
          <li><b>就绪</b>：入口可用所需时间（rpi CLI 为单次进程无就绪态，标 —）</li>
          <li><b>3 轮中位</b>：每入口重复跑 3 轮取中位数；灰色小字是 3 轮的最小–最大范围</li>
          <li><b>空载 RSS</b>：启动后什么都不做、稳定空闲时的 RSS（仅常驻型入口有）</li>
        </ul>
      </div>
    </div>
  </div>

  <h2>1 · 主对比表（同一 shop_tdd 任务 · 3 轮中位）<small>峰值均含入口自身 + 工具子进程</small></h2>
  <div class="card" style="padding:10px 16px 14px;overflow-x:auto">
    <table>
      <thead><tr>
        <th>入口</th><th class="num">验收</th><th class="num">任务用时</th><th class="num">就绪</th>
        <th class="num">峰值 RSS</th><th class="num">峰值 Anon</th><th class="num">cgroup 峰值</th>
        <th class="num">空载 RSS</th><th class="num">工具调用</th><th>说明</th>
      </tr></thead>
      <tbody>{main_tbody}</tbody>
    </table>
    <p class="note" style="margin-top:8px">「工具调用」为模型在该任务中发起的工具调用次数；「—」表示该入口未向驱动层暴露工具事件（或为不同协议不便于计数），不是 0 次调用。峰值 RSS/Anon/cgroup 均为 3 轮中位数，灰色小字为 3 轮的最小–最大范围。</p>
  </div>

  <h2>1b · 空载基线（常驻型入口启动完成后空闲态，5 秒采样尾部中位）</h2>
  <div class="card" style="padding:10px 16px 14px;overflow-x:auto">
    <table>
      <thead><tr>
        <th>入口</th><th class="num">空闲 RSS</th><th class="num">空闲 Anon</th>
        <th class="num">空闲 cgroup</th><th class="num">进程数</th><th class="num">就绪</th>
      </tr></thead>
      <tbody>{idle_tbody}</tbody>
    </table>
    <p class="note" style="margin-top:8px">一次性入口（rpi CLI -p、opencode run）没有空载态，不在此表。rpi TUI 空载为进入界面后无输入时的稳态。</p>
  </div>

  <h2>2 · 内存对比（峰值 RSS · 同一任务）</h2>
  <div class="card">
    {chart_rows}
    <p class="note" style="margin-top:10px">条长 = 峰值 RSS；下方小字为同轮的空载 RSS、峰值 Anon（真正私有匿名内存）与 cgroup 峰值（内核口径，含文件缓存）。cgroup 峰值在并发/桌面场景可能大于 RSS（文件页计入）；判断「真实堆内存」以 Anon 列为准。</p>
  </div>

  <h2>3 · 并发（1 / 2 / 4 会话或进程同时跑同一任务）<small>峰值 RSS，MiB</small></h2>
  <div class="card" style="padding:10px 16px 14px;overflow-x:auto">
    <table>
      <thead><tr>
        <th>入口</th><th class="num">1 个</th><th class="num">2 个并行</th><th class="num">4 个并行</th>
      </tr></thead>
      <tbody>{conc_tbody}</tbody>
    </table>
    <p class="note" style="margin-top:8px">「1 个」列为主表 3 轮中位；每格：峰值 RSS（粗体）＋ 验收状态 · cgroup 峰值 · 全部完成的总用时。桌面类并发：WorkRPi 桌面 = 同一 GUI + 内置 local-service host，挂 N 个 rpi --host RPC 客户端驱动 N 会话（「1 个」列为同口径 dconc1 362.5 MiB；主表 414.0 MiB 是 GUI 输入框打字口径）；OpenCode Rune = 单个 Rune 与其内置 v2 service 同时开 N 个会话（隔离最小环境）。注：WorkRPi 无头并发 4 时 cgroup 458 MiB 中约 343 MiB 是 pytest 产生的文件页缓存，匿名内存 60.6 MiB 与 RSS 235 MiB 一致。</p>
  </div>
  <div class="card">
    <div class="chart-line" style="font-weight:600;color:#475569">
      <div>并发内存增长</div><div class="chart-bars" style="flex-direction:row;gap:14px;font-size:11px">
        <span><span class="bar-track" style="display:inline-block;width:12px;height:10px;background:#94a3b8;border-radius:3px"></span> 1 会话</span>
        <span><span class="bar-track" style="display:inline-block;width:12px;height:10px;background:#2563eb;border-radius:3px"></span> 2 / 4 会话</span>
      </div><div></div>
    </div>
    {conc_chart}
  </div>

  <h2>3b · rpi local Host 模式（共享常驻 host vs 每会话独立进程）<small>增益与内存占比</small></h2>
  {host_html}

  <h2>4 · 插件变量对照（同一任务：无插件 vs 加载 9 个 rpi 插件）</h2>
  <div class="card" style="padding:10px 16px 14px;overflow-x:auto">
    <table>
      <thead><tr>
        <th>入口</th><th class="num">无插件 RSS</th><th class="num">无插件 cgroup</th>
        <th class="num">+9 插件 RSS</th><th class="num">+9 插件 cgroup</th>
        <th class="num">RSS 差</th><th class="num">cgroup 差</th><th class="num">验收 / 用时</th>
      </tr></thead>
      <tbody>{plugin_tbody}</tbody>
    </table>
    <p class="note" style="margin-top:8px">插件 = <code>~/.rpi/agent/extensions/*.so</code> 中的 9 个：ask_user / codemode / office / orchestrator / permission_gate / plan_mode / subagents / todo / voice_input（web 入口另需 rpi-web.so）。无插件列来自第 1 节 3 轮中位数，插件列是单轮；单轮会叠加模型工具路径波动（例如是否 fork bash 子进程），小幅差异（±20 MiB）不宜过度解读。</p>
  </div>

  <h2>5 · 长上下文（6 轮读取 8 个 ~400 KB bundle，上下文随轮次增长）</h2>
  <div class="card" style="padding:10px 16px 14px;overflow-x:auto">
    <table>
      <thead><tr>
        <th>入口</th><th class="num">验收</th><th class="num">总用时</th><th class="num">峰值 RSS</th>
        <th class="num">cgroup 峰值</th><th>每轮用时</th>
      </tr></thead>
      <tbody>{longctx_tbody}</tbody>
    </table>
    <p class="note" style="margin-top:8px">验收 = 最后一轮回答是否忆起 8 个特殊标记（≥6 个视为通过）。</p>
  </div>

  <h2>6 · 指标释义</h2>
  <div class="card">
    <div class="defs">
      <div><b>峰值 RSS</b>：整棵进程树（含子进程、bash/python 工具进程）在 200ms 采样下的最大 RSS 总和。包含共享库与文件页，因此桌面 GUI 会被放大。</div>
      <div><b>峰值 Anon（RssAnon）</b>：匿名私有内存，最能反映「真正的堆内存占用」。不受共享库、字体、纹理等文件映射的影响。</div>
      <div><b>cgroup 峰值</b>：内核在专用 cgroup v2 叶子中记录的 <code>memory.peak</code>，含匿名内存 + 文件缓存，是最严格、不可漏采的整树口径。</div>
      <div><b>空载 RSS</b>：常驻型入口启动完成后、不做任何事时的稳态 RSS（取采样尾部中位，避开启动瞬间）。</div>
      <div><b>就绪</b>：从启动到入口可用（RPC 发出 ready / HTTP health 200 / TUI 首帧）的耗时；rpi CLI 为单次进程，无此状态。</div>
      <div><b>工具调用</b>：模型实际发起的工具调用次数（不同入口对事件口径的暴露能力不同，— 表示该入口未暴露）。</div>
      <div><b>3 轮中位数</b>：模型每次的工具调用路径不同（例如是否 fork bash 子进程），单轮会有波动；中位数 + 灰色范围能看出波动幅度。</div>
      <div><b>测量方法</b>：每个入口单独放入一个 cgroup v2 叶子（<code>memory.peak</code>），同时每 200ms 采样一次整棵进程树的 <code>/proc</code> 数据；监督脚本仍在 cgroup 外，不计入结果。</div>
    </div>
  </div>

  <h2>7 · 关键结论</h2>
  <div class="take">
    <div class="card"><b>rpi 内核四入口同量级</b>
      <p>同一任务：CLI 56.5 / RPC 73.1 / TUI 40.5 / web 101.2 MiB 峰值 RSS（cgroup 26.7 / 27.1 / 7.9 / 39.2）。差异主要来自运行形态：web 多 HTTP 服务层与每会话子进程，CLI 是一次性进程。</p></div>
    <div class="card"><b>WorkrPi 无头与 rpi 内核同量级</b>
      <p>空载 16.4 MiB（最轻），任务峰值 99.5 MiB RSS / 33.0 cgroup。节点本体极轻，会话仍由 rpi RPC 子进程执行。</p></div>
    <div class="card"><b>桌面 GUI 是重量级</b>
      <p>WorkrPi 桌面任务峰值 414 MiB RSS / 174 cgroup；但大量 RSS 是 Vulkan / X11 / 字体的文件映射，真正的匿名内存只有 64–121 MiB。</p></div>
    <div class="card"><b>竞品：pi 约 2× rpi；opencode 是另一个量级</b>
      <p>pi 1.11（Node 22）：137 MiB RSS / 94.6 cgroup，约 rpi RPC 的 1.9×；隔离复核后 opencode CLI（Bun）606 MiB RSS / 557 cgroup，OpenCode Rune 桌面 630 MiB RSS / 930 cgroup — 仍比 rpi 内核高一个量级，但没有原先估计的 1.3 GB 那么极端。</p></div>
    <div class="card"><b>并发：rpi 系列线性可控，桌面端增幅都很小</b>
      <p>rpi-web 4 会话 259 MiB（1 会话 101），rpi-rpc 4 进程 189 MiB，WorkrPi 无头 4 会话 235 MiB；pi 4 进程 502 MiB；opencode 4 进程 2.04 GB（并发组为原环境数据，未做隔离复核）。桌面端：WorkRPi 桌面 1→4 会话 362→422 MiB（cgroup 109→137），Rune 1→4 会话 642→716 MiB（cgroup 759→973），增幅都远小于它们的常驻基线。</p></div>
    <div class="card"><b>rpi local Host：4 并发省 33% 内存，顺序复用就绪 2–4×</b>
      <p>同一 <code>rpi --host</code> 常驻进程：4 会话 RSS 188→126 MiB（−33%、cgroup 46→42），1 会话反而 +13%（多了一次常驻 host 基线）；顺序复用同一 host 时，就绪从冷启动 81 ms 降到 21–41 ms。host 空载仅 29 MiB RSS / 3 MiB Anon / 6 MiB cgroup；会话期间 host 占进程树 RSS 的 77%（1 会话）到 50%（4 会话），每轻客户端约 11 MiB。</p></div>
    <div class="card"><b>插件会抬高内存，但量级不变</b>
      <p>加载 9 个插件后，rpi 各入口峰值 RSS 增加约 5–27 MiB（web 101→131，CLI 56→76，RPC 73→78）；WorkrPi 桌面临界（414→417）。插件变量单独列出，不混入主表。</p></div>
  </div>

  <div class="foot">
    模型：teleai/Xing4.1-Preview，thinking=low，1M 上下文。任务：shop_tdd（修 shop/store.py + shop/cart.py，5 个 pytest 全绿，外部独立验证）。<br>
    测量：每入口独立 cgroup v2 叶子（内核 memory.peak）＋ 200ms 进程树采样（RSS / RssAnon / HWM / 线程 / FD）；Xvfb 显示服务器在 cgroup 外。<br>
    控制变量：无插件为默认（仅注入 teleai provider 配置）；插件对照单独一组（同一 9 个 ~/.rpi/agent/extensions/*.so）；每入口独立 agent 目录与项目副本。<br>
    说明：opencode CLI / Rune 主表数值来自严格最小化环境 3 轮复核（RSS 606 / 630 MiB）；原主表高值（1293 / 825 MiB）与详细排查见 <a href="opencode-memory-recheck.html" style="color:#2563eb">opencode 内存复核</a>；CLI 另有 1/9 轮长对话偶发峰值 1070 MiB。rpi TUI 3 轮中模型有 2 轮未 fork bash 子进程，故 RSS 波动已在范围中标注。<br>
    数据与脚本：results/（c-*.json、bench_entries_summary.json）· scripts/bench-entries/。
  </div>
</div>
</body>
</html>
"""
    html = add_data_labels(html)
    OUT.write_text(html)
    print("wrote", OUT, len(html), "bytes")


if __name__ == "__main__":
    main()
