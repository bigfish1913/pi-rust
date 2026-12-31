# 参与 rpi 开发

[English](CONTRIBUTING.md)

本指南介绍构建方式、CI 要求和合并流程。参与项目即表示同意遵守[行为准则](CODE_OF_CONDUCT.md)。

## 贡献方式

- **报告缺陷** 使用[缺陷报告表单](../../issues/new?template=bug_report.yml)，附上能复现问题的最小命令、配置或会话文件。
- **提出功能需求** 使用[功能需求表单](../../issues/new?template=feature_request.yml)，先描述问题，再说明建议方案。
- **开发扩展** 在 [pi-rust/rpi-extension](https://github.com/pi-rust/rpi-extension) 发布 `cdylib` 扩展。ABI 或加载器本身的问题在本仓库报告。
- **改进文档** 可更新 `README.md`、`docs/` 和 `website/` 中的静态网站。纠正错字或修复失效链接可以直接发起 PR，请为同一批修改建立并关联一个议题。
- **贡献代码** 请阅读下文。

## 环境准备

- 使用 Rust **1.101 或更新版本**。除了稳定工具链，CI 还会在 Linux 和 Windows 上使用 1.101.0 检查工作区目标和扩展的全部功能。开发工具链默认不固定版本。
- `rusqlite` 的 `bundled` 功能需要 C 工具链。Windows 还需要 MSVC 链接器。
- 可选安装 [`task`](https://taskfile.dev/) 来执行 `Taskfile.yml` 中的发布或部署任务。普通构建不需要它。

测试套件使用 `rpi-ai` 提供的确定性 `faux` 服务，可离线运行，无需 API 密钥。

## 构建与测试

```bash
cargo build --workspace --locked
cargo test  --workspace --locked
```

[回归测试指南](docs/maintaining/testing.md) 列出测试场景、对应命令、CI 覆盖范围和可选检查，包括会话与崩溃恢复、资源预算和大历史记录冷启动。不要将生成的测试报告、测量结果和协议日志提交到 Git。CI 使用受控的合成数据和诊断文件允许列表，禁止使用真实用户历史或凭据。

可能影响最低支持版本的改动需要检查 Rust 1.101.0。

```bash
rustup toolchain install 1.101.0 --profile minimal
cargo +1.101.0 check --workspace --all-targets --locked
cargo +1.101.0 check -p rpi-extensions --all-features --tests --locked
```

Rust 1.101 支持在发布构建中使用 `trim-paths = "object"`，减少本地构建路径泄露。Resolver 3 优先选择兼容最低 Rust 版本的依赖。所有 crate 和示例（包括插件 SDK）沿用 Edition 2021。使用预编译二进制无需安装 Rust。

发起 PR 前运行 CI 要求的检查。

```bash
RUSTFLAGS="-D warnings" cargo check --workspace --all-targets --locked
RUSTFLAGS="-D warnings" RUSTDOCFLAGS="-D warnings" cargo test --workspace --locked
```

Linux 和 Windows CI 都会拒绝编译警告，包括测试和示例目标。Linux 测试任务还会拒绝 rustdoc 警告。在 PowerShell 中，先设置 `$env:RUSTFLAGS = "-D warnings"` 和 `$env:RUSTDOCFLAGS = "-D warnings"`，再运行 Cargo 命令。

发起 PR 前还要运行 `cargo fmt --all -- --check`，CI 执行同样的检查。仓库整体格式化提交记录在 `.git-blame-ignore-revs`。可用以下命令在本地查看行历史时忽略它们。

```bash
git config blame.ignoreRevsFile .git-blame-ignore-revs
```

Clippy 属于可选的本地检查，CI 不强制执行。

```bash
cargo clippy --workspace --all-targets --locked
```

联网测试须显式启用。默认 `cargo test` 不得要求访问真实模型服务。

## 仓库结构

工作区目录和发布的 crate 名都使用 `rpi-` 前缀。crate 名以各自 `Cargo.toml` 中的 `package.name` 为准，目录名不属于公共 API。

| 目录 | Crate |
| --- | --- |
| `crates/rpi-telemetry` | `rpi-telemetry` |
| `crates/rpi-ai` | `rpi-ai` |
| `crates/rpi-runtime` | `rpi-runtime` |
| `crates/rpi-agent` | `rpi-agent` |
| `crates/rpi-tools` | `rpi-tools` |
| `crates/rpi-durable` | `rpi-durable` |
| `crates/rpi-harness` | `rpi-harness` |
| `crates/rpi-cli` | `rpi-cli` |
| `crates/rpi-tui` | `rpi-tui` |
| `crates/rpi-plugin-sdk` | `rpi-plugin-sdk` |
| `crates/rpi-extensions` | `rpi-extensions` |

依赖必须保持单向。

```
rpi-ai → rpi-agent → rpi-tools → rpi-harness → rpi-cli
```

`rpi-telemetry` 是独立库。`rpi-plugin-sdk` 默认不依赖其他 `rpi-*` crate，可选的 `provider` 功能使用 `rpi-ai`。`rpi-extensions` 通过 SDK 托管插件。评审会拒绝反向依赖，例如让 `rpi-agent` 依赖 `rpi-cli`。

[架构概览](docs/architecture/overview.md) 说明模块划分原因。[项目结构指南](docs/agent/project-structure.md) 介绍使用这些 crate 开发时推荐的组织方式。

## 编码约定

- 同一次版本内只对公共 API 做兼容性新增。已发布 crate 的破坏性改动需要在发布时升级版本并更新 `CHANGELOG.md`。
- 优先采用解决当前问题的最小改动。无关重构单独提交 PR。
- 新行为需要测试。优先使用内存执行环境和 `faux` 服务，避免访问网络或用户真实文件。
- 错误信息应说明失败的组件和用户可以采取的下一步操作。
- 运行 `cargo fmt`，遵循 rustfmt 默认风格。
- 公共项应有文档注释。工作区尚未统一启用 `#![warn(missing_docs)]`，此项由评审检查。

## 提交信息

项目采用[约定式提交](https://www.conventionalcommits.org/)。

```
feat(cli): add --timeout override
fix(tools): preserve @ when accepting file autocomplete
docs: sync website package data
chore: release v0.3.0
```

标题用祈使语气，尽量控制在 72 个字符以内。中文、英文均可，类型前缀和作用域沿用约定格式。

## 提交 PR

请求评审前，按 [PR 提交与评审规则](docs/maintaining/pull-requests/README.zh-CN.md) 自审最终差异，完成上面的完整工作区检查及实际使用验证。将自审发现、处理结果和测试证据填入 [PR 模板](.github/PULL_REQUEST_TEMPLATE.md)。作者验证尚未完成时请保留草稿。

1. **先查找或创建议题。** PR 必须关联本仓库的已有议题，例如 `Closes #123`。缺少关联会导致 **Require linked issue** 检查失败。修改描述后 `.github/workflows/pr-issue-link.yml` 会重新检查。维护者、仓库所有者和发布或依赖机器人等仓库自动化 PR 可豁免。
2. 派生仓库，从 `main` 创建分支。每个分支聚焦一项改动。
3. 按 PR 模板列出受影响的 crate、适用的[宪章](AGENTS.md)编号、验证结果和未覆盖范围。可链接已有任务记录。
4. 确认 CI 通过。Linux 和 Windows 的 `Cargo check` 以及 Linux 的 `Cargo test` 必须无警告通过，`Release PR validation` 汇总检查也必须通过。
5. 新增 API 通常会收到评审意见。请保持公共接口精简、稳定。

文档 PR 同样适用议题关联规则。修正错字或链接时关联对应议题，必要时可为整批文档修复新建议题，保留修改原因。

修改插件 ABI（`rpi-plugin-sdk`）时，在 PR 描述中明确指出，并记录版本和能力协商方式。ABI 改动会影响已编译的扩展。

修改会话持久化（`rpi-harness`）时，说明操作中途崩溃后的恢复行为。

## 发布

发布由维护者负责。

1. 普通 PR 不修改版本号。改动合入 `main` 后，维护者在 `main` 上手动执行 **Actions → CI → Run workflow**，启用 `prepare_release`。
2. 工作流创建或更新 Release PR。只有评审后合并该 Release PR 才授权发布。
3. 主分支 CI 发布 crate，创建 `vX.Y.Z` 标签，构建 GitHub Release 二进制文件并更新安装渠道。

不要在普通 PR 中升级版本或发布 crate。本地 `task publish` 供明确的手动恢复使用，避免与 GitHub 发布流程并发执行。

## 报告安全问题

请勿创建公开议题。报告方式见[安全政策](SECURITY.zh-CN.md)。
