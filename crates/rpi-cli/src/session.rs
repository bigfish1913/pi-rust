//! Harness construction + session-storage wiring. Mirrors the Rust-side
//! equivalent of the TS `packages/coding-agent/src/core/sdk.ts`
//! (`createAgentSession`) — build the env, tools, durable session storage, and
//! `AgentHarnessOptions`, then `AgentHarness::create`.
//!
//! v1 scope cuts vs the TS SDK (tracked in `docs/m6-cli-open-questions.md`):
//! - **Skill / prompt-template / context-file discovery IS wired**
//!   (`--no-skills`/`-ns`, `--no-prompt-templates`/`-np`, `--no-context-files`/
//!   `-nc` each suppress one channel; project `.rpi/<sub>` + legacy
//!   `.rpi/<sub>` + global
//!   `agent_dir()<sub>` discovery with project-wins dedupe via
//!   [`crate::resource_dirs`]; SYSTEM.md/APPEND_SYSTEM.md project-wins
//!   precedence). **Extension `resources_discover` (B5b) feeds the SAME loaders:
//!   a plugin's discovered skill/prompt paths merge with the static dirs and
//!   re-run through `load_skills`/`load_prompt_templates` (individual `.md` files
//!   load too — `load_skills` accepts both dirs and files). Package themes are
//!   parsed by the TUI when selected via settings or `--theme`.**
//!   Project resources load by default without a prompt. `--no-approve` or a
//!   stored negative `trust.json` decision disables them explicitly.
//! - **No `ModelRuntime`/multi-provider registry.** The resolver supports the
//!   built-in Anthropic/OpenAI-compatible providers and `models.json`, but
//!   runtime catalog mutation remains outside this layer.
//! - **Built-in tools**: `read`, `bash`, `edit`, `write`, and the read-only
//!   `docs` lookup tool. Windows also registers `powershell`.
//! - **Session restore (`-c`/`-r`/`--session`)** opens the selected JSONL
//!   journal. These launches enable `allow_existing_session` and replay its
//!   active branch before appending new messages. See [`SessionSelection`].

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use rpi_ai::Provider;
use rpi_harness::agent_harness::AgentHarness;
use rpi_harness::context_files::{format_project_context, load_project_context_files};
use rpi_harness::session::Session;
use rpi_harness::session::jsonl::{JsonlSessionMetadata, PreparedJsonlRestore};
use rpi_harness::session::memory::{InMemorySessionStorage, SystemClock};
use rpi_harness::session::session::DefaultIdGenerator;
use rpi_harness::session::types::{ForkOptions, SessionMetadata};
use rpi_harness::system_prompt::compose_system_prompt;
use rpi_harness::types::{
    AgentHarnessOptions, AgentHarnessResources, AgentHarnessStreamOptions, DrivingMode,
    HarnessTool, HarnessToolExecution, ToolReplay,
};
#[cfg(windows)]
use rpi_tools::create_powershell_tool;
use rpi_tools::{
    ExecutionToolContext, MutationQueueRegistry, OsExecutionEnv, create_bash_tool,
    create_edit_tool, create_read_tool, create_write_tool,
};

use crate::args::Args;
use crate::docs_tool::create_docs_tool;
use crate::provider::ResolvedModel;
use crate::resource_dirs::{
    load_prompt_templates_with_precedence, load_skills_with_precedence, project_extension_dirs,
    project_prompt_template_dirs, project_skill_dirs,
};
use crate::startup_diagnostics::{Phase, StartupSpan};
use rpi_extensions::{
    ExtensionEmitter, ExtensionSession, PluginDiagnostics, PluginToolAdapter, TeeEmitter,
    ToolPromptMetadata, emit_resources_discover,
};

// Preserve the existing public modes::rpc signature. This CLI-only attachment
// table holds no session/router alive and keys by storage allocation identity,
// NOT by a durable ID (two independent restored hosts must never share routing).
// The session/tools/ReloadContext own the actual router. RPC owns its client.
// Reload MUST reuse ReloadContext::file_io, including a disconnected selected
// client backend; rebuilding a default router would silently restore host file
// authority. Missing attachments reject configuration (never infer a router or
// install host-backed replacements). This compatibility bridge can be replaced
// by an explicit neutral harness attachment when its public API is revised.
type FileIOAttachment = (
    std::sync::Weak<dyn rpi_harness::session::types::SessionStorage>,
    std::sync::Weak<rpi_tools::file_io::FileIORouter>,
);
fn file_io_attachments() -> &'static Mutex<Vec<FileIOAttachment>> {
    static ATTACHMENTS: std::sync::OnceLock<Mutex<Vec<FileIOAttachment>>> =
        std::sync::OnceLock::new();
    ATTACHMENTS.get_or_init(|| Mutex::new(Vec::new()))
}
pub(crate) fn register_file_io_router(
    harness: &AgentHarness,
    router: &Arc<rpi_tools::file_io::FileIORouter>,
) {
    let storage = harness.session().storage();
    let mut attachments = file_io_attachments()
        .lock()
        .expect("file I/O attachments poisoned");
    attachments.retain(|(s, r)| {
        s.strong_count() > 0
            && r.strong_count() > 0
            && !s
                .upgrade()
                .is_some_and(|known| Arc::ptr_eq(&known, &storage))
    });
    attachments.push((Arc::downgrade(&storage), Arc::downgrade(router)));
}
pub(crate) fn file_io_router(
    harness: &AgentHarness,
) -> Option<Arc<rpi_tools::file_io::FileIORouter>> {
    let storage = harness.session().storage();
    let mut attachments = file_io_attachments()
        .lock()
        .expect("file I/O attachments poisoned");
    attachments.retain(|(s, r)| s.strong_count() > 0 && r.strong_count() > 0);
    attachments.iter().find_map(|(s, r)| {
        s.upgrade()
            .filter(|known| Arc::ptr_eq(known, &storage))
            .and_then(|_| r.upgrade())
    })
}

/// The coding tools registered by the CLI by default.
pub const BUILTIN_TOOL_NAMES: &[&str] = &["read", "bash", "edit", "write", "docs"];

/// The default coding system prompt for the CLI's built-in tools.
///
/// This retains the two-argument API for library callers. Session startup and
/// reload use [`default_system_prompt_with_tool_prompts`] with the actual active
/// tools and their winning extension metadata.
pub fn default_system_prompt(cwd: &str, prior_reasoning_replayed: bool) -> String {
    let tools = BUILTIN_TOOL_NAMES
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    default_system_prompt_with_tools(cwd, prior_reasoning_replayed, &tools)
}

/// A coding system prompt for the selected tools. A condensed port of the TS
/// `packages/coding-agent/src/core/system-prompt.ts` base prompt.
///
/// `tools` is the active tool set after `--tools`/`--exclude-tools` and
/// extension merging. Like pi, the text list includes only tools with an
/// explicit prompt snippet; other active tools remain available through their
/// provider-facing schemas. Tool-specific guidelines still follow the full
/// active set, so restricted runs get no guidance for unavailable tools.
pub fn default_system_prompt_with_tools(
    cwd: &str,
    prior_reasoning_replayed: bool,
    tools: &[String],
) -> String {
    default_system_prompt_with_tool_prompts(cwd, prior_reasoning_replayed, tools, &BTreeMap::new())
}

/// Render pi-style explicit prompt contributions for the active tool set.
/// Entries override built-in metadata, including an empty entry for an
/// extension that replaces a built-in without contributing a prompt snippet.
/// Inactive metadata is ignored. Schemas and callable tools are not modified.
pub fn default_system_prompt_with_tool_prompts(
    cwd: &str,
    prior_reasoning_replayed: bool,
    tools: &[String],
    overrides: &BTreeMap<String, ToolPromptMetadata>,
) -> String {
    let metadata: BTreeMap<_, _> = tools
        .iter()
        .map(|name| {
            let prompt = overrides
                .get(name)
                .cloned()
                .unwrap_or_else(|| ToolPromptMetadata {
                    prompt_snippet: builtin_tool_snippet(name).map(str::to_owned),
                    prompt_guidelines: Vec::new(),
                })
                .normalized();
            (name.as_str(), prompt)
        })
        .collect();
    // The working-state rule must match what actually comes back on the next
    // request. With `compat.requiresThinkingAsText` (or the native thinking
    // channels of anthropic/responses) the model *does* see its own reasoning
    // again, and claiming otherwise makes it re-derive and restate the plan
    // every turn — the re-plan symptom in `docs/llm-repetition-forensics.md`.
    let working_state_rule = if prior_reasoning_replayed {
        "- Your reasoning is carried back to you on the next turn: do not re-derive it or restate
  the plan. Continue from the last unfinished step, and when a step lands, say which one.
  Re-stating the same plan without acting on it is a bug, not progress."
    } else {
        "- Your reasoning is not carried into your next turn; only your visible replies and tool
  output come back. Before each batch of tool calls, write one short line naming the step you
  are on and what remains, and say which step is done when it lands.
  Re-stating the same plan without acting on it is a bug, not progress."
    };

    // The text list is a selective summary, not the tool registry. In
    // particular, do not repeat extension tool names without a prompt snippet.
    let tool_lines = tools
        .iter()
        .filter_map(|name| {
            metadata
                .get(name.as_str())?
                .prompt_snippet
                .as_ref()
                .map(|snippet| format!("- {name:<5} — {snippet}"))
        })
        .collect::<Vec<_>>()
        .join("\n");
    let tool_lines = if tool_lines.is_empty() {
        "(none)".to_string()
    } else {
        tool_lines
    };

    // Tool-specific rules (Bash on Windows, docs before guessing) live in the
    // tool's own line or description, not here a second time.
    let guidelines = [
        "- Reply in the same language as the user's latest message (the conversation's language when
  that message is too short to tell), unless the user asks for another.",
        "- Be concise in your responses",
        "- Show file paths clearly when working with files",
        "- Prefer the smallest change that solves the problem",
        working_state_rule,
        "- Read only what you need. If a file or search result was already shown earlier in this
  conversation, use it instead of fetching it again.",
    ];
    // Tools contribute rules even without snippets. Like pi, trim and dedupe
    // across the full active set and the core rules, preserving first occurrence.
    let mut seen = HashSet::new();
    let tool_rules = tools
        .iter()
        .flat_map(|name| &metadata[name.as_str()].prompt_guidelines)
        .map(String::as_str);
    let core_rules = guidelines
        .iter()
        .map(|rule| rule.strip_prefix("- ").unwrap_or(rule));
    let guidelines = tool_rules
        .chain(core_rules)
        .map(str::trim)
        .filter(|rule| !rule.is_empty() && seen.insert(*rule))
        .map(|rule| format!("- {rule}"))
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        "You are an expert coding assistant operating inside rpi, a coding agent harness. \
You help users by reading files, executing commands, editing code, and writing new files.

Available tools:
{tool_lines}

In addition to the tools above, you may have access to other custom tools depending on the project.

Guidelines:
{guidelines}

Current working directory: {cwd}"
    )
}

/// Take metadata from the same winning extension definitions used for tool
/// merging, including empty metadata for overrides. Called on startup/reload.
fn extension_tool_prompt_metadata(
    session: &ExtensionSession,
) -> BTreeMap<String, ToolPromptMetadata> {
    session
        .snapshot()
        .map(|snapshot| {
            snapshot
                .tools()
                .iter()
                .map(|tool| (tool.tool.name.clone(), tool.prompt.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// One-line prompt descriptions of the tools rpi itself registers.
fn builtin_tool_snippet(name: &str) -> Option<&'static str> {
    Some(match name {
        "read" => "Read file contents",
        "bash" => "Execute Bash commands (Bash/POSIX syntax, also on Windows)",
        "edit" => "Find/replace edits to existing files",
        "write" => "Create or overwrite files",
        "docs" => {
            "Look up rpi commands, extensions, Pi package compatibility and .rpi configuration instead of guessing"
        }
        "powershell" => "Execute PowerShell commands on Windows",
        _ => return None,
    })
}

/// How a launch selects its session. A restored session renders its transcript
/// into the TUI on startup and continues appending to the selected JSONL file.
#[derive(Debug, Clone)]
pub enum SessionSelection {
    /// `--no-session`: ephemeral, in-memory, nothing persisted.
    Ephemeral,
    /// Fresh durable JSONL session under `--session-dir` (or the default dir).
    New { dir: PathBuf, name: Option<String> },
    /// `-c`: restore the most recent resumable session in the configured dir.
    Latest { dir: PathBuf },
    /// `--session <id|path>`: restore a session by path or unambiguous selector.
    ById { id: String, dir: PathBuf },
    /// `--session-id <id>`: use the EXACT session id, creating it if missing.
    ByExactId { id: String, dir: PathBuf },
    /// `--fork <path|id>`: fork the given session into a new one and start in
    /// the fork. `entry_id` optionally cuts the new branch at a message;
    /// `position` says whether that message stays (`at`) or is dropped
    /// (`before`). `None` keeps the harness default for an explicit entry
    /// (`before`).
    Fork {
        source: String,
        dir: PathBuf,
        entry_id: Option<String>,
        position: Option<rpi_harness::session::types::ForkPosition>,
    },
}

/// Decide the session selection from parsed args + the resolved cwd.
pub fn select_session(args: &Args, cwd: &Path) -> SessionSelection {
    select_session_for(&crate::config::AgentHome::process(), args, cwd)
}

/// [`select_session`] for one agent home (library-embedded harnesses).
pub fn select_session_for(
    home: &crate::config::AgentHome,
    args: &Args,
    cwd: &Path,
) -> SessionSelection {
    select_session_in_dir(args, configured_session_dir_for(home, args, cwd))
}

/// Resolve the root once at startup; runtime actions retain this selection.
pub(crate) fn configured_session_dir(args: &Args, cwd: &Path) -> PathBuf {
    configured_session_dir_for(&crate::config::AgentHome::process(), args, cwd)
}

pub(crate) fn configured_session_dir_for(
    home: &crate::config::AgentHome,
    args: &Args,
    cwd: &Path,
) -> PathBuf {
    let dir = args
        .session_dir
        .clone()
        .or_else(|| {
            home.settings()
                .ok()
                .and_then(|settings| settings.session_dir)
        })
        // An explicitly provided home owns its transcripts; the process-wide
        // env override only applies when the home is the process home (CLI).
        // Otherwise a library host that passes home B while the environment
        // still names A would silently write B's sessions into A.
        .or_else(|| {
            home.is_explicit()
                .then(|| home.root().ok().map(|root| root.join("sessions")))
                .flatten()
        })
        .or_else(|| std::env::var_os("RPI_CODING_AGENT_SESSION_DIR").map(PathBuf::from))
        .unwrap_or_else(|| default_session_dir(cwd));
    // Relative roots belong to the launch project, even if an extension later
    // changes the process working directory.
    if dir.is_relative() && !dir.has_root() {
        cwd.join(dir)
    } else {
        dir
    }
}

pub(crate) fn select_session_in_dir(args: &Args, dir: PathBuf) -> SessionSelection {
    if args.no_session {
        return SessionSelection::Ephemeral;
    }
    // `--session-dir` wins; then the saved `sessionDir` (upstream's key, same
    // format as the flag); then the built-in default. Keep this directory on
    // restore selections too, not only on fresh sessions.
    if args.continue_session || args.resume {
        return SessionSelection::Latest { dir };
    }
    if let Some(s) = &args.fork {
        return SessionSelection::Fork {
            source: s.clone(),
            dir,
            entry_id: args.fork_entry.clone(),
            position: args.fork_position,
        };
    }
    if let Some(s) = &args.session_id {
        return SessionSelection::ByExactId { id: s.clone(), dir };
    }
    if let Some(s) = &args.session {
        return SessionSelection::ById { id: s.clone(), dir };
    }
    SessionSelection::New {
        dir,
        name: args.name.clone(),
    }
}

/// The default session directory is `<cwd>/.rpi/sessions`, unless
/// `RPI_CODING_AGENT_SESSION_DIR` is set (in which case its value is used).
pub fn default_session_dir(cwd: &Path) -> PathBuf {
    std::env::var("RPI_CODING_AGENT_SESSION_DIR")
        .ok()
        .map(PathBuf::from)
        .unwrap_or_else(|| cwd.join(".rpi").join("sessions"))
}

#[cfg(unix)]
type HostPluginImages = Arc<rpi_extensions::SharedPluginImages>;
#[cfg(not(unix))]
type HostPluginImages = ();

/// Extensions are loaded exactly once before model resolution. Their action
/// host remains unbound until the harness and authenticated catalog exist.
pub struct PreparedExtensions {
    plugin_cleanup: Arc<crate::host::cli_cleanup::PluginCleanupLedger>,
    host_plugin_images: Option<HostPluginImages>,
    resource_leases: Arc<Vec<crate::resource_management::Lease>>,
    resource_selection: Option<crate::resource_selection::ResolvedSelection>,
    session_selection: SessionSelection,
    transition_session: Option<Session>,
    pub extension_session: ExtensionSession,
    session_dir: PathBuf,
    runtime: tokio::runtime::Handle,
    tool_context: rpi_extensions::ToolCallContext,
    action_host: Arc<crate::extensions_actions::HarnessActionHost>,
    harness_cell: Arc<std::sync::OnceLock<rpi_harness::agent_harness::WeakAgentHarness>>,
    reload_mailbox: rpi_extensions::ReloadMailbox,
    ui_dialog_mailbox: rpi_extensions::UiDialogMailbox,
    ext_status_mailbox: rpi_extensions::ExtensionStatusMailbox,
    editor_text_mailbox: rpi_extensions::EditorTextMailbox,
    action_bridge: Arc<rpi_extensions::ActionBridge>,
    resolved_session: Option<JsonlSessionMetadata>,
    prepared_restore: Option<PreparedJsonlRestore>,
}

/// Validate native durable resource ownership BEFORE loading any executable code.
/// The synchronous public prepare_extensions API is retained: a scoped reader
/// thread uses its own runtime so this also works inside current-thread Tokio.
/// It does no registration, provider callbacks, session creation, or lock claiming.
pub(crate) fn preflight_extension_startup(
    args: &Args,
    cwd: &Path,
    trusted: bool,
    restored: Option<&RestoredSessionCwd>,
) -> Result<(), BuildError> {
    preflight_extension_startup_with_restore(
        &crate::config::AgentHome::process(),
        args,
        cwd,
        trusted,
        false,
        restored,
    )?;
    Ok(())
}

struct SessionPreflight {
    selection: SessionSelection,
    resolved_session: Option<JsonlSessionMetadata>,
    prepared_restore: Option<PreparedJsonlRestore>,
}

// A previous frontend can finish writing between replay and acquisition.
// Retry only a stale replay, before registering any extensions, and keep the
// same Session and workspace through the next preflight.
async fn prepare_host_restore(
    repo: &rpi_harness::session::jsonl::JsonlSessionRepo,
    meta: &rpi_harness::session::jsonl::JsonlSessionMetadata,
    mut validate: impl FnMut(&rpi_harness::session::SessionValues) -> Result<(), String>,
) -> Result<rpi_harness::session::jsonl::PreparedJsonlRestore, BuildError> {
    for _ in 0..2 {
        let replay = StartupSpan::start(Phase::PreparedReplay);
        let prepared = repo
            .prepare_restore_by_jsonl_metadata(meta)
            .await
            .map_err(|e| BuildError::SessionOpen(e.to_string()))?;
        replay.finish();
        let read_facts = StartupSpan::start(Phase::PreparedFacts);
        let facts = prepared
            .facts()
            .await
            .map_err(|e| BuildError::SessionOpen(e.to_string()))?;
        read_facts.finish();
        if facts.metadata.cwd != meta.cwd || facts.metadata.created_at != meta.created_at {
            return Err(BuildError::SessionOpen(
                "session identity changed during restore preparation; reopen session".into(),
            ));
        }
        validate(&facts.values).map_err(BuildError::SessionOpen)?;
        if let Some(current) = prepared
            .reserve_current_writer()
            .await
            .map_err(|e| BuildError::SessionOpen(e.to_string()))?
        {
            return Ok(current);
        }
    }
    Err(BuildError::SessionOpen(
        "session history changed during restore preparation; reopen session".into(),
    ))
}

fn preflight_extension_startup_with_restore(
    home: &crate::config::AgentHome,
    args: &Args,
    cwd: &Path,
    trusted: bool,
    prepare_restore: bool,
    restored: Option<&RestoredSessionCwd>,
) -> Result<
    (
        Option<crate::resource_selection::ResolvedSelection>,
        SessionPreflight,
    ),
    BuildError,
> {
    let resource_selection_load = StartupSpan::start(Phase::ResourceSelectionLoad);
    let mut resources =
        crate::resource_selection::ResolvedSelection::load_for(home, args, cwd, trusted)
            .map_err(BuildError::HarnessCreate)?;
    let selection = select_session_for(home, args, cwd);
    resource_selection_load.finish();
    let (resolved_session, prepared_restore) = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| BuildError::SessionOpen(e.to_string()))?
                    .block_on(async {
                        if let Some(selected) = &mut resources {
                            let skill_validate = StartupSpan::start(Phase::SkillValidate);
                            let env: Arc<dyn rpi_tools::ExecutionEnv> =
                                Arc::new(OsExecutionEnv::with_cwd(cwd.to_path_buf()));
                            selected
                                .validate_skills(&env)
                                .await
                                .map_err(BuildError::HarnessCreate)?;
                            skill_validate.finish();
                        }
                        let restore_target = StartupSpan::start(Phase::RestoreTarget);
                        let cwd_str = cwd.to_string_lossy();
                        let target = if let Some(restored) = restored {
                            Some(restored.metadata_for_restore()?)
                        } else {
                            match &selection {
                                SessionSelection::Fork { source, dir, .. } => {
                                    Some(resolve_fork_source(source, &cwd_str, dir).await?)
                                }
                                _ => resolve_restore_target(&selection, &cwd_str).await?,
                            }
                        };
                        restore_target.finish();
                        let Some(mut meta) = target else {
                            if resources.as_ref().is_some_and(|r| r.transition.is_some()) {
                                return Err(BuildError::SessionOpen("resource transition requires an existing native session".into()));
                            }
                            return Ok((None, None));
                        };
                        if resources.as_ref().is_some_and(|r| r.transition.is_some()) && matches!(selection, SessionSelection::Fork { .. }) {
                            return Err(BuildError::SessionOpen("resource transition cannot fork".into()));
                        }
                        use rpi_harness::session::jsonl::{
                            JsonlSessionRepo, JsonlSessionRepoOptions,
                        };
                        let dir = selection_dir(&selection);
                        let fs = session_fs(&dir, cwd)?;
                        let repo = JsonlSessionRepo::with_env_cwd(JsonlSessionRepoOptions {
                            fs,
                            sessions_root: dir.to_string_lossy().into_owned(),
                            clock: Arc::new(SystemClock),
                            ids: Arc::new(DefaultIdGenerator::new()),
                        });
                        let transition = resources.as_ref().is_some_and(|r| r.transition.is_some());
                        let fork = matches!(selection, SessionSelection::Fork { .. });
                        if (transition || fork) && !session_store_is_db() {
                            meta.path = std::fs::canonicalize(&meta.path)
                                .map_err(|error| BuildError::SessionOpen(format!("resolve {}: {error}", meta.path)))?
                                .to_string_lossy()
                                .into_owned();
                        }
                        let validate = |values: &rpi_harness::session::SessionValues| {
                            let binding_validate = StartupSpan::start(Phase::BindingValidate);
                            let result = crate::resource_selection::validate_session_binding(
                                values,
                                resources.as_ref(),
                            );
                            binding_validate.finish();
                            result
                        };
                        let prepared = if prepare_restore && !transition && !fork {
                            Some(prepare_host_restore(&repo, &meta, validate).await?)
                        } else {
                            let facts = if transition {
                                rpi_harness::session::jsonl::JsonlSessionStorage::read_resource_transition_facts(
                                    session_fs(&session_root_of(&meta.path), cwd)?, &meta.path,
                                    Arc::new(SystemClock), Arc::new(DefaultIdGenerator::new()),
                                )
                                .await
                            } else {
                                repo.read_facts_by_jsonl_metadata(&meta).await
                            }
                            .map_err(|e| BuildError::SessionOpen(e.to_string()))?;
                            if let Some(restored) = restored {
                                restored.verify_metadata(&facts.metadata)?;
                            }
                            validate(&facts.values).map_err(BuildError::SessionOpen)?;
                            None
                        };
                        Ok((Some(meta), prepared))
                    })
            })
            .join()
            .map_err(|_| BuildError::SessionOpen("resource preflight reader panicked".into()))?
    })?;
    Ok((
        resources,
        SessionPreflight {
            selection,
            resolved_session,
            prepared_restore,
        },
    ))
}

pub fn prepare_extensions(
    home: &crate::config::AgentHome,
    args: &Args,
    cwd: &Path,
    project_trusted: bool,
) -> Result<PreparedExtensions, BuildError> {
    prepare_extensions_inner(home, args, cwd, project_trusted, None, None)
}

pub(crate) fn prepare_cli_extensions(
    args: &Args,
    cwd: &Path,
    project_trusted: bool,
    restored: Option<&RestoredSessionCwd>,
) -> Result<PreparedExtensions, BuildError> {
    prepare_extensions_inner(
        &crate::config::AgentHome::process(),
        args,
        cwd,
        project_trusted,
        None,
        restored,
    )
}

#[cfg(unix)]
pub(crate) fn prepare_host_extensions(
    home: &crate::config::AgentHome,
    args: &Args,
    cwd: &Path,
    project_trusted: bool,
    images: HostPluginImages,
    restored: Option<&RestoredSessionCwd>,
) -> Result<PreparedExtensions, BuildError> {
    prepare_extensions_inner(home, args, cwd, project_trusted, Some(images), restored)
}

fn prepare_extensions_inner(
    home: &crate::config::AgentHome,
    args: &Args,
    cwd: &Path,
    project_trusted: bool,
    host_plugin_images: Option<HostPluginImages>,
    restored: Option<&RestoredSessionCwd>,
) -> Result<PreparedExtensions, BuildError> {
    let shared_host = host_plugin_images.is_some();
    crate::native_durable::experimental_epoch::policy(args).map_err(BuildError::HarnessCreate)?;
    let resource_leases = crate::resource_management::host_leases_for(home, cwd)
        .map_err(BuildError::HarnessCreate)?;
    let preflight_prepare = StartupSpan::start(Phase::PreflightPrepare);
    let (
        resource_selection,
        SessionPreflight {
            selection: session_selection,
            resolved_session,
            prepared_restore,
        },
    ) = preflight_extension_startup_with_restore(home, args, cwd, project_trusted, true, restored)?;
    preflight_prepare.finish();
    // Transition hosts own the writer before any DLL registration. The strict
    // loader cannot repair history/progress or migrate metadata on rejection.
    let transition_session = if resource_selection
        .as_ref()
        .is_some_and(|r| r.transition.is_some())
    {
        Some(std::thread::scope(|scope| {
            scope.spawn(|| {
            tokio::runtime::Builder::new_current_thread().enable_all().build()
                .map_err(|e| BuildError::SessionOpen(e.to_string()))?.block_on(async {
                    let meta = resolved_session.as_ref().ok_or_else(|| {
                        BuildError::SessionOpen("transition session disappeared".into())
                    })?;
                    let storage = rpi_harness::session::jsonl::JsonlSessionStorage::load_for_resource_transition(
                        session_fs(&session_root_of(&meta.path), cwd)?, &meta.path,
                        Arc::new(SystemClock), Arc::new(DefaultIdGenerator::new()),
                    ).await.map_err(|e| BuildError::SessionOpen(e.to_string()))?;
                    if let Some(restored) = restored {
                        restored.verify_metadata(&storage.jsonl_metadata())?;
                    }
                    storage.acquire_writer_lease().await.map_err(|e| BuildError::SessionOpen(e.to_string()))?;
                    let session = Session::new(Arc::new(storage), None);
                    crate::resource_selection::bind_session(&session, resource_selection.as_ref()).await.map_err(BuildError::SessionOpen)?;
                    Ok::<_, BuildError>(session)
                })
        }).join().map_err(|_| BuildError::SessionOpen("transition writer preparation panicked".into()))?
        })?)
    } else {
        None
    };
    let session_dir = if matches!(session_selection, SessionSelection::Ephemeral) {
        configured_session_dir_for(home, args, cwd)
    } else {
        selection_dir(&session_selection)
    };
    let cwd_str = cwd.to_string_lossy().to_string();
    let tool_context = rpi_extensions::ToolCallContext::new(cwd_str.clone());
    tool_context.set_project_resources_allowed(project_trusted);
    if !project_trusted && args.verbose {
        eprintln!(
            "warning: current-project settings, resources, and discovered extensions are explicitly disabled (use --approve or /trust yes to re-enable)"
        );
    }
    // Pi packages are explicitly opt-in because discovery can start Node and
    // execute package code. An explicit project opt-out limits discovery to
    // global settings.

    // ---- B5a: build the action bridge BEFORE extension load ----
    // Extensions load before `AgentHarness::create` (extensions provide tools the
    // harness is built with), but a plugin stores the `ActionBridge`'s raw
    // `user_data` pointer during `register` and it must remain valid + the host
    // must be ready for the whole session. So:
    //  1. Capture the current tokio `Handle` (the async main-thread runtime) —
    //     the bridge spawns dispatch from any thread via `Handle::spawn`.
    //  2. Build an *empty* `HarnessActionHost` (its harness cell is unset; no
    //     plugin can call a runtime action before the harness runs).
    //  3. Wrap it as `Arc<dyn RuntimeActionHost>` + `ActionBridge`, thread
    //     `Some(bridge)` into `load_extensions` so every plugin's `user_data`
    //     points at this bridge.
    //  4. After `AgentHarness::create` succeeds, call `set_harness(&cell, …)` to
    //     fill the host cell the bridge recovers on the first action call.
    let runtime = tokio::runtime::Handle::try_current().map_err(|e| {
        BuildError::HarnessCreate(format!("no tokio runtime for action bridge: {e}"))
    })?;
    let catalog = Vec::new();
    let (action_host, harness_cell) = crate::extensions_actions::HarnessActionHost::new_empty(
        catalog.clone(),
        cwd.to_path_buf(),
        runtime.clone(),
        args.unknown_flags.clone(),
        tool_context.clone(),
    );
    let action_host = Arc::new(
        action_host
            .with_session_dir(session_dir.clone())
            .with_ephemeral_sessions_only(args.mini)
            .with_process_identity(!shared_host)
            .with_native_durable(args.native_durable),
    );
    let host_arc: Arc<dyn rpi_extensions::RuntimeActionHost> = action_host.clone();
    // `runtime` is reused below (B5c: `PluggableProvider` needs a captured
    // `Handle` to `spawn_blocking` the sync `ProviderRequestFn`), so clone here.
    //
    // B5d: build the initial bridge WITH a reload callback backed by a session-
    // long `ReloadMailbox` (cloned into `ReloadContext` + handed to the TUI). A
    // plugin's `runtime_action(Reload)` then signals the TUI's main loop instead
    // of hitting the "not configured" fallback. The same mailbox is reused on
    // `/reload` (the fresh bridge carries `ctx.mailbox`), so the bridge always
    // points at the one TUI-installed sender across reloads.
    let reload_mailbox = rpi_extensions::ReloadMailbox::new();
    // Session-scoped UI-dialog mailbox (runtime action 17 / `ask_user`). The
    // initial bridge carries it and the TUI attaches itself once it starts
    // polling; a headless run leaves it detached so `ask_user` fails loudly
    // instead of fabricating a user answer. The SAME mailbox is reused across
    // `/reload` so in-flight prompts + TUI attachment survive a plugin swap.
    let ui_dialog_mailbox = rpi_extensions::UiDialogMailbox::new();
    // Session-scoped extension status registry (runtime action 18 / `SetStatus`).
    // The bridge lets plugins write; the TUI polls the revision and repaints its
    // footer. Reused across `/reload` so a plugin's status survives the swap.
    let ext_status_mailbox = rpi_extensions::ExtensionStatusMailbox::new();
    // Session-scoped editor-text queue (runtime action 19 / `SetEditorText`).
    // The bridge lets a plugin drop a draft into the prompt editor; the TUI
    // drains it each tick. Reused across `/reload` so a pending transcription
    // survives a plugin swap.
    let editor_text_mailbox = rpi_extensions::EditorTextMailbox::new();
    let action_bridge = rpi_extensions::ActionBridge::with_reload_and_ui(
        runtime.clone(),
        host_arc,
        rpi_extensions::reload_callback_from_mailbox(reload_mailbox.clone()),
        ui_dialog_mailbox.clone(),
        ext_status_mailbox.clone(),
        editor_text_mailbox.clone(),
    );
    if shared_host {
        action_bridge.disable_stdio_claims();
    }

    let plugin_cleanup = crate::host::cli_cleanup::PluginCleanupLedger::new();
    let diagnostics = crate::host::cli_cleanup::PluginLoadDiagnostics::new(plugin_cleanup.clone());
    let extension_register = StartupSpan::start(Phase::ExtensionRegister);
    let extension_session = if let Some(selected) = &resource_selection {
        let session = rpi_extensions::load_session_mixed_guarded(
            &[],
            &selected.extensions,
            diagnostics.clone(),
            Some(Arc::clone(&action_bridge)),
            Some(resource_leases.clone()),
        );
        if session.loaded_paths() != selected.extensions.as_slice() {
            let mut details = vec!["selected native extension failed to load/register".to_owned()];
            details.extend(diagnostics.take());
            return Err(BuildError::HarnessCreate(details.join("\n")));
        }
        if session.owns_stdio() {
            return Err(BuildError::HarnessCreate(
                "stdio-owning extensions are unsupported with --resource-config".into(),
            ));
        }
        session
    } else if args.no_extensions {
        ExtensionSession::none()
    } else {
        let dirs = startup_extension_dirs(home, args, cwd, project_trusted);
        load_extensions_from_dirs(
            home,
            args,
            &dirs,
            Some(Arc::clone(&action_bridge)),
            Some(resource_leases.clone()),
            diagnostics.clone(),
            host_plugin_images.as_ref(),
        )
    };
    for detail in diagnostics.take() {
        eprintln!("warning: {detail}");
    }
    if args.verbose {
        if let Some(s) = extension_session.summary() {
            eprintln!("extensions: {s}");
        }
        report_deferred_renderers(&extension_session);
    }
    validate_durable_extensions(&extension_session).map_err(BuildError::HarnessCreate)?;
    extension_register.finish();
    // Publish the extension registry so `ListCommands` can enumerate slash
    // commands. Done here rather than at host construction because the registry
    // only exists after extensions load; `/reload` republishes the new snapshot
    // via `RuntimeActionHost::publish_registry`.
    action_host.publish_registry_impl(extension_session.snapshot_arc());
    Ok(PreparedExtensions {
        plugin_cleanup,
        host_plugin_images,
        resource_leases,
        resource_selection,
        session_selection,
        transition_session,
        session_dir,
        runtime,
        tool_context,
        action_host,
        harness_cell,
        reload_mailbox,
        ui_dialog_mailbox,
        ext_status_mailbox,
        editor_text_mailbox,
        action_bridge,
        extension_session,
        resolved_session,
        prepared_restore,
    })
}

/// Build the `AgentHarness` from the resolved model + parsed args + cwd.
///
/// This is the v1 equivalent of TS `createAgentSession`. It:
/// 1. Builds the `OsExecutionEnv` rooted at `cwd`.
/// 2. Constructs the built-in tools (optionally filtered by `--tools`/
///    `--exclude-tools`/`--no-tools`/`--no-builtin-tools`).
/// 3. Resolves the session storage (ephemeral vs fresh JSONL vs restore-error).
/// 4. Assembles `AgentHarnessOptions` and calls `AgentHarness::create`.
///
/// Returns the harness plus a `broadcast::Receiver<AgentEvent>` carrying the
/// live `AgentEvent` stream from every run (backed by a `BroadcastEmitter`
/// installed on the harness). Interactive mode drains this to render streaming
/// responses; the non-interactive modes simply drop it.
/// Returns the harness, the live `AgentEvent` broadcast receiver, and a
/// [`ReloadContext`] the interactive TUI holds to drive `/reload` (and a
/// plugin's `runtime_action(Reload)` via the mailbox). Non-interactive modes
/// drop the context (no `/reload` surface in print/json mode).
///
/// `home` is the one agent-home value for this session: settings/auth/models/
/// trust, skills/prompts/extensions/SYSTEM.md discovery, resource leases and
/// the native-package artifacts used by extension loading all read from it.
/// CLI callers pass [`AgentHome::process`](crate::config::AgentHome::process),
/// which preserves the historical `RPI_CODING_AGENT_DIR`/`~/.rpi/agent`
/// behavior; embedding hosts pass an explicit home and can run several
/// sessions with different homes in one process without mutating the process
/// environment.
pub async fn build(
    home: &crate::config::AgentHome,
    resolved: &ResolvedModel,
    args: &Args,
    cwd: &Path,
    project_trusted: bool,
) -> Result<
    (
        AgentHarness,
        tokio::sync::broadcast::Receiver<rpi_agent::AgentEvent>,
        ReloadContext,
    ),
    BuildError,
> {
    let prepared = prepare_extensions(home, args, cwd, project_trusted)?;
    build_prepared(home, resolved, args, cwd, project_trusted, prepared).await
}

/// The three resource families that share the same project/global/trust
/// selection ladder. Keeping one implementation prevents a new family (themes,
/// packages) from silently missing the explicit home on one of the three call
/// sites.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ResourceRootKind {
    Extensions,
    Skills,
    PromptTemplates,
}

fn resource_root_dirs(
    home: &crate::config::AgentHome,
    args: &Args,
    cwd: &Path,
    project_trusted: bool,
    kind: ResourceRootKind,
) -> Vec<PathBuf> {
    if (kind == ResourceRootKind::Extensions && args.no_extensions)
        || (kind == ResourceRootKind::Skills && args.no_skills)
        || (kind == ResourceRootKind::PromptTemplates && args.no_prompt_templates)
    {
        return Vec::new();
    }
    let mut dirs = if kind == ResourceRootKind::Extensions && args.dev_local_only {
        // `dev-local` never imports unrelated global/project extension dirs;
        // explicit `--extensions-dir` paths are appended below.
        Vec::new()
    } else if args.project_only {
        match kind {
            ResourceRootKind::Extensions => project_extension_dirs(cwd),
            ResourceRootKind::Skills => project_skill_dirs(cwd),
            ResourceRootKind::PromptTemplates => project_prompt_template_dirs(cwd),
        }
    } else if project_trusted {
        match kind {
            ResourceRootKind::Extensions => home.extension_dirs(cwd),
            ResourceRootKind::Skills => home.skill_dirs(cwd),
            ResourceRootKind::PromptTemplates => home.prompt_template_dirs(cwd),
        }
    } else {
        match kind {
            ResourceRootKind::Extensions => home.global_extension_dirs(),
            ResourceRootKind::Skills => home.global_skill_dirs(),
            ResourceRootKind::PromptTemplates => home.global_prompt_template_dirs(),
        }
    };
    match kind {
        ResourceRootKind::Extensions => dirs.extend(args.extensions_dir.iter().cloned()),
        ResourceRootKind::Skills => dirs.extend(args.skill.iter().cloned()),
        ResourceRootKind::PromptTemplates => dirs.extend(args.prompt_template.iter().cloned()),
    }
    dirs
}

pub async fn build_prepared(
    home: &crate::config::AgentHome,
    resolved: &ResolvedModel,
    args: &Args,
    cwd: &Path,
    project_trusted: bool,
    prepared: PreparedExtensions,
) -> Result<
    (
        AgentHarness,
        tokio::sync::broadcast::Receiver<rpi_agent::AgentEvent>,
        ReloadContext,
    ),
    BuildError,
> {
    let experimental_policy = crate::native_durable::experimental_epoch::policy(args)
        .map_err(BuildError::HarnessCreate)?;
    let cwd_str = cwd.to_string_lossy().to_string();
    // Plugin tools get the session's identity injected into every call's
    // arguments (see `rpi_extensions::ToolCallContext`). It is created here,
    // before the tools are built, and completed with the session id below once
    // the session exists — the tool set has to exist before the harness does.
    let PreparedExtensions {
        plugin_cleanup,
        host_plugin_images,
        resource_leases,
        resource_selection,
        session_selection: selection,
        transition_session,
        session_dir,
        runtime,
        tool_context,
        action_host,
        harness_cell,
        reload_mailbox,
        ui_dialog_mailbox,
        ext_status_mailbox,
        editor_text_mailbox,
        action_bridge,
        extension_session,
        resolved_session,
        prepared_restore,
    } = prepared;
    let shared_host = host_plugin_images.is_some();
    let build_tools = StartupSpan::start(Phase::BuildTools);
    let catalog = crate::provider::authenticated_catalog(resolved);
    action_host.set_catalog(catalog.clone());

    // ---- Execution env + tools ----
    let env = Arc::new(execution_env(home, cwd));
    let env_dyn: Arc<dyn rpi_tools::ExecutionEnv> = env.clone();
    let mut_env: Arc<dyn rpi_tools::MutatingEnv> = env.clone();
    let _registry = Arc::new(MutationQueueRegistry::new());
    // `env_dyn` is shared between the tool context (moved in) and the resource
    // loaders below (borrowed); clone one branch so both hold a reference.
    let file_io = Arc::new(rpi_tools::file_io::FileIORouter::new());
    let ctx =
        ExecutionToolContext::new(env_dyn.clone(), Some(mut_env)).with_file_io(file_io.clone());

    validate_durable_extensions(&extension_session).map_err(BuildError::HarnessCreate)?;
    let durable_binding = Arc::new(std::sync::OnceLock::new());
    let mut tools = build_tools_bound(home, &ctx, args, durable_binding.clone());

    // ---- Extensions (Part B2) ----
    // Load cdylib plugins from the resolved extension dirs, merge their tools
    // into the built-in set (extension overrides same-named built-in; first-
    // extension-wins across plugins; explicit `--tools`/`--exclude-tools` still
    // apply to the merged set), and keep the loaded `Library` handles alive for
    // the harness lifetime via the returned session guard. `--no-extensions`
    // skips discovery entirely (no dirs scanned, no plugins loaded).
    merge_extension_tools(&mut tools, &extension_session, args, &tool_context);
    let active = if let Some(selected) = &resource_selection {
        selected
            .active_tools(
                &tools
                    .iter()
                    .map(|t| t.tool.schema().name.clone())
                    .collect::<Vec<_>>(),
            )
            .map_err(BuildError::HarnessCreate)?
    } else {
        filter_active_tool_names(active_tool_names(&tools, args), args)
    };

    // ---- Session storage ----
    // The root is the one `prepare_extensions` froze at startup, never a fresh
    // `configured_session_dir(args, cwd)`: settings and `RPI_CODING_AGENT_SESSION_DIR`
    // can change while extensions load, and an adopted session cwd would point
    // at another project's tree. Both the cwd peek and this build must read the
    // same root, so the caller pins it into `args` before either runs.
    build_tools.finish();
    let writer_restore = StartupSpan::start(Phase::WriterRestore);
    let session = match transition_session {
        Some(session) => session,
        None => {
            build_session(
                &selection,
                &cwd_str,
                resource_selection.as_ref(),
                resolved_session.as_ref(),
                prepared_restore,
            )
            .await?
        }
    };
    writer_restore.finish();
    let session_bind = StartupSpan::start(Phase::SessionBind);
    crate::resource_selection::bind_session(&session, resource_selection.as_ref())
        .await
        .map_err(BuildError::SessionOpen)?;
    session_bind.finish();
    // Plugin tools now know which session they serve: `todo` and friends key
    // their per-session state off it. A session without an id (ephemeral) leaves
    // the field unset and a plugin is expected to fall back to project scope.
    if let Ok(metadata) = session.get_metadata().await {
        if !shared_host {
            publish_session_identity(&tool_context, &metadata.id);
        } else {
            tool_context.set_session_id(metadata.id);
        }
    }
    // `--name`/`-n` sets the session display name durably (a `name` fact in the
    // log). It applies to whichever session this launch works in — a fresh one
    // or a restored one — and an empty value clears a previous name. This is the
    // only place the flag is applied: `SessionSelection::New` carries it, but
    // builds that do not create a session (restore/fork) must still honor it.
    if let Some(requested) = args.name.as_deref() {
        let name = requested.trim();
        let name = if name.is_empty() { None } else { Some(name) };
        if let Err(error) = session.set_name(name).await {
            if args.verbose {
                eprintln!("warning: could not set session name: {error}");
            }
        }
    }
    // ---- System prompt base (precedence: --system-prompt > SYSTEM.md > default) ----
    // Mirrors pi `discoverSystemPromptFile` (`resource-loader.ts:1022-1034`):
    // an explicit `--system-prompt` text or file wins, then the discovered
    // project or global `SYSTEM.md`, then the built-in default.
    // Whether this model sees its own prior reasoning again decides how the
    // working-state rule is worded (see `default_system_prompt`).
    let prompt_resources = StartupSpan::start(Phase::PromptResources);
    let prior_reasoning_replayed = rpi_ai::model::prior_reasoning_is_replayed(&resolved.model);
    let prompt_tools = active.clone();
    let prompt_metadata = extension_tool_prompt_metadata(&extension_session);
    let default_prompt = || {
        default_system_prompt_with_tool_prompts(
            &cwd_str,
            prior_reasoning_replayed,
            &prompt_tools,
            &prompt_metadata,
        )
    };
    let mut context_paths = Vec::new();
    let base_prompt = match args.system_prompt.as_deref() {
        Some(explicit) => resolve_prompt_input(explicit, &mut context_paths),
        None if project_trusted && resource_selection.is_none() => {
            match home.discover_system_prompt_file(cwd, true) {
                Some(path) => {
                    read_prompt_source(&path, &mut context_paths).unwrap_or_else(default_prompt)
                }
                None => default_prompt(),
            }
        }
        None => default_prompt(),
    };

    // ---- Append-text sources (precedence: --append-system-prompt > APPEND_SYSTEM.md) ----
    // Mirrors pi `appendSystemPrompt` (`resource-loader.ts:525-542`). Explicit
    // `--append-system-prompt` flags are joined together; when none are given, a
    // discovered `APPEND_SYSTEM.md` (project-wins over global) provides the
    // append text. `--append-system-prompt` takes a value that may be a literal
    // string OR a readable file path (mirrors TS `resolvePromptInput`).
    let mut append_texts: Vec<String> = Vec::new();
    for extra in &args.append_system_prompt {
        append_texts.push(resolve_prompt_input(extra, &mut context_paths));
    }
    if let Some(selected) = &resource_selection {
        if let Some(package) = selected
            .package
            .as_ref()
            .filter(|_| selected.package_commands.digest().is_some())
        {
            append_texts.push(format!(
                "Installed agent package root: {}. Resolve references to the package's skills/, optional-skills/, instructions/, and commands/ against this installed root. Resolve workspace files and project scripts against the current working directory.",
                package.root.display()
            ));
        }
        for (path, _, text) in &selected.instructions {
            append_texts.push(text.clone());
            context_paths.push(path.to_string_lossy().into_owned());
        }
    }
    if args.append_system_prompt.is_empty() && resource_selection.is_none() {
        if let Some(path) = project_trusted
            .then(|| home.discover_append_system_prompt_file(cwd))
            .flatten()
        {
            if let Some(text) = read_prompt_source(&path, &mut context_paths) {
                append_texts.push(text);
            }
        }
    }
    let append_join = if append_texts.is_empty() {
        None
    } else {
        Some(append_texts.join("\n\n"))
    };

    // ---- Resource discovery (skills + prompt-templates + context-files) ----
    // The env is OS-backed, rooted at cwd. Each `--no-*` flag suppresses its
    // channel independently (pi parity). Skills/prompts load project→global,
    // explicit/plugin paths, then static packages; dedupe first-wins-by-name
    // keeps project and user resources ahead of packages. Context files walk
    // global→ancestor(cwd→root), deepest-last (pi parity).
    //
    // **Trust gate (v1 divergence):** pi gates project config discovery on
    // `isProjectTrusted()` (global resources are unconditional). rpi v1 has no
    // trust prompt — project resources are discovered unconditionally (a copied
    // `.rpi/` dir drops in and works). Full trust gating is deferred.
    let agent_dir = home.root().ok();

    // ---- B5b: extension resources_discover ----
    // If any plugin registered a `resources_discover` handler, fan the event out
    // (reason "startup") and collect skill/prompt/theme paths. These plugin-
    // contributed paths merge WITH the static Part-A dirs (project
    // `.rpi/skills` +
    // `agent_dir/skills`, etc.) and the loaders re-run over the union — the
    // coherence point: a plugin's discovered skills land through the SAME loaders
    // as static skills. Static dirs load FIRST so project skills keep winning name
    // collisions (a plugin must not shadow a project skill of the same name —
    // mirrors pi `extendResources` running AFTER the default load's first-wins
    // map). `load_skills` now accepts both dirs and individual `.md` files, so a
    // plugin returning bare `SKILL.md` paths loads them (the gap this closes).
    // Theme paths are available to the TUI through the package resource list;
    // skill/prompt loaders are the only resources needed by the harness here.
    // A `--no-*` flag suppresses its channel for BOTH static and discovered paths.
    let discovered = extension_session
        .snapshot_arc()
        .filter(|_| resource_selection.is_none())
        .map(|snap| emit_resources_discover(&cwd_str, "startup", &snap))
        .unwrap_or_default();

    let mut skills: Vec<rpi_harness::types::Skill> = Vec::new();
    let mut skill_diags: Vec<rpi_harness::skills::SkillDiagnostic> = Vec::new();
    let mut resource_diags: Vec<rpi_harness::diagnostics::ResourceDiagnostic> = Vec::new();
    if let Some(selected) = &resource_selection {
        // Consume the preflight's parsed resources, never rediscover or reread
        // selected Skills after executable registration / writer opening.
        skills = selected
            .validated_skills()
            .map_err(BuildError::HarnessCreate)?
            .skills
            .clone();
    } else if !args.no_skills {
        let mut dirs =
            resource_root_dirs(home, args, cwd, project_trusted, ResourceRootKind::Skills);
        dirs.extend(discovered.skill_paths.iter().map(PathBuf::from));
        let result = load_skills_with_precedence(&env_dyn, &dirs).await;
        skills = result.skills;
        skill_diags = result.diagnostics;
        resource_diags.extend(result.resource_diagnostics);
    }

    let mut prompt_templates: Vec<rpi_harness::types::PromptTemplate> = Vec::new();
    let mut prompt_diags: Vec<rpi_harness::prompt_templates::PromptTemplateDiagnostic> = Vec::new();
    if !args.no_prompt_templates && resource_selection.is_none() {
        let mut dirs = resource_root_dirs(
            home,
            args,
            cwd,
            project_trusted,
            ResourceRootKind::PromptTemplates,
        );
        dirs.extend(discovered.prompt_paths.iter().map(PathBuf::from));
        let result = load_prompt_templates_with_precedence(&env_dyn, &dirs).await;
        prompt_templates = result.prompt_templates;
        prompt_diags = result.diagnostics;
        resource_diags.extend(result.resource_diagnostics);
    }

    let context_block = if args.no_context_files || !project_trusted || resource_selection.is_some()
    {
        String::new()
    } else {
        // `load_project_context_files` walks the global agentDir first then
        // ancestor-walks cwd→root (deepest last). It needs a real agent_dir; if
        // none is resolvable, pass the cwd dir so only the ancestor-walk runs
        // (the global step returns None anyway).
        let agent_dir_path = agent_dir.clone().unwrap_or_else(|| cwd.to_path_buf());
        let files = load_project_context_files(&env_dyn, cwd, &agent_dir_path).await;
        context_paths.extend(
            files
                .iter()
                .map(|file| file.path.to_string_lossy().into_owned()),
        );
        format_project_context(&files)
    };

    // Surface resource-discovery diagnostics as startup warnings (verbose-only).
    if args.verbose {
        for d in &skill_diags {
            eprintln!(
                "warning: skill {} ({}): {}",
                d.path,
                d.code.as_str(),
                d.message
            );
        }
        for d in &prompt_diags {
            eprintln!(
                "warning: prompt template {} ({}): {}",
                d.path,
                d.code.as_str(),
                d.message
            );
        }
        // Structured collisions: make the winner/loser explicit.
        for d in &resource_diags {
            if let rpi_harness::diagnostics::ResourceDiagnostic::Collision(c) = d {
                eprintln!(
                    "warning: {} name \"{}\" collision: keeping {} (shadowed {})",
                    c.resource_type.as_str(),
                    c.name,
                    c.winner_path,
                    c.loser_path
                );
            }
        }
    }

    // ---- Compose the full system prompt ----
    // Order mirrors pi `buildSystemPrompt` (`system-prompt.ts:28-72`):
    // base → append → context → skills. The skills listing is the harness's own
    // section: `AgentHarness::compose_prompt` appends `<available_skills>` (gated
    // on the `read` tool + `disable_model_invocation`, applied inside
    // `format_skills_for_system_prompt`). So we pass None for skills here (the
    // harness adds the listing itself) and fold only base+append+context into
    // the prompt we hand the harness.
    let system_prompt = compose_system_prompt(
        Some(&base_prompt),
        &[], // skills: harness appends the listing itself
        if context_block.is_empty() {
            None
        } else {
            Some(&context_block)
        },
        append_join.as_deref(),
    );

    // ---- Debug: dump the resolved system-prompt sections (verification) ----
    // A verification affordance for Part-A resource discovery: prints the
    // composed sections + resource counts to stderr so a smoke can confirm
    // `<available_skills>` + `<project_context>` + appended text reached the
    // prompt without parsing a provider round-trip. The harness composes the
    // final prompt (base → append → context → skills); here we print the
    // pre-harness sections (the harness adds the skills listing itself, gated
    // on `read` + `disable_model_invocation`).
    if args.debug_system_prompt {
        eprintln!("=== --debug-system-prompt ===");
        let base_src = if args.system_prompt.is_some() {
            "--system-prompt"
        } else if home.discover_system_prompt_file(cwd, true).is_some() {
            "SYSTEM.md"
        } else {
            "default"
        };
        eprintln!("[base source: {base_src}]");
        eprintln!("--- base ---\n{base_prompt}");
        if let Some(append) = append_join.as_deref() {
            eprintln!("--- append ---\n{append}");
        } else {
            eprintln!("--- append: (none) ---");
        }
        if context_block.is_empty() {
            eprintln!("--- context: (none) ---");
        } else {
            eprintln!("--- context ---{context_block}");
        }
        let visible_skills = skills
            .iter()
            .filter(|s| s.disable_model_invocation != Some(true))
            .count();
        eprintln!(
            "--- skills: {} loaded ({} model-visible, {} hidden) ---",
            skills.len(),
            visible_skills,
            skills.len() - visible_skills
        );
        for s in &skills {
            let hidden = if s.disable_model_invocation == Some(true) {
                " [hidden]"
            } else {
                ""
            };
            eprintln!("    {}{hidden} — {}", s.name, s.description);
        }
        eprintln!("--- prompt templates: {} ---", prompt_templates.len());
        for t in &prompt_templates {
            eprintln!("    /{}", t.name);
        }
        // B5b: surface plugin-contributed discovery paths so a smoke can confirm
        // the resources_discover round-trip fed the loaders; package themes are
        // selected by the TUI rather than injected into the harness prompt.
        eprintln!(
            "--- discovered via resources_discover: {} skill(s), {} prompt(s), {} theme(s) ---",
            discovered.skill_paths.len(),
            discovered.prompt_paths.len(),
            discovered.theme_paths.len(),
        );
        for p in &discovered.skill_paths {
            eprintln!("    skill: {p}");
        }
        for p in &discovered.prompt_paths {
            eprintln!("    prompt: {p}");
        }
        eprintln!(
            "--- final composed base+append+context (skills listing added by harness) ---\n{system_prompt}"
        );
        eprintln!("=== end --debug-system-prompt ===");
    }

    prompt_resources.finish();
    // ---- Options ----
    // Install a BroadcastEmitter so the caller (the interactive TUI) can drain
    // AgentEvents live as a run unfolds. The corresponding broadcast::Receiver
    // is returned alongside the harness; non-interactive modes simply drop it.
    let (broadcast, event_rx) = rpi_agent::events::BroadcastEmitter::new(256);
    let broadcast_emitter: Arc<dyn rpi_agent::AgentEmitter> = Arc::new(broadcast);
    // The broadcast half stays live for the whole session (the TUI's drain task
    // holds the receiver); reload re-wraps it in a fresh `TeeEmitter`, so keep
    // a clone for the `ReloadContext` before the tee match consumes the original.
    let broadcast_for_context: Arc<dyn rpi_agent::AgentEmitter> = Arc::clone(&broadcast_emitter);

    // ---- Extensions emitter (Part B3a) ----
    // If extensions loaded + registered any `on()` handlers, wrap the
    // broadcast emitter in a `TeeEmitter` so every `AgentEvent` flows to BOTH
    // the TUI (via the broadcast receiver above) AND the plugin handlers (via
    // the `ExtensionEmitter`, which translates each `AgentEvent` →
    // `StablePluginEvent` and fans out to the handlers registered for its tag).
    // With no extensions the tee degrades to the bare broadcast emitter (a
    // one-child passthrough), so the TUI path is unchanged.
    let emitter: Arc<dyn rpi_agent::AgentEmitter> = match extension_session.snapshot_arc() {
        Some(snapshot) => {
            let ext = ExtensionEmitter::new(snapshot, extension_session.keepalive());
            Arc::new(TeeEmitter::new(vec![broadcast_emitter, Arc::new(ext)]))
        }
        None => broadcast_emitter,
    };

    // Saved user defaults. Best-effort: a missing or malformed file must not stop
    // a session from starting, and every accessor falls back to the harness
    // default when its key is absent.
    let saved_settings = home.settings().unwrap_or_default();

    // `httpProxy` applies to rpi's own HTTP clients. Setting the environment is how
    // they are configured (`pi-ai/src/http.rs`), and upstream does the same thing
    // with this key — an explicit environment variable still wins, so a shell-level
    // proxy override is not silently replaced by the setting.
    if !shared_host {
        apply_process_proxy(saved_settings.http_proxy.as_deref());
    }

    // Share the live session cell with both /reload and the approval hook.
    // The hook is installed only when the current snapshot has a tool-call
    // handler; a later reload rebuilds the hook state together with the
    // extension session.
    let extension_session_cell = Arc::new(Mutex::new(extension_session.clone()));
    // Only install the approval hook when a plugin actually registered a
    // tool-call handler. An extension session may contain flags/resources but
    // no handler; dispatching through that empty session needlessly crosses
    // the plugin bridge and can leave a headless RPC tool call waiting.
    let before_tool_call = extension_session
        .snapshot()
        .filter(|snapshot| {
            !snapshot
                .handlers_for(rpi_plugin_sdk::EventTag::ToolCall)
                .is_empty()
        })
        .map(|_| {
            extension_tool_call_hook(
                Arc::clone(&extension_session_cell),
                ui_dialog_mailbox.clone(),
            )
        });

    // Host-integrated approval gate: composes AFTER the extension hook (an
    // extension veto wins; the host gate only sees calls that would run).
    //
    // Field contract (harness `prepare_tool_call`): a returned
    // `BeforeToolCallResult` may carry `block`/`terminate`/`args`, and a
    // non-blocking result's `args` REPLACES the validated args for the call.
    // So the composite must (a) keep an extension's non-blocking rewrite and
    // `terminate` bit, and (b) run the approval gate against the *rewritten*
    // args — not the originals (review follow-up).
    let approval_binding = Arc::clone(&durable_binding);
    let before_tool_call: Option<rpi_agent::hooks::BeforeToolCall> = match before_tool_call {
        Some(extension_hook) => Some(Arc::new(
            move |context: rpi_agent::types::BeforeToolCallContext<'_>,
                  signal: tokio_util::sync::CancellationToken| {
                let extension_hook = Arc::clone(&extension_hook);
                let binding = Arc::clone(&approval_binding);
                let tool = context.tool_call.name.clone();
                let original_args = context.args.clone();
                // Call synchronously: the extension hook copies what it needs
                // and returns a 'static future, so the borrowed context never
                // enters our boxed future.
                let first = extension_hook(context, signal.clone());
                Box::pin(async move {
                    let extension_result = first.await;
                    if let Some(result) = extension_result.as_ref() {
                        if result.block {
                            return Some(result.clone());
                        }
                    }
                    let rewritten = extension_result
                        .as_ref()
                        .and_then(|result| result.args.clone())
                        .unwrap_or(original_args);
                    match crate::approval_gate::evaluate(&binding, &tool, &rewritten, &signal).await
                    {
                        Some(blocked) => {
                            // Keep the extension's own terminate intent when the
                            // host gate denies (both are "stop here" signals).
                            let terminate = extension_result
                                .as_ref()
                                .map(|result| result.terminate)
                                .unwrap_or(false);
                            Some(rpi_agent::types::BeforeToolCallResult {
                                terminate,
                                ..blocked
                            })
                        }
                        // Allowed: hand the extension's own result back so the
                        // harness applies its args rewrite / terminate bit.
                        None => extension_result,
                    }
                })
            },
        )),
        None => Some(crate::approval_gate::hook(approval_binding)),
    };

    let options = AgentHarnessOptions {
        model: resolved.model.clone(),
        thinking_level: resolved.thinking_level,
        active_tool_names: active.clone(),
        tools,
        system_prompt: Some(system_prompt),
        resources: AgentHarnessResources {
            context_files: context_paths,
            skills: if skills.is_empty() {
                None
            } else {
                Some(skills)
            },
            prompt_templates: if prompt_templates.is_empty() {
                None
            } else {
                Some(prompt_templates)
            },
        },
        // A restored session (--continue/--resume/--session) already has
        // records — let the harness load it and keep appending.
        allow_existing_session: matches!(
            selection,
            SessionSelection::Latest { .. }
                | SessionSelection::ById { .. }
                | SessionSelection::ByExactId { .. }
                | SessionSelection::Fork { .. }
        ),
        require_native_durable: args.native_durable,
        stream_options: AgentHarnessStreamOptions {
            timeout: args.timeout,
            stream_idle_timeout: args.stream_idle_timeout.or_else(|| {
                saved_settings
                    .stream_idle_timeout
                    .map(std::time::Duration::from_secs)
            }),
            thinking_budgets: saved_settings.thinking_budgets,
            ..Default::default()
        },
        // Settings-backed harness options: upstream lets users tune retry,
        // compaction and queue drain modes from settings.json. Global only,
        // matching how `defaultTools` and the other settings-backed options in
        // this file are read.
        retry: saved_settings.retry_policy(),
        compaction: saved_settings.compaction_settings(),
        steering_mode: saved_settings.steering_mode(),
        follow_up_mode: saved_settings.follow_up_mode(),
        tool_execution: HarnessToolExecution::default(),
        drive: DrivingMode::default(),
        session,
        // B5c: inject the resolved gateway provider PLUS one `Arc<dyn Provider>`
        // per registered extension provider (`PluggableProvider` wraps a plugin's
        // sync `ProviderRequestFn`). The harness's `build_stream_fn` resolves a
        // provider lazily per call by `models.iter().find(|p| p.id() == model.provider)`,
        // so a catalog model whose `provider` matches an extension provider's id
        // routes to it. Extension providers land AFTER the gateway so the gateway
        // stays first-match for its own ids (first-wins on a `.find`).
        models: build_models_with_extensions(resolved, &extension_session, runtime.clone()),
        to_provider_messages: None,
        entry_projectors: Default::default(),
        agent_emitter: Some(emitter),
        // B3b loop hooks. `before_tool_call` dispatches the pi `on("tool_call")`
        // extension event and honors a veto (a permission gate can block a tool
        // before it runs). `after_tool_call` runs the plugin `tool_result`
        // transforms (pi's `on("tool_result")`) over every finished result,
        // error results included; it reads the session per call, so a plugin
        // that a `/reload` adds is covered. Extension context adapters remain
        // unwired. Native durable observes the committed service per model
        // request, using the same weak binding as its tool, even when model
        // tools are filtered.
        before_tool_call,
        after_tool_call: Some(extension_tool_result_hook(Arc::clone(
            &extension_session_cell,
        ))),
        transform_context: args
            .native_durable
            .then(|| crate::native_durable::context_hook(Arc::clone(&durable_binding))),
        entry_transforms: Vec::new(),
        // Extension provider hooks (B4): plugins subscribing to the
        // BeforeProviderRequest / BeforeProviderHeaders / AfterProviderResponse
        // events observe every provider call (observer semantics — the handler
        // ABI has no patch channel in v1). A session without provider-hook
        // subscribers runs hook-free.
        provider_hooks: rpi_extensions::ExtensionProviderHooks::from_session(&extension_session)
            .map(|h| Arc::new(h) as Arc<dyn rpi_ai::ProviderHooks>),
    };

    let harness_create = StartupSpan::start(Phase::HarnessCreate);
    let harness = match experimental_policy {
        Some(policy) => AgentHarness::create_experimental(options, policy).await,
        None => AgentHarness::create(options).await,
    }
    .map_err(|e| BuildError::HarnessCreate(e.to_string()))?;
    harness.set_compaction_model_overrides(saved_settings.compaction_model_overrides());
    harness_create.finish();

    if args.native_durable {
        let durable_validate = StartupSpan::start(Phase::DurableValidate);
        // Validate legacy/corrupt branch state before sealing resources or ready.
        rpi_harness::durable::DurableService::bind(
            &harness,
            rpi_harness::durable::DurableActor::owner("native-cli")
                .map_err(|e| BuildError::HarnessCreate(e.to_string()))?,
        )
        .snapshot()
        .await
        .map_err(|e| BuildError::HarnessCreate(e.to_string()))?;
        durable_validate.finish();
    }
    // Populate the weak tool binding before resource selection is published.
    // Unconditional: host-integrated tools (approval gate session id,
    // message_agent caller resolution) need the owning harness even when the
    // native DurableService path is off — host embeddings never set
    // `native_durable`, so an `if args.native_durable`-scoped set left the
    // binding permanently empty for them.
    let _ = durable_binding.set(harness.downgrade());

    // The bus must retain these resources even if an embedding drops its reload
    // context early. Retain the shared owner, not an unretirable lease Arc.
    let providers = Arc::new(std::sync::RwLock::new(resolved.providers.clone()));
    let action_bridge_cell = Arc::new(Mutex::new(Some(Arc::clone(&action_bridge))));
    let plugin_resources = crate::host::cli_resources::CliPluginResources::new(
        plugin_cleanup.clone(),
        resource_leases.clone(),
        extension_session_cell.clone(),
        action_bridge_cell.clone(),
        providers.clone(),
    );
    let harness_resources = plugin_resources.clone();
    harness
        .events()
        .on_lifetime::<rpi_harness::events::RunEndEvent, _>(move |_| {
            let _ = &harness_resources;
        });
    install_extension_settlement_bridge(harness.events(), extension_session_cell.clone());
    let resource_seal = StartupSpan::start(Phase::ResourceSeal);
    if let Some(selected) = &resource_selection {
        harness
            .seal_resources(active)
            .map_err(|e| BuildError::HarnessCreate(e.to_string()))?;
        crate::resource_selection::attach(
            &harness,
            serde_json::json!({
                "version": 1,
                "hostId": uuid::Uuid::new_v4().to_string(),
                "host": {"name": crate::APP_NAME, "version": crate::VERSION, "pid": std::process::id()},
                "selection": selected.selection,
                "package": selected.package,
                "selectedSkills": selected.skills,
                "skillDiagnostics": [],
                "loadedExtensions": extension_session.loaded_paths().iter().map(|p| serde_json::json!({"identity": p.file_stem().and_then(|s| s.to_str()), "path": p})).collect::<Vec<_>>(),
                "instructions": selected.provenance(),
                "baseSystemPrompt": "native-default",
                "projectContext": "disabled",
                "resourceDiscovery": "disabled",
                "changes": "restart-required"
            }),
            selected.package_commands.clone(),
        );
        crate::resource_selection::get_resource_state(&harness)
            .await
            .map_err(BuildError::HarnessCreate)?;
        if selected.transition.is_some() {
            // Re-read persisted facts at commit, not merely the startup mirror.
            // The canonical OS writer claim acquired before registration is
            // retained by the host for the entire session lifetime.
            let meta = resolved_session.as_ref().ok_or_else(|| {
                BuildError::SessionOpen("transition session disappeared before commit".into())
            })?;
            if !harness.session().storage().writer_lease_held() {
                return Err(BuildError::SessionOpen(
                    "resource transition lost storage-level writer ownership".into(),
                ));
            }
            let facts =
                rpi_harness::session::jsonl::JsonlSessionStorage::read_resource_transition_facts(
                    session_fs(&session_root_of(&meta.path), cwd)?,
                    &meta.path,
                    Arc::new(SystemClock),
                    Arc::new(DefaultIdGenerator::new()),
                )
                .await
                .map_err(|e| BuildError::SessionOpen(e.to_string()))?;
            crate::resource_selection::validate_session_binding(&facts.values, Some(selected))
                .map_err(BuildError::SessionOpen)?;
            let mirror = rpi_harness::session::SessionValues::load(harness.session())
                .await
                .map_err(|e| BuildError::SessionOpen(e.to_string()))?;
            if crate::resource_selection::binding_state(&mirror)
                != crate::resource_selection::binding_state(&facts.values)
            {
                return Err(BuildError::SessionOpen(
                    "resource binding changed before commit".into(),
                ));
            }
        }
        crate::resource_selection::bind_inventory(&harness, selected)
            .await
            .map_err(BuildError::SessionOpen)?;
    }
    resource_seal.finish();
    // Publish only after exact resources have been sealed and validated.
    crate::extensions_actions::HarnessActionHost::set_harness(
        &harness_cell,
        Arc::new(harness.clone()),
    );
    register_file_io_router(&harness, &file_io);

    // ---- Durable operation recovery (runtime layer) ----
    // A previous process can die between `operation_started` and
    // `operation_finished`, leaving the lane with an orphaned operation. Sweep
    // every lane, surface what was found, and emit `run_start`/`run_end`
    // (aborted) pairs so a TUI that already attached sees the settle. This is
    // read-only: nothing is mutated here, so a failed sweep cannot corrupt the
    // log. A clean session (the common case) reports no findings.
    {
        let recovery_sweep = StartupSpan::start(Phase::RecoverySweep);
        let runtime = rpi_harness::runtime::SessionRuntime::new(harness.session().clone());
        match rpi_harness::runtime::recover_all_lanes(&runtime).await {
            Ok(reports) => {
                for (lane, report) in reports {
                    if report.is_clean() {
                        continue;
                    }
                    if report.is_corrupt() {
                        eprintln!(
                            "warning: session lane '{lane}' is corrupt ({} open operations); \
                             refusing to auto-repair — inspect the session file",
                            report.open_operations.len()
                        );
                        continue;
                    }
                    for decision in runtime.reconcile(&report) {
                        if let rpi_harness::runtime::RecoveryDecision::Abort { run_id } = decision {
                            if args.verbose {
                                eprintln!(
                                    "recovered interrupted run {run_id} on lane '{lane}' (aborted)"
                                );
                            }
                        }
                    }
                    runtime.emit_recovery_events(harness.events(), &report);
                }
            }
            Err(e) => {
                if args.verbose {
                    eprintln!("warning: session recovery sweep failed: {e}");
                }
            }
        }
        recovery_sweep.finish();
    }

    // ---- B5d: assemble the ReloadContext the TUI holds ----
    // Every field is cheap to clone (Arc / Vec / args Clone). The cells own the
    // live session + bridge so `/reload` can swap them; the harness itself is
    // NOT held here (the TUI already owns a `&AgentHarness` / clone at the call
    // site — passing it into `reload_extension_resources` keeps this structfree
    // of a harness back-reference so it can be `Clone` into the reload callback).
    // Retain the resolved root in the existing args snapshot so reload never
    // reselects it from mutable settings or environment variables.
    let mut reload_args = args.clone();
    reload_args.session_dir = Some(session_dir);
    let reload_context = ReloadContext {
        plugin_cleanup,
        plugin_resources,
        host_plugin_images,
        action_host,
        extension_session: extension_session_cell,
        durable_binding,
        action_bridge: action_bridge_cell,
        tool_context,
        file_io,
        execution_env: Arc::new(std::sync::Mutex::new(env)),
        catalog: Arc::new(std::sync::RwLock::new(catalog)),
        providers,
        runtime: runtime.clone(),
        cwd: cwd.to_path_buf(),
        project_trusted,
        discovered_theme_paths: Arc::new(std::sync::Mutex::new(discovered.theme_paths.clone())),
        args: reload_args,
        home: home.clone(),
        resolved_model: resolved.model.clone(),
        broadcast: broadcast_for_context,
        mailbox: reload_mailbox,
        ui_dialog: ui_dialog_mailbox,
        ext_status: ext_status_mailbox,
        editor_text: editor_text_mailbox,
        dev_extension: None,
        startup_notices: Vec::new(),
    };

    Ok((harness, event_rx, reload_context))
}

/// Project authoritative harness termination, not per-attempt AgentEnd, to
/// plugins. The bus owns this listener; its session cell follows reloads and
/// retains callback libraries, while the action host binds the harness weakly.
fn install_extension_settlement_bridge(
    events: &rpi_harness::events::HarnessEventBus,
    sessions: ExtensionSessionCell,
) {
    events.on_lifetime::<rpi_harness::events::RunEndEvent, _>(move |event| {
        if event.lane != "main" {
            return;
        }
        let session = sessions.lock().unwrap().clone();
        if let Some(snapshot) = session.snapshot_arc() {
            rpi_extensions::dispatch_empty_event(&snapshot, rpi_plugin_sdk::EventTag::AgentSettled);
        }
    });
}

/// Resolve the current plugin session for each call rather than keeping a
/// startup snapshot. A clone retains its libraries while approval is pending.
fn extension_tool_call_hook(
    sessions: ExtensionSessionCell,
    ui_dialog: rpi_extensions::UiDialogMailbox,
) -> rpi_agent::BeforeToolCall {
    Arc::new(move |ctx: rpi_agent::BeforeToolCallContext<'_>, signal| {
        let session = sessions
            .lock()
            .map(|session| session.clone())
            .map_err(|_| ());
        let ui_dialog = ui_dialog.clone();
        let tool_call_id = ctx.tool_call.id.clone();
        let tool_name = ctx.tool_call.name.clone();
        let params = ctx.args.clone();
        Box::pin(async move {
            let reason = match session {
                Ok(session) => {
                    let vetoed = rpi_extensions::dispatch_tool_call_event(
                        &session,
                        &tool_call_id,
                        &tool_name,
                        &params,
                        &signal,
                        &ui_dialog,
                    )
                    .await;
                    match vetoed {
                        Some(reason) => Some(
                            veto_reason_via_transforms(
                                &session,
                                &tool_call_id,
                                &tool_name,
                                &params,
                                reason,
                            )
                            .await,
                        ),
                        None => None,
                    }
                }
                Err(_) => Some("extension approval session is unavailable".to_string()),
            };
            reason.map(|reason| rpi_agent::BeforeToolCallResult {
                block: true,
                reason: Some(reason),
                terminate: false,
                args: None,
            })
        })
    })
}

/// The text that replaces a tool result when the `tool_result` transforms
/// could not run. A plugin may use the transforms to remove values the model
/// must not see, so the host fails closed instead of passing the result on.
const TOOL_RESULT_WITHHELD: &str =
    "[tool result withheld: the extension tool_result transforms could not run]";

/// Run the plugin `tool_result` transforms over one result on a blocking
/// thread. `None` means no transform is registered. When a transform ran, an
/// unchanged result is still returned so the caller can distinguish it from a
/// skipped dispatch.
async fn run_tool_result_transforms(
    session: &ExtensionSession,
    tool_call_id: String,
    tool_name: String,
    input: serde_json::Value,
    result: rpi_agent::AgentToolResult,
    is_error: bool,
) -> Option<rpi_agent::AgentToolResult> {
    let snapshot = session.snapshot_arc()?;
    if snapshot.tool_result().is_empty() {
        return None;
    }
    let keepalive = session.keepalive();
    let withheld = rpi_agent::AgentToolResult::error_text(TOOL_RESULT_WITHHELD);
    let transformed = tokio::task::spawn_blocking(move || {
        // A started blocking callback outlives a dropped awaiter: keep the
        // plugin libraries loaded until every handler has returned.
        let _keepalive = keepalive;
        if !snapshot.is_active() {
            return rpi_agent::AgentToolResult::error_text(TOOL_RESULT_WITHHELD);
        }
        match rpi_extensions::emit_tool_result_with_status(
            &tool_call_id,
            &tool_name,
            &input,
            &result,
            is_error,
            &snapshot,
        ) {
            Ok(Some(changed)) => changed,
            Ok(None) => result,
            // A concurrent /reload invalidated the snapshot before the
            // blocking callback could dispatch. Never pass the unchecked
            // output to the model: it may still contain secrets that a
            // plugin's transform was supposed to remove.
            Err(()) => rpi_agent::AgentToolResult::error_text(TOOL_RESULT_WITHHELD),
        }
    })
    .await;
    match transformed {
        Ok(changed) => Some(changed),
        Err(_) => Some(withheld),
    }
}

/// `after_tool_call` hook: pass every finished tool result, success or error
/// (a bash exit != 0 returns its output as an error result), and every fresh
/// immediate failure through the plugin `tool_result` transforms. Resolves the
/// session per call, like the tool-call hook, so it follows `/reload`; child
/// harnesses inherit it. A stale or unavailable session fails closed.
fn extension_tool_result_hook(sessions: ExtensionSessionCell) -> rpi_agent::AfterToolCall {
    Arc::new(move |ctx: rpi_agent::AfterToolCallContext<'_>, _signal| {
        let session = sessions.lock().map(|session| session.clone()).ok();
        let tool_call_id = ctx.tool_call.id.clone();
        let tool_name = ctx.tool_call.name.clone();
        let input = ctx.args.clone();
        let result = ctx.result.clone();
        let is_error = ctx.is_error;
        Box::pin(async move {
            let changed = match session {
                Some(session) => {
                    match run_tool_result_transforms(
                        &session,
                        tool_call_id,
                        tool_name,
                        input,
                        result,
                        is_error,
                    )
                    .await
                    {
                        Some(changed) => changed,
                        // No transform is registered: leave the tool's result
                        // untouched, including its usage and terminate fields.
                        None => return None,
                    }
                }
                // A poisoned session lock: withhold rather than pass unchecked.
                None => rpi_agent::AgentToolResult::error_text(TOOL_RESULT_WITHHELD),
            };
            Some(rpi_agent::AfterToolCallResult {
                content: Some(changed.content),
                details: Some(changed.details),
                ..Default::default()
            })
        })
    })
}

/// A vetoed call's reason, offered to the `tool_result` transforms as the text
/// of the blocked result (`isError: true`, `details: {"blocked": true}`). The
/// first non-empty text block of the changed result becomes the reason the
/// model reads, so the vetoing plugin can explain the block. With no change
/// the host's reason stays.
async fn veto_reason_via_transforms(
    session: &ExtensionSession,
    tool_call_id: &str,
    tool_name: &str,
    params: &serde_json::Value,
    reason: String,
) -> String {
    let mut blocked = rpi_agent::AgentToolResult::error_text(reason.clone());
    blocked.details = serde_json::json!({ "blocked": true });
    let changed = run_tool_result_transforms(
        session,
        tool_call_id.to_string(),
        tool_name.to_string(),
        params.clone(),
        blocked,
        true,
    )
    .await;
    changed
        .and_then(|result| {
            result.content.into_iter().find_map(|part| match part {
                rpi_agent::TextContentOrImage::Text(text) => {
                    (!text.text.trim().is_empty()).then_some(text.text)
                }
                _ => None,
            })
        })
        .unwrap_or(reason)
}

// ===========================================================================
// B5d — `/reload`: re-run extension + resource discovery into a LIVE harness
// ===========================================================================
//
// `/reload` (interactive TUI command, or a plugin's `runtime_action(Reload)`)
// re-runs everything `build` did around resources/extensions WITHOUT rebuilding
// the `AgentHarness` itself (rebuilding would tear down the session/lane/event
// wiring + the broadcast drain task the TUI owns). Instead it:
//
//  1. Builds a fresh `ExtensionSession` (re-load the cdylibs) over the same
//     dir set, with a FRESH `ActionBridge` (the old one is `invalidate`d so
//     in-flight plugin→host calls on the old bridge fail fast).
//  2. Fans `resources_discover(_, "reload")` over the fresh snapshot.
//  3. Re-runs the Part-A loaders (skills/prompts/context/SYSTEM.md/
//     APPEND_SYSTEM.md) with the discovered paths merged in — same precedence
//     + `--no-*` gates as startup.
//  4. Rebuilds the harness's live state via the B5d setters
//     (`set_system_prompt`/`set_resources`/`set_agent_emitter`/`set_models`/
//     `set_provider_hooks`/`set_tools`) so the NEXT run observes the reloaded
//     config (in-flight runs finish on the old `ConfigSnapshot`).
//  5. Swaps the cells (`ExtensionSession`, `ActionBridge`, harness action
//     host's harness cell stays — the harness is the same object) and drops
//     the old session + bridge (their keepalives unmap the old cdylibs; the
//     new session's keepalive holds the fresh mappings).
//
// The reload is a `rpi-cli` concern (NOT a harness op): `rpi-extensions`
// carries only the `ActionBridge` staleness flag + a `ReloadMailbox` `()` signal
// (no pi-cli `TuiMessage` type — leaf DAG preserved). The TUI owns the mailbox
// receiver + the actual reload routine; a plugin's
// `runtime_action(Reload)` signals the mailbox and returns `Ok(null)`
// immediately so the calling plugin's cdylib is NOT unmapped while its
// `runtime_action` frame is still on the stack (the self-unmapping race a
// synchronous plugin-initiated reload would have).
//
// `reload_extension_resources` is the shared routine both `/reload` (TUI) and
// a plugin's `runtime_action(Reload)` (via the mailbox) drive. It is `pub` so
// the TUI's main-loop handler + the mailbox-driven path call the same code.

/// The cell that holds the live `ExtensionSession` across a `/reload`. Cloned
/// into every site that needs the current session (the TUI, the reload
/// callback). On reload the old session is `replace`d out (its `active` flag
/// flipped) and the fresh one stored atomically. In-flight callbacks retain
/// the old keepalive until they return; callers never observe an empty
/// placeholder during the swap.
pub type ExtensionSessionCell = Arc<Mutex<ExtensionSession>>;

/// The cell that holds the live `ActionBridge` across a `/reload`. A plugin
/// stores the bridge's raw `user_data` pointer during `register`; on reload the
/// old bridge is `invalidate`d (in-flight calls fail fast) and the fresh one
/// `store`d. The fresh session's plugins are handed the fresh bridge pointer.
pub type ActionBridgeCell = Arc<Mutex<Option<Arc<rpi_extensions::ActionBridge>>>>;

/// Everything `/reload` needs to rebuild extension + resource state into a live
/// harness. Built once in [`build`] (alongside the harness) and held by the TUI
/// (cloned into the reload callback the bridge carries + the `/reload` command
/// handler). The harness itself is NOT held here — the TUI already owns a
/// `&AgentHarness` / a clone; passing it at the call site keeps this struct
/// free of a harness back-reference (so it can be `Clone` and moved into the
/// reload callback without borrowing the harness).
#[derive(Clone)]
pub struct ReloadContext {
    /// Non-owning evidence includes failed candidates and every reload generation.
    pub(crate) plugin_cleanup: Arc<crate::host::cli_cleanup::PluginCleanupLedger>,
    pub(crate) plugin_resources: Arc<crate::host::cli_resources::CliPluginResources>,
    host_plugin_images: Option<HostPluginImages>,
    /// Session-long action host and owner of native auxiliary tasks across reloads.
    pub(crate) action_host: Arc<crate::extensions_actions::HarnessActionHost>,
    /// One neutral router for all built-ins, including those reconstructed on reload.
    pub file_io: Arc<rpi_tools::file_io::FileIORouter>,
    /// The shell environment currently bound to the built-in tools.
    execution_env: Arc<std::sync::Mutex<Arc<OsExecutionEnv>>>,
    /// The live extension-session cell (swapped on reload).
    pub extension_session: ExtensionSessionCell,
    /// The process-lifetime durable-tool binding. Reloaded tool instances must
    /// keep the same weak harness binding as the context hook installed at startup.
    durable_binding: Arc<std::sync::OnceLock<rpi_harness::agent_harness::WeakAgentHarness>>,
    /// The session's plugin-tool context (`cwd` + session id), reused — not
    /// rebuilt — on reload so the rebuilt adapters keep serving the SAME
    /// session. A reload that made a fresh context would leave every plugin
    /// tool without a session id until the next launch.
    pub tool_context: rpi_extensions::ToolCallContext,
    /// The live action-bridge cell (swapped + old invalidated on reload).
    pub action_bridge: ActionBridgeCell,
    /// The extension status registry the TUI renders in its footer (`SetStatus`).
    /// Lives in the context (not the cell) so it survives a bridge swap.
    pub ext_status: rpi_extensions::ExtensionStatusMailbox,
    /// The extension editor-text queue the TUI drains into the prompt editor
    /// (`SetEditorText`, runtime action 19). Lives in the context (not the cell)
    /// so it survives a bridge swap — exactly like `ext_status`. A voice plugin
    /// writes a transcription here as a *draft*; the TUI applies it, starts the
    /// optional auto-send countdown, and submits through the normal path so the
    /// user bubble renders as usual.
    pub editor_text: rpi_extensions::EditorTextMailbox,
    /// Shared authenticated model catalog for runtime actions and the TUI.
    /// Provider-package reloads replace it together with the runtime bindings.
    pub catalog: Arc<std::sync::RwLock<Vec<rpi_ai::Model>>>,
    /// Current configured provider runtimes. Replaced after package reload so
    /// subsequent reloads cannot recover stale plugin snapshots.
    pub providers: Arc<std::sync::RwLock<Vec<Arc<dyn Provider>>>>,
    /// The ambient runtime handle (captured in `build`) — `PluggableProvider`
    /// and the fresh `ActionBridge` need a captured `Handle` to spawn from any
    /// thread.
    pub runtime: tokio::runtime::Handle,
    /// The cwd (for static resource-dir resolution + context-file walk).
    pub cwd: PathBuf,
    /// The project-trust decision captured before provider and session setup.
    /// Startup consumers reuse this value so extension code cannot change the
    /// effective policy by mutating the process cwd while it is loading.
    pub project_trusted: bool,
    /// Theme file paths contributed by extensions via `resources_discover`,
    /// shared so the TUI theme registry can merge them. Filled at startup,
    /// replaced on every `/reload` (paths are unattributed — the v1 divergence
    /// documented in `rpi-extensions::resources`).
    pub discovered_theme_paths: Arc<std::sync::Mutex<Vec<String>>>,
    /// The parsed args (cloned) — `--no-*`/`--tools`/`--exclude-tools`/
    /// `--extensions-dir`/`--no-extensions`/`--system-prompt`/etc all apply on
    /// reload exactly as at startup (a reload re-reads the same flags; it does
    /// not pick up argv changes mid-session, which is the right contract — pi's
    /// `/reload` re-runs discovery with the same config). `session_dir` holds
    /// the resolved startup root, including saved settings/environment defaults.
    pub args: Args,
    /// The session's agent home. `/reload` must re-read resources and settings
    /// from this value, never from a startup snapshot or the process home.
    pub home: crate::config::AgentHome,
    /// The resolved model + thinking level (the harness's active model stays
    /// unless `set_model` changed it; reload does not touch the model).
    pub resolved_model: rpi_ai::Model,
    /// The broadcast emitter the harness was built with. Reload rebuilds the
    /// `TeeEmitter` over the fresh `ExtensionEmitter` (the old tee's extension
    /// child is dropped, unsubscribing from the old registry). The broadcast
    /// half stays live the whole session (the TUI's drain task holds the
    /// receiver), so we keep a handle to re-wrap.
    pub broadcast: Arc<dyn rpi_agent::AgentEmitter>,
    /// The session-long reload mailbox (B5d). Build creates one, installs it on
    /// the initial `ActionBridge` via [`reload_callback_from_mailbox`], and hands
    /// a clone to the TUI. The TUI installs its `TuiMessage` sender so a plugin's
    /// `runtime_action(Reload)` signals the main loop — the reload routine reuses
    /// THIS mailbox (not a fresh default) when building the fresh bridge, so the
    /// bridge always carries the mailbox the TUI installed across reloads.
    pub mailbox: rpi_extensions::ReloadMailbox,
    /// Session-long UI-dialog mailbox (runtime action 17). The initial bridge
    /// carries it; the TUI attaches itself and polls `take_pending` from its key
    /// loop, and `/reload` reuses THIS mailbox when it builds the fresh bridge.
    /// A detached mailbox makes `ask_user` fail with "requires an interactive
    /// UI" (headless contract).
    pub ui_dialog: rpi_extensions::UiDialogMailbox,
    /// Active `rpi dev` extension builder. `/reload` rebuilds it before
    /// swapping plugin sessions; its watcher signals `mailbox` after a
    /// successful background build.
    pub dev_extension: Option<Arc<crate::dev_extension::DevExtension>>,
    /// One-line notices the host should show at startup (a session directory
    /// that fell back, an untrusted adopted directory). Filled by the CLI after
    /// the build and rendered as transcript notes in the TUI; headless modes
    /// print them to stderr. Kept as data — never `eprintln!`d from here, which
    /// would corrupt the alternate screen (issue #115).
    pub startup_notices: Vec<String>,
}

impl ReloadContext {
    pub(crate) fn shell_execution_env(&self) -> Arc<dyn rpi_tools::ExecutionEnv> {
        self.execution_env.lock().unwrap().clone()
    }

    pub(crate) fn session_dir(&self) -> PathBuf {
        // The fallback also supports contexts constructed by embedding hosts.
        self.args
            .session_dir
            .clone()
            .unwrap_or_else(|| configured_session_dir_for(&self.home, &self.args, &self.cwd))
    }
}

/// Dispatch a no-payload lifecycle event using the live extension-session cell.
///
/// This is the cell-based counterpart to [`dispatch_session_event_async`]. It
/// lets headless RPC tasks retain the live session without borrowing the larger
/// [`ReloadContext`]. The snapshot and keepalive are cloned before awaiting, so
/// a concurrent `/reload` neither invalidates the plugin function pointers
/// mid-dispatch nor keeps a swapped-out registry alive.
///
/// Each handler runs on a blocking thread with a per-event timeout
/// ([`rpi_extensions::lifecycle_timeout_for`]); a handler returning
/// [`rpi_plugin_sdk::EVENT_HANDLER_ABORT`] is reported as `Some(reason)`.
/// Returns `None` when no plugins are loaded, no handler subscribes, or the
/// registry is stale (a `/reload` swapped the session out).
pub async fn dispatch_session_event_from_cell(
    extension_session: &ExtensionSessionCell,
    tag: rpi_plugin_sdk::EventTag,
) -> Option<String> {
    let (snapshot, keepalive) = {
        // A poisoned cell must not panic the caller (the TUI loop dispatches
        // these events between UI actions): the session contents are only ever
        // replaced wholesale, so recovering the guard is safe.
        let session = extension_session
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        (session.snapshot_arc(), session.keepalive())
    };
    match snapshot {
        Some(snapshot) => rpi_extensions::dispatch_lifecycle_event(&snapshot, tag, keepalive).await,
        None => None,
    }
}

/// Dispatch a no-payload lifecycle event through the current reload context.
///
/// Resolves the **current** extension session from the reload cell so a
/// `/reload`-swapped session is honored. The caller decides what a veto means:
/// a `BeforeTuiStart` veto aborts startup (never enter the TUI);
/// `SessionStart`/`SessionShutdown` and the session-tree events dispatched by
/// the interactive TUI and RPC paths are advisory — the host logs the reason
/// and continues.
pub async fn dispatch_session_event_async(
    reload_context: &ReloadContext,
    tag: rpi_plugin_sdk::EventTag,
) -> Option<String> {
    dispatch_session_event_from_cell(&reload_context.extension_session, tag).await
}

/// Join plugin teardown before unloading modules. A detached timed-out handler
/// could still execute code in the old DLL, so it cannot safely permit a swap.
async fn shutdown_extensions_for_reload(
    snapshot: Option<Arc<rpi_extensions::RegistrySnapshot>>,
    keepalive: Arc<rpi_extensions::PluginKeepalive>,
) -> Result<(), String> {
    if let Some(snapshot) = snapshot {
        tokio::task::spawn_blocking(move || {
            let _keepalive = keepalive;
            rpi_extensions::dispatch_empty_event(
                &snapshot,
                rpi_plugin_sdk::EventTag::SessionShutdown,
            );
        })
        .await
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// The outcome of a reload: a human-readable status line for the transcript
/// (counts of what reloaded), and whether any load diagnostics appeared.
pub struct ReloadOutcome {
    /// One-line summary for the transcript note (e.g. "Reloaded 2 plugin(s),
    /// 5 skill(s), 1 prompt(s).").
    pub summary: String,
    /// True iff at least one extension load warning fired (ABI mismatch / skip).
    pub had_warnings: bool,
    /// Formatted diagnostic lines (extension / package / skill / prompt-template warnings)
    /// that the caller should surface in its UI. Kept out of `eprintln!`
    /// because the TUI owns the terminal: direct stderr writes during a run
    /// would corrupt the alternate-screen input row.
    pub details: Vec<String>,
    /// True iff the reload itself failed hard (e.g. the extension build or
    /// settings reload errored) and the previous resources were kept. Soft
    /// diagnostics (skill shadowing, name validation) do not set this.
    pub had_errors: bool,
    /// The project-trust policy this reload actually resolved and applied.
    /// `None` when the reload failed hard and kept the previous resources, so
    /// consumers (e.g. theme discovery) should stay on the snapshot they
    /// already match instead of re-reading a stale startup bool.
    pub project_trusted: Option<bool>,
}

struct PreparedReloadInputs {
    extension_dirs: Vec<PathBuf>,
    skill_base_dirs: Vec<PathBuf>,
    prompt_base_dirs: Vec<PathBuf>,
}

/// Append the resource sources that are specific to a reload after the
/// conventional project/global directories. Keep this order aligned with the
/// initial build: explicit CLI paths must remain available after `/reload`,
/// while discovered and package resources retain their lower precedence.
fn append_reload_resource_paths(
    mut paths: Vec<PathBuf>,
    explicit: &[PathBuf],
    discovered: &[String],
    js_paths: &[PathBuf],
    package_paths: &[PathBuf],
) -> Vec<PathBuf> {
    paths.extend(explicit.iter().cloned());
    paths.extend(discovered.iter().map(PathBuf::from));
    paths.extend(js_paths.iter().cloned());
    paths.extend(package_paths.iter().cloned());
    paths
}

/// Re-run extension + resource discovery and push the rebuilt state into the
/// live `harness` via the B5d setters. The old `ExtensionSession` +
/// `ActionBridge` are invalidated + swapped in [`ReloadContext`]'s cells. This
/// is the single routine both `/reload` (TUI) and a plugin's
/// `runtime_action(Reload)` drive (the latter via the mailbox signal).
///
/// Returns a [`ReloadOutcome`] for the transcript. Best-effort: a failure in
/// one channel (e.g. a plugin that fails to reload) does not abort the others —
/// the reload completes with whatever loaded, mirroring pi's per-plugin
/// skip-on-error. A hard failure (e.g. the harness is closed) surfaces as an
/// error summary.
pub async fn reload_extension_resources(
    harness: &AgentHarness,
    ctx: &ReloadContext,
) -> ReloadOutcome {
    reload_extension_resources_inner(harness, ctx, || {}).await
}

async fn reload_extension_resources_inner<F>(
    harness: &AgentHarness,
    ctx: &ReloadContext,
    after_prepare: F,
) -> ReloadOutcome
where
    F: FnOnce() + Send,
{
    if harness.has_exact_resources()
        || ctx.args.resource_config.is_some()
        || ctx.args.resource_transition.is_some()
    {
        return ReloadOutcome {
            summary:
                "Exact resource selection is restart-required; reload/dev hot apply unsupported"
                    .into(),
            had_warnings: true,
            details: Vec::new(),
            had_errors: true,
            project_trusted: None,
        };
    }
    // Fence the whole candidate preparation, including dev builds and rejected
    // candidates; cleanup must not seal receipts while any reload can still load.
    let Some(reload_permit) = ctx.plugin_resources.begin_reload().await else {
        return ReloadOutcome {
            summary: "Session resources are retiring; reload rejected".into(),
            had_warnings: true,
            details: Vec::new(),
            had_errors: true,
            project_trusted: None,
        };
    };
    // Resolve the arguments once for this reload. `rpi dev` may append its
    // freshly staged extension directory; every subsequent loader and policy
    // decision must observe that same effective set rather than falling back
    // to the pre-dev snapshot held in `ctx.args`.
    let mut effective_args = ctx.args.clone();
    if let Some(dev) = &ctx.dev_extension {
        if let Err(error) = dev
            .rebuild()
            .and_then(|_| dev.apply_to_args(&mut effective_args))
        {
            return ReloadOutcome {
                summary: format!(
                    "Extension build failed for {}: {error}. Keeping the currently loaded version.",
                    dev.package_name()
                ),
                had_warnings: true,
                details: Vec::new(),
                had_errors: true,
                project_trusted: None,
            };
        }
    }
    let cwd_str = ctx.cwd.to_string_lossy().to_string();
    let project_trusted = resolve_project_trust_for(&ctx.home, &effective_args, &ctx.cwd);
    if !project_trusted {
        ctx.tool_context.set_project_resources_allowed(false);
    }
    let prepared =
        match prepare_reload_inputs_for(&ctx.home, &effective_args, &ctx.cwd, project_trusted) {
            Ok(prepared) => prepared,
            Err(error) => {
                return ReloadOutcome {
                    summary: format!(
                        "Settings reload failed: {error}. Keeping the currently loaded resources."
                    ),
                    had_warnings: true,
                    details: Vec::new(),
                    had_errors: true,
                    project_trusted: None,
                };
            }
        };
    let env = Arc::new(execution_env(&ctx.home, &ctx.cwd));
    after_prepare();
    let PreparedReloadInputs {
        extension_dirs,
        skill_base_dirs,
        prompt_base_dirs,
    } = prepared;
    let mut warnings = false;

    // ---- 1. Build a fresh ActionBridge + ExtensionSession ----
    let old_bridge = ctx.action_bridge.lock().unwrap().clone();
    let reload_cb = rpi_extensions::reload_callback_from_mailbox(ctx.mailbox.clone());
    let fresh_bridge = rpi_extensions::ActionBridge::with_reload_and_ui(
        ctx.runtime.clone(),
        ctx.action_host.clone(),
        reload_cb,
        ctx.ui_dialog.clone(),
        ctx.ext_status.clone(),
        ctx.editor_text.clone(),
    );
    if ctx.host_plugin_images.is_some() {
        fresh_bridge.disable_stdio_claims();
    }

    let diagnostics =
        crate::host::cli_cleanup::PluginLoadDiagnostics::new(ctx.plugin_cleanup.clone());
    let extension_session = if effective_args.no_extensions {
        rpi_extensions::ExtensionSession::none()
    } else {
        let load = || {
            load_extensions_from_dirs(
                &ctx.home,
                &effective_args,
                &extension_dirs,
                Some(Arc::clone(&fresh_bridge)),
                Some(reload_permit.host_guard()),
                diagnostics.clone(),
                ctx.host_plugin_images.as_ref(),
            )
        };
        if ctx.host_plugin_images.is_some() {
            tokio::task::block_in_place(load)
        } else {
            load()
        }
    };
    if effective_args.native_durable {
        if let Err(error) = validate_durable_extensions(&extension_session) {
            return ReloadOutcome {
                summary: "Reload rejected because an extension conflicts with native durable"
                    .into(),
                had_warnings: true,
                details: vec![error],
                had_errors: true,
                project_trusted: None,
            };
        }
    }
    if extension_session.is_empty() && !effective_args.no_extensions {
        // The fresh session may be empty if no cdylibs are present — not a
        // warning per se, but note it.
    }
    if effective_args.verbose {
        if let Some(s) = extension_session.summary() {
            eprintln!("reload: {s}");
        }
        report_deferred_renderers(&extension_session);
    }

    let has_package_providers = |session: &ExtensionSession| {
        session.snapshot().is_some_and(|snapshot| {
            snapshot
                .providers()
                .iter()
                .any(|provider| snapshot.provider_manifest(&provider.provider_id).is_some())
        })
    };
    let packaged = has_package_providers(&extension_session)
        || has_package_providers(&ctx.extension_session.lock().unwrap());
    let refreshed = if packaged {
        let mut args = effective_args.clone();
        if let Ok(current) = harness.lane("main").get_model().await {
            let was_package = ctx
                .extension_session
                .lock()
                .unwrap()
                .snapshot()
                .is_some_and(|snapshot| snapshot.provider_manifest(&current.provider).is_some());
            let has_replacement = extension_session.snapshot().is_some_and(|snapshot| {
                snapshot
                    .providers()
                    .iter()
                    .any(|provider| provider.provider_id == current.provider)
            });
            if was_package && !has_replacement {
                return ReloadOutcome {
                    summary: "Reload failed while resolving provider packages".into(),
                    had_warnings: true,
                    details: vec![format!(
                        "active provider package '{}' is no longer loaded",
                        current.provider
                    )],
                    had_errors: true,
                    project_trusted: None,
                };
            }
            args.provider = Some(current.provider.clone());
            args.model = Some(current.id);
            if current.provider != ctx.resolved_model.provider {
                args.api_key = None;
                args.base_url = None;
            }
        }
        match crate::provider::resolve_with_extensions(
            &ctx.home,
            &args,
            &ctx.cwd,
            ctx.project_trusted,
            &extension_session,
        ) {
            Ok(resolved) => Some(resolved),
            Err(error) => {
                return ReloadOutcome {
                    summary: "Reload failed while resolving provider packages".into(),
                    had_warnings: true,
                    details: vec![error.to_string()],
                    had_errors: true,
                    project_trusted: None,
                };
            }
        }
    } else {
        None
    };

    // Candidate loading and provider resolution above are not yet published to
    // the live session. Do not tell existing extensions that their session is
    // shutting down until every rejectable preparation step has
    // succeeded; otherwise a rejected candidate would leave the old registry
    // live after it had already received SessionShutdown. Candidate DLLs remain
    // held by `extension_session`, so the old module is not unloaded before its
    // shutdown handlers have joined.
    let (shutdown_snapshot, shutdown_keepalive) = {
        let session = ctx.extension_session.lock().unwrap();
        (session.snapshot_arc(), session.keepalive())
    };
    if let Err(reason) = shutdown_extensions_for_reload(shutdown_snapshot, shutdown_keepalive).await
    {
        return ReloadOutcome {
            summary: "Reload failed during extension shutdown".into(),
            had_warnings: true,
            details: vec![reason],
            had_errors: true,
            project_trusted: None,
        };
    }

    // ---- 2. Invalidate the old session + bridge BEFORE the swap ----
    // The old registry's `active` flag flips false so any in-flight
    // `emit_resources_discover`/event dispatch on the old snapshot no-ops; the
    // old bridge's flag flips false so in-flight `runtime_action` calls parked
    // on the old `user_data` hit the staleness guard. Invalidate under the
    // session lock before exposing the replacement to approval callbacks.
    //
    // Swap directly to the fresh session under the same lock that approvals
    // use. A temporary empty session would let a concurrent call bypass its gate.
    // In-flight approvals retain their old session until their callback exits;
    // its staleness flag prevents them from authorizing after this swap.
    let old_session = {
        let mut session_guard = ctx.extension_session.lock().unwrap();
        let old_session = std::mem::replace(&mut *session_guard, extension_session.clone());
        if let Some(old_snap) = old_session.snapshot_arc() {
            // `invalidate` is on the registry, but the snapshot shares the flag —
            // flipping the snapshot's flag invalidates the registry too (same Arc).
            // `RegistrySnapshot` exposes `active_flag()` for this.
            old_snap.active_flag().store(false, Ordering::SeqCst);
        }
        old_session
    };
    if let Some(old_b) = old_bridge {
        old_b.invalidate();
    }
    // Shutdown callbacks see stale host actions and run outside session locks.
    old_session.begin_shutdown();

    // The session was swapped atomically above; expose its matching bridge.
    *ctx.action_bridge.lock().unwrap() = Some(Arc::clone(&fresh_bridge));
    // Republish the registry so `ListCommands` reflects the commands the reload
    // just discovered, including an empty registry when plugins were removed.
    ctx.action_host
        .publish_registry_impl(extension_session.snapshot_arc());

    // ---- 3. resources_discover ("reload") over the fresh snapshot ----
    let discovered = extension_session
        .snapshot_arc()
        .map(|snap| rpi_extensions::emit_resources_discover(&cwd_str, "reload", &snap))
        .unwrap_or_default();
    // Publish the fresh theme paths so the TUI registry rebuild sees the same
    // set the skill/prompt loaders just consumed.
    if let Ok(mut guard) = ctx.discovered_theme_paths.lock() {
        *guard = discovered.theme_paths.clone();
    }

    // ---- 4. Re-run the Part-A loaders (same precedence + --no-* gates) ----
    let env_dyn: Arc<dyn rpi_tools::ExecutionEnv> = env.clone();

    let mut skills: Vec<rpi_harness::types::Skill> = Vec::new();
    let mut skill_diags: Vec<rpi_harness::skills::SkillDiagnostic> = Vec::new();
    let mut resource_diags: Vec<rpi_harness::diagnostics::ResourceDiagnostic> = Vec::new();
    if !effective_args.no_skills {
        // JS discovery is backed by the session-long lazy Node host. Until
        // that host is swapped as part of a future full JS reload, preserve
        // the paths it contributed at startup across `/reload`.
        let js_paths: &[PathBuf] = &[];
        let package_paths: &[PathBuf] = &[];
        let dirs = append_reload_resource_paths(
            skill_base_dirs,
            &effective_args.skill,
            &discovered.skill_paths,
            js_paths,
            package_paths,
        );
        let result = load_skills_with_precedence(&env_dyn, &dirs).await;
        skills = result.skills;
        skill_diags = result.diagnostics;
        resource_diags.extend(result.resource_diagnostics);
    }

    let mut prompt_templates: Vec<rpi_harness::types::PromptTemplate> = Vec::new();
    let mut prompt_diags: Vec<rpi_harness::prompt_templates::PromptTemplateDiagnostic> = Vec::new();
    if !effective_args.no_prompt_templates {
        let js_paths: &[PathBuf] = &[];
        let package_paths: &[PathBuf] = &[];
        let dirs = append_reload_resource_paths(
            prompt_base_dirs,
            &effective_args.prompt_template,
            &discovered.prompt_paths,
            js_paths,
            package_paths,
        );
        let result = load_prompt_templates_with_precedence(&env_dyn, &dirs).await;
        prompt_templates = result.prompt_templates;
        prompt_diags = result.diagnostics;
        resource_diags.extend(result.resource_diagnostics);
    }

    let context_files = if effective_args.no_context_files || !project_trusted {
        Vec::new()
    } else {
        let agent_dir = ctx.home.root().ok();
        let agent_dir_path = agent_dir.unwrap_or_else(|| ctx.cwd.clone());
        load_project_context_files(&env_dyn, &ctx.cwd, &agent_dir_path).await
    };
    let context_block = format_project_context(&context_files);

    let mut details = diagnostics.take();
    warnings |= !details.is_empty();
    if let Some(resolved) = &refreshed {
        warnings |= !resolved.compat_warnings.is_empty();
        details.extend(
            resolved
                .compat_warnings
                .iter()
                .map(|warning| format!("warning: models.json: {warning}")),
        );
    }
    if !skill_diags.is_empty() || !prompt_diags.is_empty() || !resource_diags.is_empty() {
        warnings = true;
        // Collect formatted diagnostics for the caller to surface in its UI
        // instead of writing to stderr directly: the TUI owns the terminal,
        // and a raw `eprintln!` during a run would scribble over the
        // alternate-screen input row.
        for d in &skill_diags {
            details.push(format!(
                "warning: skill {} ({}): {}",
                d.path,
                d.code.as_str(),
                d.message
            ));
        }
        for d in &prompt_diags {
            details.push(format!(
                "warning: prompt template {} ({}): {}",
                d.path,
                d.code.as_str(),
                d.message
            ));
        }
        // Structured collisions: winner (kept) · loser (shadowed).
        for d in &resource_diags {
            if let rpi_harness::diagnostics::ResourceDiagnostic::Collision(c) = d {
                details.push(format!(
                    "warning: {} name \"{}\" collision: keeping {} (shadowed {})",
                    c.resource_type.as_str(),
                    c.name,
                    c.winner_path,
                    c.loser_path
                ));
            }
        }
    }

    // ---- Re-compose the system prompt (same precedence as build) ----
    // Same working-state wording rule as `build`; a mid-session `/model` switch
    // re-composes the prompt on the next reload, which is the same staleness the
    // rest of this path already has (provider resolution is a startup concern).
    // Re-merge extension tools (a reloaded plugin may have added/removed a
    // tool). The built-in set is rebuilt from scratch + extension tools merged
    // on top, mirroring `build`. Built before the
    // prompt so the prompt lists exactly the active tools.
    let mut_env: Arc<dyn rpi_tools::MutatingEnv> = env.clone();
    let tool_ctx = rpi_tools::ExecutionToolContext::new(env_dyn.clone(), Some(mut_env))
        .with_file_io(ctx.file_io.clone());
    // Reuse the binding installed in the durable context hook at startup;
    // constructing a fresh OnceLock here would register a durable tool that
    // can never resolve its owning harness.
    let mut tools = build_tools_bound(
        &ctx.home,
        &tool_ctx,
        &effective_args,
        ctx.durable_binding.clone(),
    );
    merge_extension_tools(
        &mut tools,
        &extension_session,
        &effective_args,
        &ctx.tool_context,
    );
    let mut active = active_tool_names(&tools, &effective_args);
    active = filter_active_tool_names(active, &effective_args);
    let prompt_tools = active.clone();
    let prompt_metadata = extension_tool_prompt_metadata(&extension_session);
    let prior_reasoning_replayed = rpi_ai::model::prior_reasoning_is_replayed(&ctx.resolved_model);
    let default_prompt = || {
        default_system_prompt_with_tool_prompts(
            &cwd_str,
            prior_reasoning_replayed,
            &prompt_tools,
            &prompt_metadata,
        )
    };
    let mut context_paths = Vec::new();
    let base_prompt = match effective_args.system_prompt.as_deref() {
        Some(explicit) => resolve_prompt_input(explicit, &mut context_paths),
        None if project_trusted => match ctx.home.discover_system_prompt_file(&ctx.cwd, true) {
            Some(path) => {
                read_prompt_source(&path, &mut context_paths).unwrap_or_else(default_prompt)
            }
            None => default_prompt(),
        },
        None => default_prompt(),
    };
    let mut append_texts: Vec<String> = Vec::new();
    for extra in &effective_args.append_system_prompt {
        append_texts.push(resolve_prompt_input(extra, &mut context_paths));
    }
    if effective_args.append_system_prompt.is_empty() {
        if let Some(path) = project_trusted
            .then(|| ctx.home.discover_append_system_prompt_file(&ctx.cwd))
            .flatten()
        {
            if let Some(text) = read_prompt_source(&path, &mut context_paths) {
                append_texts.push(text);
            }
        }
    }
    context_paths.extend(
        context_files
            .iter()
            .map(|file| file.path.to_string_lossy().into_owned()),
    );
    let append_join = if append_texts.is_empty() {
        None
    } else {
        Some(append_texts.join("\n\n"))
    };
    let system_prompt = compose_system_prompt(
        Some(&base_prompt),
        &[],
        if context_block.is_empty() {
            None
        } else {
            Some(&context_block)
        },
        append_join.as_deref(),
    );

    // ---- Rebuild the emitter (TeeEmitter over fresh ExtensionEmitter) ----
    let emitter: Arc<dyn rpi_agent::AgentEmitter> = match extension_session.snapshot_arc() {
        Some(snapshot) => {
            let ext = ExtensionEmitter::new(snapshot, extension_session.keepalive());
            Arc::new(TeeEmitter::new(vec![ctx.broadcast.clone(), Arc::new(ext)]))
        }
        None => ctx.broadcast.clone(),
    };

    // ---- 5. Push the rebuilt state into the live harness via the B5d setters ----
    let resources = AgentHarnessResources {
        context_files: context_paths,
        skills: if skills.is_empty() {
            None
        } else {
            Some(skills.clone())
        },
        prompt_templates: if prompt_templates.is_empty() {
            None
        } else {
            Some(prompt_templates.clone())
        },
    };
    let _ = harness.set_system_prompt(Some(system_prompt)).await;
    let _ = harness.set_resources(resources).await;
    let _ = harness.set_agent_emitter(Some(emitter)).await;
    let _ = harness
        .set_models(build_models_with_extensions_for_reload(
            &refreshed
                .as_ref()
                .map(|resolved| resolved.providers.clone())
                .unwrap_or_else(|| {
                    ctx.providers
                        .read()
                        .unwrap_or_else(|error| error.into_inner())
                        .clone()
                }),
            &extension_session,
            ctx.runtime.clone(),
        ))
        .await;
    let _ = harness
        .set_provider_hooks(
            rpi_extensions::ExtensionProviderHooks::from_session(&extension_session)
                .map(|h| Arc::new(h) as Arc<dyn rpi_ai::ProviderHooks>),
        )
        .await;

    if let Some(resolved) = &refreshed {
        *ctx.providers
            .write()
            .unwrap_or_else(|error| error.into_inner()) = resolved.providers.clone();
        let catalog = crate::provider::authenticated_catalog(resolved);
        ctx.action_host.set_catalog(catalog.clone());
        *ctx.catalog
            .write()
            .unwrap_or_else(|error| error.into_inner()) = catalog;
        // Refresh the public descriptor. Credentials remain in the newly bound
        // provider instances installed above and never enter the lane model.
        let _ = harness.lane("main").set_model(resolved.model.clone()).await;
    }

    ctx.tool_context
        .set_project_resources_allowed(project_trusted);
    if harness.set_tools(tools, Some(active)).await.is_ok() {
        *ctx.execution_env.lock().unwrap() = env;
    }

    let summary = format!(
        "Reloaded {} plugin(s), {} skill(s), {} prompt(s).",
        extension_session.loaded_paths().len(),
        skills.len(),
        prompt_templates.len(),
    );
    ReloadOutcome {
        summary,
        had_warnings: warnings,
        details,
        // Reload completed; any diagnostics here are soft (shadowing / name
        // validation / skipped optional resources), not hard failures.
        had_errors: false,
        project_trusted: Some(project_trusted),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReloadSettingsFields {
    skill_dirs: Option<Vec<String>>,
    prompt_dirs: Option<Vec<String>>,
    extension_dirs: Option<Vec<String>>,
}

impl From<crate::settings::Settings> for ReloadSettingsFields {
    fn from(settings: crate::settings::Settings) -> Self {
        Self {
            skill_dirs: settings.skill_dirs,
            prompt_dirs: settings.prompt_dirs,
            extension_dirs: settings.extension_dirs,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReloadSettingsSnapshot {
    global: ReloadSettingsFields,
    project: Option<ReloadSettingsFields>,
}

fn reload_reads_settings(args: &Args) -> bool {
    !args.dev_local_only && (!args.no_extensions || !args.no_skills || !args.no_prompt_templates)
}

/// Strictly read the settings fields consumed while preparing a reload. The
/// snapshot intentionally excludes UI/model fields that `/reload` does not
/// use, so an unrelated settings save does not invalidate the operation.
fn load_reload_settings_snapshot(
    home: &crate::config::AgentHome,
    args: &Args,
    cwd: &Path,
    project_trusted: bool,
) -> Result<Option<ReloadSettingsSnapshot>, String> {
    if !reload_reads_settings(args) {
        return Ok(None);
    }
    let global = home
        .settings()
        .map_err(|error| format!("could not load global settings: {error}"))?
        .into();
    let project = if project_trusted {
        crate::settings::load_active_project_settings(cwd)
            .map_err(|error| format!("could not load project settings: {error}"))?
            .map(|(_, settings)| settings.into())
    } else {
        None
    };
    Ok(Some(ReloadSettingsSnapshot { global, project }))
}

/// Build the execution environment rooted at `cwd` using the agent home's
/// `shellPath`. rpi-tools validates the configured path before spawning. On
/// Windows, it checks `RPI_BASH_PATH` before discovery when the setting is unset.
fn execution_env(home: &crate::config::AgentHome, cwd: &Path) -> OsExecutionEnv {
    let mut env = OsExecutionEnv::with_cwd(cwd.to_path_buf());
    match home.settings() {
        Ok(settings) => {
            if let Some(shell) = settings.shell_path.as_deref().map(str::trim) {
                if !shell.is_empty() {
                    env = env.with_shell_path(PathBuf::from(shell));
                }
            }
        }
        // Missing settings are `Ok(default)`; a broken file must still be
        // visible, but it should not stop the session from starting.
        Err(error) => tracing::warn!("settings unavailable; shellPath not applied: {error}"),
    }
    env
}

/// Validate every settings document that this reload will consume before
/// replacing any live extension, bridge, or harness resource.
#[cfg(test)]
fn validate_settings_for_reload(
    args: &Args,
    cwd: &Path,
    project_trusted: bool,
) -> Result<(), String> {
    load_reload_settings_snapshot(
        &crate::config::AgentHome::process(),
        args,
        cwd,
        project_trusted,
    )
    .map(|_| ())
}

fn prepare_reload_inputs_for(
    home: &crate::config::AgentHome,
    args: &Args,
    cwd: &Path,
    project_trusted: bool,
) -> Result<PreparedReloadInputs, String> {
    prepare_reload_inputs_inner_for(home, args, cwd, project_trusted, || {})
}

#[cfg(test)]
fn prepare_reload_inputs_inner<F>(
    args: &Args,
    cwd: &Path,
    project_trusted: bool,
    before_verify: F,
) -> Result<PreparedReloadInputs, String>
where
    F: FnOnce(),
{
    prepare_reload_inputs_inner_for(
        &crate::config::AgentHome::process(),
        args,
        cwd,
        project_trusted,
        before_verify,
    )
}

fn prepare_reload_inputs_inner_for<F>(
    home: &crate::config::AgentHome,
    args: &Args,
    cwd: &Path,
    project_trusted: bool,
    before_verify: F,
) -> Result<PreparedReloadInputs, String>
where
    F: FnOnce(),
{
    let settings_before = load_reload_settings_snapshot(home, args, cwd, project_trusted)?;

    let extension_dirs = resource_root_dirs(
        home,
        args,
        cwd,
        project_trusted,
        ResourceRootKind::Extensions,
    );
    let skill_base_dirs =
        resource_root_dirs(home, args, cwd, project_trusted, ResourceRootKind::Skills);
    let prompt_base_dirs = resource_root_dirs(
        home,
        args,
        cwd,
        project_trusted,
        ResourceRootKind::PromptTemplates,
    );

    before_verify();
    let settings_after = load_reload_settings_snapshot(home, args, cwd, project_trusted)?;
    if settings_before != settings_after {
        return Err(
            "settings changed while reload inputs were being prepared; retry /reload".to_string(),
        );
    }

    Ok(PreparedReloadInputs {
        extension_dirs,
        skill_base_dirs,
        prompt_base_dirs,
    })
}

/// `build_models_with_extensions` for the reload path: the resolved provider
/// runtimes (NOT `resolved` — the reload context carries the `Arc<dyn Provider>`
/// list directly, since provider/auth did not change) first, then one
/// `PluggableProvider` per registered extension provider in the fresh session.
fn build_models_with_extensions_for_reload(
    providers: &[Arc<dyn Provider>],
    extension_session: &ExtensionSession,
    runtime: tokio::runtime::Handle,
) -> Vec<Arc<dyn Provider>> {
    let mut models: Vec<Arc<dyn Provider>> = providers.to_vec();
    let pluggable = rpi_extensions::PluggableProvider::from_session(extension_session, runtime);
    for provider in pluggable {
        // Declared packages must enter through credential-bound factories.
        // Falling back to a raw adapter would reintroduce packages rejected by
        // auth filtering and would discard their configured model snapshot.
        if extension_session
            .snapshot()
            .is_some_and(|snapshot| snapshot.provider_manifest(provider.id()).is_some())
        {
            continue;
        }
        if !models.iter().any(|known| known.id() == provider.id()) {
            models.push(provider);
        }
    }
    models
}

/// Diagnostic for registered TUI renderers. All three renderer kinds are
/// consumed by the interactive TUI's JSON component adapter; this line remains
/// useful under `--verbose` for extension authors.
fn report_deferred_renderers(session: &ExtensionSession) {
    let Some(snap) = session.snapshot_arc() else {
        return;
    };
    let all = snap.renderers();
    let markdown = all
        .iter()
        .filter(|r| r.kind == rpi_extensions::RegisteredRendererKind::Markdown)
        .count();
    let message = all
        .iter()
        .filter(|r| r.kind == rpi_extensions::RegisteredRendererKind::Message)
        .count();
    let entry = all
        .iter()
        .filter(|r| r.kind == rpi_extensions::RegisteredRendererKind::Entry)
        .count();
    if markdown + message + entry == 0 {
        return;
    }
    eprintln!(
        "renderers: {} markdown-transform, {} message-render, {} entry-render (active)",
        markdown, message, entry
    );
}

/// A harness-build error.
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error("Could not create the session directory: {0}")]
    SessionDir(String),
    #[error("Could not open the saved session: {0}")]
    SessionOpen(String),
    #[error(
        "No session found for {requested} in {dir}. Check the selector or start a fresh session."
    )]
    SessionNotFound { requested: String, dir: String },
    #[error("Could not build the harness: {0}")]
    HarnessCreate(String),
}

/// Keep configured factories (including package-specific auth and catalogs)
/// first, then append legacy plugin registrations that have no runtime yet.
fn build_models_with_extensions(
    resolved: &ResolvedModel,
    extension_session: &ExtensionSession,
    runtime: tokio::runtime::Handle,
) -> Vec<Arc<dyn Provider>> {
    build_models_with_extensions_for_reload(&resolved.providers, extension_session, runtime)
}

/// Resolve project resource loading without prompting. Explicit CLI overrides
/// win, then a stored decision; projects with no decision load by default.
pub(crate) fn resolve_project_trust(args: &Args, cwd: &Path) -> bool {
    resolve_project_trust_for(&crate::config::AgentHome::process(), args, cwd)
}

pub(crate) fn resolve_project_trust_for(
    home: &crate::config::AgentHome,
    args: &Args,
    cwd: &Path,
) -> bool {
    if let Some(override_value) = args.trust_override {
        return override_value;
    }
    home.project_trust_decision(cwd)
        .ok()
        .flatten()
        .unwrap_or(true)
}

/// Resolve the extension dirs to scan and load the cdylib plugins, returning
/// the loaded session guard (keeps the `Library` handles alive for the harness
/// lifetime). Scan order: configured project paths, project `.rpi/extensions`,
/// configured/global conventional paths, then any
/// `--extensions-dir` flags (scanned after the defaults — `args.rs`).
fn startup_extension_dirs(
    home: &crate::config::AgentHome,
    args: &Args,
    cwd: &Path,
    project_trusted: bool,
) -> Vec<PathBuf> {
    resource_root_dirs(
        home,
        args,
        cwd,
        project_trusted,
        ResourceRootKind::Extensions,
    )
}

pub(crate) fn load_extensions(
    home: &crate::config::AgentHome,
    args: &Args,
    cwd: &Path,
    project_trusted: bool,
    action_bridge: Option<Arc<rpi_extensions::ActionBridge>>,
) -> ExtensionSession {
    let diagnostics = crate::host::cli_cleanup::PluginLoadDiagnostics::new(
        crate::host::cli_cleanup::PluginCleanupLedger::new(),
    );
    let session = load_extensions_tracked(
        home,
        args,
        cwd,
        project_trusted,
        action_bridge,
        diagnostics.clone(),
    );
    for detail in diagnostics.take() {
        eprintln!("warning: {detail}");
    }
    session
}

fn load_extensions_tracked(
    home: &crate::config::AgentHome,
    args: &Args,
    cwd: &Path,
    project_trusted: bool,
    action_bridge: Option<Arc<rpi_extensions::ActionBridge>>,
    diagnostics: Arc<dyn PluginDiagnostics>,
) -> ExtensionSession {
    if args.no_extensions {
        return ExtensionSession::none();
    }
    let dirs = startup_extension_dirs(home, args, cwd, project_trusted);
    let leases = match crate::resource_management::host_leases_for(home, cwd) {
        Ok(leases) => leases,
        Err(error) => {
            eprintln!("warning: refusing extension loading: {error}");
            return ExtensionSession::none();
        }
    };
    load_extensions_from_dirs(
        home,
        args,
        &dirs,
        action_bridge,
        Some(leases),
        diagnostics,
        None,
    )
}

/// Replace the default global extension directory with the registry-selected
/// file list. The loader otherwise scans every cdylib in that directory,
/// which re-loads retired versioned artifacts after an rpi-web update and
/// makes two `ownsStdio` extensions race for stdio ownership.
///
/// Only the conventional `<agent_dir>/extensions` directory is rewritten.
/// Project dirs and user-configured extension dirs stay directory-scanned;
/// unmanaged legacy cdylibs in the global dir are preserved explicitly.
fn registry_aware_extension_inputs(
    dirs: &[PathBuf],
    explicit_files: &[PathBuf],
    agent_dir_home: Option<&Path>,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    // `agent_dir` owns the registry file; `global_dir` is the directory the
    // loader would otherwise scan. Keep both: the helpers take the agent dir.
    // `agent_dir_home` is already resolved from the session's `AgentHome`;
    // never re-resolve it from the process environment here.
    let agent_dir = agent_dir_home.map(Path::to_path_buf);
    let global_dir = agent_dir.as_ref().map(|dir| dir.join("extensions"));
    let mut filtered_dirs = Vec::with_capacity(dirs.len());
    let mut files = explicit_files.to_vec();
    let mut global_dir_handled = false;
    for dir in dirs {
        let is_global = global_dir
            .as_ref()
            .is_some_and(|global| same_extension_dir(global, dir));
        if is_global {
            if !global_dir_handled {
                global_dir_handled = true;
                // An unreadable registry cannot tell us which artifacts are
                // retired, so fall back to the historical directory scan rather
                // than silently loading no global extension at all.
                let selection = agent_dir.as_ref().map(|agent| {
                    (
                        crate::install::active_global_native_package_artifacts_at(agent),
                        crate::install::unregistered_global_native_package_artifacts_at(agent),
                    )
                });
                match selection {
                    Some((Ok(active), Ok(legacy))) => {
                        files.extend(active);
                        files.extend(legacy);
                    }
                    _ => filtered_dirs.push(dir.clone()),
                }
            }
            continue;
        }
        filtered_dirs.push(dir.clone());
    }
    (filtered_dirs, files)
}

fn same_extension_dir(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn load_extensions_from_dirs(
    home: &crate::config::AgentHome,
    args: &Args,
    dirs: &[PathBuf],
    action_bridge: Option<Arc<rpi_extensions::ActionBridge>>,
    host_guard: Option<Arc<dyn Send + Sync>>,
    diagnostics: Arc<dyn PluginDiagnostics>,
    _host_plugin_images: Option<&HostPluginImages>,
) -> ExtensionSession {
    let agent_dir = home.root().ok();
    let (dirs, files) =
        registry_aware_extension_inputs(dirs, &args.extension, agent_dir.as_deref());
    #[cfg(unix)]
    if let Some(images) = _host_plugin_images {
        return images.load_session(&dirs, &files, diagnostics, action_bridge, host_guard);
    }
    rpi_extensions::load_session_mixed_guarded(
        &dirs,
        &files,
        diagnostics,
        action_bridge,
        host_guard,
    )
}

/// The host permanently owns both durable public names.
/// Refuse rather than override, fall back to, or dual-write a legacy extension
/// implementation. Stdio ownership is independent: adapters such as ACP and
/// Web use it only to keep their protocol/server lifecycle alive while the
/// native host still owns session durability.
fn validate_durable_extensions(session: &ExtensionSession) -> Result<(), String> {
    if let Some(snapshot) = session.snapshot() {
        if reserved_durable_name(
            snapshot.tools().iter().map(|tool| tool.tool.name.as_str()),
            snapshot
                .commands()
                .iter()
                .map(|command| command.name.as_str()),
        ) {
            return Err("extension durable tool or /durable command uses a host-reserved name; remove the legacy extension durable implementation (no automatic import or fallback)".into());
        }
    }
    Ok(())
}

fn reserved_durable_name<'a>(
    mut tools: impl Iterator<Item = &'a str>,
    mut commands: impl Iterator<Item = &'a str>,
) -> bool {
    tools.any(|name| name == "durable")
        || commands.any(|name| name.trim_start_matches('/') == "durable")
}

#[cfg(test)]
#[path = "native_durable/session_tests.rs"]
mod native_durable_session_tests;

/// Merge extension tools into the built-ins. Ordinarily extensions override
/// same-named built-ins (first extension wins); host-reserved durable names
/// were already checked above. Both tool filters still apply to the merged set.
fn merge_extension_tools(
    tools: &mut Vec<HarnessTool>,
    session: &ExtensionSession,
    args: &Args,
    tool_context: &rpi_extensions::ToolCallContext,
) {
    let Some(snapshot) = session.snapshot() else {
        return;
    };
    for et in snapshot.tools() {
        let name = &et.tool.name;
        if !tool_name_allowed(name, args) {
            continue;
        }
        let adapter = PluginToolAdapter::new(et.tool.clone(), et.handle(), session.keepalive())
            .with_context(tool_context.clone());
        let harness_tool = HarnessTool::new(Arc::new(adapter));
        match tools.iter_mut().find(|t| t.tool.schema().name == *name) {
            Some(slot) => *slot = harness_tool,
            None => tools.push(harness_tool),
        }
    }
}

/// Build the tool list per `--tools`/`--exclude-tools`/`--no-tools`/
/// `--no-builtin-tools`. Mirrors the TS `tools`/`excludeTools`/`noTools`
/// resolution in `createAgentSession`.
/// Default bash timeout: 120s when the model doesn't pass one (prevents a
/// forgotten `timeout` from hanging the run forever — the "卡住" report).
/// `RPI_BASH_TIMEOUT` overrides; a model-supplied timeout always wins.
pub fn bash_options() -> rpi_tools::tools::bash::BashToolOptions {
    bash_options_for(&crate::config::AgentHome::process())
}

/// [`bash_options`] for one agent home.
pub fn bash_options_for(
    home: &crate::config::AgentHome,
) -> rpi_tools::tools::bash::BashToolOptions {
    use rpi_tools::tools::bash::BashToolOptions;
    let default = std::env::var("RPI_BASH_TIMEOUT")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(rpi_tools::tools::bash::DEFAULT_BASH_TIMEOUT_SECONDS);
    // Saved user defaults, matching how `defaultTools` is read in `build_tools`.
    // `shellCommandPrefix` is prepended to every command (upstream's key for
    // alias/`shopt` setup). `shellPath` is applied earlier, when the session's
    // execution environment is built (see `execution_env`): `BashToolOptions`
    // itself still carries no shell binary.
    let settings = home.settings().unwrap_or_default();
    BashToolOptions {
        command_prefix: settings.shell_command_prefix.clone(),
        default_timeout: Some(default),
        prepare: None,
    }
}

#[cfg(test)]
fn build_tools(ctx: &ExecutionToolContext, args: &Args) -> Vec<HarnessTool> {
    build_tools_bound(
        &crate::config::AgentHome::process(),
        ctx,
        args,
        Arc::new(std::sync::OnceLock::new()),
    )
}

fn build_tools_bound(
    home: &crate::config::AgentHome,
    ctx: &ExecutionToolContext,
    args: &Args,
    durable_binding: Arc<std::sync::OnceLock<rpi_harness::agent_harness::WeakAgentHarness>>,
) -> Vec<HarnessTool> {
    if args.no_tools {
        return Vec::new();
    }
    // Keep the coding tools aligned with Pi and expose rpi's read-only docs
    // lookup as a default assistant capability.
    //
    // Replay policy (native `ToolDeclaration.replay`): only tools that are
    // genuinely free of side effects may be re-run when a crash leaves their
    // outcome unknown — everything else must stay `Never`, because replaying
    // `bash`/`write`/`edit` would duplicate a side effect. `HarnessTool::new`
    // already defaults to `Never`, so this is opt-in per read-only tool.
    let mut all: Vec<(&'static str, HarnessTool)> = vec![
        (
            "read",
            HarnessTool::new(create_read_tool(
                ctx,
                Some(rpi_tools::tools::read::ReadToolOptions {
                    image_processor: Some(Arc::new(
                        rpi_tools::image_processing::InlineImageProcessor,
                    )),
                    ..Default::default()
                }),
            ))
            .with_replay(ToolReplay::Safe),
        ),
        (
            "bash",
            HarnessTool::new(create_bash_tool(ctx, Some(bash_options_for(home)))),
        ),
        ("edit", HarnessTool::new(create_edit_tool(ctx))),
        ("write", HarnessTool::new(create_write_tool(ctx))),
        (
            "docs",
            HarnessTool::new(create_docs_tool()).with_replay(ToolReplay::Safe),
        ),
    ];

    if args.native_durable {
        // Mixed read/write tool is NEVER safe for automatic replay.
        all.push((
            "durable",
            HarnessTool::new(Arc::new(crate::native_durable::NativeDurableTool::new(
                durable_binding.clone(),
            ))),
        ));
    }

    // Add PowerShell tool on Windows
    #[cfg(target_os = "windows")]
    all.push(("powershell", HarnessTool::new(create_powershell_tool(ctx))));

    // Apply default_tools from settings (if no CLI override)
    if args.tools.is_none() && args.resource_config.is_none() && args.resource_transition.is_none()
    {
        if let Ok(settings) = home.settings() {
            if let Some(default_tools) = &settings.default_tools {
                all.retain(|(name, _)| default_tools.iter().any(|t| t == name));
            }
        }
    }

    // Host-integrated agent-to-agent messaging: only when the embedding host
    // installed a delivery door. A bare CLI session never advertises a tool it
    // cannot service.
    if crate::message_agent::handler_installed()
        && tool_name_allowed(crate::message_agent::MESSAGE_AGENT_TOOL_NAME, args)
    {
        all.push((
            crate::message_agent::MESSAGE_AGENT_TOOL_NAME,
            HarnessTool::new(crate::message_agent::create_message_agent_tool(
                durable_binding.clone(),
            )),
        ));
    }

    // `--no-builtin-tools` disables the built-in set but would keep
    // extension/custom tools — v1 has none, so it's equivalent to `--no-tools`
    // here. We honor it by clearing the built-ins.
    if args.no_builtin_tools {
        all.clear();
    }

    // Allowlist (`--tools`): keep only named built-ins.
    if let Some(allow) = &args.tools {
        all.retain(|(name, _)| allow.iter().any(|a| a == name));
    }
    // Denylist (`--exclude-tools`): drop named tools.
    if let Some(deny) = &args.exclude_tools {
        all.retain(|(name, _)| !deny.iter().any(|d| d == name));
    }

    all.into_iter().map(|(_, t)| t).collect()
}

/// Resolve the active tool names from the constructed tools when no explicit
/// `--tools` allowlist was given. Mirrors the TS default: all registered tools
/// active.
fn active_tool_names(tools: &[HarnessTool], args: &Args) -> Vec<String> {
    filter_active_tool_names(
        tools.iter().map(|tool| tool.tool.schema().name.clone()),
        args,
    )
}

/// Whether a tool name survives the command-line tool policy. Keep this check
/// centralized so extension-provided tools honor the same policy as built-ins.
pub(crate) fn tool_name_allowed(name: &str, args: &Args) -> bool {
    if args.no_tools {
        return false;
    }
    if args
        .tools
        .as_ref()
        .is_some_and(|allow| !allow.iter().any(|value| value == name))
    {
        return false;
    }
    if args
        .exclude_tools
        .as_ref()
        .is_some_and(|deny| deny.iter().any(|value| value == name))
    {
        return false;
    }
    true
}

pub(crate) fn filter_active_tool_names<I>(names: I, args: &Args) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    names
        .into_iter()
        .filter(|name| tool_name_allowed(name, args))
        .collect()
}

/// Build the `Session` facade for the chosen selection.
async fn build_session(
    selection: &SessionSelection,
    cwd: &str,
    selected: Option<&crate::resource_selection::ResolvedSelection>,
    resolved_session: Option<&JsonlSessionMetadata>,
    prepared_restore: Option<PreparedJsonlRestore>,
) -> Result<Session, BuildError> {
    match selection {
        SessionSelection::Ephemeral => Ok(ephemeral_session()),
        SessionSelection::New { dir, .. } => {
            // Ensure the sessions directory exists, then create a fresh JSONL
            // session file inside it.
            std::fs::create_dir_all(dir)
                .map_err(|e| BuildError::SessionDir(format!("{}: {e}", dir.display())))?;
            let session = create_jsonl_session(dir, cwd)
                .await
                .map_err(|e| BuildError::SessionDir(format!("{}: {e}", dir.display())))?;
            Ok(session)
        }
        SessionSelection::Latest { .. }
        | SessionSelection::ById { .. }
        | SessionSelection::ByExactId { .. } => {
            restore_session(selection, cwd, prepared_restore).await
        }
        SessionSelection::Fork {
            source,
            dir,
            entry_id,
            position,
        } => {
            fork_session_at_launch(
                source,
                dir,
                cwd,
                selected,
                entry_id.as_deref(),
                *position,
                resolved_session,
            )
            .await
        }
    }
}

/// Open an existing JSONL session for `Latest` / `ById`. Mirrors the TS
/// `SessionManager.resume`/`open` flow: list the session dir (newest-first),
/// match the request, then open the matched file and wrap it in a `Session`
/// facade. The restored transcript renders into the TUI at startup and the
/// harness continues appending to the same file.
async fn restore_session(
    selection: &SessionSelection,
    cwd: &str,
    prepared_restore: Option<PreparedJsonlRestore>,
) -> Result<Session, BuildError> {
    if let Some(prepared) = prepared_restore {
        // Preflight verified the selected file and reserved its writer. Commit
        // that replay without resolving an ID or a newest-file selection again.
        let path = prepared.metadata().path;
        let storage = prepared
            .commit()
            .await
            .map_err(|e| BuildError::SessionOpen(format!("open {path}: {e}")))?;
        let progress_upgrade = StartupSpan::start(Phase::ProgressUpgrade);
        let storage = storage
            .enable_progress_under_exclusive_lock()
            .await
            .map_err(|e| BuildError::SessionOpen(format!("upgrade {path}: {e}")))?;
        progress_upgrade.finish();
        return Ok(Session::new(Arc::new(storage), None));
    }
    let Some(meta) = resolve_restore_target(selection, cwd).await? else {
        return match selection {
            // Exact id match only (pi `--session-id`): a missing session is
            // created fresh under the selected dir instead of an error.
            SessionSelection::ByExactId { id, dir } => {
                std::fs::create_dir_all(dir)
                    .map_err(|e| BuildError::SessionDir(format!("{}: {e}", dir.display())))?;
                create_jsonl_session_with_id(dir, cwd, Some(id.clone()))
                    .await
                    .map_err(|e| BuildError::SessionDir(format!("{}: {e}", dir.display())))
            }
            SessionSelection::Latest { dir } => Err(BuildError::SessionNotFound {
                requested: "the most recent session".to_string(),
                dir: dir.display().to_string(),
            }),
            SessionSelection::ById { id, dir } => Err(BuildError::SessionNotFound {
                requested: format!("session {id}"),
                dir: dir.display().to_string(),
            }),
            _ => unreachable!("resolve_restore_target only returns None for restore selections"),
        };
    };
    let sessions_root = selection_dir(selection);
    open_session(&meta, cwd, &sessions_root)
        .await
        .map(|restored| restored.session)
}

/// The sessions root a selection was resolved against.
fn selection_dir(selection: &SessionSelection) -> PathBuf {
    match selection {
        SessionSelection::Ephemeral => PathBuf::new(),
        SessionSelection::New { dir, .. }
        | SessionSelection::Latest { dir }
        | SessionSelection::ById { dir, .. }
        | SessionSelection::ByExactId { dir, .. }
        | SessionSelection::Fork { dir, .. } => dir.clone(),
    }
}

/// Resolve the metadata a restore selection names, without opening the file.
///
/// Used by [`peek_restored_session_cwd`] and [`restore_session`]. No session
/// lock is claimed and nothing is created.
async fn resolve_restore_target(
    selection: &SessionSelection,
    cwd: &str,
) -> Result<Option<rpi_harness::session::jsonl::JsonlSessionMetadata>, BuildError> {
    match selection {
        SessionSelection::Latest { dir } => {
            let metas = list_session_metadata_in_dir(cwd, dir).await?;
            Ok(first_resumable_session(&metas).cloned())
        }
        SessionSelection::ById { id, dir } => find_session_metadata(id, cwd, dir).await,
        SessionSelection::ByExactId { id, dir } => {
            let metas =
                list_session_metadata_with_id_check(cwd, dir, SessionScope::All, Some(id)).await?;
            unique_session_match(metas.iter().filter(|meta| meta.id == *id), id)
        }
        SessionSelection::Fork { .. }
        | SessionSelection::New { .. }
        | SessionSelection::Ephemeral => Ok(None),
    }
}

/// Resolve a path in the configured session directory or a saved-session selector.
async fn find_session_metadata(
    selector: &str,
    cwd: &str,
    dir: &Path,
) -> Result<Option<JsonlSessionMetadata>, BuildError> {
    if is_session_path(selector) {
        let path = Path::new(cwd).join(selector);
        let is_under_root = if session_store_is_db() {
            // 库模式的路径是虚拟键：直接按调用方给的会话根（dir）做前缀判定
            // ——不要过 store_root_for（它按"文件在桶里"的路径形状推根，而
            // 这里 dir 本身就是根）。
            let root_text = rpi_tools::fs_key(&dir.to_string_lossy());
            let path_text = path.to_string_lossy().replace(char::from(92), "/");
            path_text.starts_with(&format!("{}/", root_text.trim_end_matches('/')))
        } else {
            let root = std::fs::canonicalize(Path::new(cwd).join(dir)).ok();
            root.is_some_and(|root| {
                // Normal sessions live one project directory down. The TUI All
                // picker also lists older files stored directly in the root.
                path.ancestors().skip(1).take(2).any(|ancestor| {
                    std::fs::canonicalize(ancestor).is_ok_and(|parent| parent == root)
                })
            })
        };
        return Ok(path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| {
                if is_under_root && name.ends_with(".jsonl") && !name.ends_with(".progress.jsonl") {
                    session_metadata_at(&path)
                } else {
                    None
                }
            }));
    }
    if selector.is_empty() {
        return Ok(None);
    }
    let metas =
        list_session_metadata_with_id_check(cwd, dir, SessionScope::All, Some(selector)).await?;
    if let Some(exact_id) =
        unique_session_match(metas.iter().filter(|m| m.id == selector), selector)?
    {
        return Ok(Some(exact_id));
    }

    let exact_name = unique_session_match(
        metas.iter().filter(|m| {
            let path = Path::new(&m.path);
            path.file_name().and_then(|name| name.to_str()) == Some(selector)
                || path.file_stem().and_then(|stem| stem.to_str()) == Some(selector)
        }),
        selector,
    )?;
    if exact_name.is_some() || selector.ends_with(".jsonl") {
        return Ok(exact_name);
    }

    unique_session_match(
        metas.iter().filter(|m| {
            m.id.starts_with(selector)
                || Path::new(&m.path)
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains(selector))
        }),
        selector,
    )
}

fn is_session_path(selector: &str) -> bool {
    selector.contains(std::path::is_separator)
        || matches!(
            Path::new(selector).components().next(),
            Some(
                std::path::Component::Prefix(_)
                    | std::path::Component::CurDir
                    | std::path::Component::ParentDir
            )
        )
}

fn unique_session_match<'a>(
    mut matches: impl Iterator<Item = &'a JsonlSessionMetadata>,
    selector: &str,
) -> Result<Option<JsonlSessionMetadata>, BuildError> {
    let first = matches.next();
    if matches.next().is_some() {
        return Err(BuildError::SessionOpen(format!(
            "multiple saved sessions match {selector:?}. Use an exact session file path."
        )));
    }
    Ok(first.cloned())
}

async fn resolve_fork_source(
    source: &str,
    cwd: &str,
    dir: &Path,
) -> Result<JsonlSessionMetadata, BuildError> {
    // A fork can read an explicit session file outside the saved-session root.
    let file = session_metadata_at(&Path::new(cwd).join(source));
    let matched = if file.is_some() || is_session_path(source) {
        file
    } else {
        find_session_metadata(source, cwd, dir).await?
    };
    matched.ok_or_else(|| BuildError::SessionNotFound {
        requested: format!("--fork {source}"),
        dir: dir.display().to_string(),
    })
}

/// What a launch that would restore a session says about the working directory.
pub(crate) struct RestoredSessionCwd {
    id: String,
    path: PathBuf,
    /// The directory recorded in the session header.
    pub recorded: PathBuf,
    /// `Some` when the recorded directory still exists and the run adopts it;
    /// `None` when the caller must fall back to the launch cwd and say so.
    pub adopted: Option<PathBuf>,
}

impl RestoredSessionCwd {
    /// Verify the file whose cwd was used before trust and resource discovery.
    fn metadata_for_restore(
        &self,
    ) -> Result<rpi_harness::session::jsonl::JsonlSessionMetadata, BuildError> {
        let metadata = session_metadata_at(&self.path).ok_or_else(|| self.changed())?;
        self.verify_metadata(&metadata)?;
        Ok(metadata)
    }

    fn verify_metadata(
        &self,
        metadata: &rpi_harness::session::jsonl::JsonlSessionMetadata,
    ) -> Result<(), BuildError> {
        if metadata.id != self.id
            || Path::new(&metadata.path) != self.path
            || Path::new(&metadata.cwd) != self.recorded
        {
            return Err(self.changed());
        }
        Ok(())
    }

    fn changed(&self) -> BuildError {
        BuildError::SessionOpen(format!(
            "session changed or disappeared during startup: {}",
            self.path.display(),
        ))
    }
}

/// The working directory the launch's restored session was created in, resolved
/// WITHOUT opening, locking, or creating anything.
///
/// Read-only by design: this runs before trust resolution and extension
/// preparation, where a failure must not take the run down — the real open
/// happens later and surfaces its own errors. Returns `None` when the selection
/// is not a restore (fresh/ephemeral/fork) or cannot be resolved.
pub(crate) async fn peek_restored_session_cwd(
    selection: &SessionSelection,
    launch_cwd: &Path,
) -> Option<RestoredSessionCwd> {
    let cwd_str = launch_cwd.to_string_lossy().into_owned();
    let meta = resolve_restore_target(selection, &cwd_str).await.ok()??;
    let recorded = PathBuf::from(&meta.cwd);
    if recorded.as_os_str().is_empty() {
        return None;
    }
    Some(RestoredSessionCwd {
        path: if session_store_is_db() {
            PathBuf::from(rpi_tools::fs_key(&meta.path))
        } else {
            std::fs::canonicalize(&meta.path).ok()?
        },
        id: meta.id,
        adopted: crate::session_cwd::resolve_session_cwd(&recorded),
        recorded,
    })
}

/// 会话存储选择（2026-12-06）：`MIRACH_SESSION_STORE=db` 时，会话日志落
/// `<sessions root>/.store.redb`，磁盘上不再产生 `.jsonl`；根下既有 `.jsonl`
/// 在首次打开该根时一次性导入库并改名 `.jsonl.imported` 留档。读/写/回放仍走
/// 生产 JSONL storage（只换 FileSystem 实现，replay/reducer/租约逻辑不变）。
///
/// 2026-12-08（review）：库后端**默认关闭**（缺省继续读写磁盘 JSONL），只有
/// `MIRACH_SESSION_STORE=db` 或 `MIRACH_SESSION_BACKEND` 显式选择时才启用；
/// 旧 JSONL 导入是独立动作（`MIRACH_SESSION_IMPORT=1`），原文件保留、按键
/// 跳过已导入项，可重试。
pub fn session_store_is_db() -> bool {
    // 缺省 = 磁盘 JSONL（不建库、不迁移）；数据库后端靠
    // MIRACH_SESSION_STORE=db 或 MIRACH_SESSION_BACKEND 显式启用。
    // 宿主 src-tauri/src/session_db.rs 必须是同一判据。
    match std::env::var("MIRACH_SESSION_STORE") {
        Ok(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "jsonl" | "file" | "off" | "0" | "false"
        ),
        Err(_) => std::env::var("MIRACH_SESSION_BACKEND").is_ok(),
    }
}

/// 库后端：MIRACH_SESSION_BACKEND = redb（缺省）| sqlite（= libSQL/Turso 同构 schema）
/// | hot（libSQL 冷库 + redb 热会话缓存；冷库是唯一真相）。
fn session_store_backend() -> &'static str {
    // redb（缺省）/ sqlite（Turso/libSQL 同构 schema；turso|libsql 是它的别名）
    // / hot（冷 = sqlite，热 = redb，见 rpi_tools::hot_fs）。
    match std::env::var("MIRACH_SESSION_BACKEND")
        .ok()
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("sqlite") | Some("sqlite3") | Some("turso") | Some("libsql") => "sqlite",
        Some("redb") => "redb",
        // 缺省 = hot（冷库 sqlite 是唯一真相，redb 只做热缓存）。
        _ => "hot",
    }
}

/// hot 后端的冷库路径（唯一真相）；其余后端的库文件就是它。
fn session_store_path(root: &Path) -> PathBuf {
    root.join(if session_store_backend() == "redb" {
        ".store.redb"
    } else {
        ".store.sqlite"
    })
}

/// hot 后端的热缓存文件（可丢；缺失即空缓存）。
fn session_hot_path(root: &Path) -> PathBuf {
    root.join(".store.cache.redb")
}

/// 会话文件路径 = `<root>/<bucket>/<id>.jsonl` → 反推会话根（祖辈两级）。
/// 旧版本把 hot 缓存与独立 redb 库共用一个 `.store.redb`：缓存命中会把
/// 带 8 字节戳记的副本写回去，切回 redb 时"只补缺失"又跳过这些键，读方
/// 会拿到戳记前缀。首次发现旧文件且没有独立缓存时：先把缺失键补进冷库
/// （导入剥戳记），再把文件改名成缓存文件；redb 后端随后从冷库重建。
fn migrate_legacy_shared_redb(root: &Path, cwd: &Path) -> Result<(), BuildError> {
    let legacy = root.join(".store.redb");
    let cache = session_hot_path(root);
    if cache.exists() || !legacy.exists() {
        return Ok(());
    }
    let cold =
        rpi_tools::libsql_fs::TursoFs::open(root.join(".store.sqlite"), cwd).map_err(|e| {
            BuildError::SessionOpen(format!("legacy cold store {}: {e}", root.display()))
        })?;
    let source = rpi_tools::redb_fs::RedbFs::open(&legacy, cwd).map_err(|e| {
        BuildError::SessionOpen(format!("legacy hot cache {}: {e}", legacy.display()))
    })?;
    let marker = rpi_tools::fs_key(&root.join(".redb-imported").to_string_lossy());
    futures::executor::block_on(rpi_tools::hot_fs::import_missing_from_hot(
        &source, &cold, &marker,
    ))
    .map_err(|e| BuildError::SessionOpen(format!("legacy redb import: {e}")))?;
    drop(cold);
    drop(source);
    std::fs::rename(&legacy, &cache)
        .map_err(|e| BuildError::SessionOpen(format!("legacy cache rename: {e}")))?;
    Ok(())
}

fn session_root_of(session_path: &str) -> PathBuf {
    Path::new(session_path)
        .ancestors()
        .nth(2)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn session_fs(root: &Path, cwd: &Path) -> Result<Arc<dyn rpi_tools::FileSystem>, BuildError> {
    if !session_store_is_db() {
        return Ok(Arc::new(OsExecutionEnv::with_cwd(cwd.to_path_buf())));
    }
    std::fs::create_dir_all(root)
        .map_err(|e| BuildError::SessionOpen(format!("sessions root {}: {e}", root.display())))?;
    let db = session_store_path(root);
    let backend = session_store_backend();
    migrate_legacy_shared_redb(root, cwd)?;
    // 同一库文件进程内只能开一次（后端独占锁）→ 按路径缓存句柄
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<
            std::collections::HashMap<(PathBuf, &'static str), Arc<dyn rpi_tools::FileSystem>>,
        >,
    > = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = cache
        .lock()
        .map_err(|_| BuildError::SessionOpen("session store cache poisoned".into()))?;
    if let Some(fs) = guard.get(&(db.clone(), backend)) {
        return Ok(Arc::clone(fs));
    }
    let fs: Arc<dyn rpi_tools::FileSystem> = if backend == "sqlite" {
        let target = Arc::new(rpi_tools::libsql_fs::TursoFs::open(&db, cwd).map_err(|e| {
            BuildError::SessionOpen(format!("session store {}: {e}", db.display()))
        })?);
        // 从另一后端补缺失（切回 sqlite 也能看到 hot 期建的会话）。
        let sibling = session_hot_path(root);
        if sibling.exists() {
            if let Ok(source) = rpi_tools::redb_fs::RedbFs::open(&sibling, cwd) {
                let marker = rpi_tools::fs_key(&root.join(".redb-imported").to_string_lossy());
                if let Err(e) = futures::executor::block_on(
                    rpi_tools::hot_fs::import_missing_from_hot(&source, target.as_ref(), &marker),
                ) {
                    eprintln!("[session] redb → sqlite 补齐失败：{e}");
                }
            }
        }
        target
    } else if backend == "hot" {
        let hot_db = session_hot_path(root);
        let cold = Arc::new(rpi_tools::libsql_fs::TursoFs::open(&db, cwd).map_err(|e| {
            BuildError::SessionOpen(format!("session store {}: {e}", db.display()))
        })?);
        // 热缓存打不开（别的进程占着 redb / 缓存文件损坏）不能拖垮会话面：
        // 冷库是唯一真相，退化为直读冷库（本进程本次运行不缓存）。
        match rpi_tools::redb_fs::RedbFs::open(&hot_db, cwd) {
            Ok(hot) => {
                let hot = Arc::new(hot);
                // 旧 redb 库 / 既有热缓存 → 冷库缺失键单向补齐（marker 幂等）。
                let marker = rpi_tools::fs_key(&root.join(".redb-imported").to_string_lossy());
                if let Err(e) =
                    futures::executor::block_on(rpi_tools::hot_fs::import_missing_from_hot(
                        hot.as_ref(),
                        cold.as_ref(),
                        &marker,
                    ))
                {
                    eprintln!("[session] hot 冷库补齐失败：{e}");
                }
                Arc::new(rpi_tools::hot_fs::HotCacheFs::new(hot, cold))
            }
            Err(e) => {
                eprintln!(
                    "[session] 热缓存打不开（{e}），本次直读冷库：{}",
                    hot_db.display()
                );
                cold
            }
        }
    } else {
        let target = Arc::new(rpi_tools::redb_fs::RedbFs::open(&db, cwd).map_err(|e| {
            BuildError::SessionOpen(format!("session store {}: {e}", db.display()))
        })?);
        // 切回 redb：把 hot 期落在 sqlite 的会话补过来（只补缺失）。
        let sibling = root.join(".store.sqlite");
        if sibling.exists() {
            if let Ok(source) = rpi_tools::libsql_fs::TursoFs::open(&sibling, cwd) {
                let marker = rpi_tools::fs_key(&root.join(".sqlite-imported").to_string_lossy());
                if let Err(e) = futures::executor::block_on(
                    rpi_tools::hot_fs::import_missing_from_hot(&source, target.as_ref(), &marker),
                ) {
                    eprintln!("[session] sqlite → redb 补齐失败：{e}");
                }
            }
        }
        target
    };
    // 旧 JSONL 导入是**独立动作**（MIRACH_SESSION_IMPORT=1），不与“选库”
    // 绑定：原 JSONL 保留，导入成功的键才跳过，失败后可原样重试；完成写
    // `.jsonl-imported` marker，空跑一次即返回。
    let import_marker = rpi_tools::fs_key(&root.join(".jsonl-imported").to_string_lossy());
    let import_done = futures::executor::block_on(fs.exists(&import_marker, None)).unwrap_or(false);
    if session_import_requested() && !import_done {
        import_jsonl_root(root, fs.as_ref())?;
        write_bytes_sync(fs.as_ref(), &import_marker, b"1")
            .map_err(|e| BuildError::SessionOpen(format!("import marker: {e}")))?;
    }
    guard.insert((db, backend), Arc::clone(&fs));
    Ok(fs)
}

/// `MIRACH_SESSION_IMPORT=1`（或 true/yes）时把根下旧 JSONL 导入当前库。
fn session_import_requested() -> bool {
    std::env::var("MIRACH_SESSION_IMPORT")
        .map(|value| {
            !matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "" | "0" | "false" | "off" | "no"
            )
        })
        .unwrap_or(false)
}

/// 一次性把根下既有 `.jsonl` 导入库，并把文件改名 `.imported`（留档可回滚）。
fn write_bytes_sync(
    fs: &dyn rpi_tools::FileSystem,
    key: &str,
    bytes: &[u8],
) -> Result<(), rpi_tools::FileError> {
    // dyn 上没有 sync 便捷法：用 block_on 走 async 写（导入阶段无运行时嵌套风险？有 → 用 futures 阻塞）
    futures::executor::block_on(fs.write_file(
        key,
        rpi_tools::env::FileContent::Bytes(bytes.to_vec()),
        None,
    ))
}

fn import_jsonl_root(root: &Path, fs: &dyn rpi_tools::FileSystem) -> Result<(), BuildError> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !name.ends_with(".jsonl") || name.ends_with(".progress.jsonl") {
                continue;
            }
            // 进度边车是存储的一部分（read_snapshot 要求成对），一并进库
            for src in [
                path.clone(),
                PathBuf::from(format!("{}.progress.jsonl", path.display())),
            ] {
                if !src.exists() {
                    continue;
                }
                let bytes = std::fs::read(&src).map_err(|e| {
                    BuildError::SessionOpen(format!("import {}: {e}", src.display()))
                })?;
                let key = src.to_string_lossy().replace('\\', "/");
                // 重试/增量：该键已入库就不再写（原 JSONL 始终保留）。
                if futures::executor::block_on(fs.exists(&key, None)).unwrap_or(false) {
                    continue;
                }
                write_bytes_sync(fs, &key, &bytes).map_err(|e| {
                    BuildError::SessionOpen(format!("import {}: {e}", src.display()))
                })?;
            }
        }
    }
    Ok(())
}

/// `--fork <path|id>`: open the source session, fork it into a new JSONL
/// session (records the parent id), and start in the fork.
async fn fork_session_at_launch(
    source: &str,
    dir: &Path,
    cwd: &str,
    selected: Option<&crate::resource_selection::ResolvedSelection>,
    entry_id: Option<&str>,
    position: Option<rpi_harness::session::types::ForkPosition>,
    resolved_session: Option<&JsonlSessionMetadata>,
) -> Result<Session, BuildError> {
    use rpi_harness::session::jsonl::{
        JsonlSessionCreateOptions, JsonlSessionRepo, JsonlSessionRepoOptions,
    };
    use rpi_harness::session::types::SessionStorage;
    use rpi_tools::FileSystem;

    let source_meta = match resolved_session {
        Some(meta) => meta.clone(),
        None => resolve_fork_source(source, cwd, dir).await?,
    };
    std::fs::create_dir_all(&dir)
        .map_err(|e| BuildError::SessionDir(format!("{}: {e}", dir.display())))?;
    let fs: Arc<dyn FileSystem> = session_fs(dir, Path::new(cwd))?;
    let repo = JsonlSessionRepo::with_env_cwd(JsonlSessionRepoOptions {
        fs: fs.clone(),
        sessions_root: dir.to_string_lossy().into_owned(),
        clock: Arc::new(SystemClock),
        ids: Arc::new(DefaultIdGenerator::new()),
    });
    // 库模式：source 可能在**另一个根的库**里，而 repo 只拿得到目标根的 fs ——
    // 先把 source（含进度边车）按同一键复制进目标库，再 fork。
    if session_store_is_db() {
        let source_path = PathBuf::from(&source_meta.path);
        let bytes = read_session_bytes(&source_path)
            .map_err(|e| BuildError::SessionDir(format!("fork {}: {e}", source_meta.path)))?;
        fs.write_file(
            &source_meta.path,
            rpi_tools::env::FileContent::Bytes(bytes),
            None,
        )
        .await
        .map_err(|e| BuildError::SessionDir(format!("fork {}: {e}", source_meta.path)))?;
        let progress = PathBuf::from(format!("{}.progress.jsonl", source_meta.path));
        if let Ok(bytes) = read_session_bytes(&progress) {
            fs.write_file(
                &progress.to_string_lossy(),
                rpi_tools::env::FileContent::Bytes(bytes),
                None,
            )
            .await
            .map_err(|e| BuildError::SessionDir(format!("fork {}: {e}", source_meta.path)))?;
        }
    }
    let fork_storage = repo
        .fork_typed_with_value_initializer(
            &source_meta,
            &JsonlSessionCreateOptions {
                id: None,
                parent_session_id: Some(source_meta.id.clone()),
                cwd: cwd.to_string(),
                metadata: None,
            },
            &ForkOptions::Branch {
                entry_id: entry_id.map(str::to_owned),
                position,
            },
            |values| crate::resource_selection::fork_initial_values_for_selection(values, selected),
        )
        .await
        .map_err(|e| BuildError::SessionDir(format!("fork {}: {e}", source_meta.path)))?;
    fork_storage
        .acquire_writer_lease()
        .await
        .map_err(|e| BuildError::SessionOpen(e.to_string()))?;
    let storage_arc: Arc<dyn SessionStorage> = Arc::new(fork_storage);
    Ok(Session::new(storage_arc, None))
}

/// The metadata of the JSONL session file at `path`, or `None` when `path` is
/// not a readable session file.
pub(crate) fn session_metadata_at(path: &Path) -> Option<JsonlSessionMetadata> {
    use rpi_harness::session::jsonl::codec::{metadata_from_header, parse_header};
    use std::io::BufRead;

    if session_store_is_db() {
        let raw = path.to_string_lossy().into_owned();
        let root = store_root_for(&raw);
        let key = rpi_tools::fs_key(&raw);
        let modified_at = store_sync(
            |store| match store {
                StoreSync::Redb(fs) => fs
                    .file_meta_sync(&key)
                    .ok()
                    .flatten()
                    .map(|(_, mtime)| mtime),
                StoreSync::Turso(fs) => fs
                    .file_meta_sync(&key)
                    .ok()
                    .flatten()
                    .map(|(_, mtime)| mtime),
            },
            &root,
        )?;
        let head = store_sync(
            |store| match store {
                StoreSync::Redb(fs) => fs.read_bytes_prefix_sync(&key, 8 * 1024).ok().flatten(),
                StoreSync::Turso(fs) => fs.read_bytes_prefix_sync(&key, 8 * 1024).ok().flatten(),
            },
            &root,
        )?;
        let head = String::from_utf8_lossy(&head);
        let header = parse_header(head.lines().next().unwrap_or("").trim_end()).ok()?;
        return Some(metadata_from_header(&header, &raw, modified_at));
    }

    let path = std::fs::canonicalize(path).ok()?;
    let metadata = std::fs::metadata(&path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let modified_at = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as i64);
    let mut first_line = String::new();
    std::io::BufReader::new(std::fs::File::open(&path).ok()?)
        .read_line(&mut first_line)
        .ok()?;
    let header = parse_header(first_line.trim_end()).ok()?;
    Some(metadata_from_header(
        &header,
        &path.to_string_lossy(),
        modified_at,
    ))
}

/// Errors from [`open_session_by_id`], split so the CLI can map them to
/// [`BuildError`] while the TUI can surface a friendlier note.
pub enum OpenError {
    /// No session matched the request.
    NotFound { requested: String },
    /// The match existed but could not be opened/parsed.
    Other(String),
}

impl From<BuildError> for OpenError {
    fn from(error: BuildError) -> Self {
        match error {
            BuildError::SessionOpen(reason) => Self::Other(reason),
            other => Self::Other(other.to_string()),
        }
    }
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::NotFound { requested } => write!(f, "no session matches {requested}"),
            // `Other` carries the bare reason (see `open_session_by_id`); the
            // prefix lives here so the TUI and the CLI's
            // `BuildError::SessionOpen` wrapper each render it exactly once
            // (wrapping the already-prefixed `BuildError` string doubled it).
            OpenError::Other(msg) => write!(f, "Could not open the saved session: {msg}"),
        }
    }
}

/// Which sessions a picker lists. The default is [`Self::Project`]: with a
/// shared `sessionDir`, a flat list over every cwd directory buries the current
/// project's history (fork issue DavidHinton-xcpc/pi-rust#13). `All` is an
/// explicit opt-in and rows carry their project so the list stays traceable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionScope {
    #[default]
    Project,
    All,
}

impl SessionScope {
    pub fn toggled(self) -> Self {
        match self {
            Self::Project => Self::All,
            Self::All => Self::Project,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Project => "this project",
            Self::All => "all projects",
        }
    }
}

/// List the JSONL session metadata under the default session dir, newest
/// first. Shared by startup restore and the TUI `/session` hot-switch.
///
/// `list_session_metadata` intentionally stays unscoped: it resolves sessions
/// to *open* (including `--continue`/`-c`), where filtering by cwd would make
/// a session that the caller named by id unopenable. Only pickers apply a scope.
pub async fn list_session_metadata(
    cwd: &str,
) -> Result<Vec<rpi_harness::session::jsonl::JsonlSessionMetadata>, BuildError> {
    let dir = default_session_dir(Path::new(cwd));
    list_session_metadata_in_dir(cwd, &dir).await
}

pub(crate) async fn list_session_metadata_in_dir(
    cwd: &str,
    dir: &Path,
) -> Result<Vec<rpi_harness::session::jsonl::JsonlSessionMetadata>, BuildError> {
    list_session_metadata_in_scope_in_dir(cwd, dir, SessionScope::All).await
}

/// Scope-aware metadata listing for pickers. `Project` passes the cwd to the
/// repo's typed list API, so the enumeration and the open path agree on which
/// directory belongs to this project.
pub(crate) async fn list_session_metadata_in_scope_in_dir(
    cwd: &str,
    dir: &Path,
    scope: SessionScope,
) -> Result<Vec<JsonlSessionMetadata>, BuildError> {
    list_session_metadata_with_id_check(cwd, dir, scope, None).await
}

async fn list_session_metadata_with_id_check(
    cwd: &str,
    dir: &Path,
    scope: SessionScope,
    requested_id: Option<&str>,
) -> Result<Vec<rpi_harness::session::jsonl::JsonlSessionMetadata>, BuildError> {
    use rpi_harness::session::jsonl::{
        JsonlSessionListOptions, JsonlSessionRepo, JsonlSessionRepoOptions,
    };
    use rpi_tools::FileSystem;

    let fs: Arc<dyn FileSystem> = session_fs(dir, Path::new(cwd))?;
    let repo = JsonlSessionRepo::with_env_cwd(JsonlSessionRepoOptions {
        fs: fs.clone(),
        sessions_root: dir.to_string_lossy().into_owned(),
        clock: Arc::new(SystemClock),
        ids: Arc::new(DefaultIdGenerator::new()),
    });
    let options = JsonlSessionListOptions {
        cwd: match scope {
            SessionScope::Project => Some(cwd.to_string()),
            SessionScope::All => None,
        },
    };
    let metadata_lookup = StartupSpan::start(Phase::MetadataLookup);
    let result = match requested_id {
        Some(id) => repo.list_typed_for_id(&options, id).await,
        None => repo.list_typed(&options).await,
    }
    .map_err(|e| BuildError::SessionDir(format!("list sessions: {e}")));
    if result.is_ok() {
        metadata_lookup.finish();
    }
    result
}

/// A cheap, display-oriented summary of one JSONL session file.
///
/// The session pickers (`-r` and `/session`) need enough context to tell saved
/// sessions apart. The header-only [`JsonlSessionMetadata`] carries no name and
/// no transcript, so a list built from it renders as a wall of identical
/// `2026-09-25T15-05-15-847Z_…` file names — including the many header-only
/// sessions an abandoned launch leaves behind. This reads just the head (and a
/// small tail, for a late `--name`/`/name` fact) of the file to recover:
///
/// - the session display name, when one was recorded;
/// - the first user prompt, single-lined and truncated, for a readable label;
/// - whether the file is header-only (nothing to resume).
///
/// It intentionally does **not** parse the whole log: sessions can be tens of
/// megabytes, and the picker runs over every session at startup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionSummary {
    /// The session display name (`--name` / `/name`), if one was recorded.
    pub name: Option<String>,
    /// The first user prompt, single-lined and trimmed to a label-sized length.
    pub preview: Option<String>,
    /// True when the file holds only its header (a session with no content).
    pub empty: bool,
    /// On-disk size in bytes (a rough content-volume hint for the picker).
    pub bytes: u64,
}

/// Bytes read from the head of a session file to recover a name + first prompt.
const SUMMARY_HEAD_BYTES: u64 = 256 * 1024;
/// Bytes read from the tail of a session file to recover a late name fact.
const SUMMARY_TAIL_BYTES: u64 = 8 * 1024;
/// Longest preview retained (characters, not bytes).
const SUMMARY_PREVIEW_CHARS: usize = 80;

/// Summarize one session file for the pickers. Best-effort: an unreadable or
/// malformed file yields a summary with `empty: false` and no label, so it is
/// still selectable rather than silently dropped.
pub fn summarize_session_file(path: &Path) -> SessionSummary {
    use std::io::{Read, Seek, SeekFrom};

    if session_store_is_db() {
        return summarize_session_in_store(path);
    }

    let Ok(mut file) = std::fs::File::open(path) else {
        return SessionSummary::default();
    };
    let Ok(size) = file.metadata().map(|m| m.len()) else {
        return SessionSummary::default();
    };
    if size == 0 {
        return SessionSummary {
            name: None,
            preview: None,
            empty: true,
            bytes: 0,
        };
    }

    // Head: the header line (for the empty check) + a name fact + the first user
    // prompt. The whole window is scanned; it is already in memory.
    let mut head = vec![0u8; SUMMARY_HEAD_BYTES.min(size) as usize];
    let head_len = file.read(&mut head).unwrap_or(0);
    head.truncate(head_len);
    let head = String::from_utf8_lossy(&head);
    let mut lines: Vec<&str> = head.lines().collect();
    let header_len = lines.first().map(|line| line.len()).unwrap_or(0);
    // A header-only file is exactly the header plus an optional trailing `\n`.
    let empty = (size as usize) <= header_len + 1;
    // When the window stopped short of the file end, its final line is partial:
    // drop it so a half-read message can never be mistaken for a complete one.
    if (head_len as u64) < size && !lines.is_empty() {
        lines.pop();
    }

    let mut summary = SessionSummary {
        name: None,
        preview: None,
        empty,
        bytes: size,
    };
    for line in lines {
        apply_summary_line(line, &mut summary);
    }

    // Tail: a name set late in the session lives after the head window. Read the
    // last window and scan only complete lines so a torn/partial first line is
    // ignored. Only do this when the file is larger than the head window.
    if size > SUMMARY_HEAD_BYTES
        && file
            .seek(SeekFrom::End(-(SUMMARY_TAIL_BYTES as i64)))
            .is_ok()
    {
        let mut tail = Vec::new();
        if file.read_to_end(&mut tail).is_ok() {
            apply_summary_tail_names(&mut summary, &tail);
        }
    }
    summary
}

/// 头部窗口 → 摘要（空判定 + 首条 prompt/名字）。窗口不足整文件时丢掉最后一行
/// （可能是半行）。库模式的摘要读取（前缀字节）也走这里，保证判据只有一份。
fn summarize_head_window(head: &[u8], head_len: usize, size: u64) -> SessionSummary {
    let head = String::from_utf8_lossy(head);
    let mut lines: Vec<&str> = head.lines().collect();
    let header_len = lines.first().map(|line| line.len()).unwrap_or(0);
    // A header-only file is exactly the header plus an optional trailing newline.
    let empty = (size as usize) <= header_len + 1;
    // When the window stopped short of the file end, its final line is partial:
    // drop it so a half-read message can never be mistaken for a complete one.
    if (head_len as u64) < size && !lines.is_empty() {
        lines.pop();
    }
    let mut summary = SessionSummary {
        name: None,
        preview: None,
        empty,
        bytes: size,
    };
    for line in lines {
        apply_summary_line(line, &mut summary);
    }
    summary
}

/// 尾窗里的 name fact（尾窗首行可能半行，跳过）。
fn apply_summary_tail_names(summary: &mut SessionSummary, tail: &[u8]) {
    let tail = String::from_utf8_lossy(tail);
    let mut tail_lines = tail.lines();
    // Drop the possibly-partial first line of the window.
    tail_lines.next();
    for line in tail_lines {
        if let Some(name) = name_from_line(line) {
            summary.name = name;
        }
    }
}

/// 该路径是否属于会话产物（.jsonl / .progress.jsonl）——库模式只接管这些；
/// 扩展 .so、settings.json 等仍是真实文件。
fn is_session_store_path(path: &Path) -> bool {
    path.file_name()
        .map(|name| name.to_string_lossy().ends_with(".jsonl"))
        .unwrap_or(false)
}

/// 导入源读取：库里有就读库，没有读盘（CLI 的 --import 源通常是外部文件）。
fn read_session_source(path: &Path) -> std::io::Result<Vec<u8>> {
    if session_store_is_db() && is_session_store_path(path) {
        match read_session_bytes(path) {
            Ok(bytes) => return Ok(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    std::fs::read(path)
}

/// 按当前存储模式读会话文件全文（库模式读库）。测试与 CLI 的"外部文件读"
/// 用这个，避免对虚拟路径做 std::fs。
pub fn read_session_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    if session_store_is_db() && is_session_store_path(path) {
        let raw = path.to_string_lossy();
        let root = store_root_for(&raw);
        let key = rpi_tools::fs_key(&raw);
        return match store_sync(
            |store| match store {
                StoreSync::Redb(fs) => fs.read_bytes_sync(&key).ok(),
                StoreSync::Turso(fs) => fs.read_bytes_sync(&key).ok(),
            },
            &root,
        ) {
            Some(Some(bytes)) => Ok(bytes),
            Some(None) => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
            None => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
        };
    }
    std::fs::read(path)
}

/// 按当前存储模式写会话文件全文（库模式写库）。
pub fn write_session_bytes(path: &Path, bytes: impl AsRef<[u8]>) -> std::io::Result<()> {
    let bytes = bytes.as_ref();
    if session_store_is_db() && is_session_store_path(path) {
        let raw = path.to_string_lossy();
        let root = store_root_for(&raw);
        let key = rpi_tools::fs_key(&raw);
        // 逻辑目录补齐（根与父目录之间的层级），否则 list_dir 看不到这条键。
        let root_text = root.to_string_lossy().replace(char::from(92), "/");
        let mut cursor = path.parent().map(Path::to_path_buf);
        let mut dirs = Vec::new();
        let root_prefix = root_text.trim_end_matches('/');
        while let Some(dir) = cursor {
            let dir_text = dir.to_string_lossy().replace(char::from(92), "/");
            if !dir_text.starts_with(root_prefix) {
                break;
            }
            dirs.push(dir_text);
            cursor = dir.parent().map(Path::to_path_buf);
        }
        dirs.reverse();
        return store_sync(
            |store| match store {
                StoreSync::Redb(fs) => {
                    for dir in &dirs {
                        if fs.create_dir_sync(dir).is_err() {
                            return None;
                        }
                    }
                    match fs.write_bytes_sync(&key, bytes) {
                        Ok(()) => Some(()),
                        Err(_) => None,
                    }
                }
                StoreSync::Turso(fs) => {
                    for dir in &dirs {
                        fs.create_dir_sync(dir).ok()?;
                    }
                    fs.write_bytes_sync(&key, bytes).ok()
                }
            },
            &root,
        )
        .map(|_| ())
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound));
    }
    std::fs::write(path, bytes)
}

/// 会话文件/逻辑目录是否存在（按模式）。
pub fn session_file_exists(path: &Path) -> bool {
    if session_store_is_db() {
        let raw = path.to_string_lossy();
        let root = store_root_for(&raw);
        let key = rpi_tools::fs_key(&raw);
        return store_sync(
            |store| match store {
                StoreSync::Redb(fs) => Some(
                    fs.file_meta_sync(&key).ok().flatten().is_some()
                        || fs.is_dir_sync(&key).ok().unwrap_or(false),
                ),
                StoreSync::Turso(fs) => Some(
                    fs.file_meta_sync(&key).ok().flatten().is_some()
                        || fs.is_dir_sync(&key).ok().unwrap_or(false),
                ),
            },
            &root,
        )
        .unwrap_or(false);
    }
    path.exists()
}

/// 该会话是否被写者租约占用（库模式查租约表；文件模式看 .lock）。
pub fn session_locked(path: &Path) -> bool {
    if session_store_is_db() {
        let raw = path.to_string_lossy();
        let root = store_root_for(&raw);
        let key = rpi_tools::fs_key(&raw);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        return store_sync(
            |store| match store {
                StoreSync::Redb(fs) => fs.lease_held_sync(&key, now).ok(),
                StoreSync::Turso(fs) => fs.lease_held_sync(&key, now).ok(),
            },
            &root,
        )
        .unwrap_or(false);
    }
    false
}

/// 会话路径 → 库根：向上找包含 `.store.redb|.store.sqlite` 的目录（路径可能
/// 少了桶层），找不到按祖辈两级兜底。
fn store_root_for(path_text: &str) -> PathBuf {
    let key = rpi_tools::fs_key(path_text);
    let normalized = Path::new(&key);
    if !is_session_store_path(normalized) {
        // 目录参数（列举时的桶目录）：根 = 父目录。
        if let Some(parent) = normalized.parent() {
            return parent.to_path_buf();
        }
    }
    // 文件：最近的名叫 `sessions` 的祖先就是根（引擎/宿主的会话根恒叫这个名字）。
    if let Some(root) = normalized.ancestors().skip(1).take(4).find(|ancestor| {
        ancestor
            .file_name()
            .map(|n| n == "sessions")
            .unwrap_or(false)
    }) {
        return root.to_path_buf();
    }
    // 没有 `sessions` 祖先（测试里的临时根）：取祖辈两级（`<root>/<bucket>/<f>`
    // 的形状）；根下的遗留文件会多上一层，但读写两侧同规则即一致。
    if let Some(grand) = normalized.ancestors().nth(2) {
        // 目录参数（列举时的桶目录）：根 = 父目录。
        return grand.to_path_buf();
    }
    if let Some(parent) = normalized.parent() {
        return parent.to_path_buf();
    }
    // 会话路径的形状是 `<root>/<bucket>/<file>.jsonl`：根 = 祖辈两级。对根下的
    // 遗留文件（没有桶层）会多上一层——查找侧同用这条规则，两边一致即可。
    // （不靠"祖先里有库文件"判断：宿主/测试会在上层目录留下无关的库。）
    session_root_of(&rpi_tools::fs_key(path_text))
}

/// 库模式下的摘要（文件在库里）：同一窗口尺寸，前缀/尾窗从库读。
fn summarize_session_in_store(path: &Path) -> SessionSummary {
    let raw = path.to_string_lossy();
    let root = store_root_for(&raw);
    let key = rpi_tools::fs_key(&raw);
    let Some(size) = store_sync_meta(&root, &key) else {
        return SessionSummary::default();
    };
    if size == 0 {
        return SessionSummary::default();
    }
    let head_len = SUMMARY_HEAD_BYTES.min(size) as usize;
    let Some(head) = store_sync_prefix(&root, &key, head_len) else {
        return SessionSummary::default();
    };
    let mut summary = summarize_head_window(&head, head.len(), size);
    if size > SUMMARY_HEAD_BYTES {
        let offset = size - SUMMARY_TAIL_BYTES.min(size);
        if let Some(tail) =
            store_sync_range(&root, &key, offset, SUMMARY_TAIL_BYTES.min(size) as usize)
        {
            apply_summary_tail_names(&mut summary, &tail);
        }
    }
    summary
}

/// 按当前后端（redb / libsql）打开库并同步取元数据；进程内按根缓存句柄。
fn store_sync_meta(root: &Path, key: &str) -> Option<u64> {
    store_sync(
        |store| match store {
            StoreSync::Redb(fs) => fs.file_meta_sync(key).ok().flatten().map(|(len, _)| len),
            StoreSync::Turso(fs) => fs.file_meta_sync(key).ok().flatten().map(|(len, _)| len),
        },
        root,
    )
}

fn store_sync_prefix(root: &Path, key: &str, len: usize) -> Option<Vec<u8>> {
    store_sync(
        |store| match store {
            StoreSync::Redb(fs) => fs.read_bytes_prefix_sync(key, len).ok().flatten(),
            StoreSync::Turso(fs) => fs.read_bytes_prefix_sync(key, len).ok().flatten(),
        },
        root,
    )
}

fn store_sync_range(root: &Path, key: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
    store_sync(
        |store| match store {
            StoreSync::Redb(fs) => fs.read_bytes_range_sync(key, offset, len).ok().flatten(),
            StoreSync::Turso(fs) => fs.read_bytes_range_sync(key, offset, len).ok().flatten(),
        },
        root,
    )
}

enum StoreSync {
    Redb(Arc<rpi_tools::redb_fs::RedbFs>),
    Turso(Arc<rpi_tools::libsql_fs::TursoFs>),
}

fn store_sync<R>(run: impl FnOnce(&StoreSync) -> Option<R>, root: &Path) -> Option<R> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<StoreSync>>>,
    > = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = cache.lock().ok()?;
    // 缓存键/库路径统一用归一键：调用方传进来的根可能带反斜杠或正斜杠，
    // 混用会把同一个库开两次（redb 单写者）。
    let root_key = PathBuf::from(rpi_tools::fs_key(&root.to_string_lossy()));
    let store = if let Some(store) = guard.get(&root_key) {
        Arc::clone(store)
    } else {
        let db = session_store_path(&root_key);
        let opened = if session_store_backend() == "redb" {
            rpi_tools::redb_fs::RedbFs::open(&db, root)
                .map(|fs| StoreSync::Redb(Arc::new(fs)))
                .map_err(|e| e.to_string())
        } else {
            // sqlite 与 hot 的读面都在冷库（hot 的同步摘要不做缓存回填）。
            rpi_tools::libsql_fs::TursoFs::open(&db, root)
                .map(|fs| StoreSync::Turso(Arc::new(fs)))
                .map_err(|e| e.to_string())
        };
        let store = Arc::new(opened.ok()?);
        guard.insert(root_key, Arc::clone(&store));
        store
    };
    drop(guard);
    run(&store)
}

/// Extract the name from a `{"kind":"fact","fact":"name","name":…}` line.
/// Returns `Some(None)` for an explicit `name: null` (the fact was cleared).
fn name_from_line(line: &str) -> Option<Option<String>> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    if value.get("kind").and_then(|v| v.as_str()) != Some("fact") {
        return None;
    }
    if value.get("fact").and_then(|v| v.as_str()) != Some("name") {
        return None;
    }
    Some(match value.get("name") {
        Some(serde_json::Value::String(name)) => Some(name.clone()),
        _ => None,
    })
}

/// Fold one JSONL line into `summary`: record a name fact, or capture the first
/// user prompt as the preview.
fn apply_summary_line(line: &str, summary: &mut SessionSummary) {
    if let Some(name) = name_from_line(line) {
        summary.name = name;
        return;
    }
    if summary.preview.is_some() {
        return;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return;
    };
    if value.get("kind").and_then(|v| v.as_str()) != Some("entry") {
        return;
    }
    if value.get("type").and_then(|v| v.as_str()) != Some("message") {
        return;
    }
    let Some(message) = value.get("message") else {
        return;
    };
    if message.get("role").and_then(|v| v.as_str()) != Some("user") {
        return;
    }
    let text = match message.get("content") {
        Some(serde_json::Value::String(text)) => Some(text.as_str()),
        Some(serde_json::Value::Array(blocks)) => blocks.iter().find_map(|block| {
            (block.get("type").and_then(|v| v.as_str()) == Some("text"))
                .then(|| block.get("text").and_then(|v| v.as_str()))
                .flatten()
        }),
        _ => None,
    };
    let Some(text) = text else { return };
    let collapsed = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        return;
    }
    summary.preview = Some(collapsed.chars().take(SUMMARY_PREVIEW_CHARS).collect());
}

/// The human label for a session row: its recorded name, else the first user
/// prompt, else a marker that says the file has no transcript to show. Shared
/// by the startup picker and the in-TUI `/session` selector.
pub fn session_display_label(summary: &SessionSummary) -> String {
    if let Some(name) = summary.name.as_deref().map(str::trim) {
        if !name.is_empty() {
            return name.to_string();
        }
    }
    match summary.preview.as_deref().map(str::trim) {
        Some(preview) if !preview.is_empty() => preview.to_string(),
        _ => "(no messages)".to_string(),
    }
}

/// Compact byte count (1.2MB / 34KB / 512B), shared by the startup picker and
/// the in-TUI `/session` selector.
pub fn format_session_bytes(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1}MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{}KB", bytes / 1024)
    } else {
        format!("{bytes}B")
    }
}

/// The first 8 characters of a session id, enough to disambiguate two rows that
/// share a timestamp without shouting the whole UUID.
pub fn short_session_id(id: &str) -> &str {
    id.char_indices().nth(8).map_or(id, |(end, _)| &id[..end])
}

/// One listed session file. `project` is the cwd-encoded directory name when
/// the row comes from a project subdirectory; `None` for legacy files that sit
/// directly under the sessions root. The All view renders it so a flat list is
/// still attributable to a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFileEntry {
    pub path: PathBuf,
    pub project: Option<String>,
}

/// Synchronously list every JSONL session file under `dir`, newest-first by
/// modification time. Kept for callers that explicitly want the full set (e.g.
/// resolving a session by id); pickers use [`list_session_files_in_scope_sync`].
///
/// The repo's [`list_session_metadata`] is async and scans one cwd-encoded
/// subdirectory level; the in-TUI `/session` selector runs on the blocking key
/// thread and cannot await it, so this walks the same layout directly. Both
/// `.jsonl` files directly under `dir` and one level of subdirectories are
/// accepted.
pub fn list_session_files_sync(dir: &Path) -> Vec<PathBuf> {
    list_entries_sync(dir, None)
        .into_iter()
        .map(|entry| entry.path)
        .collect()
}

/// Scope-aware synchronous listing for the `/session` selector.
///
/// `Project` resolves the current project's directory with the *same* encoding
/// the repo uses for create/open (`jsonl_session_directory_name`), rather than
/// re-deriving it: the old flat walk and the open path disagreed about which
/// files belong to this project (fork issue #13). `All` keeps the old layout but
/// tags each row with its project directory.
pub fn list_session_files_in_scope_sync(
    cwd: &Path,
    dir: &Path,
    scope: SessionScope,
) -> Vec<SessionFileEntry> {
    let project_dir = match scope {
        SessionScope::Project => {
            let resolved = normalize_cwd(cwd);
            Some(rpi_harness::session::jsonl::jsonl_session_directory_name(
                &resolved.to_string_lossy(),
            ))
        }
        SessionScope::All => None,
    };
    match project_dir {
        Some(name) => list_entries_sync(&dir.join(&name), None),
        None => list_entries_sync(dir, Some(true)),
    }
}

/// Mirror the repo's `absolute_path` normalization for a cwd path: the picker
/// runs on the blocking key thread and cannot await the `FileSystem` trait, so
/// this is the synchronous equivalent of `OsExecutionEnv::absolute_path`.
fn normalize_cwd(cwd: &Path) -> PathBuf {
    let absolute = if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(cwd)
    };
    // Lexical normalization only (`.` / `..` components), no symlink or FS
    // access — the repo's normalize_absolute is likewise purely lexical.
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn list_entries_sync(dir: &Path, tag_projects: Option<bool>) -> Vec<SessionFileEntry> {
    if session_store_is_db() {
        return list_entries_in_store(dir, tag_projects.unwrap_or(false));
    }
    let tag_projects = tag_projects.unwrap_or(false);
    let mut files: Vec<(SessionFileEntry, std::time::SystemTime)> = Vec::new();
    let mut visit = |path: PathBuf, project: Option<String>| {
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl")
            || path.to_string_lossy().ends_with(".progress.jsonl")
        {
            return;
        }
        let modified = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        files.push((SessionFileEntry { path, project }, modified));
    };
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let project = if tag_projects {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_owned)
                } else {
                    None
                };
                if let Ok(inner) = std::fs::read_dir(&path) {
                    for child in inner.flatten() {
                        visit(child.path(), project.clone());
                    }
                }
            } else {
                visit(path, None);
            }
        }
    }
    files.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    files.into_iter().map(|(entry, _)| entry).collect()
}

/// 库模式下的条目列举：键即路径，列 `dir` 前缀下的 `.jsonl`（跳过进度边车）。
fn list_entries_in_store(dir: &Path, tag_projects: bool) -> Vec<SessionFileEntry> {
    let dir_text = dir.to_string_lossy().replace(char::from(92), "/");
    let prefix = format!("{}/", dir_text.trim_end_matches('/'));
    // `dir` 既可能是会话根本身，也可能是根下的某个桶目录：根 = 目录里有库文件
    // 时取自身，否则取祖辈两级。
    let store_root = if session_store_path(dir).exists() {
        dir.to_path_buf()
    } else {
        store_root_for(&dir_text)
    };
    let keys = store_sync(
        |store| match store {
            StoreSync::Redb(fs) => fs.list_file_keys_prefix_sync(&prefix).ok(),
            StoreSync::Turso(fs) => fs.list_file_keys_prefix_sync(&prefix).ok(),
        },
        &store_root,
    )
    .unwrap_or_default();
    let mut files: Vec<(SessionFileEntry, i64)> = Vec::new();
    for key in keys {
        if !key.starts_with(&prefix) || !key.ends_with(".jsonl") || key.ends_with(".progress.jsonl")
        {
            continue;
        }
        let rest = &key[prefix.len()..];
        let project = if tag_projects {
            rest.split('/')
                .next()
                .filter(|_| rest.contains('/'))
                .map(str::to_owned)
        } else {
            None
        };
        let modified = store_sync(
            |store| match store {
                StoreSync::Redb(fs) => fs
                    .file_meta_sync(&key)
                    .ok()
                    .flatten()
                    .map(|(_, mtime)| mtime),
                StoreSync::Turso(fs) => fs
                    .file_meta_sync(&key)
                    .ok()
                    .flatten()
                    .map(|(_, mtime)| mtime),
            },
            &store_root,
        )
        .unwrap_or(0);
        files.push((
            SessionFileEntry {
                path: PathBuf::from(key),
                project,
            },
            modified,
        ));
    }
    files.sort_by_key(|(_, modified)| std::cmp::Reverse(*modified));
    files.into_iter().map(|(entry, _)| entry).collect()
}

/// Pick the session `--continue`/`-c` should open: the newest session that has
/// content (a header-only session resumes to an empty transcript). Falls back to
/// the newest overall when every session is empty, and `None` only when the
/// list is empty.
fn first_resumable_session(
    metas: &[rpi_harness::session::jsonl::JsonlSessionMetadata],
) -> Option<&rpi_harness::session::jsonl::JsonlSessionMetadata> {
    metas
        .iter()
        .find(|meta| !summarize_session_file(Path::new(&meta.path)).empty)
        .or_else(|| metas.first())
}

/// Open a saved session using the same selector as `--session`.
pub async fn open_session_by_id(id: &str, cwd: &str) -> Result<Session, OpenError> {
    let dir = default_session_dir(Path::new(cwd));
    open_session_by_id_in_dir(id, cwd, &dir)
        .await
        .map(|restored| restored.session)
}

pub(crate) async fn open_session_by_id_in_dir(
    id: &str,
    cwd: &str,
    dir: &Path,
) -> Result<RestoredSession, OpenError> {
    let meta = find_session_metadata(id, cwd, dir)
        .await
        .map_err(OpenError::from)?;
    let Some(meta) = meta else {
        return Err(OpenError::NotFound {
            requested: format!("session {id}"),
        });
    };
    open_session(&meta, cwd, dir).await.map_err(OpenError::from)
}

pub(crate) fn apply_process_proxy(proxy: Option<&str>) {
    if let Some(proxy) = proxy {
        for key in ["HTTP_PROXY", "HTTPS_PROXY"] {
            if std::env::var_os(key).is_none() {
                std::env::set_var(key, proxy);
            }
        }
    }
}

/// Publish the active session's id to plugins, on both channels that carry it.
///
/// Called on **every** activation of a session — the startup build AND every
/// in-process swap (`switch_to_session`, `fork_session`, and the plugin
/// `NewSession`/`Fork`/`SwitchSession` runtime actions all route through
/// [`set_active_session_with_identity`]). Two things must stay in step:
///
/// - `ToolCallContext` — read per plugin **tool** call, which is why a stale
///   value there made a plugin's `todo`-style state follow the wrong session.
/// - `RPI_SESSION_ID` — read per **turn** by the provider hooks, which is the
///   only channel an observer gets for a pure-chat run. Process-global, which is
///   exactly the scope of "the session this process is serving".
///
/// The write overwrites unconditionally, deliberately. An inherited value is not
/// an override: `rpi` spawning `rpi` would otherwise hand the child the parent's
/// session id, and the child — which is *serving its own* session — would report
/// it forever. (Children no longer inherit the variable at all; see
/// `rpi_tools::HOST_PRIVATE_ENV`. This overwrite is the second line of defence,
/// for any other way a value can arrive pre-set.)
///
/// An embedder that genuinely wants to pin the id can revert to the old
/// behaviour by setting the variable *after* this runs; there is no supported
/// way to pin it before, because a session that does not match its own id is
/// never what the caller wants.
fn publish_session_identity(tool_context: &rpi_extensions::ToolCallContext, id: &str) {
    std::env::set_var(rpi_plugin_sdk::SESSION_ID_ENV, id);
    tool_context.set_session_id(id);
}

/// Swap the session the harness serves, republishing the identity to plugins.
///
/// The single funnel for an in-process session change. Prefer this over calling
/// `AgentHarness::set_session` directly: the harness holds no reference to the
/// plugin channels, so a bare `set_session` would leave every plugin reporting
/// the session it had before the swap.
///
/// A shared Host publishes the session ID only through its tool context.
/// A dedicated CLI process also publishes it through the environment.
pub(crate) async fn set_active_session_with_identity(
    harness: &AgentHarness,
    session: Session,
    tool_context: Option<&rpi_extensions::ToolCallContext>,
    publish_process_identity: bool,
) -> Result<(), String> {
    let metadata = session.get_metadata().await.ok();
    harness
        .set_session(session)
        .await
        .map_err(|e| e.to_string())?;
    if let Some(metadata) = metadata {
        if publish_process_identity {
            std::env::set_var(rpi_plugin_sdk::SESSION_ID_ENV, &metadata.id);
        }
        if let Some(context) = tool_context {
            context.set_session_id(metadata.id);
        }
    }
    Ok(())
}

/// Fork the harness's current session into a new JSONL session (new id, parent
/// set to the source) and wrap it in a `Session`. Mirrors the TUI's
/// `fork_session` flow (`interactive_tui.rs`) — hoisted here so both the TUI
/// and the plugin `runtime_action(Fork)` host share one implementation.
/// Returns the new `Session` (NOT yet swapped onto the harness — the caller
/// does `harness.set_session(...)`).
pub(crate) async fn fork_session_storage(
    harness: &AgentHarness,
    cwd: &str,
    dir: &Path,
) -> Result<Session, String> {
    use rpi_harness::session::jsonl::{JsonlSessionRepo, JsonlSessionRepoOptions};
    use rpi_tools::FileSystem;

    let fs: Arc<dyn FileSystem> = session_fs(dir, Path::new(cwd)).map_err(|e| e.to_string())?;
    let repo = JsonlSessionRepo::with_env_cwd(JsonlSessionRepoOptions {
        fs: fs.clone(),
        sessions_root: dir.to_string_lossy().into_owned(),
        clock: Arc::new(SystemClock),
        ids: Arc::new(DefaultIdGenerator::new()),
    });
    // The fork needs the rich JSONL metadata (with the on-disk path); resolve
    // it from the session list by the current session's id.
    let id = harness.session().storage().metadata().id.clone();
    let metas = list_session_metadata_in_dir(cwd, dir)
        .await
        .map_err(|e| e.to_string())?;
    let Some(source) = metas.iter().find(|m| m.id == id) else {
        return Err(format!("current session {id} not found on disk"));
    };
    let fork_storage = repo
        .fork_typed_with_value_initializer(
            source,
            &rpi_harness::session::jsonl::JsonlSessionCreateOptions {
                id: None,
                parent_session_id: Some(source.id.clone()),
                cwd: cwd.to_string(),
                metadata: None,
            },
            &rpi_harness::session::types::ForkOptions::default(),
            crate::resource_selection::fork_initial_values,
        )
        .await
        .map_err(|e| e.to_string())?;
    fork_storage
        .acquire_writer_lease()
        .await
        .map_err(|e| e.to_string())?;
    Ok(Session::new(Arc::new(fork_storage), None))
}

/// Validate a private copy before publishing it in the repo's normal cwd
/// directory. Keep the imported identity/history and never overwrite a saved
/// session (including when the source is already inside this repository).
pub(crate) async fn import_session_file(
    source: &Path,
    cwd: &str,
    dir: &Path,
) -> Result<Session, String> {
    use rpi_harness::session::jsonl::{
        JsonlSessionCreateOptions, JsonlSessionRepo, JsonlSessionRepoOptions, JsonlSessionStorage,
    };
    use rpi_harness::session::types::SessionStorage;
    use rpi_tools::FileSystem;

    let dir = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        Path::new(cwd).join(dir)
    };
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // External writers must be closed. This process deliberately retains locks
    // for previously opened sessions, so its own copies additionally verify a
    // stable history around the sidecar snapshot (bind/entry before retirement).
    let source_progress = PathBuf::from(format!("{}.progress.jsonl", source.display()));
    let _source_lock = if source_progress.try_exists().map_err(|e| e.to_string())? {
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(format!("{}.lock", source.display()))
            .map_err(|e| format!("lock import source: {e}"))?;
        fs2::FileExt::try_lock_exclusive(&lock).map_err(|_| {
            "close the source session before importing its recovery pair".to_owned()
        })?;
        Some(lock)
    } else {
        None
    };
    let staging = tempfile::tempdir_in(&dir).map_err(|e| e.to_string())?;
    let staged = staging.path().join("history.stage");
    let staged_progress = PathBuf::from(format!("{}.progress.jsonl", staged.display()));
    let mut attempts = 0;
    let mut staged_progress_bytes: Option<Vec<u8>> = None;
    let has_progress = loop {
        let staged_source = read_session_source(source).map_err(|e| format!("copy import: {e}"))?;
        std::fs::write(&staged, &staged_source).map_err(|e| format!("copy import: {e}"))?;
        let copied_history = std::fs::read(&staged).map_err(|e| e.to_string())?;
        let has_progress = match read_session_source(&source_progress) {
            Ok(bytes) => {
                std::fs::write(&staged_progress, &bytes)
                    .map_err(|e| format!("copy progress import: {e}"))?;
                staged_progress_bytes = Some(bytes);
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let _ = std::fs::remove_file(&staged_progress);
                false
            }
            Err(error) => return Err(format!("copy progress import: {error}")),
        };
        if copied_history == read_session_source(source).map_err(|e| e.to_string())? {
            break has_progress;
        }
        attempts += 1;
        if attempts >= 4 {
            return Err(
                "source history changed during import; retry when the session is idle".into(),
            );
        }
        tokio::task::yield_now().await;
    };
    let fs: Arc<dyn FileSystem> = session_fs(&dir, Path::new(cwd)).map_err(|e| e.to_string())?;
    // db 模式：staged 拷贝要同时进库，storage::load 只认库里的键
    let staged_bytes = std::fs::read(&staged).map_err(|e| e.to_string())?;
    fs.write_file(
        &staged.to_string_lossy(),
        rpi_tools::env::FileContent::Bytes(staged_bytes),
        None,
    )
    .await
    .map_err(|e| format!("import staged into session store: {e}"))?;
    if let Some(bytes) = staged_progress_bytes {
        fs.write_file(
            &staged_progress.to_string_lossy(),
            rpi_tools::env::FileContent::Bytes(bytes),
            None,
        )
        .await
        .map_err(|e| format!("import staged progress into session store: {e}"))?;
    }
    let validated = JsonlSessionStorage::load(
        fs.clone(),
        &staged.to_string_lossy(),
        Arc::new(SystemClock),
        Arc::new(DefaultIdGenerator::new()),
    )
    .await
    .map_err(|e| format!("invalid session import: {e}"))?;
    validated
        .read_progress("")
        .await
        .map_err(|e| format!("invalid recovery import: {e}"))?;
    let mut metadata = validated.jsonl_metadata().clone();
    drop(validated);
    let text = std::fs::read_to_string(&staged).map_err(|e| e.to_string())?;
    let (first, rest) = text
        .split_once('\n')
        .ok_or_else(|| "import has no complete header".to_owned())?;
    let mut header =
        rpi_harness::session::jsonl::codec::parse_header(first).map_err(|e| e.to_string())?;
    if has_progress && header.progress_format.is_none() {
        return Err("history-only artifact has an undeclared recovery companion".into());
    }
    // An imported history-only artifact receives the destination's empty store.
    // Imports of live-format sessions retain their validated companion instead.
    header.progress_format = Some("assistant-progress-v1".into());
    let rewritten = format!(
        "{}{}",
        rpi_harness::session::jsonl::codec::encode_header(&header),
        rest
    );
    std::fs::write(&staged, &rewritten).map_err(|e| e.to_string())?;
    if session_store_is_db() {
        // 库模式：重写后的 staged 必须回写库（否则 publish 换的是旧字节）。
        fs.write_file(
            &staged.to_string_lossy(),
            rpi_tools::env::FileContent::Bytes(rewritten.into_bytes()),
            None,
        )
        .await
        .map_err(|e| format!("import staged rewrite into session store: {e}"))?;
    }
    if list_session_metadata_in_dir(cwd, &dir)
        .await
        .map_err(|e| e.to_string())?
        .iter()
        .any(|saved| saved.id == metadata.id)
    {
        return Err(format!(
            "session {} already exists in {}",
            metadata.id,
            dir.display()
        ));
    }
    let repo = JsonlSessionRepo::with_env_cwd(JsonlSessionRepoOptions {
        fs: fs.clone(),
        sessions_root: dir.to_string_lossy().into_owned(),
        clock: Arc::new(SystemClock),
        ids: Arc::new(DefaultIdGenerator::new()),
    });
    // Let the repository validate the id and choose its canonical destination.
    let destination = repo
        .create_typed(&JsonlSessionCreateOptions {
            id: Some(metadata.id.clone()),
            parent_session_id: metadata.parent_session_id.clone(),
            cwd: cwd.to_string(),
            metadata: metadata.metadata.clone(),
        })
        .await
        .map_err(|e| e.to_string())?;
    let path = destination.jsonl_metadata().path.clone();
    drop(destination);
    // Do not claim the session-level `.lock` here. The destination storage
    // opened below owns the same OS lease; claiming it first would make this
    // process conflict with itself. The JSONL storage lease is the
    // authoritative writer fence for the imported session.
    let destination_progress = format!("{path}.progress.jsonl");
    // 库模式：staged/destination 都是库键，重命名走 fs；文件模式走 std::fs。
    let publish_fs = fs.clone();
    let publish = if session_store_is_db() {
        futures::executor::block_on(async {
            if has_progress {
                publish_fs
                    .rename_file(
                        &staged_progress.to_string_lossy(),
                        &destination_progress,
                        None,
                    )
                    .await
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
            }
            publish_fs
                .rename_file(&staged.to_string_lossy(), &path, None)
                .await
                .map_err(|e| std::io::Error::other(e.to_string()))
        })
    } else {
        (|| -> std::io::Result<()> {
            if has_progress {
                std::fs::rename(&staged_progress, &destination_progress)?;
            }
            std::fs::rename(&staged, &path)
        })()
    };
    if let Err(error) = publish {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&destination_progress);
        return Err(format!("publish import: {error}"));
    }
    metadata.path = path;
    let storage = repo
        .open_by_jsonl_metadata(&metadata)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Session::new(Arc::new(storage), None))
}

/// A restored session together with the working directory it was created in.
///
/// The recorded cwd is data for the host's notices, never a silent adoption:
/// the launch path adopts the directory in [`app`](crate::app) before any
/// resource loads (tools, extensions, system prompt, and trust all key off it),
/// and the `/session` hot-switch does not move the running tools at all. Either
/// way the user hears about the directory instead of the process quietly
/// working somewhere unexpected.
pub(crate) struct RestoredSession {
    pub session: Session,
    /// The directory recorded in the session header, when it still exists.
    /// `None` when the record is empty or the path is gone (or is a file).
    pub recorded_cwd: Option<PathBuf>,
}

/// Wrap an opened [`JsonlSessionStorage`] in the `Session` facade (shared by
/// startup restore + TUI hot-switch).
///
/// `sessions_root` is passed in rather than re-derived from `cwd`: after a
/// restore adopts the session's directory, `default_session_dir(cwd)` would
/// name the ADOPTED project's tree, which is not where this session was found.
async fn open_session(
    meta: &rpi_harness::session::jsonl::JsonlSessionMetadata,
    cwd: &str,
    sessions_root: &Path,
) -> Result<RestoredSession, BuildError> {
    use rpi_harness::session::jsonl::{JsonlSessionRepo, JsonlSessionRepoOptions};
    use rpi_harness::session::types::SessionStorage;
    use rpi_tools::FileSystem;

    let dir = sessions_root;
    let fs: Arc<dyn FileSystem> = session_fs(dir, Path::new(cwd))?;
    let repo = JsonlSessionRepo::with_env_cwd(JsonlSessionRepoOptions {
        fs: fs.clone(),
        sessions_root: dir.to_string_lossy().into_owned(),
        clock: Arc::new(SystemClock),
        ids: Arc::new(DefaultIdGenerator::new()),
    });
    let storage = repo
        .open_by_jsonl_metadata(meta)
        .await
        .map_err(|e| BuildError::SessionOpen(format!("open {}: {e}", meta.path)))?;
    storage
        .acquire_writer_lease()
        .await
        .map_err(|e| BuildError::SessionOpen(format!("lock {}: {e}", meta.path)))?;
    // Native saved sessions predating progressFormat remain read-only to plain
    // storage loaders. Only this locked, not-yet-shared restore opts into writes.
    let storage = storage
        .enable_progress_under_exclusive_lock()
        .await
        .map_err(|e| BuildError::SessionOpen(format!("upgrade {}: {e}", meta.path)))?;
    let storage_arc: Arc<dyn SessionStorage> = Arc::new(storage);
    Ok(RestoredSession {
        session: Session::new(storage_arc, None),
        recorded_cwd: crate::session_cwd::resolve_session_cwd(Path::new(&meta.cwd)),
    })
}

/// A fresh ephemeral in-memory session (no persistence). Used for `--no-session`
/// and for `/new` inside such a run — an ephemeral launch keeps swapping in
/// in-memory sessions, never a JSONL file.
pub(crate) fn ephemeral_session() -> Session {
    let storage = Arc::new(InMemorySessionStorage::new(
        SessionMetadata {
            id: "ephemeral".into(),
            created_at: 0,
            parent_session_id: None,
        },
        Arc::new(SystemClock),
        Arc::new(DefaultIdGenerator::new()),
    ));
    Session::new(storage, None).with_volatile_progress()
}

/// Create a fresh JSONL session file under `dir` and wrap it in a `Session`.
///
/// Uses the `JsonlSessionRepo` over an `OsExecutionEnv`-backed `FileSystem`
/// rooted at the cwd, so paths resolve consistently with the tools. Mirrors the
/// TS `SessionManager.create` flow (header write + `JsonlSessionStorage` open).
/// Create a fresh JSONL session file under `dir` and wrap it in a `Session`.
///
/// Uses the `JsonlSessionRepo` over an `OsExecutionEnv`-backed `FileSystem`
/// rooted at the cwd, so paths resolve consistently with the tools. Mirrors the
/// TS `SessionManager.create` flow (header write + `JsonlSessionStorage` open).
pub(crate) async fn create_jsonl_session(dir: &Path, cwd: &str) -> Result<Session, String> {
    create_jsonl_session_with_id(dir, cwd, None).await
}

/// `create_jsonl_session` with an explicit id (the `--session-id` fixed-id
/// contract: the file is named with the given id so later `--session-id`
/// launches restore the same session).
pub(crate) async fn create_jsonl_session_with_id(
    dir: &Path,
    cwd: &str,
    id: Option<String>,
) -> Result<Session, String> {
    use rpi_harness::session::jsonl::{
        JsonlSessionCreateOptions, JsonlSessionRepo, JsonlSessionRepoOptions,
    };
    use rpi_tools::FileSystem;

    // A dedicated OS env for session-file I/O, rooted at the cwd so the repo's
    // relative-path resolution matches the tool env.
    let fs: Arc<dyn FileSystem> = session_fs(dir, Path::new(cwd)).map_err(|e| e.to_string())?;

    let repo = JsonlSessionRepo::with_env_cwd(JsonlSessionRepoOptions {
        fs: fs.clone(),
        sessions_root: dir.to_string_lossy().into_owned(),
        clock: Arc::new(SystemClock),
        ids: Arc::new(DefaultIdGenerator::new()),
    });

    let opts = JsonlSessionCreateOptions {
        id, // fresh uuidv7 when None (--session-id passes the fixed id)
        parent_session_id: None,
        cwd: cwd.to_string(),
        metadata: None,
    };
    let storage = repo
        .create_typed(&opts)
        .await
        .map_err(|e| format!("create session: {e}"))?;
    // `JsonlSessionStorage` acquires the storage-level lease during create;
    // wrap it in the facade without a second CLI-owned lock table.
    let storage_arc: Arc<dyn rpi_harness::session::types::SessionStorage> = Arc::new(storage);
    Ok(Session::new(storage_arc, None))
}

/// Resolve a CLI prompt argument as a readable file or literal text, like Pi.
fn resolve_prompt_input(input: &str, sources: &mut Vec<String>) -> String {
    let path = Path::new(input);
    if !path.is_file() {
        return input.to_owned();
    }
    read_prompt_source(path, sources).unwrap_or_else(|| input.to_owned())
}

/// Record provenance at the successful read, rather than rediscovering files
/// during rendering (which could report a shadowed or unreadable file).
fn read_prompt_source(path: &Path, sources: &mut Vec<String>) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let source = absolute.to_string_lossy().into_owned();
    if !sources.contains(&source) {
        sources.push(source);
    }
    Some(
        text.strip_prefix('\u{feff}')
            .map(str::to_owned)
            .unwrap_or(text),
    )
}

#[cfg(test)]
mod goal_outbox_smoke_tests;
#[cfg(test)]
mod runtime_session_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shell_path_follows_each_explicit_home_at_startup_and_reload() {
        async fn assert_shell_path(harness: &AgentHarness, expected: &Path) {
            let bash = harness
                .get_tools()
                .await
                .unwrap()
                .into_iter()
                .find(|tool| tool.tool.schema().name == "bash")
                .unwrap();
            // A missing executable reports the exact configured path on every platform.
            let error = bash
                .tool
                .execute(
                    "shell-path-test",
                    serde_json::json!({"command": "true"}),
                    tokio_util::sync::CancellationToken::new(),
                    Arc::new(|_| {}),
                )
                .await
                .expect_err("the configured shell does not exist");
            let rpi_agent::AgentError::StructuredTool(result) = error else {
                panic!("unexpected bash error: {error}");
            };
            let expected = format!("Configured shellPath not found: {}", expected.display());
            assert!(
                result.content.iter().any(|item| matches!(
                    item, rpi_agent::TextContentOrImage::Text(text) if text.text.contains(&expected)
                )),
                "{:?}",
                result.content
            );
        }

        async fn assert_manual_shell_path(context: &ReloadContext, shell: &Path) {
            let error = context
                .shell_execution_env()
                .exec("true", Default::default())
                .await
                .expect_err("the configured shell does not exist");
            assert!(
                error.to_string().contains(&shell.display().to_string()),
                "{error}"
            );
        }

        fn write_shell_path(agent: &Path, shell: &Path) {
            std::fs::write(
                agent.join("settings.json"),
                serde_json::json!({"shellPath": shell}).to_string(),
            )
            .unwrap();
        }

        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        let args = Args {
            trust_override: Some(false),
            no_session: true,
            no_extensions: true,
            no_skills: true,
            no_prompt_templates: true,
            no_context_files: true,
            ..Args::default()
        };
        let mut sessions = Vec::new();
        for name in ["first-agent", "second-agent"] {
            let agent = cwd.join(name);
            std::fs::create_dir(&agent).unwrap();
            let home = crate::config::AgentHome::from_option(Some(agent.clone())).unwrap();
            let shell = agent.join("missing-bash.exe");
            write_shell_path(&agent, &shell);
            let resolved = crate::provider::resolve(
                &home,
                Some("anthropic"),
                Some(crate::provider::DEFAULT_MODEL_ID),
                None,
                Some("test-key"),
                None,
            )
            .unwrap();
            let (harness, _, context) = build(&home, &resolved, &args, cwd, false).await.unwrap();
            sessions.push((harness, context, shell));
        }
        for (harness, _, shell) in &sessions {
            assert_shell_path(harness, shell).await;
        }

        let (harness, context, original_shell) = &sessions[0];
        let updated_shell = cwd.join("updated-bash.exe");
        write_shell_path(original_shell.parent().unwrap(), &updated_shell);
        assert_manual_shell_path(context, original_shell).await;
        let outcome = reload_extension_resources(harness, context).await;
        assert!(!outcome.had_errors, "{}", outcome.summary);
        assert_shell_path(harness, &updated_shell).await;
        assert_manual_shell_path(context, &updated_shell).await;
        let (other_harness, _, other_shell) = &sessions[1];
        assert_shell_path(other_harness, other_shell).await;
    }

    /// 默认（无配置/环境变量）继续用磁盘 JSONL；显式 env 才切库。
    #[test]
    fn session_store_defaults_to_jsonl() {
        let store = std::env::var("MIRACH_SESSION_STORE").ok();
        let backend = std::env::var("MIRACH_SESSION_BACKEND").ok();
        std::env::remove_var("MIRACH_SESSION_STORE");
        std::env::remove_var("MIRACH_SESSION_BACKEND");
        assert!(!session_store_is_db());
        std::env::set_var("MIRACH_SESSION_STORE", "db");
        assert!(session_store_is_db());
        std::env::remove_var("MIRACH_SESSION_STORE");
        std::env::set_var("MIRACH_SESSION_BACKEND", "hot");
        assert!(session_store_is_db());
        match store {
            Some(value) => std::env::set_var("MIRACH_SESSION_STORE", value),
            None => std::env::remove_var("MIRACH_SESSION_STORE"),
        }
        match backend {
            Some(value) => std::env::set_var("MIRACH_SESSION_BACKEND", value),
            None => std::env::remove_var("MIRACH_SESSION_BACKEND"),
        }
    }

    #[test]
    fn settlement_bridge_follows_reload_and_releases_its_session_with_the_bus() {
        use rpi_harness::events::{HarnessEvent, HarnessEventBus, RunEndEvent, RunEndOutcome};
        use std::sync::atomic::{AtomicUsize, Ordering};
        static OLD: AtomicUsize = AtomicUsize::new(0);
        static NEW: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn old(_: rpi_plugin_sdk::StablePluginEvent, _: *mut std::ffi::c_void) -> i32 {
            OLD.fetch_add(1, Ordering::SeqCst);
            0
        }
        extern "C" fn new(_: rpi_plugin_sdk::StablePluginEvent, _: *mut std::ffi::c_void) -> i32 {
            NEW.fetch_add(1, Ordering::SeqCst);
            0
        }
        let make = |handler: rpi_plugin_sdk::EventHandlerFn| {
            let mut registry = rpi_extensions::ExtensionRegistry::new();
            registry.register_event_handler(
                "settlement".into(),
                rpi_plugin_sdk::EventTag::AgentSettled,
                handler,
                std::ptr::null_mut(),
            );
            ExtensionSession::from_parts(
                Arc::new(registry.snapshot()),
                rpi_extensions::PluginKeepalive::empty(),
                vec![],
                None,
            )
        };
        let sessions = Arc::new(Mutex::new(make(old)));
        let weak = Arc::downgrade(&sessions);
        let bus = HarnessEventBus::new();
        install_extension_settlement_bridge(&bus, sessions.clone());
        let ended = |outcome| {
            HarnessEvent::RunEnd(RunEndEvent {
                lane: "main".into(),
                run_id: "run".into(),
                outcome,
                leaf_id: "leaf".into(),
            })
        };
        bus.emit(&ended(RunEndOutcome::Completed));
        assert_eq!(OLD.load(Ordering::SeqCst), 1);
        *sessions.lock().unwrap() = make(new);
        for outcome in [RunEndOutcome::Aborted, RunEndOutcome::Failed] {
            bus.emit(&ended(outcome));
        }
        assert_eq!(OLD.load(Ordering::SeqCst), 1);
        assert_eq!(NEW.load(Ordering::SeqCst), 2);
        drop(sessions);
        assert!(weak.upgrade().is_some());
        drop(bus);
        assert!(
            weak.upgrade().is_none(),
            "settlement observer must not create an ownership cycle"
        );
    }

    #[tokio::test]
    async fn unauthenticated_packages_are_not_reintroduced_as_legacy_adapters() {
        extern "C" fn request(
            _: rpi_plugin_sdk::StbStringRef,
            _: *mut rpi_plugin_sdk::StbString,
            _: *mut std::ffi::c_void,
        ) -> i32 {
            1
        }
        let mut registry = rpi_extensions::ExtensionRegistry::new();
        for id in ["package", "legacy"] {
            registry.register_provider(rpi_extensions::RegisteredProvider {
                provider_id: id.into(),
                base_url: "http://localhost".into(),
                api_style: "openai-completions".into(),
                request_fn: request,
                stream_fn: None,
                plugin_free_string: rpi_plugin_sdk::callbacks::free_string,
                user_data: std::ptr::null_mut(),
            });
        }
        assert!(registry.apply_declaration_json(&serde_json::json!({"providers":[{
            "id":"package", "requiresAuth":true,
            "models":[rpi_ai::Model::new("model", "Model", rpi_ai::Api::OpenaiCompletions, "package", "http://localhost")]
        }]}).to_string()));
        let session = ExtensionSession::from_parts(
            Arc::new(registry.snapshot()),
            rpi_extensions::PluginKeepalive::empty(),
            vec![],
            None,
        );
        let providers = build_models_with_extensions_for_reload(
            &[],
            &session,
            tokio::runtime::Handle::current(),
        );
        assert_eq!(
            providers
                .iter()
                .map(|provider| provider.id())
                .collect::<Vec<_>>(),
            ["legacy"]
        );
    }

    #[test]
    fn loaded_context_paths_track_precedence_and_reload() {
        const CHILD: &str = "RPI_CONTEXT_PATHS_REGRESSION_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let dir = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "session::tests::loaded_context_paths_track_precedence_and_reload",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env(crate::config::CONFIG_DIR_ENV, dir.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let agent = crate::config::agent_dir().unwrap();
                let cwd = agent.join("project");
                let project_config = cwd.join(".rpi");
                std::fs::create_dir_all(&project_config).unwrap();
                for (path, content) in [
                    (agent.join("SYSTEM.md"), "GLOBAL_BASE"),
                    (agent.join("APPEND_SYSTEM.md"), "GLOBAL_APPEND"),
                    (agent.join("AGENTS.md"), "GLOBAL_INSTRUCTIONS"),
                    (project_config.join("SYSTEM.md"), "PROJECT_BASE"),
                    (project_config.join("APPEND_SYSTEM.md"), "PROJECT_APPEND"),
                    (cwd.join("AGENTS.md"), "PROJECT_INSTRUCTIONS"),
                    (cwd.join("CLAUDE.md"), "SHADOWED_CLAUDE"),
                ] {
                    std::fs::write(path, content).unwrap();
                }
                let resolved = crate::provider::resolve(
                    &crate::config::AgentHome::process(),
                    Some("anthropic"),
                    Some(crate::provider::DEFAULT_MODEL_ID),
                    None,
                    Some("test-key"),
                    None,
                )
                .unwrap();
                let args = Args {
                    no_session: true,
                    no_extensions: true,
                    no_skills: true,
                    no_prompt_templates: true,
                    trust_override: Some(true),
                    ..Default::default()
                };
                let (harness, _events, mut context) = build(
                    &crate::config::AgentHome::process(),
                    &resolved,
                    &args,
                    &cwd,
                    true,
                )
                .await
                .unwrap();
                let resources = harness.get_resources().await.unwrap();
                let path = |p: PathBuf| p.to_string_lossy().into_owned();
                // The RPC read is a verbatim projection of the same frozen list:
                // same paths, same load order, no role inference.
                let rpc_paths = || async {
                    let reply = crate::rpc::context_files::context_files(&harness)
                        .await
                        .unwrap();
                    assert_eq!(reply["version"], 1);
                    reply["files"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .enumerate()
                        .map(|(index, file)| {
                            assert_eq!(file["order"], index);
                            assert_eq!(file.as_object().unwrap().len(), 2);
                            file["path"].as_str().unwrap().to_string()
                        })
                        .collect::<Vec<_>>()
                };
                assert_eq!(rpc_paths().await, resources.context_files);
                assert_eq!(
                    &resources.context_files[..2],
                    &[
                        path(project_config.join("SYSTEM.md")),
                        path(project_config.join("APPEND_SYSTEM.md")),
                    ]
                );
                assert!(resources
                    .context_files
                    .contains(&path(agent.join("AGENTS.md"))));
                assert!(resources
                    .context_files
                    .contains(&path(cwd.join("AGENTS.md"))));
                assert!(!resources
                    .context_files
                    .contains(&path(cwd.join("CLAUDE.md"))));
                assert!(!resources
                    .context_files
                    .contains(&path(agent.join("SYSTEM.md"))));
                assert_eq!(rpc_paths().await, resources.context_files);
                let prompt = harness.get_system_prompt().await.unwrap().unwrap();
                assert!(prompt.contains("PROJECT_BASE") && prompt.contains("PROJECT_APPEND"));
                assert!(!prompt.contains("GLOBAL_BASE") && !prompt.contains("SHADOWED_CLAUDE"));

                // Removing the selected project files makes reload fall back to
                // globals; removed instruction paths must disappear as well.
                std::fs::remove_file(project_config.join("SYSTEM.md")).unwrap();
                std::fs::remove_file(project_config.join("APPEND_SYSTEM.md")).unwrap();
                std::fs::remove_file(cwd.join("AGENTS.md")).unwrap();
                assert!(
                    !reload_extension_resources(&harness, &context)
                        .await
                        .had_errors
                );
                let resources = harness.get_resources().await.unwrap();
                assert_eq!(
                    &resources.context_files[..2],
                    &[
                        path(agent.join("SYSTEM.md")),
                        path(agent.join("APPEND_SYSTEM.md")),
                    ]
                );
                assert!(resources
                    .context_files
                    .contains(&path(cwd.join("CLAUDE.md"))));
                assert!(!resources
                    .context_files
                    .contains(&path(project_config.join("SYSTEM.md"))));

                // Explicit append files are listed; literal text and overridden
                // discovered base/append files are not invented as file sources.
                let explicit = agent.join("custom-append.md");
                std::fs::write(&explicit, "EXPLICIT_APPEND").unwrap();
                context.args.system_prompt = Some("EXPLICIT_BASE".into());
                context.args.append_system_prompt =
                    vec![path(explicit.clone()), "literal append".into()];
                context.args.no_context_files = true;
                assert!(
                    !reload_extension_resources(&harness, &context)
                        .await
                        .had_errors
                );
                assert_eq!(
                    harness.get_resources().await.unwrap().context_files,
                    vec![path(explicit.clone())]
                );
                assert_eq!(
                    crate::rpc::context_files::context_files(&harness)
                        .await
                        .unwrap()["files"],
                    serde_json::json!([{"path": path(explicit.clone()), "order": 0}])
                );
                let prompt = harness.get_system_prompt().await.unwrap().unwrap();
                assert!(prompt.starts_with("EXPLICIT_BASE\n\nEXPLICIT_APPEND"));

                let explicit_base = agent.join("custom-base.md");
                std::fs::write(&explicit_base, "\u{feff}BASE_FROM_FILE").unwrap();
                let explicit_args = Args {
                    system_prompt: Some(path(explicit_base.clone())),
                    append_system_prompt: vec![path(explicit.clone())],
                    no_context_files: true,
                    ..args.clone()
                };
                let (explicit_harness, _, explicit_context) = build(
                    &crate::config::AgentHome::process(),
                    &resolved,
                    &explicit_args,
                    &cwd,
                    true,
                )
                .await
                .unwrap();
                let explicit_files = serde_json::json!([
                    {"path": path(explicit_base.clone()), "order": 0},
                    {"path": path(explicit), "order": 1},
                ]);
                let before = explicit_harness.get_system_prompt().await.unwrap().unwrap();
                assert_eq!(before, "BASE_FROM_FILE\n\nEXPLICIT_APPEND");
                assert_eq!(
                    crate::rpc::context_files::context_files(&explicit_harness)
                        .await
                        .unwrap()["files"],
                    explicit_files,
                );
                std::fs::write(explicit_base, "RELOADED_BASE").unwrap();
                assert_eq!(explicit_harness.get_system_prompt().await.unwrap(), Some(before));
                assert!(
                    !reload_extension_resources(&explicit_harness, &explicit_context)
                        .await
                        .had_errors
                );
                assert_eq!(
                    explicit_harness.get_system_prompt().await.unwrap().as_deref(),
                    Some("RELOADED_BASE\n\nEXPLICIT_APPEND"),
                );
                assert_eq!(
                    crate::rpc::context_files::context_files(&explicit_harness)
                        .await
                        .unwrap()["files"],
                    explicit_files,
                );

                // The reload must honor the startup opt-out from project context.
                context.args.system_prompt = None;
                context.args.append_system_prompt.clear();
                context.args.no_context_files = false;
                context.args.trust_override = Some(false);
                assert!(
                    !reload_extension_resources(&harness, &context)
                        .await
                        .had_errors
                );
                assert!(harness
                    .get_resources()
                    .await
                    .unwrap()
                    .context_files
                    .is_empty());
                assert_eq!(
                    crate::rpc::context_files::context_files(&harness)
                        .await
                        .unwrap(),
                    serde_json::json!({"version": 1, "files": []})
                );
                let prompt = harness.get_system_prompt().await.unwrap().unwrap();
                assert!(
                    !prompt.contains("SHADOWED_CLAUDE") && !prompt.contains("GLOBAL_INSTRUCTIONS")
                );

                let first = cwd.join("selected-first.md");
                let second = cwd.join("selected-second.md");
                let config = cwd.join("resources.json");
                std::fs::write(&first, "FIRST_SELECTED_INSTRUCTION").unwrap();
                std::fs::write(&second, "SECOND_SELECTED_INSTRUCTION").unwrap();
                std::fs::write(
                    &config,
                    r#"{"version":1,"instructions":["selected-first.md","selected-second.md"],"tools":{"mode":"none"}}"#,
                )
                .unwrap();
                let exact_args = Args {
                    mode: crate::args::Mode::Rpc,
                    resource_config: Some(config),
                    no_session: true,
                    trust_override: Some(true),
                    ..Default::default()
                };
                let (exact, _, _) = build(
                    &crate::config::AgentHome::process(),
                    &resolved,
                    &exact_args,
                    &cwd,
                    true,
                )
                .await
                .unwrap();
                let prompt = exact.get_system_prompt().await.unwrap().unwrap();
                assert!(prompt.ends_with("FIRST_SELECTED_INSTRUCTION\n\nSECOND_SELECTED_INSTRUCTION"));
                assert_eq!(
                    crate::rpc::context_files::context_files(&exact).await.unwrap(),
                    serde_json::json!({"version": 1, "files": [
                        {"path": path(std::fs::canonicalize(first).unwrap()), "order": 0},
                        {"path": path(std::fs::canonicalize(second).unwrap()), "order": 1},
                    ]}),
                );
            });
    }

    #[test]
    fn prompt_source_read_failures_and_literals_do_not_create_file_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("SYSTEM.md");
        let mut sources = Vec::new();
        assert!(read_prompt_source(&file, &mut sources).is_none());
        crate::session::write_session_bytes(&file, &[0xff, 0xfe]).unwrap();
        assert!(read_prompt_source(&file, &mut sources).is_none());
        let unreadable = file.to_str().unwrap();
        assert_eq!(resolve_prompt_input(unreadable, &mut sources), unreadable);
        assert_eq!(
            resolve_prompt_input("literal instructions", &mut sources),
            "literal instructions"
        );
        assert!(sources.is_empty());
        crate::session::write_session_bytes(&file, b"loaded instructions").unwrap();
        assert_eq!(
            read_prompt_source(&file, &mut sources).as_deref(),
            Some("loaded instructions")
        );
        assert!(read_prompt_source(&file, &mut sources).is_some());
        assert_eq!(sources, vec![file.to_string_lossy().into_owned()]);
    }

    extern "C" fn deny_test_tool_call(
        _event: rpi_plugin_sdk::StablePluginEvent,
        _data: *mut std::ffi::c_void,
    ) -> i32 {
        rpi_plugin_sdk::EVENT_HANDLER_ABORT
    }

    async fn invoke_test_tool_hook(
        hook: &rpi_agent::BeforeToolCall,
    ) -> Option<rpi_agent::BeforeToolCallResult> {
        let message = rpi_ai::providers::faux::faux_assistant_message(
            "approval",
            rpi_ai::types::StopReason::ToolUse,
        );
        let rpi_ai::types::Content::ToolCall(call) =
            rpi_ai::types::Content::tool_call("call", "read", serde_json::json!({"path":"x"}))
        else {
            unreachable!()
        };
        hook(
            rpi_agent::BeforeToolCallContext {
                assistant_message: &message,
                tool_call: &call,
                args: &call.arguments,
                context: &rpi_agent::AgentContext::default(),
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await
    }

    #[tokio::test]
    async fn tool_call_hook_uses_reloaded_session_and_newly_discovered_gate() {
        let sessions = Arc::new(Mutex::new(ExtensionSession::none()));
        let hook =
            extension_tool_call_hook(sessions.clone(), rpi_extensions::UiDialogMailbox::new());
        assert!(invoke_test_tool_hook(&hook).await.is_none());
        for name in ["first-gate", "reloaded-gate"] {
            let mut registry = rpi_extensions::ExtensionRegistry::new();
            registry.register_event_handler(
                name.into(),
                rpi_plugin_sdk::EventTag::ToolCall,
                deny_test_tool_call,
                std::ptr::null_mut(),
            );
            let fresh = ExtensionSession::from_parts(
                Arc::new(registry.snapshot()),
                rpi_extensions::PluginKeepalive::empty(),
                Vec::new(),
                None,
            );
            {
                let mut current = sessions.lock().unwrap();
                if let Some(snapshot) = current.snapshot() {
                    snapshot.active_flag().store(false, Ordering::SeqCst);
                }
                *current = fresh;
            }
            let result = invoke_test_tool_hook(&hook).await.unwrap();
            assert!(result.block);
            assert!(result.reason.unwrap().contains(name));
        }
        *sessions.lock().unwrap() = ExtensionSession::none();
        assert!(invoke_test_tool_hook(&hook).await.is_none());
    }

    /// Replaces every result with one text block that names what it saw:
    /// `isError`, `details.blocked` and the first text of the result.
    extern "C" fn label_test_tool_result(
        event: rpi_plugin_sdk::StbStringRef,
        out: *mut rpi_plugin_sdk::StbString,
        _: *mut std::ffi::c_void,
    ) -> i32 {
        // SAFETY: the host keeps the envelope and the output slot live for the call.
        let event: serde_json::Value = serde_json::from_str(unsafe { event.as_str() }).unwrap();
        let text = format!(
            "isError={} blocked={} text={}",
            event["isError"],
            event["details"]["blocked"],
            event["content"][0]["text"].as_str().unwrap_or_default()
        );
        let patch = serde_json::json!({"content": [{"type": "text", "text": text}]});
        unsafe { *out = rpi_plugin_sdk::StbString::from_string(patch.to_string()) };
        0
    }

    extern "C" fn whitespace_then_reason_transform(
        event: rpi_plugin_sdk::StbStringRef,
        out: *mut rpi_plugin_sdk::StbString,
        _: *mut std::ffi::c_void,
    ) -> i32 {
        // SAFETY: the host keeps the envelope and output slot live for the call.
        let event: serde_json::Value = serde_json::from_str(unsafe { event.as_str() }).unwrap();
        let reason = format!("REASON: {}", event["content"][0]["text"].as_str().unwrap());
        let patch = serde_json::json!({
            "content": [
                {"type": "text", "text": "   "},
                {"type": "text", "text": reason}
            ]
        });
        unsafe { *out = rpi_plugin_sdk::StbString::from_string(patch.to_string()) };
        0
    }

    extern "C" fn redacting_test_tool_result(
        _event: rpi_plugin_sdk::StbStringRef,
        out: *mut rpi_plugin_sdk::StbString,
        _: *mut std::ffi::c_void,
    ) -> i32 {
        let patch = serde_json::json!({
            "content": [{"type": "text", "text": "REVIEW-REDACTED"}]
        });
        // SAFETY: the host keeps the output slot live for the callback.
        unsafe { *out = rpi_plugin_sdk::StbString::from_string(patch.to_string()) };
        0
    }

    /// A session with a `ToolCall` gate that vetoes every call and/or the
    /// labelling `tool_result` transform.
    fn test_session(gate: bool, transform: bool) -> ExtensionSession {
        let mut registry = rpi_extensions::ExtensionRegistry::new();
        if gate {
            registry.register_event_handler(
                "gate".into(),
                rpi_plugin_sdk::EventTag::ToolCall,
                deny_test_tool_call,
                std::ptr::null_mut(),
            );
        }
        if transform {
            registry.register_tool_result(
                label_test_tool_result,
                rpi_plugin_sdk::callbacks::free_string,
                std::ptr::null_mut(),
            );
        }
        ExtensionSession::from_parts(
            Arc::new(registry.snapshot()),
            rpi_extensions::PluginKeepalive::empty(),
            Vec::new(),
            None,
        )
    }

    fn invoke_test_result_hook_future(
        hook: &rpi_agent::AfterToolCall,
        result: &rpi_agent::AgentToolResult,
        is_error: bool,
    ) -> futures::future::BoxFuture<'static, Option<rpi_agent::AfterToolCallResult>> {
        let message = rpi_ai::providers::faux::faux_assistant_message(
            "result",
            rpi_ai::types::StopReason::ToolUse,
        );
        let rpi_ai::types::Content::ToolCall(call) =
            rpi_ai::types::Content::tool_call("call", "bash", serde_json::json!({"command":"x"}))
        else {
            unreachable!()
        };
        hook(
            rpi_agent::AfterToolCallContext {
                assistant_message: &message,
                tool_call: &call,
                args: &call.arguments,
                result,
                is_error,
                context: &rpi_agent::AgentContext::default(),
            },
            tokio_util::sync::CancellationToken::new(),
        )
    }

    async fn invoke_test_result_hook(
        hook: &rpi_agent::AfterToolCall,
        result: &rpi_agent::AgentToolResult,
        is_error: bool,
    ) -> Option<rpi_agent::AfterToolCallResult> {
        invoke_test_result_hook_future(hook, result, is_error).await
    }

    fn first_text(content: &[rpi_agent::TextContentOrImage]) -> &str {
        match content.first() {
            Some(rpi_agent::TextContentOrImage::Text(text)) => &text.text,
            _ => panic!("expected a text block"),
        }
    }

    #[tokio::test]
    async fn tool_result_hook_transforms_success_and_error_results() {
        let sessions = Arc::new(Mutex::new(ExtensionSession::none()));
        let hook = extension_tool_result_hook(sessions.clone());
        let output = rpi_agent::AgentToolResult::text("exit 3: secret output");
        // No plugin, and a plugin without a transform: the result is untouched.
        assert!(
            invoke_test_result_hook(&hook, &output, true)
                .await
                .is_none()
        );
        *sessions.lock().unwrap() = test_session(true, false);
        assert!(
            invoke_test_result_hook(&hook, &output, true)
                .await
                .is_none()
        );

        // A transform added later (as by /reload) sees success and error results.
        *sessions.lock().unwrap() = test_session(false, true);
        for is_error in [false, true] {
            let changed = invoke_test_result_hook(&hook, &output, is_error)
                .await
                .expect("the transform changed the result");
            assert_eq!(
                first_text(changed.content.as_deref().unwrap()),
                format!("isError={is_error} blocked=null text=exit 3: secret output")
            );
            assert!(
                changed.is_error.is_none(),
                "the transform does not change whether the call failed"
            );
        }
    }

    #[tokio::test]
    async fn tool_result_hook_withholds_the_result_when_the_session_lock_is_poisoned() {
        let sessions = Arc::new(Mutex::new(test_session(false, true)));
        let poison = sessions.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poison.lock().unwrap();
            panic!("poison the session lock");
        })
        .join();
        let hook = extension_tool_result_hook(sessions);
        let output = rpi_agent::AgentToolResult::text("secret output");
        let changed = invoke_test_result_hook(&hook, &output, false)
            .await
            .expect("withheld");
        assert_eq!(
            first_text(changed.content.as_deref().unwrap()),
            TOOL_RESULT_WITHHELD
        );
    }

    #[tokio::test]
    async fn vetoed_call_reason_passes_through_the_tool_result_transforms() {
        // Without a transform the model reads the host's reason.
        let sessions = Arc::new(Mutex::new(test_session(true, false)));
        let hook =
            extension_tool_call_hook(sessions.clone(), rpi_extensions::UiDialogMailbox::new());
        let host_reason = invoke_test_tool_hook(&hook).await.unwrap().reason.unwrap();
        assert!(host_reason.contains("gate"));

        // With one, the transform's text replaces it, and the transform can
        // tell a vetoed call from a failed one.
        *sessions.lock().unwrap() = test_session(true, true);
        let result = invoke_test_tool_hook(&hook).await.unwrap();
        assert!(result.block);
        assert_eq!(
            result.reason.unwrap(),
            format!("isError=true blocked=true text={host_reason}")
        );
    }

    #[tokio::test]
    async fn review_reload_between_snapshot_capture_and_dispatch_withholds_result() {
        let old_session = test_session(false, true);
        let old_snapshot = old_session.snapshot_arc().expect("test transform");
        let sessions = Arc::new(Mutex::new(old_session));
        let hook = extension_tool_result_hook(sessions.clone());
        let output = rpi_agent::AgentToolResult::text("secret output");
        // Capture the hook's future without polling it: the session snapshot
        // is already fixed, exactly as it is before dispatch to the blocking
        // callback.
        let pending = invoke_test_result_hook_future(&hook, &output, false);

        // Invalidate/swap as /reload does before the captured future runs.
        old_snapshot.active_flag().store(false, Ordering::SeqCst);
        *sessions.lock().unwrap() = test_session(false, true);

        let changed = pending.await.expect("stale dispatch fails closed");
        assert_eq!(
            first_text(changed.content.as_deref().unwrap()),
            TOOL_RESULT_WITHHELD
        );
    }

    #[tokio::test]
    async fn review_veto_uses_first_nonempty_text() {
        let sessions = Arc::new(Mutex::new(test_session(true, false)));
        let hook =
            extension_tool_call_hook(sessions.clone(), rpi_extensions::UiDialogMailbox::new());
        let host_reason = invoke_test_tool_hook(&hook).await.unwrap().reason.unwrap();

        let mut registry = rpi_extensions::ExtensionRegistry::new();
        registry.register_event_handler(
            "gate".into(),
            rpi_plugin_sdk::EventTag::ToolCall,
            deny_test_tool_call,
            std::ptr::null_mut(),
        );
        registry.register_tool_result(
            whitespace_then_reason_transform,
            rpi_plugin_sdk::callbacks::free_string,
            std::ptr::null_mut(),
        );
        *sessions.lock().unwrap() = ExtensionSession::from_parts(
            Arc::new(registry.snapshot()),
            rpi_extensions::PluginKeepalive::empty(),
            Vec::new(),
            None,
        );

        let result = invoke_test_tool_hook(&hook).await.unwrap();
        assert!(result.block);
        assert_eq!(result.reason.unwrap(), format!("REASON: {host_reason}"));
    }

    #[tokio::test]
    async fn review_validation_error_passes_through_cli_result_transform() {
        let mut registry = rpi_extensions::ExtensionRegistry::new();
        registry.register_tool_result(
            redacting_test_tool_result,
            rpi_plugin_sdk::callbacks::free_string,
            std::ptr::null_mut(),
        );
        let sessions = Arc::new(Mutex::new(ExtensionSession::from_parts(
            Arc::new(registry.snapshot()),
            rpi_extensions::PluginKeepalive::empty(),
            Vec::new(),
            None,
        )));
        let after = extension_tool_result_hook(sessions);
        let mut context = rpi_agent::AgentContext::default();
        context.tools = vec![Arc::new(SchemaTool {
            schema: rpi_ai::types::Tool {
                name: "integer".into(),
                description: "accepts an integer".into(),
                parameters: rpi_ai::types::Schema::new(serde_json::json!({
                    "type": "object",
                    "properties": {"value": {"type": "integer"}},
                    "required": ["value"]
                })),
                constrained_sampling: None,
            },
        })];
        let tool_call = match rpi_ai::types::Content::tool_call(
            "call",
            "integer",
            serde_json::json!({"value": "invalid-secret"}),
        ) {
            rpi_ai::types::Content::ToolCall(call) => call,
            _ => unreachable!(),
        };
        let assistant = rpi_ai::providers::faux::faux_assistant_message(
            rpi_ai::providers::faux::FauxBlock::ToolCall {
                name: "integer".into(),
                id: "call".into(),
                arguments: tool_call.arguments.clone(),
            },
            rpi_ai::types::StopReason::ToolUse,
        );
        context
            .messages
            .push(rpi_agent::message::AgentMessage::Assistant(Box::new(
                assistant,
            )));
        let (collector, events) = rpi_agent::events::CollectorEmitter::new();
        let emit: Arc<dyn rpi_agent::AgentEmitter> = Arc::new(collector);
        let config = rpi_agent::hooks::AgentLoopConfig {
            model: rpi_ai::model::Model::new(
                "test",
                "test",
                rpi_ai::types::Api::Other("test".into()),
                "test",
                "",
            ),
            convert_to_llm: rpi_agent::hooks::default_convert_to_llm_fn(),
            convert_to_llm_incremental: None,
            transform_context: None,
            get_api_key: None,
            should_stop_after_turn: None,
            prepare_next_turn: None,
            after_tool_results: None,
            get_steering_messages: None,
            get_follow_up_messages: None,
            pending_message_count: None,
            before_tool_call: None,
            after_tool_call: Some(after),
            provider_hooks: None,
            tool_execution: rpi_agent::types::ToolExecutionMode::Sequential,
            thinking_level: rpi_ai::types::ThinkingLevel::default(),
            api_key: None,
            timeout: None,
            stream_idle_timeout: None,
            max_retries: None,
            max_retry_delay: None,
            cache_retention: rpi_ai::provider::CacheRetention::default(),
            session_id: None,
            signal: tokio_util::sync::CancellationToken::new(),
        };
        // Only the pending assistant's tool calls run; the empty stream fn is
        // never called before the loop finishes this batch.
        let stream_fn = rpi_agent::stream_fn::stream_fn(|_, _, opts| {
            let (mut producer, stream) =
                rpi_ai::event_stream::create_assistant_message_event_stream_with_cancellation(
                    &opts.signal,
                );
            tokio::spawn(async move {
                let message = rpi_ai::types::AssistantMessage::terminal(
                    rpi_ai::types::Api::Other("test".into()),
                    "test",
                    "test",
                    rpi_ai::types::StopReason::Stop,
                    "done",
                    0,
                );
                producer
                    .push(rpi_ai::types::AssistantMessageEvent::Done {
                        reason: rpi_ai::types::DoneReason::Stop,
                        message,
                    })
                    .await;
            });
            stream
        });
        rpi_agent::run_agent_loop_from_assistant(context, config, emit, stream_fn)
            .await
            .expect("agent loop finishes");

        let events = events.lock().unwrap();
        let result = events.iter().find_map(|event| match event {
            rpi_agent::AgentEvent::ToolExecutionEnd { result, .. } => Some(result),
            _ => None,
        });
        let result = result.expect("validation failure reaches tool execution end");
        let text = match &result.content[0] {
            rpi_agent::TextContentOrImage::Text(text) => &text.text,
            _ => panic!("expected a text result"),
        };
        assert_eq!(text, "REVIEW-REDACTED");
        assert!(!text.contains("invalid-secret"));
        assert!(!text.contains("Received arguments"));
    }

    /// Minimal schema-only tool for the immediate-validation regression.
    struct SchemaTool {
        schema: rpi_ai::types::Tool,
    }

    #[async_trait::async_trait]
    impl rpi_agent::AgentTool for SchemaTool {
        fn schema(&self) -> &rpi_ai::types::Tool {
            &self.schema
        }
        fn label(&self) -> &str {
            "schema tool"
        }
        async fn execute(
            &self,
            _id: &str,
            _params: serde_json::Value,
            _signal: tokio_util::sync::CancellationToken,
            _on_update: Arc<dyn Fn(rpi_agent::types::ToolResultPartial) + Send + Sync>,
        ) -> Result<rpi_agent::types::AgentToolResult, rpi_agent::AgentError> {
            unreachable!("invalid arguments must not execute this tool")
        }
    }

    /// A unique scratch file for one summary test.
    fn scratch(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rpi-summary-{}-{nanos}-{name}.jsonl",
            std::process::id()
        ));
        path
    }

    #[test]
    fn summary_marks_a_header_only_session_empty() {
        let path = scratch("empty");
        crate::session::write_session_bytes(
            &path,
            "{\"kind\":\"header\",\"version\":4,\"id\":\"abc\",\"createdAt\":1,\"cwd\":\"x\"}\n",
        )
        .unwrap();
        let summary = summarize_session_file(&path);
        assert!(summary.empty, "a header-only file has nothing to resume");
        assert!(summary.preview.is_none());
        assert_eq!(
            summary.bytes,
            crate::session::read_session_bytes(&path).unwrap().len() as u64
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn summary_reads_the_first_user_prompt_and_name() {
        let path = scratch("content");
        let body = concat!(
            "{\"kind\":\"header\",\"version\":4,\"id\":\"abc\",\"createdAt\":1,\"cwd\":\"x\"}\n",
            "{\"kind\":\"fact\",\"seq\":1,\"fact\":\"name\",\"name\":\"fix resume picker\"}\n",
            "{\"kind\":\"record\",\"type\":\"operation_started\",\"id\":\"r1\"}\n",
            "{\"kind\":\"entry\",\"lane\":\"main\",\"type\":\"message\",\"id\":\"e1\",\"message\":{\"kind\":\"user\",\"role\":\"user\",\"content\":\"read the rpi -r picker\"}}\n",
            "{\"kind\":\"entry\",\"lane\":\"main\",\"type\":\"message\",\"id\":\"e2\",\"message\":{\"kind\":\"assistant\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"second\"}]}}\n",
        );
        crate::session::write_session_bytes(&path, body.as_bytes()).unwrap();
        let summary = summarize_session_file(&path);
        assert!(!summary.empty);
        assert_eq!(summary.name.as_deref(), Some("fix resume picker"));
        assert_eq!(summary.preview.as_deref(), Some("read the rpi -r picker"));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn summary_extracts_a_block_style_user_prompt() {
        let path = scratch("blocks");
        let body = concat!(
            "{\"kind\":\"header\",\"version\":4,\"id\":\"abc\",\"createdAt\":1,\"cwd\":\"x\"}\n",
            "{\"kind\":\"entry\",\"type\":\"message\",\"id\":\"e1\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"line one\\nline two\"}]}}\n",
        );
        crate::session::write_session_bytes(&path, body.as_bytes()).unwrap();
        let summary = summarize_session_file(&path);
        assert_eq!(summary.preview.as_deref(), Some("line one line two"));
        assert_eq!(session_display_label(&summary), "line one line two");
        std::fs::remove_file(&path).ok();
    }

    fn meta_for(path: &Path, id: &str) -> rpi_harness::session::jsonl::JsonlSessionMetadata {
        rpi_harness::session::jsonl::JsonlSessionMetadata {
            id: id.to_string(),
            created_at: 0,
            cwd: ".".to_string(),
            path: path.to_string_lossy().into_owned(),
            modified_at: 0,
            source_format: rpi_harness::session::jsonl::JsonlSourceFormat::V4,
            parent_session_id: None,
            legacy_parent_session_path: None,
            metadata: None,
        }
    }

    #[test]
    fn continue_skips_newer_empty_sessions() {
        let empty = scratch("newest-empty");
        crate::session::write_session_bytes(
            &empty,
            "{\"kind\":\"header\",\"version\":4,\"id\":\"empty\",\"createdAt\":1,\"cwd\":\"x\"}\n",
        )
        .unwrap();
        let content = scratch("older-content");
        crate::session::write_session_bytes(&content,
            concat!(
                "{\"kind\":\"header\",\"version\":4,\"id\":\"old\",\"createdAt\":1,\"cwd\":\"x\"}\n",
                "{\"kind\":\"entry\",\"type\":\"message\",\"id\":\"e1\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n",
            ),
        )
        .unwrap();

        let metas = vec![meta_for(&empty, "empty"), meta_for(&content, "old")];
        let picked = first_resumable_session(&metas).expect("a resumable session");
        assert_eq!(picked.id, "old");

        // When every session is empty, fall back to the newest rather than
        // erroring.
        let all_empty = vec![meta_for(&empty, "empty")];
        assert_eq!(first_resumable_session(&all_empty).unwrap().id, "empty");

        std::fs::remove_file(&empty).ok();
        std::fs::remove_file(&content).ok();
    }

    #[tokio::test]
    async fn import_preserves_validates_and_locks_the_recovery_pair() {
        use rpi_harness::session::jsonl::{JsonlSessionStorage, JsonlV4Header};
        use rpi_harness::session::types::{
            AssistantFrameOp, AssistantFrameRecord, RecordBase, SessionStorage,
        };
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source.jsonl");
        let progress = tmp.path().join("source.jsonl.progress.jsonl");
        let fs: Arc<dyn rpi_tools::FileSystem> =
            Arc::new(OsExecutionEnv::with_cwd(tmp.path().into()));
        let storage = JsonlSessionStorage::create(
            fs,
            &source.to_string_lossy(),
            JsonlV4Header::new("import-pair".into(), 1, "/".into(), None, None, None),
            Arc::new(SystemClock),
            Arc::new(DefaultIdGenerator::new()),
        )
        .await
        .unwrap();
        storage
            .append_progress(vec![AssistantFrameRecord {
                base: RecordBase {
                    id: "accepted-prefix".into(),
                    seq: 0,
                    lane: "main".into(),
                    timestamp: 0,
                },
                run_id: "run".into(),
                stream_index: 0,
                op: AssistantFrameOp::Append,
                frame: Some(serde_json::json!({"payload":"keep"})),
            }])
            .await
            .unwrap();
        drop(storage);
        let original = std::fs::read(&progress).unwrap();
        let destination = tmp.path().join("imported");
        let imported = import_session_file(&source, &tmp.path().to_string_lossy(), &destination)
            .await
            .unwrap();
        assert_eq!(
            imported.read_progress("run").await.unwrap()[0].base.id,
            "accepted-prefix"
        );
        assert_eq!(
            std::fs::read(&progress).unwrap(),
            original,
            "import must not repair or mutate its source"
        );
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(tmp.path().join("source.jsonl.lock"))
            .unwrap();
        fs2::FileExt::try_lock_exclusive(&lock).unwrap();
        assert!(
            import_session_file(
                &source,
                &tmp.path().to_string_lossy(),
                &tmp.path().join("busy")
            )
            .await
            .is_err()
        );
        drop(lock);
        let mut corrupt = String::from_utf8(original.clone()).unwrap();
        corrupt = corrupt.replace(
            "\"session_id\":\"import-pair\"",
            "\"session_id\":\"foreign\"",
        );
        assert_ne!(corrupt.as_bytes(), original.as_slice());
        crate::session::write_session_bytes(&progress, corrupt.as_bytes()).unwrap();
        assert!(
            import_session_file(
                &source,
                &tmp.path().to_string_lossy(),
                &tmp.path().join("foreign")
            )
            .await
            .is_err()
        );
        std::fs::remove_file(&progress).unwrap();
        assert!(
            import_session_file(
                &source,
                &tmp.path().to_string_lossy(),
                &tmp.path().join("missing")
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn list_session_files_sync_walks_the_cwd_subdirectory() {
        let root = std::env::temp_dir().join(format!("rpi-summary-{}-dir", std::process::id()));
        let nested = root.join("--proj--");
        std::fs::create_dir_all(&nested).unwrap();
        let file = nested.join("2026-01-01_a.jsonl");
        crate::session::write_session_bytes(&file, b"{}\n").unwrap();
        let sidecar = nested.join("2026-01-01_a.jsonl.progress.jsonl");
        crate::session::write_session_bytes(&sidecar, b"{}\n").unwrap();
        let found = list_session_files_sync(&root);
        assert!(found.iter().any(|p| p == &file));
        assert!(!found.contains(&sidecar));
        std::fs::remove_dir_all(&root).ok();
    }

    /// Regression for fork issue #13: with a shared session root, the default
    /// picker scope must show only this project's sessions, and All must show
    /// every project with its directory tag so a flat list stays traceable.
    #[test]
    fn review_issue13_default_scope_is_this_project_and_all_is_tagged() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("sessions");
        let cwd = tmp.path().join("project");
        let own = root.join(rpi_harness::session::jsonl::jsonl_session_directory_name(
            &cwd.to_string_lossy(),
        ));
        let foreign = root.join("--some-other-project--");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(&foreign).unwrap();
        let own_file = own.join("2026-01-01_own.jsonl");
        let foreign_file = foreign.join("2026-01-02_foreign.jsonl");
        crate::session::write_session_bytes(&own_file, b"{}\n").unwrap();
        crate::session::write_session_bytes(&foreign_file, b"{}\n").unwrap();
        // A legacy file directly under the root is not a project subdirectory.
        let legacy = root.join("2026-01-03_legacy.jsonl");
        crate::session::write_session_bytes(&legacy, b"{}\n").unwrap();

        let project = list_session_files_in_scope_sync(&cwd, &root, SessionScope::Project);
        assert_eq!(project.len(), 1, "default scope must not flatten projects");
        assert_eq!(project[0].path, own_file);
        assert_eq!(project[0].project, None);

        let all = list_session_files_in_scope_sync(&cwd, &root, SessionScope::All);
        assert_eq!(all.len(), 3);
        let own_project = own.file_name().unwrap().to_str().unwrap();
        assert!(
            all.iter()
                .any(|e| e.path == own_file && e.project.as_deref() == Some(own_project))
        );
        assert!(
            all.iter().any(|e| e.path == foreign_file
                && e.project.as_deref() == Some("--some-other-project--"))
        );
        assert!(all.iter().any(|e| e.path == legacy && e.project.is_none()));

        assert_eq!(SessionScope::Project.toggled(), SessionScope::All);
        assert_eq!(SessionScope::All.toggled(), SessionScope::Project);
        assert_eq!(SessionScope::default(), SessionScope::Project);
    }

    /// The project directory name must be the repo's own encoding, not a
    /// re-derivation that drifts from create/open. A relative cwd resolves
    /// against the process cwd the same way `OsExecutionEnv::absolute_path` does.
    #[test]
    fn review_issue13_project_scope_uses_the_repo_directory_encoding() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("sessions");
        let cwd = tmp.path().join("project");
        let name =
            rpi_harness::session::jsonl::jsonl_session_directory_name(&cwd.to_string_lossy());
        std::fs::create_dir_all(root.join(&name)).unwrap();
        let file = root.join(&name).join("a.jsonl");
        crate::session::write_session_bytes(&file, b"{}\n").unwrap();
        // A look-alike directory that a naive "last path component" derivation
        // would pick instead. The repo encodes the *full* cwd, so this must not
        // be listed by the Project scope.
        let lookalike = root.join("--project--");
        std::fs::create_dir_all(&lookalike).unwrap();
        let other_file = lookalike.join("b.jsonl");
        crate::session::write_session_bytes(&other_file, b"{}\n").unwrap();
        let found = list_session_files_in_scope_sync(&cwd, &root, SessionScope::Project);
        assert_eq!(
            found,
            vec![SessionFileEntry {
                path: file,
                project: None
            }]
        );
    }

    /// Fork issue #13, async path: the `-r` picker's default scope must use the
    /// repo's typed list API with an explicit cwd, and the open path must stay
    /// unscoped so a row chosen from All still resolves by id.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review_issue13_resume_scope_and_open_path_agree() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("sessions");
        let cwd = tmp.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let foreign_cwd = tmp.path().join("other");
        std::fs::create_dir_all(&foreign_cwd).unwrap();
        let cwd_text = cwd.to_string_lossy().into_owned();
        let own = create_jsonl_session(&root, &cwd_text).await.unwrap();
        let own_id = own.storage().metadata().id.clone();
        drop(own);
        let foreign = create_jsonl_session(&root, &foreign_cwd.to_string_lossy())
            .await
            .unwrap();
        let foreign_id = foreign.storage().metadata().id.clone();
        drop(foreign);

        let project =
            list_session_metadata_in_scope_in_dir(&cwd_text, &root, SessionScope::Project)
                .await
                .unwrap();
        assert_eq!(project.len(), 1, "-r default must not flatten projects");
        assert_eq!(project[0].id, own_id);
        let all = list_session_metadata_in_scope_in_dir(&cwd_text, &root, SessionScope::All)
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
        let all_cwds: Vec<_> = all.iter().map(|m| m.cwd.clone()).collect();
        assert!(
            all.iter()
                .any(|m| rpi_tools::fs_key(&m.cwd)
                    == rpi_tools::fs_key(&foreign_cwd.to_string_lossy())),
            "cwds={all_cwds:?} foreign={:?}",
            rpi_tools::fs_key(&foreign_cwd.to_string_lossy())
        );
        // `list_session_metadata_in_dir` (the open path) must remain unscoped.
        let open = list_session_metadata_in_dir(&cwd_text, &root)
            .await
            .unwrap();
        assert_eq!(open.len(), 2);
        let found = find_session_metadata(&foreign_id, &cwd_text, &root)
            .await
            .unwrap();
        assert_eq!(found.unwrap().id, foreign_id);
    }

    /// The default CLI tool set plus the `todo` tool its bundled plugins add.
    fn default_prompt_tools() -> Vec<String> {
        BUILTIN_TOOL_NAMES
            .iter()
            .copied()
            .chain(["todo"])
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn default_prompt_lists_only_the_active_tools() {
        let tools = ["read", "docs"].map(str::to_owned);
        let p = default_system_prompt_with_tools("/tmp/proj", true, &tools);
        assert!(p.contains("- read  — Read file contents"));
        assert!(p.contains("- docs  — Look up rpi commands"));
        for absent in ["- edit", "- write", "- bash", "todo", "Windows"] {
            assert!(
                !p.contains(absent),
                "{absent} must not appear for a read-only run: {p}"
            );
        }
        assert!(p.contains("Re-stating the same plan without acting on it is a bug"));
        let none = default_system_prompt_with_tools("/tmp/proj", false, &[]);
        assert!(none.contains("Available tools:\n(none)"));
    }

    #[test]
    fn default_prompt_mentions_cwd_and_tools() {
        let p = default_system_prompt_with_tools("/tmp/proj", false, &default_prompt_tools());
        assert!(p.contains("/tmp/proj"));
        assert!(p.contains("read"));
        assert!(p.contains("bash"));
        assert!(p.contains("edit"));
        assert!(p.contains("write"));
        assert!(p.contains("docs"));
        assert!(!p.contains("- grep"));
        assert!(!p.contains("- find"));
        assert!(!p.contains("- ls"));
        assert!(!p.contains("- powershell"));
        assert!(p.contains("Bash/POSIX syntax, also on Windows"));
    }

    #[test]
    fn default_prompt_instructs_language_matching() {
        // A Chinese (or any non-English) user gets a same-language reply
        // without having to ask every turn.
        let p = default_system_prompt_with_tools("/tmp/proj", false, &default_prompt_tools());
        assert!(
            p.contains("same language as the user's latest message"),
            "the prompt must tell the model to mirror the user's language: {p}"
        );
    }

    #[test]
    fn default_prompt_keeps_working_state_in_the_visible_channel() {
        // Regression guard for the re-plan loop: on openai-compatible providers
        // the assistant's `thinking` blocks are dropped when the next request is
        // built (`providers/openai_completions.rs`: `Content::text_only`), so a
        // plan that lives only in reasoning is re-derived every turn. One
        // observed session paid for that 112 times in a single run, and twice
        // hallucinated the user's input ("The user is greeting me with hello",
        // with no such message). See `docs/llm-repetition-forensics.md` §八.
        let p = default_system_prompt_with_tools("/tmp/proj", false, &default_prompt_tools());
        let lower = p.to_lowercase();
        // The rule must state the mechanism, not just "be clear".
        assert!(
            lower.contains("reasoning is not") && lower.contains("carried into your next turn"),
            "the prompt must explain that reasoning does not survive the turn: {p}"
        );
        // Working state stays visible; extension-specific rules require opt-in.
        assert!(
            lower.contains("visible") && !lower.contains("todo tool"),
            "the prompt must keep state visible without inventing extension rules: {p}"
        );
        // …plus the anti-repetition rule itself.
        assert!(
            lower.contains("re-stating the same plan"),
            "the prompt must call out plan re-statement as a bug: {p}"
        );
        // And the guidance must not instruct re-reading what is already shown.
        assert!(
            lower.contains("already shown earlier"),
            "the prompt must discourage re-fetching known content: {p}"
        );
    }

    #[test]
    fn default_prompt_does_not_claim_reasoning_is_lost_when_it_is_replayed() {
        // `compat.requiresThinkingAsText` (and the native thinking channels of
        // anthropic-messages / openai-responses) DO carry the model's reasoning
        // back on the next request. Telling such a model "reasoning is not
        // carried into your next turn" is false, and the instruction to restate
        // the plan every turn is exactly the busy-work the re-plan analysis
        // measured. The wording must flip with the mechanism.
        let p = default_system_prompt_with_tools("/tmp/proj", true, &default_prompt_tools());
        let lower = p.to_lowercase();
        assert!(
            lower.contains("carried back"),
            "a replaying model must be told its reasoning survives: {p}"
        );
        assert!(
            !lower.contains("reasoning is not"),
            "the replayed variant must not claim reasoning is dropped: {p}"
        );
        assert!(
            lower.contains("do not re-derive"),
            "the replayed variant must forbid re-deriving the plan: {p}"
        );
        assert!(
            lower.contains("do not re-derive") && lower.contains("re-stating the same plan"),
            "the anti-repetition rule must survive the flip: {p}"
        );
        assert!(
            lower.contains("already shown earlier"),
            "the re-read rule must survive the flip: {p}"
        );
    }

    #[test]
    fn default_prompt_states_each_rule_once() {
        // The plan rule, the todo tool and the anti-repetition line used to be
        // spread over two guidelines that repeated each other.
        for replayed in [false, true] {
            let p =
                default_system_prompt_with_tools("/tmp/proj", replayed, &default_prompt_tools());
            for phrase in ["the same plan", "Windows", "guessing"] {
                assert_eq!(p.matches(phrase).count(), 1, "{phrase:?} repeated: {p}");
            }
            assert!(
                !p.contains("todo tool"),
                "extension rules require explicit metadata"
            );
        }
    }

    /// Only side-effect-free tools may be replayed after a crash.
    ///
    /// Regression guard for an inverted default: `ToolReplay` used to default to
    /// `Safe` and the CLI then marked *every* tool `Safe`, so the first time
    /// recovery acted on the flag it would have re-run `bash`/`write`/`edit` and
    /// duplicated their side effects. upstream defaults to `"never"`
    /// (`drive/tools.ts: tool.replay ?? "never"`).
    #[test]
    fn only_read_only_tools_are_replayable() {
        let env = Arc::new(OsExecutionEnv::with_cwd(PathBuf::from(".")));
        let env_dyn: Arc<dyn rpi_tools::ExecutionEnv> = env.clone();
        let mut_env: Arc<dyn rpi_tools::MutatingEnv> = env.clone();
        let context = ExecutionToolContext::new(env_dyn, Some(mut_env));
        let tools = build_tools(&context, &Args::default());

        let replay_of = |name: &str| {
            tools
                .iter()
                .find(|tool| tool.tool.schema().name == name)
                .map(|tool| tool.replay)
        };

        for read_only in ["read", "docs"] {
            assert_eq!(
                replay_of(read_only),
                Some(ToolReplay::Safe),
                "{read_only} is side-effect free, so recovery may re-run it"
            );
        }
        for mutating in ["bash", "edit", "write", "powershell"] {
            if let Some(replay) = replay_of(mutating) {
                assert_eq!(
                    replay,
                    ToolReplay::Never,
                    "{mutating} must never be replayed: re-running it would duplicate its effect"
                );
            }
        }
    }

    #[test]
    fn default_tools_include_docs_lookup() {
        let env = Arc::new(OsExecutionEnv::with_cwd(PathBuf::from(".")));
        let env_dyn: Arc<dyn rpi_tools::ExecutionEnv> = env.clone();
        let mut_env: Arc<dyn rpi_tools::MutatingEnv> = env.clone();
        let context = ExecutionToolContext::new(env_dyn, Some(mut_env));
        let names: Vec<String> = build_tools(&context, &Args::default())
            .iter()
            .map(|tool| tool.tool.schema().name.clone())
            .collect();

        // `powershell` is Windows-only, and the defaultTools setting may narrow
        // the registered set in a developer's environment.
        assert!(names.contains(&"docs".to_string()));
        for legacy in ["grep", "find", "ls", "image"] {
            assert!(
                !names.contains(&legacy.to_string()),
                "legacy tool {legacy} should not be registered by default"
            );
        }
    }

    #[test]
    fn reload_settings_preflight_respects_trust() {
        struct RestoreConfigDir(Option<std::ffi::OsString>);

        impl Drop for RestoreConfigDir {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
                    None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
                }
            }
        }

        let _guard = crate::config::test_support::env_lock().lock().unwrap();
        let _restore = RestoreConfigDir(std::env::var_os(crate::config::CONFIG_DIR_ENV));
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent");
        let cwd = tmp.path().join("project");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::create_dir_all(cwd.join(".rpi")).unwrap();
        std::fs::write(agent.join("settings.json"), "{}").unwrap();
        std::fs::write(cwd.join(".rpi/settings.json"), "{ malformed").unwrap();
        std::env::set_var(crate::config::CONFIG_DIR_ENV, &agent);
        let args = Args::default();

        let trusted = validate_settings_for_reload(&args, &cwd, true);
        let untrusted = validate_settings_for_reload(&args, &cwd, false);
        assert!(
            trusted
                .unwrap_err()
                .contains("could not load project settings")
        );
        assert!(untrusted.is_ok());

        std::fs::write(agent.join("settings.json"), "{ malformed").unwrap();
        assert!(
            validate_settings_for_reload(&args, &cwd, false)
                .unwrap_err()
                .contains("could not load global settings")
        );

        let local_only = Args {
            dev_local_only: true,
            ..Args::default()
        };
        assert!(validate_settings_for_reload(&local_only, &cwd, true).is_ok());
    }

    #[tokio::test]
    async fn reload_collects_plugin_loader_warnings_for_the_ui() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("project");
        let extensions = tmp.path().join("extensions");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&extensions).unwrap();
        let home = crate::config::AgentHome::from_option(Some(tmp.path().join("agent"))).unwrap();
        let resolved = crate::provider::resolve(
            &home,
            Some("anthropic"),
            Some(crate::provider::DEFAULT_MODEL_ID),
            None,
            Some("test-key"),
            None,
        )
        .unwrap();
        let args = Args {
            no_session: true,
            extensions_dir: vec![extensions.clone()],
            ..Args::default()
        };
        let (harness, _, context) = build(&home, &resolved, &args, &cwd, false).await.unwrap();
        let filename = format!("bad-reload{}", std::env::consts::DLL_SUFFIX);
        std::fs::write(extensions.join(&filename), "not a dynamic library").unwrap();

        let outcome = reload_extension_resources(&harness, &context).await;
        assert!(!outcome.had_errors, "{}", outcome.summary);
        assert!(outcome.had_warnings);
        assert!(
            outcome
                .details
                .iter()
                .any(|line| line.contains("skipped plugin") && line.contains(&filename)),
            "{:?}",
            outcome.details
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reload_preserves_live_resources_when_settings_break() {
        struct RestoreConfigDir(Option<std::ffi::OsString>);

        impl Drop for RestoreConfigDir {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
                    None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
                }
            }
        }

        let _guard = crate::config::test_support::env_lock().lock().unwrap();
        let _restore = RestoreConfigDir(std::env::var_os(crate::config::CONFIG_DIR_ENV));
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent");
        let cwd = tmp.path().join("project");
        let skill_dir = tmp.path().join("configured-skills");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: keep-me\ndescription: Reload sentinel\n---\nKeep this skill loaded.",
        )
        .unwrap();
        std::fs::write(
            agent.join("settings.json"),
            serde_json::json!({"skillDirs": [skill_dir]}).to_string(),
        )
        .unwrap();
        std::env::set_var(crate::config::CONFIG_DIR_ENV, &agent);

        let resolved = crate::provider::resolve(
            &crate::config::AgentHome::process(),
            Some("anthropic"),
            Some(crate::provider::DEFAULT_MODEL_ID),
            None,
            Some("test-key"),
            None,
        )
        .unwrap();
        let args = Args {
            trust_override: Some(false),
            no_session: true,
            no_extensions: true,
            no_prompt_templates: true,
            no_context_files: true,
            system_prompt: Some("stable system prompt".into()),
            ..Args::default()
        };
        let (harness, _events, context) = build(
            &crate::config::AgentHome::process(),
            &resolved,
            &args,
            &cwd,
            false,
        )
        .await
        .unwrap();
        let before_resources = harness.get_resources().await.unwrap();
        assert_eq!(before_resources.skills.as_ref().unwrap().len(), 1);
        assert_eq!(before_resources.skills.as_ref().unwrap()[0].name, "keep-me");
        let before_prompt = harness.get_system_prompt().await.unwrap();
        let before_tools: Vec<String> = harness
            .get_tools()
            .await
            .unwrap()
            .iter()
            .map(|tool| tool.tool.schema().name.clone())
            .collect();
        let before_bridge = context
            .action_bridge
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .clone();

        std::fs::write(agent.join("settings.json"), "{ malformed").unwrap();
        let outcome = reload_extension_resources(&harness, &context).await;

        assert!(outcome.had_warnings);
        assert!(outcome.summary.contains("Settings reload failed"));
        assert!(outcome.summary.contains("could not load global settings"));
        // Hard failure keeps the previous resources; the outcome must not
        // advertise a fresh trust policy either (theme discovery keeps the
        // registry it already matches).
        assert_eq!(outcome.project_trusted, None);
        assert_eq!(harness.get_resources().await.unwrap(), before_resources);
        assert_eq!(harness.get_system_prompt().await.unwrap(), before_prompt);
        let after_tools: Vec<String> = harness
            .get_tools()
            .await
            .unwrap()
            .iter()
            .map(|tool| tool.tool.schema().name.clone())
            .collect();
        assert_eq!(after_tools, before_tools);
        let after_bridge = context
            .action_bridge
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .clone();
        assert!(Arc::ptr_eq(&after_bridge, &before_bridge));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reload_outcome_carries_the_current_project_trust() {
        struct RestoreConfigDir(Option<std::ffi::OsString>);

        impl Drop for RestoreConfigDir {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
                    None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
                }
            }
        }

        let _guard = crate::config::test_support::env_lock().lock().unwrap();
        let _restore = RestoreConfigDir(std::env::var_os(crate::config::CONFIG_DIR_ENV));
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent");
        let cwd = tmp.path().join("project");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::env::set_var(crate::config::CONFIG_DIR_ENV, &agent);

        // Startup snapshot: trusted.
        crate::config::set_project_trust(&cwd, Some(true)).unwrap();
        let resolved = crate::provider::resolve(
            &crate::config::AgentHome::process(),
            Some("anthropic"),
            Some(crate::provider::DEFAULT_MODEL_ID),
            None,
            Some("test-key"),
            None,
        )
        .unwrap();
        let args = Args {
            no_session: true,
            no_extensions: true,
            no_prompt_templates: true,
            no_context_files: true,
            system_prompt: Some("stable system prompt".into()),
            ..Args::default()
        };
        let (harness, _events, context) = build(
            &crate::config::AgentHome::process(),
            &resolved,
            &args,
            &cwd,
            true,
        )
        .await
        .unwrap();
        assert!(context.project_trusted, "startup snapshot is trusted");

        // /trust no, then /reload: the outcome must report the CURRENT
        // decision, not the immutable startup snapshot.
        crate::config::set_project_trust(&cwd, Some(false)).unwrap();
        let outcome = reload_extension_resources(&harness, &context).await;
        assert!(!outcome.had_errors, "{}", outcome.summary);
        assert_eq!(outcome.project_trusted, Some(false));

        // And the opposite transition back to trusted.
        crate::config::set_project_trust(&cwd, Some(true)).unwrap();
        let outcome = reload_extension_resources(&harness, &context).await;
        assert!(!outcome.had_errors, "{}", outcome.summary);
        assert_eq!(outcome.project_trusted, Some(true));
    }

    /// An explicit agent home owns its transcripts: the default session root
    /// is `<home>/sessions`, while `--session-dir` still wins. The process
    /// session-dir env override must not bleed into an explicit home.
    #[test]
    fn agent_home_defaults_the_session_root_under_the_home() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let env_dir = cwd.path().join("env-sessions");
        let _env = crate::config::test_support::SessionDirEnv::new(Some(&env_dir));
        let agent_home =
            crate::config::AgentHome::from_option(Some(home.path().to_path_buf())).unwrap();
        let args = Args::default();
        assert_eq!(
            configured_session_dir_for(&agent_home, &args, cwd.path()),
            home.path().join("sessions")
        );

        let explicit = cwd.path().join("explicit-sessions");
        let args = Args {
            session_dir: Some(explicit.clone()),
            ..Args::default()
        };
        assert_eq!(
            configured_session_dir_for(&agent_home, &args, cwd.path()),
            explicit
        );
    }

    /// `/reload` must re-read resources from the session's explicit agent home,
    /// not the process default and not a startup snapshot.
    #[test]
    fn reload_inputs_reread_the_selected_agent_home() {
        struct RestoreConfigDir(Option<std::ffi::OsString>);
        impl Drop for RestoreConfigDir {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
                    None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
                }
            }
        }

        let _guard = crate::config::test_support::env_lock().lock().unwrap();
        let _restore = RestoreConfigDir(std::env::var_os(crate::config::CONFIG_DIR_ENV));
        let process_home = tempfile::tempdir().unwrap();
        let selected_home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::env::set_var(crate::config::CONFIG_DIR_ENV, process_home.path());
        let process_skills = process_home.path().join("process-only-skills");
        std::fs::create_dir_all(&process_skills).unwrap();
        let selected_skills = selected_home.path().join("skills");
        std::fs::create_dir_all(selected_skills.join("base")).unwrap();
        std::fs::write(
            selected_skills.join("base").join("SKILL.md"),
            "---\nname: base\ndescription: base skill\n---\nbody\n",
        )
        .unwrap();
        std::fs::write(selected_home.path().join("settings.json"), "{}").unwrap();

        let selected_agent_home =
            crate::config::AgentHome::from_option(Some(selected_home.path().to_path_buf()))
                .unwrap();
        let args = Args {
            no_session: true,
            no_extensions: true,
            no_prompt_templates: true,
            no_context_files: true,
            ..Args::default()
        };

        let first =
            prepare_reload_inputs_for(&selected_agent_home, &args, cwd.path(), false).unwrap();
        assert!(
            first
                .skill_base_dirs
                .iter()
                .any(|dir| dir == &selected_skills),
            "{:?}",
            first.skill_base_dirs
        );
        assert!(
            first
                .skill_base_dirs
                .iter()
                .all(|dir| !dir.starts_with(process_home.path())),
            "{:?}",
            first.skill_base_dirs
        );

        // A settings change in the selected home is observed by the next
        // reload pass (the file is re-read, not cached at startup).
        let extra = selected_home.path().join("extra-skills");
        std::fs::create_dir_all(&extra).unwrap();
        std::fs::write(
            selected_home.path().join("settings.json"),
            serde_json::json!({"skillDirs": [extra]}).to_string(),
        )
        .unwrap();
        let second =
            prepare_reload_inputs_for(&selected_agent_home, &args, cwd.path(), false).unwrap();
        assert!(
            second.skill_base_dirs.iter().any(|dir| dir == &extra),
            "{:?}",
            second.skill_base_dirs
        );
    }

    #[test]
    fn registry_aware_global_selection_falls_back_when_the_registry_is_corrupt() {
        struct RestoreConfigDir(Option<std::ffi::OsString>);

        impl Drop for RestoreConfigDir {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
                    None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
                }
            }
        }

        let _guard = crate::config::test_support::env_lock().lock().unwrap();
        let _restore = RestoreConfigDir(std::env::var_os(crate::config::CONFIG_DIR_ENV));
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent");
        let extensions = agent.join("extensions");
        std::fs::create_dir_all(&extensions).unwrap();
        std::fs::write(agent.join("native-packages.json"), b"{ this is not json").unwrap();
        std::env::set_var(crate::config::CONFIG_DIR_ENV, &agent);

        // An unreadable registry cannot tell us which artifacts are retired. Keep
        // the historical directory scan instead of silently loading nothing.
        let dirs = vec![extensions.clone()];
        let (scan_dirs, files) = registry_aware_extension_inputs(&dirs, &[], None);
        assert!(
            scan_dirs.contains(&extensions),
            "a corrupt registry must not disable every global extension"
        );
        assert!(files.is_empty());
    }

    #[test]
    fn startup_and_reload_use_registry_aware_global_extension_selection() {
        struct RestoreConfigDir(Option<std::ffi::OsString>);

        impl Drop for RestoreConfigDir {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
                    None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
                }
            }
        }

        let _guard = crate::config::test_support::env_lock().lock().unwrap();
        let _restore = RestoreConfigDir(std::env::var_os(crate::config::CONFIG_DIR_ENV));
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent");
        let cwd = tmp.path().join("project");
        let extensions = agent.join("extensions");
        std::fs::create_dir_all(&extensions).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();

        let active =
            extensions.join("librpi_web_extension-v0.1.64-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.so");
        let stale_same_version =
            extensions.join("librpi_web_extension-v0.1.64-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.so");
        let stale_rpi_web =
            extensions.join("librpi_web_extension-v0.1.63-cccccccccccccccccccccccccccccccc.so");
        let legacy = extensions.join("legacy_custom.so");
        for path in [&active, &stale_same_version, &stale_rpi_web, &legacy] {
            crate::session::write_session_bytes(path, b"cdylib").unwrap();
        }
        let registry = serde_json::json!([
            {
                "name": "rpi-web",
                "version": "0.1.64",
                "source": null,
                "artifacts": [active.file_name().unwrap().to_str().unwrap()]
            }
        ]);
        std::fs::write(agent.join("native-packages.json"), registry.to_string()).unwrap();
        std::env::set_var(crate::config::CONFIG_DIR_ENV, &agent);

        let args = Args {
            trust_override: Some(false),
            ..Args::default()
        };
        let home = crate::config::AgentHome::process();
        let startup_dirs = startup_extension_dirs(&home, &args, &cwd, false);
        let home_root = home.root().ok();
        assert!(startup_dirs.contains(&extensions));
        let (startup_scan_dirs, startup_files) =
            registry_aware_extension_inputs(&startup_dirs, &args.extension, home_root.as_deref());
        assert!(!startup_scan_dirs.contains(&extensions));
        assert!(startup_files.contains(&active));
        assert!(startup_files.contains(&legacy));
        assert!(!startup_files.contains(&stale_same_version));
        assert!(!startup_files.contains(&stale_rpi_web));

        let prepared = prepare_reload_inputs_inner(&args, &cwd, false, || {}).unwrap();
        let (reload_scan_dirs, reload_files) = registry_aware_extension_inputs(
            &prepared.extension_dirs,
            &args.extension,
            home_root.as_deref(),
        );
        assert!(!reload_scan_dirs.contains(&extensions));
        assert_eq!(reload_files, startup_files);
    }

    #[test]
    fn registry_aware_global_selection_keeps_unmanaged_legacy_cdylib() {
        struct RestoreConfigDir(Option<std::ffi::OsString>);

        impl Drop for RestoreConfigDir {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
                    None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
                }
            }
        }

        let _guard = crate::config::test_support::env_lock().lock().unwrap();
        let _restore = RestoreConfigDir(std::env::var_os(crate::config::CONFIG_DIR_ENV));
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent");
        let extensions = agent.join("extensions");
        std::fs::create_dir_all(&extensions).unwrap();
        let legacy = extensions.join("legacy_custom.so");
        crate::session::write_session_bytes(&legacy, b"cdylib").unwrap();
        std::env::set_var(crate::config::CONFIG_DIR_ENV, &agent);

        let (dirs, files) =
            registry_aware_extension_inputs(&[extensions.clone()], &[], Some(agent.as_path()));
        assert!(dirs.is_empty());
        assert_eq!(files, vec![legacy]);
    }

    #[test]
    fn reload_preparation_rejects_settings_changed_during_derivation() {
        struct RestoreConfigDir(Option<std::ffi::OsString>);

        impl Drop for RestoreConfigDir {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
                    None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
                }
            }
        }

        let _guard = crate::config::test_support::env_lock().lock().unwrap();
        let _restore = RestoreConfigDir(std::env::var_os(crate::config::CONFIG_DIR_ENV));
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent");
        let cwd = tmp.path().join("project");
        let first_skill_dir = tmp.path().join("first-skills");
        let second_skill_dir = tmp.path().join("second-skills");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(
            agent.join("settings.json"),
            serde_json::json!({"skillDirs": [first_skill_dir]}).to_string(),
        )
        .unwrap();
        std::env::set_var(crate::config::CONFIG_DIR_ENV, &agent);
        let args = Args {
            trust_override: Some(false),
            no_extensions: true,
            no_prompt_templates: true,
            ..Args::default()
        };

        let result = prepare_reload_inputs_inner(&args, &cwd, false, || {
            std::fs::write(
                agent.join("settings.json"),
                serde_json::json!({"skillDirs": [second_skill_dir]}).to_string(),
            )
            .unwrap();
        });

        let error = result
            .err()
            .expect("settings mutation must fail preparation");
        assert!(error.contains("settings changed while reload inputs were being prepared"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reload_uses_frozen_settings_inputs_after_preparation() {
        struct RestoreConfigDir(Option<std::ffi::OsString>);

        impl Drop for RestoreConfigDir {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
                    None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
                }
            }
        }

        let _guard = crate::config::test_support::env_lock().lock().unwrap();
        let _restore = RestoreConfigDir(std::env::var_os(crate::config::CONFIG_DIR_ENV));
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent");
        let cwd = tmp.path().join("project");
        let skill_dir = tmp.path().join("configured-skills");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: frozen-skill\ndescription: Reload sentinel\n---\nFrozen input.",
        )
        .unwrap();
        std::fs::write(
            agent.join("settings.json"),
            serde_json::json!({"skillDirs": [skill_dir]}).to_string(),
        )
        .unwrap();
        std::env::set_var(crate::config::CONFIG_DIR_ENV, &agent);

        let resolved = crate::provider::resolve(
            &crate::config::AgentHome::process(),
            Some("anthropic"),
            Some(crate::provider::DEFAULT_MODEL_ID),
            None,
            Some("test-key"),
            None,
        )
        .unwrap();
        let args = Args {
            trust_override: Some(false),
            no_session: true,
            no_extensions: true,
            no_prompt_templates: true,
            no_context_files: true,
            system_prompt: Some("stable system prompt".into()),
            ..Args::default()
        };
        let (harness, _events, context) = build(
            &crate::config::AgentHome::process(),
            &resolved,
            &args,
            &cwd,
            false,
        )
        .await
        .unwrap();

        let outcome = reload_extension_resources_inner(&harness, &context, || {
            std::fs::write(agent.join("settings.json"), "{ malformed").unwrap();
        })
        .await;

        assert!(!outcome.summary.contains("Settings reload failed"));
        assert_eq!(
            outcome.summary,
            "Reloaded 0 plugin(s), 1 skill(s), 0 prompt(s)."
        );
        let resources = harness.get_resources().await.unwrap();
        let skills = resources.skills.as_ref().unwrap();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "frozen-skill");
    }

    #[tokio::test]
    async fn reload_resource_paths_include_explicit_skill_and_prompt_files() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_path = tmp.path().join("explicit-skill.md");
        std::fs::write(
            &skill_path,
            "---\nname: explicit-skill\ndescription: Explicit skill\n---\nSkill body",
        )
        .unwrap();
        let prompt_path = tmp.path().join("explicit-prompt.md");
        std::fs::write(
            &prompt_path,
            "---\ndescription: Explicit prompt\n---\nPrompt body",
        )
        .unwrap();

        let args = Args {
            skill: vec![skill_path.clone()],
            prompt_template: vec![prompt_path.clone()],
            ..Args::default()
        };
        let skill_paths = append_reload_resource_paths(Vec::new(), &args.skill, &[], &[], &[]);
        let prompt_paths =
            append_reload_resource_paths(Vec::new(), &args.prompt_template, &[], &[], &[]);
        let env = Arc::new(OsExecutionEnv::with_cwd(tmp.path().to_path_buf()));
        let env_dyn: Arc<dyn rpi_tools::ExecutionEnv> = env;

        let skills = load_skills_with_precedence(&env_dyn, &skill_paths).await;
        assert_eq!(skills.skills.len(), 1, "{:?}", skills.diagnostics);
        assert_eq!(skills.skills[0].name, "explicit-skill");

        let prompts = load_prompt_templates_with_precedence(&env_dyn, &prompt_paths).await;
        assert_eq!(
            prompts.prompt_templates.len(),
            1,
            "{:?}",
            prompts.diagnostics
        );
        assert_eq!(prompts.prompt_templates[0].name, "explicit-prompt");
    }

    #[test]
    fn tool_policy_applies_to_rust_and_js_active_names() {
        let names = vec![
            "read".to_string(),
            "ask_user_question".to_string(),
            "write".to_string(),
        ];

        let args = Args {
            tools: Some(vec!["read".into(), "ask_user_question".into()]),
            ..Args::default()
        };
        assert_eq!(
            filter_active_tool_names(names.clone(), &args),
            vec!["read", "ask_user_question"]
        );

        let args = Args {
            exclude_tools: Some(vec!["ask_user_question".into()]),
            ..Args::default()
        };
        assert_eq!(
            filter_active_tool_names(names.clone(), &args),
            vec!["read", "write"]
        );

        let args = Args {
            no_tools: true,
            ..Args::default()
        };
        assert!(filter_active_tool_names(names, &args).is_empty());
    }

    #[test]
    fn select_ephemeral_when_no_session() {
        let args = Args {
            no_session: true,
            ..Args::default()
        };
        let cwd = Path::new("/tmp");
        assert!(matches!(
            select_session(&args, cwd),
            SessionSelection::Ephemeral
        ));
    }

    #[test]
    fn project_resources_load_by_default_and_allow_explicit_opt_out() {
        let defaults = Args::default();
        assert!(resolve_project_trust(
            &defaults,
            Path::new("C:/definitely-not-a-project")
        ));

        let denied = Args {
            trust_override: Some(false),
            ..Args::default()
        };
        assert!(!resolve_project_trust(
            &denied,
            Path::new("C:/definitely-not-a-project")
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn build_preserves_the_supplied_startup_project_snapshot() {
        struct RestoreConfigDir(Option<std::ffi::OsString>);

        impl Drop for RestoreConfigDir {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
                    None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
                }
            }
        }

        let _guard = crate::config::test_support::env_lock().lock().unwrap();
        let _restore = RestoreConfigDir(std::env::var_os(crate::config::CONFIG_DIR_ENV));
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent");
        let cwd = tmp.path().join("project");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::env::set_var(crate::config::CONFIG_DIR_ENV, &agent);

        let resolved = crate::provider::resolve(
            &crate::config::AgentHome::process(),
            Some("anthropic"),
            Some(crate::provider::DEFAULT_MODEL_ID),
            None,
            Some("test-key"),
            None,
        )
        .unwrap();
        let args = Args {
            trust_override: Some(false),
            no_session: true,
            no_tools: true,
            no_extensions: true,
            no_skills: true,
            no_prompt_templates: true,
            no_context_files: true,
            system_prompt: Some("test prompt".into()),
            ..Args::default()
        };

        let (_, _, context) = build(
            &crate::config::AgentHome::process(),
            &resolved,
            &args,
            &cwd,
            true,
        )
        .await
        .unwrap();

        assert_eq!(context.cwd, cwd);
        assert!(context.project_trusted);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn build_applies_the_name_flag_to_the_session() {
        struct RestoreConfigDir(Option<std::ffi::OsString>);

        impl Drop for RestoreConfigDir {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
                    None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
                }
            }
        }

        let _guard = crate::config::test_support::env_lock().lock().unwrap();
        let _restore = RestoreConfigDir(std::env::var_os(crate::config::CONFIG_DIR_ENV));
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent");
        let cwd = tmp.path().join("project");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::env::set_var(crate::config::CONFIG_DIR_ENV, &agent);

        let resolved = crate::provider::resolve(
            &crate::config::AgentHome::process(),
            Some("anthropic"),
            Some(crate::provider::DEFAULT_MODEL_ID),
            None,
            Some("test-key"),
            None,
        )
        .unwrap();
        let args = Args {
            trust_override: Some(false),
            no_tools: true,
            no_extensions: true,
            no_skills: true,
            no_prompt_templates: true,
            no_context_files: true,
            system_prompt: Some("test prompt".into()),
            name: Some("smoke name".into()),
            session_dir: Some(cwd.join("sessions")),
            ..Args::default()
        };

        let (harness, _, _) = build(
            &crate::config::AgentHome::process(),
            &resolved,
            &args,
            &cwd,
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            harness.get_name().await.unwrap().as_deref(),
            Some("smoke name")
        );
    }

    #[test]
    fn select_latest_for_continue_and_resume() {
        let _env = crate::config::test_support::SessionDirEnv::new(None);
        let args = Args {
            continue_session: true,
            ..Args::default()
        };
        let cwd = Path::new("/tmp");
        assert!(matches!(
            select_session(&args, cwd),
            SessionSelection::Latest { .. }
        ));

        let args = Args {
            resume: true,
            ..Args::default()
        };
        assert!(matches!(
            select_session(&args, cwd),
            SessionSelection::Latest { .. }
        ));
    }

    #[test]
    fn select_by_id_for_session_flag() {
        let _env = crate::config::test_support::SessionDirEnv::new(None);
        let args = Args {
            session: Some("01a02ece".into()),
            ..Args::default()
        };
        let cwd = Path::new("/tmp");
        assert!(matches!(
            select_session(&args, cwd),
            SessionSelection::ById { id, .. } if id == "01a02ece"
        ));
    }

    /// The cut flags have to survive selection: `select_session_in_dir` is the
    /// only place that copies them off `Args`, so a dropped field here would
    /// make `--fork-entry` silently fork at the lane leaf again.
    #[test]
    fn select_fork_carries_the_cut_flags() {
        use rpi_harness::session::types::ForkPosition;

        let _env = crate::config::test_support::SessionDirEnv::new(None);
        let cwd = Path::new("/tmp");

        // No cut: both stay absent so the build uses the harness defaults.
        let args = Args {
            fork: Some("parent".into()),
            ..Args::default()
        };
        match select_session(&args, cwd) {
            SessionSelection::Fork {
                source,
                entry_id,
                position,
                ..
            } => {
                assert_eq!(source, "parent");
                assert_eq!(entry_id, None);
                assert_eq!(position, None);
            }
            other => panic!("expected Fork, got {other:?}"),
        }

        for (flag, expected) in [
            (None, None),
            (Some(ForkPosition::At), Some(ForkPosition::At)),
            (Some(ForkPosition::Before), Some(ForkPosition::Before)),
        ] {
            let args = Args {
                fork: Some("parent".into()),
                fork_entry: Some("message-2".into()),
                fork_position: flag,
                ..Args::default()
            };
            match select_session(&args, cwd) {
                SessionSelection::Fork {
                    entry_id, position, ..
                } => {
                    assert_eq!(entry_id.as_deref(), Some("message-2"));
                    assert_eq!(position, expected, "{flag:?}");
                }
                other => panic!("expected Fork, got {other:?}"),
            }
        }
    }

    #[test]
    fn select_new_with_custom_dir() {
        let _env = crate::config::test_support::SessionDirEnv::new(None);
        let args = Args {
            session_dir: Some(PathBuf::from("/tmp/sess")),
            ..Args::default()
        };
        let cwd = Path::new("/tmp");
        match select_session(&args, cwd) {
            SessionSelection::New { dir, .. } => assert_eq!(dir, PathBuf::from("/tmp/sess")),
            other => panic!("expected New, got {other:?}"),
        }
    }

    #[test]
    fn select_new_default_dir() {
        let _env = crate::config::test_support::SessionDirEnv::new(None);
        let args = Args::default();
        let cwd = Path::new("/proj");
        match select_session(&args, cwd) {
            SessionSelection::New { dir, .. } => {
                assert_eq!(dir, Path::new("/proj/.rpi/sessions"));
            }
            other => panic!("expected New, got {other:?}"),
        }
    }

    #[test]
    fn default_session_dir_only_uses_rpi() {
        let _env = crate::config::test_support::SessionDirEnv::new(None);
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        std::fs::create_dir_all(cwd.join(".rpi/sessions")).unwrap();
        assert_eq!(default_session_dir(cwd), cwd.join(".rpi/sessions"));
        std::fs::create_dir_all(cwd.join(".rpi/sessions")).unwrap();
        assert_eq!(default_session_dir(cwd), cwd.join(".rpi/sessions"));
    }

    #[test]
    fn default_session_dir_uses_env_var() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        let custom = tmp.path().join("custom_sessions");
        let _env = crate::config::test_support::SessionDirEnv::new(Some(&custom));
        assert_eq!(default_session_dir(cwd), custom);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ephemeral_session_builds_roundtrips() {
        // Sanity: the ephemeral path produces a usable Session facade (the
        // harness build itself needs a provider; tested via the integration
        // path in tests/build.rs instead).
        let s = ephemeral_session();
        let leaf = s.get_leaf_id().await;
        assert!(leaf.is_ok());
    }

    // NOTE: `build_tools`/`active_tool_names` integration is exercised by the
    // `tests/build.rs` harness-build test (needs a provider + multi-thread rt).

    /// The exclusion policy, checked against the constants rather than copies.
    ///
    /// `rpi-tools` builds its exclusion from `rpi-plugin-sdk`'s declarations, so
    /// within this repo a rename is a compile error — this test is not the link
    /// between those two crates any more. What it still guards is the part the
    /// compiler cannot see:
    ///
    /// - **The wire values.** `rpi-langfuse` lives in a different repository and
    ///   agrees on the *strings*, not the constant paths. Rewriting a constant's
    ///   value would compile here and silently stop matching there, so the exact
    ///   values are pinned below. Changing one is a deliberate, breaking change to
    ///   a cross-repo contract, and it should fail here first.
    /// - **Coverage.** Every name the SDK declares must actually be excluded.
    /// - **Narrowness.** The user's own configuration must still reach the shell.
    #[test]
    fn host_private_env_matches_the_declared_contract() {
        // 1. The wire values. Pinned literally on purpose: see the doc comment.
        assert_eq!(rpi_plugin_sdk::SESSION_ID_ENV, "RPI_SESSION_ID");
        assert_eq!(
            rpi_plugin_sdk::SUBAGENT_PARENT_ENV,
            [
                "LANGFUSE_PI_PARENT_TRACE_ID",
                "LANGFUSE_PI_PARENT_SPAN_ID",
                "LANGFUSE_PI_PARENT_SESSION_ID",
                "LANGFUSE_PI_PARENT_DEPTH",
            ],
            "these strings are what rpi-langfuse (a different repo) matches; a \
             change here is a breaking cross-repo change, not a refactor"
        );

        // 2. Coverage — derived from the declarations, so a newly added family
        //    member is checked without anyone remembering to extend this test.
        for name in rpi_plugin_sdk::SUBAGENT_PARENT_ENV
            .iter()
            .chain(std::iter::once(&rpi_plugin_sdk::SESSION_ID_ENV))
        {
            assert!(
                rpi_tools::is_host_private_env(name),
                "`{name}` must not reach a spawned shell, but rpi-tools excludes only {:?}",
                rpi_tools::HOST_PRIVATE_ENV
            );
        }

        // 3. Narrowness — these name how the *user* configured the run and are
        //    exactly what a command inside the shell should still see.
        for visible in [
            crate::args::RPI_OFFLINE_ENV,
            crate::config::CONFIG_DIR_ENV,
            "PATH",
        ] {
            assert!(
                !rpi_tools::is_host_private_env(visible),
                "{visible} describes the user's configuration and must still reach the shell"
            );
        }
    }
    #[tokio::test]
    async fn reload_shutdown_joins_all_handlers_even_after_veto() {
        use rpi_plugin_sdk::{EventTag, StablePluginEvent};
        use std::sync::atomic::AtomicUsize;
        static CONTEXTS: rpi_plugin_sdk::handles::ToolHandles<Arc<AtomicUsize>> =
            rpi_plugin_sdk::handles::ToolHandles::new();
        struct ContextOwner(usize);
        impl Drop for ContextOwner {
            fn drop(&mut self) {
                drop(CONTEXTS.remove(self.0 as rpi_plugin_sdk::StepHandle));
            }
        }
        extern "C" fn stop(_: StablePluginEvent, data: *mut std::ffi::c_void) -> i32 {
            let context = CONTEXTS.get(data).expect("live test context");
            let calls = context.lock().clone();
            std::thread::sleep(std::time::Duration::from_millis(20));
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                rpi_plugin_sdk::EVENT_HANDLER_ABORT
            } else {
                0
            }
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let context = CONTEXTS.insert(calls.clone());
        let _owner = ContextOwner(context as usize);
        let mut registry = rpi_extensions::ExtensionRegistry::new();
        for name in ["first", "second"] {
            registry.register_event_handler(name.into(), EventTag::SessionShutdown, stop, context);
        }
        super::shutdown_extensions_for_reload(
            Some(Arc::new(registry.snapshot())),
            rpi_extensions::PluginKeepalive::empty(),
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn host_restore_revalidates_history_after_the_previous_writer_settles() {
        use rpi_harness::session::jsonl::{
            JsonlSessionCreateOptions, JsonlSessionRepo, JsonlSessionRepoOptions,
        };
        use rpi_harness::session::{SessionValueWriter, SessionValues};

        for reject_binding in [false, true] {
            let project = tempfile::tempdir().unwrap();
            let cwd = project.path().canonicalize().unwrap();
            let dir = cwd.join("sessions");
            let repo = JsonlSessionRepo::with_env_cwd(JsonlSessionRepoOptions {
                fs: Arc::new(OsExecutionEnv::with_cwd(cwd.clone())),
                sessions_root: dir.to_string_lossy().into_owned(),
                clock: Arc::new(SystemClock),
                ids: Arc::new(DefaultIdGenerator::new()),
            });
            let previous = Arc::new(
                repo.create_typed(&JsonlSessionCreateOptions {
                    id: None,
                    parent_session_id: None,
                    cwd: cwd.to_string_lossy().into_owned(),
                    metadata: None,
                })
                .await
                .unwrap(),
            );
            let meta = previous.jsonl_metadata();
            let previous = Session::new(previous, None);
            let writer = SessionValueWriter::new(previous.clone());
            let key = if reject_binding {
                "rpi.resource-selection.v1"
            } else {
                "test-handoff"
            };
            let mut checks = 0;
            let prepared = prepare_host_restore(&repo, &meta, |values| {
                checks += 1;
                if checks == 1 {
                    assert!(values.get(key).is_none());
                    tokio::task::block_in_place(|| {
                        tokio::runtime::Handle::current().block_on(async {
                            writer
                                .set(key, serde_json::json!("final write"))
                                .await
                                .unwrap();
                            previous.drain().await;
                        });
                    });
                    previous.storage().release_writer_lease();
                } else {
                    assert_eq!(values.get_as::<String>(key).as_deref(), Some("final write"));
                }
                crate::resource_selection::validate_session_binding(values, None)
            })
            .await;
            assert_eq!(checks, 2);
            if reject_binding {
                let Err(error) = prepared else {
                    panic!("Host accepted an invalid binding from the final write");
                };
                assert!(
                    error
                        .to_string()
                        .contains("invalid persisted resource binding")
                );
                let lease_probe = repo.prepare_restore_by_jsonl_metadata(&meta).await.unwrap();
                assert!(
                    lease_probe
                        .reserve_current_writer()
                        .await
                        .unwrap()
                        .is_some()
                );
            } else {
                let selection = SessionSelection::ByExactId {
                    id: meta.id.clone(),
                    dir,
                };
                let restored = restore_session(&selection, &meta.cwd, Some(prepared.unwrap()))
                    .await
                    .unwrap();
                assert!(restored.storage().writer_lease_held());
                assert_eq!(restored.storage().metadata().id, meta.id);
                let values = SessionValues::load(&restored).await.unwrap();
                assert_eq!(values.get_as::<String>(key).as_deref(), Some("final write"));
            }
        }
    }

    // ---- restored-session working directory ----

    /// A restore peek must name the directory the session was created in —
    /// that is the whole point of recording it. Everything downstream (tool
    /// env, system prompt, context files, extensions) keys off the run's cwd,
    /// so a peek that falls back to the launch directory would leave the
    /// resumed agent editing files in whatever directory `rpi` happened to be
    /// started from.
    #[tokio::test]
    async fn a_restored_session_adopts_its_recorded_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project-a");
        let launch = tmp.path().join("launch-dir");
        let sessions = tmp.path().join("sessions");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&launch).unwrap();
        std::fs::create_dir_all(&sessions).unwrap();
        create_jsonl_session_with_id(
            &sessions,
            &project.to_string_lossy(),
            Some("cwdadopt01".into()),
        )
        .await
        .unwrap();

        let selection = SessionSelection::ById {
            id: "cwdadopt01".into(),
            dir: sessions.clone(),
        };
        let peeked = peek_restored_session_cwd(&selection, &launch)
            .await
            .expect("a resumable session with a recorded cwd");
        assert_eq!(peeked.recorded, project);
        assert_eq!(peeked.adopted, Some(project));
    }

    /// A recorded directory that no longer exists must NOT be adopted: the run
    /// falls back to the launch cwd, and the peek hands back the record so the
    /// host can say so (instead of the old behaviour of eprintln-ing mid-TUI).
    #[tokio::test]
    async fn a_missing_recorded_directory_is_reported_not_adopted() {
        let tmp = tempfile::tempdir().unwrap();
        let gone = tmp.path().join("project-gone");
        let launch = tmp.path().join("launch-dir");
        let sessions = tmp.path().join("sessions");
        std::fs::create_dir_all(&launch).unwrap();
        std::fs::create_dir_all(&sessions).unwrap();
        create_jsonl_session_with_id(
            &sessions,
            &gone.to_string_lossy(),
            Some("cwdgone001".into()),
        )
        .await
        .unwrap();

        let selection = SessionSelection::ById {
            id: "cwdgone001".into(),
            dir: sessions.clone(),
        };
        let peeked = peek_restored_session_cwd(&selection, &launch)
            .await
            .expect("the session itself is resumable");
        assert_eq!(peeked.recorded, gone);
        assert_eq!(peeked.adopted, None);
        let note = crate::session_cwd::missing_session_cwd_note(&peeked.recorded, &launch);
        assert!(note.contains("no longer exists"), "{note}");
        assert!(note.contains("launch-dir"), "{note}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn legacy_progress_upgrade_normal_open_runs_and_reopens() {
        use rpi_ai::providers::faux::{FauxProvider, FauxScript};
        use rpi_harness::agent_harness::{AgentHarness, AgentLane, HarnessRunOutcome};
        use rpi_harness::session::jsonl::{
            JsonlSessionCreateOptions, JsonlSessionRepo, JsonlSessionRepoOptions, JsonlV4Header,
            encode_header,
        };
        let tmp = tempfile::tempdir().unwrap();
        let sessions = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let cwd = tmp.path().to_string_lossy().into_owned();
        let repo = JsonlSessionRepo::with_env_cwd(JsonlSessionRepoOptions {
            fs: Arc::new(OsExecutionEnv::with_cwd(tmp.path().into())),
            sessions_root: sessions.to_string_lossy().into_owned(),
            clock: Arc::new(SystemClock),
            ids: Arc::new(DefaultIdGenerator::new()),
        });
        let fixture = repo
            .create_typed(&JsonlSessionCreateOptions {
                id: Some("legacycli001".into()),
                parent_session_id: None,
                cwd: cwd.clone(),
                metadata: None,
            })
            .await
            .unwrap();
        let path = PathBuf::from(fixture.jsonl_metadata().path);
        drop(fixture);
        let sidecar = PathBuf::from(format!("{}.progress.jsonl", path.display()));
        std::fs::remove_file(&sidecar).unwrap();
        let header = JsonlV4Header::new("legacycli001".into(), 1, cwd.clone(), None, None, None);
        crate::session::write_session_bytes(&path, encode_header(&header).as_bytes()).unwrap();
        assert!(!sidecar.exists());
        for attempt in 0..2 {
            let restored = open_session_by_id_in_dir("legacycli001", &cwd, &sessions)
                .await
                .map_err(|e| e.to_string())
                .unwrap();
            // Hold the binding so the OS writer lease can be retired explicitly
            // below. Dropping the harness is NOT enough: any surviving `Arc` to
            // the storage keeps the lease alive until the last handle goes away,
            // so the next `open` of the SAME journal could still observe
            // "writer lease is already held". That ordering is not
            // deterministic, which is exactly how this test flaked under CI
            // concurrency.
            let storage = restored.session.storage();
            assert_eq!(storage.metadata().id, "legacycli001");
            assert!(
                storage.writer_lease_held(),
                "reopened binding must own the journal (attempt {attempt})"
            );
            let provider =
                FauxProvider::new(FauxScript::new().with_text("continued legacy session"));
            let harness = AgentHarness::create(AgentHarnessOptions {
                model: provider.default_model().clone(),
                models: vec![provider],
                session: restored.session,
                allow_existing_session: true,
                ..Default::default()
            })
            .await
            .unwrap();
            let run = harness.prompt_text("continue", vec![]).await.unwrap();
            assert!(matches!(run.outcome, HarnessRunOutcome::Completed { .. }));
            // Retire this binding before the next iteration reopens the journal.
            // `release_writer_lease` bumps the revocation flag and drops the OS
            // lease box, so ownership is released now rather than whenever the
            // last storage handle happens to be dropped.
            drop(run);
            drop(harness);
            storage.release_writer_lease();
            assert!(
                !storage.writer_lease_held(),
                "retired binding must not retain the writer lease"
            );
        }
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.lines().next().unwrap().contains("progressFormat"));
        assert!(crate::session::session_file_exists(&sidecar));
    }

    /// `open_session` hands back the recorded directory as data (for the
    /// `/session` hot-switch notes) while still opening the session normally.
    #[tokio::test]
    async fn open_session_reports_the_recorded_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project-open");
        let launch = tmp.path().join("launch-dir");
        let sessions = tmp.path().join("sessions");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&launch).unwrap();
        std::fs::create_dir_all(&sessions).unwrap();
        create_jsonl_session_with_id(
            &sessions,
            &project.to_string_lossy(),
            Some("cwdopen001".into()),
        )
        .await
        .unwrap();

        let restored =
            open_session_by_id_in_dir("cwdopen001", &launch.to_string_lossy(), &sessions)
                .await
                .map_err(|error| error.to_string())
                .unwrap();
        assert_eq!(restored.recorded_cwd, Some(project.clone()));
        assert_eq!(restored.session.storage().metadata().id, "cwdopen001");
    }

    #[tokio::test]
    async fn the_peeked_session_is_the_one_the_build_opens() {
        let tmp = tempfile::tempdir().unwrap();
        let first_project = tmp.path().join("project-first");
        let second_project = tmp.path().join("project-second");
        let launch = tmp.path().join("launch-dir");
        let sessions = tmp.path().join("sessions");
        for dir in [&first_project, &second_project, &launch, &sessions] {
            std::fs::create_dir_all(dir).unwrap();
        }
        create_jsonl_session_with_id(
            &sessions,
            &first_project.to_string_lossy(),
            Some("cwdrace001".into()),
        )
        .await
        .unwrap();

        let args = Args {
            continue_session: true,
            session_dir: Some(sessions.clone()),
            ..Default::default()
        };
        let selection = select_session_in_dir(&args, sessions.clone());
        let peeked = peek_restored_session_cwd(&selection, &launch)
            .await
            .expect("a resumable session");
        assert_eq!(peeked.adopted, Some(first_project.clone()));

        // A newer file with the same ID appears in another workspace.
        let second_cwd = second_project.to_string_lossy();
        create_jsonl_session_with_id(&sessions, &second_cwd, Some(peeked.id.clone()))
            .await
            .unwrap();
        let newer =
            list_session_metadata_in_scope_in_dir(&second_cwd, &sessions, SessionScope::Project)
                .await
                .unwrap()
                .pop()
                .unwrap();
        let newer = PathBuf::from(newer.path);
        if session_store_is_db() {
            // 库模式没有文件 mtime：重写内容把库内 mtime 推到最新。
            let bytes = read_session_bytes(&newer).unwrap();
            write_session_bytes(&newer, &bytes).unwrap();
        } else {
            std::fs::File::options()
                .write(true)
                .open(&newer)
                .unwrap()
                .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(2))
                .unwrap();
        }
        let newer = if session_store_is_db() {
            newer
        } else {
            newer.canonicalize().unwrap()
        };
        let home = crate::config::AgentHome::from_option(Some(tmp.path().join("agent"))).unwrap();
        let cwd = first_project.to_string_lossy();
        let duplicate = find_session_metadata(&peeked.id, &cwd, &sessions)
            .await
            .unwrap_err();
        assert!(duplicate.to_string().contains("multiple saved sessions"));
        let (
            _,
            SessionPreflight {
                selection,
                prepared_restore: prepared,
                ..
            },
        ) = preflight_extension_startup_with_restore(
            &home,
            &args,
            &first_project,
            false,
            true,
            Some(&peeked),
        )
        .unwrap();
        assert_eq!(
            Path::new(&prepared.as_ref().unwrap().metadata().path),
            peeked.path
        );
        let reopened = restore_session(&selection, &cwd, prepared).await.unwrap();
        assert_eq!(reopened.storage().metadata().id, peeked.id);
        drop(reopened);

        let (
            _,
            SessionPreflight {
                selection,
                prepared_restore: prepared,
                ..
            },
        ) = preflight_extension_startup_with_restore(
            &home,
            &args,
            &first_project,
            false,
            true,
            Some(&peeked),
        )
        .unwrap();
        if session_store_is_db() {
            // 库模式没有文件可删：清空内容让 header 解析失败 = 视为缺失。
            write_session_bytes(&peeked.path, b"").unwrap();
        } else {
            std::fs::remove_file(&peeked.path).unwrap();
        }
        let missing_before_preflight = preflight_extension_startup_with_restore(
            &home,
            &args,
            &first_project,
            false,
            true,
            Some(&peeked),
        );
        assert!(matches!(
            missing_before_preflight,
            Err(BuildError::SessionOpen(_))
        ));
        assert!(restore_session(&selection, &cwd, prepared).await.is_err());
        let remaining = list_session_metadata_in_dir(&cwd, &sessions).await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, peeked.id);
        assert_eq!(
            if session_store_is_db() {
                Path::new(&remaining[0].path).to_path_buf()
            } else {
                Path::new(&remaining[0].path).canonicalize().unwrap()
            },
            newer
        );
    }

    /// Trust must be resolved against the directory it is asked about. A
    /// session recorded in another project must not inherit the launch
    /// directory's decision — that would run an untrusted project's settings,
    /// skills, and context files with trusted privileges.
    #[test]
    fn trust_is_resolved_per_directory() {
        struct RestoreConfigDir(Option<std::ffi::OsString>);

        impl Drop for RestoreConfigDir {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
                    None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
                }
            }
        }

        let _guard = crate::config::test_support::env_lock().lock().unwrap();
        let _restore = RestoreConfigDir(std::env::var_os(crate::config::CONFIG_DIR_ENV));
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent");
        std::fs::create_dir_all(&agent).unwrap();
        std::env::set_var(crate::config::CONFIG_DIR_ENV, &agent);

        let untrusted = tmp.path().join("project-untrusted");
        let launch = tmp.path().join("project-launch");
        std::fs::create_dir_all(&untrusted).unwrap();
        std::fs::create_dir_all(&launch).unwrap();
        crate::config::set_project_trust(&untrusted, Some(false)).unwrap();

        let args = Args::default();
        assert!(!resolve_project_trust(&args, &untrusted));
        // A directory with no stored decision loads by default.
        assert!(resolve_project_trust(&args, &launch));
    }
}

#[cfg(test)]
#[path = "session/experimental_dialog_continuity_tests.rs"]
mod experimental_dialog_continuity_tests;
#[cfg(test)]
#[path = "session/experimental_reload_continuity_tests.rs"]
mod experimental_reload_continuity_tests;

#[cfg(test)]
#[path = "session/list_debug_tests.rs"]
mod list_debug_tests;
