# Pull request submission and review

[简体中文](README.zh-CN.md) · [Project charter](../../../AGENTS.en.md) · [PR template](../../../.github/PULL_REQUEST_TEMPLATE.md) · [Regression guide](../testing.md)

**QA-05 applies to every PR written by a person or an agent.** Authors complete the first three steps before requesting review and record evidence in the PR body or a linked task record. Maintainers use step four to decide whether to merge. Keep early discussions and incomplete author checks in Draft and identify the gaps and next steps. Once author checks pass, mark the PR ready for hosted CI. Repository-generated release and maintenance PRs follow their respective workflows.

## 1. Author self-review

- State the problem, expected behavior, acceptance criteria and impact. Link an existing issue under the [contribution guide](../../../CONTRIBUTING.md). Keep each PR independently verifiable and focused on one problem. Test each split separately and list dependencies and merge order. Keep dependent changes in Draft until they build and pass tests against the target branch on their own.
- Refresh the target branch and resolve conflicts. Read the final diff file by file in a clean checkout, including additions, deletions, tests, lockfiles and generated files. These examples assume the target is `origin/main`. Use the upstream remote when working from a fork.

```bash
git fetch origin main
git status --short
git rev-parse origin/main HEAD
git diff --check origin/main...HEAD
git diff --stat origin/main...HEAD
git diff origin/main...HEAD
```

- Trace callers into the implementation and check failure paths. Review input validation, error propagation, permissions, session isolation, concurrency, cancellation, cleanup, compatibility and recovery. Remove unrelated edits, debug output and sensitive data. Update both language editions of the docs.
- Record at least one concrete risk, how you checked it and the outcome. Describe fixes and retest results for findings. If you found no issues, identify paths reviewed and residual risks. Independent review is still required wherever repository policy calls for it.

> Example self-review for a cache change
>
> I checked file replacement during a read and reproduced a stale second lookup. After the fix I replaced the file atomically during parsing, confirmed the next lookup returned the new configuration and added a regression test.

## 2. Full test suite

Run every baseline check from the repository root on the same candidate commit. Check each exit status. See the [contribution guide](../../../CONTRIBUTING.md) for PowerShell environment variables.

```bash
cargo fmt --all -- --check
RUSTFLAGS="-D warnings" cargo check --workspace --all-targets --locked
RUSTFLAGS="-D warnings" RUSTDOCFLAGS="-D warnings" cargo test --workspace --locked
```

A single crate, filtered tests, `--no-run`, preflight or results from a different branch cannot substitute for the full suite. Record the commit SHA, platform, toolchain, actual commands, pass and failure counts, ignored or unrun tests and their impact. Provide reproduction steps for failures and rerun after fixes. Never hide failures, remove coverage or relax assertions or thresholds to pass.

## 3. Risk-specific verification

Cover success, failure and boundary cases offline for new behavior. For fixes, show the reproduction on the old version and the regression result on the new one. Exercise a representative operation through the actual entry point or caller and report inputs, expectations and observed results. Use synthetic, redacted data. Keep real credentials, user histories and raw diagnostics out of Git.

| Affected area | Additional evidence |
| --- | --- |
| Public APIs, protocols, plugin SDK or ABI | Compile a real caller and verify existing usage and negotiation across versions. Check offsets, optional capabilities, loading, reload and revocation. Identify breaking changes explicitly. |
| Configuration, caching, concurrency or persistence | Verify replacement and invalidation, concurrency or cancellation, failed writes and state after reopening. Check session isolation. |
| Permissions, files or networking | Test authorized access, denial of unauthorized access and denial when security mechanisms fail. |
| Performance | Compare baseline and candidate on the same system, dataset and workload. Supply reproduction commands, before and after measurements and regressions. Verify equivalent behavior. |
| Build, dependencies, features or platforms | Check manifests and lockfiles. Exercise relevant minimum Rust, no-default-feature and platform configurations. Identify platforms delegated to CI. |
| Docs, templates or CI | Check both languages, links, examples and the actual workflow. For CI changes, test triggers, skips, failures and permission boundaries and verify required checks still apply. |

## 4. Pre-merge review

- Reviewers compare the evidence with the acceptance criteria, relevant charter IDs and final diff. Request changes for missing required verification, reproducible regressions, unresolved blockers or unagreed breaking changes. Include reproduction steps and acceptance criteria.
- After author changes or conflict resolution, review the diff again, rerun the baseline and relevant focused checks and update the evidence. For a pure base sync, verify the patch is unchanged and check CI on the latest merge result. Test overlapping changes together in the planned merge order.
- Before merging, verify the current head is up to date, required checks passed and review findings are resolved. Distinguish failures, pending, cancelled and unrun checks. Record run links and retry outcomes for infrastructure failures. Never bypass protection. Confirm the actual merge after enabling auto-merge.
