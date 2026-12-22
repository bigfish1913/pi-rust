# 原生扩展联调与兼容性

本文对应 pi-rust [#755](https://github.com/bigfish1913/pi-rust/pull/755) 与
rpi-extension [#578](https://github.com/pi-rust/rpi-extension/pull/578) 所在的堆叠分支。
参考上游 [Pi v1.10.0](https://github.com/earendil-works/pi/tree/v1.10.0) 的扩展协议。
使用源码提交核对功能。工作区版本号不能区分这些分支与已经发布的二进制。

## 构建与执行

以下命令在 pi-rust 根目录执行，假定 `rpi-extension` 在同级目录。示例使用 macOS
的库名。Linux 使用 `.so`，Windows 使用不带 `lib` 前缀的 `.dll`。
预览构建使用本地 SDK，不改动常规扩展的依赖锁。每次创建新的临时输出目录。

```sh
native="$PWD"
ext="$(cd ../rpi-extension && pwd)"
out=$(mktemp -d "${TMPDIR%/}/rpi-qualify.XXXXXX")
cargo build --locked -p rpi-cli -p plugin-stub
(
  cd "$ext"
  cargo build --locked -p rpi-workflow -p rpi-todo -p rpi-provider -p rpi-codemode
  python3 -B packages/rpi-mcp-adapter/build-live.py "$native" "$out/mcp"
  python3 -B packages/rpi-codemode/build-loadout.py "$native" "$out/code"
)
python3 -B scripts/qualify-native-extensions.py "$ext" \
  --mcp-preview "$out/mcp/target/debug/librpi_mcp_adapter.dylib" \
  --codemode-preview "$out/code/target/debug/librpi_codemode.dylib"
```

[联调脚本](../../scripts/qualify-native-extensions.py) 使用回环模型、临时会话、测试动态库和
本地 MCP 子进程。只验证实际发出的协议和写入的记录，不需要真实供应商密钥。
`--native-artifacts` 和 `--extension-artifacts` 可以指定自定义构建产物目录。
单独核验宿主时使用 `python3 -B scripts/native-contract-matrix.py`。

### 独立终端与 Web

在 rpi-extension 的 `packages/rpi-tui` 目录执行 `cargo build --locked --lib --bin rpi-tui`。
在 pi-rust 根目录执行以下命令，查找 CLI 测试程序。

```sh
cargo test --locked -p rpi-cli --lib --no-run --message-format=json | \
  python3 -c 'import json,sys; print(next(v["executable"] for v in map(json.loads, sys.stdin) if v.get("executable") and v["target"]["name"] == "rpi_cli"))'
```

给联调脚本加上 `--installer-tests` 和上一步输出的绝对路径，分别运行独立 `rpi-tui`
和临时安装扩展后的普通 `rpi`。测试要求独立前端的终端状态事件和屏幕内容一致。
该项需要 POSIX PTY。内置 TUI 不参与本次改动。

在扩展仓库的 `packages/rpi-web/frontend` 目录安装锁定依赖，准备 Playwright Chromium
后运行以下检查。

```sh
npm run typecheck
npm run e2e -- ask-dialog.spec.ts dialog-answer.spec.ts extension-tool-presentation.spec.ts
npm run e2e -- dev-web.spec.ts --grep 'native tool presentation'
```

## 验收矩阵

| 能力 | 验收入口 | 关键断言 |
| --- | --- | --- |
| 结构化输出、Schema、参数准备、计量授权与命令执行 | `native-tool-contract-smoke.py`、Agent 的 `tool_output_schema` 和 `tool_program` | 无授权拒绝，执行参数独立传递，重载撤权，错误和计量变更分别授权 |
| 静态及动态工具可见性 | `native-exposure-smoke.py` | 逐一检查五种模式、模型请求、真实执行次数、控制器绑定和 CodeMode 目录 |
| 投影与自动提示 | `native-loadout-smoke.py`、MCP 的 `codemode_smoke.py --loadout` | 只改模型声明和生成的提示，保留显式提示、附加文本、工具选择和输入 Schema |
| 命名空间、发现和等待 | `native-discovery-hints-smoke.py`、`live_native_smoke.py --pending-codemode` | 等待仅匹配指定代次，超时、取消、失败、重连、别名、重载和同名替换不扩大权限 |
| 消息结束与结算前回调 | `native-message-end-smoke.py`、`native-before-settle-smoke.py` | 队列只编辑一次，保留工具身份，预览和冷启动投影一致，原始记录保留，续轮有上限 |
| 上下文与压缩 | `native-context-smoke.py`、`native-overflow-smoke.py`、Harness 的 `durable_session_policy` | 区分手动、阈值及溢出，摘要失败时保留记录，恢复不重放已执行的工具 |
| 独立用量 | `native-usage-smoke.py --codemode` | 宿主关联分支、运行及父子调用，拒绝伪造身份，调整记录不进入模型请求 |
| 声明式展示 | `native-tool-presentation-smoke.py`、`pty_tool_presentation.py`、Web 卡片测试 | 验证真实名称和错误提示，保留原始内容，限制字段、行数和字节数，拒绝控制字符及可执行内容 |
| 供应商与缓存 | `native-cache-controls-smoke.py --provider`、扩展的 `bundle`、`codex`、`reliability` | 重载后查询注册状态，检查三个通用协议的请求体、会话标识和缓存期限，避免泄露凭据 |
| Workflow 与 Todo | `native_workflow_smoke.py --contract-stub` | 执行跨扩展步骤，区分缺失与 JSON null，检查点不保存结果，恢复后不重复已确认步骤 |

## 与上游的边界

- 参见[权限与协议](../native-execution-hooks.md)。新增授权按用户配置的规范库路径绑定到
  当前注册实例。项目配置不能代替用户授权。原生库在宿主进程内执行，只加载可信库。
- `model-only` 允许模型直接调用。`codemode` 和 `deferred` 仍受宿主选择和审批约束。
  按输入生成的发现提示与静态嵌套调用限制分别生效。等待共用五秒预算。
- 消息改写保留工具调用、签名、计量和错误状态。结算前上下文草稿需要额外授权。
  编辑只影响模型投影，旧宿主仍可能读到源文本。历史存储没有提供整批草稿的原子写入保证。
- 工具展示通过受限数据发送到客户端。原生扩展不能把任意组件代码发给前端。重新打开历史时
  使用原始结果，避免在旧调用上套用新注册实例的规则。提问、选择、确认和编辑继续走已有对话框。
- SDK 保留 C ABI 既有布局。Rust 使用方若穷举初始化公开结构体或匹配事件字段，需要检查新增的
  字段。CodeMode 的动态描述和 MCP 动态注册分别使用上述预览构建。正式 SDK、扩展和应用发布
  属于独立操作。
