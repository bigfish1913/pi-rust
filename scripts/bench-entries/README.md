# rpi entry memory & concurrency benchmark

标准化入口内存/并发/插件/host 基准工具。设计说明见 `pi-rust/rpi-docs` 的《入口内存与并发基准方法》（中文 `/rpi/entry-memory-benchmark`，英文 `/en/rpi/entry-memory-benchmark`）。

## 目录

- `core.py`：cgroup v2、进程树采样、环境清理、provider 加载、公共工具。
- `harness.py`：固定 `shop_tdd` 夹具、提示词、外部 pytest 验证、结果 JSON 读写。
- `drivers/`：各入口驱动（rpi web/RPC/CLI/TUI/host、WorkrPi、pi、opencode CLI/Rune）。
- `idle.py`、`longctx.py`、`desktop_conc.py`：空闲基线、长上下文、桌面端并发。
- `run.py`：阶段性命令入口。
- `aggregate.py`、`report.py`：汇总与 HTML 报告生成。
- `rg_shim.py`：离线环境 opencode 的本地 `rg` 兼容 shim。

## 使用前提

- Linux + cgroup v2；被测进程需要能进入专用 cgroup 叶子。**无需 setuid 或 sudo**：叶子的创建、进程加入和删除都用当前用户凭据完成。
  默认在当前进程所属 cgroup 的**可写委派子树**中自动寻找位置；也可用 `BENCH_CGROUP_ROOT` 显式指定一个预先创建并委派给当前用户的 cgroup v2 目录。
  （典型做法：用 systemd 的 user delegation 把 cgroup 子树交给本次运行的用户，或在一个已拥有 `memory` 控制器的用户 cgroup 内运行。）
- `BENCH_ROOT`（默认 `$HOME/rpi-perf-eval`）：固定测试夹具与外部二进制根目录；可用同名环境变量覆盖。
- Python 3.12、Node 22、Xvfb、xdotool。
- 固定模型 provider 配置在 `~/.rpi/agent/models.json`。
- 外部模型与竞品二进制（WorkrPi、pi、opencode CLI、OpenCode Rune）路径按本机环境在 `core.py` / `harness.py` 中配置。

## 运行

```bash
python3 scripts/bench-entries/run.py main
python3 scripts/bench-entries/run.py idle
python3 scripts/bench-entries/run.py conc
python3 scripts/bench-entries/run.py plugin
python3 scripts/bench-entries/aggregate.py
python3 scripts/bench-entries/report.py
```

结果写入 `$BENCH_ROOT/results/c-*.json`（默认 `~/rpi-perf-eval/results`），由 `aggregate.py` 汇总为 `bench_entries_summary.json`，最终生成 HTML 报告。

## 口径

- 主表每入口 3 轮取中位数并保留 min–max。
- 峰值 RSS = 200ms 进程树 `VmRSS` 总和；峰值 Anon = `RssAnon` 总和；cgroup 峰值 = 内核 `memory.peak`。
- 验收由外部 pytest 或标记回忆独立判断，不依赖模型自述。
- 详细变量控制、已知陷阱和解释边界见 `pi-rust/rpi-docs` 的方法文档。

## 注意

本工具包含外部竞品驱动与桌面 GUI 自动化，仅用于本地/内部横评；不建议在主仓库 CI 中跑真实模型任务。CI 可只做脚本语法与 fixture 生成 smoke 校验。
