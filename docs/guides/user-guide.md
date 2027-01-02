# rpi 使用手册

这是一份面向使用者和扩展作者的 rpi 手册，涵盖安装、配置、会话、插件、远程模式和故障排查。
具体实现以当前仓库和已安装的 rpi 二进制为准。

## 1. 安装

### 直接安装 CLI

需要 Rust/Cargo：

```bash
cargo install rpi-cli
rpi --version
rpi --help
```

从本仓库源码安装开发版本：

```bash
git clone https://github.com/bigfish1913/pi-rust.git
cd pi-rust
cargo install --path crates/rpi-cli --force
```

`cargo install` 安装的是可执行文件；它不等同于 `rpi install`。后者用于安装由 `rpi-plugin-sdk` 构建的 Rust 动态库扩展。

### 选择交互界面

在终端运行 `rpi` 默认进入 TUI。宿主不会自动安装扩展。想体验推荐的终端界面，运行一次 `rpi install rpi-tui`，之后直接运行 `rpi`。未安装扩展时仍使用内置 TUI，该界面已停止更新，将在后续版本移除。

运行 `rpi --console` 可逐行对话，即使已安装 TUI 扩展也会进入控制台。输入 `/help` 查看本地帮助，输入 `/abort` 取消正在执行的请求，输入 `/exit` 或 `/quit` 退出。

交互时，请求失败后可以继续提问。通过管道输入时，遇到请求失败、取消或输入输出错误，控制台会停止处理后续消息并返回非零退出码。重定向标准输出时，欢迎语和输入提示符不会写入文件。

请求执行期间，控制台最多预读约 8 MiB 的排队输入，空行不占队列。达到上限后，管道会暂停读取，排在后面的 `/abort` 也要等待读取恢复。终端仍可输入 `/abort`、`/exit` 或 `/quit`，其他新输入会被拒绝并显示提示。

### 从源码启动与构建

本项目是 Rust Cargo workspace，不是 Node/npm 项目，根目录没有 `package.json`。在仓库根目录执行：

```bash
# 直接启动 CLI
cargo run -p rpi-cli

# 向 CLI 传递参数（`--` 后的内容属于 rpi）
cargo run -p rpi-cli -- -p "总结 README.md"
cargo run -p rpi-cli -- --mode json -p "列出项目中的 crates"

# 构建 release 版本
cargo build -p rpi-cli --release
```

构建完成后，Windows 可执行文件位于 `target/release/rpi.exe`，Linux/macOS 下通常为 `target/release/rpi`。也可以把本地 CLI 安装到 Cargo 的 bin 目录后直接使用：

```bash
cargo install --path crates/rpi-cli --force
rpi
```

离线示例（不需要 API Key 或网络）可以使用：

```bash
cargo run -p minimal
```

### 第一次运行

交互模式：

```bash
rpi
rpi "解释当前项目的目录结构"
```

单次输出模式：

```bash
rpi -p "总结 README.md"
rpi --mode json -p "列出项目的风险"
```

通过 `@` 把文件放进第一条消息：

```bash
rpi @README.md "给出这个项目的改进建议"
```

## 2. 模型和凭据

### 凭据优先级

当多个来源同时存在时，优先级为：

1. `--api-key`
2. `~/.rpi/agent/auth.json`（由 `rpi auth login` 写入）
3. `~/.rpi/agent/models.json` 中对应 provider 的 `apiKey`
4. 环境变量

未设置 `RPI_CODING_AGENT_DIR` 且 `~/.rpi/agent/` 尚不存在时，常规启动和 `rpi auth` 会将 `~/.rpi/` 下旧版的 `auth.json`、`models.json` 和可选的 `.setup_done` 一起迁移。源文件必须是普通文件。迁移失败时命令会停止，请检查两个目录并保留旧文件，修正问题后重试。如果新目录已经发布，清理失败时不会回滚或自动覆盖它。

内置 Anthropic 优先读取 `ANTHROPIC_AUTH_TOKEN`，其次读取 `ANTHROPIC_API_KEY`。内置 OpenAI 读取 `OPENAI_API_KEY`。扩展包通过 `apiKeyEnv` 声明环境变量。自定义服务可在 `models.json` 中显式引用变量，仅选择 OpenAI 兼容协议不会继承 `OPENAI_API_KEY`。检查凭据时不会发起网络请求：

```bash
rpi auth check
rpi auth check --provider gateway --json
rpi auth login
rpi auth logout
```

不要把密钥写入 Git 仓库或项目文档。

### 自定义 Provider

配置文件默认是 `~/.rpi/agent/models.json`，也可以通过 `RPI_CODING_AGENT_DIR` 指定 agent 配置目录：

```jsonc
{
  "providers": {
    "gateway": {
      "api": "anthropic-messages",
      "baseUrl": "https://gateway.example.com",
      "apiKey": "sk-gateway-secret",
      "models": [
        { "id": "custom-claude", "name": "Custom Claude" }
      ]
    },
    "openai-gateway": {
      "api": "openai-completions",
      "baseUrl": "https://api.example.com/v1",
      "apiKey": "sk-openai-secret",
      "models": [
        { "id": "custom-model", "name": "Custom Model" }
      ]
    }
  }
}
```

模型条目还可以配置 `cost`，单价单位为 **美元 / 百万 token**，例如：

```json
{
  "id": "custom-model",
  "cost": {
    "input": 2,
    "output": 8,
    "cacheRead": 0.2,
    "cacheWrite": 2.5
  }
}
```

以上为示例价格。宿主按每次实际用量计算 `usage.cost`，供页脚和统计插件累计展示费用。
可选的 `cost.tiers` 数组用于阶梯定价，每项包含相同的四个价格字段和 `inputTokensAbove`；
当输入与缓存 token 总数超过阈值时，使用已超过的最高阈值对应的价格。
未配置 `cost` 的自定义模型默认使用零单价。修改配置后重启 rpi 生效。

选择模型：

```bash
rpi --model gateway/custom-claude -p "hello"
rpi --model openai-gateway/custom-model -p "hello"
rpi --provider gateway --model custom-claude -p "hello"
```

不传 `--model` 时，rpi 会优先选择已经认证的模型。标准 Anthropic 凭据存在时使用内置默认模型；只有自定义 gateway 已认证时，会选择该 gateway 的第一个可用模型。

Anthropic 的兼容网关还可以使用：

```text
ANTHROPIC_BASE_URL=https://gateway.example.com
ANTHROPIC_AUTH_TOKEN=token
```

## 3. CLI 命令

常用全局选项：

```text
--provider <name>       Provider 名称
--model <pattern>       模型 ID，支持 provider/model 和 thinking 后缀
--api-key <key>         本次运行覆盖凭据
--base-url <url>        覆盖模型 endpoint
--timeout <seconds>     LLM API 请求超时（默认 600）
--stream-idle-timeout <seconds> 流式响应字节之间的最大等待时间（默认 300，0 禁用）
--thinking <level>      标准档位或当前模型声明的原生档位
--console               逐行对话，无需 TUI 扩展
--print, -p             单次运行并退出
--mode text|json|rpc    输出模式
--continue, -c          继续最近会话
--resume, -r            选择历史会话
--session <id|path>     恢复已保存的会话
--session-id <id>       使用完整会话 ID，不存在时创建
--fork <id|path>        从已保存的历史创建新会话
--session-dir <dir>     指定会话目录
--name, -n <name>       设置会话显示名称
--tools <list>          只允许指定工具
--exclude-tools <list>  禁用指定工具
--no-tools              禁用所有工具
--no-builtin-tools      禁用内置工具（read/bash/edit/write/docs）
--exclude-skills <list> 按名称排除技能，多个名称用逗号分隔
--no-skills             跳过技能发现
--no-prompt-templates   跳过 prompt-template 发现
--no-context-files      跳过 AGENTS.md/CLAUDE.md 发现
--no-extensions         禁用扩展加载
--extensions-dir <dir>  额外扫描 Rust 扩展目录
--package-only         只加载当前项目 package/resource，排除全局资源
--project-only         `--package-only` 的等价别名
--list-models [search]  列出可用模型（可带模糊搜索）
--offline               禁用启动时的网络检查
--export <file>         把 JSONL 会话导出为 HTML
--tui-mode <mode>       TUI buffer：regular 或 fullscreen
--system-prompt <text|file>  用文本或文件内容替换默认系统提示词
--append-system-prompt <text>  追加系统提示词（可重复）
--debug-system-prompt   把解析后的系统提示词各段打印到 stderr
--verbose               显示启动警告（如被忽略的 flag）
--server [--port <n>] [--bind <ip>]
                        无头服务端（启动时打印 token）
--connect <host:port>   远程客户端 TUI（零本地资源）
--token <token>         远程认证 token（也支持环境变量 RPI_SERVER_TOKEN）
```

`rpi --exclude-skills mail,goal --exclude-skills=resume` 会从本次会话的系统提示词和技能命令中移除指定技能。名称区分大小写，须完整匹配，未找到的名称会被忽略。正常发现并去重后才执行过滤，包括通过 `--skill` 添加的技能。重载时会再次过滤。工具、扩展、提示模板和上下文文件仍按原规则加载。`--no-skills` 会跳过全部技能发现。`--exclude-skills` 与 RPC 精确资源选择参数 `--resource-config`、`--resource-transition` 互斥。

按名称查找已保存的会话时，优先匹配完整会话 ID。会话 ID 前缀或文件名片段必须只匹配一场会话。若匹配到多场，请传入准确的 JSONL 文件路径。相对路径以启动目录为基准。`--session` 的文件须位于配置的会话目录下，`--fork` 也可以读取该目录之外的会话文件。

子命令：

```text
rpi auth login|check|logout
rpi events path|tail    检查扩展事件日志（需 RPI_EVENT_LOG=1）
rpi install <name>
rpi uninstall <crate>
rpi extension update [name] # 更新全部符合条件的扩展，或按名称更新
rpi update                 # 更新 rpi CLI 自身
rpi dev [options]          # 开发 Rust 扩展：编译、watch、热重载
rpi dev-local [options]    # 只调试当前 Rust 扩展（隔离模式）
rpi package link|list|unlink # 管理项目本地 Rust 扩展包
```

### CLI 自更新

`rpi update` 默认从 GitHub Release 下载预编译的 CLI，不需要本地 Rust/Cargo。
稳定版版本按 GitHub Releases 的发布记录解析；`rpi-release.json` 提供各平台下载地址、大小和
压缩包/可执行文件的 SHA-256。校验目标平台、完整性和实际版本后，原子替换当前 CLI。
Windows 会暂存更新，等待当前进程退出后完成替换。

`rpi update --force` 重新安装已解析的版本；`rpi update --build` 显式使用 Cargo 源码编译。
缺少 manifest、下载失败或校验不通过都会报错并保留原版本，不会自动转为编译。
`--offline` 仅报告缓存的版本信息，不下载也不编译。旧 Release 没有 manifest 时，
可等待协议资产补齐，或显式使用 `rpi update --build`。

通过 Homebrew 安装时，使用 `brew upgrade rpi` 更新。启动时的更新提示也会显示这条命令。

### 启动资源清单

启动 TUI 时，`Context` 会列出实际加载成功的系统提示词和项目指令文件路径，
包括 `SYSTEM.md`、`APPEND_SYSTEM.md` 以及 `AGENTS.md` / `CLAUDE.md`。
项目 `SYSTEM.md` 和 `APPEND_SYSTEM.md` 优先于全局同名文件；清单只显示生效的来源。
没有加载文件时，启动页会省略 `Context`。`/context` 可在临时面板中查看当前完整资源清单，
输入文字可筛选，↑/↓ 浏览，Esc 或 Enter 关闭。关闭只移除面板，不会清空聊天记录、
模型上下文或已加载的文件；用量统计请使用 `/usage`。
成功执行 `/reload` 后，启动页的 `Context` 和再次打开的 `/context` 都会更新。
设置 `quietStartup: true` 可隐藏启动资源清单。

### 技能命令

默认启动时，rpi 会自动发现 `~/.agents/skills/<名称>/SKILL.md`。已有的共享 Skill 无需复制或安装。普通会话中，同名 Skill 按可信项目、全局 `skillDirs`、`~/.rpi/agent/skills`、显式 `--skill`、`~/.agents/skills`、扩展发现路径的顺序取首个。多个路径指向同一目录时只扫描一次。运行 `/reload` 后可用 `/skills` 查看列表。项目内的 `.agents/skills` 不会自动扫描。

`--project-only`（或 `--package-only`）排除全局资源，`--no-skills` 禁用 Skill。仅项目模式下，若使用 `--no-approve` 或已拒绝信任该项目，则不会自动加载项目或全局 Skill、扩展和提示模板。显式 `--skill` 仍可用。`rpi run package` 仅加载包选择的资源。设置 `RPI_CODING_AGENT_DIR` 或由嵌入宿主指定独立配置目录时，rpi 保持用户目录隔离。如需共享，可在该配置目录的 `settings.json` 中通过 `skillDirs` 添加共享目录的绝对路径。`--resource-config` 精确资源模式只加载所选资源，不自动扫描共享目录。

与 pi 一样，使用 `/skill:名称 [附加要求]` 显式调用已发现的技能，例如：

```text
/skill:review 检查本次改动，重点关注并发问题
```

`/` 补全会列出技能名。`disable-model-invocation: true` 只阻止模型自动选择，
不影响显式调用或补全。设置 `enableSkillCommands: false` 可隐藏技能补全，
但手动输入 `/skill:名称` 仍有效。成功执行 `/reload` 后，补全更新为最新技能清单。
普通模式每次调用读取当前技能文件正文；`--resource-config` 精确资源模式则使用启动时已验证的正文快照，文件变更需重启生效。
附加要求保留原有空格和换行。命令发现 API 同样列出技能，标记为 `source: "skill"`；
`enableSkillCommands` 只过滤本地 TUI 补全，不影响 API 的技能清单。
未知技能或读取/解析失败的命令原样进入普通输入流程，不会吞掉请求。
`/skills` 仍可列出清单，旧的 `/skills 名称 [附加要求]` 用法保持兼容。

### 更新日志

`/changelog` 显示当前二进制对应的最新发布说明；`/changelog all` 显示完整历史。
更新后第一次启动新交互会话，会展示自上次阅读以来的新版本说明，后续启动不再重复。
恢复已有会话时，提示会延后到下一次新会话。

rpi 使用全局 `settings.json` 中的 `lastRpiChangelogVersion` 记录已读版本，避免导入的
`lastChangelogVersion` 干扰。已有配置缺少 rpi 标记时，只补充展示当前版本一次；首次安装
直接建立基线。设置 `collapseChangelog: true` 可显示简短更新提示。

### 浏览历史消息

macOS 默认使用 `regular` 模式，由终端提供原生滚动。其他平台默认使用 `fullscreen` 模式。两种模式都可以用 `/history older`、`/history newer` 和 `/history latest` 翻页。全屏模式下按 `Ctrl+Shift+F` 搜索当前历史页，按 Enter 或 Shift+Enter 跳到下一条或上一条命中。

### 跳到最新消息

在 `--tui-mode fullscreen` 和 `--connect` 中，向上滚动回看历史时，消息区底部会显示
`↓ Jump to latest message · End`。点击提示或按 `End` 即可回到最新消息，并恢复跟随输出；
输入框中的草稿和焦点会保留。

可在 `settings.json` 的 `keybindings` 中设置 `"tui.altScreen.bottom": "ctrl+end"`。
提示会显示实际快捷键；设置为 `null` 可禁用按键，点击入口仍可使用。

### 数学公式渲染

助手回复中的 LaTeX 公式会直接渲染成可读文本，不需要终端支持图片协议：

- 行内公式：`$e^{i\pi}+1=0$` → `e^(iπ)+1=0`。
- 独立公式：`$$ … $$`、`\[ … \]`，以及 `\begin{aligned}`、`\begin{pmatrix}`、
  `\begin{cases}` 等环境。独立的 `\\` 换行和 `&` 对齐点会保留成多行、多列，
  矩阵会带对应的括号（`()`、`[]`、`{}`、`|`、`‖`）。
- 覆盖范围：常见希腊字母与运算符、`\frac`、`\sqrt`、上下标、`\mathbb`/`\mathcal`、
  `\text`/`\operatorname`、`\hat`/`\vec`/`\overline` 等装饰。

渲染是尽力而为的 Unicode 近似：终端无法排版 TeX，也没有绘制分式横线或积分号大小的
能力，无法转换成 Unicode 的上下标会退化成 `^(…)`/`_(…)`；未知命令保留命令名而不是
报错。代码块和行内代码里的 `$` 保持原样，`$5` 这类货币金额不会被当作公式。

### 远程模式（`--server` / `--connect`）

把 agent 跑在无头服务端，另一个进程用 TUI 远程驱动。客户端**无任何本地 agent 资源**。

```bash
rpi --server --port 9899          # 服务端：启动时打印 token
rpi --connect 127.0.0.1:9899 --token <token>   # 客户端

# 或通过环境变量传递 token
export RPI_SERVER_TOKEN=<token>
rpi --connect 127.0.0.1:9899
```

服务端默认开启 token 认证（`--no-token` 可关闭）。客户端支持 `/state`、`/model`、
`/thinking`、`/tools`、`/abort` 等命令；`/tree`、`/fork`、`/switch`、`/export`、
`/name`、`/reload` 依赖本地 harness，在远程模式下不可用。完整协议、可用命令与
限制见 [`remote-mode.md`](../remote/user-guide.md)。

## 4. 内置工具

默认工具包含 Pi 的 `read`、`bash`、`edit`、`write`，以及 rpi 自带的只读 `docs` 文档查询工具。Windows 上还会默认注册 `powershell`，它优先使用 `PATH` 里的 `pwsh`，其次是 `%ProgramFiles%\PowerShell\7\pwsh.exe`，最后回退到 Windows PowerShell 5.1；需要固定解释器时把 `RPI_POWERSHELL_PATH` 设为可执行文件路径。`docs` 可以查询使用手册、扩展开发、Agent 项目结构、Rust 调试和架构说明。

默认系统提示词按启用的工具给出建议。用 `read` 查看文件，用 `edit` 在一次调用中完成同一文件的局部修改，用 `write` 新建或完整重写文件。若未启用 `grep`、`find` 或 `ls` 专用工具，提示词会建议用可用的内置 Shell 列目录和搜索文件。模型自行选择工具。同名扩展替换内置工具时，使用扩展自己的指引。

可以通过 `.rpi/settings.json` 的 `defaultTools` 字段（或简写 `default_tools`）在未指定
`--tools` 时限定启动工具集：

```json
{
  "defaultTools": ["read", "bash", "edit", "write", "docs"]
}
```

需要限制工具范围时，显式列出 Pi 的四个工具：

```bash
rpi --tools read,bash,edit,write,docs -p "检查并修改项目文件"
```

## 5. 项目目录和资源优先级

rpi 使用自己的 `.rpi` 目录：

```text
项目/
└── .rpi/
    ├── settings.json
    ├── SYSTEM.md
    ├── APPEND_SYSTEM.md
    ├── skills/
    ├── prompts/
    ├── themes/
    └── extensions/
```

全局资源默认位于 `~/.rpi/agent/`，包括 `settings.json`、`models.json`、`skills/`、`prompts/`、`themes/` 和 `extensions/`。同名资源发生冲突时，项目资源优先于全局资源。

### 自动压缩设置（`settings.json` / RPC）

全局 `~/.rpi/agent/settings.json`（或会话显式 agent home 的 `settings.json`）中的 `compaction` 块控制自动压缩：`enabled`、`reserveTokens`（模型上下文窗口中保留的 token 数，用量超过 `窗口 - reserveTokens` 时触发压缩，最小为 `2`）与 `keepRecentTokens`（压缩后保留的最近历史，非负整数）。`compaction.modelOverrides` 按 `"provider/modelId"` 为单个模型覆盖 `reserveTokens` / `keepRecentTokens`；覆盖项优先于基础值。

RPC 客户端（例如 Web 设置界面）可以通过以下读写命令操作**基础** `compaction` 设置，变更同时生效于当前宿主并持久化：

- `get_compaction_settings`：返回基础值 `enabled` / `reserveTokens` / `keepRecentTokens`，以及当前模型应用覆盖后的 `effectiveEnabled` / `effectiveReserveTokens` / `effectiveKeepRecentTokens`。
- `set_compaction_settings`：必填 `enabled`（布尔），可选 `reserveTokens`（≥ 2）与 `keepRecentTokens`（≥ 0）；只更新基础字段，不修改 `modelOverrides`，响应与 `get_compaction_settings` 形状一致。运行中的 prompt/验证期间拒绝修改。

`ready.compactionSettings` 提供 `command`、`getCommand`、`field`、`changes`、`scope`（正常会话为 `base`）及当前基础与有效值。使用 `--resource-config` / `--resource-transition` 的精确资源会话由资源所有者管理配置文件：`set_compaction_settings` 不在 `supportedCommands` 中，直接调用会被拒绝，`ready.compactionSettings.scope` 为 `owner-managed`；`get_compaction_settings` 仍可只读查询。

### 自定义主题

主题文件是 pi 兼容的 JSON（`name` + `colors`，支持 `#rrggbb`、`oklch()`/`okhsl()`、
0-255 调色板索引与 `vars` 变量引用；缺省字段回落默认配色）。三个来源可用：

- 内置 preset：`dark` / `light` / `monochrome`；
- 文件路径：`rpi --theme ~/ocean.json`，或 `settings.json` 的 `"theme"` 字段写路径
  （`--theme` 优先于 settings；加载失败时警告并回落默认主题，不阻断启动）；
- 主题目录发现：`~/.rpi/agent/themes/*.json`（全局）与 `.rpi/themes/*.json`（项目，
  优先于全局）。`/theme` 选择器在三个内置项之后列出发现的主题（按文件名），
  选中即生效并持久化；`/theme <名字>` 直达应用。扩展包也可贡献主题
  （`resources_discover` 的 `themePaths`，优先级在目录之后）。

`--no-themes` 关闭目录发现与扩展主题（内置 preset 仍可用）。untrusted 项目不会
加载其 `.rpi/themes/`；`/reload` 会重建主题列表，被移除的激活主题回落默认配色。

项目级 `.rpi/settings.json` 可以追加资源目录：

```json
{
  "skillDirs": ["./team-skills"],
  "promptDirs": ["./prompts/shared"],
  "extensionDirs": ["./target/debug"]
}
```

路径相对于项目根目录；`skills`、`prompts`、`extensions` 是对应 `*Dirs` 字段的简写。自定义目录会与 `.rpi` 和全局约定目录一起加载。全局 `~/.rpi/agent/settings.json` 也支持这些字段，相对路径相对于 agent 目录。

只加载当前项目的 package/resource、排除全局资源时，使用以下任一等价参数：

```bash
rpi --package-only
rpi --project-only
```

两者都会加载当前项目的 skills、prompts、themes、extensions 和 packages，并读取项目 `.rpi/settings.json`；不会自动加载全局资源。`--local-only` 语义不同，只加载通过 `--extensions-dir` 或 `--extension` 显式指定的扩展。

配置目录可以重定位：

```bash
RPI_CODING_AGENT_DIR=/work/rpi-agent rpi
```

会话默认保存到当前项目的 `<cwd>/.rpi/sessions`；`RPI_CODING_AGENT_SESSION_DIR` 可覆盖该路径，命令行 `--session-dir <dir>` 和 `settings.json` 的 `sessionDir` 优先于它。根目录内再按 cwd 编码分子目录。`--no-session` 可使用临时会话。

## 6. Rust 插件

Rust 原生插件是 `cdylib`，只依赖 `rpi-plugin-sdk`，由 `rpi-extensions` 动态加载：

```bash
cargo build -p plugin-stub
rpi --extensions-dir target/debug -p 'echo "hi"'
```

`rpi install NAME` 根据发布清单识别 Agent 包和 Rust 扩展，并安装到全局目录。
两边都有匹配的发布时，使用 `--kind package` 或 `--kind extension` 指定类型。
查询失败时，命令会报告出错的来源。`--build`、`--path`、`--github`、`--cdn` 和
`--force` 会直接选择 Rust 扩展安装流程。

安装预编译扩展（不需要 Rust/Cargo）：

```bash
rpi install rpi-todo
rpi install rpi-todo --version 0.2.0
rpi install rpi-todo --force # 同版本重装
```

对 Rust 扩展，`rpi install <扩展名>` 可直接安装或升级。目标版本已安装时会跳过完整重装，但会检查并补齐预编译包记录的缺失附属文件。同版本完整重装或降级需要 `--force`。源码构建也遵循这一规则，本地开发修改代码但未更改版本时，使用 `--force` 重装。

安装器从 crates.io 选择最新未撤回的稳定版本，并用包的 `repository` 元数据找到 GitHub 仓库，再读取 `<包名>-v<版本>` Release 中的 `rpi-extension.json`。它按精确目标三元组匹配预编译文件，校验压缩包大小和 SHA-256、解压后的库文件 SHA-256、平台架构及声明的 SDK ABI。库文件名以 manifest 的 `library.path` 为准。同一仓库里的扩展可以独立版本发布。

指定自定义 GitHub 仓库（也接受完整 HTTPS 仓库 URL）：

```bash
rpi install my-extension --github owner/repo --version 1.2.3
rpi install my-extension --github https://github.com/owner/repo
```

自定义仓库也须发布同一分发协议。显式仓库不依赖 crates.io；省略版本时，只在该仓库的 `<包名>-v<版本>` 标签中选择最新稳定版本。不会使用仓库的全局 latest Release。后续 `--force` 重装和启动更新检查会保留来源，并核对新版本的 manifest 是否适配当前平台。

扩展目录仓库已迁移到 `pi-rust/rpi-extension`（原 `pi-rust/rpi-package`）。两个地址视为同一项目：已有安装（包括只记录 `prebuilt:<仓库>` 来源的旧记录）和 `--github pi-rust/rpi-package` 调用仍可升级，版本发现会按新仓库的 `<包名>-v<版本>` 标签跟随迁移并改写安装来源；旧仓库已发布的版本及其 CDN 前缀继续可用，因此固定旧版本的安装不会失效。

发布者必须先上传所声明平台的压缩包，最后上传 manifest。manifest 尚未发布、目标平台缺失或校验不通过时安装失败，不会自动编译或选择其他版本。需要源码编译时显式使用：

```bash
rpi install rpi-todo --build
rpi install rpi-todo --build --version 0.2.0 --force
```

预编译安装记录包括版本、仓库、目标平台、源码提交、SDK ABI 和校验值；安装与卸载使用同一事务机制。加载时仍会验证实际插件入口与 API 结构大小。系统原生运行库依赖仍由操作系统提供。

包可以在库文件旁附带运行所需的文件，例如 Node 工作进程 `runtime/main.mjs`。压缩包根目录的 `runtime-assets.json` 索引由包的发布构建工具生成，列出每个文件的路径、大小和 SHA-256。安装器先在内存中校验全部内容，再与库文件一起以事务方式写入扩展目录，并记录在安装注册表中。升级会替换这些文件；卸载会连同因此变空的目录一并删除。扩展前端使用的 `web-assets/` 文件走同一条路径。再次安装同一预编译版本时，安装器只从与原安装记录一致的已验证压缩包中补齐缺失的附属文件，保留已有文件、动态库和注册表。遇到目录、符号链接、无法检查的路径或下载期间安装记录变化时，修复会停止。请先排除路径冲突，再重试。没有附属文件记录的旧安装仍需用 `--force` 完整重装。路径须为相对的 ASCII 普通路径，不得包含 `..`、隐藏组件、`node_modules`、原生库后缀、Windows 设备名（如 `CON`、`NUL`、`COM1`）、以点结尾的组件、符号链接或索引未声明的文件；单文件不超过 128 MiB，展开后的总量不超过 256 MiB，压缩包条目总数不超过 128。没有索引的压缩包只安装库文件。旧版 rpi 不支持此功能：它读取这类压缩包时只安装库文件而不会拒绝，因此发布声明了附属文件的包之前，应先升级 rpi。

本地开发：

```bash
rpi install my-extension --path ../my-rpi-extension --force
```

推荐用 `rpi extension update` 更新全部项目链接扩展和全局 registry/prebuilt 扩展，
或用 `rpi extension update <name>` 按名称更新。预编译扩展可以用
`rpi extension update --cdn <URL>` 通过 HTTPS CDN 下载归档；清单仍从 GitHub
获取，CDN 失败会回退到 GitHub。该选项不影响项目链接扩展或 Cargo 构建扩展。
更新保留原来的 Cargo 构建后端或显式指定的 GitHub 来源；全局通过 `--path` 安装的开发扩展不参与更新。
旧命令 `rpi package update [name]` 仍兼容，但扩展更新推荐使用
`rpi extension update [name]`。项目链接管理仍使用 `rpi package link`、
`rpi package list`、`rpi package unlink`，这些命令名称不变。

开发扩展项目时使用 watch 模式：

```bash
cd ../my-rpi-extension
rpi dev
# 多扩展 workspace：rpi dev --package my-extension
# 只调试当前扩展：rpi dev-local（隔离模式，不加载全局扩展）
```

`rpi dev` 会自动识别 Cargo `cdylib`、首次编译并从 `.rpi/extensions/.dev` 加载版本化产物。源码变化会触发重新编译和热重载；手工执行 `/reload` 也会先重新编译。编译失败时继续保留当前已经加载的版本。

如果希望把开发好的扩展固定到某个项目，可使用项目包命令：

```bash
rpi package link --path ../my-extension --package my-extension
rpi package list
# 之后在该项目目录直接运行 rpi 即可加载
rpi package unlink my-extension
```

项目包位于 `.rpi/packages/<name>/`，是受信任的本机 Rust 动态库；它不是 npm/Node Pi package。全局安装仍使用 `rpi install`。完整模板和边界规则见在线扩展作者指南：<https://rpi.laofu.online/extension-authoring.md>`，调试技巧见 `docs` 的 `debugging` 主题。

安装后的动态库位于 `~/.rpi/agent/extensions`（或 `RPI_CODING_AGENT_DIR` 指定的目录），下次启动 rpi 时加载。插件通过稳定 ABI 注册工具、Provider、事件处理器和资源处理器；不要直接依赖 `rpi-cli` 的私有模块。

### 网页搜索与抓取

联网工具由独立的 [rpi-extension 扩展](https://github.com/pi-rust/rpi-extension) 提供，
不属于 CLI 默认内置工具。按需安装后重启 rpi：

```bash
rpi install rpi-websearch
rpi install rpi-webfetch
```

- `websearch` 返回搜索结果的标题、链接和摘要。
- `webfetch` 提取公开 HTTP(S) 网页的可读文本；会拒绝私有地址和超限响应。
- 这两个扩展不是交互式浏览器，不提供点击、登录流程或网页 JavaScript 执行。

### 继承主会话配置的子 agent

安装兼容版本的 `rpi-subagents` 并重启后，可通过 `delegate_task` 委派任务：

```bash
rpi install rpi-subagents
```

子 agent 使用主会话当前有效配置的快照：模型/provider 及其私有凭据绑定、thinking、
系统提示词、资源、请求选项、启用的工具、项目 cwd 和审批 hook。它不是重新读取默认
配置启动的 `rpi` 子进程；凭据不会通过插件 JSON 传递。

子任务使用独立的内存 Session，**不复制或修改父聊天历史**。宿主 API 可进一步缩小
工具集合，但不能扩大；子工具集中移除 `delegate_task`，并禁止通过别名递归委派。
审批与 `ask_user` 沿用父 UI；没有交互消费者时保留明确拒绝/报错，不会默认放行。
父运行结束或取消、会话切换以及所属插件卸载/reload 会取消子任务。
这不是 OS 安全沙箱，允许的 shell 等工具仍保有正常能力。

宿主与扩展需同时支持对应协议；旧宿主明确要求升级，不回退到默认配置的子进程。
SDK 提供 `AgentHarness::create_independent_run`，扩展通过 `GetExecutionContext` 和 `IndependentRun`
runtime actions 接入。完整边界与生命周期见 [子 agent 协议](../extensions/subagents.md)。

## 7. SDK 集成

只需要嵌入 Agent 时，依赖 `rpi-agent` 和 `rpi-ai`；需要内置工具时再加入 `rpi-tools`；需要会话、压缩、skills 和上下文文件时加入 `rpi-harness`。

```rust
use rpi_agent::{Agent, AgentEvent};
use rpi_ai::providers::faux::faux_provider;

let model = faux_provider().model("echo");
let mut agent = Agent::builder(model)
    .system_prompt("You are a helpful assistant.")
    .build();

let mut events = agent.subscribe();
agent.prompt("Hello from rpi").await?;
while let Some(event) = events.recv().await {
    if matches!(event, AgentEvent::AgentEnd { .. }) {
        break;
    }
}
```

自定义工具实现 `rpi-agent::AgentTool`；Provider 实现 `rpi-ai::Provider`。使用 `faux provider` 和 `InMemoryExecutionEnv` 可以在没有网络、API key 或真实文件系统的情况下测试 Agent loop。

## 8. 故障排查

### 多轮图片和请求体积限制

在启动宿主前设置环境变量 `RPI_MAX_REQUEST_BYTES`，以正整数字节数指定单次模型请求预算。默认值为 100 MiB（104857600 字节）。未设置、无效或为零时使用默认值。网关限制较小时请相应调低，给协议封装预留空间。

启用自动压缩时，预计请求达到预算的 80% 也会触发压缩，保留的近期历史以一半预算为目标，并保持工具请求和结果配对。关闭自动压缩时仍会检查发送内容。超限时宿主在发送副本中依次省略旧图片、大型工具结果和过长的早期输入，原始记录不变。最新用户输入不截断。

内置 HTTP 提供商会在发送前检查最终 JSON 字节数。插件提供商使用宿主传入的上下文预算，插件自行生成的报文可能包含额外字段。网关在输出前返回 HTTP 413 时，只有能缩小请求才会重试一次。恢复成功后，同一会话通道内针对该供应商、模型、协议和端点的请求会参考这次拒绝的大小。仍超限时，请减小附件或工具输出，执行 `/compact`，或新建会话。

### 安装和更新时出现 403、429 或连接失败

先看错误中的阶段和域名。`403` 可能与权限、代理策略或限流有关。若响应包含 `retry-after`（秒）或 `x-ratelimit-remaining=0`，请等到允许重试时再操作。`x-ratelimit-reset` 是 Unix 时间戳（秒）。

**版本查询或清单失败**时，配置能访问对应站点的 HTTP 或 HTTPS 代理。将示例地址替换为自己的代理，并把字段合并到全局 `~/.rpi/agent/settings.json`。下载客户端忽略项目中的 `httpProxy`，防止项目改变下载流量的去向。

```json
{
  "httpProxy": "http://127.0.0.1:7890"
}
```

临时覆盖可用 `HTTPS_PROXY=http://127.0.0.1:7890 rpi update`。PowerShell 可先运行 `$env:HTTPS_PROXY = "http://127.0.0.1:7890"`。按协议优先读取 `HTTPS_PROXY` 或 `HTTP_PROXY`，之后是 `ALL_PROXY`、全局 `httpProxy`，也支持小写变量。下载客户端默认直连 `localhost`、`127.0.0.0/8` 和 `::1`，包括重定向后的目标。`NO_PROXY` 可添加其他直连主机，`*` 表示全部直连。显式 HTTPS 环境代理优先，回退到全局配置时仅解析 `httpProxy`。若代理配置无效或 JSON 损坏，请修正配置。全局设置还可能影响模型请求。

已知类型时，`rpi install rpi-todo --kind extension` 可省去 Agent 包查询。知道仓库和精确版本时，可用 `rpi install my-extension --github owner/repo --version 1.2.3` 减少标签查询。仍需获取发布清单。

**归档下载失败**时，可指定可信的 HTTPS 加速服务。它需要支持在前缀后拼接完整 GitHub Release URL，例如 `https://mirror.example/https://github.com/owner/repo/releases/download/v1/file.zip`。前缀不能带凭据、查询参数或片段。

```bash
export RPI_GITHUB_DOWNLOAD_PREFIX=https://mirror.example
rpi update
rpi install rpi-todo --kind extension
```

CLI 和预编译扩展先尝试该前缀，再尝试已配置的官方仓库 CDN（`--cdn`、`RPI_CDN_BASE_URL` 或 `cdnBaseUrl`），最后回到原始地址。Agent 包的 GitHub 归档也支持此前缀。候选文件必须匹配清单中的大小和 SHA-256。版本、索引和清单仍从原始来源获取，避免镜像同时控制归档和校验值。`--offline` 禁止联网。已有可信且匹配平台的编译产物时，可用 `rpi import extension NAME --path PATH --scope global` [从本地导入](../local-resource-management.md)。

### 找不到模型或接口报错

运行 `rpi auth check`，确认 provider、`models.json`、环境变量和 `baseUrl`。使用 `--provider` 和完整的 `provider/model` 避免同名模型歧义。接口错误会保留 provider 返回的诊断文本；先检查 endpoint、认证头和模型 ID。

### 扩展加载失败

确认 Rust 插件是 `cdylib` 并与当前平台匹配；临时使用 `--extensions-dir` 指向生成目录。加载失败时保留宿主输出的完整错误信息，检查扩展是否声明了宿主未提供的能力。

### 扩展事件处理器没触发或启动被中止

```bash
export RPI_EVENT_LOG=1
rpi            # 记录所有扩展事件处理器调用
rpi events tail   # 跟踪日志；看 result 是 Continue 还是 Error/Abort/Panic/Timeout
```

日志默认在 `~/.rpi/logs/events.jsonl`（可用 `RPI_EVENT_LOG_PATH` 覆盖）。如果
`BeforeTuiStart` 阶段有扩展返回 veto（`EVENT_HANDLER_ABORT`），CLI 以退出码 `3`
中止启动并打印原因。

### 资源没有出现在欢迎页

确认文件位于 `.rpi`（或兼容的 `.pi`）或全局 `~/.rpi/agent`。使用 `rpi --debug-system-prompt` 查看最终系统提示词、skills 和资源计数；同名资源优先检查 `.rpi` 是否覆盖了 `.pi`。

### 远程模式连不上

确认服务端已用 `rpi --server --port <port>` 启动且 token 正确（或通过
`RPI_SERVER_TOKEN` 提供）。客户端是纯显示端，不加载任何本地 provider/工具/扩展；
会话文件在服务端。

## 9. 开发、测试和发布

运行格式化、检查和测试：

```bash
cargo fmt --all
cargo check --workspace
cargo test --workspace
```

发布 crate 时按依赖顺序：

```text
rpi-telemetry → rpi-ai → rpi-runtime → rpi-agent → rpi-plugin-sdk →
rpi-extensions → rpi-tools → rpi-durable → rpi-harness → rpi-tui → rpi-cli
```

日常贡献无需手动修改版本号。普通改动合并 `main` 并通过 CI 后，由自动化准备
Release PR；只有合并符合条件的 Release PR 才会发布。发布记录统一维护在根目录
`CHANGELOG.md`，不再新建 `docs/release-vX.Y.Z.md`。完整流程与纯文档不发布的处理方式
见 [发布流程](../maintaining/releasing.md)。

修改模型可读文档源 `docs/rpi-tool/` 后运行 `sh scripts/sync-embedded-docs.sh` 并提交
生成的文档快照。仅更新文档不需要 bump 版本或打 tag。官网仍需单独部署，提交或合并
文档不等于已经更新线上网站。

## 10. 文档查询入口

- 在线文档：<https://rpi.laofu.online/docs.html>
- 源码仓库：<https://github.com/bigfish1913/pi-rust>
- Rust API：<https://docs.rs/rpi-agent>、<https://docs.rs/rpi-plugin-sdk>

- Package 与扩展作者指南：<https://rpi.laofu.online/extension-authoring.md>
- 远程模式：<docs/remote/user-guide.md>
- Rust 扩展与 agent 调试：`rpi` 内 `docs` 工具的 `debugging` 主题

当在线文档和已安装版本不一致时，以对应版本的 Git tag 和仓库内文档为准。
