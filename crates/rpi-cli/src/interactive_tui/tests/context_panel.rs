use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rpi_harness::types::{AgentHarnessResources, PromptTemplate, Skill};

fn selector(state: &Arc<TuiState>) -> Arc<SearchableSelectList> {
    let active = state.active_selector.lock().unwrap().clone().unwrap();
    assert!(active.1 == SelectorKind::Context);
    match active.0 {
        SelectorView::Searchable(view) => view,
        _ => panic!("context must be searchable"),
    }
}

fn terminal() -> Arc<TuiAltScreen> {
    // Do not start a real terminal: only exercise component and key routing.
    Arc::new(TuiAltScreen::new(
        Box::new(ProcessTerminal::new()),
        true,
        None,
    ))
}

#[test]
fn context_is_in_production_autocomplete_and_help() {
    let registry = build_builtin_registry();
    let entries = registry.visible_entries();
    assert!(entries.iter().any(|entry| entry.name == "/context"));
    assert!(!registry.find("/context").unwrap().description().is_empty());
    let state = test_tui_state();
    state
        .autocomplete
        .set_provider(Arc::new(SlashCommandAutocompleteProvider::new(entries)));
    state.editor.set_text("/cont");
    state.editor.set_cursor(0, 5);
    refresh_autocomplete(&state, &state.editor);
    let output = strip_ansi(&state.autocomplete_container.render(120).join("\n"));
    assert!(output.contains("/context"), "{output}");
    let chat = Arc::new(Container::new());
    add_help_message(&chat, &registry);
    assert!(strip_ansi(&chat.render(120).join("\n")).contains("/context"));
}

#[test]
fn context_cancel_and_confirm_restore_editor_without_changing_chat_or_resources() {
    let state = test_tui_state();
    let tui = terminal();
    let container = Arc::new(Container::new());
    let editor = state.editor.clone();
    editor.set_text("draft that must survive");
    editor.set_focused(true);
    container.add_child(editor.clone());
    add_note_message(&state.chat_container, "existing conversation");
    let chat_before = state.chat_container.render(120);
    let resources = AgentHarnessResources {
        context_files: vec!["/project/AGENTS.md".into()],
        ..Default::default()
    };
    let snapshot = resources.clone();
    for key in [KeyCode::Esc, KeyCode::Enter] {
        open_context_selector(&state, &container, &editor, &tui, &resources);
        let view = selector(&state);
        assert!(!editor.is_focused());
        let output = strip_ansi(&container.render(120).join("\n"));
        assert!(output.contains("/project/AGENTS.md"));
        assert!(output.contains("Esc/Enter close"));
        view.handle_key(KeyEvent::new(key, KeyModifiers::NONE));
        assert!(!state.selector_open());
        assert!(editor.is_focused());
        assert_eq!(container.child_count(), 1);
        assert!(strip_ansi(&container.render(120).join("\n")).contains("draft that must survive"));
        assert!(!strip_ansi(&container.render(120).join("\n")).contains("/project/AGENTS.md"));
        assert_eq!(editor.get_text(), "draft that must survive");
        assert_eq!(state.chat_container.render(120), chat_before);
        assert_eq!(resources, snapshot);
    }
}

#[test]
fn context_scrolls_filters_and_can_cancel_with_no_matches() {
    let state = test_tui_state();
    let tui = terminal();
    let container = Arc::new(Container::new());
    let resources = AgentHarnessResources {
        context_files: (0..30)
            .map(|n| format!("/project/context-{n:02}.md"))
            .collect(),
        ..Default::default()
    };
    open_context_selector(&state, &container, &state.editor, &tui, &resources);
    let view = selector(&state);
    for _ in 0..31 {
        view.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    assert!(strip_ansi(&container.render(120).join("\n")).contains("context-29.md"));
    view.set_search_text("context-29");
    let output = strip_ansi(&container.render(120).join("\n"));
    assert!(output.contains("context-29.md"));
    assert!(!output.contains("context-00.md"));
    view.set_search_text("definitely-not-a-resource");
    view.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!state.selector_open());
    assert_eq!(state.chat_container.child_count(), 0);
}

#[test]
fn context_reopens_with_refreshed_or_empty_resources_without_stale_paths() {
    let state = test_tui_state();
    let tui = terminal();
    let container = Arc::new(Container::new());
    for paths in [
        vec!["/old/SYSTEM.md".into()],
        vec!["/new/CLAUDE.md".into()],
        vec![],
    ] {
        let resources = AgentHarnessResources {
            context_files: paths.clone(),
            ..Default::default()
        };
        open_context_selector(&state, &container, &state.editor, &tui, &resources);
        let output = strip_ansi(&container.render(120).join("\n"));
        if let Some(path) = paths.first() {
            assert!(output.contains(path));
        } else {
            assert!(output.contains("no context files loaded"));
        }
        if !paths.iter().any(|p| p.contains("/old/")) {
            assert!(!output.contains("/old/SYSTEM.md"));
        }
        selector(&state).handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!state.selector_open());
        assert_eq!(state.chat_container.child_count(), 0);
    }
}

#[tokio::test]
async fn context_command_does_not_append_chat_queue_usage_or_clear_session() {
    struct RestoreConfig(Option<std::ffi::OsString>);
    impl Drop for RestoreConfig {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
                None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
            }
        }
    }
    let _guard = crate::config::test_support::env_lock().lock().unwrap();
    let _restore = RestoreConfig(std::env::var_os(crate::config::CONFIG_DIR_ENV));
    let tmp = tempfile::tempdir().unwrap();
    std::env::set_var(crate::config::CONFIG_DIR_ENV, tmp.path());
    let resolved = crate::provider::resolve(
        &crate::config::AgentHome::process(),
        Some("anthropic"),
        Some(crate::provider::DEFAULT_MODEL_ID),
        None,
        Some("test-key"),
        None,
    )
    .unwrap();
    let args = crate::args::Args {
        trust_override: Some(false),
        no_session: true,
        no_extensions: true,
        no_skills: true,
        no_prompt_templates: true,
        no_context_files: true,
        system_prompt: Some("stable model context".into()),
        ..Default::default()
    };
    let (harness, _events, reload_context) = crate::session::build(
        &crate::config::AgentHome::process(),
        &resolved,
        &args,
        tmp.path(),
        false,
    )
    .await
    .unwrap();
    harness
        .session()
        .append_message(user_message_with_images("keep this message", vec![]))
        .await
        .unwrap();
    let session = Arc::new(crate::agent_session::AgentSession::new(
        harness,
        vec![],
        vec![],
        tmp.path(),
    ));
    let entries_before = serde_json::to_value(session.entries().await.unwrap()).unwrap();
    let prompt_before = session.harness().get_system_prompt().await.unwrap();
    let resources_before = session.harness().get_resources().await.unwrap();
    let state = test_tui_state();
    let editor_container = Arc::new(Container::new());
    editor_container.add_child(state.editor.clone());
    add_note_message(&state.chat_container, "keep this transcript");
    let chat_before = state.chat_container.render(120);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let ctx = CommandContext {
        tui: terminal(),
        terminal: InteractiveTerminal::Process,
        tx,
        editor: state.editor.clone(),
        editor_container,
        lane: session.harness().lane("main"),
        model_catalog: Arc::new(std::sync::RwLock::new(vec![])),
        cwd: tmp.path().to_path_buf(),
        resources: Arc::new(Mutex::new(resources_before.clone())),
        startup_context: None,
        reload_context: Arc::new(reload_context),
        session: session.clone(),
        event_barrier: None,
        state: state.clone(),
    };
    let registry = build_builtin_registry();
    registry.find("/context").unwrap().execute(&ctx, "");
    assert!(state.selector_open());
    assert!(
        matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
        "opening /context must not queue a late transcript note"
    );
    selector(&state).handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!state.selector_open());
    assert_eq!(state.chat_container.render(120), chat_before);
    assert_eq!(
        serde_json::to_value(session.entries().await.unwrap()).unwrap(),
        entries_before
    );
    assert_eq!(
        session.harness().get_system_prompt().await.unwrap(),
        prompt_before
    );
    assert_eq!(
        session.harness().get_resources().await.unwrap(),
        resources_before
    );
    assert_eq!(*ctx.resources.lock().unwrap(), resources_before);
    // The dedicated /usage command still owns the async statistics path.
    registry.find("/usage").unwrap().execute(&ctx, "");
    assert!(matches!(rx.try_recv(), Ok(TuiMessage::ShowUsage)));
}

#[test]
fn context_retains_skills_templates_and_empty_resource_guidance() {
    let resources = AgentHarnessResources {
        skills: Some(vec![Skill {
            name: "release".into(),
            description: "Publish the workspace".into(),
            content: "private skill body".into(),
            file_path: "/skills/release/SKILL.md".into(),
            disable_model_invocation: Some(true),
        }]),
        prompt_templates: Some(vec![PromptTemplate {
            name: "review".into(),
            description: Some("Review changes".into()),
            content: "private template body".into(),
        }]),
        ..Default::default()
    };
    let output = context_panel_lines(&resources).join("\n");
    assert!(output.contains("release [hidden] — Publish the workspace"));
    assert!(output.contains("/review — Review changes"));
    assert!(!output.contains("private"));
    let output = context_panel_lines(&AgentHarnessResources::default()).join("\n");
    assert!(output.contains("no context files loaded"));
    assert!(output.contains("none discovered"));
    assert!(output.contains(".rpi/prompts/"));
}

#[test]
fn help_and_hotkeys_align_em_dash_column_after_stripping_ansi() {
    let assert_aligned = |chat: &Arc<Container>, min_rows: usize, label: &str| {
        let rows: Vec<String> = chat
            .render(120)
            .into_iter()
            .map(|line| strip_ansi(&line))
            .filter(|plain| plain.contains(" — "))
            .collect();
        assert!(
            rows.len() >= min_rows,
            "{label}: expected at least {min_rows} table rows, got {}",
            rows.len()
        );
        let columns: Vec<usize> = rows
            .iter()
            .map(|plain| {
                let (before, _) = plain.split_once('—').expect("row contains em dash");
                rpi_tui::visible_width(before)
            })
            .collect();
        let expected = columns[0];
        for (row, col) in rows.iter().zip(columns.iter()) {
            assert_eq!(
                *col, expected,
                "{label}: em-dash misaligned (got col {col}, expected {expected}) in row: {row:?}"
            );
        }
    };

    let help_chat = Arc::new(Container::new());
    let registry = build_builtin_registry();
    add_help_message(&help_chat, &registry);
    assert_aligned(&help_chat, registry.commands.len() + 1, "/help");

    let hotkeys_chat = Arc::new(Container::new());
    add_hotkeys_message(&hotkeys_chat);
    assert_aligned(&hotkeys_chat, 17, "/hotkeys");
}

#[test]
fn help_includes_all_registered_builtins_resume_alias_skill_hint_and_extensions() {
    let mut registry = build_builtin_registry();
    registry.register(Arc::new(ExtensionCommand {
        name: "/deploy".to_string(),
        description: "Deploy via extension".to_string(),
        session: Arc::new(Mutex::new(rpi_extensions::ExtensionSession::none())),
    }));

    let chat = Arc::new(Container::new());
    add_help_message(&chat, &registry);
    let output = strip_ansi(&chat.render(120).join("\n"));

    for expected in [
        "/usage",
        "/name",
        "/settings",
        "/scoped-models",
        "/export",
        "/import",
        "/share",
        "/fork",
        "/clone",
        "/tree",
        "/trust",
        "/login",
        "/logout",
        "/reload",
        "/session, /resume",
        "/skill:<name>",
        "/deploy",
        "Deploy via extension",
    ] {
        assert!(
            output.contains(expected),
            "/help output missing {expected:?}:\n{output}"
        );
    }

    for cmd in &registry.commands {
        assert!(
            output.contains(cmd.name()),
            "/help output missing registered command {}:\n{output}",
            cmd.name()
        );
    }
}

#[test]
fn help_long_extension_name_does_not_expand_the_builtin_command_column() {
    let mut registry = build_builtin_registry();
    registry.register(Arc::new(ExtensionCommand {
        name: format!("/{}", "long-extension-name-".repeat(5)),
        description: "Deploy via extension".to_string(),
        session: Arc::new(Mutex::new(rpi_extensions::ExtensionSession::none())),
    }));
    let chat = Arc::new(Container::new());
    add_help_message(&chat, &registry);
    let rows = chat.render(60);
    assert!(rows.iter().all(|row| rpi_tui::visible_width(row) <= 60));
    let output = strip_ansi(&rows.join("\n"));
    assert!(
        output
            .lines()
            .any(|line| line.contains("/help") && line.contains("Show available commands")),
        "{output}"
    );
    assert!(output.contains("Deploy via extension"), "{output}");
}

#[tokio::test]
async fn usage_matches_footer_branch_overview_without_lane_usage_records_or_raw_markdown() {
    let harness = AgentHarness::create(Default::default()).await.unwrap();
    let session_handle = harness.session();

    let make_assistant = |input: i64, output: i64, cache_read: i64, cache_write: i64, cost: f64| {
        let mut msg = rpi_ai::types::AssistantMessage::empty(
            rpi_ai::Api::AnthropicMessages,
            "anthropic",
            "claude-sonnet-4-5",
            0,
        );
        msg.stop_reason = rpi_ai::StopReason::Stop;
        msg.usage = rpi_ai::types::Usage {
            input,
            output,
            cache_read,
            cache_write,
            total_tokens: input + output + cache_read + cache_write,
            cost: rpi_ai::types::UsageCost {
                total: cost,
                ..Default::default()
            },
            ..rpi_ai::types::Usage::zero()
        };
        AgentMessage::Assistant(std::sync::Arc::new(msg))
    };

    // Main branch: two turns with message-level usage only (no LaneRecord::Usage).
    session_handle
        .append_message(user_message_with_images("turn 1", vec![]))
        .await
        .unwrap();
    let a1 = session_handle
        .append_message(make_assistant(10_000, 1_500, 5_000, 400, 0.05))
        .await
        .unwrap();
    session_handle
        .append_message(user_message_with_images("turn 2", vec![]))
        .await
        .unwrap();
    let a2 = session_handle
        .append_message(make_assistant(19_000, 2_700, 15_000, 200, 0.11))
        .await
        .unwrap();

    // Alternate branch rooted at a1 whose large usage must NOT pollute main.
    session_handle.move_lane("main", Some(&a1)).await.unwrap();
    session_handle
        .append_message(user_message_with_images("alt branch", vec![]))
        .await
        .unwrap();
    session_handle
        .append_message(make_assistant(99_999, 9_999, 0, 0, 9.99))
        .await
        .unwrap();
    session_handle.move_lane("main", Some(&a2)).await.unwrap();

    let agent_session = crate::agent_session::AgentSession::new(
        harness.clone(),
        vec![],
        vec![],
        std::path::PathBuf::from("."),
    );
    let lane = harness.lane("main");
    let raw_stats = agent_session.usage_stats().await.unwrap();
    assert_eq!(
        raw_stats.total_tokens, 0,
        "precondition: restored message-only session has no LaneRecord::Usage"
    );

    let overview = lane.session_view().branch_overview().await.unwrap();
    let snapshot = agent_session.snapshot().await.unwrap();

    let footer = FooterComponent::new();
    history::apply_overview(&footer, &overview);
    let footer_plain = strip_ansi(&footer.render(120).join(" "));
    assert!(footer_plain.contains("↑29k"), "{footer_plain}");
    assert!(footer_plain.contains("↓4.2k"), "{footer_plain}");
    assert!(footer_plain.contains("R20k"), "{footer_plain}");
    assert!(footer_plain.contains("W600"), "{footer_plain}");
    assert!(footer_plain.contains("$0.160"), "{footer_plain}");

    let resolved = resolve_usage_display_stats(Some(&raw_stats), Some(&overview)).unwrap();
    assert_eq!(raw_stats.message_count, 6);
    assert_eq!(resolved.message_count, 4);
    assert_eq!(resolved.input_tokens, overview.input);
    assert_eq!(resolved.output_tokens, overview.output);
    assert_eq!(resolved.cached_tokens, overview.cache_read);
    assert_eq!(
        resolved.uncached_tokens,
        overview.input + overview.cache_write
    );
    assert_eq!(resolved.total_tokens, 53_800);
    assert!((resolved.cost_total - overview.cost_total).abs() < 1e-9);

    let markdown = format_usage_markdown(&resolved, Some(&snapshot));
    let chat = Arc::new(Container::new());
    add_usage_message(&chat, &markdown);
    let rendered = strip_ansi(&chat.render(120).join("\n"));

    assert!(!rendered.contains("## "), "raw heading leaked:\n{rendered}");
    assert!(!rendered.contains('`'), "raw backticks leaked:\n{rendered}");
    assert!(rendered.contains("total tokens: 53800"), "{rendered}");
    assert!(rendered.contains("cached tokens: 20000"), "{rendered}");
    assert!(rendered.contains("uncached tokens: 29600"), "{rendered}");
    assert!(rendered.contains("cost: $0.1600"), "{rendered}");
    assert!(
        rendered.contains("input / output: 29000 / 4200"),
        "{rendered}"
    );
    assert!(rendered.contains("40.3%"), "{rendered}");
    assert!(rendered.contains("43.9%"), "{rendered}");
    assert!(rendered.contains("main"), "{rendered}");
    assert!(rendered.contains(&a2), "{rendered}");
}

#[test]
fn multiline_note_aligns_continuation_lines_and_preserves_muted_style() {
    let chat = Arc::new(Container::new());
    add_note_message(&chat, "First line\nSecond line\n\nFourth line");
    let rows = chat.render(120);
    let muted_prefix = current_theme().colors.muted.fg("X");
    let muted_sgr = muted_prefix
        .split('X')
        .next()
        .expect("muted color has ANSI prefix");

    let first_plain = strip_ansi(&rows[0]);
    let second_plain = strip_ansi(&rows[1]);
    let blank_plain = strip_ansi(&rows[2]);
    let fourth_plain = strip_ansi(&rows[3]);

    assert_eq!(first_plain, "   ℹ First line");
    assert_eq!(second_plain, "     Second line");
    assert!(blank_plain.trim().is_empty(), "{blank_plain:?}");
    assert_eq!(fourth_plain, "     Fourth line");

    let first_col = rpi_tui::visible_width(first_plain.split("First").next().unwrap());
    let second_col = rpi_tui::visible_width(second_plain.split("Second").next().unwrap());
    let fourth_col = rpi_tui::visible_width(fourth_plain.split("Fourth").next().unwrap());
    assert_eq!(first_col, second_col);
    assert_eq!(first_col, fourth_col);

    if !muted_sgr.is_empty() {
        assert!(
            rows[0].contains(muted_sgr),
            "row 0 missing muted SGR: {:?}",
            rows[0]
        );
        assert!(
            rows[1].contains(muted_sgr),
            "row 1 missing muted SGR: {:?}",
            rows[1]
        );
        assert!(
            rows[3].contains(muted_sgr),
            "row 3 missing muted SGR: {:?}",
            rows[3]
        );
    }
}
