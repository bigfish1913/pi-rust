use super::*;
use rpi_harness::types::{AgentHarnessResources, PromptTemplate, Skill};

fn resources(name: &str) -> AgentHarnessResources {
    AgentHarnessResources {
        skills: Some(vec![Skill {
            name: name.into(),
            description: "Explicit skill invocation".into(),
            content: "body".into(),
            file_path: format!("/skills/{name}/SKILL.md"),
            disable_model_invocation: Some(true),
        }]),
        prompt_templates: Some(vec![PromptTemplate {
            name: "summarize".into(),
            description: Some("Summarize the diff".into()),
            content: "template".into(),
        }]),
        ..Default::default()
    }
}

fn suggestions(manager: &AutocompleteManager, input: &str) -> Vec<String> {
    manager
        .get_suggestions(input, input.len())
        .map(|s| s.items.into_iter().map(|i| i.text).collect())
        .unwrap_or_default()
}

#[test]
fn hidden_skills_use_pi_syntax_and_enter_accepts_production_completion() {
    let state = test_tui_state();
    configure_resource_autocomplete(
        &state.autocomplete,
        build_builtin_registry().visible_entries(),
        &resources("manual"),
        std::path::Path::new("."),
        true,
    );
    assert!(suggestions(&state.autocomplete, "/skill:man").contains(&"/skill:manual".into()));
    assert!(suggestions(&state.autocomplete, "/summ").contains(&"/summarize".into()));
    assert!(suggestions(&state.autocomplete, "/usag").contains(&"/usage".into()));
    state.editor.set_text("/skill:man");
    state.editor.set_cursor(0, 10);
    let completion = resolve_enter_completion(&state, &state.editor).unwrap();
    assert_eq!(completion.action, EnterCompletionAction::ApplyAndSubmit);
    assert!(completion.apply(&state, &state.editor));
    assert_eq!(state.editor.get_text(), "/skill:manual");
    // Skill commands deliberately use ordinary prompt/queue/image handling,
    // not the legacy /skills command's local run path.
    assert!(build_builtin_registry().find("/skill:manual").is_none());
}

#[test]
fn skill_command_setting_defaults_true_and_project_false_overrides_global_true() {
    let defaults = crate::settings::Settings::default();
    assert!(skill_commands_enabled(&defaults, &[]));
    let enabled = crate::settings::Settings {
        enable_skill_commands: Some(true),
        ..Default::default()
    };
    let disabled = crate::settings::Settings {
        enable_skill_commands: Some(false),
        ..Default::default()
    };
    assert!(!skill_commands_enabled(&enabled, &[disabled.clone()]));
    assert!(skill_commands_enabled(&disabled, &[enabled]));
    let manager = AutocompleteManager::new();
    configure_resource_autocomplete(
        &manager,
        build_builtin_registry().visible_entries(),
        &resources("manual"),
        std::path::Path::new("."),
        false,
    );
    assert!(!suggestions(&manager, "/skill:man").contains(&"/skill:manual".into()));
    assert!(suggestions(&manager, "/usag").contains(&"/usage".into()));
}

#[test]
fn rebuilding_autocomplete_removes_stale_skills_and_adds_reloaded_names() {
    let manager = AutocompleteManager::new();
    for name in ["oldskill", "freshskill"] {
        configure_resource_autocomplete(
            &manager,
            build_builtin_registry().visible_entries(),
            &resources(name),
            std::path::Path::new("."),
            true,
        );
        let items = suggestions(&manager, "/skill:");
        assert!(items.contains(&format!("/skill:{name}")));
        if name == "freshskill" {
            assert!(!items.contains(&"/skill:oldskill".into()));
        }
    }
    configure_resource_autocomplete(
        &manager,
        build_builtin_registry().visible_entries(),
        &Default::default(),
        std::path::Path::new("."),
        true,
    );
    assert!(!suggestions(&manager, "/skill:")
        .iter()
        .any(|s| s.starts_with("/skill:")));
}

#[test]
fn resource_autocomplete_preserves_priority_reservations_and_default_descriptions() {
    let manager = AutocompleteManager::new();
    let mut commands = build_builtin_registry().visible_entries();
    commands.push(SlashCommandEntry {
        name: "/skill:extension".into(),
        description: "Extension wins".into(),
    });
    let mut loaded = resources("manual");
    let mut duplicate = loaded.skills.as_ref().unwrap()[0].clone();
    duplicate.description = "Duplicate must lose".into();
    let mut extension = duplicate.clone();
    extension.name = "extension".into();
    loaded
        .skills
        .as_mut()
        .unwrap()
        .extend([duplicate, extension]);
    loaded.prompt_templates = Some(
        [
            "help",
            "q",
            "skill:extension",
            "skill:manual",
            "summarize",
            "/summarize",
        ]
        .into_iter()
        .map(|name| PromptTemplate {
            name: name.into(),
            description: None,
            content: "template".into(),
        })
        .collect(),
    );
    configure_resource_autocomplete(&manager, commands, &loaded, std::path::Path::new("."), true);
    let items = manager.get_suggestions("/", 1).unwrap().items;
    let find = |name: &str| items.iter().find(|item| item.text == name).unwrap();
    assert_eq!(
        find("/help").description.as_deref(),
        Some("Show available commands")
    );
    assert_eq!(
        find("/skill:extension").description.as_deref(),
        Some("Extension wins")
    );
    assert_eq!(
        find("/skill:manual").description.as_deref(),
        Some("Expand prompt template")
    );
    assert_eq!(
        find("/summarize").description.as_deref(),
        Some("Expand prompt template")
    );
    assert!(!items.iter().any(|item| item.text == "/q"));
    let unique: std::collections::BTreeSet<_> = items.iter().map(|item| &item.text).collect();
    assert_eq!(unique.len(), items.len());
}

#[test]
fn production_entries_rewrite_skills_and_honor_the_setting_switch() {
    // The production merge (startup + reload path) rewrites discovery keys to
    // invocable commands: templates gain the `/` prefix, skills become pi's
    // `/skill:<name>` with their discovery description intact.
    let commands = build_builtin_registry().visible_entries();
    let entries = resource_slash_command_entries(commands.clone(), &resources("manual"), true);
    let find = |name: &str| {
        entries
            .iter()
            .find(|entry| entry.name == name)
            .map(|entry| entry.description.as_str())
    };
    assert_eq!(find("/skill:manual"), Some("Explicit skill invocation"));
    assert_eq!(find("/summarize"), Some("Summarize the diff"));
    assert_eq!(find("/help"), Some("Show available commands"));
    // Hidden builtins stay reserved: `/q` is an alias of `/quit`, never
    // shadowed by a resource command of the same name.
    assert!(find("/q").is_none());

    // The `enable_skill_commands: false` setting strips skills while templates
    // stay invocable — same switch the legacy helper tested above.
    let without = resource_slash_command_entries(commands, &resources("manual"), false);
    assert!(!without
        .iter()
        .any(|entry| entry.name.starts_with("/skill:")));
    assert!(without.iter().any(|entry| entry.name == "/summarize"));
}

#[test]
fn production_provider_keeps_extension_layers_and_skill_ordering() {
    // The production provider stack matches the old hand-rolled startup block:
    // extension argument + plugin providers come first so they can own the
    // popup inside their regions, then the merged slash list, then file paths.
    use rpi_tui::AutocompleteProvider as _;
    let cell: crate::session::ExtensionSessionCell = Arc::new(std::sync::Mutex::new(
        rpi_extensions::ExtensionSession::none(),
    ));
    let combined = build_resource_autocomplete(
        resource_slash_command_entries(
            build_builtin_registry().visible_entries(),
            &resources("manual"),
            true,
        ),
        cell,
        std::path::Path::new("."),
    );
    let suggestions = combined
        .get_suggestions("/skill:man", 10)
        .expect("slash provider must answer /skill: queries");
    assert!(suggestions
        .items
        .iter()
        .any(|item| item.text == "/skill:manual"));
    // The rewritten entry replaces the whole `/skill:…` token from position 0.
    assert_eq!(suggestions.start, 0);
}

/// The same catalog drives `/help`, the editor and the runtime action. Run
/// against a real companion library without firing any model requests.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_todo_command_surfaces_follow_the_current_registration() {
    use rpi_extensions::RuntimeActionHost;
    use rpi_tui::AutocompleteProvider;
    use serde_json::json;
    let Some(path) = std::env::var_os("RPI_LIVE_COMMAND_TODO") else {
        eprintln!("SKIP: set RPI_LIVE_COMMAND_TODO to the command-enabled Todo library");
        return;
    };
    let library = std::fs::canonicalize(path).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let home = crate::config::AgentHome::from_option(Some(dir.path().to_owned())).unwrap();
    let policy = dir.path().join("plugin-commands.json");
    std::fs::write(
        &policy,
        json!([{"plugin":library,"prefix":"todo-"}]).to_string(),
    )
    .unwrap();
    let resolved = crate::provider::resolve(
        &home,
        Some("anthropic"),
        Some(crate::provider::DEFAULT_MODEL_ID),
        None,
        Some("offline-fixture"),
        None,
    )
    .unwrap();
    let args = crate::args::Args {
        dev_local_only: true,
        no_session: true,
        no_context_files: true,
        no_skills: true,
        no_prompt_templates: true,
        tools: Some(vec!["todo".into()]),
        extension: vec![library],
        ..Default::default()
    };
    let (harness, _events, ctx) = crate::session::build(&home, &resolved, &args, cwd.path(), true)
        .await
        .unwrap();
    let cell = ctx.extension_session.clone();
    let registry = || build_active_command_registry(false, cell.clone());
    assert!(registry().find("/todo-0").is_none());
    let todo = harness
        .session_tools(&["todo".into()])
        .unwrap()
        .pop()
        .unwrap();
    for (id, arguments) in [
        ("add", json!({"action":"add","text":"private item"})),
        ("clear", json!({"action":"clear"})),
    ] {
        let call =
            serde_json::from_value(json!({"id":id,"name":"todo","arguments":arguments})).unwrap();
        let (_, error) = harness
            .call_session_tool(call, todo.clone(), harness.session_id(), Default::default())
            .await
            .unwrap();
        assert!(!error);
        let current = registry();
        let exists = id == "add";
        assert_eq!(current.find("/todo-0").is_some(), exists);
        assert_eq!(
            current
                .help_entries()
                .iter()
                .any(|(name, _)| name == "/todo-0"),
            exists
        );
        let commands = ctx.action_host.list_commands(json!({})).await.unwrap();
        assert_eq!(
            commands["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["name"] == "/todo-0"),
            exists
        );
        let combined =
            build_resource_autocomplete(current.visible_entries(), cell.clone(), cwd.path());
        for (text, expected) in [("/todo-", "/todo-0"), ("/todo-0 st", "status")] {
            let result = combined.get_suggestions(text, text.len());
            assert_eq!(
                result.is_some_and(|s| s.items.iter().any(|item| item.text == expected)),
                exists
            );
        }
    }
    assert!(ctx.tool_context.was_live_command("/todo-0"));
    std::fs::remove_file(policy).unwrap();
    assert!(
        !crate::session::reload_extension_resources(&harness, &ctx)
            .await
            .had_errors
    );
    assert!(ctx.tool_context.was_live_command("/todo-0"));
}
