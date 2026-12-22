# rpi Rust 扩展开发最佳实践

本文是 rpi 创建 Rust `cdylib` 扩展的模型可读规范。扩展是 Rust 原生动态库，
通过稳定 C ABI（`rpi-plugin-sdk`）注册工具、事件处理器、资源发现、Provider
与渲染器，宿主（`rpi` CLI）负责加载与生命周期。创建完整 Agent 项目的默认结构见
`docs` 的 `agent` 主题；本指南聚焦扩展本身的 ABI 与生命周期。

## 1. 扩展模型总览

| 项目 | Rust 原生扩展 |
| --- | --- |
| 安装 | `rpi install crate-name`（预编译协议）；`--build` / `--path`（源码） |
| 入口 | `rpi_plugin_register` C ABI 符号 |
| 开发反馈 | `rpi dev` watch + 热重载；`rpi dev-local` 隔离调试 |
| 静态资源 | `resources_discover` 或随项目放入 `.rpi` |
| 运行环境 | 本机动态库，当前用户权限 |
| 适用场景 | 本地工具、系统集成、性能敏感或纯 Rust 项目 |

推荐用 `rpi extension update [name]` 更新扩展：省略名称时更新全部项目链接扩展和
全局 registry/prebuilt 扩展，指定名称时只更新匹配项。更新保留原来的 Cargo 构建
后端或显式 GitHub 来源；全局通过 `--path` 安装的开发扩展不参与更新。
旧命令 `rpi package update [name]` 仍兼容；项目链接管理命令仍为
`rpi package link`、`rpi package list`、`rpi package unlink`，不改名。

扩展应遵循能力检测：只调用宿主明确提供的 capability，检查 `PluginApi`
对应注册槽位是否为 `Some`。缺少能力时返回清晰错误并优雅降级，不要 panic、
空指针或依赖 `undefined` 语义。

### 先选复用层

写会被 `rpi` 直接加载的 Rust `cdylib` 插件时，ABI 入口和工具/事件注册使用
`rpi-plugin-sdk`。不要把 `rpi-extensions`、`rpi-cli` 或 harness 私有模块链接进
插件；它们属于宿主侧。

如果插件项目还需要 Web/ACP/远程适配器共享的会话、工作区、RPC、事件重放和运行
状态逻辑，可以复用 crates.io 的 [`rpi-extcore`](https://crates.io/crates/rpi-extcore)：

```toml
[dependencies]
rpi-plugin-sdk = "0.29.0"
rpi-extcore = "0.1" # 需要 native RPC / session / workspace 服务时再添加
```

`rpi-extcore` 是普通 Rust 库，不是 `cdylib` 插件入口，也不替代
`rpi-plugin-sdk`。它为适配器提供 `service::Service`、`host::HostSession`、事件订阅、
会话/工作区操作和 `durable::DurableCoordinator` 等可复用模块；运行时需要一个兼容的
`rpi --mode rpc` 可执行文件。它不会自行启动服务端、管理凭据或提供 HTTP/ACP 前端，
也不会创建第二份 transcript。需要它的项目可以这样初始化共享服务：

```rust
use rpi_extcore::service::{self, BackendConfig, Service};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let core = Service::new(BackendConfig::default())?;
    let projects = service::list_projects(&core).await;
    assert!(projects["projects"].is_array());
    core.shutdown().await;
    Ok(())
}
```

如果只需要给 `rpi` 增加一个工具，保持 `rpi-plugin-sdk` 单一依赖并从
`examples/plugin-stub` 开始；只有确实需要协议适配器或共享 native RPC 服务时才加入
`rpi-extcore`。注意它与插件 ABI 的版本策略独立：插件 SDK 跟随宿主 ABI，`rpi-extcore`
按自己的 `0.1` minor line 选择兼容 patch 版本。

## 2. 推荐结构

```text
my-rpi-extension/
├── Cargo.toml
├── README.md
├── src/
│   ├── lib.rs
│   ├── tool.rs
│   └── error.rs
└── tests/
    └── behavior.rs
```

### Cargo.toml

```toml
[package]
name = "my-rpi-extension"
version = "0.1.0"
edition = "2021"
license = "MIT"
repository = "https://github.com/example/my-rpi-extension"

[lib]
crate-type = ["cdylib", "rlib"]

[dependencies]
rpi-plugin-sdk = "0.29.0"
serde_json = "1"
```

`cdylib` 是宿主加载的产物；同时保留 `rlib` 便于 Rust 集成测试。扩展边界只依赖
`rpi-plugin-sdk`，不要依赖 `rpi-cli`、`rpi-extensions` 或 harness 内部模块，
否则插件会和宿主实现耦合。

## 3. ABI 入口

宿主调用统一 C ABI 入口 `rpi_plugin_register`。扩展通常使用 `export_plugin!` 导出入口，
通过 `PluginApi` 注册能力并调用 `api.declare` 声明优先级/平台。示例中的 SDK 在注册前
检查 `abi_version` 和 `struct_size`，将旧宿主缺少的尾部可选槽位补成 `None`，插件可据此
降级。ABI 版本不兼容或必需字段不完整时返回非零状态，宿主报告加载失败。

```rust
rpi_plugin_sdk::export_plugin!(|api| {
    if let Some(declare) = api.declare {
        let status = declare(rpi_plugin_sdk::StbStringRef::from_str(
            r#"{"priority":60,"platforms":["linux"]}"#,
        ));
        if status != 0 {
            return status;
        }
    }
    let Some(register_tool) = api.register_tool else {
        return -1;
    };
    // 构建 StableToolSchema 和 execute/poll/cancel/destroy 函数表，
    // 然后调用 register_tool。完整实现参考 examples/plugin-stub。
    let _ = register_tool;
    0
});
```

`declare` 的 JSON 支持 `priority`（整数，越小越先）和 `platforms`（字符串数组，
如 `["linux","windows","macos"]`）；宿主在分发事件处理器时跳过不匹配的平台。

### 原生扩展兼容性与联调

以下示例对应 pi-rust `0abf18ea9` 和 [rpi-extension `a807366`](https://github.com/pi-rust/rpi-extension/tree/a80736646f3a6bf210af7a7b43d498dfd227cff7)。
宿主源码和 `v1.4.0` 标签的工作区版本号都写着 `1.4.0`，但该标签尚未包含下表的新接口。
这版 rpi-extension 的常规构建固定使用 `rpi-plugin-sdk = "=0.31.0"`。联调时从同一份
pi-rust 源码构建宿主和预览插件，并在运行时检查可选 ABI 槽位或 RPC 能力。

| 能力 | 调用方及验证入口 | 兼容与授权边界 |
| --- | --- | --- |
| 动态工具、按需搜索和 CodeMode | [MCP 预览构建与测试](https://github.com/pi-rust/rpi-extension/blob/a80736646f3a6bf210af7a7b43d498dfd227cff7/packages/rpi-mcp-adapter/README.md#direct-deferred-and-codemode-tools) | 常规构建保留五个固定工具。动态注册、用户选择和执行审批分别生效。 |
| [会话工具 RPC](../session-tools-rpc.md) | 控制端检查 `ready.sessionToolsVersion` 和 `supportedCommands` | 直接调用仅限当前会话允许的工具。绑定变化后重新取得 `schemaId` 并确认。 |
| [执行钩子](../native-execution-hooks.md)、上下文和压缩 | `register_execution_hook`、`register_context_source`、`register_context_transform`、`register_compaction_handler` | 检查注册返回值。依赖策略钩子的功能在注册失败时应停止执行。 |
| [事件](../plugin-events.md)和[服务](../plugin-services.md) | Workflow 调用 Todo 创建任务，Run Stats 接收 `todo.changed` | `plugin-events.json` 授权单向主题。`plugin-services.json` 单独授权客户端、提供方、服务名和版本。 |
| [动态命令](../live-commands.md) | [预览构建与三插件联调](https://github.com/pi-rust/rpi-extension/blob/a80736646f3a6bf210af7a7b43d498dfd227cff7/docs/native-live-commands.md#build-and-verify)，独立 `rpi-tui` 的 `pty_live_commands.py` | `plugin-commands.json` 授权命令前缀。执行已选命令时回传 `liveCommandId`，避免命中同名替换项。 |

事件、服务和动态命令的用户授权跟随动态库的规范路径。同一路径上的升级会沿用授权。
只对受信任的安装目录授权。共享 Host 和精确资源会话不启用这三类授权文件。

### 会话启动后注册工具

工具定义在加载时已知时，直接用 `register_tool`。如果连接 MCP 服务后才获得工具列表，
可为每个插件实例保存自己的 `PluginApi` 副本，在会话启动事件或后续回调中调用
`rpi_plugin_sdk::register_tool_live`，传入 `LiveToolSchema` 和四个生命周期回调。
旧宿主可能缺少可选槽位，精确资源会话默认拒绝动态注册。遇到 `REGISTER_TOOL_LIVE_UNSUPPORTED`
或 `REGISTER_TOOL_LIVE_UNAVAILABLE` 时，可沿用已获授权的固定入口，保留原有工具选择。

注册成功会返回正整数令牌。宿主异步刷新工具目录，后续运行按当前允许范围和用户选择使用新工具。
同一次运行沿用已有快照。多个工具共用 `execute` 时，对象或空参数中的 `__rpi.liveToolToken`
对应注册返回值，`__rpi.toolName` 是宿主提供的工具名。按令牌查找本实例的实现并核对名称，
缺失或不匹配时拒绝调用。数组和标量参数不携带这些字段。不要将令牌持久化或用作授权凭证。

使用原实例的 `unregister_tool_live(&api, token)` 撤销工具。已受理的调用继续完成清理，
旧引用不能再发起调用。重载或关闭会话后丢弃旧令牌。重复注册同名工具会失败，可调用
`update_tool_live(&api, token, schema)` 原子更新描述和参数，保留原名和执行回调。成功时用
返回的新正整数令牌替换旧令牌。失败时保留原绑定。旧宿主缺少更新槽位时返回
`REGISTER_TOOL_LIVE_UNSUPPORTED`。先注销再注册会产生空档，不能保证失败时保留原工具。

### 批量发布和按需搜索

使用 SDK 默认的 `json` 功能时，`replace_live_tools` 可一次撤销和发布多项定义。每批共用一组
生命周期回调。下面的插件把一个工具设为按需搜索，把另一个工具留给用户手动启用。

```rust
let definitions = [
    serde_json::json!({
        "name":"lookup_order", "description":"按订单编号查询状态",
        "parameters":{"type":"object", "properties":{"id":{"type":"string"}}, "required":["id"]},
        "exposure":"deferred", "promptSnippet":"查询订单状态",
        "promptGuidelines":["调用 lookup_order 前确认订单编号。"]
    }),
    serde_json::json!({
        "name":"order_report", "description":"生成订单报告",
        "parameters":{"type":"object"}, "defaultActive":false
    }),
];
let tokens = rpi_plugin_sdk::replace_live_tools(
    &api, &[], &definitions, execute, poll, cancel, destroy,
)?;
```

第二个参数列出本次要撤销的旧令牌。空数组表示只新增，定义数组为空则只撤销。成功时按定义顺序
返回新令牌，未列出的工具保持不变。重复名称、其他实例的令牌、无效字段或超出配额会拒绝整批。
批量 JSON 最多 1 MiB，每会话最多 128 个动态工具，定义含提示单项最多 64 KiB，合计最多 512 KiB。
旧宿主缺少批量接口时返回 `REGISTER_TOOL_LIVE_UNSUPPORTED`。插件应保留原调度表，避免逐条重试造成部分生效。

`defaultActive` 默认开启。设为 `false` 后工具保留在目录中，可用 `/tools` 或 `SetActiveTools`
显式启用。`exposure` 默认 `direct`。设为 `deferred` 后，模型先调用 `tool_search`，例如
`{"query":"lookup_order","limit":1}`。搜索按名称和描述匹配，默认返回 5 项，最多 8 项。
只有成功搜索命中的工具会从下一次模型请求起加载参数定义和提示，作用域限本次运行。提示只加入
宿主生成的系统提示，显式指定的系统提示保持原样。工具白名单须同时允许 `tool_search` 和候选工具。
禁用搜索不会将候选工具改成直接暴露。调用仍经过参数校验和审批。

查询时在 RPC `get_available_tools` 或插件 `GetActiveTools` 参数中传 `{"includeMetadata":true}`，
可从 `catalog` 读取工具来源、激活状态、默认选择、暴露方式和是否可搜索。`liveOnly` 限定动态工具，
`includeSchemas` 增加参数定义。`active` 指允许参与运行，按需工具在搜索前不会向模型声明。
动态工具的 `ownerId` 标识本次插件注册实例。受限的调用上下文只能查询自身范围内的名称。

### CodeMode 专用工具

批量定义中的 `"exposure":"codemode"` 让工具只在已启用的 CodeMode 顶层程序内可用。
模型常规请求不会携带这些工具的 Schema 或提示，`tool_search` 也不会加载它们。工具仍保留在
控制端目录。查询元数据时，`codeModeCallable` 表示该专用工具和入口当前均启用，实际调用还需审批。

宿主识别由可信原生扩展静态注册的 `codemode`，要求它声明顺序执行和参数扩展字段
`"x-rpi-codemode":1`。同名控制端工具、动态工具及嵌套程序不能获得专用目录。原生扩展具有
宿主进程权限，请只加载可信的库。通过 `ToolProgram` 进入的每个子调用沿用参数校验、审批、
执行记录和取消流程。若在程序运行中撤销目标，旧目录不能启动新的调用。禁用或缺失入口时不会
回退为模型直接调用。显式白名单需同时包含 `codemode` 和允许的目标工具。

`GetActiveTools` 的 `liveDiscovery` 上下文包含 `codeModeAvailable`，插件可据此决定是否启动
仅供代码调用的服务。批量接口原有的 `defaultActive` 和精确会话授权对这类工具同样生效。

### 后台工具发现

原生插件的注册工作线程可调用 `GetActiveTools` 并传入 `{"liveDiscovery":"mcp_list"}`。
这里的名称是启动后台发现所需的已激活入口。宿主确认该入口有效且当前注册表允许动态工具后，
在 `liveDiscovery` 中返回当前工具上下文，包含 `cwd`、可选 `sessionId` 和 `projectResourcesAllowed`。
显式设置的 Agent 主目录由 `agentDir` 提供。使用项目文件在后台启动服务还需 `projectStartupApproved`
为真。此字段要求显式 `--approve` 或已保存的项目信任决定。旧宿主缺少上下文时，插件应保持手动发现。

`reviewRevision` 变化表示应重新查询本实例获准的名称。后台发现只连接用户明确选择的服务，
不得自行授予工具权限。退出时取消并回收发现线程，连接恢复后重新获取工具目录，不重放执行请求。

### 精确资源会话的临时授权

选择 `only` 或 `none` 时动态表始终封闭。`default` 模式加载原生扩展时，支持审核的宿主在
`get_resource_state` 返回 `liveToolReview: true`。未获允许的注册返回 `REGISTER_TOOL_LIVE_UNAVAILABLE`，
宿主只记录本实例申请的名称，不保留待执行回调。申请目录每会话最多 128 项，名称为 1 至 128 个
ASCII 字母、数字、下划线或连字符。授权不更改资源声明、指纹或项目默认配置。

插件工作线程可使用注册实例的 `PluginApi.user_data` 调用 `GetActiveTools`，传入
`{"livePublication":["lookup_order"]}`。支持审核的会话返回 `reviewed: true`、本实例获准的
`allowed` 名称和仍有效的 `current` 令牌。普通会话返回 `reviewed: false`。旧宿主可能忽略此字段。
不要把令牌传给模型。获准后需重新发布，撤销后旧令牌失效，重新授权不会恢复旧令牌。

可信控制端先检查 `ready.supportedCommands`。`get_live_tool_access` 和 `set_live_tool_access`
都要求当前 `sessionId` 与 `hostId`。查询返回 `revision` 和 `requests`，每项包含 `ownerId`、
`name`、`allowed`、`registered` 和 `extensionIndex`。通过 `get_resource_state.loadedExtensions`
对应下标显示真实加载路径。控制端仅在用户明确确认后发送写入，额外传入
`"change":{"ownerId":7,"expectedRevision":3,"names":["lookup_order"],"allow":true}`。
值必须来自最新回读。撤销使用 `allow:false`。旧版本、跨宿主、未知名称或实例均会被拒绝。
授权仅在空闲时接受，撤销立即阻止新调用。已受理的调用可以结束。关闭或重启宿主清空授权。

### 可选：共享插件映像

Unix 上的 `rpi --host [area]` 在同一区域的 Host 进程内并发运行多个独立会话。
进程当前目录和环境变量由所有会话共享。插件工具应使用 `__rpi.cwd` 解析相对路径，
启动子进程时显式指定工作目录。每次注册都应在关闭时释放自己持有的资源，
包括监听端口、文件和后台线程。原生崩溃和资源泄漏可能影响同一区域的其他会话。

在同一 agent 目录下，支持共享的插件会在 `local-host-v1/plugin-images-v1/` 为每个源路径保留一份映像。
从磁盘缓存加载前会逐字节核对源文件，通过硬链接固定本次加载的版本。更新插件不会改变运行中
的会话。写入新映像后，宿主会按修改时间优先清理较旧的缓存，尽量保留在 128 项、总计
1 GiB 以内。单个映像超过 1 GiB 时跳过缓存。缓存不可用或跨文件系统时回退到临时副本。
可在 Host 停止后删除该目录以释放空间。

支持此功能的 Unix 本地 Host 可在多个会话中复用同一版本的 `cdylib` 映像。插件通过
自身导出的 `rpi_plugin_shared_sessions_v1` 符号选择启用。宿主检查符号归属，标记函数体留空。
未导出该符号的插件在该 Host 中继续使用各会话的独立映像。共享只涉及映射的库，
每次注册仍有独立的 `PluginApi`、回调上下文、注册表和关闭流程。注册入口仍是
`rpi_plugin_register`，统一 C ABI 仍为 v4。较旧的兼容宿主和其他加载路径忽略标记，
照常调用标准入口。插件仍须检查自己使用的可选槽位。

包含该宏的 SDK 可用 `rpi_plugin_sdk::export_shared_plugin!(register);` 替换
`export_plugin!(register)`，其中 `register` 的签名为 `fn(&PluginApi) -> i32`。
宏同时导出标准入口和共享标记。可从 pi-rust 的 `v0.29.1-preview.1583` 源码标签
取得该宏，例如用以下 Git 依赖。该标签的 SDK manifest 版本为 `0.29.0`，
crates.io 发布的 `0.29.0` 和 `0.3.20` 均没有此宏。

```toml
[dependencies]
rpi-plugin-sdk = { git = "https://github.com/bigfish1913/pi-rust", tag = "v0.29.1-preview.1583" }
```

使用没有该宏的已发布 SDK 时，例如 `=0.8.3` 或 `=0.3.20`，可保留 `export_plugin!`，
并在同一个 `cdylib` 显式导出等价的标记。`0.8.3` 提供 `register_plugin_lifecycle`。
`0.3.20` 未声明该槽位，适合只依靠单次调用 handle 等现有机制就能安全回收资源的扩展。

```rust
rpi_plugin_sdk::export_plugin!(register);

#[cfg(unix)]
#[unsafe(no_mangle)]
pub extern "C" fn rpi_plugin_shared_sessions_v1() {}
```

启用前确认以下约定：

- **注册上下文**。宿主在调用注册入口的线程上绑定本次注册，所有 registrar 都在该次
  调用返回前同步调用。`&PluginApi` 只在注册期间借用。如需在回调中调用宿主，复制所需
  函数指针及对应的 `api.user_data` 到本次注册的状态中。`api.user_data` 是宿主拥有的
  不透明指针，只能按对应宿主 API 的约定使用。为接受插件 `user_data` 的回调传入插件
  自己的注册上下文。原生宿主会把注册时的宿主 `user_data` 传给 slash command 回调。
  ABI v4 的 `ToolExecuteFn` 不接收注册上下文。需要调用宿主的工具使用宿主注入的
  `__rpi.runtimeHandle` 绑定当次调用。需要访问注册私有状态的工具还要绑定注册归属，
  同一个 session ID 在 reload 期间可能对应两次注册。单次调用状态由 `StepHandle` 持有，
  `destroy` 负责回收。
- **关闭和注册失败**。需要跨调用存活的资源时，先检查并成功注册 `register_plugin_lifecycle`，
  再启动后台工作或把上下文交给其他 registrar。检查返回值，钩子注册失败时由插件回收
  尚未交出的资源。注册入口在部分注册后返回非零（含 SDK 捕获 panic）时，宿主丢弃该次
  注册的部分结果，并仍调用已成功安装的关闭钩子。`begin` 只通知本次注册停止接单并取消在飞工作，须幂等、
  非阻塞，不调用宿主。宿主在飞 FFI 调用与字符串释放完成后，在清理线程调用 `finish`，
  由它 join 本次注册的后台工作并释放资源。确认相关工作都已结束后才释放上下文并返回 `0`。返回非零
  会让宿主保留该映像及宿主回调上下文。缺少槽位时，只启用有独立安全回收路径的能力。
- **共享状态**。注册可同时发生，旧注册在关闭或 reload 时，其他注册仍可工作。全局
  `static`、`OnceLock` 和缓存随映像存活，只适合线程安全且与会话生命周期无关的数据。
  关闭最后一个会话后 Host 仍可保留原映像，同一产物 reload 时也可能复用它。每次注册
  都应初始化自己的状态，避免把宿主上下文、取消标记或会话资源放进全局单例。替换插件
  文件后，新注册可使用新映像，仍在使用旧映像的注册继续保有各自的引用。

### 能力检测

每个注册槽位都是 `Option`。注册前检查 vtable slot 是否为 `Some`，缺失时返回
清晰错误；不要依赖空指针或 panic 表达不支持。宿主对未知 runtime action ID
返回结构化错误，不会进入分发。runtime action 使用 SDK 的 `RuntimeActionId`
定义（含 `GetCliFlag`、`UiDialog`），不要自行假定数字范围。

### 一次性通知

`RuntimeActionId::UiNotify` 接受 `{"message":"索引已更新","notifyType":"info"}`。
`notifyType` 兼容 Pi 的 `info`、`warning` 和 `error`，省略时按普通通知展示。
调用返回时通知已排队。RPC 客户端收到 `type: "extension_ui_request"`、
`method: "notify"`、`id`、`message` 和可选的 `notifyType`，无需回包。
消息最多 4096 字节，等待展示的队列最多 32 条。

### 不写 unsafe 也能写插件

ABI 的字符串与步骤返回都是裸指针，SDK 提供一组宏把契约收在自己这一侧。用它们写出的
工具、命令、事件、渲染器和 runtime action 代码可以整体开 `#![deny(unsafe_code)]`：

| 形状 | 宏 |
| --- | --- |
| 事件回调 | `event_handler!` |
| 命令 / 提示 / 资源发现回调 | `string_handler!` |
| 工具 `execute` | `execute_handler!` |
| 调用 runtime action | `call_action!(api, id, args)` → `(rc, body)` |
| 读 ABI 字符串（不释放） | `stb_text!(value)` |
| 读并回收 ABI 字符串 | `stb_take!(value, free)` |
| 回收工具步骤结果 | `take_step!(result)` / `take_step_with!(result, free)` |

它们不改 C ABI，只是把 `unsafe` 收敛到 SDK 内部。仍然需要自己写 `unsafe` 的有三种：
手写 trampoline；`ProviderRequestFn` / `ProviderStreamRequestFn`（读请求、写 `out`，见
`examples/plugin-stub/src/lib.rs`）；以及需要在每次调用里堆分配状态的工具 handle
（`Box::into_raw` / `from_raw`）。`crates/rpi-plugin-sdk/tests/safe_macros.rs` 在
`#![deny(unsafe_code)]` 下覆盖了宏能覆盖的路径。

### 独立子任务

`GetExecutionContext` 返回当前模型身份、thinking、活动工具、cwd 和会话 ID，
不包含凭据、认证头或 endpoint。`IndependentRun` 提供 `start/poll/cancel/dispose`，
在独立内存会话中继承有效 provider 绑定、项目工具和父审批 UI，不重入父 lane。
工具范围只能缩小，预算和取消由宿主管理。旧宿主不支持时必须明确报错，
不能静默退回重新解析默认配置的子进程。详见 [子 agent 协议](subagents.md)。

### 输入框草稿与补全

Pi 的 `ui.getEditorText()`、`ui.addAutocompleteProvider()` 与
`RegisteredCommand.getArgumentCompletions` 在 rpi 侧对应三条通道：

- `GetEditorText`（32）：`{}` → `{"text":"...","cursor":N}`（`cursor` 为字节偏移）。
  永不报错：无编辑器的宿主返回空草稿，按「没有草稿」退化而不是报错。
  `EditorChange` 事件仍按设计不携带文本，不要用它攒本地副本。
- `api.register_autocomplete_provider`：查询 `{"text","cursor","line","linePrefix"}`，
  返回 `{"items":[{"text","label"?,"description"?,"insertSpace"?,"isDirectory"?}]}`。
  返回 `1` 或空列表表示「没有意见」，宿主管继续问下一个插件并最终回落内置
  file/slash provider；插件 provider 排在内置之前。
- `api.register_command_completions`：先注册命令，再为该命令挂参数补全。参数
  `{"argumentPrefix":"con"}`，返回 `0`/`1`（命令不属于本插件）/`-1`（不在注册期）。

两个槽位都追加在 vtable 尾部、不改 ABI 版本；旧宿主为 `None` 时跳过注册，
不能因此中止插件注册。补全在 TUI 线程上每帧询问，handler 必须线程安全且快速返回。

## 4. 工具生命周期：execute → poll → cancel → destroy

工具导出四个 `extern "C"` 函数，宿主按固定协议驱动：

- `execute` 解析宿主传入的 JSON（owned `StbString`，用 `free_with` 释放），
  创建每次调用独立的 handle（`Box::into_raw`）。
- `poll` 必须非阻塞；未完成返回 `Pending`，完成返回 `Done` 或 `Err`。
  `partial_cb` 在 poll 内同步调用。
- `cancel` 只设置线程安全取消标记，必须幂等，不能释放 handle。
- `destroy` 由宿主最终调用一次并释放 handle（空指针 no-op）。

所有权协议：

- 宿主产生的 `StbString`（execute 的 params、事件 payload）由插件通过宿主的
  `free_string` 释放。
- 插件产生的 `StbString`（done 结果、partial 进度、resources_discover 的 out）
  由宿主通过插件注册时提供的 `plugin_free_string` 释放。
- 每个 `extern "C"` 边界都不能 unwind；插件内部捕获 panic 并转换为错误结果。

完整、可运行的 ABI 模板位于 `examples/plugin-stub/src/lib.rs`。创建新工具时先
复制生命周期骨架，再替换参数 schema 和领域逻辑，不要重新设计所有权协议。

### 注入到工具参数里的宿主上下文

宿主在把参数交给插件**之前**，会往这次调用的 JSON 参数里加一个保留键
`__rpi`（`rpi_plugin_sdk::HOST_CONTEXT_KEY`）：

```json
{ "action": "add", "text": "…",
  "__rpi": { "cwd": "D:\\Projects\\pi-rust",
             "sessionId": "01adb026-7230-708b-855b-91eab6b056b8",
             "projectResourcesAllowed": true } }
```

- **模型看不到、也写不了。** 注入发生在模型参数解析之后、`execute` 之前，不
  会进 `ToolExecutionStart`/`Update` 事件，也不会进会话日志；模型若碰巧传了同
  名键，宿主的值覆盖它。
- **这些字段都可能缺失。** 拿不到工作目录时没有 `cwd`；临时会话可能没有
  `sessionId`；旧宿主也可能省略整个键。CLI 用 `projectResourcesAllowed` 表示
  当前 `cwd` 是否允许加载项目资源。字段为 `false` 或缺失时，宿主没有给出这项授权。
- **所以 tool 的参数类型必须容忍未知的顶层字段。** 用 `serde_json::Value`
  取值天然满足；给参数定义 `#[serde(deny_unknown_fields)]` 的结构体会直接失败。
- 内置工具不走这条路——它们从 harness 直接拿到 `ExecutionToolContext`。

需要"每个会话一份状态"的插件就用 `sessionId` 做键（`rpi-todo` 存
`.rpi/todos/<sessionId>.json`，一条会话一个文件），取不到时退回项目级并**在
回复里说明**，不要编一个共享的伪会话——那正是它要解决的问题。

### 模型上下文中的临时工具结果

成功的工具结果可在 `details["rpi.providerContext"]` 放入下列指令之一。适合会重复
查询的大型临时数据，例如工具目录。为 `group` 使用扩展自己的命名空间。

```json
{"action":"retain","group":"example.catalog","target":"database","items":["lookup"],"additionalTurns":0}
{"action":"forget","group":"example.catalog","target":"database","item":"lookup"}
```

- `retain` 让紧接工具结果的第一次模型请求看到完整内容，直到有匹配的 `forget`
  或超过保留轮次。`additionalTurns` 最多按 20 计算。错误、取消和待定助手消息不计入。
- `forget` 只影响同组且之前保留的结果。`target` 和 `item` 可分别省略；省略时
  对该维度不作筛选。任一保留条目匹配时，整个结果的模型正文过期。
- 过期结果在发给模型时保留原工具调用对应关系，并用短提示替换正文。完整结果仍在
  会话历史里，`retain` 正文不会进入压缩摘要。错误结果不应用这些指令。

## 5. 事件处理器、资源发现与 Provider

### 事件处理器

通过 `api.register_event_handler` 按 `EventTag`（36 类）订阅：

- **会话生命周期**：`SessionStart`、`SessionBeforeSwitch`、`SessionBeforeFork`、
  `SessionBeforeCompact`、`SessionCompact`、`SessionBeforeTree`、`SessionTree`、
  `SessionShutdown` 等。这些标签在 rpi 里都不带 payload（`data_text()` 为空串），
  能用它们判断“分支变了”，但拿不到是新建、fork 还是导航；详见
  [生命周期事件](lifecycle.md)。
- **Agent 循环**：`BeforeAgentStart`、`AgentStart`、`AgentEnd`、`AgentSettled`、
  `TurnStart`、`TurnEnd`、`MessageStart`/`MessageUpdate`/`MessageEnd`、
  `ToolExecutionStart`/`Update`/`End`、`ToolCall`、`ToolResult`、`UserBash`、`Input`。
- **rpi 特有 / UI**：`BeforeTuiStart`（TUI 初始化前）、`UiPromptStart`/`UiPromptEnd`。

处理器收到 `StablePluginEvent`，不得释放事件里的字符串（宿主 fan-out 后统一释放）。
返回 `0` 成功；返回 `EVENT_HANDLER_ABORT` 表示 veto。

### 生命周期 veto

`BeforeTuiStart` 是带 veto 语义的 rpi 专有钩子：第一个返回 `EVENT_HANDLER_ABORT`
的处理器中止启动，CLI 以退出码 `3` 退出（用于"进入 TUI 前必须先建立外部连接"）。
`SessionStart`/`SessionShutdown` 的 veto 只是 advisory。分发带超时，慢处理器不会
无限阻塞主流程。

### 资源发现

`api.register_resources_discover` 注册 handler，宿主在 `startup`/`reload` 时
fan-out 到所有已注册 handler，合并返回的 `{skillPaths, promptPaths, themePaths}`。
单个 handler 报错不中止 fan-out。`out` 是插件拥有的 `StbString`，宿主通过插件
注册时给的 `plugin_free_string` 回收。

`themePaths` 是具体的主题 JSON 文件路径（pi 契约，与 skills 的 dir-or-file 双兼容
不同），会按文件名（stem）并入 `/theme` 选择器，优先级在静态主题目录之后。路径
不归属到具体扩展（v1 差异）：同名冲突时静态目录主题胜出，诊断信息只能给出路径。

### Provider 与渲染器

推理 provider 的目录、认证、执行绑定与验收要求见本文末尾的「Provider 接入规范」。

`api.register_provider` 注入自定义 LLM Provider（`provider_id`/`base_url`/
`api_style` + `request_fn`）。`register_message_renderer`/`register_markdown_transformer`/
`register_entry_renderer` 注册消息渲染能力。这些槽位都可能为 `None`，使用前必须检测。

渲染器的 JSON 契约是：markdown transformer 接收并返回 `{"markdown":"..."}`；message
renderer 接收消息或自定义消息 envelope（例如
`{"customType":"token-usage","usage":{...}}`）；entry renderer 接收
`{"customType":"...","data":...}`。message/entry renderer 返回
`{"text":"...","markdown":true|false}` 或 `{"lines":["..."]}`。输出是一个
transcript 行/组件，不是任意组件树；`out` 由插件分配并由宿主通过注册时提供的
`plugin_free_string` 回收。

**内容由扩展提供，布局与生命周期由宿主控制。** 普通工具结果和命令返回的
`kind: "message"` 都是转录内容；`markdown: true`、`lines` 或自定义 renderer 只改变
内容表现，不意味着底部常驻。宿主把转录内容放进实时消息区，后续回复显示在它下面；
浏览旧历史页时，新到达的流式消息不会修改旧页。在旧页显示的临时命令消息随该页退休。
plan/todo 由宿主在原始转录位置更新与重放，
扩展不应通过终端光标移动或直接重绘实现“固定面板”。需要临时选择器、输入对话框或
状态栏时，使用宿主已提供的对应交互能力；不要把普通消息当作这些专用 UI 的替代品。
本规则不新增布局参数、ABI 或持久化格式。

渲染器**只在交互式 TUI 中调用**：`--mode rpc` 和 `-p` 不调用任何渲染器，渲染结果也不进入
事件流，所以远程客户端要自己渲染 transcript。会话建立时 stderr 上的
`renderers: N markdown-transform, N message-render, N entry-render (active)` 只报告
注册数量，不代表当前模式会用到它们。

三个槽位的合并语义不同，不要混用：

- `register_message_renderer` / `register_entry_renderer`：按注册顺序逐个尝试，
  **第一个返回 `rc == 0` 且 JSON 可解析的响应胜出**，其余不再调用；返回非 0 或响应不可
  解析表示「这个类型我不处理」，宿主继续问下一个 renderer。所以「不处理」要用非 0 返回码
  表达，返回空对象不算弃权。
- `register_markdown_transformer`：**链式**，每个 transformer 的输出是下一个的输入，最后
  一个的输出交给 Markdown 渲染。返回非 0 或 panic 会**终止整条链**并保留当前文本；响应里
  没有字符串 `markdown` 字段时只跳过这一个 transformer，链继续。

其余固定行为：

- entry renderer 的 `data` 可能为 `null`（自定义条目没带 `data` 时），不要假定它是对象。
- TUI 在调用 entry renderer **之前**就由宿主原位重放 `plan-mode`、`todo`、`todo-state`；
  为这三个 type 注册渲染器不会被调用。
- `{"lines":[…]}` 会以 `\n` 拼成**一个**纯文本行，不是每行一个组件；需要多行时自己在
  `text` 里带换行。
- entry renderer 可返回 `rc == 0` 与 `{"display":false}`，明确表示「已处理但隐藏」：
  不添加组件或空行，不执行原始条目兜底，也不再询问后续 renderer。仅布尔值 `false`
  生效，且优先于 `text`/`lines`；缺省、`true`、字符串 `"false"`、`null` 等保持旧行为。
  非 0 返回码仍是「不处理」，不能用来隐藏。此字段仅适用于 entry renderer，不改变
  message renderer、Markdown transformer、持久化或模型上下文。旧宿主可能忽略该字段
  并显示兜底文本；插件未加载时也维持原有兜底。该能力不新增实时 entry 事件。
- message renderer 的响应既没有 `text` 也没有 `lines` 时，TUI 降级显示 `[customType]`；
  entry renderer 除显式 `display:false` 外，响应缺这两个字段时改由宿主自己的条目文案显示。
- message renderer 除渲染自定义消息外，还会以
  `{"customType":"token-usage","usage":{...}}` 被调用一次以生成用量文本，因此要能容忍这个
  payload（没有匹配的 type 时返回非 0）。

`api.register_streaming_provider` 注入**流式** Provider。注册时同样提供 provider ID、
端点、API style 和字符串释放回调；流式 request fn 另有逐块回调 `emit`、
`emit_user_data`、可选控制面 `control` 和当前宿主恒为 `None` 的 `completion`。
插件在请求还没结束时调用 `emit`，把增量推给宿主：

```json
{"type":"text_delta","contentIndex":0,"delta":"hello "}
{"type":"thinking_delta","contentIndex":1,"delta":"weighing"}
{"type":"toolcall_delta","contentIndex":2,"delta":"{\"path\""}
```

宿主把这些信封即时映射成 `AssistantMessageEvent`（`TextDelta`/`ThinkingDelta`/
`ToolCallDelta` 等），所以 TUI 会在模型还在生成时就开始渲染，而不是等整段返回。
可用的 `type`：`start`、`text_start`/`text_delta`/`text_end`、
`thinking_start`/`thinking_delta`/`thinking_end`、
`toolcall_start`/`toolcall_delta`/`toolcall_end`、`usage`；未知 `type` 会被忽略
（向前兼容）。

`toolcall_end` 可带可选的 `recorded` 字段，表示该调用已在远端执行过：宿主把它当作已完成的
工具结果，绝不在本地再次执行（形状与版本规则见 `docs/rpi-tool/extension-authoring.md`）。
`capabilities.recordedToolCalls` 是宿主能解码的最高 `recorded` 版本，插件只能在它 `>= 1` 时
发送 `recorded`；旧宿主没有这个键，会忽略 `recorded` 并执行调用。SDK 桥接会自动执行这条检查。
流中带过 `recorded` 的调用在 `out` 中必须是同一 `id`、`name` 和 `arguments`：缺少记录时宿主
会补上，冲突或缺失则这一轮以 `Error` 结束。

两点约定：

- **`out` 仍是最终消息。** 回调只负责增量；插件返回时写入 `out` 的完整
  `AssistantMessage` 才是终态 `Done`/`Error` 的载荷。宿主会在终态之前补一个
  `Start`，因此即使插件一个块都没发，事件流也是合法的。
- **回调的所有权与工具 partial 一致。** 每个 chunk 都是插件分配的 `StbString`，
  宿主用插件注册时给的 `plugin_free_string` 回收；`emit`/`emit_user_data` 只在本次
  请求期间有效，插件不得保存。

该槽位同样追加在结构体末尾且可为 `None`：面向旧宿主时应降级到
`register_provider`（一次性）而不是拒绝加载。同一个 `provider_id` 先注册一次性、
再注册流式时，流式会原地替换该记录（流式是一次性的超集）。完整可运行示例见
`examples/plugin-stub/src/lib.rs` 的 `on_provider_stream_request`。

**取消——同一个方法，插件自行决定。** 没有单独的「可取消」注册：
`register_streaming_provider` 只有一个方法、一个签名，request fn 永远会收到一个
`control` 参数（宿主提供的同步控制面）。要不要轮询它由插件决定：

```rust
// 每个 SSE frame 之间；真实 provider 通常在这里阻塞在 socket read 上
if (control.is_cancelled)(control.user_data, ProviderChunkKind::Content as u32) != 0 {
    return 1; // 调用方已经走了
}
```

- `is_cancelled(user_data, chunk_kind)` 非阻塞轮询：`Content`（0）是模型输出，
  `Structural`（1）是 `start`/`*_end`/`usage` 这类收尾帧。取消后宿主确认结构帧、
  拒收内容帧；已发出终态后的收尾帧会被丢弃，不再更新已结束的消息。
- `wait_cancelled_ms(user_data, timeout_ms)` 是阻塞版，供无法轮询的循环使用；
  已取消时立即返回，不会睡满超时。

取消信号来自 `options.signal`（与内置 provider 同一个 `CancellationToken`）。
取消后宿主会 latch 控制面、停止转发内容 delta，并**立即**发出
`Error { reason: Aborted }` 终态，不再等一次没人要的完整生成。`emit` 对内容帧返回
非 0 也算同一信号。

取消终态保留已经转发的内容、模型标识和用量。尚未退出的插件持有 DLL 引用直到请求
返回；它之后写入 `out` 的成功结果不会覆盖已发出的取消终态。

轮询是可选的：不轮询就照常把整段推完，宿主仍会停止转发内容帧并立刻结束该轮；轮询则
能在最早一个可检查点退出、省掉剩余生成。`control` 为 `null`（不支持控制面的宿主）时
当作「不可取消」，不要拒绝加载。

`completion` 参数在当前宿主上**恒为 `None`**：本宿主不允许插件在 request fn 返回后
继续回调，插件必须在 request fn 内收尾并写 `out`；ABI 保留该参数只是为了将来扩展
不必再改签名。

插件只需按 流式 → 一次性 逐级降级（流式槽位缺失或为 `None` 就退到一次性）。骨架见
`examples/plugin-stub/src/lib.rs` 的 `on_provider_stream_request`（不轮询）与
`on_cancellable_provider_stream_request`（轮询）。

## 6. Rust 工具设计最佳实践

1. 把领域逻辑写成普通 Rust 函数，FFI 函数只负责转换、生命周期和错误映射。
2. 对普通逻辑写 `rlib` 单元测试；对 ABI 注册、加载和卸载写至少一个宿主 smoke test。
3. Schema 和实现使用同一字段命名，拒绝未知字段；对路径、URL、命令、数量和输出大小设置上限。
4. `poll` 不执行长时间阻塞任务。耗时工作放入线程/任务，handle 保存状态；取消标记必须能让任务在有限时间内结束。
5. 共享可变数据使用明确同步，会话和单次调用的状态分别由注册上下文和调用 handle 持有。
6. runtime action、provider、renderer、event handler 和 resources handler 都是可选能力；注册前检查 vtable slot。
7. 插件注册失败返回非零；单个工具执行失败返回结构化错误，不要让整个宿主退出。
8. README 记录工具 schema、权限边界、持久化文件、网络访问、支持平台和卸载方式。

## 7. 使用 rpi dev 开发

在扩展 crate 目录运行：

```bash
rpi dev
```

rpi 会通过 Cargo metadata 识别当前 `cdylib`，首次编译后把版本化副本放在工作区
`.rpi/extensions/.dev/`，启动正常 TUI，并监控 `src/`、`build.rs`、package/workspace
`Cargo.toml` 和 `Cargo.lock`。源文件变化后会自动编译并走现有 reload 流程；编译失败
会保留当前已加载版本。

多扩展 workspace 必须明确选择 package：

```bash
rpi dev --package rpi-todo
rpi dev -P rpi-webfetch
```

其他模式：

```bash
rpi dev --release
rpi dev --no-watch
rpi dev-local
rpi dev --package rpi-todo -- --model gateway/model
```

调试单个扩展时使用 `rpi dev-local`（等价于 `rpi dev --local-only`）。它只加载当前
编译的扩展、当前项目目录的 skill/prompt，以及该扩展发现的 skill/prompt；不会扫描
全局扩展、已安装 Pi 包或其他项目资源，避免同名命令和无关命令干扰调试。内置命令
（包括 `/reload`）仍然可用。没有 Cargo cdylib 时优雅降级为 skills-only 模式。

TUI 中执行 `/reload` 会强制重新运行 Cargo build，再加载新阶段产物。Windows 上
已加载 DLL 无法原地覆盖，因此不要手工把 Cargo target DLL 复制到固定文件名；
`rpi dev` 的版本化 staging 会安全地完成切换，并在会话退出、loader 释放后清理。

## 8. 项目本地扩展包

开发完成后，可以把当前扩展构建并登记到目标项目：

```bash
# 在目标项目目录执行；--path 可指向另一个扩展源码目录
rpi package link --path ../my-rpi-extension --package my-rpi-extension
rpi package list

# 之后在目标项目目录直接启动 rpi 即可加载
rpi

# 删除项目包
rpi package unlink my-rpi-extension
```

项目包保存在 `.rpi/packages/<name>/`，动态库位于其 `extensions/` 子目录；同一目录
还可以提供 `skills/`、`prompts/` 和 `themes/`。多个包可以重复执行 `link` 登记。

`rpi package` 是 rpi 的项目级 Rust 扩展包机制，不执行 npm/Node package。全局扩展
仍使用 `rpi install`，开发热重载仍使用 `rpi dev` 或 `rpi dev-local`。项目包会随普通
`rpi` 启动自动发现；包内动态库属于本机可信代码，请只登记可信源码。

## 9. 资源与配置约定

项目级资源放在 `.rpi/`。同名资源优先级是项目内定义优先
高于 `.pi`，项目高于全局，package 最后：

```text
.rpi/
├── SYSTEM.md
├── APPEND_SYSTEM.md
├── settings.json
├── skills/
├── prompts/
├── themes/
└── extensions/
```

动态 `resources_discover` 适合根据运行环境决定路径；固定资源优先使用 manifest 或
约定目录，便于安装器、欢迎页和 `/context` 在扩展代码运行前发现它们。

### 自定义加载路径

项目级 `.rpi/settings.json` 可以声明额外资源路径；无需其他兼容
回退。路径相对于项目根目录，配置路径会排在约定目录前面：

```json
{
  "skillDirs": ["./team-skills"],
  "promptDirs": ["./prompts/shared"],
  "extensionDirs": ["./target/debug"],
  "packages": ["./packages/review-tools"]
}
```

`skills`、`prompts`、`extensions` 也可分别作为三个路径数组的简写。全局
`~/.rpi/agent/settings.json` 支持相同的 `skillDirs`、`promptDirs`、`extensionDirs`，
其中相对路径相对于全局 agent 目录。项目配置优先于全局配置；`.rpi` 资源和设置排在
`.pi` 之前。

单次运行可以显式追加路径：

```bash
rpi --skill ./extra-skills
rpi --prompt-template ./extra-prompts
rpi --extension ./target/debug/my_extension.dll
rpi --extensions-dir ./target/debug
```

`--skill`、`--prompt-template`、`--extension` 和 `--extensions-dir` 都可以重复使用。
额外的 Rust 扩展目录也可通过 `RPI_EXTENSIONS_DIR` 配置；Windows 使用分号分隔，
Linux/macOS 使用冒号分隔。命令行和环境变量适合本机开发、CI 与排错；团队共享配置
使用项目 `.rpi/settings.json`。

## 9. 发布检查清单

- `cargo fmt --check`、`cargo clippy --all-targets`、`cargo test` 通过。
- `crate-type` 包含 `cdylib`，导出 `rpi_plugin_register`。启用共享映像时，同时确认
  `rpi_plugin_shared_sessions_v1` 由插件自身导出。
- 明确锁定兼容的 `rpi-plugin-sdk` 发布版或 Git 源码版本，不链接宿主私有 crate。
- `rpi dev --no-watch` 能编译、加载并注册预期工具。
- `rpi install <crate> --build --force` 的干净安装路径通过。
- Linux/macOS/Windows 构建由 CI 验证，README 标明支持矩阵。
- 验证支持跨会话共享映像的宿主时，同时打开两个加载同一产物的会话。可记录回调函数和
  注册上下文的地址，确认代码来自同一映像，注册状态和宿主回调各归自己的会话。在一个会话有在飞工作时触发取消和 reload，确认旧调用能观察取消并
  退出、旧注册清理完成、另一会话继续工作、新注册从自己的初始状态开始。分别验证原产物
  reload、替换产物后 reload，以及关闭全部会话后再打开。再让一次注册在钩子安装后失败，
  确认只清理失败注册且不发布其部分结果。用较旧的兼容宿主验证带标记的产物仍可正常注册。

## 10. 模型执行规则

模型收到"创建 rpi Rust 插件、扩展工具"任务时：

1. 先调用 `docs` 查询 `authoring`（扩展开发）或 `debugging`（调试）。
2. 阅读当前仓库现有 manifest、SDK 版本和相邻扩展约定，不猜 API。
3. 优先复制 `examples/plugin-stub` 的最小骨架。
4. 实现领域逻辑与边界测试，再连接 loader/ABI。
5. 使用 `rpi dev --no-watch` 与 `rpi install <crate> --build --force` 做真实 smoke test。
6. 不声称未验证的 Pi capability 已完全兼容；明确记录降级行为。

## 11. OAuth 扩展接口（统一标准，实验阶段）

rpi 的 OAuth 方向是“轻量核心 + 平台插件”：平台差异由扩展实现，宿主负责统一
发现、生命周期和后续的凭证存储。当前统一 ABI 已提供可选的
`register_oauth_provider` 槽位；旧插件不需要重新编译即可继续加载。

插件注册一个 JSON manifest 和一个 action callback：

```json
{
  "id": "example-platform",
  "displayName": "Example Platform",
  "scopes": ["models:read", "models:run"],
  "supportsPkce": true,
  "capabilities": ["authorization_code", "refresh", "revoke"]
}
```

OAuth callback 使用版本化 JSON action envelope。支持的动作是 `begin`、`exchange`、
`refresh` 和 `revoke`，但 action input 和平台流程完全由扩展定义。OAuth token 属于
敏感信息：不得写入普通事件、模型消息、工具结果、调试日志或错误文本。插件拥有
自己产生的输出字符串，宿主通过注册时提供的 `plugin_free_string` 回收。插件应使用
RPI 的 provider-scoped credential bridge，而不是自行把 token 写入项目目录。

宿主只实现标准 interaction/credential/success/error response；浏览器、device-code、
PKCE、state、callback 解析和平台 token 映射全部属于扩展。API key fallback 继续保留，
但宿主 OAuth 层不再包含任何 Anthropic/OpenAI 等平台特判。

### OAuth action envelope

宿主调用已注册 provider 时，会发送如下请求：

```json
{
  "action": "begin|exchange|refresh|revoke",
  "providerId": "example-platform",
  "input": {}
}
```

插件返回版本化标准 response：

```json
{
  "version": 1,
  "kind": "interaction|credential|success|error",
  "payload": {}
}
```

只有扩展负责解析 provider-specific 字段并转换为标准 credential：

```json
{"access":"...", "refresh":"...", "expires_at":1234567890}
```

宿主不识别 authorization URL、callback、PKCE、state 或 provider token alias；这些
都属于扩展实现。非零返回码会被宿主转换为结构化错误，token 不能进入 agent
transcript、普通插件事件或日志。

`rpi-extensions` 提供 `list_oauth_providers` 和 `request_oauth` 两个宿主侧入口。
它们只允许调用已经注册且 manifest `id` 匹配的 provider，并在读取插件输出后立即
调用插件提供的 `plugin_free_string`。宿主只做 opaque input 转发和标准 response
校验，不包含任何平台 provider 特判。

已接入通用 CLI 流程：

```text
rpi auth login --provider <id>
  begin → interaction（由扩展决定展示内容和输入）
  exchange → credential（标准 access/refresh/expires_at）
```

宿主只展示标准 interaction payload，并将用户输入作为 opaque `input` 原样传回扩展。
浏览器回调、device-code、PKCE/state 等由扩展自行实现。`rpi auth refresh
--provider <id>` 会传递标准 credential context 并调用 provider 的 `refresh` action；
`rpi auth logout --provider <id>` 会先调用 `revoke`，成功后才删除本地凭证。插件不得
把 token 写入普通事件、模型消息或日志。

### 取消 action（可选）

插件可以用 `register_oauth_provider_cancellable` 注册 action callback。该回调额外接收
`OAuthRequestControl`：调用方放弃等待时，宿主把 `is_cancelled` 置为非零（当前是 TUI 的
provider 登录流程按 Esc，以及 `/logout` 的撤销）。插件应在长时间等待（网络请求、等待本地
回调）时调用 `OAuthRequestControl::poll_cancelled` 轮询，并尽快返回非零状态码。宿主对已取消
的调用返回取消错误，并丢弃插件已经产生的输出，因此取消之后到达的 credential 不会被保存。

`OAuthRequestControl` 以 `struct_size` 开头；`poll_cancelled` 只读取宿主提供的字段，插件无需
自行检查布局。Rust 插件用 `rpi_plugin_sdk::register_oauth_provider_cancellable` 注册：旧宿主没有
该槽位时，它回退到 `register_oauth_provider`，兼容回调只能无法取消地运行完成。已有插件继续使用
`register_oauth_provider`，无需重新编译。

目前没有取消入口的是 `rpi auth login`（Ctrl-C 直接结束进程）和 RPC `oauth` 命令（同步执行）。

## Provider 接入规范

统一生产包为 `rpi-providers`，一个安装入口包含 DeepSeek、OpenRouter、llama.cpp 和 Proxy。
新增供应商优先在包内添加模块；只有根模块导出一次 `export_plugin!`，各模块共用注册桥接。
provider ID、目录与凭据继续独立。单 provider 教学样例才使用 `export_provider!`。

完整规范：[Provider 接入规范](provider-integration.md)。创建推理扩展时优先复制
正式 provider package 示例见 [rpi-providers](https://github.com/pi-rust/rpi-extension/tree/main/packages/rpi-providers)，通用工具扩展再使用 `plugin-stub`。当前接入约定如下。

### 方式与目录

只改已支持协议的端点、模型和 key 时，优先使用 `models.json`；需要可安装目录、
认证策略或供应商逻辑时，使用独立 package。新供应商不添加为 CLI 的默认依赖。
Provider 负责推理，auth 负责凭据和登录流程，两者独立注册。

通过 `declare` 的 `providers` 数组声明 `id`、完整 `rpi_ai::Model` 数组 `models`、
可选 `apiKeyEnv` 和默认 `true` 的 `requiresAuth`。用 `Model::new` 构造后序列化，
不能使用 models.json 的简写对象。provider ID、每个模型的 `provider`、实际注册 ID
必须一致；model ID 是发送给服务端的名称。匿名服务必须显式设置 `requiresAuth: false`，
协议客户端也必须允许匿名，不能只修改目录声明。

目录只在同一插件成功注册对应 provider 后生效，同名冲突时保留第一份实现及其目录。
注册和目录发现不要求凭据；宿主在选择模型前加载扩展、合并 models.json 覆盖。
`--list-models` 可无凭据显示目录；`--no-extensions` 同时禁用实现和声明。

### Factory 与私有执行绑定

统一包内复用 `crate::registration::register_provider!`；单 provider 教学包可使用
`rpi_plugin_sdk::export_provider!`，需显式开启 SDK 默认关闭的 `provider` feature。模块提供
`fn(&Model, &SimpleStreamOptions) -> Arc<dyn Provider>`。OpenAI-compatible 接入可复用
`rpi_plugin_sdk::provider::completions(model, options, anonymous)`，无需复制 SSE 解析器。
该 helper 返回 `Result`；通过 `ContextFactory` 传播客户端配置错误，或使用
`context.completions(model, options, anonymous)` 复用客户端。
宿主私有 `ProviderFactory` 统一选择扩展 / 内置协议，不是插件需要实现的接口。
运行时依赖使用 `rpi-ai` 与开启 `provider` feature 的 `rpi-plugin-sdk`，不依赖 `rpi-cli`；宿主加载器
可以作为测试依赖。

公开目录、当前模型及配置后 `Provider::models()` 返回的描述不携带请求头。
宿主私有 `ExecutionBinding` 保存实际端点、模型请求头及默认认证，执行前按
provider / API / model ID 恢复；修改公开描述不能重定向绑定的凭据。
`base_url` 仍公开用于展示，每次请求显式传入的 options 仍按既有规则生效。
插件必须使用请求传入的 model / options，不能改用硬编码端点或进程环境变量中的 key。

### 认证与重载

默认凭据由宿主按 provider ID 解析：选中 provider 的 `--api-key` → `auth.json`
有效 key / OAuth → `models.json` → 声明的 `apiKeyEnv` → 显式允许的匿名。
协议名不决定认证，不继承 `OPENAI_API_KEY`；空白、未解析引用和过期 token 不算可用。
目录不得含凭据；请求参数、token 与私密请求头不得进入日志、普通事件或错误文本。
OAuth 供应商流程另外通过 `register_oauth_provider` 接入，宿主负责通用命令与存储。

`auth check`、`/provider` 与实际请求使用同一认证解析。`auth check` 只检查本地状态，
不访问服务端或刷新 token；退出码为就绪 0、缺少凭据 1、配置错误 2。
`/provider <id>` 与列表选择会即时切换当前会话并保存默认模型；缺少认证或切换失败时
保留原会话与默认值。`/model` 选择具体模型；`/provider remove` 删除配置，
卸载 package 使用 `rpi package unlink`。API-key logout 不会清除环境变量或 models.json。

涉及 provider package 的 `/reload` 会重新绑定 runtime、凭据、端点与公开目录；
当前 package 消失或无法重新解析时返回错误并保留旧会话。仅内置 provider 的会话仍使用
既有资源重载逻辑，不承诺重新解析所有 provider 配置；完整重载尚非原子代次切换。

### 流式与验收

增量必须在生成期间发出，最终 `out` 仍提供完整消息，宿主只产生一个 Done / Error。
取消要及时停止请求并保留部分输出；同步 request fn 返回后禁止继续调用 `emit`。
使用桥接库处理 ABI 字符串释放、取消与 runtime 生命周期，手写 ABI 遵守前述协议。

验收必须包含真实动态库加载、本地 SSE 在首个正文增量到达后才继续发送的门控测试、
UTF-8 跨块、usage、唯一终态、响应未结束时取消与 HTTP 401；认证隔离、端点 / 请求头
覆盖、公开目录无认证头、命令与重载也要验证。工具和 OAuth 只声明已完成验证的能力。
真实 API 测试默认 ignored，显式运行时从环境注入 key 并限制超时、重试和用量。
正式统一包位于独立的 [rpi-extension 项目](https://github.com/pi-rust/rpi-extension/tree/main/packages/rpi-providers)，
保留 `deepseek` ID，声明 `DEEPSEEK_API_KEY`，并通过 `requiresReasoningContent` 支持工具续轮。

在 rpi-extension 仓库运行正式 package 的离线验证：

```sh
cd /path/to/rpi-extension
cargo build -p rpi-providers
cargo test -p rpi-providers --test streaming
cargo test -p rpi-providers --test host
```

在 pi-rust 仓库运行 CLI 集成测试时设置 `RPI_TEST_PROVIDER_LIBRARY` 和
`RPI_TEST_PROVIDER_PACKAGE`，再执行：

```sh
cargo test -p rpi-cli --test provider_packages
```

新增 package 还必须构建并测试自身动态库，不能仅凭宿主测试通过就声称接入完成。
