# 原生扩展联调与兼容性

[联调脚本](../../scripts/qualify-native-extensions.py) 让同一个宿主加载本地构建的测试插件和配套扩展，检查模型实际收到的请求、工具调用和持久化记录。测试使用本地 HTTP 模型、MCP 子进程和临时会话。Provider 测试只读取注册信息和重载结果，使用虚构凭据。只运行可信源码和动态库，临时目录无法隔离原生代码的系统访问权限。

## 构建和运行

本文以 pi-rust [#785](https://github.com/bigfish1913/pi-rust/pull/785) 的宿主和 [rpi-extension `6872d04d`](https://github.com/pi-rust/rpi-extension/tree/6872d04d8a2523e3a8fc946597b606d911795b0e) 为验证基线。记录两个仓库的提交号，便于区分同版本号的不同构建。以下命令从 pi-rust 根目录运行，假定扩展仓库在同级目录。

```sh
native="$PWD"
ext="$(cd ../rpi-extension && pwd)"
out=$(python3 -c 'import tempfile; print(tempfile.mkdtemp(prefix="rpi-qualify-"))')
git rev-parse HEAD
git -C "$ext" rev-parse HEAD
cargo build --locked -p rpi-cli -p plugin-stub
(
  cd "$ext"
  cargo build --locked -p rpi-workflow -p rpi-todo -p rpi-provider -p rpi-codemode
  python3 -B packages/rpi-mcp-adapter/build-live.py "$native" "$out/mcp"
)
```

CodeMode 等扩展使用扩展仓库的锁文件。MCP 的动态工具需要宿主源码中的 SDK，`build-live.py` 会在新目录中生成独立清单。以下示例使用 macOS 库名，Linux 使用 `librpi_mcp_adapter.so`，Windows 使用 `rpi_mcp_adapter.dll`。

```sh
mcp="$out/mcp/target/debug/librpi_mcp_adapter.dylib"
python3 -B scripts/qualify-native-extensions.py "$ext" --mcp-preview "$mcp"
```

若使用自定义 Cargo 输出目录，加上 `--native-artifacts` 和 `--extension-artifacts`，分别指定包含 `rpi` 和扩展动态库的目录。脚本在启动前检查所有输入文件，每次调用使用独立的临时主目录。任一检查失败或超时都会以非零状态退出。默认完成 15 组检查。只运行宿主夹具可用 `python3 -B scripts/native-contract-matrix.py`。

## 可选的 CodeMode 动态描述预览

用同一份宿主 SDK 构建预览库，保留原来锁定版本的 CodeMode 作为对照。以下示例使用 macOS 库名。

```sh
python3 -B "$ext/packages/rpi-codemode/build-loadout.py" "$native" "$out/code"
preview="$out/code/target/debug/librpi_codemode.dylib"
python3 -B scripts/qualify-native-extensions.py "$ext" --mcp-preview "$mcp" \
  --codemode-preview "$preview"
```

预览模式增加 6 组检查，覆盖连接中的命名空间、自动发现、受限选择、混合暴露、精确授权和结构化结果。同时启用双终端验证时共 22 组。

## 可选的双终端验证

需要 POSIX PTY 和 Python 3.11 或更高版本。在扩展的 `packages/rpi-tui` 目录构建独立前端，以避开同名组件库。用宿主 CLI 的测试程序调用实际安装器，在临时目录中安装扩展。

```sh
(cd "$ext/packages/rpi-tui" && cargo build --locked --lib --bin rpi-tui)
installer=$(cargo test --locked -p rpi-cli --lib --no-run --message-format=json | \
  python3 -c 'import json,sys; print(next(v["executable"] for v in map(json.loads, sys.stdin) if v.get("executable") and v["target"]["name"] == "rpi_cli"))')
python3 -B scripts/qualify-native-extensions.py "$ext" --mcp-preview "$mcp" \
  --installer-tests "$installer"
```

双终端检查分别启动独立 `rpi-tui` 和安装扩展后的普通 `rpi`，核对工具选择、终端状态事件、屏幕内容和模型请求。两条路径都要通过。

## 验收范围

| 入口 | 核对内容 |
| --- | --- |
| `native-contract-matrix.py` | 工具契约、静态和动态可见性、上下文、工具展示、缓存控制、溢出恢复、结算草稿及冷启动 |
| `native-loadout-smoke.py` | 仅修改发给模型的声明，验证撤权、非法补丁、Schema 不变和隐藏工具的实际调用 |
| `native-cache-controls-smoke.py --provider` | 实际 Provider 库声明模型、重载注册、敏感字段隔离和三类协议的本地缓存请求 |
| `native-exposure-smoke.py --codemode`、`native-usage-smoke.py --codemode` | 五种工具暴露模式、嵌套调用、父子用量归属和撤权 |
| `live_native_smoke.py` | 延迟发现、受限会话的显式授权与撤销、自动连接和重连，失败调用不重放 |
| `native-discovery-hints-smoke.py` | 输入提示的独立授权、显式选择、按名称与别名匹配、同一批发布中的范围外工具拒绝和真实子调用 |
| `live_native_smoke.py --pending-codemode` | 等待超时与取消、重连代次、同一次 CodeMode 调用内按别名查找、工具单次执行和重载隔离 |
| `codemode_smoke.py` | 自动发现、工具白名单、混合暴露、精确授权和结构化输出 |
| `native_workflow_smoke.py --contract-stub` | Workflow 与 Todo 跨扩展执行、结构化步骤、检查点和分支恢复 |

[Pi v1.10.0](https://github.com/earendil-works/pi/tree/v1.10.0) 是协议对照版本。当前宿主支持的能力和授权方式见[原生执行钩子](../native-execution-hooks.md)。动态 MCP 工具的自动连接与命名空间等待是两项不同能力。Web 浏览器测试和发布验收也需单独进行。
