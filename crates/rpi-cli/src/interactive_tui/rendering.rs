//! Transcript messages, welcome panels, errors, and session resume hints.

use super::*;

// ===========================================================================
// Transcript message helpers
// ===========================================================================

/// Add a welcome header with no capability snapshot.
///
/// Kept for tests and for callers that genuinely have nothing to advertise;
/// production paths that rebuild the transcript must use
/// [`add_welcome_message_with_capabilities`] with [`current_capabilities`]
/// instead, otherwise the banner renders `Tools (0) none` / `Skills (0) none`
/// for a session that has both.
#[cfg(test)]
pub(super) fn add_welcome_message(container: &Arc<Container>) {
    add_welcome_message_with_capabilities(container, &[], &[], &[]);
}

/// Snapshot the capabilities the welcome header advertises: active tool names,
/// discovered skills, and loaded context files.
///
/// Every path that rebuilds the transcript for a different session (`/new`,
/// `/session`, `/import`, `/fork`, tree navigation) must use this rather than
/// [`add_welcome_message`], which passes empty slices and therefore rendered
/// `Tools (0) none` / `Skills (0) none` even though the session had both.
pub(super) async fn current_capabilities(
    harness: &AgentHarness,
    lane: &Arc<dyn AgentLane>,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let resources = harness.get_resources().await.unwrap_or_default();
    capabilities_from_resources(harness, lane, &resources).await
}

/// [`current_capabilities`] against an already-fetched resource snapshot, so a
/// caller that needs the same snapshot for another purpose (the startup
/// prompt-template registry) does not trigger a second resource scan.
pub(super) async fn capabilities_from_resources(
    harness: &AgentHarness,
    lane: &Arc<dyn AgentLane>,
    resources: &rpi_harness::types::AgentHarnessResources,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut active_tools = lane.get_active_tools().await.unwrap_or_default();
    // AgentHarness uses an empty active-name list as the default "all tools"
    // state. Do not expose that implementation sentinel as `Tools (0) none`
    // in the welcome banner.
    if active_tools.is_empty() {
        active_tools = harness
            .get_tools()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|tool| tool.tool.schema().name.clone())
            .collect();
    }
    let skills: Vec<String> = resources
        .skills
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|skill| skill.name.clone())
        .collect();
    (active_tools, skills, resources.context_files.clone())
}

/// Add the startup welcome header and a compact snapshot of active tools and
/// discovered skills and context files. The snapshot reflects the first turn's
/// configuration, including tools contributed by extensions.
pub(super) fn add_welcome_message_with_capabilities(
    container: &Arc<Container>,
    active_tools: &[String],
    skills: &[String],
    context_files: &[String],
) -> Arc<Container> {
    let c = current_theme().colors;
    // The mark, wordmark and language mark live in `crate::brand`. See that
    // module for why the layout is built from single-width characters only.
    container.add_child(Arc::new(crate::brand::BrandLockup::new()));
    // The mark carries the product name, so the line under it is the tagline
    // rather than a second logotype.
    let title = c.muted.fg("interactive TUI · library-first agent runtime");
    container.add_child(Arc::new(Text::new(title, 1, 0)));
    // No spacer rows: the header has a hard row budget (see `crate::brand::render`),
    // and "Type your message and press Enter to send" repeated what the footer
    // already shows, so it cost a row for nothing.
    let hint = c
        .dim
        .fg("Enter send · Shift+Enter newline · Ctrl+C clear · Esc abort · /help");
    container.add_child(Arc::new(Text::new(hint, 1, 0)));
    let context_listing = Arc::new(Container::new());
    render_context_files(&context_listing, context_files);
    container.add_child(context_listing.clone());
    container.add_child(Arc::new(Text::new(
        welcome_capability_line("Tools", active_tools),
        1,
        0,
    )));
    container.add_child(Arc::new(Text::new(
        welcome_capability_line("Skills", skills),
        1,
        0,
    )));
    container.add_child(Arc::new(DynamicBorder::new()));
    context_listing
}

/// Retain this section in the welcome header so /reload can replace it.
pub(super) fn render_context_files(container: &Arc<Container>, files: &[String]) {
    container.clear();
    if files.is_empty() {
        return;
    }
    let colors = current_theme().colors;
    container.add_child(Arc::new(Text::new(
        colors.accent.fg(&format!("Context ({})", files.len())),
        1,
        0,
    )));
    for path in files {
        container.add_child(Arc::new(Text::new(
            colors.dim.fg(&format!("  {path}")),
            1,
            0,
        )));
    }
}

pub(super) fn update_resource_listing(
    shared: &Arc<Mutex<rpi_harness::types::AgentHarnessResources>>,
    startup_context: Option<&Arc<Container>>,
    resources: rpi_harness::types::AgentHarnessResources,
) {
    if let Some(listing) = startup_context {
        render_context_files(listing, &resources.context_files);
    }
    *shared.lock().unwrap() = resources;
}

/// One bounded live row, independent of the canonical full update cards. Native
/// main-screen transcript snapshots cannot patch cards published after startup.
#[derive(Default)]
pub(super) struct RegularUpdateHint {
    text: Mutex<Option<(String, String)>>,
}

impl RegularUpdateHint {
    pub(super) fn update(&self, report: &crate::updates::UpdateReport) {
        // Warnings need action first; otherwise prefer the CLI release over a
        // package release. Derive text from typed data, never rendered cards.
        let hint = if let Some(warning) = report.warnings.first() {
            Some((
                format!("Update failed: {}", warning.message),
                warning.command.clone(),
            ))
        } else {
            report
                .notices
                .iter()
                .find(|notice| notice.name == "rpi")
                .or_else(|| report.notices.first())
                .map(|notice| {
                    (
                        format!("Update: {} {} available", notice.name, notice.latest),
                        notice.command.clone(),
                    )
                })
        };
        *self.text.lock().unwrap() = hint.map(|(status, command)| {
            (
                update_hint_single_line(&status),
                update_hint_single_line(&command),
            )
        });
    }

    pub(super) fn clear(&self) {
        self.text.lock().unwrap().take();
    }

    fn row(&self, width: usize) -> Vec<String> {
        if width == 0 {
            return Vec::new();
        }
        let text = self.text.lock().unwrap();
        let Some((status, command)) = text.as_ref() else {
            return Vec::new();
        };
        // Reserve space for the action before truncating a potentially verbose
        // warning. Common update commands remain fully visible at width 100.
        let action = rpi_tui::truncate_to_width(command, width.saturating_mul(2) / 3, "…");
        let status_width = width.saturating_sub(rpi_tui::visible_width(&action) + 3);
        let status = rpi_tui::truncate_to_width(status, status_width, "…");
        vec![rpi_tui::truncate_to_width(
            &format!("{status} | {action}"),
            width,
            "…",
        )]
    }
}

fn update_hint_single_line(text: &str) -> String {
    rpi_tui::strip_ansi(text)
        .chars()
        .filter(|c| !c.is_control() || c.is_whitespace())
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

impl Component for RegularUpdateHint {
    fn render(&self, width: usize) -> Vec<String> {
        if !rpi_tui::render::is_main_screen_frame() {
            return Vec::new();
        }
        self.row(width)
    }

    fn invalidate(&self) {}

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Append update notices inside the live transcript. Fullscreen mode clears
/// pre-TUI stdout/stderr, so update state must be represented by components.
pub(super) fn add_update_notices(
    container: &Arc<Container>,
    report: &crate::updates::UpdateReport,
) {
    let colors = current_theme().colors;
    let group = Arc::new(Container::new());

    for warning in &report.warnings {
        let body = format!(
            "{}\n{} {}{}",
            colors.error.fg(&warning.message),
            colors.muted.fg("Run"),
            colors.accent.fg(&warning.command),
            colors.muted.fg(" to retry.")
        );
        add_update_panel(&group, "Update Failed", &body, colors.error);
    }

    if let Some(notice) = report.notices.iter().find(|notice| notice.name == "rpi") {
        let body = format!(
            "{} {}{}",
            colors
                .muted
                .fg(&format!("New version {} is available. Run", notice.latest)),
            colors.accent.fg(&notice.command),
            colors.muted.fg(".")
        );
        add_update_panel(&group, "Update Available", &body, colors.warning);
    }

    for notice in report.notices.iter().filter(|notice| notice.name != "rpi") {
        let body = format!(
            "{}\n{} {}",
            colors.muted.fg(&format!(
                "{} {} -> {}",
                notice.name, notice.current, notice.latest
            )),
            colors.muted.fg("Run"),
            colors.accent.fg(&notice.command)
        );
        add_update_panel(&group, "Package Update Available", &body, colors.warning);
    }

    // Other transcript producers append concurrently. Add the fully built
    // group in one operation so card borders and content cannot interleave
    // with user, assistant, tool, or extension messages.
    if group.child_count() > 0 {
        container.add_child(group);
    }
}

pub(super) fn add_update_panel(
    container: &Arc<Container>,
    title: &str,
    body: &str,
    color: rpi_tui::Color,
) {
    container.add_child(Arc::new(Spacer::new(1)));
    container.add_child(Arc::new(DynamicBorder::with_color(color)));
    container.add_child(Arc::new(Text::new(
        format!("{}\n{body}", color.fg(&tui_bold(title))),
        1,
        0,
    )));
    container.add_child(Arc::new(DynamicBorder::with_color(color)));
}

pub(super) fn welcome_capability_line(label: &str, names: &[String]) -> String {
    let c = current_theme().colors;
    let value = if names.is_empty() {
        "none".to_string()
    } else {
        names.join(" · ")
    };
    format!(
        "{} {}",
        c.accent.fg(&format!("{label} ({})", names.len())),
        c.muted.fg(&value)
    )
}

struct CommandRows(Vec<(String, String)>);

impl Component for CommandRows {
    fn render(&self, width: usize) -> Vec<String> {
        if width == 0 {
            return Vec::new();
        }

        let colors = current_theme().colors;
        let column_limit = width.saturating_sub(8) / 2;
        let longest_label = self
            .0
            .iter()
            .map(|(label, _)| rpi_tui::visible_width(label))
            .filter(|label_width| *label_width <= column_limit)
            .max()
            .unwrap_or(0);

        let mut lines = Vec::new();
        for (label, description) in &self.0 {
            let label_width = rpi_tui::visible_width(label);
            let label = colors.accent.fg(label);
            let description = colors.muted.fg(description);
            let row = if label_width <= longest_label && width >= 8 {
                let padding = " ".repeat(longest_label - label_width);
                let separator = colors.dim.fg("—");
                format!("  {label}{padding}  {separator}  {description}")
            } else if width >= 8 {
                format!("  {label}\n    {description}")
            } else {
                format!("{label}\n{description}")
            };
            lines.extend(Text::new(row, usize::from(width > 1), 0).render(width));
        }
        lines
    }

    fn invalidate(&self) {}

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn add_two_column_rows(container: &Arc<Container>, rows: &[(impl AsRef<str>, impl AsRef<str>)]) {
    let rows = rows
        .iter()
        .map(|(label, description)| (label.as_ref().to_owned(), description.as_ref().to_owned()))
        .collect();
    container.add_child(Arc::new(CommandRows(rows)));
}

/// Add the `/help` command listing to the chat container, derived dynamically
/// from `registry` so every registered command, alias, and extension command
/// stays in sync with dispatch.
pub(super) fn add_help_message(container: &Arc<Container>, registry: &CommandRegistry) {
    let c = current_theme().colors;
    container.add_child(Arc::new(Text::new(
        c.md_heading.fg(&tui_bold("📚 Available Commands")),
        1,
        0,
    )));
    container.add_child(Arc::new(Spacer::new(1)));

    let cmds = registry.help_entries();
    add_two_column_rows(container, &cmds);
    container.add_child(Arc::new(Spacer::new(1)));
}

/// Add the `/version` block to the chat container.
pub(super) fn add_version_message(container: &Arc<Container>) {
    let c = current_theme().colors;
    container.add_child(Arc::new(Text::new(
        c.md_heading.fg(&tui_bold("📦 Version Information")),
        1,
        0,
    )));
    container.add_child(Arc::new(Spacer::new(1)));
    // Use the crate version (kept in sync via `version.workspace = true`)
    // instead of the stale hardcoded "v0.1.2".
    container.add_child(Arc::new(Text::new(
        format!(
            "  {} {}",
            c.muted.fg("rpi-cli"),
            c.text.fg(&format!("v{}", crate::VERSION))
        ),
        1,
        0,
    )));
    container.add_child(Arc::new(Text::new(
        format!(
            "  {}",
            c.dim.fg("Rust implementation of pi coding agent TUI")
        ),
        1,
        0,
    )));
    container.add_child(Arc::new(Spacer::new(1)));
}

/// Show the real bundled changelog, including in installed/offline builds.
pub(super) fn add_changelog_message(container: &Arc<Container>) {
    add_changelog_message_with_scope(container, false);
}

pub(super) fn add_changelog_message_with_scope(container: &Arc<Container>, all: bool) {
    let c = current_theme().colors;
    container.add_child(Arc::new(Text::new(
        c.md_heading.fg(&tui_bold(if all {
            "Full Changelog"
        } else {
            "Recent Changes"
        })),
        1,
        0,
    )));
    container.add_child(Arc::new(Spacer::new(1)));
    let entries = crate::changelog::bundled_entries();
    let entries = if all {
        entries
    } else {
        crate::changelog::latest_release(&entries, crate::VERSION)
    };
    let markdown = crate::changelog::format_entries(&entries);
    let markdown = if markdown.is_empty() {
        "No changelog entries found.".into()
    } else {
        markdown
    };
    container.add_child(Arc::new(Markdown::new(markdown, 1, 0)));
    container.add_child(Arc::new(Spacer::new(1)));
}

pub(super) fn add_startup_changelog_message(
    container: &Arc<Container>,
    markdown: &str,
    version: &str,
    collapse: bool,
) {
    container.add_child(Arc::new(DynamicBorder::new()));
    if collapse {
        container.add_child(Arc::new(Text::new(
            format!("Updated to v{version}. Use /changelog to view release notes."),
            1,
            0,
        )));
    } else {
        let c = current_theme().colors;
        container.add_child(Arc::new(Text::new(
            c.md_heading.fg(&tui_bold("What's New")),
            1,
            0,
        )));
        container.add_child(Arc::new(Spacer::new(1)));
        container.add_child(Arc::new(Markdown::new(markdown.to_owned(), 1, 0)));
        container.add_child(Arc::new(Spacer::new(1)));
    }
    container.add_child(Arc::new(DynamicBorder::new()));
    container.add_child(Arc::new(Spacer::new(1)));
}

/// Add the `/hotkeys` block to the chat container.
pub(super) fn add_hotkeys_message(container: &Arc<Container>) {
    let c = current_theme().colors;
    container.add_child(Arc::new(Text::new(
        c.md_heading.fg(&tui_bold("⌨️  Keyboard Shortcuts")),
        1,
        0,
    )));
    container.add_child(Arc::new(Spacer::new(1)));
    let keys: &[(&str, &str)] = &[
        ("Enter", "Send message"),
        ("Shift+Enter", "New line"),
        ("Tab", "Accept autocomplete suggestion"),
        ("Ctrl+A / Ctrl+E", "Line start / end"),
        (
            "Ctrl+K / Ctrl+U",
            "Kill to end / start of line (Ctrl+Y yanks)",
        ),
        ("Ctrl+- / Ctrl+R", "Undo / redo"),
        ("Ctrl+Y / Alt+Y", "Yank / yank-pop"),
        ("Alt+Backspace", "Kill previous word"),
        ("Ctrl+C", "Clear the editor (press twice quickly to exit)"),
        (
            "Ctrl+X",
            "Copy the mouse/editor selection or the last reply",
        ),
        ("Esc", "Abort a running prompt"),
        ("Ctrl+L", "Open model selector"),
        ("Ctrl+P", "Cycle to the next model (live)"),
        ("Ctrl+O", "Expand/collapse all tool output"),
        ("Ctrl+T", "Show/hide reasoning blocks"),
        ("PageUp/Down", "Scroll transcript by one page"),
        ("Home / End", "Jump to transcript start / latest output"),
    ];
    add_two_column_rows(container, keys);
    container.add_child(Arc::new(Spacer::new(1)));
}

/// Add a user message echo to the chat container — a bordered `UserMessageComponent`
/// (surface-colored box with OSC133 prompt-boundary markers) replacing the old
/// plain `> text` echo. A trailing Spacer(1) separates it from the next
// transcript entry (every entry contributes one trailing spacer so
// consecutive turns are separated by exactly one blank line).
pub(super) fn add_user_message(container: &Arc<Container>, text: &str) {
    container.add_child(Arc::new(UserMessageComponent::new(text.to_string())));
    container.add_child(Arc::new(Spacer::new(1)));
}

/// Build the shell command that resumes `session_id` in this project, or
/// `None` when there is nothing to resume. Mirrors upstream's
/// `formatResumeCommand`: `rpi --session <id>`, prefixing
/// `--session-dir <dir>` only when a non-default directory was requested.
pub(super) fn format_resume_command(
    session_id: &str,
    cwd: &std::path::Path,
    session_dir: Option<&std::path::Path>,
) -> Option<String> {
    if session_id.is_empty() {
        return None;
    }
    let mut args = vec![crate::APP_NAME.to_string()];
    if let Some(dir) = session_dir {
        let default = crate::session::default_session_dir(cwd);
        if dir != default.as_path() {
            args.push("--session-dir".to_string());
            args.push(quote_shell_arg(&dir.to_string_lossy()));
        }
    }
    args.push("--session".to_string());
    args.push(session_id.to_string());
    Some(args.join(" "))
}

/// Quote a shell argument when it contains whitespace or shell metacharacters
/// (mirrors upstream's `quoteIfNeeded`).
pub(super) fn quote_shell_arg(value: &str) -> String {
    let needs_quoting = value.is_empty()
        || value
            .chars()
            .any(|c| c.is_whitespace() || "\"'`$&|;<>()*?[]{}!~#\\".contains(c));
    if needs_quoting {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        value.to_string()
    }
}

pub(super) fn add_error_message(container: &Arc<Container>, text: &str) {
    let c = current_theme().colors;
    let text = sanitize_error_message(text);
    container.add_child(Arc::new(Text::new(
        format!("  {} {}", c.error.fg("✗"), c.error.fg(&text)),
        1,
        0,
    )));
    container.add_child(Arc::new(Spacer::new(1)));
}

/// Keep provider diagnostics printable in the transcript. HTTP error bodies
/// may contain carriage returns, terminal escapes, or an unexpectedly large
/// JSON payload; letting those bytes reach the renderer can corrupt the input
/// row or make the whole frame exceed terminal limits.
pub(super) fn sanitize_error_message(text: &str) -> String {
    const MAX_ERROR_CHARS: usize = 16 * 1024;
    let mut result = String::with_capacity(text.len().min(MAX_ERROR_CHARS));
    let mut count = 0;
    // 0 = normal, 1 = escape introducer, 2 = CSI, 3 = OSC.
    let mut escape_mode = 0u8;
    for ch in text.chars() {
        if escape_mode != 0 {
            match escape_mode {
                1 if ch == '[' => escape_mode = 2,
                1 if ch == ']' => escape_mode = 3,
                1 if ch == '\x07' || ('@'..='~').contains(&ch) => escape_mode = 0,
                2 if ('@'..='~').contains(&ch) => escape_mode = 0,
                3 if ch == '\x07' => escape_mode = 0,
                _ => {}
            }
            continue;
        }
        if ch == '\x1b' {
            escape_mode = 1;
            continue;
        }
        if count >= MAX_ERROR_CHARS {
            result.push('…');
            break;
        }
        match ch {
            '\n' | '\t' => {
                result.push(ch);
                count += 1;
            }
            '\r' => {}
            c if c.is_control() => {}
            c => {
                result.push(c);
                count += 1;
            }
        }
    }
    if result.trim().is_empty() {
        "Provider request failed.".to_string()
    } else {
        result
    }
}

/// Resolved usage totals shown by `/usage`, unified with the footer's
/// current-branch `BranchOverview` so resumed/imported/branched sessions never
/// report zeros or include off-branch totals.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct UsageDisplayStats {
    pub(super) message_count: u64,
    pub(super) total_tokens: i64,
    pub(super) cached_tokens: i64,
    pub(super) uncached_tokens: i64,
    pub(super) cost_total: f64,
    pub(super) input_tokens: i64,
    pub(super) output_tokens: i64,
    pub(super) latest_cache_hit_rate: Option<f64>,
}

impl UsageDisplayStats {
    pub(super) fn cache_hit_ratio(&self) -> Option<f64> {
        let input = self.cached_tokens + self.uncached_tokens;
        if input <= 0 {
            return None;
        }
        Some(self.cached_tokens as f64 / input as f64)
    }
}

pub(super) fn resolve_usage_display_stats(
    stats: Option<&crate::agent_session::SessionUsageStats>,
    overview: Option<&rpi_harness::session::types::BranchOverview>,
) -> Option<UsageDisplayStats> {
    if let Some(overview) = overview {
        let cached_tokens = overview.cache_read;
        let uncached_tokens = overview.input + overview.cache_write;
        return Some(UsageDisplayStats {
            message_count: overview.message_count,
            total_tokens: uncached_tokens + overview.output + cached_tokens,
            cached_tokens,
            uncached_tokens,
            cost_total: overview.cost_total,
            input_tokens: overview.input,
            output_tokens: overview.output,
            latest_cache_hit_rate: overview.cache_hit_rate,
        });
    }
    let stats = stats?;
    Some(UsageDisplayStats {
        message_count: stats.message_count,
        total_tokens: stats.total_tokens,
        cached_tokens: stats.cached_tokens,
        uncached_tokens: stats.uncached_tokens,
        cost_total: stats.cost_total,
        input_tokens: stats.uncached_tokens,
        output_tokens: stats
            .total_tokens
            .saturating_sub(stats.cached_tokens + stats.uncached_tokens),
        latest_cache_hit_rate: None,
    })
}

pub(super) fn format_usage_markdown(
    usage: &UsageDisplayStats,
    snapshot: Option<&rpi_harness::agent_harness::LaneSnapshot>,
) -> String {
    let mut lines = vec![
        "## Usage".to_string(),
        String::new(),
        format!("- messages: {}", usage.message_count),
        format!("- total tokens: {}", usage.total_tokens),
        format!("- cached tokens: {}", usage.cached_tokens),
        format!("- uncached tokens: {}", usage.uncached_tokens),
        format!("- cost: ${:.4}", usage.cost_total),
    ];
    match usage.cache_hit_ratio() {
        Some(ratio) => {
            let pct = ratio * 100.0;
            match usage.latest_cache_hit_rate {
                Some(latest) if (pct - latest).abs() >= 0.05 => lines.push(format!(
                    "- cache hit ratio: {:.1}% (latest: {:.1}%)",
                    pct, latest
                )),
                _ => lines.push(format!("- cache hit ratio: {:.1}%", pct)),
            }
        }
        None => lines.push("- cache hit ratio: n/a (no input yet)".to_string()),
    }
    lines.push(String::new());
    lines.push(format!(
        "- input / output: {} / {}",
        usage.input_tokens, usage.output_tokens
    ));
    if let Some(snapshot) = snapshot {
        lines.push(String::new());
        lines.push(format!("- lane: `{}`", snapshot.lane));
        lines.push(format!(
            "- leaf: `{}`",
            snapshot.leaf_id.clone().unwrap_or_else(|| "(empty)".into())
        ));
        if let Some(active) = &snapshot.active {
            lines.push(format!(
                "- active operation: {} (`{}`)",
                active.kind.as_str(),
                active.run_id
            ));
        }
    }
    lines.join("\n")
}

/// Render `/usage` markdown through `Markdown` so headings and inline code
/// render with theme styling rather than exposing raw `##` or backticks.
pub(super) fn add_usage_message(container: &Arc<Container>, markdown: &str) {
    container.add_child(Arc::new(Markdown::new(markdown.to_owned(), 1, 0)));
    container.add_child(Arc::new(Spacer::new(1)));
}

/// Add a neutral note (e.g. unsupported-command message) to the chat container.
pub(super) fn add_note_message(container: &Arc<Container>, text: &str) {
    let c = current_theme().colors;
    let mut lines = text.split('\n');
    let first = lines.next().unwrap_or("");
    let first = first.strip_suffix('\r').unwrap_or(first);
    let mut formatted = format!("  {} {}", c.info.fg("ℹ"), c.muted.fg(first));
    for continuation in lines {
        let continuation = continuation.strip_suffix('\r').unwrap_or(continuation);
        formatted.push('\n');
        if !continuation.is_empty() {
            formatted.push_str("    ");
            formatted.push_str(&c.muted.fg(continuation));
        }
    }
    container.add_child(Arc::new(Text::new(formatted, 1, 0)));
    container.add_child(Arc::new(Spacer::new(1)));
}

/// Build the theme-watcher notify closure: append the reload notice to the
/// transcript and force a full content repaint. Appending alone never requests
/// a frame and the scheduler only paints idle sessions on size/status changes,
/// so without the repaint a background reload (or its parse error) stays
/// invisible until the next interaction repaints the screen.
pub(super) fn theme_watch_notify(
    state: &Arc<TuiState>,
    tui: Arc<TuiAltScreen>,
) -> impl Fn(Result<String, String>) + Send + Sync + 'static {
    // The watcher lives in TuiState; a weak reference avoids a cycle and lets
    // each callback resolve the visible page after history/session navigation.
    let state = Arc::downgrade(state);
    move |result| {
        let Some(state) = state.upgrade() else {
            return;
        };
        let chat = state.notice_container();
        match result {
            Ok(message) => add_note_message(&chat, &message),
            Err(message) => add_error_message(&chat, &message),
        }
        // A full repaint (not scroll-cache reuse) so already-styled
        // transcript rows pick up the new palette too.
        tui.request_render(true);
    }
}

/// Add an explicit skill activation notice to the transcript.
pub(super) fn add_skill_activation_message(container: &Arc<Container>, name: &str) {
    let c = current_theme().colors;
    container.add_child(Arc::new(Text::new(
        format!(
            "  {} {}",
            c.accent.fg("[skill]"),
            c.text.fg(&format!("Activating {name}")),
        ),
        1,
        0,
    )));
    container.add_child(Arc::new(Spacer::new(1)));
}

/// List the skills currently available to this session.
pub(super) fn show_skills_panel(
    chat: &Arc<Container>,
    resources: &rpi_harness::types::AgentHarnessResources,
) {
    let skills = resources.skills.as_deref().unwrap_or(&[]);
    let mut lines = Vec::new();
    lines.push("🧩 Skills available in this session:".to_string());
    if skills.is_empty() {
        lines.push("  (none discovered — create .rpi/skills/ or ~/.rpi/agent/skills/)".into());
    } else {
        for skill in skills {
            let hidden = if skill.disable_model_invocation == Some(true) {
                " [hidden]"
            } else {
                ""
            };
            lines.push(format!(
                "  • {}{} — {}",
                skill.name,
                hidden,
                skill.description.chars().take(72).collect::<String>()
            ));
        }
        lines.push("  Invoke with: /skill:<name> [instructions]".into());
        lines.push("  Compatibility: /skills <name> [instructions]".into());
    }
    container_note_block(chat, &lines.join("\n"));
}

/// Build read-only `/context` rows from the resource snapshot, initialized at
/// startup and refreshed on reload. The selector owns these rows, not the chat.
pub(super) fn context_panel_lines(
    resources: &rpi_harness::types::AgentHarnessResources,
) -> Vec<String> {
    let skills = resources.skills.as_deref().unwrap_or(&[]);
    let templates = resources.prompt_templates.as_deref().unwrap_or(&[]);
    let mut lines: Vec<String> = Vec::new();
    lines.push("📂 Discovered resources for this session:".into());
    if resources.context_files.is_empty() {
        lines.push("  Context: (no context files loaded)".into());
    } else {
        lines.push(format!("  Context ({}):", resources.context_files.len()));
        lines.extend(
            resources
                .context_files
                .iter()
                .map(|path| format!("    • {path}")),
        );
    }

    if skills.is_empty() {
        lines.push(
            "  Skills: (none discovered — create .rpi/skills/ or ~/.rpi/agent/skills/)".into(),
        );
    } else {
        lines.push(format!("  Skills ({}):", skills.len()));
        for s in skills {
            let marker = if s.disable_model_invocation == Some(true) {
                " [hidden]"
            } else {
                ""
            };
            let desc: String = s.description.chars().take(72).collect();
            lines.push(format!("    • {}{marker} — {desc}", s.name));
        }
    }

    if templates.is_empty() {
        lines.push(
            "  Prompt templates: (none — create .rpi/prompts/ or ~/.rpi/agent/prompts/)".into(),
        );
    } else {
        lines.push(format!("  Prompt templates ({}):", templates.len()));
        for t in templates {
            let desc = t
                .description
                .as_deref()
                .unwrap_or("(no description)")
                .chars()
                .take(72)
                .collect::<String>();
            lines.push(format!("    • /{} — {desc}", t.name));
        }
    }
    lines.push(
        "  Use --no-skills/-ns, --no-prompt-templates/-np, --no-context-files/-nc to suppress."
            .into(),
    );
    lines
}

/// Append a multi-line neutral note (header line + body) to the chat container.
pub(super) fn container_note_block(container: &Arc<Container>, body: &str) {
    for line in body.lines() {
        container.add_child(Arc::new(Text::new(line.to_string(), 1, 0)));
    }
    container.add_child(Arc::new(Spacer::new(1)));
}
