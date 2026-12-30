---
name: rpi-release
description: 准备和核验 rpi Rust workspace 的正式版 Release PR、预览版和发布失败恢复。用于发布新版本、打 tag、检查 crates.io、GitHub Release、npm、安装渠道和官网部署，或整理发布流程。
---

# rpi 发布流程

## 先确认发布目标

- 日常正式版走 GitHub Actions 的 Release PR 流程。查询流程或排查状态时只读检查。手动触发 `main` 的 CI 可能自动合并并发布，先确认用户已授权发布。
- 普通 PR（包括 fork PR）不改版本。纯文档更新无需发版，内嵌文档有变化时运行 `sh scripts/sync-embedded-docs.sh`。不要在 PR 或 fork 中使用发布密钥。
- 宿主正式版和预览版均限 `1.x`。除下述单次迁移外，若 release-plz 要求升主版本，先恢复 Rust API 兼容性再重试，不能把破坏性变更改标为 minor 或 patch。独立扩展自行管理版本。
- `release-plz` 以共享稳定标签为基线，保留 API 检查。仅 1.5.0 → 1.6.0 已评估的 Rust 源码迁移允许在保持插件 ABI 4 的条件下走指定版本 Release PR。核实旧插件加载、迁移说明与 Rust 1.101 要求，新增不兼容项另行评估。仍需明确的发布授权。
- Keep API checks against the shared stable tag. Only the reviewed 1.5.0 → 1.6.0 source migration may use an explicit-version Release PR with plugin ABI 4 preserved. Verify old plugins, migration notes and Rust 1.101 requirements. Review further breaks separately and obtain release authorization.
- 从仓库根目录检查分支、远端稳定 tag、待合并的 Release PR 和正在执行的工作流。保留未提交修改，避免重复发布。旧分支或浅克隆可能缺少最新流程和 tag。

```bash
git status --short --branch
git log -1 --oneline --decorate
git ls-remote --heads origin main
git ls-remote --tags --refs origin 'v*' | grep -E 'refs/tags/v[0-9]+\.[0-9]+\.[0-9]+$' | sort -V -k2 | tail -5
gh pr list -R bigfish1913/pi-rust --base main --search 'head:release-plz-'
gh run list -R bigfish1913/pi-rust --workflow ci.yml --branch main --limit 5
gh release list -R bigfish1913/pi-rust --limit 5
```

以最新 `main` 的 `docs/maintaining/releasing.md`、`.github/workflows/ci.yml`、`.github/workflows/release.yml` 和 `scripts/release-automation.py` 为准。凭据配置见发布文档，不在日志、提交或 PR 中写入密钥。

## 正式版

1. CI 每天北京时间 00:00 在 `main` 运行。从 2026-12-08 起每隔三个上海自然日允许定时准备 Release PR，按原始工作流创建时间判断。普通 PR 合并只触发常规 CI。要提前准备，在 **Actions → CI → Run workflow** 选择 `main`，启用 `prepare_release`，保持 `publish_preview` 关闭。
2. CI 通过后，release-plz 根据 `release-plz.toml` 创建或更新同仓库的 `release-plz-*` 草稿 PR，统一版本并生成根目录 CHANGELOG。没有可发布变更时不新建发布。`scripts/sync-release-pr.sh` 同步内嵌文档、校验并将 PR 标为 ready。准备失败时修复并重跑，不要手动把未完成的草稿改为 ready。
3. 配置 `RPI_AUTOMERGE_APP_ID` 时，定时和手动准备都通过 **Merge automation PR** 校验 PR 来源、变更范围、完整 head SHA 和最新 `main` 基线后 squash 合并。基线过期时重新准备。未配置 App 时，定时任务申请 GitHub Auto-merge，手动准备的 PR 由维护者合并。
4. 合并后等待 `main` 的完整 CI 通过。发布脚本核实受测提交正是上游 Release PR 的合并提交，并检查 CHANGELOG、版本和 tag。新版本须高于已有稳定 tag，同一提交可重试，禁止移动已有 tag。
5. `release-helper.rs` 按依赖顺序校验并发布 11 个核心 crate 到 crates.io，然后在受测提交创建 `vX.Y.Z`。`release.yml` 直接调用 `release-binaries.yml`，构建并验证 6 个目标（Linux x64 GNU、x64 musl、ARM64 GNU，macOS ARM64、x64，Windows x64）。GitHub Release 先上传归档和 `.sha256`，最后发布 `rpi-release.json`。
6. npm 通过 OIDC 发布 `@bigfishnpm/rpi`，安装渠道更新 Homebrew、Scoop 并提交 Microsoft winget PR。配置 RustFS 后另行镜像到 CDN。逐项核对结果，winget 提交后仍需上游审核。官网单独使用 `task rpi-deploy` 部署。

如需指定正式版本且已配置合并 App，从最新 `main` 创建同仓库 `release-plz-*` 分支。按发布文档同步版本、锁文件、CHANGELOG、README 徽章和内嵌文档，提交并校验后创建面向 `main` 的 ready PR。在 `main` 运行 **Merge automation PR**，传入 `number` 和完整的 `head` SHA。后续仍由 `main` CI 发布。

## 预览版

推送到 `preview` 只做校验。发布时在 **Actions → CI → Run workflow** 选择 `preview`，启用 `publish_preview`。默认将 workspace 的 patch 加一，也可用 `preview_version` 指定 `1.x` 的 `X.Y.Z` 基础版本。生成 `vX.Y.Z-preview.N` GitHub 预发布版，跳过 release-plz、crates.io、npm、Homebrew、Scoop 和 winget。通过 `rpi update preview` 安装。

## 失败恢复与验收

先检查原运行的失败步骤、已发布版本与 tag 指向。优先重试失败环节，避免重复递增版本。重跑旧 CI 使用原提交的工作流，需要新版修复时用 `main` 上的对应恢复入口。

| 失败环节 | 恢复方式 |
| --- | --- |
| crates.io 或建 tag | 在 Release PR 合并后的原始 `main` CI 中重跑失败任务。已发布的 crate 会跳过，已有 tag 必须指向同一提交。 |
| 二进制或 GitHub Release | 在 `main` 运行 **Release binaries**，传入已有正式 `tag`。成功后也会触发 npm 和安装渠道。 |
| 仅 RustFS 镜像 | 在 **Release binaries** 传入已有 `tag` 并启用 `mirror_only`。 |
| npm | 在 `main` 运行 **Release npm package**，传入已有正式 `tag`。 |
| Homebrew、Scoop 或 winget | 在 `main` 运行 **Release install channels**，传入已有正式 `tag`。检查已有 winget PR，已关闭的提交需人工核实。 |

核对远端 tag、GitHub Release 的归档、校验文件和清单，以及各 crate 和安装渠道的实际版本。**Release channel drift** 每日或手动检查渠道差异，查看对应 issue 和 winget PR 状态。报告已完成、失败和等待审核的项目。

## 本地手动发布工具

仅在明确需要本地发布或恢复时使用 `Taskfile.yml` 和 `scripts/release.sh`。先同步稳定 tag 并检查工作区，脚本会执行 `git add -A`。推送 `v*` tag 也会触发二进制和渠道工作流，避免重复写入渠道。完整本地流程还包含官网部署，按授权范围选择阶段。

```bash
git fetch origin --tags
task publish -- --dry-run
task publish RELEASE_BUMP=none -- --from push --dry-run
task publish RELEASE_BUMP=none -- --only crates --dry-run
```

默认递增 patch，可指定 `RELEASE_BUMP=minor` 或 `RELEASE_VERSION=X.Y.Z`。workspace 已领先稳定 tag 时会复用准备好的版本，恢复时从未完成阶段开始。`--from`、`--only`、`--skip` 控制阶段，确认计划后去掉 `--dry-run`。只有明确授权才用 `--yes` 跳过 crates 和官网确认。`commit-channels` 位于推送之后，检查是否还有本地渠道提交需要通过正常 PR 流程同步。
