# rpi User Guide

This guide describes the behavior implemented by the current `pi-rust` workspace. rpi is a native Rust coding-agent toolkit: the reusable runtime is published as crates, while `rpi-cli` provides a ready-to-run terminal application. The examples below use the current command names, configuration paths, and extension model; they are not a generic guide for the upstream Pi project.

## 1. Install and run

### Install the CLI

Install the published binary with Rust and Cargo:

```bash
cargo install rpi-cli
rpi --version
rpi --help
```

To build the development version from source:

```bash
git clone https://github.com/bigfish1913/pi-rust.git
cd pi-rust
cargo install --path crates/rpi-cli --force
```

`cargo install` installs the `rpi` executable. It is different from `rpi install`, which installs Rust dynamic-library extensions built against `rpi-plugin-sdk`.

### Build from the workspace

rpi is a Cargo workspace, not a Node/npm application:

```bash
cargo run -p rpi-cli
cargo run -p rpi-cli -- -p "Summarize README.md"
cargo run -p rpi-cli -- --mode json -p "List the crates in this project"
cargo build -p rpi-cli --release
```

The release binary is `target/release/rpi.exe` on Windows and normally `target/release/rpi` on Linux/macOS. The offline minimal example uses the deterministic faux provider and needs neither an API key nor network access:

```bash
cargo run -p minimal
```

### First prompt

Interactive mode:

```bash
rpi
rpi "Explain the structure of this project"
```

One-shot mode:

```bash
rpi -p "Summarize README.md"
rpi --mode json -p "List the risks in this project"
```

Prefix a file with `@` to include it in the first user message:

```bash
rpi @README.md "Suggest improvements for this project"
```

## 2. Models and credentials

### Credential precedence

When several sources are present, rpi checks them in this order:

1. `--api-key`
2. `~/.rpi/agent/auth.json`, written by `rpi auth login`
3. The provider's `apiKey` in `~/.rpi/agent/models.json`
4. Environment variables

When `RPI_CODING_AGENT_DIR` is unset and `~/.rpi/agent/` does not exist, normal startup and `rpi auth` migrate legacy `auth.json` and `models.json` files from `~/.rpi/` together with any `.setup_done` marker. Sources must be regular files. On failure the command stops. Check both directories, preserve the originals and correct the problem before retrying. Once published, the new directory remains in place even if cleanup fails. Retries leave existing directories alone.

Built-in Anthropic checks `ANTHROPIC_AUTH_TOKEN` before `ANTHROPIC_API_KEY`. Built-in OpenAI uses `OPENAI_API_KEY`. DeepSeek is an optional package declaring `DEEPSEEK_API_KEY`. Provider packages declare their own `apiKeyEnv`; custom providers can explicitly reference a variable in `models.json`. Using an OpenAI-compatible protocol does not inherit `OPENAI_API_KEY`. See the [provider integration specification](../extensions/provider-integration.md). Credential checks do not make a network request:

```bash
rpi auth check
rpi auth check --provider gateway --json
rpi auth login
rpi auth logout
```

Never commit API keys to the repository, `.rpi` resources, or documentation.

### Configure a custom provider

The default model catalog is `~/.rpi/agent/models.json`. Set `RPI_CODING_AGENT_DIR` to relocate the whole agent configuration directory:

```jsonc
{
  "providers": {
    "gateway": {
      "api": "anthropic-messages",
      "baseUrl": "https://gateway.example.com",
      "apiKey": "sk-gateway-secret",
      "models": [{ "id": "custom-claude", "name": "Custom Claude" }]
    },
    "openai-gateway": {
      "api": "openai-completions",
      "baseUrl": "https://api.example.com/v1",
      "apiKey": "sk-openai-secret",
      "models": [{ "id": "custom-model", "name": "Custom Model" }]
    }
  }
}
```

Select a model with either a provider/model pattern or separate flags:

```bash
rpi --model gateway/custom-claude -p "hello"
rpi --model openai-gateway/custom-model -p "hello"
rpi --provider gateway --model custom-claude -p "hello"
```

Without `--model`, rpi chooses an authenticated model according to its provider catalog. A compatible Anthropic gateway can also be selected with `ANTHROPIC_BASE_URL` and `ANTHROPIC_AUTH_TOKEN`.

## 3. CLI modes and commands

Frequently used global options:

```text
--provider <name>       provider name
--model <pattern>       model id; supports provider/model and thinking suffixes
--api-key <key>         per-run credential override
--base-url <url>        endpoint override
--timeout <seconds>     LLM request timeout, default 600
--stream-idle-timeout <seconds> maximum silence between streamed response bytes, default 300, 0 disables it
--thinking <level>      standard level or a reasoning effort declared by the model
--print, -p             run once and exit
--mode text|json|rpc    output mode
--continue, -c         continue the most recent session
--resume, -r           choose a saved session
--session <id|path>    resume a saved session
--session-id <id>      use an exact session ID, creating it if missing
--fork <id|path>       start a new session from saved history
--session-dir <dir>    session directory
--tools <list>         allow only these tools
--exclude-tools <list> disable selected tools
--no-tools             disable every tool
--no-builtin-tools     disable read/bash/edit/write/docs
--exclude-skills <list> exclude comma-separated skill names after discovery
--no-skills            skip skill discovery
--no-prompt-templates  skip prompt-template discovery
--no-context-files     skip AGENTS.md/CLAUDE.md discovery
--no-extensions        disable extension loading
--extensions-dir <dir> scan an extra extension directory
--package-only         load only project package/resources
--offline              disable startup network checks
--export <file>        export a JSONL session as HTML
--server               start the headless JSONL server
--connect <host:port>  connect a remote TUI client
```

`rpi --exclude-skills mail,goal --exclude-skills=resume` removes those skills from the system prompt and skill commands for this launch. Names are exact and case-sensitive. The filter runs after normal discovery and deduplication, including paths added with `--skill`, and applies again on reload. Unknown names have no effect. Tools, extensions, templates and context files keep their normal discovery rules. `--no-skills` skips discovery entirely. Exact RPC resource selection (`--resource-config` or `--resource-transition`) conflicts with this flag.

When looking up a saved session by name, an exact session ID takes precedence over file name matches. An ID prefix or file name fragment must identify a single session. If several sessions match, pass the exact JSONL file path. An explicit path is resolved relative to the launch directory. For `--session`, the file must be under the configured session directory. `--fork` also accepts a session file outside that directory.

Subcommands include:

```text
rpi auth login|check|logout
rpi events path|tail
rpi install <crate>
rpi uninstall <crate>
rpi extension update [name] # update all eligible extensions, or select one by name
rpi update                 # download a verified GitHub prebuilt CLI
rpi update --build         # explicitly compile with Cargo
rpi dev [options]
rpi dev-local [options]
rpi package link|list|unlink
```

The startup `Context` summary lists the effective `SYSTEM.md`, `APPEND_SYSTEM.md`, `AGENTS.md`, and `CLAUDE.md` resources. `/context` opens a temporary panel with the full resource list: type to filter, use ↑/↓ to browse, and press Esc or Enter to close. Closing only dismisses the panel; it does not clear chat history, model context, or loaded files. Use `/usage` for token and cost statistics. `/reload` refreshes the startup summary and the next `/context` panel. `/changelog` displays the release notes embedded in the current binary; `/changelog all` displays the complete history.

### Transcript navigation

On macOS the TUI defaults to `regular`, which uses terminal scrollback. Other platforms default to `fullscreen`, which uses the alternate screen. In either mode, use `/history older`, `/history newer`, and `/history latest` to change pages. In fullscreen, `Ctrl+Shift+F` searches the current transcript page. Press Enter or Shift+Enter to jump to the next or previous match.

### Skill commands

By default, rpi discovers `~/.agents/skills/<name>/SKILL.md` automatically. No copying or installation is needed. In ordinary sessions, the first matching name wins in this order — trusted project, global `skillDirs`, `~/.rpi/agent/skills`, explicit `--skill` paths, `~/.agents/skills`, then extension-discovered paths. Paths to the same directory are scanned once. Run `/reload` and check `/skills` to see changes. Project-local `.agents/skills` directories are not scanned automatically.

`--project-only` (or `--package-only`) excludes global resources. `--no-skills` disables Skills. In project-only mode, `--no-approve` or a stored trust denial also prevents automatic loading of project Skills, extensions and prompt templates. Explicit `--skill` paths still work. `rpi run package` uses only the resources selected by the package. Setting `RPI_CODING_AGENT_DIR` or supplying an explicit agent home in an embedded host keeps profiles isolated. To share Skills in such a profile, add the absolute directory path to `skillDirs` in that profile's `settings.json`. Exact `--resource-config` selections load only the requested resources and skip automatic discovery of the shared directory.

Use `/skill:name [instructions]`, as in pi, to explicitly invoke a discovered skill:

```text
/skill:review Check these changes, especially concurrency
```

Skills appear in slash completion, including those with `disable-model-invocation: true`
(which only disables automatic model selection). Set `enableSkillCommands: false` to
hide skill completions without disabling manual invocation. A successful `/reload`
refreshes the skill command list. In normal mode, invocation reads the current skill
file body. With `--resource-config`, exact-resource mode instead uses the validated
startup snapshot; file changes require a restart. Additional instructions preserve
interior spaces and newlines. The command-discovery API also lists skills with
`source: "skill"`; `enableSkillCommands` only filters local TUI suggestions, not the
API's skill list. Unknown skills and read/parse failures pass the original command
through the normal input path.
`/skills` still lists skills; `/skills name [instructions]` remains compatible.

### Math rendering

LaTeX in assistant replies is rendered as readable text; no image-capable
terminal is required:

- Inline math: `$e^{i\pi}+1=0$` → `e^(iπ)+1=0`.
- Display math: `$$ … $$`, `\[ … \]`, and environments such as
  `\begin{aligned}`, `\begin{pmatrix}`, and `\begin{cases}`. `\\` row breaks
  and `&` alignment points survive as multiple rows/columns, and the matrix
  family keeps its brackets (`()`, `[]`, `{}`, `|`, `‖`).
- Supported constructs include Greek letters and common operators, `\frac`,
  `\sqrt`, scripts, `\mathbb`/`\mathcal`, `\text`/`\operatorname`, and
  `\hat`/`\vec`/`\overline` decorations.

Rendering is a best-effort Unicode approximation: a terminal cannot typeset TeX
(fraction bars, integral sizes), scripts Unicode cannot express degrade to
`^(…)`/`_(…)`, and an unknown command keeps its name instead of failing. `$`
inside code fences and code spans stays literal, and currency such as `$5` is
not treated as math.

### Headless server and remote client

Run the agent without a local TUI and connect from another process:

```bash
rpi --server --port 9899
rpi --connect 127.0.0.1:9899 --token <token>

# Alternatively provide the token through the environment
export RPI_SERVER_TOKEN=<token>
rpi --connect 127.0.0.1:9899
```

The server prints a token at startup and enables token authentication by default. The remote client is a display and input client: it does not load local providers, tools, sessions, or extensions. Session files and execution remain on the server. Remote mode supports runtime operations such as `/state`, `/model`, `/thinking`, `/tools`, and `/abort`; operations that require local harness state are intentionally limited. See `docs/remote/user-guide.md` for the protocol and constraints.

## 4. Built-in tools and safety boundaries

The default tool set contains Pi-compatible `read`, `bash`, `edit`, and `write`, plus rpi's read-only `docs` lookup tool. Windows also registers `powershell` by default: it prefers `pwsh` on `PATH`, then `%ProgramFiles%\PowerShell\7\pwsh.exe`, and finally Windows PowerShell 5.1. Set `RPI_POWERSHELL_PATH` to a program path when a host must pin the interpreter.

The default system prompt recommends `read` for inspection, `edit` for targeted changes batched by file, and `write` for new files or complete rewrites. It includes guidance only for active tools. If none of `grep`, `find` or `ls` is active, it suggests an available built-in shell for listing and searching files. The model chooses the tool. An extension that replaces a built-in supplies its own guidance.

Restrict the default tool set in `.rpi/settings.json`:

```json
{
  "defaultTools": ["read", "bash", "edit", "write", "docs"]
}
```

You can also choose tools per run:

```bash
rpi --tools read,bash,edit,write,docs -p "Inspect and update the project"
rpi --no-tools -p "Explain this error without touching files"
```

The CLI's tool selection is not a complete operating-system sandbox. Treat `bash`, `powershell`, file writes, and native extensions as trusted capabilities. Add confirmation and filesystem isolation at the product boundary when untrusted users or repositories are involved.

## 5. Project resources and precedence

Project resources live under `.rpi`:

```text
project/
└── .rpi/
    ├── settings.json
    ├── SYSTEM.md
    ├── APPEND_SYSTEM.md
    ├── skills/
    ├── prompts/
    ├── themes/
    └── extensions/
```

Global resources normally live under `~/.rpi/agent/`. Project resources take precedence over global resources with the same name. Additional directories can be declared in `.rpi/settings.json`:

```json
{
  "skillDirs": ["./team-skills"],
  "promptDirs": ["./prompts/shared"],
  "extensionDirs": ["./target/debug"]
}
```

The shorthand keys `skills`, `prompts`, and `extensions` are also supported. Paths are relative to the project root; global settings resolve relative paths against the agent directory. Use `--package-only` or `--project-only` to load only the current project's package and resources. This is different from `--local-only`, which limits extensions to explicitly supplied local paths.

Set `RPI_CODING_AGENT_DIR=/work/rpi-agent` to relocate configuration. Sessions default to `<cwd>/.rpi/sessions`; `RPI_CODING_AGENT_SESSION_DIR` overrides that root, while `--session-dir <dir>` and the `sessionDir` setting take precedence. The root is further divided into cwd-encoded subdirectories. Use `--no-session` when a temporary, non-persistent run is required.

## 6. Rust extensions

Native extensions are Rust `cdylib` libraries loaded by `rpi-extensions` and linked to the stable `rpi-plugin-sdk` ABI:

```bash
cargo build -p plugin-stub
rpi --extensions-dir target/debug -p 'echo "hi"'
```

Install a published extension or a local development package:

```bash
rpi install rpi-extension-example
rpi install rpi-extension-example --version 0.1.0
rpi install my-extension --path ../my-rpi-extension --force
```

`rpi install <name>` upgrades to newer versions directly. For an installed version, it skips a full reinstall and checks for missing recorded prebuilt assets. Use `--force` for a full reinstall or downgrade, including local Cargo changes without a version bump.

Use `rpi extension update` to update all project-linked extensions and globally
installed registry/prebuilt extensions, or `rpi extension update <name>` to select
one by name. Add `--cdn <URL>` to download prebuilt archives through an HTTPS CDN;
manifests remain on GitHub and failed CDN requests fall back to GitHub. The option
does not affect project-linked or Cargo-built extensions. Updates preserve the
original Cargo build backend or explicit GitHub source. Global development installs made with `--path` are excluded. The old
`rpi package update [name]` remains compatible; prefer `extension update` for
extension updates. Project linking commands remain `rpi package link`,
`rpi package list`, and `rpi package unlink`.

A prebuilt archive may also carry files that the extension needs beside its library, such as a Node worker. The archive's `runtime-assets.json` index, written by the package's release builder, lists each file's path, size and SHA-256. The installer verifies every file before it installs anything, installs them beside the library in one transaction, and removes them on uninstall. Web UI files under `web-assets/` are installed the same way. Repeating a same-version prebuilt install restores only missing sidecars from a verified archive matching the original installation record. Existing files, the library and the registry stay unchanged. Repair stops on directories, symlinks, paths that cannot be inspected or a change in installation records during download. Resolve path conflicts before retrying. Older installs without a sidecar ledger still require a full reinstall with `--force`. Archives without an index install only the library. An `rpi` build without this support also installs only the library and does not reject the archive, so upgrade `rpi` before publishing a package that declares assets.

For iterative development:

```bash
cd ../my-rpi-extension
rpi dev
rpi dev --package my-extension
rpi dev-local
```

`rpi dev` detects Cargo `cdylib` targets, builds the extension, loads versioned artifacts from `.rpi/extensions/.dev`, and hot-reloads after source changes. If a rebuild fails, the last successfully loaded version remains active. `rpi dev-local` isolates the current extension from global extensions.

Link a development package to one project:

```bash
rpi package link --path ../my-extension --package my-extension
rpi package list
rpi package unlink my-extension
```

Project packages are stored in `.rpi/packages/<name>/`. They are trusted local Rust libraries, not npm packages. Installed libraries normally live under `~/.rpi/agent/extensions` or the directory selected by `RPI_CODING_AGENT_DIR`.

An extension may register tools, providers, event handlers, and resource handlers through the SDK. Keep data crossing the ABI inside SDK-defined serializable types and do not depend on private `rpi-cli` modules.

## 7. SDK integration

Compose only the layers an embedded application needs:

- `rpi-ai`: model types, providers, messages, and streaming events.
- `rpi-agent`: the Agent loop, tools, hooks, cancellation, and events.
- `rpi-tools`: built-in tools and the replaceable `ExecutionEnv` boundary.
- `rpi-harness`: sessions, JSONL persistence, compaction, skills, and context files.
- `rpi-cli`: the terminal application and configuration surface.

A minimal offline Agent looks like this:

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

Implement `rpi-agent::AgentTool` for a custom tool and `rpi-ai::Provider` for a model adapter. Combine the faux provider with `InMemoryExecutionEnv` to test message ordering, tool calls, failures, and completion without an API key, network, or real filesystem.

## 8. Troubleshooting

### Images and request size

Set `RPI_MAX_REQUEST_BYTES` in the native host environment to a positive byte count. The default is 100 MiB (104857600 bytes), also used for zero or invalid values. Leave room for protocol overhead when configuring a smaller gateway limit.

Automatic compaction considers estimated request bytes at 80% of this budget and targets half the budget for recent history, keeping tool calls and results together. Request preflight also runs with compaction disabled. It can replace old images, large tool output and oversized earlier inputs in the outgoing copy. The transcript and latest user input stay intact.

Built-in HTTP providers also check the final encoded JSON body. Plugin providers receive the bounded context and may add protocol fields. A gateway HTTP 413 before output can trigger one smaller request. After successful recovery the session uses the rejected size as a hint for the same lane, provider, model, API and endpoint. If the request still cannot fit, reduce attachments or tool output, run `/compact`, or start a new session.

### Automatic compaction settings (`settings.json` / RPC)

The `compaction` block in the global `~/.rpi/agent/settings.json` (or the
session's explicit agent home `settings.json`) controls automatic compaction:
`enabled`, `reserveTokens` (tokens left unused in the model context window;
compaction triggers when usage exceeds `window - reserveTokens`, minimum `2`)
and `keepRecentTokens` (recent tail retained after a summary, non-negative
integer). `compaction.modelOverrides` overrides `reserveTokens` /
`keepRecentTokens` per exact `"provider/modelId"`; overrides take precedence
over the base values.

RPC clients (such as the Web Settings UI) can read and update the **base**
`compaction` settings with live and persisted effect:

- `get_compaction_settings`: returns the base `enabled` / `reserveTokens` /
  `keepRecentTokens`, plus `effectiveEnabled` / `effectiveReserveTokens` /
  `effectiveKeepRecentTokens` after applying the active model's override.
- `set_compaction_settings`: requires `enabled` (boolean); optional
  `reserveTokens` (≥ 2) and `keepRecentTokens` (≥ 0). It updates only the base
  fields and never changes `modelOverrides`; the response has the same shape as
  `get_compaction_settings`. Calls during an active run or prompt validation
  are rejected.

`ready.compactionSettings` carries `command`, `getCommand`, `field`,
`changes`, `scope` (`base` for normal sessions) and the current base and
effective values. Exact-resource sessions launched with `--resource-config` /
`--resource-transition` are owned by the resource profile owner:
`set_compaction_settings` is omitted from `supportedCommands`, direct calls are
rejected, and `ready.compactionSettings.scope` is `owner-managed`;
`get_compaction_settings` remains read-only available.

### Install or update fails with 403, 429 or a connection error

Check the stage and host in the error. A `403` can indicate permissions, proxy policy or rate limiting. If `retry-after` (seconds) is present or `x-ratelimit-remaining=0`, wait until requests are allowed again. `x-ratelimit-reset` is a Unix timestamp in seconds.

**For version or manifest failures**, use an HTTP or HTTPS proxy that can reach the indicated host. Replace the example address with your own and merge this field into the global `~/.rpi/agent/settings.json`. Download clients ignore project `httpProxy` settings so a project cannot redirect download traffic.

```json
{
  "httpProxy": "http://127.0.0.1:7890"
}
```

For a temporary override, run `HTTPS_PROXY=http://127.0.0.1:7890 rpi update`. In PowerShell, set `$env:HTTPS_PROXY = "http://127.0.0.1:7890"` first. The protocol-specific `HTTPS_PROXY` or `HTTP_PROXY` takes priority over `ALL_PROXY`, then global `httpProxy`. Lowercase variables also work. Downloads connect directly to `localhost`, `127.0.0.0/8` and `::1`, including after redirects. Use `NO_PROXY` for additional hosts or `*` to bypass all proxies. An explicit HTTPS environment proxy takes precedence. Only `httpProxy` is decoded when falling back to global settings. Correct invalid proxy settings or malformed JSON before retrying. The global setting can also affect model requests.

If you know the type, `rpi install rpi-todo --kind extension` skips the Agent package lookup. With an exact repository and version, `rpi install my-extension --github owner/repo --version 1.2.3` can reduce tag lookups. The release manifest is still required.

**For archive failures**, choose a trusted HTTPS accelerator that accepts the full GitHub Release URL after the prefix, such as `https://mirror.example/https://github.com/owner/repo/releases/download/v1/file.zip`. Omit credentials, query strings and fragments from the prefix.

```bash
export RPI_GITHUB_DOWNLOAD_PREFIX=https://mirror.example
rpi update
rpi install rpi-todo --kind extension
```

The CLI and prebuilt extensions try the prefix first, then any configured CDN for supported official repositories (`--cdn`, `RPI_CDN_BASE_URL` or `cdnBaseUrl`), then the original URL. GitHub archives for Agent packages also support the prefix. Each candidate must match the manifest size and SHA-256. Versions, indexes and manifests still come from their original sources so a mirror cannot supply both the archive and its expected digest. `--offline` disables network access. If you already have a trusted compiled library for your platform, [import it locally](../local-resource-management.md) with `rpi import extension NAME --path PATH --scope global`.

### Model or endpoint errors

Run `rpi auth check`, verify the provider name, model id, `models.json`, environment variables, and `baseUrl`. Use an explicit `provider/model` pattern to avoid ambiguity. Check authentication headers and endpoint compatibility before changing Agent code.

### Extension load failures

Confirm that the library is a platform-compatible `cdylib`, that its ABI version matches the host, and that `--extensions-dir` points to the directory containing the built artifact. Keep the complete host error output; it usually distinguishes discovery, loading, ABI, and registration failures.

### Event handler diagnostics

```bash
export RPI_EVENT_LOG=1
rpi
rpi events tail
```

The default log is `~/.rpi/logs/events.jsonl`; `RPI_EVENT_LOG_PATH` overrides it. A `BeforeTuiStart` veto returns exit code `3`. Inspect whether a handler returned `Continue`, `Error`, `Abort`, `Panic`, or `Timeout`.

### Resources missing from the startup context

Place files under the project `.rpi` directory or global `~/.rpi/agent`. Run `rpi --debug-system-prompt` to inspect the resolved system prompt, skills, and resource counts. Check project-over-global precedence and whether `--package-only`, `--no-skills`, or `--no-context-files` was supplied.

### Remote connection failures

Confirm that the server is listening on the expected address and port, and pass the exact startup token or `RPI_SERVER_TOKEN`. Remember that the client loads no local agent resources; provider credentials, extensions, and sessions must be available on the server.

## 9. Development, tests, and releases

Run the workspace checks before changing public APIs:

```bash
cargo fmt --all
cargo check --workspace
cargo test --workspace
```

The normal dependency publication order is:

```text
rpi-telemetry -> rpi-ai -> rpi-runtime -> rpi-agent -> rpi-plugin-sdk ->
rpi-extensions -> rpi-tools -> rpi-durable -> rpi-harness -> rpi-tui -> rpi-cli
```

When a release changes user-visible behavior, update the release notes, README, website `data/docs.json`, and both language versions of this guide. The website is a static site; updating the Markdown source does not publish it automatically—run the repository's deployment task after building.

## 10. Documentation map

- Online documentation: https://rpi.laofu.online/docs.html
- Repository: https://github.com/bigfish1913/pi-rust
- Rust API: https://docs.rs/rpi-agent and https://docs.rs/rpi-plugin-sdk
- Extension authoring: https://rpi.laofu.online/extension-authoring.md
- Remote mode: `docs/remote/user-guide.md`
- Architecture: `docs/architecture/overview.md`

When the online site and an installed binary differ, use the documentation shipped with the matching Git tag and release. The CLI's `docs` tool can query the local documentation snapshot without depending on the website.

### CLI self-update distribution

`rpi update` resolves the stable release version through GitHub and downloads the matching GitHub `rpi-release.json` distribution. It verifies the exact target, archive size, archive and executable SHA-256, and the executable’s version before transactional replacement. Windows applies the staged update after the running process exits. Missing manifests and failed downloads/checks do not silently invoke Cargo; use `--build` explicitly. `--force` reinstalls the resolved version and `--offline` only reports cached information. See [the CLI distribution protocol](../distribution/prebuilt-cli.md).

For Homebrew installations, use `brew upgrade rpi`. Startup update notices show that command.
