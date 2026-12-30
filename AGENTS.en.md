# pi-rust development guidelines

[中文](AGENTS.md)

These guidelines apply to the pi-rust repository. Before working across repositories, read the destination repository's `AGENTS.md`. Here `rpi-extension` refers to the separate repository. Paths are relative to the root of their respective repositories.

## PR rules index

Read and follow the [PR submission and review rules](docs/maintaining/pull-requests/README.md) before opening, updating, reviewing or merging a PR.

1. [Author self-review](docs/maintaining/pull-requests/README.md#1-author-self-review)
2. [Full test suite](docs/maintaining/pull-requests/README.md#2-full-test-suite)
3. [Risk-specific verification](docs/maintaining/pull-requests/README.md#3-risk-specific-verification)
4. [Pre-merge review](docs/maintaining/pull-requests/README.md#4-pre-merge-review)

## Project charter

Check only the provisions relevant to the change. **MUST** indicates a requirement, **MUST NOT** a prohibition and **SHOULD** a recommendation. Explain deviations from recommendations.

- **SIM-01 · SHOULD** Follow KISS, DRY and YAGNI. Solve the current problem with the smallest change. Reuse existing logic and prefer the standard library and existing dependencies. Avoid unrelated refactoring and speculative extension points.

### Architecture and maintainability

- **ARC-01 · SHOULD** Assess long-term maintenance cost and extensibility. Identify the modules and interfaces that future extensions would affect.
- **ARC-02 · MUST** Keep modules cohesive and loosely coupled. Define their interfaces and responsibilities. Separate core logic from UI, storage, networking and other external capabilities.

#### SOLID

The team **MUST** follow all five principles.

- **SRP-01** Single responsibility. Organize modules and types by reason to change. Separate responsibilities that change independently.
- **OCP-01** Open/closed. When an existing extension point suffices, extend behavior with a new implementation and keep the calling contract stable.
- **LSP-01** Liskov substitution. Implementations of a trait must be interchangeable under its contract, with compatible preconditions, guarantees and error semantics.
- **ISP-01** Interface segregation. Design interfaces around caller needs. Avoid requiring dependencies on unused methods or capabilities.
- **DIP-01** Dependency inversion. Core logic and external implementations depend on stable interfaces. Preserve the existing crate dependency direction and keep the core independent of the CLI and specific plugins.

### Security by design

- **SEC-01 · MUST** Design for secure defaults and least privilege. Define purpose, permissions and trust boundaries for new file, network, device or system access. Verify the caller's identity and authorization before sensitive operations.
- **SEC-02 · MUST** Validate all external inputs at trust boundaries, including project configuration, model output, plugins and RPC messages. Check format, range and domain constraints for the intended use and reject invalid inputs.
- **SEC-03 · MUST NOT** Introduce unrelated high-risk system capabilities or disable or bypass project trust, permission checks, confirmations or other safeguards to resolve functional problems.
- **SEC-04 · MUST** Deny protected operations when safeguards fail or authorization cannot be established. Prevent unauthorized access, data exposure and corruption.

### Data and privacy

- **DAT-01 · MUST** Prioritize privacy and process only the minimum data needed for the task. Obtain user authorization before collecting or transmitting private data and respect the authorized purpose and scope.
- **DAT-02 · MUST NOT** Hardcode real passwords, keys or credentials, or expose sensitive data in logs, errors or test fixtures.
- **DAT-03 · MUST** Protect sensitive data at rest and in transit with established mechanisms such as system credential stores, restrictive file permissions and encrypted transport.
- **DAT-04 · MUST** Check the impact before deleting, overwriting or migrating data. Use confirmation, backups, atomic writes or rollback as appropriate to the risk and verify the result.

### Dependencies and supply chain

- **DEP-01 · MUST** Before adding dependencies, verify provenance and maintenance status. Assess necessity, security, license compatibility and minimum Rust version. Manage dependencies and pin versions according to the stack. Review manifest and lockfile changes.
- **DEP-02 · SHOULD** Prefer trusted sources and dependencies with a sustained maintenance record.
- **DEP-03 · MUST NOT** Introduce scripts or binaries of unknown origin.

### Testing and quality

- **QA-01 · MUST** Keep all core logic testable. Cover new behavior with offline tests for success, errors and important boundaries. Default tests run independently of real model services and networks.
- **QA-02 · MUST** Verify each feature through its actual usage path and confirm the expected result before marking it complete.
- **QA-03 · MUST NOT** Hide defects by skipping tests, weakening assertions or lowering acceptance criteria. Do not accept changes with unresolved severe security issues.
- **QA-04 · MUST** Test permissions and security for sensitive functionality, covering authorized access, rejection of unauthorized access and failure of security mechanisms.
- **QA-05 · MUST** Before requesting review, authors must review the final diff, check formatting and all workspace targets, run the full workspace tests and verify applicable usage paths. Record the tested commit, results and coverage gaps in the PR. Keep PRs with incomplete author verification in Draft and do not merge them.

### Documentation and governance

- **GOV-01 · MUST** Provide all project documentation in Chinese and English, together or in paired files such as `README.md` and `README.zh-CN.md`. Update both languages together and check that behavior, examples and limitations agree. Document new public APIs with doc comments.
- **GOV-03 · MUST** Update the revision history below when amending the charter. Keep each version, reason and scope, and list affected principle IDs.
- **GOV-04 · MUST** Keep requirements, design, tasks and code consistent. Update records and documentation as requirements or implementations change. Verify actual behavior against requirements during acceptance.
- **GOV-05 · MUST** Record significant technical decisions, rationale and scope in a design document or PR. Identify affected modules, interfaces or user behavior.
- **GOV-06 · SHOULD** Match safeguards to the likelihood and impact of the risk. Avoid overengineering while meeting mandatory requirements.
- **GOV-07 · MUST** Make every principle clear, actionable, checkable and verifiable. When adding or revising principles, check ID uniqueness, the obligation level and whether compliance can be determined through review, testing or actual use.

### Constitution Check

- **GOV-02 · MUST** List relevant principle IDs and how the design satisfies them. Carry the IDs into task breakdowns. Record verification methods, results and coverage gaps at acceptance. Violations of mandatory rules block acceptance.
- Use the existing task record or [PR template](.github/PULL_REQUEST_TEMPLATE.md). No additional table is required. Follow the [contribution guide](CONTRIBUTING.md) for builds and tests.

### Charter revision history

| Version | Reason | Scope |
| --- | --- | --- |
| 1.1.0 | Unify bilingual documentation requirements and add technical decision, risk assessment and charter revision rules | Revised GOV-01 and added GOV-03 through GOV-07 for project documentation, design reviews, task acceptance and charter maintenance |
| 1.1.1 | Add the English charter and repository guidelines | Apply GOV-01 and GOV-03 to both language editions and their revision history. No change to principle IDs or obligations. |
| 1.2.0 | Require self-review and full verification before requesting review | Add QA-05 and apply QA-01 through QA-04 and GOV-02 to submission, review and merge |

## Terminal frontend

- **The built-in TUI is frozen.** Unless explicitly requested, do not change `crates/rpi-cli/src/interactive_tui.rs` or `crates/rpi-cli/src/interactive_tui/` or port new features to `--native-tui`.
- Terminal interaction, the editor, command completion, themes, layout and rendering live in `packages/rpi-tui/` in `rpi-extension`. This standalone frontend is distinct from the `crates/rpi-tui/` component library here.
- Extend generic RPC or SDK support in pi-rust when the frontend needs host capabilities. The host manages execution, permissions and session records. The frontend handles input and presentation.
- Verify terminal changes through standalone `rpi-tui` and plain `rpi` with the extension installed. Confirm the standalone frontend actually ran. Automatic fallback to the built-in TUI does not count as acceptance.

## Models and plugins

- `packages/rpi-provider/` in `rpi-extension` maintains provider-specific adapters, model catalogs and login flows. pi-rust retains general protocols such as OpenAI and Anthropic and host authentication, registration and invocation.
- When comparing extension capabilities with upstream Pi, inspect the host, native plugin SDK and standalone extensions. Distinguish existing core capabilities, APIs available to third-party plugins and actual client support. Identify the relevant branch or release.

## Compatibility and verification

- Preserve existing field offsets and numeric identifiers when extending the native ABI. Append optional interfaces to the end of the structure. Check host support with `struct_size` and optional function pointers.
- Isolate plugin registrations and sessions. Require explicit authorization for new permissions. Existing grants must never expand automatically. For dynamic registrations, cover reloads, revocation, same-name replacements and stale references.
- After changing public interfaces, run affected tests and verify with actual callers. Report platforms verified, paths not covered and CI still running.
