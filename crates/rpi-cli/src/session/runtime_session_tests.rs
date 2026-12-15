use super::*;

fn write_selector_fixture(path: &Path, id: &str, cwd: &str) {
    use rpi_harness::session::jsonl::{JsonlV4Header, codec::encode_header};

    // 默认 JSONL 模式没有库替我们建目录。
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let header = JsonlV4Header::new(id.into(), 1, cwd.into(), None, None, None);
    let bytes = encode_header(&header);
    crate::session::write_session_bytes(path, bytes.as_bytes()).unwrap();
}

#[tokio::test]
async fn saved_session_selectors_prefer_exact_matches_and_report_ambiguity() {
    let temporary = tempfile::tempdir().unwrap();
    let cwd = temporary.path().to_string_lossy();
    let root = temporary.path().join("directory-only");
    let old = root.join("first/work-prefix-one.jsonl");
    let new = root.join("second/work-prefix-one-extra.jsonl");
    write_selector_fixture(&old, "prefix-one", &cwd);
    write_selector_fixture(&new, "prefix-one-extra", &cwd);
    if crate::session::session_store_is_db() {
        // 库模式没有文件 mtime：重写 new 让它的库内 mtime 最新（期望排序）。
        let bytes = crate::session::read_session_bytes(&new).unwrap();
        crate::session::write_session_bytes(&new, &bytes).unwrap();
    } else {
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
            .unwrap();
    }
    let listed = list_session_metadata_in_dir(&cwd, &root).await.unwrap();
    assert_eq!(listed[0].id, "prefix-one-extra");

    for selector in ["prefix-one", "work-prefix-one.jsonl", "work-prefix-one"] {
        let restored = find_session_metadata(selector, &cwd, &root)
            .await
            .unwrap()
            .unwrap();
        let fork = resolve_fork_source(selector, &cwd, &root).await.unwrap();
        assert_eq!(restored.id, "prefix-one");
        assert_eq!(fork.path, restored.path);
    }
    let unique_fragment = find_session_metadata("one-ex", &cwd, &root)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unique_fragment.id, "prefix-one-extra");
    let restore_error = find_session_metadata("prefix-", &cwd, &root)
        .await
        .unwrap_err();
    let fork_error = resolve_fork_source("prefix-", &cwd, &root)
        .await
        .unwrap_err();
    assert!(
        restore_error
            .to_string()
            .contains("multiple saved sessions")
    );
    assert_eq!(restore_error.to_string(), fork_error.to_string());
    for selector in ["directory-only", "absent.jsonl", ""] {
        assert!(
            find_session_metadata(selector, &cwd, &root)
                .await
                .unwrap()
                .is_none()
        );
    }

    write_selector_fixture(&root.join("second/duplicate.jsonl"), "prefix-one", &cwd);
    for selection in [
        SessionSelection::ById {
            id: "prefix-one".into(),
            dir: root.clone(),
        },
        SessionSelection::ByExactId {
            id: "prefix-one".into(),
            dir: root.clone(),
        },
    ] {
        let error = resolve_restore_target(&selection, &cwd).await.unwrap_err();
        assert!(error.to_string().contains("multiple saved sessions"));
    }
    let old_file = if crate::session::session_store_is_db() {
        old.clone()
    } else {
        std::fs::canonicalize(&old).unwrap()
    };
    let selected = find_session_metadata(&old.to_string_lossy(), &cwd, &root)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(Path::new(&selected.path), old_file);
}

#[tokio::test]
async fn saved_session_paths_name_only_the_target_and_skip_unrelated_bad_headers() {
    let temporary = tempfile::tempdir().unwrap();
    let cwd = temporary.path().to_string_lossy();
    let root = temporary.path().join("sessions");
    let target = root.join("project/selected.jsonl");
    let other = temporary.path().join("outside.jsonl");
    write_selector_fixture(&target, "selected", &cwd);
    write_selector_fixture(&other, "outside", &cwd);
    write_selector_fixture(&root.join("legacy.jsonl"), "legacy", &cwd);
    let corrupt = root.join("project/corrupt.jsonl");
    let corrupt_bytes = b"\xff\n";
    crate::session::write_session_bytes(&corrupt, corrupt_bytes).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("missing-directory"), root.join("dangling")).unwrap();

    for selector in [
        target.to_string_lossy().into_owned(),
        "sessions/project/selected.jsonl".into(),
        "selected".into(),
    ] {
        let chosen = find_session_metadata(&selector, &cwd, &root)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(chosen.id, "selected");
    }
    for selector in [
        "sessions/project/missing-selected.jsonl",
        "sessions/project/corrupt.jsonl",
        "./outside.jsonl",
    ] {
        assert!(
            find_session_metadata(selector, &cwd, &root)
                .await
                .unwrap()
                .is_none()
        );
    }
    assert!(
        resolve_fork_source("sessions/project/missing-selected.jsonl", &cwd, &root)
            .await
            .is_err()
    );
    let legacy = find_session_metadata("sessions/legacy.jsonl", &cwd, &root)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(legacy.id, "legacy");
    let external = resolve_fork_source("./outside.jsonl", &cwd, &root)
        .await
        .unwrap();
    let expected = if crate::session::session_store_is_db() {
        other
    } else {
        std::fs::canonicalize(other).unwrap()
    };
    assert_eq!(Path::new(&external.path), expected);
}

struct RestoreConfig(Option<std::ffi::OsString>);

impl Drop for RestoreConfig {
    fn drop(&mut self) {
        match self.0.take() {
            Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
            None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
        }
    }
}

#[tokio::test]
async fn selected_root_survives_build_runtime_actions_and_both_reload_host_paths() {
    let temporary = tempfile::tempdir().unwrap();
    let env_root = temporary.path().join("env sessions");
    let _env = crate::config::test_support::SessionDirEnv::new(Some(&env_root));
    let _config = RestoreConfig(std::env::var_os(crate::config::CONFIG_DIR_ENV));
    let agent = temporary.path().join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::env::set_var(crate::config::CONFIG_DIR_ENV, &agent);
    let settings_path = agent.join("settings.json");

    for mode in ["flag", "settings", "environment"] {
        let cwd = temporary.path().join(mode);
        std::fs::create_dir_all(&cwd).unwrap();
        let root = if mode == "flag" {
            cwd.join("../flag selected sessions")
        } else {
            temporary.path().join(format!("{mode} selected sessions"))
        };
        let settings = match mode {
            "environment" => serde_json::json!({}),
            "flag" => {
                serde_json::json!({"sessionDir": temporary.path().join("ignored settings root")})
            }
            _ => serde_json::json!({"sessionDir": root}),
        };
        std::fs::write(&settings_path, settings.to_string()).unwrap();
        std::env::set_var(
            "RPI_CODING_AGENT_SESSION_DIR",
            if mode == "environment" {
                &root
            } else {
                &env_root
            },
        );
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
            session_dir: (mode == "flag")
                .then(|| std::path::PathBuf::from("../flag selected sessions")),
            no_extensions: true,
            no_tools: true,
            no_skills: true,
            no_prompt_templates: true,
            no_context_files: true,
            system_prompt: Some("test".into()),
            ..Default::default()
        };
        let prepared =
            prepare_extensions(&crate::config::AgentHome::process(), &args, &cwd, false).unwrap();
        assert_eq!(prepared.session_dir, root);
        // Extension discovery must not make later session setup re-resolve the
        // root from changed settings or process environment.
        let changed_root = temporary.path().join(format!("{mode} changed sessions"));
        std::env::set_var("RPI_CODING_AGENT_SESSION_DIR", &changed_root);
        std::fs::write(
            &settings_path,
            serde_json::json!({"sessionDir": changed_root}).to_string(),
        )
        .unwrap();
        let (harness, _events, context) = build_prepared(
            &crate::config::AgentHome::process(),
            &resolved,
            &args,
            &cwd,
            false,
            prepared,
        )
        .await
        .unwrap();
        assert_eq!(context.session_dir(), root);
        let initial_id = harness.session().storage().metadata().id.clone();
        harness.session().set_name(Some("original")).await.unwrap();
        let original_host = context
            .action_bridge
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .clone_host();
        let fork_id = original_host.fork(serde_json::json!({})).await.unwrap()["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(fork_id, initial_id);
        assert!(
            !reload_extension_resources(&harness, &context)
                .await
                .had_errors
        );
        let host = context
            .action_bridge
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .clone_host();
        host.switch_session(serde_json::json!({"id":initial_id}))
            .await
            .unwrap();
        assert_eq!(
            harness.session().get_name().await.unwrap().as_deref(),
            Some("original")
        );
        // Rebuilding the bridge also works without a previously published bridge.
        context.action_bridge.lock().unwrap().take();
        assert!(
            !reload_extension_resources(&harness, &context)
                .await
                .had_errors
        );
        let host = context
            .action_bridge
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .clone_host();
        let new_id = host.new_session(serde_json::json!({})).await.unwrap()["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(harness.session().storage().metadata().id, new_id);
        host.switch_session(serde_json::json!({"id":fork_id}))
            .await
            .unwrap();
        let metadata = list_session_metadata_in_dir(&cwd.to_string_lossy(), &root)
            .await
            .unwrap();
        assert_eq!(metadata.len(), 3, "{mode}");
        for meta in metadata {
            if crate::session::session_store_is_db() {
                let applied = crate::session::session_locked(std::path::Path::new(&meta.path));
                if meta.id == fork_id {
                    assert!(applied, "{mode}: fork copy must hold the lease");
                } else {
                    assert!(!applied, "{mode}: other sessions must stay free");
                }
                continue;
            }
            let lock = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .open(format!("{}.lock", meta.path))
                .unwrap();
            if meta.id == fork_id {
                assert!(fs2::FileExt::try_lock_exclusive(&lock).is_err());
            } else {
                assert!(fs2::FileExt::try_lock_exclusive(&lock).is_ok());
            }
        }
        assert!(
            !changed_root.exists(),
            "{mode}: runtime must not drift to the changed root"
        );
        assert!(!cwd.join(".rpi/sessions").exists());
    }
}

#[tokio::test]
async fn resume_picker_reports_the_selected_root_when_it_has_no_history() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("custom empty sessions");
    let error = crate::resume_picker::select_in_dir(temporary.path(), &root)
        .await
        .unwrap_err();
    assert!(error.contains(&root.display().to_string()));
    create_jsonl_session(&root, &temporary.path().to_string_lossy())
        .await
        .unwrap();
    let error = crate::resume_picker::select_in_dir(temporary.path(), &root)
        .await
        .unwrap_err();
    assert!(error.contains("no resumable sessions"));
    assert!(error.contains(&root.display().to_string()));
}

#[tokio::test]
async fn importing_a_torn_tail_repairs_only_the_private_copy() {
    let temporary = tempfile::tempdir().unwrap();
    let cwd = temporary.path().to_string_lossy();
    let source_root = temporary.path().join("source");
    let session = create_jsonl_session(&source_root, &cwd).await.unwrap();
    session.set_name(Some("preserved")).await.unwrap();
    let path = list_session_files_sync(&source_root).remove(0);
    let mut content = crate::session::read_session_bytes(&path).unwrap();
    content.extend_from_slice(b"{\"kind\":");
    crate::session::write_session_bytes(&path, &content).unwrap();
    // Import opens a fresh writer binding for the copied artifact; release the
    // fixture's original storage lease first.
    drop(session);
    let root = temporary.path().join("destination");
    let imported = import_session_file(&path, &cwd, &root).await.unwrap();
    assert_eq!(
        imported.get_name().await.unwrap().as_deref(),
        Some("preserved")
    );
    assert_eq!(crate::session::read_session_bytes(&path).unwrap(), content);
    let saved = list_session_files_sync(&root).remove(0);
    assert!(
        !String::from_utf8(crate::session::read_session_bytes(&saved).unwrap())
            .unwrap()
            .ends_with("{\"kind\":")
    );
}

#[tokio::test]
async fn fork_entry_cuts_the_new_branch_at_the_selected_message() {
    let temporary = tempfile::tempdir().unwrap();
    let cwd = temporary.path().to_string_lossy();
    let source_root = temporary.path().join("source");
    let source = create_jsonl_session(&source_root, &cwd).await.unwrap();
    let first = source
        .append_message(rpi_agent::message::AgentMessage::User(
            rpi_ai::types::UserMessage::new("first", 1),
        ))
        .await
        .unwrap();
    let second = source
        .append_message(rpi_agent::message::AgentMessage::User(
            rpi_ai::types::UserMessage::new("second", 2),
        ))
        .await
        .unwrap();
    let source_file = list_session_files_sync(&source_root).remove(0);
    let root = temporary.path().join("sessions");
    let forked = fork_session_at_launch(
        &source_file.to_string_lossy(),
        &root,
        &cwd,
        None,
        Some(&first),
        Some(rpi_harness::session::types::ForkPosition::At),
        None,
    )
    .await
    .unwrap();
    let ids: Vec<String> = forked
        .find_entries(&rpi_harness::session::types::EntryQuery {
            order: Some(rpi_harness::session::types::EntryOrder::OldestFirst),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.id().to_owned())
        .collect();
    assert!(
        ids.contains(&first),
        "inclusive fork must keep the selected entry"
    );
    assert!(
        !ids.contains(&second),
        "entries after the fork point must be absent"
    );
}

/// `before` drops the selected entry itself, so the branch ends at its parent.
/// This is also the position the harness picks when `--fork-position` is
/// omitted, which is why the CLI must not substitute its own default.
#[tokio::test]
async fn fork_entry_before_excludes_the_selected_message() {
    use rpi_harness::session::types::{EntryOrder, EntryQuery, ForkPosition};

    for position in [Some(ForkPosition::Before), None] {
        let temporary = tempfile::tempdir().unwrap();
        let cwd = temporary.path().to_string_lossy();
        let source_root = temporary.path().join("source");
        let source = create_jsonl_session(&source_root, &cwd).await.unwrap();
        let first = source
            .append_message(rpi_agent::message::AgentMessage::User(
                rpi_ai::types::UserMessage::new("first", 1),
            ))
            .await
            .unwrap();
        let second = source
            .append_message(rpi_agent::message::AgentMessage::User(
                rpi_ai::types::UserMessage::new("second", 2),
            ))
            .await
            .unwrap();
        let source_file = list_session_files_sync(&source_root).remove(0);
        let root = temporary.path().join("sessions");
        let forked = fork_session_at_launch(
            &source_file.to_string_lossy(),
            &root,
            &cwd,
            None,
            Some(&second),
            position,
            None,
        )
        .await
        .unwrap();
        let ids: Vec<String> = forked
            .find_entries(&EntryQuery {
                order: Some(EntryOrder::OldestFirst),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.id().to_owned())
            .collect();
        assert!(
            ids.contains(&first),
            "{position:?}: the parent must survive an exclusive cut"
        );
        assert!(
            !ids.contains(&second),
            "{position:?}: the selected entry must be dropped"
        );
    }
}

/// `--fork-entry` is an exact entry id, unlike `--fork`'s partial session id.
/// An unknown id must fail the launch instead of silently forking at the leaf.
#[tokio::test]
async fn fork_entry_rejects_an_unknown_entry_id() {
    let temporary = tempfile::tempdir().unwrap();
    let cwd = temporary.path().to_string_lossy();
    let source_root = temporary.path().join("source");
    let source = create_jsonl_session(&source_root, &cwd).await.unwrap();
    let first = source
        .append_message(rpi_agent::message::AgentMessage::User(
            rpi_ai::types::UserMessage::new("first", 1),
        ))
        .await
        .unwrap();
    let source_file = list_session_files_sync(&source_root).remove(0);
    let root = temporary.path().join("sessions");
    // A prefix of a real id must not match.
    let prefix = &first[..first.len() - 1];
    for unknown in ["no-such-entry", prefix] {
        let error = match fork_session_at_launch(
            &source_file.to_string_lossy(),
            &root,
            &cwd,
            None,
            Some(unknown),
            None,
            None,
        )
        .await
        {
            Ok(_) => panic!("an unknown --fork-entry must not fall back to the lane leaf"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains(unknown),
            "{unknown}: the error must name the entry it could not find, got {error}"
        );
    }
}

#[tokio::test]
async fn fork_takes_a_session_file_outside_the_session_directory() {
    let temporary = tempfile::tempdir().unwrap();
    let cwd = temporary.path().to_string_lossy();
    let source_root = temporary.path().join("source");
    let source = create_jsonl_session(&source_root, &cwd).await.unwrap();
    source.set_name(Some("parent")).await.unwrap();
    let parent_id = source.get_metadata().await.unwrap().id;
    // A caller copies the parent file elsewhere and forks from that copy.
    let copy = temporary.path().join("elsewhere").join("parent.jsonl");
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    // Move the complete recovery pair, not only the history manifest.
    let original = list_session_files_sync(&source_root).remove(0);
    // 外部副本：按存储模式拷字节（库模式里 original 是库键，不在磁盘上）。
    let bytes = crate::session::read_session_bytes(&original).unwrap();
    crate::session::write_session_bytes(&copy, &bytes).unwrap();
    let progress = std::path::PathBuf::from(format!("{}.progress.jsonl", original.display()));
    let progress_copy = std::path::PathBuf::from(format!("{}.progress.jsonl", copy.display()));
    if let Ok(bytes) = crate::session::read_session_bytes(&progress) {
        crate::session::write_session_bytes(&progress_copy, &bytes).unwrap();
    }
    let root = temporary.path().join("sessions");
    let forked =
        fork_session_at_launch(&copy.to_string_lossy(), &root, &cwd, None, None, None, None)
            .await
            .unwrap_or_else(|error| panic!("fork from a file path failed: {error}"));
    let forked_meta = forked.get_metadata().await.unwrap();
    assert_ne!(forked_meta.id, parent_id);
    assert_eq!(forked.get_name().await.unwrap().as_deref(), Some("parent"));
    assert_eq!(list_session_files_sync(&root).len(), 1);
}

#[tokio::test]
async fn launch_fork_cuts_at_or_before_a_historical_message() {
    let temporary = tempfile::tempdir().unwrap();
    let cwd = temporary.path().to_string_lossy();
    let root = temporary.path().join("sessions");
    let source = create_jsonl_session(&root, &cwd).await.unwrap();
    let mut entries = Vec::new();
    for content in ["first", "target", "later"] {
        let message = rpi_ai::types::UserMessage::new(content, 42);
        entries.push(source.append_message(message.into()).await.unwrap());
    }
    let custom = source.append_custom_entry("test", None).await.unwrap();
    let path = list_session_files_sync(&root).remove(0);
    let original = crate::session::read_session_bytes(&path).unwrap();
    let launch = |entry: &str, position: &str| {
        let args = crate::args::parse_args(&[
            "--fork".into(),
            path.to_string_lossy().into_owned(),
            format!("--fork-entry={entry}"),
            format!("--fork-position={position}"),
        ]);
        assert!(args.errors.is_empty(), "{:?}", args.errors);
        args
    };
    for (position, leaf) in [("at", &entries[1]), ("before", &entries[0])] {
        let args = launch(&entries[1], position);
        let selection = select_session_in_dir(&args, root.clone());
        let forked = build_session(&selection, &cwd, None, None, None)
            .await
            .unwrap();
        assert_eq!(forked.get_leaf_id().await.unwrap().as_ref(), Some(leaf));
        assert!(forked.get_entry(&entries[2]).await.unwrap().is_none());
    }
    for entry in ["missing", &custom] {
        let args = launch(entry, "at");
        let selection = select_session_in_dir(&args, root.clone());
        assert!(
            build_session(&selection, &cwd, None, None, None)
                .await
                .is_err()
        );
    }
    assert_eq!(list_session_files_sync(&root).len(), 3);
    assert_eq!(crate::session::read_session_bytes(&path).unwrap(), original);
}
