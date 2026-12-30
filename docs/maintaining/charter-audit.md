# 项目宪章检查记录 / Project charter review

基线为 `f2b6f3bac`，适用[项目宪章](../../AGENTS.md) 1.1.0。本次检查聚焦凭据处理、配置文件写入、依赖和维护文档。未逐行审查所有模块，也未审查独立扩展仓库。

This review uses `f2b6f3bac` and [charter](../../AGENTS.en.md) 1.1.0. It covers credential handling, configuration writes, dependencies and maintenance documentation. It does not cover every code path or separate extension repositories.

## 决策与验收 / Decisions and acceptance

### DAT-01, DAT-02, QA-01

凭据、服务商配置、模型、请求补丁和 CLI 参数原先会在 `Debug` 中展开私有值。改为显式选择诊断字段，默认隐藏自定义请求头值。用虚构数据验证普通及多行调试格式，分别检查请求补丁仍会生效、存储格式仍能往返。未发现实际凭据外泄的证据。

Derived `Debug` output exposed private fields in credentials, provider configurations, models, request patches and CLI arguments. Explicit diagnostic fields and masking unknown header values limit disclosure. Offline fixtures cover compact and pretty formatting, patch application and serialization round trips. This finding does not establish that a real credential was disclosed.

### SEC-02, SEC-04, DAT-03, DAT-04, QA-02, QA-04

原迁移逻辑可能将失败的移动计作成功。提前创建 `agent/` 还会阻止重试。现先检查源文件、在同级临时目录写入完整配置、整体发布并核对内容，再清理旧文件。常规启动及 `auth` 在迁移出错时停止，避免获取资源锁时创建新目录。发布后的清理失败需要用户检查两个目录。已有 `agent/` 或显式指定配置目录时仍不迁移。模型配置快照使用独立文件名和受限权限，避免同秒覆盖，备份失败时中止改写。

The old migration could count failed moves as successful. Creating `agent/` too early also prevented retries. The CLI checks source files, stages the complete layout in a sibling directory, publishes it together and checks contents before removing old files. Normal startup and `auth` stop on migration errors before resource leases can create a directory. A cleanup error after publication requires inspecting both locations. Existing agent homes and explicitly configured homes are still skipped. Model snapshots use unique names and private writes. A backup error stops the rewrite.

回归入口为 `config::tests` 和 `agent_dir_home`。在临时主目录中验证非法来源、重试、旧文件保留、权限和重复启动。清理时先把旧路径原子移到私有目录，再核对内容。新写入原路径的替代文件不会被删除。核对失败时，优先恢复原路径，若已有其他写入则保留报错所示路径。迁移期间仍应避免通过已打开的文件描述符原地写入。

Use `config::tests` and `agent_dir_home` to check invalid sources, retry, original retention, permissions and repeated startup in a temporary home. Cleanup moves each source into a private directory before verification. New replacements at the original path survive. On mismatch the host restores the original name when available, otherwise it retains the file at the reported path. Avoid in-place writes through open file descriptors during migration.

### SIM-01, DIP-01, DEP-01, QA-03

按实际引用核对依赖，移除未使用的直接依赖声明，将 `codepage` 限于 Windows。遥测库仍是工作区成员。保留根清单中的 `rpi-telemetry` 版本声明，供发布助手校验。发布分组测试同时核对内部依赖路径和版本。检查锁文件没有新增依赖或版本升级。参数解析测试显式提供扩展目录，更新路径测试用规范化后的目标校验错误信息，保留对链接本身的拒绝断言。

Source and manifest checks identified unused direct dependencies. `codepage` is now Windows-only. Telemetry remains a workspace member. The root manifest retains the `rpi-telemetry` version pin required by the release helper. The release group test also checks internal dependency paths and versions. The lockfile has no new packages or upgrades. Argument tests supply explicit extension paths. Update tests compare the canonical target in diagnostics while retaining assertions that reject link leaves.

### GOV-01, GOV-02, GOV-04, GOV-05

核对中英文宪章的编号和约束等级、PR 模板中的 crate、凭据路径及环境变量作用域、Cargo 示例、发布顺序和内嵌文档快照。剩余工作优先处理 crate README 和协议文档。筛查未发现汉字且没有同名语言配对的文件只能定位部分缺口。含代码或中英混排的文档仍需按章节核对行为、限制与示例。

Check charter IDs and levels across translations, the PR crate list, credential paths and environment scoping, Cargo examples, publication order and embedded copies. Prioritize crate READMEs and protocol documentation in further translation work. Scanning for missing Han characters and absent language pairs catches only some gaps. Code samples and mixed-language documents still need section-level comparison of behavior, limitations and examples.

#### 待核对的中文版本 / Chinese editions to verify

本次对 140 个 Markdown 文件的初筛找到 46 个无汉字、也未找到对应语言文件的候选项。下表按目录列出当时的结果。发布宣传稿等渠道专用材料需要先核实是否另有对应版本。

The initial language check flagged 46 of 140 Markdown files without Han characters or an identified companion. The list is a snapshot. Check whether channel-specific material such as promotional copy has a separately named translation.

| 目录 / Directory | 文件 / Files |
| --- | --- |
| `.` | [CODE_OF_CONDUCT.md](../../CODE_OF_CONDUCT.md), [ROADMAP.md](../../ROADMAP.md) |
| `crates` | [rpi-agent/README.md](../../crates/rpi-agent/README.md), [rpi-ai/README.md](../../crates/rpi-ai/README.md), [rpi-durable/README.md](../../crates/rpi-durable/README.md), [rpi-extensions/README.md](../../crates/rpi-extensions/README.md), [rpi-harness/README.md](../../crates/rpi-harness/README.md), [rpi-plugin-sdk/README.md](../../crates/rpi-plugin-sdk/README.md), [rpi-telemetry/README.md](../../crates/rpi-telemetry/README.md), [rpi-tools/README.md](../../crates/rpi-tools/README.md), [rpi-tui/README.md](../../crates/rpi-tui/README.md) |
| `demo` | [README.md](../../demo/README.md) |
| `docs/architecture` | [agentloop-recovery-settlement.md](../../docs/architecture/agentloop-recovery-settlement.md), [standalone-main-chain.md](../../docs/architecture/standalone-main-chain.md) |
| `docs/debugging` | [session-cold-start.md](../../docs/debugging/session-cold-start.md) |
| `docs/distribution` | [prebuilt-cli.md](../../docs/distribution/prebuilt-cli.md) |
| `docs/extensions` | [side-questions.md](../../docs/extensions/side-questions.md), [tool-program.md](../../docs/extensions/tool-program.md) |
| `docs` | [external-tools-rpc.md](../../docs/external-tools-rpc.md), [host-mini-native-binding-prep.md](../../docs/host-mini-native-binding-prep.md), [live-commands.md](../../docs/live-commands.md), [live-provider-catalog.md](../../docs/live-provider-catalog.md), [local-resource-management.md](../../docs/local-resource-management.md), [message-image-file-io-rpc.md](../../docs/message-image-file-io-rpc.md), [message-queries-rpc.md](../../docs/message-queries-rpc.md), [native-execution-hooks.md](../../docs/native-execution-hooks.md), [plugin-events.md](../../docs/plugin-events.md), [plugin-services.md](../../docs/plugin-services.md), [prompt-run-id-rpc.md](../../docs/prompt-run-id-rpc.md), [resource-fork-configuration.md](../../docs/resource-fork-configuration.md), [resource-selection-rpc.md](../../docs/resource-selection-rpc.md), [resource-transition-rpc.md](../../docs/resource-transition-rpc.md), [saved-session-resource-read.md](../../docs/saved-session-resource-read.md), [session-tools-rpc.md](../../docs/session-tools-rpc.md) |
| `docs/maintaining` | [releasing.md](../../docs/maintaining/releasing.md) |
| `docs/performance` | [benchmark-vs-pi.md](../../docs/performance/benchmark-vs-pi.md), [history-restore-envelope-reservation.md](../../docs/performance/history-restore-envelope-reservation.md), [history-restore-interrupted-create.md](../../docs/performance/history-restore-interrupted-create.md), [history-restore-prepare-profile.md](../../docs/performance/history-restore-prepare-profile.md), [host-memory.md](../../docs/performance/host-memory.md) |
| `docs/promotion` | [03-english-showhn-devto-reddit.md](../../docs/promotion/03-english-showhn-devto-reddit.md), [04-submissions-twir-and-awesome-rust.md](../../docs/promotion/04-submissions-twir-and-awesome-rust.md), [05-awesome-list-survey.md](../../docs/promotion/05-awesome-list-survey.md), [06-directory-survey.md](../../docs/promotion/06-directory-survey.md) |
| `packaging` | [README.md](../../packaging/README.md) |
| `scripts/fixtures/codemode-parity` | [README.md](../../scripts/fixtures/codemode-parity/README.md) |

## 验证结果 / Verification results

在 macOS ARM64 上分批验证本分支，基线之后合入 `main` 的 `d515b289a` 不在本次测试范围内。以下结果不代表全部仓库集成测试或其他平台均通过。

Verified in batches on macOS ARM64. The later `main` commit `d515b289a` is outside the tested baseline. Coverage excludes the full integration suite and other platforms.

| 检查 / Check | 结果 / Result |
| --- | --- |
| `cargo fmt --all -- --check`、`git diff --check` | 通过 / Passed |
| `RUSTFLAGS="-D warnings" cargo check --workspace --all-targets --locked --offline` | 通过 / Passed |
| 工作区库测试、`agent_dir_home` 和 `review_regressions` / Workspace library tests and two integration targets | 14 个目标分批复测，4,247 通过，10 项原有忽略 / 14 targets rerun in batches, 4,247 passed and 10 previously ignored |
| `rpi --help`、`rpi --offline --no-extensions --no-approve --list-models`、`rpi auth check --provider openai --json` | 临时主目录实测通过，覆盖迁移失败与重试、权限和凭据隔离 / Passed with isolated homes, including retry after migration failure, permissions and credential isolation |
| `scripts/test_website.py`、`scripts/test_refresh_readme_images.py`、`scripts/test_release_channels.py`、`scripts/test_pr_issue_link.py` | 56 通过，3 项因未设置 `CADDY_BIN` 跳过 / 56 passed, 3 HTTP tests skipped because `CADDY_BIN` was unset |

测试构建使用 `cargo test --workspace --lib --test review_regressions --test agent_dir_home --no-fail-fast --locked --offline`。缓存盘上的限时用例失败后，将测试二进制复制到本机临时盘，使用各 crate 的工作目录、系统默认临时目录和正常的 Unix 信号掩码重新运行。未调整断言或超时。上述计数取自分批运行，未重复计入测试启动的子进程。CLI 测试链接时，macOS 链接器提示 `__eh_frame` 超出紧凑展开表容量。

The test build used the Cargo command above. After timed tests failed on the cache volume, the test executables were copied to local temporary storage and rerun from each crate directory with the default temporary directory and standard Unix signal delivery. Assertions and deadlines were unchanged. Counts use the batched runs and exclude nested test processes. The macOS linker warned that the CLI test binary's `__eh_frame` exceeded the compact unwind table limit.
