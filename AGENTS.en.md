# pi-rust development guidelines

[简体中文](AGENTS.md)

These guidelines apply to pi-rust. Before working across repositories, read the target repository's `AGENTS.md`. `rpi-extension` is a separate repository. Paths are relative to the root of the repository they refer to.

## Project charter

Check only the rules that apply to the change. **MUST** is mandatory. **MUST NOT** is prohibited. **SHOULD** is the preferred approach. Explain deviations.

- **SIM-01 · SHOULD** Follow KISS, DRY and YAGNI. Make the smallest change that meets the current need. Reuse existing logic and prefer the standard library and existing dependencies. Avoid unrelated refactoring and speculative extension points.

### Architecture and maintainability

- **ARC-01 · SHOULD** Evaluate long-term maintenance costs and extensibility. Identify which modules and interfaces a future extension would affect.
- **ARC-02 · MUST** Keep modules cohesive and loosely coupled. Define interfaces and responsibilities clearly. Separate core business logic from UI, storage, networking and other external services.

#### SOLID

The project team **MUST** follow all five principles.

- **SRP-01** Single responsibility. Organize modules and types by their reason to change. Separate responsibilities that change independently.
- **OCP-01** Open/closed. When existing extension points suffice, add implementations while preserving existing caller contracts.
- **LSP-01** Liskov substitution. Implementations of a trait must be interchangeable under its contract. Keep preconditions, guarantees and error semantics compatible.
- **ISP-01** Interface segregation. Shape interfaces around caller needs. Avoid requiring unrelated methods or capabilities.
- **DIP-01** Dependency inversion. Core logic and external implementations depend on stable interfaces. Preserve crate dependency direction. Keep the core independent of the CLI and concrete plugins.

### Secure design

- **SEC-01 · MUST** Design for safe defaults and least privilege. Define the purpose, permission scope and security boundary of new file, network, device or system access. Verify caller identity and authorization before sensitive operations.
- **SEC-02 · MUST** Validate all external input at trust boundaries, including project settings, model output, plugins and RPC messages. Check format, ranges and business constraints. Reject invalid input.
- **SEC-03 · MUST NOT** Do not add unrelated high-risk system capabilities or disable or bypass project trust, permission checks, confirmations or other safeguards to fix functional issues.
- **SEC-04 · MUST** Deny protected operations if safeguards fail or authorization cannot be established. Prevent unauthorized access, disclosure and data corruption.

### Data and privacy

- **DAT-01 · MUST** Prioritize privacy and process only the data needed for the task. Obtain user authorization before collecting or transmitting private data. Stay within the approved purpose and scope.
- **DAT-02 · MUST NOT** Never hardcode real passwords, keys or credentials or disclose sensitive data in logs, exceptions or test fixtures.
- **DAT-03 · MUST** Protect sensitive data at rest and in transit with established mechanisms such as system credential stores, restricted file permissions and transport encryption.
- **DAT-04 · MUST** Check the scope of deletions, overwrites and migrations. Apply safeguards appropriate to the risk, such as confirmation, backups, atomic writes or rollback. Verify the result.

### Dependencies and supply chain

- **DEP-01 · MUST** Before adding dependencies, verify provenance and maintenance. Assess necessity, security, license compatibility and minimum Rust version. Manage and lock dependencies using the stack's tools. Review manifests and lockfiles.
- **DEP-02 · SHOULD** Prefer trustworthy sources and consistently maintained dependencies.
- **DEP-03 · MUST NOT** Do not introduce scripts or binaries of unknown origin.

### Testing and quality

- **QA-01 · MUST** Keep all core logic testable. Cover new behavior with offline tests for normal, error and key boundary cases. Default tests must work without live model providers or network access.
- **QA-02 · MUST** Verify every feature through its actual usage path. Confirm the expected result before marking it complete.
- **QA-03 · MUST NOT** Do not hide defects by skipping tests, weakening assertions or lowering acceptance criteria. Reject changes with unresolved serious security problems.
- **QA-04 · MUST** Test permissions and security for sensitive features. Cover authorized success, unauthorized denial and safeguard failures.

### Documentation and governance

- **GOV-01 · MUST** Provide all project documents in Chinese and English, either together or as paired files such as `README.md` and `README.zh-CN.md`. Update both languages together and check that behavior, examples and limitations agree. Document new public APIs with doc comments.
- **GOV-03 · MUST** Record every charter revision below. Retain version, rationale, scope and affected rule IDs for each change.
- **GOV-04 · MUST** Keep requirements, designs, tasks and code consistent. Update records and documentation when requirements or implementations change. Compare actual behavior with requirements at acceptance.
- **GOV-05 · MUST** Record important technical decisions, rationale and impact in design documents or PRs. Identify affected modules, interfaces or user behavior.
- **GOV-06 · SHOULD** Match safeguards to the likelihood and impact of threats. Avoid overengineering while meeting mandatory security requirements.
- **GOV-07 · MUST** Make every rule clear, actionable, checkable and verifiable. For new or revised rules, check unique IDs, explicit obligation levels and whether code review, tests or practical use can establish compliance.

### Constitution Check

- **GOV-02 · MUST** List applicable IDs and measures in the design, carry those IDs into tasks and record verification methods, results and gaps at acceptance. Reject violations of mandatory rules.
- Use existing task records or the [PR template](.github/PULL_REQUEST_TEMPLATE.md). No separate table is needed. Follow the [contribution guide](CONTRIBUTING.md) for builds and tests.

### Charter history

| Version | Rationale | Scope |
| --- | --- | --- |
| 1.1.0 | Standardize bilingual documentation and add rules for technical decisions, risk assessment and charter revisions | Update GOV-01 and add GOV-03 through GOV-07 for project documentation, design review, task acceptance and charter maintenance |

## Terminal frontend

- **The built-in TUI is frozen.** Unless explicitly requested, leave `crates/rpi-cli/src/interactive_tui.rs` and `crates/rpi-cli/src/interactive_tui/` unchanged and do not port new features to `--native-tui`.
- Implement terminal interaction, editing, completion, themes, layout and rendering in `packages/rpi-tui/` in `rpi-extension`. This standalone frontend is distinct from the `crates/rpi-tui/` component library here.
- Extend general RPC or SDK interfaces in pi-rust when the frontend needs host support. The host manages execution, permissions and session records. The frontend handles input and presentation.
- Verify terminal changes in standalone `rpi-tui` and by starting `rpi` directly with the extension installed. Confirm the standalone frontend is running. Automatic fallback to the built-in TUI cannot establish acceptance.

## Models and plugins

- `packages/rpi-provider/` in `rpi-extension` maintains vendor-specific protocol adapters, model catalogs and sign-in flows. pi-rust retains generic protocols such as OpenAI and Anthropic along with host authentication, registration and invocation.
- When comparing functionality with upstream Pi, inspect the host, native plugin SDK and standalone extensions. Distinguish core capabilities, third-party plugin APIs and actual client support. Identify the branch or release containing the feature.

## Compatibility and verification

- Preserve field offsets and numeric IDs when extending the native ABI. Append optional interfaces at the end of structs. Check `struct_size` and optional function pointers for host support.
- Isolate plugin registrations and sessions. New permissions require explicit approval. Existing grants must not expand automatically. Test dynamic registration across reloads, revocation, same-name replacement and stale references.
- After changing a public interface, run affected tests and verify with an actual caller. Report tested platforms, uncovered paths and any CI still running.
