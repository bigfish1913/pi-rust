//! Editor-swapping selectors for models, sessions, themes, context, thinking, tools, and images.

use super::*;

// ===========================================================================
// Selectors — editor-container swap (TS showSelector pattern)
// ===========================================================================

/// Browse the current resource snapshot without appending notes to the chat.
/// Both confirm and cancel only dismiss the panel; no resources are unloaded.
pub(super) fn open_context_selector(
    state: &Arc<TuiState>,
    editor_container: &Arc<Container>,
    editor: &Arc<Editor>,
    tui: &Arc<TuiAltScreen>,
    resources: &rpi_harness::types::AgentHarnessResources,
) {
    let items = context_panel_lines(resources)
        .into_iter()
        .map(|line| SelectItem::new(&line, &line))
        .collect();
    let list = Arc::new(SelectList::new(items, 10));
    let close = {
        let state = state.clone();
        let container = editor_container.clone();
        let editor = editor.clone();
        let tui = tui.clone();
        Arc::new(move || close_selector(&state, &container, &editor, &tui))
    };
    list.on_cancel(close.clone());
    list.on_select(Arc::new(move |_| close()));
    open_searchable_selector(
        EditorUi {
            state,
            editor_container,
            editor,
            tui,
        },
        Some("Context — loaded resources"),
        Some("Esc/Enter close · Type to filter · ↑/↓ browse · /usage for token totals"),
        list,
        SelectorKind::Context,
    );
}

/// Swap the `editor_container`'s child (the editor) for a `SelectList`,
/// hiding the editor while the selector is open. Records the selector in
/// `state.active_selector` so the key loop routes to it.
pub(super) fn open_selector(
    state: &Arc<TuiState>,
    editor_container: &Arc<Container>,
    editor: &Arc<Editor>,
    tui: &Arc<TuiAltScreen>,
    list: Arc<SelectList>,
    kind: SelectorKind,
) {
    open_selector_with_view(
        state,
        editor_container,
        editor,
        tui,
        SelectorView::List(list.clone()),
        list,
        kind,
    );
}

/// Open a searchable selector: the list plus a fuzzy-filter search box.
///
/// Returns the wrapper so callers can prefill the query (upstream's
/// `initialSearchInput`). Mirrors `SelectSubmenu` with `searchable: true`.
pub(super) fn open_searchable_selector(
    ui: EditorUi<'_>,
    title: Option<&str>,
    description: Option<&str>,
    list: Arc<SelectList>,
    kind: SelectorKind,
) -> Arc<SearchableSelectList> {
    let EditorUi {
        state,
        editor_container,
        editor,
        tui,
    } = ui;
    let searchable = Arc::new(SearchableSelectList::new(title, description, list));
    open_selector_with_view(
        state,
        editor_container,
        editor,
        tui,
        SelectorView::Searchable(searchable.clone()),
        searchable.clone(),
        kind,
    );
    // `TuiAltScreen::set_focus` only records the focused component; components
    // manage their own focus flag. Without this the search caret never renders
    // (and IME candidate positioning stays on the editor's old caret).
    searchable.set_focused(true);
    searchable
}

/// Open a selector with an optional framed view. Native extension selectors
/// wrap the list with a title and hint while built-in selectors keep the list
/// as the complete view.
///
/// `view_router` receives keys (a bare list, or a searchable wrapper) while
/// `view` is what renders — the two are the same object for every built-in
/// selector, but extension selectors frame a plain list.
pub(super) fn open_selector_with_view<V: Component + 'static>(
    state: &Arc<TuiState>,
    editor_container: &Arc<Container>,
    editor: &Arc<Editor>,
    tui: &Arc<TuiAltScreen>,
    view_router: SelectorView,
    view: Arc<V>,
    kind: SelectorKind,
) {
    // Dispatch ui_prompt_start event
    dispatch_ui_prompt_event(state);

    // Unfocus the editor so its cursor marker doesn't render behind the list.
    editor.set_focused(false);
    // A selector replaces the editor slot. Drop stale slash/@file
    // suggestions so they cannot reappear after the selector closes.
    state.autocomplete_container.clear();
    // Swap: clear the container and add the selector view.
    editor_container.clear();
    editor_container.add_child(view.clone());
    *state.active_selector.lock().unwrap() = Some((view_router, kind));
    let focused: Arc<dyn Component> = view;
    tui.set_focus(Some(focused));
    tui.request_render(false);
}

/// Restore the editor into the `editor_container` and clear the active
/// selector. Called by selector `on_cancel` and the Esc handler.
pub(super) fn close_selector(
    state: &Arc<TuiState>,
    editor_container: &Arc<Container>,
    editor: &Arc<Editor>,
    tui: &Arc<TuiAltScreen>,
) {
    // Dispatch ui_prompt_end event
    dispatch_ui_prompt_event_end(state);

    editor_container.clear();
    editor_container.add_child(editor.clone());
    state.autocomplete_container.clear();
    editor.set_focused(true);
    *state.active_selector.lock().unwrap() = None;
    *state.active_extension_cancel.lock().unwrap() = None;
    tui.set_focus(Some(editor.clone()));
    tui.request_render(false);
    state.set_program_dialog(None);
}

/// Build + open the `/model` selector. Items are the resolved catalog (display
/// label = model name; description = id), with the current model marked.
/// Selecting applies the model **live** via `lane.set_model` (takes effect on
/// the next user message — the in-flight run's config is already snapshotted),
/// updates the footer, and notes the next-prompt effect.
pub(super) fn open_model_selector(
    ui: EditorUi<'_>,
    catalog: &[rpi_ai::Model],
    lane: &Arc<dyn AgentLane>,
    lane_model_id: &str,
    initial_search: Option<&str>,
) -> Option<Arc<SearchableSelectList>> {
    let EditorUi {
        state,
        editor_container,
        editor,
        tui,
    } = ui;
    let items = model_selector_items(catalog, lane_model_id);
    if items.is_empty() {
        add_note_message(
            &state.notice_container(),
            "No models in the catalog. Use --model at startup to select one.",
        );
        tui.request_render(false);
        return None;
    }
    let selected_idx = model_selector_current_index(&items, lane_model_id);
    let list = Arc::new(SelectList::new(items, 10));
    if let Some(idx) = selected_idx {
        list.set_selected_index(idx);
    }

    // Capture the catalog + lane so the on_select closure can resolve the
    // chosen Model and apply it. `on_select` fires on the blocking key thread,
    // so the async `set_model` runs on a spawned task (matches Ctrl+P).
    let catalog_arc = catalog.to_vec();
    let state_sel = state.clone();
    let ec_sel = editor_container.clone();
    let editor_sel = editor.clone();
    let tui_sel = tui.clone();
    let chat_sel = state.notice_container();
    let lane_sel = lane.clone();
    list.on_select(Arc::new(move |item| {
        let Some(model) = find_model_selector_match(&catalog_arc, &item.value) else {
            add_note_message(
                &chat_sel,
                &format!("Model {} not found in catalog.", item.label),
            );
            close_selector(&state_sel, &ec_sel, &editor_sel, &tui_sel);
            return;
        };

        let lane = lane_sel.clone();
        let state = state_sel.clone();
        let tui = tui_sel.clone();
        state.session_write_tasks.clone().spawn(async move {
            report_model_selection(&lane, &state, &tui, model, false).await;
        });
        close_selector(&state_sel, &ec_sel, &editor_sel, &tui_sel);
    }));
    let state_cancel = state.clone();
    let ec_cancel = editor_container.clone();
    let editor_cancel = editor.clone();
    let tui_cancel = tui.clone();
    list.on_cancel(Arc::new(move || {
        close_selector(&state_cancel, &ec_cancel, &editor_cancel, &tui_cancel);
    }));

    let searchable = open_searchable_selector(
        ui,
        Some("Select model"),
        Some("Type to filter by name, provider, or id"),
        list,
        SelectorKind::Model,
    );
    if let Some(term) = initial_search {
        searchable.set_search_text(term);
    }
    Some(searchable)
}

/// Resolve a hot-cycle against the live lane, including authenticated models
/// from other providers. Keep the actual current model when it is off-scope.
pub(super) async fn cycle_model(
    lane: &Arc<dyn AgentLane>,
    catalog: &[rpi_ai::Model],
    backwards: bool,
) -> Result<Option<rpi_ai::Model>, String> {
    if catalog.is_empty() {
        return Ok(None);
    }
    let current = lane.get_model().await.map_err(|error| error.to_string())?;
    let scope = scoped_catalog(catalog, &current);
    Ok(if backwards {
        cycle_prev_model(&scope, &current)
    } else {
        cycle_next_model(&scope, &current)
    })
}

/// Commit UI/default changes only after the live lane accepts the model.
///
/// `save_default` is the *only* way this function touches `settings.json`:
/// session-scoped switches (`/model`, the Ctrl+P cycle) pass `false` and stay
/// in memory, so they can never silently overwrite the persisted default.
/// Callers that mean to persist (`/settings` → Default model) pass `true`.
pub(super) async fn apply_model_selection(
    lane: &Arc<dyn AgentLane>,
    state: &Arc<TuiState>,
    model: rpi_ai::Model,
    save_default: bool,
) -> Result<String, String> {
    lane.set_model(model.clone())
        .await
        .map_err(|error| format!("Could not switch model: {error}"))?;
    state.set_current_model(&model);
    dispatch_model_select(state, &model);
    let mut note = format!(
        "Model set to {}/{} — applies to the next message.",
        model.provider, model.id
    );
    if save_default {
        match set_default_model(&model.provider, &model.id) {
            Ok(_) => note.push_str(" Default saved."),
            Err(error) => note.push_str(&format!(" Could not save the default: {error}")),
        }
    } else {
        // Session-scoped switch: point at the explicit way to make it stick
        // instead of writing the default behind the user's back.
        note.push_str(" Not saved as the default — use /settings to change it.");
    }
    Ok(note)
}

/// Notify extensions immediately, including while the agent is idle. The
/// payload mirrors the JS extension API's `model_select` event.
pub(super) fn dispatch_model_select(state: &Arc<TuiState>, model: &rpi_ai::Model) {
    let snapshot = state
        .extension_session
        .lock()
        .ok()
        .and_then(|session| session.snapshot_arc());
    let Some(snapshot) = snapshot else {
        return;
    };
    let payload = serde_json::json!({ "model": model }).to_string();
    rpi_extensions::dispatch_data_event(&snapshot, rpi_plugin_sdk::EventTag::ModelSelect, &payload);
}

pub(super) async fn report_model_selection(
    lane: &Arc<dyn AgentLane>,
    state: &Arc<TuiState>,
    tui: &Arc<TuiAltScreen>,
    model: rpi_ai::Model,
    save_default: bool,
) {
    match apply_model_selection(lane, state, model, save_default).await {
        Ok(note) => add_note_message(&state.notice_container(), &note),
        Err(error) => add_error_message(&state.notice_container(), &error),
    }
    tui.request_render(false);
}

/// Cycle after the current provider/API/model identity, wrapping to the first.
/// An empty catalog returns `None`; a missing anchor returns the first entry.
pub(super) fn cycle_next_model(
    catalog: &[rpi_ai::Model],
    current: &rpi_ai::Model,
) -> Option<rpi_ai::Model> {
    if catalog.is_empty() {
        return None;
    }
    let idx = catalog.iter().position(|m| {
        m.provider == current.provider
            && m.api == current.api
            && m.id.eq_ignore_ascii_case(&current.id)
    });
    match idx {
        Some(i) => {
            let next = (i + 1) % catalog.len();
            Some(catalog[next].clone())
        }
        None => Some(catalog[0].clone()),
    }
}

/// Cycle before the current provider/API/model identity, wrapping to the last —
/// the mirror of [`cycle_next_model`] for the previous-model hotkey.
pub(super) fn cycle_prev_model(
    catalog: &[rpi_ai::Model],
    current: &rpi_ai::Model,
) -> Option<rpi_ai::Model> {
    if catalog.is_empty() {
        return None;
    }
    let idx = catalog.iter().position(|m| {
        m.provider == current.provider
            && m.api == current.api
            && m.id.eq_ignore_ascii_case(&current.id)
    });
    match idx {
        Some(i) => {
            let prev = (i + catalog.len() - 1) % catalog.len();
            Some(catalog[prev].clone())
        }
        None => Some(catalog[0].clone()),
    }
}

/// Build + open the `/session` selector. Lists JSONL session files under the
/// selected session directory, newest-first, labelled with the session name or
/// first prompt so two sessions are distinguishable. Header-only sessions are
/// skipped: there is nothing to switch to.
///
/// The default scope is the current project (fork issue #13). Tab toggles to All,
/// which tags rows with their project directory. The scope resets to Project on
/// every open, so it cannot leak between sessions.
pub(super) fn open_session_selector(
    state: &Arc<TuiState>,
    editor_container: &Arc<Container>,
    editor: &Arc<Editor>,
    tui: &Arc<TuiAltScreen>,
    tx: &mpsc::UnboundedSender<TuiMessage>,
) {
    *state.session_scope.lock().unwrap() = crate::session::SessionScope::Project;
    let scope = *state.session_scope.lock().unwrap();
    let items = session_selector_items(state, scope);
    // Keep the picker installed even with zero rows: it advertises Tab for All,
    // and without an active selector the key loop cannot own Tab. The empty
    // list renders "No matching items"; Tab then rebuilds the rows in place.
    let description = if items.is_empty() {
        "No sessions for this project · Tab: all projects"
    } else {
        "Type to filter · Tab: all projects"
    };
    let description = description.to_string();
    let mut list = SelectList::new(items, 10);
    list.set_layout(session_selector_layout());
    let list = Arc::new(list);

    let state_sel = state.clone();
    let ec_sel = editor_container.clone();
    let editor_sel = editor.clone();
    let tui_sel = tui.clone();
    let tx_sel = tx.clone();
    list.on_select(Arc::new(move |item| {
        // Close the selector first, then ask the async loop to hot-switch:
        // opening the session file + swapping the harness backing is async
        // (repo list/open) and must not run on the blocking key thread.
        close_selector(&state_sel, &ec_sel, &editor_sel, &tui_sel);
        let _ = tx_sel.send(TuiMessage::SwitchSession(item.value.clone()));
    }));
    let state_cancel = state.clone();
    let ec_cancel = editor_container.clone();
    let editor_cancel = editor.clone();
    let tui_cancel = tui.clone();
    list.on_cancel(Arc::new(move || {
        close_selector(&state_cancel, &ec_cancel, &editor_cancel, &tui_cancel);
    }));

    open_searchable_selector(
        EditorUi {
            state,
            editor_container,
            editor,
            tui,
        },
        Some("Resume session"),
        Some(&description),
        list,
        SelectorKind::Session,
    );
}

/// Key-loop hook: a bare Tab in the open `/session` selector toggles its scope.
/// Split out of the key loop so the routing itself is probe-able (the loop's
/// `selector_open()` branch is not reachable from a unit test).
pub(super) fn selector_owns_key(state: &Arc<TuiState>, key: &KeyEvent) -> bool {
    key.code == KeyCode::Tab && key.modifiers == KeyModifiers::NONE && toggle_session_scope(state)
}

/// Tab in the open `/session` selector swaps the scope and rebuilds the rows in
/// place. The typed filter is re-applied from the search input so switching
/// scope cannot silently widen an active query. Returns false when the active
/// selector is not the session picker, letting the key loop fall through.
pub(super) fn toggle_session_scope(state: &Arc<TuiState>) -> bool {
    let guard = state.active_selector.lock().unwrap();
    let Some((SelectorView::Searchable(searchable), SelectorKind::Session)) = guard.as_ref() else {
        return false;
    };
    let searchable = searchable.clone();
    drop(guard);
    let mut scope = state.session_scope.lock().unwrap();
    let next = scope.toggled();
    *scope = next;
    drop(scope);
    let filter = searchable.input().get_value();
    let list = searchable.list();
    list.set_items(session_selector_items(state, next));
    list.set_filter(&filter);
    true
}

/// Layout options for the `/session` picker: allow wide titles up to 72
/// columns while keeping a 28-column floor so 80-column terminals retain room
/// for right-hand metadata (`5KB · <id>`).
fn session_selector_layout() -> rpi_tui::SelectListLayoutOptions {
    rpi_tui::SelectListLayoutOptions {
        min_primary_column_width: Some(28),
        max_primary_column_width: Some(72),
        truncate_primary: None,
    }
}

/// Build rows for one scope. The All view prefixes each row with its project so
/// a flat list stays attributable; the project view uses the cwd-encoded
/// directory the repo itself writes into.
fn session_selector_items(
    state: &Arc<TuiState>,
    scope: crate::session::SessionScope,
) -> Vec<SelectItem> {
    let mut items: Vec<SelectItem> = Vec::new();
    for entry in crate::session::list_session_files_in_scope_sync(
        &state.session_cwd,
        &state.session_dir,
        scope,
    ) {
        let summary = crate::session::summarize_session_file(&entry.path);
        if summary.empty {
            continue;
        }
        let stem = entry
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("(unnamed)")
            .to_string();
        let label = crate::session::session_display_label(&summary);
        let id_tail = stem.rsplit('_').next().unwrap_or(&stem);
        let short_id = crate::session::short_session_id(id_tail);
        let mut description = format!(
            "{} · {}",
            crate::session::format_session_bytes(summary.bytes),
            short_id,
        );
        if let Some(project) = &entry.project {
            description = format!("{project} · {description}");
        }
        items.push(
            SelectItem::new(&entry.path.to_string_lossy(), &label)
                .with_description(&description)
                .with_search_text(&format!("{label} {short_id} {stem}")),
        );
    }
    items
}

pub(super) fn custom_entry_display_text(
    custom_type: &str,
    data: Option<&serde_json::Value>,
) -> Option<String> {
    let data = data?;
    let text = data
        .get("summary")
        .or_else(|| data.get("text"))
        .or_else(|| data.get("output"))
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())?;
    let label = match custom_type {
        "compactionSummary" => "Compaction summary",
        "branchSummary" => "Branch summary",
        "bashExecution" => "Command output",
        other => other,
    };
    Some(format!("{label}: {text}"))
}

/// Max characters (not bytes) kept in a user-message preview. Char-boundary
/// safe on multi-byte text — `&text[..n]` would panic there.
const TREE_PREVIEW_MAX_CHARS: usize = 60;

/// One-line preview of a user message's text content, or `None` when there is
/// nothing meaningful to show. Only user messages get previews: assistant,
/// toolResult, and custom entries keep the plain `type #seq` row (tool output
/// is long and noisy), per the #387 review. Newlines and whitespace runs are
/// collapsed to single spaces so a multi-line message cannot break the row.
/// A message with no text but with image blocks yields an `[image]` placeholder
/// instead of a blank line.
fn user_message_preview(entry: &Entry) -> Option<String> {
    let AgentMessage::User(user) = entry.as_message()? else {
        return None;
    };
    // Collapse whitespace runs while copying, stopping one character past the
    // budget: a long paste costs a bounded amount of work instead of a
    // `collect::<Vec<_>>()` of every word plus a joined copy. The prefix built
    // here is character-identical to `split_whitespace().join(" ")`.
    let text = user_message_text(user);
    let mut collapsed = String::new();
    let mut chars = 0usize;
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            pending_space = !collapsed.is_empty();
            continue;
        }
        if pending_space {
            if chars > TREE_PREVIEW_MAX_CHARS {
                break;
            }
            collapsed.push(' ');
            chars += 1;
            pending_space = false;
        }
        if chars > TREE_PREVIEW_MAX_CHARS {
            break;
        }
        collapsed.push(ch);
        chars += 1;
    }
    if chars > TREE_PREVIEW_MAX_CHARS {
        let truncated: String = collapsed.chars().take(TREE_PREVIEW_MAX_CHARS).collect();
        return Some(format!("{truncated}…"));
    }
    if collapsed.is_empty() {
        let has_image = match &user.content {
            rpi_ai::types::UserContent::Blocks(blocks) => blocks
                .iter()
                .any(|block| matches!(block, Content::Image(_))),
            rpi_ai::types::UserContent::Text(_) => false,
        };
        if has_image {
            return Some("[image]".to_string());
        }
        return None;
    }
    Some(collapsed)
}

/// Build the `/tree` row for one entry. Keeps the existing `type #seq` label
/// (`(current)` marker on the leaf), the short id, and the type/seq/id search
/// text; a user-message preview rides along in the description and the search
/// text so the filter box can match "what I said" (issue #387).
fn tree_entry_item(entry: &Entry, is_current: bool) -> SelectItem {
    let label = if is_current {
        format!("{} #{} (current)", entry.entry_type(), entry.seq())
    } else {
        format!("{} #{}", entry.entry_type(), entry.seq())
    };
    let short_id = &entry.id()[..entry.id().len().min(12)];
    let preview = user_message_preview(entry);
    let description = match &preview {
        Some(text) => format!("{short_id} — {text}"),
        None => short_id.to_string(),
    };
    // Search on the entry type, sequence, and id so `/tree` stays usable in
    // long sessions, plus the user-message preview so a remembered phrase is
    // enough to find the right fork point.
    let mut search_text = format!("{} {} {}", entry.entry_type(), entry.seq(), entry.id());
    if let Some(text) = &preview {
        search_text.push(' ');
        search_text.push_str(text);
    }
    SelectItem::new(entry.id(), &label)
        .with_description(&description)
        .with_search_text(&search_text)
}

/// Index of the current leaf in the `/tree` entry list, so the selector opens
/// centered on where the user already is instead of the oldest entry.
fn tree_current_index(entries: &[Entry], current: Option<&str>) -> Option<usize> {
    let current_id = current?;
    entries.iter().position(|entry| entry.id() == current_id)
}

/// Open a selector for the current session's persisted entry tree. Selecting a
/// message moves the main lane leaf to that entry, then the caller reloads the
/// visible branch from durable storage.
pub(super) async fn open_tree_selector(
    harness: &AgentHarness,
    state: &Arc<TuiState>,
    editor_container: &Arc<Container>,
    editor: &Arc<Editor>,
    tui: &Arc<TuiAltScreen>,
    tx: &mpsc::UnboundedSender<TuiMessage>,
) {
    let entries = match harness
        .session()
        .view("main")
        .find_entries(&EntryQuery {
            order: Some(EntryOrder::OldestFirst),
            ..Default::default()
        })
        .await
    {
        Ok(entries) => entries,
        Err(error) => {
            add_error_message(
                &state.notice_container(),
                &format!("Could not read session tree: {error}"),
            );
            tui.request_render(false);
            return;
        }
    };
    let current = harness.session().get_leaf_id().await.ok().flatten();
    let items: Vec<SelectItem> = entries
        .iter()
        .map(|entry| tree_entry_item(entry, current.as_deref() == Some(entry.id())))
        .collect();
    if items.is_empty() {
        add_note_message(
            &state.notice_container(),
            "The current session has no entries to navigate.",
        );
        tui.request_render(false);
        return;
    }
    let list = Arc::new(SelectList::new(items, 12));
    // Open centered on the current leaf instead of the first (oldest) entry.
    if let Some(index) = tree_current_index(&entries, current.as_deref()) {
        list.set_selected_index(index);
    }
    let state_sel = state.clone();
    let ec_sel = editor_container.clone();
    let editor_sel = editor.clone();
    let tui_sel = tui.clone();
    let tx_sel = tx.clone();
    list.on_select(Arc::new(move |item| {
        let _ = tx_sel.send(TuiMessage::NavigateTree(item.value.clone()));
        close_selector(&state_sel, &ec_sel, &editor_sel, &tui_sel);
    }));
    let state_cancel = state.clone();
    let ec_cancel = editor_container.clone();
    let editor_cancel = editor.clone();
    let tui_cancel = tui.clone();
    list.on_cancel(Arc::new(move || {
        close_selector(&state_cancel, &ec_cancel, &editor_cancel, &tui_cancel);
    }));
    open_searchable_selector(
        EditorUi {
            state,
            editor_container,
            editor,
            tui,
        },
        Some("Session tree"),
        Some("Type to filter by entry type, sequence, or id"),
        list,
        SelectorKind::Tree,
    );
}

/// Build theme picker rows (built-in presets + discovered custom themes),
/// annotating the active theme (defaulting to `"dark"`) with `" (current)"`
/// and returning its index for preselection.
pub(super) fn theme_selector_items<S: AsRef<str>>(
    custom_names: impl IntoIterator<Item = S>,
    active_theme: Option<&str>,
) -> (Vec<SelectItem>, Option<usize>) {
    let active = active_theme
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("dark");
    let presets = [
        ("dark", "Dark", "Default dark theme"),
        ("light", "Light", "Light background"),
        ("monochrome", "Monochrome", "No color accents"),
    ];
    let mut items = Vec::new();
    let mut selected_idx = None;
    for (value, label, desc) in presets {
        let is_current = value.eq_ignore_ascii_case(active);
        if is_current {
            selected_idx = Some(items.len());
        }
        let description = if is_current {
            format!("{desc} (current)")
        } else {
            desc.to_string()
        };
        items.push(SelectItem::new(value, label).with_description(&description));
    }
    for name in custom_names {
        let name = name.as_ref();
        let is_current = name.eq_ignore_ascii_case(active);
        if is_current && selected_idx.is_none() {
            selected_idx = Some(items.len());
        }
        let item = if is_current {
            SelectItem::new(name, name).with_description("Custom theme (current)")
        } else {
            SelectItem::new(name, name)
        };
        items.push(item);
    }
    (items, selected_idx)
}

/// Build + open the `/theme` selector. Built-in presets come first, then any
/// discovered custom themes (project + global theme dirs). Selecting applies
/// the theme live and persists it; custom themes are parsed only on select.
pub(super) fn open_theme_selector(
    state: &Arc<TuiState>,
    editor_container: &Arc<Container>,
    editor: &Arc<Editor>,
    tui: &Arc<TuiAltScreen>,
) {
    let custom_names: Vec<String> = state
        .theme_registry
        .read()
        .ok()
        .map(|registry| registry.names().cloned().collect())
        .unwrap_or_default();
    let active = state.active_theme_spec();
    let (items, selected_idx) = theme_selector_items(&custom_names, active.as_deref());
    let list = Arc::new(SelectList::new(items, 10));
    if let Some(idx) = selected_idx {
        list.set_selected_index(idx);
    }

    let state_sel = state.clone();
    let ec_sel = editor_container.clone();
    let editor_sel = editor.clone();
    let tui_sel = tui.clone();
    let chat_sel = state.notice_container();
    list.on_select(Arc::new(move |item| {
        let registry = state_sel.theme_registry.read().ok().map(|r| r.clone());
        match crate::themes::apply_and_persist(
            &item.value,
            &state_sel.theme_manager,
            registry.as_ref(),
        ) {
            Ok(message) => {
                state_sel.set_active_theme_spec(Some(item.value.clone()));
                if let Some(registry_now) = registry.as_ref() {
                    crate::themes::restart_theme_watcher(
                        &state_sel.theme_watcher,
                        Some(&item.value),
                        registry_now,
                        &state_sel.theme_manager,
                        theme_watch_notify(&state_sel, tui_sel.clone()),
                    );
                }
                add_note_message(&chat_sel, &message);
            }
            Err(message) => add_error_message(&chat_sel, &message),
        }
        close_selector(&state_sel, &ec_sel, &editor_sel, &tui_sel);
        tui_sel.render_now(true);
    }));
    let state_cancel = state.clone();
    let ec_cancel = editor_container.clone();
    let editor_cancel = editor.clone();
    let tui_cancel = tui.clone();
    list.on_cancel(Arc::new(move || {
        close_selector(&state_cancel, &ec_cancel, &editor_cancel, &tui_cancel);
    }));

    open_selector(
        state,
        editor_container,
        editor,
        tui,
        list,
        SelectorKind::Theme,
    );
}

/// Sentinel value for the "Add new provider" row in the `/provider` picker.
const ADD_PROVIDER_VALUE: &str = "__add_provider__";
/// Sentinel value for the "Remove provider" row in the `/provider` picker.
const REMOVE_PROVIDER_VALUE: &str = "__remove_provider__";

/// Trailing management actions appended to the `/provider` picker. Both rows
/// use single-column ASCII prefix signs (`+` / `-`) so their labels stay
/// vertically aligned and fit comfortably without truncation.
fn provider_action_items() -> [SelectItem; 2] {
    [
        SelectItem::new(ADD_PROVIDER_VALUE, "+ Add new provider")
            .with_description("Interactive form → writes ~/.rpi/agent/models.json")
            .with_search_text("add new provider"),
        SelectItem::new(REMOVE_PROVIDER_VALUE, "- Remove provider")
            .with_description("Delete a models.json provider")
            .with_search_text("remove delete provider"),
    ]
}

fn provider_selector_layout() -> rpi_tui::SelectListLayoutOptions {
    rpi_tui::SelectListLayoutOptions {
        min_primary_column_width: Some(20),
        max_primary_column_width: Some(36),
        truncate_primary: None,
    }
}

/// Pick a provider for the current session; the async loop applies and saves it.
pub(super) fn open_provider_selector(
    state: &Arc<TuiState>,
    editor_container: &Arc<Container>,
    editor: &Arc<Editor>,
    tui: &Arc<TuiAltScreen>,
    extension_session: &crate::session::ExtensionSessionCell,
    tx: &mpsc::UnboundedSender<TuiMessage>,
    current_provider: Option<&str>,
) {
    let mut items = provider_selector_items(
        &current_provider_manifests(extension_session),
        current_provider,
    );
    if items.is_empty() {
        add_note_message(
            &state.notice_container(),
            "No providers available. Use \"Add new provider\" to configure one in ~/.rpi/agent/models.json.",
        );
        tui.request_render(false);
        return;
    }
    // The trailing actions turn the picker into a small management surface.
    items.extend(provider_action_items());
    let selected = provider_selector_current_index(&items, current_provider);
    let mut list = SelectList::new(items, 10);
    if let Some(index) = selected {
        list.set_selected_index(index);
    }
    list.set_layout(provider_selector_layout());
    let list = Arc::new(list);

    let state_sel = state.clone();
    let ec_sel = editor_container.clone();
    let editor_sel = editor.clone();
    let tui_sel = tui.clone();
    let tx_sel = tx.clone();
    list.on_select(Arc::new(move |item| {
        if item.value == ADD_PROVIDER_VALUE {
            close_selector(&state_sel, &ec_sel, &editor_sel, &tui_sel);
            begin_provider_form(&state_sel, &ec_sel, &editor_sel, &tui_sel);
            return;
        }
        if item.value == REMOVE_PROVIDER_VALUE {
            close_selector(&state_sel, &ec_sel, &editor_sel, &tui_sel);
            open_provider_remove_selector(&state_sel, &ec_sel, &editor_sel, &tui_sel);
            return;
        }
        let _ = tx_sel.send(TuiMessage::SwitchProvider(item.value.clone()));
        close_selector(&state_sel, &ec_sel, &editor_sel, &tui_sel);
    }));
    let state_cancel = state.clone();
    let ec_cancel = editor_container.clone();
    let editor_cancel = editor.clone();
    let tui_cancel = tui.clone();
    list.on_cancel(Arc::new(move || {
        close_selector(&state_cancel, &ec_cancel, &editor_cancel, &tui_cancel);
    }));

    // Searchable like `/model` so the selector carries a title, a filter box,
    // and the Enter/Esc affordances instead of a bare list.
    open_searchable_selector(
        EditorUi {
            state,
            editor_container,
            editor,
            tui,
        },
        Some("Select provider"),
        Some("Type to filter providers · Enter selects · Esc cancels"),
        list,
        SelectorKind::Provider,
    );
}

/// Row the provider picker opens on: the provider the session is already
/// using, when the catalog lists it. `/model` and `/theme` already open on the
/// current item; `/provider` opened on the first catalog row instead, so Enter
/// switched providers rather than confirming the current one.
pub(super) fn provider_selector_current_index(
    items: &[SelectItem],
    current: Option<&str>,
) -> Option<usize> {
    let current = current?;
    items
        .iter()
        .position(|item| item.value.eq_ignore_ascii_case(current))
}

/// Pick a provider for `/login`, then run its OAuth or API-key flow.
pub(super) fn open_login_provider_selector(
    state: &Arc<TuiState>,
    editor_container: &Arc<Container>,
    editor: &Arc<Editor>,
    tui: &Arc<TuiAltScreen>,
    extension_session: &crate::session::ExtensionSessionCell,
    tx: &mpsc::UnboundedSender<TuiMessage>,
) {
    let manifests = current_provider_manifests(extension_session);
    let oauth_providers = current_oauth_providers(extension_session);
    let items = login_provider_items_with_oauth(&manifests, &oauth_providers);
    if items.is_empty() {
        add_note_message(
            &state.notice_container(),
            "No login-capable providers are loaded. Configure a provider or install an extension first.",
        );
        tui.request_render(false);
        return;
    }
    let list = Arc::new(SelectList::new(items, 10));
    let state_sel = state.clone();
    let ec_sel = editor_container.clone();
    let editor_sel = editor.clone();
    let tui_sel = tui.clone();
    let tx_sel = tx.clone();
    let extension_session_sel = extension_session.clone();
    list.on_select(Arc::new(move |item| {
        close_selector(&state_sel, &ec_sel, &editor_sel, &tui_sel);
        begin_provider_login(
            &state_sel,
            &ec_sel,
            &editor_sel,
            &tui_sel,
            &tx_sel,
            &extension_session_sel,
            &item.value,
        );
    }));
    let state_cancel = state.clone();
    let ec_cancel = editor_container.clone();
    let editor_cancel = editor.clone();
    let tui_cancel = tui.clone();
    list.on_cancel(Arc::new(move || {
        close_selector(&state_cancel, &ec_cancel, &editor_cancel, &tui_cancel);
    }));
    open_searchable_selector(
        EditorUi {
            state,
            editor_container,
            editor,
            tui,
        },
        Some("Log in to provider"),
        Some("Type to filter providers · Enter selects · Esc cancels"),
        list,
        SelectorKind::Provider,
    );
}
pub(super) fn open_logout_provider_selector(
    state: &Arc<TuiState>,
    editor_container: &Arc<Container>,
    editor: &Arc<Editor>,
    tui: &Arc<TuiAltScreen>,
    tx: &mpsc::UnboundedSender<TuiMessage>,
) {
    let items = stored_credential_items();
    if items.is_empty() {
        add_note_message(
            &state.notice_container(),
            "No saved provider credentials found.",
        );
        tui.request_render(false);
        return;
    }
    let list = Arc::new(SelectList::new(items, 10));
    let state_sel = state.clone();
    let ec_sel = editor_container.clone();
    let editor_sel = editor.clone();
    let tui_sel = tui.clone();
    let tx_sel = tx.clone();
    list.on_select(Arc::new(move |item| {
        let _ = tx_sel.send(TuiMessage::LogoutProvider(item.value.clone()));
        close_selector(&state_sel, &ec_sel, &editor_sel, &tui_sel);
    }));
    let state_cancel = state.clone();
    let ec_cancel = editor_container.clone();
    let editor_cancel = editor.clone();
    let tui_cancel = tui.clone();
    list.on_cancel(Arc::new(move || {
        close_selector(&state_cancel, &ec_cancel, &editor_cancel, &tui_cancel);
    }));
    open_searchable_selector(
        EditorUi {
            state,
            editor_container,
            editor,
            tui,
        },
        Some("Log out provider"),
        Some("Type to filter providers · Enter removes · Esc cancels"),
        list,
        SelectorKind::Provider,
    );
}
/// Open the "remove provider" picker: lists only the providers defined in
/// `models.json` (built-ins cannot be removed), and deletes the chosen one.
pub(super) fn open_provider_remove_selector(
    state: &Arc<TuiState>,
    editor_container: &Arc<Container>,
    editor: &Arc<Editor>,
    tui: &Arc<TuiAltScreen>,
) {
    let items = removable_provider_items();
    if items.is_empty() {
        add_note_message(
            &state.notice_container(),
            "No removable providers. Only providers defined in ~/.rpi/agent/models.json can be removed.",
        );
        tui.request_render(false);
        return;
    }
    let list = Arc::new(SelectList::new(items, 10));

    let state_sel = state.clone();
    let ec_sel = editor_container.clone();
    let editor_sel = editor.clone();
    let tui_sel = tui.clone();
    let chat_sel = state.notice_container();
    list.on_select(Arc::new(move |item| {
        match remove_provider(&item.value) {
            Ok(note) => add_note_message(&chat_sel, &note),
            Err(error) => add_error_message(&chat_sel, &error),
        }
        close_selector(&state_sel, &ec_sel, &editor_sel, &tui_sel);
    }));
    let state_cancel = state.clone();
    let ec_cancel = editor_container.clone();
    let editor_cancel = editor.clone();
    let tui_cancel = tui.clone();
    list.on_cancel(Arc::new(move || {
        close_selector(&state_cancel, &ec_cancel, &editor_cancel, &tui_cancel);
    }));

    open_searchable_selector(
        EditorUi {
            state,
            editor_container,
            editor,
            tui,
        },
        Some("Remove provider"),
        Some("Type to filter · Enter deletes · Esc cancels"),
        list,
        SelectorKind::Provider,
    );
}

// ===========================================================================
// Feasible selectors — /thinking, /tools, /images
// ===========================================================================

/// One-line descriptions for each thinking level, ported from
/// thinking-selector.ts (the TS `getThinkingLevelDescription` table).
pub(super) fn thinking_level_description(level: rpi_ai::types::ThinkingLevel) -> &'static str {
    use rpi_ai::types::ThinkingLevel::*;
    match level {
        Off => "Off — No reasoning",
        Minimal => "Minimal — Brief reasoning (~1k tokens)",
        Low => "Low — Light reasoning (~2k tokens)",
        Medium => "Medium — Moderate reasoning (~80% of max)",
        High => "High — Extensive reasoning (~95% of max)",
        Xhigh => "Xhigh — Near-maximal reasoning",
        Max => "Max — Maximum reasoning",
    }
}

/// Best-effort synchronous read of the lane's active thinking level, matching
/// [`open_tools_selector`]'s `Handle::try_current()` pattern.
pub(super) fn current_thinking_level(
    lane: &Arc<dyn AgentLane>,
) -> Option<rpi_ai::types::ThinkingLevel> {
    match tokio::runtime::Handle::try_current() {
        Ok(h) => h.block_on(async { lane.get_thinking_level().await }).ok(),
        Err(_) => None,
    }
}

/// Build `/thinking` and `/settings` → Default thinking rows, annotating the
/// active level with `" (current)"` and returning its index for preselection.
pub(super) fn thinking_selector_items(
    levels: &[rpi_ai::types::ThinkingLevel],
    current: Option<rpi_ai::types::ThinkingLevel>,
) -> (Vec<SelectItem>, Option<usize>) {
    let mut items = Vec::with_capacity(levels.len());
    let mut selected_idx = None;
    for (idx, lvl) in levels.iter().enumerate() {
        let name = thinking_level_name(*lvl);
        let base_desc = thinking_level_description(*lvl);
        let desc = if current == Some(*lvl) {
            selected_idx = Some(idx);
            format!("{base_desc} (current)")
        } else {
            base_desc.to_string()
        };
        items.push(SelectItem::new(name, name).with_description(&desc));
    }
    (items, selected_idx)
}

/// The lowercase serialized name of a [`ThinkingLevel`] (matches its
/// `#[serde(rename_all = "lowercase")]` form): "off", "minimal", … "max".
pub(super) fn thinking_level_name(level: rpi_ai::types::ThinkingLevel) -> &'static str {
    use rpi_ai::types::ThinkingLevel::*;
    match level {
        Off => "off",
        Minimal => "minimal",
        Low => "low",
        Medium => "medium",
        High => "high",
        Xhigh => "xhigh",
        Max => "max",
    }
}

/// Parse a thinking-level name back to the enum (case-insensitive). Returns
/// `None` for an unknown name; used by the `/thinking` selector callback.
pub(super) fn thinking_level_from_name(name: &str) -> Option<rpi_ai::types::ThinkingLevel> {
    use rpi_ai::types::ThinkingLevel::*;
    match name.to_ascii_lowercase().as_str() {
        "off" => Some(Off),
        "minimal" => Some(Minimal),
        "low" => Some(Low),
        "medium" => Some(Medium),
        "high" => Some(High),
        "xhigh" => Some(Xhigh),
        "max" => Some(Max),
        _ => None,
    }
}

/// Build + open the `/thinking` selector. Items are the levels the current
/// model supports (`Model::supported_thinking_levels`), each with a
/// description; the current level (read beforehand via `lane.get_thinking_level`)
/// is preselected. Selecting applies it live via `lane.set_thinking_level`.
///
/// `on_select` fires on the blocking key thread, so it can't await
/// `lane.get_thinking_level()` to know the current level — the opener resolves
/// it first (best-effort) and preselects; the toggle on_select just applies
/// whatever was picked.
pub(super) fn open_thinking_selector(
    state: &Arc<TuiState>,
    editor_container: &Arc<Container>,
    editor: &Arc<Editor>,
    tui: &Arc<TuiAltScreen>,
    lane: &Arc<dyn AgentLane>,
    catalog: &[rpi_ai::Model],
    lane_model_id: &str,
) {
    // Find the current model in the catalog to read its supported levels. If
    // absent, fall back to all levels so the selector still opens.
    let model = find_model_selector_match(catalog, lane_model_id);
    let levels: Vec<rpi_ai::types::ThinkingLevel> = model
        .map(|m| m.supported_thinking_levels())
        .unwrap_or_else(|| {
            use rpi_ai::types::ThinkingLevel::*;
            vec![Off, Minimal, Low, Medium, High]
        });
    let current = current_thinking_level(lane);
    let (items, selected_idx) = thinking_selector_items(&levels, current);
    if items.is_empty() {
        add_note_message(
            &state.notice_container(),
            "This model has no supported thinking levels.",
        );
        tui.request_render(false);
        return;
    }
    let list = Arc::new(SelectList::new(items, 10));
    if let Some(idx) = selected_idx {
        list.set_selected_index(idx);
    }

    let state_sel = state.clone();
    let ec_sel = editor_container.clone();
    let editor_sel = editor.clone();
    let tui_sel = tui.clone();
    let chat_sel = state.notice_container();
    let lane_sel = lane.clone();
    list.on_select(Arc::new(move |item| {
        let Some(level) = thinking_level_from_name(&item.value) else {
            add_note_message(
                &chat_sel,
                &format!("Unknown thinking level: {}.", item.label),
            );
            close_selector(&state_sel, &ec_sel, &editor_sel, &tui_sel);
            return;
        };
        let lane = lane_sel.clone();
        let footer_sel = state_sel.footer.clone();
        state_sel.session_write_tasks.spawn(async move {
            let _ = lane.set_thinking_level(level).await;
        });
        // Reflect the chosen level in the footer's model suffix (pi parity:
        // `model • thinking off` / `model • medium`). The shown text for the
        // Off level is "off", matching the TS `thinkingLevel === "off"` branch.
        footer_sel.set_thinking_level(Some(thinking_level_name(level)));
        add_note_message(&chat_sel, &format!("Thinking set to {}.", item.label));
        close_selector(&state_sel, &ec_sel, &editor_sel, &tui_sel);
    }));
    let state_cancel = state.clone();
    let ec_cancel = editor_container.clone();
    let editor_cancel = editor.clone();
    let tui_cancel = tui.clone();
    list.on_cancel(Arc::new(move || {
        close_selector(&state_cancel, &ec_cancel, &editor_cancel, &tui_cancel);
    }));

    open_selector(
        state,
        editor_container,
        editor,
        tui,
        list,
        SelectorKind::Thinking,
    );
}

/// Row text: the curated one-line snippet when the CLI has one, else the first
/// sentence of the tool's own schema description (extension tools included),
/// else the placeholder the selector used before.
fn tool_row_description(name: &str, registered: &str) -> String {
    if let Some(snippet) = crate::session::builtin_tool_snippet(name) {
        return snippet.to_string();
    }
    let sentence = registered
        .split_once(". ")
        .map(|(first, _)| first)
        .unwrap_or(registered);
    let sentence = sentence.split_whitespace().collect::<Vec<_>>().join(" ");
    let sentence = sentence.trim_end_matches('.').trim();
    if sentence.is_empty() {
        "Toggle tool on/off".to_string()
    } else {
        sentence.to_string()
    }
}

/// One row per registered tool: `[x]`/`[ ]` mirrors the live active set and the
/// description says what the tool does, so a row is not a repeated
/// "Toggle tool on/off". `registered` is `(name, schema description)` in
/// registry order.
pub(super) fn tools_selector_items(
    registered: &[(String, String)],
    active: &[String],
) -> Vec<SelectItem> {
    registered
        .iter()
        .map(|(name, description)| {
            let on = active.iter().any(|active| active == name);
            let checkbox = if on { "[x]" } else { "[ ]" };
            SelectItem::new(name, &format!("{checkbox} {name}"))
                .with_description(&tool_row_description(name, description))
        })
        .collect()
}

/// Build + open the `/tools` selector. Lists every registered tool — the same
/// set the startup banner counts, `durable` and `powershell` included; each
/// visit reads the live active set via `lane.get_active_tools()` (best-effort,
/// resolved synchronously by the opener using `tokio::runtime::Handle` block_on
/// — the blocking key thread can't await) and selecting a row **toggles** it
/// on/off via `lane.set_active_tools` without closing the panel, like
/// `/scoped-models`. `[x]` marks a tool that is currently on.
pub(super) fn open_tools_selector(
    state: &Arc<TuiState>,
    editor_container: &Arc<Container>,
    editor: &Arc<Editor>,
    tui: &Arc<TuiAltScreen>,
    lane: &Arc<dyn AgentLane>,
    registered: &[(String, String)],
) {
    // Best-effort read of the current active set. The opener runs on the async
    // runtime (it's called from the main loop's channel dispatch or the submit
    // closure that lives on the blocking thread — but `handle.block_on` is safe
    // because `get_active_tools` is std-Mutex-backed and finishes quickly).
    let mut active = match tokio::runtime::Handle::try_current() {
        Ok(h) => h
            .block_on(async { lane.get_active_tools().await })
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    // The catalog of rows comes from the registry, not from the active set: a
    // tool that is currently off still needs a row. `get_active_tools` alone
    // used to be expanded with the five-name builtin constant, so the tools
    // contributed by the CLI itself (`durable`, `powershell`) had no row and
    // could not be toggled from the UI.
    let registry: Vec<(String, String)> = if registered.is_empty() {
        crate::session::BUILTIN_TOOL_NAMES
            .iter()
            .map(|name| ((*name).to_string(), String::new()))
            .collect()
    } else {
        registered.to_vec()
    };
    let names: Vec<String> = registry.iter().map(|(name, _)| name.clone()).collect();
    // An empty active set is the harness sentinel for "all registered tools".
    // Expand it before rendering and toggling so the first `/tools` visit does
    // not show every tool as off or reduce the active set to one item.
    if active.is_empty() {
        active = names.clone();
    }
    let list = Arc::new(SelectList::new(
        tools_selector_items(&registry, &active),
        10,
    ));
    // Weak: the list owns the callback, so a strong handle would be a cycle.
    let list_sel = Arc::downgrade(&list);

    // Toggling updates this set and redraws the rows in place.
    let current = Arc::new(std::sync::Mutex::new(active.clone()));
    let state_sel = state.clone();
    let tui_sel = tui.clone();
    let chat_sel = state.notice_container();
    let lane_sel = lane.clone();
    list.on_select(Arc::new(move |item| {
        let next = {
            let mut current = current.lock().unwrap_or_else(|error| error.into_inner());
            match current.iter().position(|name| name == &item.value) {
                Some(pos) => {
                    current.remove(pos);
                }
                None => current.push(item.value.clone()),
            }
            current.clone()
        };
        let on = next.iter().any(|name| name == &item.value);
        let lane = lane_sel.clone();
        let next_clone = next.clone();
        state_sel.session_write_tasks.spawn(async move {
            let _ = lane.set_active_tools(next_clone).await;
        });
        // Redraw the rows and keep the cursor on the row that changed.
        if let Some(list) = list_sel.upgrade() {
            list.set_items(tools_selector_items(&registry, &next));
            if let Some(index) = names.iter().position(|name| name == &item.value) {
                list.set_selected_index(index);
            }
        }
        let list_str = if next.is_empty() {
            "(none)".to_string()
        } else {
            next.join(", ")
        };
        add_note_message(
            &chat_sel,
            &format!(
                "{} {} — active tools: {}",
                item.value,
                if on { "enabled" } else { "disabled" },
                list_str
            ),
        );
        tui_sel.request_render(false);
    }));
    let state_cancel = state.clone();
    let ec_cancel = editor_container.clone();
    let editor_cancel = editor.clone();
    let tui_cancel = tui.clone();
    list.on_cancel(Arc::new(move || {
        close_selector(&state_cancel, &ec_cancel, &editor_cancel, &tui_cancel);
    }));

    open_selector(
        state,
        editor_container,
        editor,
        tui,
        list,
        SelectorKind::Tools,
    );
}

/// Build + open the `/images` selector (Yes/No). Stores the choice in
/// `state.show_images` and notes it. Image wiring is minimal this pass — the
/// flag is consulted where images would be shown and echoed back here.
pub(super) fn open_images_selector(
    state: &Arc<TuiState>,
    editor_container: &Arc<Container>,
    editor: &Arc<Editor>,
    tui: &Arc<TuiAltScreen>,
) {
    let current = *state.show_images.lock().unwrap();
    // Say up front that this terminal cannot paint the images, instead of
    // letting "Inline images enabled" imply they will appear.
    let can_display = rpi_tui::get_capabilities().protocol != rpi_tui::ImageProtocol::None;
    let items = vec![
        SelectItem::new("yes", "Yes").with_description(if !can_display {
            "Inline images (this terminal shows placeholders)"
        } else if current {
            "Inline images (current)"
        } else {
            "Inline images"
        }),
        SelectItem::new("no", "No").with_description(if current {
            "Placeholder only"
        } else {
            "Placeholder only (current)"
        }),
    ];
    let list = Arc::new(SelectList::new(items, 5));

    let state_sel = state.clone();
    let ec_sel = editor_container.clone();
    let editor_sel = editor.clone();
    let tui_sel = tui.clone();
    let chat_sel = state.notice_container();
    list.on_select(Arc::new(move |item| {
        let on = item.value == "yes";
        state_sel.set_show_images(on);
        add_note_message(
            &chat_sel,
            &images_setting_note(on, rpi_tui::get_capabilities().protocol),
        );
        close_selector(&state_sel, &ec_sel, &editor_sel, &tui_sel);
    }));
    let state_cancel = state.clone();
    let ec_cancel = editor_container.clone();
    let editor_cancel = editor.clone();
    let tui_cancel = tui.clone();
    list.on_cancel(Arc::new(move || {
        close_selector(&state_cancel, &ec_cancel, &editor_cancel, &tui_cancel);
    }));

    open_selector(
        state,
        editor_container,
        editor,
        tui,
        list,
        SelectorKind::Images,
    );
}

#[cfg(test)]
mod tree_preview_tests {
    use super::*;
    use rpi_harness::session::types::{EntryBase, MessageEntry};

    fn message_entry(seq: u64, id: &str, message: AgentMessage) -> Entry {
        Entry::Message(MessageEntry {
            base: EntryBase {
                entry_type: "message".to_string(),
                id: id.to_string(),
                seq,
                parent_id: None,
                timestamp: 0,
            },
            message,
            terminate: None,
        })
    }

    fn user_entry(seq: u64, id: &str, content: rpi_ai::types::UserContent) -> Entry {
        message_entry(
            seq,
            id,
            AgentMessage::User(rpi_ai::types::UserMessage::new(content, 0)),
        )
    }

    fn text_blocks(texts: &[&str]) -> Vec<Content> {
        texts
            .iter()
            .map(|text| {
                Content::Text(rpi_ai::types::TextContent {
                    kind: rpi_ai::types::TextContentType,
                    text: (*text).to_string(),
                    text_signature: None,
                })
            })
            .collect()
    }

    fn image_block() -> Content {
        Content::Image(rpi_ai::types::ImageContent {
            kind: rpi_ai::types::ImageContentType,
            data: std::sync::Arc::from("aGk="),
            mime_type: "image/png".to_string(),
        })
    }

    #[test]
    fn user_message_preview_joins_and_collapses_whitespace() {
        let entry = user_entry(
            1,
            "e1",
            rpi_ai::types::UserContent::Blocks(text_blocks(&[
                "帮我看看\n这个 panic",
                "  第二段  \t文本",
            ])),
        );
        let preview = user_message_preview(&entry).expect("text blocks yield a preview");
        assert_eq!(preview, "帮我看看 这个 panic 第二段 文本");

        let item = tree_entry_item(&entry, false);
        assert_eq!(item.label, "message #1");
        assert_eq!(
            item.description.as_deref(),
            Some("e1 — 帮我看看 这个 panic 第二段 文本")
        );
        let search = item.search_text.expect("search text is always set");
        assert!(search.starts_with("message 1 e1 "));
        assert!(
            search.contains("帮我看看 这个 panic"),
            "search text must include the preview: {search}"
        );
    }

    #[test]
    fn user_message_preview_truncates_on_char_boundaries() {
        let long = "好".repeat(TREE_PREVIEW_MAX_CHARS + 20);
        let entry = user_entry(2, "e2", rpi_ai::types::UserContent::Text(long));
        let preview = user_message_preview(&entry).expect("long text yields a preview");
        let chars: Vec<char> = preview.chars().collect();
        assert_eq!(chars.len(), TREE_PREVIEW_MAX_CHARS + 1);
        assert_eq!(chars.last().copied(), Some('…'));
        // All 60 kept characters are intact CJK chars, no split multi-byte panics.
        assert!(chars[..TREE_PREVIEW_MAX_CHARS].iter().all(|&c| c == '好'));
    }

    #[test]
    fn user_message_preview_stops_at_the_budget_instead_of_collapsing_everything() {
        // Many words whose collapsed form far exceeds the budget: the preview
        // must be exactly the first `TREE_PREVIEW_MAX_CHARS` collapsed chars
        // plus the ellipsis, without materializing the whole collapsed string.
        let long = "word ".repeat(10_000);
        let entry = user_entry(20, "e20", rpi_ai::types::UserContent::Text(long));
        let preview = user_message_preview(&entry).expect("long text yields a preview");
        let chars: Vec<char> = preview.chars().collect();
        assert_eq!(chars.len(), TREE_PREVIEW_MAX_CHARS + 1);
        assert_eq!(chars.last().copied(), Some('…'));
        let collapsed_prefix: String = "word "
            .repeat(20)
            .chars()
            .take(TREE_PREVIEW_MAX_CHARS)
            .collect();
        assert_eq!(
            chars[..TREE_PREVIEW_MAX_CHARS].iter().collect::<String>(),
            collapsed_prefix,
            "the bounded builder must match the collapsed prefix"
        );

        // Exactly at the budget: no ellipsis. One past it: ellipsis.
        let exact = "好".repeat(TREE_PREVIEW_MAX_CHARS);
        let exact_entry = user_entry(21, "e21", rpi_ai::types::UserContent::Text(exact.clone()));
        assert_eq!(
            user_message_preview(&exact_entry).as_deref(),
            Some(exact.as_str())
        );

        let over = "好".repeat(TREE_PREVIEW_MAX_CHARS + 1);
        let over_entry = user_entry(22, "e22", rpi_ai::types::UserContent::Text(over));
        let over_preview = user_message_preview(&over_entry).expect("preview");
        assert_eq!(over_preview.chars().count(), TREE_PREVIEW_MAX_CHARS + 1);
        assert!(over_preview.ends_with('…'));
    }

    #[test]
    fn image_only_user_message_gets_placeholder() {
        let entry = user_entry(
            3,
            "e3",
            rpi_ai::types::UserContent::Blocks(vec![image_block()]),
        );
        let item = tree_entry_item(&entry, false);
        assert_eq!(user_message_preview(&entry).as_deref(), Some("[image]"));
        assert_eq!(item.description.as_deref(), Some("e3 — [image]"));
    }

    #[test]
    fn mixed_text_and_image_blocks_preview_text_only() {
        let entry = user_entry(
            4,
            "e4",
            rpi_ai::types::UserContent::Blocks(vec![
                image_block(),
                text_blocks(&["截图里的报错"])[0].clone(),
            ]),
        );
        assert_eq!(
            user_message_preview(&entry).as_deref(),
            Some("截图里的报错"),
            "image blocks next to text must not blank the preview"
        );
    }

    #[test]
    fn whitespace_only_user_message_has_no_preview() {
        let entry = user_entry(
            5,
            "e5",
            rpi_ai::types::UserContent::Text("  \n\t ".to_string()),
        );
        assert_eq!(user_message_preview(&entry), None);
        let item = tree_entry_item(&entry, false);
        assert_eq!(item.description.as_deref(), Some("e5"));
    }

    #[test]
    fn non_user_entries_keep_plain_rows() {
        let assistant = {
            let mut a = rpi_ai::types::AssistantMessage::empty(
                rpi_ai::Api::AnthropicMessages,
                "anthropic",
                "m",
                0,
            );
            a.content = text_blocks(&["very long assistant reply that must not appear"]);
            a
        };
        let tool_result = rpi_agent::message::AgentMessage::ToolResult(Box::new(
            rpi_ai::types::ToolResultMessage {
                role: rpi_ai::types::ToolResultRole,
                tool_call_id: "tc1".to_string(),
                tool_name: "bash".to_string(),
                content: text_blocks(&["tool output noise"]),
                details: None,
                usage: None,
                added_tool_names: Vec::new(),
                is_error: false,
                timestamp: 0,
            },
        ));
        let entries = vec![
            message_entry(
                6,
                "e6",
                rpi_agent::message::AgentMessage::Assistant(Box::new(assistant)),
            ),
            message_entry(7, "e7", tool_result),
            Entry::ModelChange(rpi_harness::session::types::ModelChangeEntry {
                base: EntryBase {
                    entry_type: "model_change".to_string(),
                    id: "e8".to_string(),
                    seq: 8,
                    parent_id: None,
                    timestamp: 0,
                },
                provider: "anthropic".to_string(),
                model_id: "m".to_string(),
            }),
        ];
        for entry in &entries {
            assert_eq!(user_message_preview(entry), None, "{entry:?}");
            let item = tree_entry_item(entry, false);
            assert!(
                !item.description.as_deref().unwrap().contains("—"),
                "{item:?}"
            );
            let search = item.search_text.unwrap();
            assert!(!search.contains("noise"));
            assert!(!search.contains("reply"));
        }
    }

    #[test]
    fn current_entry_keeps_marker_and_short_id() {
        let entry = user_entry(
            9,
            "abcdefghijklmn",
            rpi_ai::types::UserContent::Text("hi".into()),
        );
        let current = tree_entry_item(&entry, true);
        assert_eq!(current.label, "message #9 (current)");
        assert!(current
            .description
            .as_deref()
            .unwrap()
            .starts_with("abcdefghijkl — hi"));

        let not_current = tree_entry_item(&entry, false);
        assert_eq!(not_current.label, "message #9");
    }

    #[test]
    fn tree_current_index_finds_leaf_position() {
        let entries: Vec<Entry> = ["e1", "e2", "e3"]
            .iter()
            .enumerate()
            .map(|(i, id)| {
                user_entry(
                    i as u64 + 1,
                    id,
                    rpi_ai::types::UserContent::Text(format!("msg {id}")),
                )
            })
            .collect();
        assert_eq!(tree_current_index(&entries, Some("e2")), Some(1));
        assert_eq!(tree_current_index(&entries, Some("e3")), Some(2));
    }

    #[test]
    fn tree_current_index_without_current_or_missing_id_is_none() {
        let entries: Vec<Entry> = ["e1", "e2"]
            .iter()
            .enumerate()
            .map(|(i, id)| {
                user_entry(
                    i as u64 + 1,
                    id,
                    rpi_ai::types::UserContent::Text(format!("msg {id}")),
                )
            })
            .collect();
        assert_eq!(tree_current_index(&entries, None), None);
        assert_eq!(tree_current_index(&entries, Some("gone")), None);
        assert_eq!(tree_current_index(&[], Some("e1")), None);
    }
}

#[cfg(test)]
mod selector_regression_tests {
    use super::*;
    use rpi_ai::types::ThinkingLevel;
    use rpi_tui::{strip_ansi, visible_width, Component};

    #[test]
    fn thinking_level_description_low_matches_2k_budget() {
        assert!(
            thinking_level_description(ThinkingLevel::Minimal).contains("~1k tokens"),
            "minimal should remain ~1k tokens"
        );
        assert!(
            thinking_level_description(ThinkingLevel::Low).contains("~2k tokens"),
            "low must describe ~2k tokens (2048 budget), got: {}",
            thinking_level_description(ThinkingLevel::Low)
        );
    }

    #[test]
    fn thinking_selector_items_mark_and_preselect_current_level() {
        let levels = [
            ThinkingLevel::Off,
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
        ];
        let (items, selected_idx) = thinking_selector_items(&levels, Some(ThinkingLevel::Medium));
        assert_eq!(selected_idx, Some(3));
        assert!(
            items[3]
                .description
                .as_deref()
                .unwrap_or_default()
                .ends_with(" (current)"),
            "active level must carry (current): {:?}",
            items[3]
        );
        for (idx, item) in items.iter().enumerate() {
            if idx != 3 {
                assert!(
                    !item
                        .description
                        .as_deref()
                        .unwrap_or_default()
                        .contains("(current)"),
                    "non-active level must not carry (current): {item:?}"
                );
            }
        }
        let list = SelectList::new(items, 10);
        list.set_selected_index(selected_idx.unwrap());
        assert_eq!(
            list.get_selected_item().map(|item| item.value),
            Some("medium".to_string())
        );
    }

    #[test]
    fn theme_selector_items_default_to_dark_and_mark_active_theme() {
        let (default_items, default_idx) = theme_selector_items::<&str>([], None);
        assert_eq!(default_idx, Some(0));
        assert_eq!(default_items[0].value, "dark");
        assert!(default_items[0]
            .description
            .as_deref()
            .unwrap_or_default()
            .ends_with(" (current)"));

        let (light_items, light_idx) = theme_selector_items(["nord", "solarized"], Some("light"));
        assert_eq!(light_idx, Some(1));
        assert!(light_items[1]
            .description
            .as_deref()
            .unwrap_or_default()
            .ends_with(" (current)"));
        assert!(!light_items[0]
            .description
            .as_deref()
            .unwrap_or_default()
            .contains("(current)"));
        let list = SelectList::new(light_items, 10);
        list.set_selected_index(light_idx.unwrap());
        assert_eq!(
            list.get_selected_item().map(|item| item.value),
            Some("light".to_string())
        );

        let (custom_items, custom_idx) =
            theme_selector_items(["nord", "solarized"], Some("solarized"));
        assert_eq!(custom_idx, Some(4));
        assert_eq!(custom_items[4].value, "solarized");
        assert!(custom_items[4]
            .description
            .as_deref()
            .unwrap_or_default()
            .ends_with(" (current)"));
    }

    #[test]
    fn provider_action_items_align_prefixes_and_avoid_truncation() {
        let actions = provider_action_items();
        let add_prefix = actions[0].label.chars().next().unwrap().to_string();
        let remove_prefix = actions[1].label.chars().next().unwrap().to_string();
        assert_eq!(
            visible_width(&add_prefix),
            visible_width(&remove_prefix),
            "prefix signs must have identical display width"
        );
        assert_eq!(visible_width(&add_prefix), 1);

        let mut list = SelectList::new(actions.to_vec(), 10);
        list.set_layout(provider_selector_layout());
        for width in [80, 120] {
            let lines: Vec<String> = list
                .render(width)
                .into_iter()
                .map(|l| strip_ansi(&l))
                .collect();
            let add_line = lines
                .iter()
                .find(|l| l.contains("+ Add new provider"))
                .expect("add row must not be truncated");
            let remove_line = lines
                .iter()
                .find(|l| l.contains("- Remove provider"))
                .expect("remove row must not be truncated");
            let add_word_col = visible_width(&add_line[..add_line.find("Add").unwrap()]);
            let remove_word_col =
                visible_width(&remove_line[..remove_line.find("Remove").unwrap()]);
            assert_eq!(
                add_word_col, remove_word_col,
                "Add and Remove must align vertically at width {width}: {lines:#?}"
            );
        }
    }

    #[test]
    fn session_selector_layout_keeps_metadata_visible_at_80_columns() {
        let layout = session_selector_layout();
        assert_eq!(layout.min_primary_column_width, Some(28));
        assert_eq!(layout.max_primary_column_width, Some(72));

        let mut list = SelectList::new(
            vec![SelectItem::new("s1", "Rich markdown layout audit")
                .with_description("5KB · demo-ric")],
            10,
        );
        list.set_layout(layout);
        let rendered: Vec<String> = list
            .render(80)
            .into_iter()
            .map(|l| strip_ansi(&l))
            .collect();
        assert!(
            rendered.iter().any(|l| l.contains("5KB · demo-ric")),
            "80-column /session row must preserve short id metadata: {rendered:#?}"
        );
    }
}
