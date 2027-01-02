<!--
请求评审前阅读 docs/maintaining/pull-requests/README.zh-CN.md。自审和验证必填，可链接对应提交的记录。验证未完成时保留草稿。普通 PR 不修改版本或发布日志。
Read docs/maintaining/pull-requests/README.md before requesting review. Self-review and verification are required. You may link evidence for the tested commit. Keep incomplete work in Draft. Leave version bumps and release notes to Release PRs.
-->

## Summary / 变更摘要

<!-- Describe the problem, acceptance criteria, approach and impact.
说明问题、验收标准、方案选择和影响范围。 -->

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

## Author self-review / 作者自审

- [ ] I reviewed the entire diff against the target branch, including tests and callers. 已对照目标分支逐文件自审，含测试和调用方。
- [ ] This PR builds and passes on its own. 本 PR 可独立构建并通过测试。

- **Dependencies and merge order / 依赖及合入顺序** <!-- List prerequisites or state that there are none. 列出前置改动，独立提交可填无。 -->
- **Risk checked, findings and fixes / 检查的具体风险、发现及处理** <!-- Name one risk, how you checked it and the outcome. 至少写出一个风险、检查方法和结论。 -->
- **Remaining risks / 剩余风险** <!-- What still needs attention? 还有哪些风险？ -->

## How this was verified / 验证方法与结果

<!--
填写实测结果或证据链接，保留失败和未运行的项目及原因。修复后更新提交和结果。请脱敏。
Supply actual results or evidence links. Explain failures and unrun checks. Refresh the commit and results after fixes. Redact sensitive details.
PowerShell 环境变量设置见 CONTRIBUTING.zh-CN.md。See CONTRIBUTING.md for PowerShell environment variables.
-->

- **Tested head SHA and base SHA / 测试提交与基线 SHA**
- **OS and Rust toolchain / 系统和 Rust 工具链**

| Command / 实际命令 | Result or evidence / 结果或证据 |
| --- | --- |
| `cargo fmt --all -- --check` | |
| `RUSTFLAGS="-D warnings" cargo check --workspace --all-targets --locked` | |
| `RUSTFLAGS="-D warnings" RUSTDOCFLAGS="-D warnings" cargo test --workspace --locked` | Passed / 通过 `<n>` · Failed / 失败 `<n>` · Ignored / 忽略 `<n>` |

- **Regression and focused checks / 缺陷复现、回归和专项检查** <!-- Include the failing case before the fix and the passing result afterwards. 附修复前的失败用例和修复后的结果。 -->
- **Actual entry point, expected and observed results / 真实入口、预期和实测** <!-- Describe inputs and what you observed. 写明使用的输入及观察到的结果。 -->
- **Coverage gaps, ignored tests and pending CI / 未覆盖项、忽略原因和待完成的 CI**

<!-- 性能改动附同等负载下的前后数据和退化场景。For performance changes include comparable before/after measurements and regressions. -->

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
