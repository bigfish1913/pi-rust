# Releasing rpi

## Normal releases every three days

Contributors, including fork contributors, submit code and tests without changing
versions. Every day at 00:00 Asia/Shanghai (16:00 UTC), the **CI** workflow runs
against `main`. Every third calendar day, counting from December 8, 2026 in
Asia/Shanghai, the scheduled run can prepare a stable release. If `release-plz`
finds publishable package changes since the last stable release, it creates or
updates a draft Release PR. It prepares the version
and root changelog, synchronizes the embedded documentation, validates the core
crates, and marks the PR ready. The shared workspace version and `rpi` version
group keep the core crates together; examples are excluded.

The dedicated merge GitHub App squash-merges only the prepared same-repository
`release-plz-*` PR and `automation/readme-images` PR targeting `main`. The merge
job checks the PR identity and prepared head SHA, verifies the actual changes,
and checks that the base is still current. The Release PR check covers versions,
the workspace lock entries, changelog and bundled documentation. If `main`
advances during preparation, the next eligible scheduled run or a new dispatch
rebuilds the PR from the latest `main`.

When `RPI_AUTOMERGE_APP_ID` is set, only these two upstream PR branches defer
full PR CI. Ordinary and fork PRs run the four required checks under the `main`
Ruleset. A merge by the App triggers normal push CI on `main`, and the release
still depends on that run passing. Without the App, scheduled Release PRs and
image PRs request ordinary GitHub Auto-merge. Draft Release PRs defer full CI
until preparation finishes in either mode.

### Rust compatibility and the release baseline / Rust 兼容性与发布基线

`release-plz` prepares PRs using the shared stable Git tag `vX.Y.Z` for all
core crates. Keep `git_only` and API checks enabled. The registry still has
yanked 2.0.0 packages with unresolvable dependencies. The separate release
helper continues to publish to crates.io after the tested Release PR merges.

Host releases and previews stay on **1.x**. Preserve struct literals and
exhaustive matches. Stop on a proposed major bump and restore compatibility.
The only exception here is the reviewed Rust source migration from 1.5.0 to
1.6.0 with plugin ABI 4 preserved. Use the explicit-version Release PR procedure
below for that transition. Include the affected APIs, caller changes and Rust
1.101 requirement in the changelog. Verify old plugin loading and review any
additional incompatibilities before merging. The 1.x gate also applies to
retries. Independent extensions keep their own versions.

`release-plz` 准备 PR 时，所有核心 crate 都以同一个稳定 Git 标签 `vX.Y.Z` 为基线。
保留 `git_only` 和 API 检查，避免选中依赖已无法解析的撤回版 2.0.0。
Release PR 合并并通过测试后，仍由独立的发布助手上传到 crates.io。

宿主正式版与预览版均限 **1.x**，重试也受此限制。保持结构体字面量和穷尽匹配兼容。
遇到主版本升级建议应停止并恢复兼容性。唯一例外是已评估的 1.5.0 到 1.6.0 的 Rust
源码迁移，前提是插件 ABI 4 保持兼容。此次按下文指定版本的 Release PR 流程准备，
在更新日志列出涉及的接口、调用方改法和 Rust 1.101 要求。合并前验证旧插件加载，
另行评估任何新增的不兼容项。独立扩展自行管理版本。

An ordinary merge runs CI. To prepare a Release PR outside the three-day
schedule, use **Actions → CI → Run workflow**, select
`main`, and leave `prepare_release` enabled. With the App configured, manual
dispatch uses the same validated merge path. With the App disabled, the resulting
PR requires a maintainer merge. After the Release PR reaches `main` and its CI
passes:

1. The existing release helper publishes the core crates in dependency order.
2. Automation creates `vX.Y.Z` at the tested main commit. Existing tags are never
   moved; retrying the same release commit is supported.
3. A reusable workflow builds all six platforms (including the static
   `x86_64-unknown-linux-musl` Linux binary), verifies the archives, uploads
   their checksums and publishes `rpi-release.json` last.
4. npm, Homebrew and Scoop are updated independently; a new-version PR is submitted
   to `microsoft/winget-pkgs`. npm first tests installation of its packed archive
   and the native command, then publishes `@bigfishnpm/rpi` using OIDC.
   Microsoft review/CLA completion remains external. The channels do not block each
   other, so a channel can be left behind by one failed job; the scheduled
   **Release channel drift** workflow compares every channel with the newest stable
   release and keeps an issue open until the gap closes.

No release runs in fork repositories or on PR events. Publication additionally
requires a merged PR from an upstream `release-plz-*` branch whose merge commit
matches the tested main commit. A fork branch with that name does not qualify.
Do not use `pull_request_target` to execute contribution code with release secrets.

### Preview releases

Preview publication is manual. A push or merge to `preview` runs validation only; dispatch
the CI workflow on `preview` with `publish_preview=true` to build and publish the prebuilt
binaries. It creates a GitHub prerelease with a `vX.Y.Z-preview.N` tag. The default
base increments the workspace patch version. Set `preview_version` to an explicit
`X.Y.Z` base to preview a different release series. Preview publication skips
release-plz, crates.io, npm and
Homebrew/Scoop/winget channels. The preview binary is available through the explicit
`rpi update preview` command; normal stable update checks never select a prerelease. A
preview binary still checks crates.io for the stable line and therefore tells the user to
run `rpi update` when a formal release is available.


A documentation update does not require a version bump. Keep `Cargo.toml`,
`Cargo.lock`, existing tags and install-channel manifests unchanged, and do not
run `task publish` or merge a Release PR solely to publish documentation. Update
the relevant `docs/rpi-tool/` sources and run `sh scripts/sync-embedded-docs.sh`
when the bundled documentation changes.

The Release PR merge remains the only action that authorizes publication. If the
explicit requirement is to avoid release
automation entirely for a documentation-only change, maintainers can include
`[skip ci]` in the final merge commit message (or the squash commit message).
GitHub then skips the push/PR workflows, including the CI job that calls release
automation. Run documentation checks locally first; do not use this shortcut for
code changes or to bypass required checks. Skip directives leave required checks
pending, so repositories that require them must use their normal reviewed merge
process instead. They do not disable manually dispatched workflows.

Website deployment is separate from merging documentation and is not implied by
a documentation-only merge.

### One-time setup

The repository already uses `CARGO_REGISTRY_TOKEN` for crates.io. Add one secret,
`RELEASE_AUTOMATION_TOKEN`, for preparing PRs, updating queued PR branches, refreshing README image dates and writing the external channels.
Use a maintainer or dedicated bot **classic PAT with `public_repo`**, with access
to these public repositories:

- `bigfish1913/pi-rust`: prepare Release PRs and the restricted README image PR, and update approved PR branches.
- `bigfish1913/homebrew-tap` and `bigfish1913/scoop-bucket`: update channel files.
- The token owner's fork of `microsoft/winget-pkgs`: create/sync the fork, push
  manifest branches, and submit upstream PRs. The upstream repository belongs to
  Microsoft; an own-repositories-only fine-grained token is not a replacement
  for this public contribution permission. See [GitHub's token limitations](https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/managing-your-personal-access-tokens#fine-grained-personal-access-tokens-limitations).

Set it in repository Settings → Secrets and variables → Actions, or locally with
`gh secret set RELEASE_AUTOMATION_TOKEN --repo bigfish1913/pi-rust` (interactive
input). Never put the token in a commit or PR description. The publishing jobs
use the built-in `GITHUB_TOKEN` for this repository and the Cargo secret only in
the crates publishing step. The automation token is only supplied to the steps
that prepare PRs (including the README image refresh), request Auto-merge for the
Release PR, synchronize one queued branch, or write channels.

Keep **Allow auto-merge** enabled for the fallback path. To enable the validated
merge path:

1. Create a private GitHub App with repository **Contents** and **Pull requests**
   read/write permissions, disable webhooks, and install it only on `pi-rust`.
2. Restrict the Actions environment `automation-merge` to the branch `main`,
   with no tag deployment policy. Store the App private key as the environment
   secret `RPI_AUTOMERGE_APP_PRIVATE_KEY`.
3. Add that App as a **For pull requests only** bypass actor in the existing
   `main` required CI checks Ruleset. Keep the current required checks and strict
   up-to-date policy.
4. Set the repository Actions variable `RPI_AUTOMERGE_APP_ID` to the App ID last.
   Deleting the variable restores the ordinary CI and merge path.

The App uses an installation token scoped to this repository. The protected
merge job loads the prepared PR as Git objects and reads its files without
checking out or executing the PR's contents. Keep the App key in the restricted
environment and the existing release PAT out of the bypass list.

The binaries workflow is called directly after tag creation: a tag created with
the built-in `GITHUB_TOKEN` does not start another push-triggered workflow.

### Workflow reliability and required checks

The required `Release PR validation` check aggregates the repository validation
jobs for ordinary PRs and for ready Release PRs on the standard GitHub merge path.
A resource, platform or extension compatibility failure fails the aggregate check.
Draft Release PRs defer those jobs during preparation. With the merge App enabled,
the upstream release and README image PRs use scoped validation. The skipped
automation jobs have separate check names.

The native ABI parity fixture has its own `Cargo.lock`. Release preparation updates
its local `rpi-plugin-sdk` entry to the workspace version. The protected release merger
checks that version and verifies that the fixture's other resolved dependencies stay fixed.

Linux x86_64 release and startup-smoke runners use `ubuntu-24.04`, keeping the
release glibc baseline explicit. The historical resource benchmark also uses
`ubuntu-24.04`: moving `ubuntu-latest` must not silently change the environment
under an absolute latency budget. Normal check/test jobs retain `ubuntu-latest`
coverage. Resource diagnostics include the OS, runner image, CPU and compiler;
the modern/legacy budgets and complete 701000-frame workload remain enforced.
A pinned runner reduces environment drift, not all hosted-runner contention: a
repeatable failure on that runner still needs profiling, not a threshold bump.

Both musl setup and extension native-dependency setup bound apt calls and retry
failures. Partial index/DNS errors must fail `apt-get update` instead of allowing
stale indexes to look successful. An existing musl compiler avoids apt access,
but must still link and run a static probe. Release setup stays inline because
recovery checks out an old tag that cannot contain a newly added helper script.

`Release PR validation` rejects cancelled jobs. `CI transient recovery` retains the trusted `main` release policy for scheduled, push and manual CI. If the first attempt has a cancelled validation job and no failed validation family, it reruns the entire workflow once so downstream release preparation can run. For PRs, [the recovery policy](testing.md#pr-ci) requires a confirmed hosted runner allocation failure. Recovery reads GitHub metadata without checking out the triggering branch.

`Release PR validation` 会拒绝取消的任务。`CI transient recovery` 保留 `main` 定时、推送和手动 CI 的发布恢复策略。首次运行有验证任务取消且没有验证组失败时，完整重跑一次，以便继续后续发布准备。PR 的[恢复策略](testing.md#pr-ci)要求确认托管执行器分配失败。恢复流程只读取 GitHub 元数据，不检出触发分支。

The scheduled README image refresh runs on Mondays at 00:17 UTC+8. It skips that week when the queue is busy or cannot be read. Manual dispatch remains available. The App still verifies that `automation/readme-images` changes only the same date in both READMEs.

README 图片每周一北京时间 00:17 定时刷新。队列忙或无法读取时跳过当周刷新，保留手动触发入口。App 仍只允许 `automation/readme-images` 在两份 README 中同步修改同一日期。

### Serial PR updates

**串行同步 PR**

The [queue workflow](../../.github/workflows/pr-merge-queue.yml) follows GitHub Squash Auto-merge requests enabled by the repository owner for ordinary PRs targeting `main`. Disable Auto-merge to leave the queue. External contributors need an owner approval on the current SHA and forks must allow maintainer edits. Owner-authored PRs use the owner’s Auto-merge request. Drafts, changes requested, conflicts and release or image automation branches are excluded.

A main push, Auto-merge change, PR close or readiness change, completed PR CI or manual dispatch wakes one serialized run. Requests are considered in enablement order, then by PR number. A current PR waiting for checks or merge holds the slot. A failed head can yield to another PR. For a behind candidate, the updater reads the queue twice and submits at most one `update-branch` request with `expected_head_sha`. It never merges, approves reviews or authorizes fork workflows. GitHub handles the actual squash under strict protection. Concurrent changes to the base can require another update. Existing current PRs can still merge independently.

The job reads only the script from trusted `main` in the main-restricted `automation-merge` environment. It uses the read-only job token for metadata. The existing non-bypass `RELEASE_AUTOMATION_TOKEN` is passed to the update request so GitHub can start PR CI. Keep the token out of the bypass list. If the fork is read-only, a new commit needs review or a workflow needs approval, resolve that condition manually. Use **Serial PR updates → Run workflow** on `main` to inspect the choice, then enable `apply` to request an update. There is no polling or release dispatch.

[队列工作流](../../.github/workflows/pr-merge-queue.yml) 处理仓库所有者为普通 `main` PR 开启的 Squash 自动合并请求。关闭自动合并即可退出。其他作者的 PR 需要所有者批准当前 SHA，Fork 还须允许维护者编辑。所有者自己的 PR 以其开启自动合并为准。草稿、要求修改、有冲突以及发布和图片自动化分支不参与同步。

主线推送、自动合并变更、关闭 PR、草稿状态切换、PR 的 CI 结束和手动触发都会唤醒串行任务。按开启时间、PR 编号排序。已有最新分支等待检查或合并时不更新其余分支，失败项可让行。工作流写入前再次读取队列，最多为一条落后分支提交带 `expected_head_sha` 的 `update-branch` 请求。合并仍由 GitHub 按严格保护执行。主线并发变化可能需要再次同步，已经是最新的 PR 仍能独立合并。

工作流在仅允许 `main` 的 `automation-merge` 环境中读取主线脚本。只读任务令牌用于查询，更新请求使用现有 `RELEASE_AUTOMATION_TOKEN` 来触发正常 CI。该令牌不能加入绕过名单。队列不会批准评审、代为授权 Fork 工作流、轮询或触发发布。若需处理只读 Fork、重新评审或工作流审批，请先解决对应条件。在 `main` 上手动运行 **Serial PR updates** 默认只预览，勾选 `apply` 才会申请同步。

### Recovery and release records

- Re-run failed jobs on the Release PR's original main CI run. Existing crates
  are skipped by the release helper; an existing tag must match the same commit.
- A re-run reuses the workflow file from the original commit, so it cannot pick
  up an automation fix. When the binaries job was blocked by infrastructure (a
  failed apt install, for example), dispatch **Release binaries** on `main`
  with the already-published `tag` instead: the attach step updates an existing
  release in place, and the tag and crates.io versions are left untouched.
- A stable release with a published `rpi-release.json` is verified and reused.
  An inconsistent manifest fails closed. Investigate the tag and hashes before
  attempting a repair. Never overwrite an immutable CDN object to force a match.
- For a channel failure, run **Release install channels** from Actions on `main`
  with the published tag. It verifies all six archives before regenerating
  manifests. Existing winget PRs/files are reused; closed submissions require
  maintainer inspection. Tap updates refuse to downgrade a newer version.
- Each run saves `channel-manifests-vX.Y.Z` as an artifact. The checked-in
  `packaging/` files are the baseline; generated manifests carry the actual
  published version/checksums. No bot commits directly to protected `main`.
- For an npm failure, run **Release npm package** from Actions on `main` with the
  already-published stable tag. It verifies the release again, skips an existing
  npm version, and never downgrades `latest` when backfilling an older version.
  The publish job first asks npm to exchange this workflow's OIDC token for a
  publish token, so a misconfigured trusted publisher fails before packaging with
  the claims npm compared instead of a bare `404` after a signed provenance
  statement. That preflight is skipped when the version is already published,
  because only a new version needs the binding.
- **Release channel drift** runs daily and on demand. It exits non-zero, creates or
  updates one `Release channel drift` issue with the recovery command per lagging
  channel, and closes that issue when every tracked channel matches again. winget
  is reported but never fails the check, because it waits on an upstream review.
- Website deployment remains the separate `task rpi-deploy` operation.

## npm distribution

The npm package `@bigfishnpm/rpi` installs the `rpi` command using the prebuilt GitHub
Release for the workspace version. Node.js 20+ is required to install and launch
it. No npm dependencies or Rust compiler are needed. The package pins
`rpi-release.json`; the installer checks the archive size and SHA-256 as well as
the extracted executable SHA-256 before installing it.

Stable binary releases automatically call
[Release npm package](../../.github/workflows/release-npm.yml) after uploading all
six distributions and the manifest. The npm job runs independently of the other
install channels. Preview releases skip it. Normal CI also runs the npm tests
offline, including fork PRs, without publish permissions.

### One-time npm trusted publisher setup

In [the package settings](https://www.npmjs.com/package/@bigfishnpm/rpi/access),
add a GitHub Actions trusted publisher with organization/user `bigfish1913`,
repository `pi-rust`, and these workflow filenames. Each configuration is one
connection for exactly one filename; a value that holds several filenames matches
no workflow and every exchange fails. npm compares the OIDC claims of the
publishing job, and a job defined by a reusable workflow reports that file as its
`job_workflow_ref`, so `release-npm.yml` is the entry that authorizes the publish
step itself. The calling workflows are added as separate connections because they
are cheap (npm allows up to ten) and cover a token whose `workflow_ref` is the
workflow that started the run:

| Workflow filename | OIDC claim | Entry point |
| --- | --- | --- |
| `release-npm.yml` | `job_workflow_ref` (defines the publish job) | Every path |
| `ci.yml` | `workflow_ref` | Automatic Release PR → binaries → npm publishing |
| `release-binaries.yml` | `workflow_ref` | Direct tag builds and manual binary recovery |

Select **Allow npm publish** for each configuration; configurations created after
2026-09-03 default to allowing only staged publishing, which does not permit this
workflow's direct `npm publish`. Leave the optional environment name empty: a
configured environment that the job does not declare never matches. The workflows
pass `id-token: write` through the complete call chain, while ordinary test jobs
retain read-only permissions.

This uses GitHub-hosted runners, Node.js 24 and npm 11.12.1. npm exchanges OIDC
for a short-lived credential and publishes provenance; no `NPM_TOKEN` secret or
interactive 2FA is needed in GitHub Actions. Create each configuration shortly
before its first new-version publication: npm requires the first successful
publication from each new connection within two days, and publishing an
already-published version validates nothing. Every later release reuses the
configuration that its own publish validated. See
[npm trusted publishing](https://docs.npmjs.com/trusted-publishers/).

`scripts/npm-oidc-preflight.mjs` prints the claims this repository actually sends
and the registry's rejection, so a rejected binding names the mismatching values
instead of an unexplained `404`; read it in the
**Verify npm accepts this workflow before packaging** step of a failing run.

### Automatic publication and recovery

The job validates a stable `vX.Y.Z` tag, its source commit, and every distribution
against the GitHub Release. `RPI_NPM_RELEASE_VERSION` and
`RPI_NPM_RELEASE_MANIFEST` pin preparation to that release independently of the
checked-out workspace version. Before publishing, it runs the npm tests, packs
the package, installs the archive into a temporary prefix, and checks the native
`rpi --version` output. Download or checksum failures prevent publication.

Publication is serialized across versions. An already-published version is
skipped without changing tags. A previously unpublished version older than
`latest` is published under `backfill`, preserving `latest`. Registry connection,
authentication and server failures stop the job rather than being treated as an
absent version. The publisher waits for the new version endpoint when npm accepts
a release asynchronously.

Before packaging, the job looks the version up on the registry and, only when the
version is still unpublished, runs `scripts/npm-oidc-preflight.mjs`. The preflight
performs the same OIDC exchange as the CLI, so a trusted publisher mismatch fails
in seconds with the claims npm compared; the CLI itself treats a rejected exchange
as "no OIDC here" and then publishes anonymously, which the registry answers with
`404 PUT /@scope%2Fname`. Do not remove the preflight: without it the only symptom
is that bare 404 after a signed provenance statement, which is what left
`@bigfishnpm/rpi` on 0.22.1 through the 0.23.0, 0.24.x and 0.25.0 releases.

To retry npm alone, use **Actions → Release npm package → Run workflow**, select
`main` and supply the existing stable tag. Tags predating npm support can be
published this way without rebuilding their Rust binaries or changing Cargo.

### Local publication

After the matching GitHub Release has all six distributions and its manifest:

```bash
npm run prepare:release   # sync package.json to Cargo.toml and pin the release manifest
npm test
npm pack --dry-run       # inspect the package file list
npm publish --dry-run
npm whoami               # authenticate with npm login if necessary
npm publish
npm view @bigfishnpm/rpi version
```

`npm publish` runs preparation again and fails if the matching release manifest
is unavailable or incomplete. Publishing requires npm permissions for the
`bigfishnpm` user scope and the package, and may require browser authentication
or a one-time password. Run `npm profile get "two-factor auth"` to confirm 2FA
is enabled. Browser authentication requires an interactive terminal. GitHub
Actions uses the trusted publishers above; other headless environments need their
own supported OIDC configuration or an appropriately scoped npm token. Never
commit authentication tokens or one-time passwords.

A first publication may return HTTP 202 and report that the package is being
processed. Do not republish or bump the version solely because `npm view` still
returns 404. Check `npm dist-tag ls @bigfishnpm/rpi` and the registry's version
endpoint and tarball, then wait for package metadata to become available.

For an installation smoke test, run `npm pack --pack-destination .deploy`, install
the resulting tarball into a temporary prefix, and execute that prefix's `rpi`
command with `--version`. This installation smoke test also runs before every
automated npm publication.

## Manual release and recovery tools

With the merge App configured, maintainers can prepare a Release PR for an
explicit version. Start from current `main` on an upstream `release-plz-*`
branch. Prepare the workspace version, lockfiles, changelog and README version
badges, sync the embedded docs, and validate the clean version commit. Open a
ready PR targeting `main`, then run **Actions → Merge automation PR** on `main`
with the PR number and its full head SHA. The same scoped Release PR validator
checks the changes against `main` before merging. The resulting main-branch CI
run gates publication.

The local publication entry point also remains available:

```bash
task publish                 # auto-increments the version (patch)
task publish RELEASE_BUMP=minor
task publish RELEASE_VERSION=1.2.0
task release RELEASE_VERSION=1.2.0   # identical, explicit-version spelling
```

`task publish` resolves the version with [`scripts/next-version.sh`](../../scripts/next-version.sh)
and then runs `scripts/release.sh`, which walks the pipeline in order,
**printing each step before it runs**. Review the plan first with:

```bash
task publish -- --dry-run
# or directly:
bash scripts/release.sh 1.2.0 --dry-run
```

### Which version does `task publish` pick?

`RELEASE_VERSION` wins when you pass it. Otherwise the version is derived from
the highest released `vX.Y.Z` git tag, incremented per `RELEASE_BUMP`
(`patch` by default, or `minor`).

One exception: if the workspace version in `Cargo.toml` is **already ahead** of
every tag, it is reused verbatim. That state means a bump was prepared but has
not shipped, so incrementing again would skip a version. This is also how you
resume an interrupted release:

```bash
# 1.1.2 was bumped/tagged but the push failed — keep 1.1.2, do not go to 1.1.3
task publish RELEASE_BUMP=none -- --from push --yes
# equivalently
task publish RELEASE_VERSION=1.1.2 -- --from push --yes
```

Anything after `--` is forwarded to `scripts/release.sh`, so the phase flags
below are available through `task publish` too.

## The pipeline

| Phase | Does |
| --- | --- |
| `preflight` | clean tree, tag unused, version differs |
| `bump` | `Cargo.toml` workspace version + internal pins → `cargo update --workspace` |
| `changelog` | cuts `## [Unreleased]` into `## [X.Y.Z] - <date>` |
| `docs` | re-syncs `crates/rpi-cli/embedded-docs` (CI enforces it) |
| `validate` | `task release:validate` (version consistency across the core crates) |
| `commit` | `chore(release): X.Y.Z` |
| `tag` | `git tag vX.Y.Z` |
| `push` | pushes the branch + tag → `release-binaries.yml` builds the assets |
| `wait` | polls the GitHub release until every archive + `.sha256` exists |
| `channels` | rewrites Homebrew / Scoop / winget / site data (`scripts/refresh-channels.sh`) |
| `commit-channels` | `chore(release): refresh the install channels and the site for X.Y.Z` |
| `taps` | pushes the formula/manifest into `homebrew-tap` + `scoop-bucket` |
| `winget` | opens the `microsoft/winget-pkgs` PR (`scripts/winget-submit.sh`) |
| `crates` | `task publish:crates RELEASE_VERSION=X.Y.Z` (core crates, dependency order) |
| `site` | `task rpi-deploy` |

## Flags

| Flag | Effect |
| --- | --- |
| `--dry-run` | print the plan, execute nothing |
| `--yes` | do not stop at the confirmation checkpoints (`crates`, `site`) |
| `--only a,b` | run just these phases |
| `--from P` | start at phase `P` |
| `--skip a,b` | skip these phases |
| `--date YYYY-MM-DD` | changelog/`ReleaseDate` date (default: today, UTC) |

Resume from the failed phase without repeating the version bump or creating an
existing tag again:

```bash
# CI needed longer than the poll window:
task publish RELEASE_BUMP=none -- --from channels
# channels are live; only crates.io + site left:
task publish RELEASE_VERSION=1.1.2 -- --only crates,site
```

Crates.io only, no bump/tag/push — for republishing a version whose tree is
already prepared (it defaults to the `Cargo.toml` version):

```bash
task publish:crates
task publish:crates RELEASE_VERSION=1.1.2
```

## Credentials

| Phase | Needs |
| --- | --- |
| `push`, `taps` | git/`gh` write access to `pi-rust`, `homebrew-tap`, `scoop-bucket` |
| `wait`, `channels` | `gh` authenticated (reads release assets) |
| `winget` | `gh` authenticated (forks `winget-pkgs`, opens the PR) |
| `crates` | `cargo login` (a publish-scoped token) |
| `site` | SSH to the rpi web host |

## Optional RustFS/CDN mirror

`release-binaries.yml` always publishes and validates GitHub Release assets
first. If the optional RustFS secrets are configured, a final best-effort
step mirrors the exact `rpi-release.json`, archives, and checksum sidecars to
an S3-compatible endpoint:

```text
RPI_RUSTFS_ENDPOINT
RPI_RUSTFS_BUCKET
RPI_RUSTFS_ACCESS_KEY
RPI_RUSTFS_SECRET_KEY
RPI_CDN_BASE_URL=https://assets.bigfisharc.cn
```

Objects are versioned under `rpi/releases/<tag>/`. GitHub remains the
canonical manifest and trust source; a mirror failure is reported in the
workflow summary without invalidating the GitHub Release. Configure public
read-only object access, disable listing/write/delete, and use short caching
for the JSON manifest and immutable caching for archives/checksums.

To repair a missing mirror, run **Release binaries** on `main` with the published
stable `tag` and `mirror_only=true`. The direct daily schedule (05:37 UTC) also
checks the latest stable release. Both paths skip builds, GitHub Release writes,
npm and installer publication. Scheduled CI calls with a tag still build normally.

The job verifies all 13 GitHub assets before contacting RustFS. It uses a temporary
AWS CLI classic S3 configuration with two concurrent files and one request per
file. Each upload has a timeout (240 seconds for archives, 45 seconds for small
files). Transient failures get up to three attempts with backoff. Each attempt
checks the object's size and SHA-256 metadata before writing. The manifest is
uploaded last, only after every archive and checksum has succeeded. Logs include
per-file timings and throughput. The transfer step has a 45-minute deadline.

## What no command can finish

- **winget**: `scripts/winget-submit.sh` only *opens* the PR. A winget-team
  moderator merges it, which is why `packaging/README.md` marks the channel
  `submitted` until then.
- **CLA**: if the policy bot asks, comment `@microsoft-github-policy-service
  agree` at **column 0** with nothing else on the line (a leading space silently
  fails the match).

## The channel sources of truth

`packaging/{homebrew,scoop,winget}` are the originals; the tap/bucket repos are
copies. `scripts/refresh-channels.sh` rewrites them from the **real** release
`.sha256` sidecars — never a template — so a manifest always points at a real
asset carrying its real checksum.
