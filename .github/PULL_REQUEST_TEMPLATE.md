<!--
请简述改动和验证依据，删除不适用的部分。普通功能和修复 PR 不修改 crate 版本，版本和发布日志由维护者发起的 Release PR 管理。
Thanks for the PR. Keep the description focused on what changed and how you know
it works. Delete any section that does not apply.
Do not bump crate versions for a feature/fix PR; a maintainer-triggered Release PR manages
the shared workspace version and release changelog.
-->

## Summary / 变更摘要

<!-- What changed and why? Describe important decisions and their impact.
简述改动和原因，注明重要决策及影响范围。 -->

## Affected crates / 影响范围

<!-- Tick everything the diff touches. 勾选全部受影响项。 -->

- [ ] `rpi-telemetry`
- [ ] `rpi-ai`
- [ ] `rpi-agent`
- [ ] `rpi-tools`
- [ ] `rpi-durable`
- [ ] `rpi-runtime`
- [ ] `rpi-harness`
- [ ] `rpi-tui`
- [ ] `rpi-cli`
- [ ] `rpi-plugin-sdk`
- [ ] `rpi-extensions`
- [ ] docs / website / CI only （仅文档、网站或 CI）

## Type of change / 变更类型

- [ ] Bug fix (non-breaking) · 缺陷修复，保持兼容
- [ ] New feature (non-breaking, additive) · 新增功能，保持兼容
- [ ] Breaking change to a published API · 已发布 API 的不兼容变更
- [ ] Plugin ABI change · 插件 ABI 变更
- [ ] Documentation or CI only · 仅文档或 CI

## Constitution Check / 宪章检查

<!--
For applicable rules only, link the rule IDs to the tasks and measures taken.
Record results and coverage gaps below, or link the existing task record.
仅列本次改动涉及的原则编号、对应任务及落实措施。在下方记录验证结果和未覆盖范围，或链接已有任务记录。
-->

## How this was verified / 验证方法与结果

<!--
请附实际执行的命令与结果。在工作区测试基础上，补充相关测试名、手动 CLI 记录或恢复案例。
Paste the commands you ran and the result. `cargo test --workspace --locked` is
the baseline; add whatever else is relevant (a new test name, a manual CLI
transcript, a session file that now recovers).
-->

```bash
cargo fmt --all -- --check
RUSTFLAGS="-D warnings" cargo check --workspace --all-targets --locked
RUSTFLAGS="-D warnings" RUSTDOCFLAGS="-D warnings" cargo test --workspace --locked
```

<!-- PowerShell 用户请先设置下列环境变量，再运行 Cargo 命令。
PowerShell: set $env:RUSTFLAGS = "-D warnings" and
$env:RUSTDOCFLAGS = "-D warnings" before running the Cargo commands. -->

## Notes for reviewers / 评审说明

<!--
请指出需要复核的依赖方向、公共 API、会话持久化、插件 ABI 或 SECURITY.md 中的安全边界变更。
Call out anything that needs a second opinion: dependency direction, a public
API addition, a change to session persistence, the plugin ABI, or the security
boundary described in SECURITY.md.
-->

- [ ] I kept the `rpi-ai → rpi-agent → rpi-tools → rpi-harness → rpi-cli`
      dependency direction (no new backwards edges). 保持依赖方向，无新增反向依赖。
- [ ] Compilation is warning-free (CI checks Linux and Windows with `-D warnings`). 编译无警告。
- [ ] New behaviour has a test that runs offline (no live provider, no network). 新行为有离线测试。
- [ ] Public API additions have doc comments. 新增公共 API 有文档注释。

## Related issues / 关联议题

<!--
请按下列格式关联已有议题，维护者及仓库自动化 PR 可豁免。修改描述后会重新检查。
Required. Link the issue this PR resolves with `Closes #123` (or `Closes
https://github.com/bigfish1913/pi-rust/issues/123`). The "Require linked issue"
check fails when no existing issue is referenced; it re-runs when you edit this
description. Maintainer PRs and repository automation are exempt.
-->
