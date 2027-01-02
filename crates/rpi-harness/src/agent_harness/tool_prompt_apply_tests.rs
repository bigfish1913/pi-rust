//! Atomic tools + system prompt replacement for live tool updates.
use super::*;
use async_trait::async_trait;
use rpi_agent::types::{AgentToolResult, ToolResultPartial};
use rpi_agent::{AgentError, AgentTool};
use rpi_ai::providers::faux::{FauxProvider, FauxScript};
use rpi_ai::types::{Schema, Tool};

struct ProbeTool {
    reach: Option<rpi_agent::ToolReachability>,
    metadata: Option<rpi_agent::agent_tool::LiveToolMetadata>,
    owner: Option<u64>,
    source: Option<String>,
    schema: Tool,
}

#[async_trait]
impl AgentTool for ProbeTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }
    fn live_metadata(&self) -> Option<&rpi_agent::agent_tool::LiveToolMetadata> {
        self.metadata.as_ref()
    }
    fn preparation_owner(&self) -> Option<u64> {
        self.owner
    }
    fn live_registration_owner(&self) -> Option<u64> {
        self.owner
    }
    fn reaches_tools(&self) -> Option<&rpi_agent::ToolReachability> {
        self.reach.as_ref()
    }
    fn is_codemode_entry(&self) -> bool {
        self.schema.name == "codemode" && self.owner.is_none()
    }
    fn live_registration_source(&self) -> Option<&str> {
        self.source.as_deref()
    }
    fn label(&self) -> &str {
        "probe"
    }
    async fn execute(
        &self,
        _: &str,
        _: serde_json::Value,
        _: CancellationToken,
        _: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        Ok(AgentToolResult::text("ok"))
    }
}

fn probe_tool(name: &str) -> HarnessTool {
    owned_probe(name, None)
}

fn owned_probe(name: &str, owner: Option<u64>) -> HarnessTool {
    owned_probe_from(name, owner, None)
}

fn owned_probe_from(name: &str, owner: Option<u64>, source: Option<&str>) -> HarnessTool {
    HarnessTool::new(Arc::new(ProbeTool {
        reach: None,
        metadata: None,
        owner,
        source: source.map(str::to_owned),
        schema: Tool {
            name: name.to_string(),
            description: "probe".to_string(),
            parameters: Schema::new(serde_json::json!({"type": "object"})),
            constrained_sampling: None,
        },
    }))
}

async fn harness() -> AgentHarness {
    let provider = FauxProvider::new(FauxScript::new().with_text("unused"));
    AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        ..Default::default()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn set_tools_and_system_prompt_applies_both_fields_together() {
    let harness = harness().await;
    harness
        .set_tools_and_system_prompt(
            vec![probe_tool("live_probe")],
            None,
            Some("live prompt".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(
        harness.get_system_prompt().await.unwrap().as_deref(),
        Some("live prompt")
    );
    let tools = harness.get_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].tool.schema().name, "live_probe");
    assert_eq!(
        harness.lane("main").get_active_tools().await.unwrap(),
        vec!["live_probe".to_string()]
    );
}

#[tokio::test]
async fn set_tools_and_system_prompt_rejects_sealed_exact_resources() {
    let harness = harness().await;
    harness.seal_resources(vec![]).unwrap();
    assert!(harness
        .set_tool_prompt_generator(Some(Arc::new(|_| "replacement".into())))
        .is_err());
    let error = harness
        .set_tools_and_system_prompt(
            vec![probe_tool("live_probe")],
            Some(vec!["live_probe".to_string()]),
            Some("live prompt".to_string()),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("exact resources"), "{error}");
    assert!(harness.get_tools().await.unwrap().is_empty());
    assert_eq!(harness.get_system_prompt().await.unwrap(), None);
}

fn effective(harness: &AgentHarness) -> serde_json::Value {
    harness.execution_context().unwrap()["tools"].clone()
}

#[tokio::test]
async fn live_tools_preserve_controller_identity_permissions_and_prompt() {
    let harness = harness().await;
    let stale = probe_tool("remote_lookup");
    let previous = [Arc::downgrade(&stale.tool)];
    harness.set_tools(vec![stale], None).await.unwrap();
    let controller = probe_tool("remote_lookup");
    harness
        .set_client_tools(
            vec![probe_tool("read"), probe_tool("bash"), controller.clone()],
            vec!["read".into(), "remote_lookup".into()],
            Some("client contribution".into()),
        )
        .unwrap();
    harness
        .set_system_prompt(Some("reloaded prompt".into()))
        .await
        .unwrap();
    let live = probe_tool("live_probe");
    let bindings = [Arc::downgrade(&live.tool)];
    harness
        .replace_live_tools(&previous, vec![probe_tool("remote_lookup"), live])
        .unwrap();
    assert_eq!(
        effective(&harness),
        serde_json::json!(["read", "remote_lookup"])
    );
    let tools = harness.get_tools().await.unwrap();
    assert_eq!(tools.len(), 4);
    assert!(Arc::ptr_eq(&controller.tool, &tools[2].tool));
    let snap = harness.snapshot_config().unwrap();
    assert_eq!(snap.system_prompt.as_deref(), Some("reloaded prompt"));
    assert_eq!(
        snap.client_prompt_append.as_deref(),
        Some("client contribution")
    );
    harness.replace_live_tools(&bindings, vec![]).unwrap();
    assert_eq!(
        effective(&harness),
        serde_json::json!(["read", "remote_lookup"])
    );
    assert_eq!(harness.get_tools().await.unwrap().len(), 3);
}

#[tokio::test]
async fn live_tools_removing_last_selected_tool_never_enables_disabled_tools() {
    let harness = harness().await;
    harness
        .set_tools(vec![probe_tool("bash")], None)
        .await
        .unwrap();
    let live = probe_tool("live_probe");
    let previous = [Arc::downgrade(&live.tool)];
    harness.replace_live_tools(&[], vec![live]).unwrap();
    assert_eq!(
        effective(&harness),
        serde_json::json!(["bash", "live_probe"])
    );
    let lane = harness.lane("main");
    lane.set_active_tools(vec!["live_probe".into()])
        .await
        .unwrap();
    harness
        .replace_live_tools(&previous, vec![probe_tool("other")])
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!([]));
    assert_eq!(harness.get_tools().await.unwrap().len(), 2);
    lane.set_active_tools(vec![]).await.unwrap();
    harness
        .replace_live_tools(&[], vec![probe_tool("new")])
        .unwrap();
    assert!(lane.get_active_tools().await.unwrap().is_empty());
    assert_eq!(
        effective(&harness),
        serde_json::json!(["bash", "other", "new"])
    );
}

#[tokio::test]
async fn live_tools_do_not_expand_an_explicit_full_list_or_mutate_exact_resources() {
    let harness = harness().await;
    harness
        .set_tools(vec![probe_tool("read")], None)
        .await
        .unwrap();
    harness
        .lane("main")
        .set_active_tools(vec!["read".into()])
        .await
        .unwrap();
    harness
        .replace_live_tools(&[], vec![probe_tool("live")])
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["read"]));
    harness.seal_resources(vec![]).unwrap();
    assert!(harness
        .replace_live_tools(&[], vec![probe_tool("denied")])
        .is_err());
    assert_eq!(harness.get_tools().await.unwrap().len(), 2);
    assert_eq!(effective(&harness), serde_json::json!([]));
}

#[tokio::test]
async fn controller_delta_keeps_registrations_and_removals_during_validation() {
    let harness = harness().await;
    harness
        .set_tools(vec![probe_tool("read")], None)
        .await
        .unwrap();
    // Prepare each controller batch before the live notification commits.
    let incoming = vec![probe_tool("remote_lookup")];
    let live = owned_probe("live_probe", Some(1));
    let previous = [Arc::downgrade(&live.tool)];
    harness.replace_live_tools(&[], vec![live]).unwrap();
    let active = harness
        .update_client_tools(&[], incoming, Some("prompt".into()))
        .unwrap();
    assert_eq!(active, ["read", "live_probe", "remote_lookup"]);
    assert_eq!(effective(&harness), serde_json::json!(active));

    let incoming = vec![probe_tool("remote_next")];
    harness.replace_live_tools(&previous, vec![]).unwrap();
    harness
        .update_client_tools(&["remote_lookup".into()], incoming, None)
        .unwrap();
    assert_eq!(
        effective(&harness),
        serde_json::json!(["read", "remote_next"])
    );
    assert_eq!(harness.get_tools().await.unwrap().len(), 2);
}

#[tokio::test]
async fn rejected_controller_reservation_preserves_the_installed_batch() {
    let harness = harness().await;
    harness
        .update_client_tools(&[], vec![probe_tool("prior")], Some("prior prompt".into()))
        .unwrap();
    let result = harness.update_client_tools_with_reservation(
        &["prior".into()],
        vec![probe_tool("new")],
        None,
        || Err("registration pending".into()),
    );
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("registration pending"));
    assert_eq!(effective(&harness), serde_json::json!(["prior"]));
    assert_eq!(
        harness
            .snapshot_config()
            .unwrap()
            .client_prompt_append
            .as_deref(),
        Some("prior prompt")
    );
}

#[tokio::test]
async fn controller_delta_rechecks_collisions_before_mutating_tools_or_prompt() {
    let harness = harness().await;
    harness
        .update_client_tools(&[], vec![probe_tool("previous")], Some("original".into()))
        .unwrap();
    let incoming = vec![probe_tool("new"), probe_tool("taken")];
    harness
        .replace_live_tools(&[], vec![owned_probe("taken", Some(1))])
        .unwrap();
    let before = effective(&harness);
    let error = harness
        .update_client_tools(&["previous".into()], incoming, None)
        .unwrap_err();
    assert!(error.to_string().contains("taken"));
    assert_eq!(effective(&harness), before);
    assert_eq!(
        harness
            .snapshot_config()
            .unwrap()
            .client_prompt_append
            .as_deref(),
        Some("original")
    );
}

#[tokio::test]
async fn explicit_selection_follows_only_the_same_live_owner_until_reselected() {
    let harness = harness().await;
    harness
        .set_tools(vec![probe_tool("bash")], None)
        .await
        .unwrap();
    let first = owned_probe("query", Some(1));
    let previous = [Arc::downgrade(&first.tool)];
    harness.replace_live_tools(&[], vec![first]).unwrap();
    let lane = harness.lane("main");
    lane.set_active_tools(vec!["query".into()]).await.unwrap();
    harness.replace_live_tools(&previous, vec![]).unwrap();
    assert_eq!(effective(&harness), serde_json::json!([]));
    let refreshed = owned_probe("query", Some(1));
    let previous = [Arc::downgrade(&refreshed.tool)];
    harness.replace_live_tools(&[], vec![refreshed]).unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["query"]));
    // The original plugin disappears before the replacement arrives.
    harness.replace_live_tools(&previous, vec![]).unwrap();
    harness
        .replace_live_tools(&[], vec![owned_probe("query", Some(2))])
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!([]));
    harness
        .update_client_tools(&[], vec![probe_tool("remote")], None)
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["remote"]));
    harness
        .update_client_tools(&["remote".into()], vec![], None)
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!([]));
    let snapshot = harness.tool_registry_snapshot().unwrap();
    assert_eq!(snapshot.selected, ["query"]);
    assert!(snapshot.effective.is_empty());
    assert!(!snapshot.follows_registry);
    lane.set_active_tools(vec!["query".into()]).await.unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["query"]));
}

#[tokio::test]
async fn removing_only_selected_controller_tool_does_not_activate_other_tools() {
    let harness = harness().await;
    harness
        .set_tools(vec![probe_tool("bash")], None)
        .await
        .unwrap();
    harness
        .update_client_tools(&[], vec![probe_tool("remote")], None)
        .unwrap();
    let lane = harness.lane("main");
    lane.set_active_tools(vec!["remote".into()]).await.unwrap();
    harness
        .update_client_tools(&["remote".into()], vec![], None)
        .unwrap();
    harness
        .replace_live_tools(&[], vec![owned_probe("query", Some(2))])
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!([]));
    lane.set_active_tools(vec![]).await.unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["bash", "query"]));
}

#[tokio::test]
async fn live_tools_explicit_selection_follows_owner_not_name() {
    let harness = harness().await;
    harness
        .set_tools(vec![probe_tool("bash")], None)
        .await
        .unwrap();
    harness
        .replace_live_tools(&[], vec![owned_probe("query", Some(7))])
        .unwrap();
    let lane = harness.lane("main");
    lane.set_active_tools(vec!["query".into()]).await.unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["query"]));

    // Same owner refreshing the schema keeps the selection.
    let current = harness
        .get_tools()
        .await
        .unwrap()
        .into_iter()
        .find(|tool| tool.tool.schema().name == "query")
        .unwrap();
    let refreshed = owned_probe("query", Some(7));
    harness
        .replace_live_tools(&[Arc::downgrade(&current.tool)], vec![refreshed])
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["query"]));

    // A different owner reusing the name must not inherit the selection.
    let current = harness
        .get_tools()
        .await
        .unwrap()
        .into_iter()
        .find(|tool| tool.tool.schema().name == "query")
        .unwrap();
    let replacement = owned_probe("query", Some(9));
    harness
        .replace_live_tools(&[Arc::downgrade(&current.tool)], vec![replacement])
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!([]));

    // Selecting the new owner's tool explicitly activates it again.
    lane.set_active_tools(vec!["query".into()]).await.unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["query"]));
}

#[tokio::test]
async fn client_tool_update_sees_live_registry_and_keeps_removals() {
    let harness = harness().await;
    harness
        .set_tools(vec![probe_tool("read")], None)
        .await
        .unwrap();
    let live_probe = owned_probe("live_probe", Some(3));
    let live_binding = Arc::downgrade(&live_probe.tool);
    harness.replace_live_tools(&[], vec![live_probe]).unwrap();

    let apply = |harness: &AgentHarness, previous: Vec<&'static str>, add: Vec<HarnessTool>| {
        let previous = previous.into_iter().map(str::to_owned).collect::<Vec<_>>();
        harness.update_client_tools(&previous, add, None)
    };

    // Controller update sees the live tool installed before it and keeps it.
    let active = apply(&harness, vec![], vec![probe_tool("remote_lookup")]).unwrap();
    assert_eq!(
        active,
        vec![
            "read".to_string(),
            "live_probe".to_string(),
            "remote_lookup".to_string()
        ]
    );
    let names: Vec<String> = harness
        .get_tools()
        .await
        .unwrap()
        .iter()
        .map(|tool| tool.tool.schema().name.clone())
        .collect();
    assert_eq!(names, vec!["read", "live_probe", "remote_lookup"]);

    // Collisions are rechecked against the live registry at commit.
    let error = apply(&harness, vec![], vec![probe_tool("live_probe")]).unwrap_err();
    assert!(error.to_string().contains("live_probe"), "{error}");
    assert_eq!(harness.get_tools().await.unwrap().len(), 3);

    // Removing a controller tool stays removed across a later live refresh.
    apply(&harness, vec!["remote_lookup"], vec![]).unwrap();
    assert_eq!(
        harness.lane("main").get_active_tools().await.unwrap(),
        vec!["read".to_string(), "live_probe".to_string()]
    );
    let replacement = owned_probe("live_probe", Some(3));
    harness
        .replace_live_tools(&[live_binding], vec![replacement])
        .unwrap();
    let names: Vec<String> = harness
        .get_tools()
        .await
        .unwrap()
        .iter()
        .map(|tool| tool.tool.schema().name.clone())
        .collect();
    assert_eq!(names, vec!["read", "live_probe"]);
    assert_eq!(
        effective(&harness),
        serde_json::json!(["read", "live_probe"])
    );
}

#[tokio::test]
async fn deferred_discovery_requires_an_executed_search_and_active_candidate_in_this_run() {
    use rpi_ai::types::{ToolResultMessage, ToolResultRole};
    let deferred = |name: &str, enabled| {
        HarnessTool::new(Arc::new(ProbeTool {
            reach: None,
            metadata: Some(rpi_agent::agent_tool::LiveToolMetadata {
                exposure: rpi_agent::agent_tool::LiveToolExposure::Deferred,
                default_active: enabled,
                prompt_snippet: Some(format!("hint for {name}")),
                prompt_guidelines: vec!["One search rule".into()],
            }),
            owner: Some(1),
            source: None,
            schema: probe_tool(name).tool.schema().clone(),
        }))
    };
    let harness = harness().await;
    let registry = vec![
        search_tool(),
        deferred("lookup", true),
        deferred("lookup_extra", false),
    ];
    harness
        .set_tools_and_prompt_policy(registry.clone(), None, Some("base".into()), true)
        .await
        .unwrap();
    assert_eq!(
        harness.get_system_prompt().await.unwrap().as_deref(),
        Some("base")
    );
    let snapshot = harness.tool_registry_snapshot().unwrap();
    assert_eq!(snapshot.effective, [SEARCH_NAME, "lookup"]);
    let mut tools = AgentHarness::active_tools(&registry, &snapshot.effective);
    let search = discovery::prepare(&mut tools, &registry, &snapshot.effective, true).unwrap();
    let hook = search
        .clone()
        .bind(&mut tools, Arc::new(|_| Box::pin(async { None })));
    assert_eq!(tools.len(), 1);
    let context = AgentContext {
        tools,
        ..Default::default()
    };
    let assistant = AssistantMessage::empty(rpi_ai::Api::Faux, "faux", "model", 1);
    let result = ToolResultMessage {
        role: ToolResultRole,
        tool_call_id: "query".into(),
        tool_name: SEARCH_NAME.into(),
        content: vec![],
        details: None,
        usage: None,
        added_tool_names: vec!["lookup_extra".into()],
        is_error: false,
        timestamp: 0,
    };
    let apply = |result: &ToolResultMessage| {
        hook(ShouldStopAfterTurnContext {
            context: &context,
            tool_results: std::slice::from_ref(result),
            message: &assistant,
            new_messages: &[],
        })
    };
    assert!(apply(&result).await.is_none());
    let run_search = || {
        context.tools[0].execute(
            "query",
            serde_json::json!({"query":"lookup"}),
            CancellationToken::new(),
            Arc::new(|_| {}),
        )
    };
    assert_eq!(run_search().await.unwrap().added_tool_names, ["lookup"]);
    assert!(apply(&ToolResultMessage {
        is_error: true,
        ..result.clone()
    })
    .await
    .is_none());
    assert!(apply(&result).await.is_none());
    run_search().await.unwrap();
    let next = apply(&result).await.unwrap().context.unwrap();
    assert_eq!(next.tools.len(), 2);
    assert_eq!(next.tools[1].schema().name, "lookup");
    assert!(next.system_prompt.contains("hint for lookup"));
    assert!(!next.system_prompt.contains("lookup_extra"));
    assert_eq!(next.system_prompt.matches("One search rule").count(), 1);
    assert_eq!(context.tools.len(), 1);
    let mut retry = context.clone();
    search.restore(&mut retry);
    assert_eq!(retry.tools.len(), 2);
    assert!(retry.system_prompt.contains("hint for lookup"));
    assert!(!retry.system_prompt.contains("lookup_extra"));
    // An explicitly disabled search tool must never cause direct fallback.
    let only = vec!["lookup".to_string()];
    let mut tools = AgentHarness::active_tools(&registry, &only);
    assert!(discovery::prepare(&mut tools, &registry, &only, true).is_none());
    assert!(tools.is_empty());
}

#[tokio::test]
async fn program_only_hints_stay_out_of_search_and_current_access_requires_both_bindings() {
    use rpi_agent::agent_tool::{LiveToolExposure, LiveToolMetadata};
    let harness = harness().await;
    let tool = HarnessTool::new(Arc::new(ProbeTool {
        reach: None,
        metadata: Some(LiveToolMetadata {
            exposure: LiveToolExposure::CodeMode,
            prompt_snippet: Some("private code snippet".into()),
            prompt_guidelines: vec!["private code rule".into()],
            ..Default::default()
        }),
        owner: Some(5),
        source: None,
        schema: probe_tool("lookup").tool.schema().clone(),
    }));
    let registry = vec![search_tool(), probe_tool("codemode"), tool.clone()];
    harness
        .set_tools_and_prompt_policy(registry.clone(), None, Some("base".into()), true)
        .await
        .unwrap();
    assert_eq!(
        harness.get_system_prompt().await.unwrap().as_deref(),
        Some("base")
    );
    let snapshot = harness.tool_registry_snapshot().unwrap();
    let item = &snapshot.catalog(true, false)[0];
    assert_eq!(item["exposure"], "codemode");
    assert_eq!(item["searchable"], false);
    assert_eq!(item["codeModeCallable"], true);
    assert!(harness.codemode_admits(tool.tool.as_ref()));
    let mut tools = AgentHarness::active_tools(&registry, &snapshot.effective);
    assert!(discovery::prepare(&mut tools, &registry, &snapshot.effective, true).is_none());
    for name in ["lookup", "codemode"] {
        harness
            .lane("main")
            .set_active_tools(vec![name.into()])
            .await
            .unwrap();
        assert!(!harness.codemode_admits(tool.tool.as_ref()));
        assert_eq!(
            harness
                .tool_registry_snapshot()
                .unwrap()
                .catalog(true, false)[0]["codeModeCallable"],
            false
        );
    }
    let restricted = HarnessTool::new(Arc::new(ProbeTool {
        reach: Some(rpi_agent::ToolReachability::Names(Vec::new())),
        metadata: None,
        owner: None,
        source: None,
        schema: probe_tool("codemode").tool.schema().clone(),
    }));
    harness
        .set_tools_and_prompt_policy(
            vec![restricted, tool.clone()],
            None,
            Some("base".into()),
            true,
        )
        .await
        .unwrap();
    harness
        .lane("main")
        .set_active_tools(vec!["codemode".into(), "lookup".into()])
        .await
        .unwrap();
    let catalog = harness
        .tool_registry_snapshot()
        .unwrap()
        .catalog(false, false);
    let item = |name: &str| {
        catalog
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["name"] == name)
            .unwrap()
    };
    assert_eq!(item("codemode")["reachesTools"], serde_json::json!([]));
    assert_eq!(item("lookup")["active"], true);
    assert_eq!(item("lookup")["codeModeCallable"], false);
    assert!(!harness.codemode_admits(tool.tool.as_ref()));
}

#[tokio::test]
async fn live_grants_are_excluded_by_harness_admission_without_an_rpc_prompt() {
    let harness = harness().await;
    harness.seal_reviewed_resources(Vec::new()).unwrap();
    let mut revision = 0;
    let (id, _, _) = harness.acquire_run(OperationKind::Run).await.unwrap();
    let error = harness
        .grant_live_tools_when_idle(|| {
            revision += 1;
            Ok(())
        })
        .unwrap_err();
    assert!(error.contains("active run"));
    assert_eq!(revision, 0);
    harness.release_run(&id);
    harness
        .grant_live_tools_when_idle(|| {
            assert!(
                harness.inner.try_lock().is_err(),
                "grant must exclude new admission"
            );
            revision += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(revision, 1);
}

#[tokio::test]
async fn controller_catalog_excludes_search_and_non_direct_bindings_and_rechecks_identity() {
    use rpi_agent::agent_tool::{LiveToolExposure, LiveToolMetadata};
    let harness = harness().await;
    let live = |name: &str, exposure| {
        HarnessTool::new(Arc::new(ProbeTool {
            reach: None,
            metadata: Some(LiveToolMetadata {
                exposure,
                ..Default::default()
            }),
            owner: Some(1),
            source: None,
            schema: probe_tool(name).tool.schema().clone(),
        }))
    };
    let direct = live("direct", LiveToolExposure::Direct);
    harness
        .set_tools(
            vec![
                direct.clone(),
                search_tool(),
                probe_tool("codemode"),
                live("hidden", LiveToolExposure::CodeMode),
                live("later", LiveToolExposure::Deferred),
            ],
            None,
        )
        .await
        .unwrap();
    let names = ["direct", "tool_search", "codemode", "hidden", "later"].map(str::to_owned);
    let listed = harness.session_tools(&names).unwrap();
    assert_eq!(listed.len(), 1);
    assert!(Arc::ptr_eq(&listed[0], &direct.tool));
    harness
        .set_tools(vec![live("direct", LiveToolExposure::Direct)], None)
        .await
        .unwrap();
    let Content::ToolCall(call) = Content::tool_call("id", "direct", serde_json::json!({})) else {
        unreachable!()
    };
    assert!(harness
        .call_session_tool(
            call,
            listed[0].clone(),
            harness.session_id(),
            CancellationToken::new()
        )
        .await
        .is_err());
    assert!(harness.active_operation_snapshot().is_none());
}

#[tokio::test]
async fn direct_slot_ignores_both_run_stops_but_allows_abort() {
    let harness = harness().await;
    let (id, signal, _) = {
        let _gate = harness.message_writes.lock().await;
        harness
            .acquire_slot_locked(OperationKind::Run, true)
            .unwrap()
    };
    assert!(!harness.stop_run_if_current(&id).unwrap());
    assert!(!harness.stop_preserving_queue().unwrap());
    assert!(!signal.is_cancelled());
    assert_eq!(harness.abort().await.unwrap().run_id, id);
    assert!(signal.is_cancelled());
    harness.release_run(&id);
}

#[tokio::test]
async fn direct_slot_never_accepts_streaming_or_lane_steering_messages() {
    let harness = harness().await;
    let (id, _, _) = {
        let _gate = harness.message_writes.lock().await;
        harness
            .acquire_slot_locked(OperationKind::Run, true)
            .unwrap()
    };
    let lane = harness.lane("main");
    let message = || AgentMessage::User(rpi_ai::types::UserMessage::new("not for the next run", 0));
    for kind in [QueueKind::Steer, QueueKind::FollowUp] {
        assert!(harness
            .admit_streaming_prompt(message(), kind, &CancellationToken::new())
            .await
            .is_err());
    }
    assert!(lane.steer(message()).await.is_err());
    assert!(lane.follow_up(message()).await.is_err());
    harness.release_run(&id);
    assert!(lane.queued_messages().await.unwrap().is_empty());
    // Explicit queue operations on a genuinely idle lane still work.
    lane.steer(message()).await.unwrap();
    assert_eq!(lane.queued_messages().await.unwrap().steering.len(), 1);
}

#[tokio::test]
async fn direct_admission_rejects_an_old_binding_even_with_the_same_storage_and_tool() {
    let harness = harness().await;
    let tool = probe_tool("lookup");
    harness.set_tools(vec![tool.clone()], None).await.unwrap();
    let old = harness.session().binding_id();
    let same = Session::new(harness.session().storage(), None);
    harness.set_session(same).await.unwrap();
    let Content::ToolCall(call) = Content::tool_call("probe", "lookup", serde_json::json!({}))
    else {
        unreachable!()
    };
    let error = harness
        .call_bound_session_tool(call, tool.tool, old, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("session changed"));
    assert!(harness.active_operation_snapshot().is_none());
}

#[tokio::test]
async fn execution_hook_rewrites_before_approval_and_cannot_bypass_denial() {
    struct Rewrite;
    impl rpi_ai::ProviderHooks for Rewrite {
        fn has_execution_hook(&self, kind: &str) -> bool {
            kind == "before_tool_call"
        }
        fn execution_hook<'a>(
            &'a self,
            _: &'static str,
            event: serde_json::Value,
            _: CancellationToken,
        ) -> rpi_ai::provider::ProviderHookFuture<'a, Result<Option<serde_json::Value>, String>>
        {
            assert_eq!(event["value"]["input"], "original");
            Box::pin(async { Ok(Some(serde_json::json!({"input":"edited"}))) })
        }
    }
    let harness = harness().await;
    let probe = probe_tool("probe");
    harness.set_tools(vec![probe.clone()], None).await.unwrap();
    {
        let mut inner = harness.inner.lock().unwrap();
        inner.provider_hooks = Some(Arc::new(Rewrite));
        inner.before_tool_call = Some(Arc::new(|ctx, _| {
            assert_eq!(ctx.args["input"], "edited");
            assert_eq!(ctx.tool_call.arguments, *ctx.args);
            Box::pin(async {
                Some(rpi_agent::BeforeToolCallResult {
                    block: true,
                    reason: Some("denied after edit".into()),
                    terminate: false,
                    args: None,
                })
            })
        }));
    }
    let Content::ToolCall(call) =
        Content::tool_call("call", "probe", serde_json::json!({"input":"original"}))
    else {
        unreachable!()
    };
    let (result, error) = harness
        .call_session_tool(call, probe.tool, harness.session_id(), Default::default())
        .await
        .unwrap();
    assert!(
        error
            && serde_json::to_string(&result.content)
                .unwrap()
                .contains("denied after edit")
    );
}

#[tokio::test]
async fn explicit_full_selection_at_creation_stays_frozen() {
    let provider = FauxProvider::new(FauxScript::new().with_text("unused"));
    let harness = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        tools: vec![probe_tool("read")],
        active_tool_names: vec!["read".into()],
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(!harness.tool_registry_snapshot().unwrap().follows_registry);
    harness
        .replace_live_tools(&[], vec![owned_probe("live", Some(1))])
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["read"]));
}

#[tokio::test]
async fn explicit_follow_flag_tracks_live_and_controller_tools() {
    let provider = FauxProvider::new(FauxScript::new().with_text("unused"));
    let harness = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        tools: vec![probe_tool("read")],
        active_tool_names: vec!["read".into()],
        ..Default::default()
    })
    .await
    .unwrap();
    harness.set_follow_tool_registry(true).unwrap();
    assert!(harness.tool_registry_snapshot().unwrap().follows_registry);
    harness
        .replace_live_tools(&[], vec![owned_probe("live", Some(1))])
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["read", "live"]));
    harness
        .update_client_tools(&[], vec![probe_tool("remote")], None)
        .unwrap();
    assert_eq!(
        effective(&harness),
        serde_json::json!(["read", "live", "remote"])
    );
}

#[tokio::test]
async fn reload_live_selection_re_pins_same_source_only() {
    let harness = harness().await;
    harness
        .set_tools_and_prompt_with_continuations(
            vec![],
            Some(vec!["query".into()]),
            None,
            false,
            &[LiveSelectionContinuation {
                name: "query".into(),
                source: "/plugins/a.dll".into(),
            }],
        )
        .await
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!([]));
    harness
        .replace_live_tools(
            &[],
            vec![owned_probe_from("query", Some(9), Some("/plugins/a.dll"))],
        )
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["query"]));
    let current = harness
        .get_tools()
        .await
        .unwrap()
        .into_iter()
        .find(|tool| tool.tool.schema().name == "query")
        .unwrap();
    harness
        .replace_live_tools(
            &[Arc::downgrade(&current.tool)],
            vec![owned_probe_from("query", Some(10), Some("/plugins/a.dll"))],
        )
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!([]));
}

#[tokio::test]
async fn reload_live_selection_ignores_a_different_or_missing_source() {
    for source in [Some("/plugins/b.dll"), None] {
        let harness = harness().await;
        harness
            .set_tools_and_prompt_with_continuations(
                vec![],
                Some(vec!["query".into()]),
                None,
                false,
                &[LiveSelectionContinuation {
                    name: "query".into(),
                    source: "/plugins/a.dll".into(),
                }],
            )
            .await
            .unwrap();
        harness
            .replace_live_tools(&[], vec![owned_probe_from("query", Some(9), source)])
            .unwrap();
        assert_eq!(effective(&harness), serde_json::json!([]));
        // The mismatched source consumed the continuation; a later matching
        // registration still requires a fresh explicit selection.
        let current = harness
            .get_tools()
            .await
            .unwrap()
            .into_iter()
            .find(|tool| tool.tool.schema().name == "query")
            .unwrap();
        harness
            .replace_live_tools(
                &[Arc::downgrade(&current.tool)],
                vec![owned_probe_from("query", Some(10), Some("/plugins/a.dll"))],
            )
            .unwrap();
        assert_eq!(effective(&harness), serde_json::json!([]));
    }
}

#[tokio::test]
async fn custom_compaction_preserves_tail_and_skips_summary_model_for_manual_and_threshold() {
    use serde_json::Value;
    struct Summary(Arc<Mutex<Vec<Value>>>);
    impl rpi_ai::ProviderHooks for Summary {
        fn has_execution_hook(&self, kind: &str) -> bool {
            matches!(kind, "before_compact" | "custom_compaction")
        }
        fn execution_hook<'a>(
            &'a self,
            kind: &'static str,
            mut event: Value,
            _: CancellationToken,
        ) -> rpi_ai::provider::ProviderHookFuture<'a, Result<Option<Value>, String>> {
            event["kind"] = kind.into();
            self.0.lock().unwrap().push(event);
            Box::pin(async move {
                Ok((kind == "custom_compaction")
                    .then(|| Value::String("A summary of earlier turns.".into())))
            })
        }
    }
    for manual in [true, false] {
        let seen = Arc::new(Mutex::new(vec![]));
        let provider = FauxProvider::new(FauxScript::new().with_text("done"));
        let mut model = provider.default_model().clone();
        model.context_window = 80;
        let harness = AgentHarness::create(AgentHarnessOptions {
            model,
            models: vec![provider.clone()],
            provider_hooks: Some(Arc::new(Summary(seen.clone()))),
            compaction: CompactionSettings {
                enabled: true,
                reserve_tokens: 30,
                keep_recent_tokens: 2,
            },
            ..Default::default()
        })
        .await
        .unwrap();
        for text in ["history ".repeat(100), "latest".into()] {
            harness
                .append_message(AgentMessage::User(rpi_ai::types::UserMessage::new(text, 1)))
                .await
                .unwrap();
        }
        let lane = harness.lane("main");
        if manual {
            let result = lane.compact(Some("focus")).await.unwrap();
            let CompactionOutcome::Completed {
                entry: Entry::Compaction(entry),
                ..
            } = result.outcome
            else {
                panic!("expected compaction")
            };
            assert!(entry.summary.contains("earlier turns"));
            assert!(entry.usage.is_none());
            assert!(entry
                .retained_tail
                .iter()
                .any(|m| matches!(m,AgentMessage::User(u) if u.content.as_text()==Some("latest"))));
        } else {
            let result = lane.prompt_text("next", vec![]).await.unwrap();
            assert!(
                matches!(result.outcome, HarnessRunOutcome::Completed { .. }),
                "{:?}",
                result.outcome
            );
        }
        assert_eq!(
            provider.state().call_count.load(Ordering::SeqCst),
            usize::from(!manual)
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[0]["kind"], "before_compact");
        assert_eq!(seen[1]["kind"], "custom_compaction");
        assert_eq!(
            seen[1]["reason"],
            if manual { "manual" } else { "threshold" }
        );
        assert_eq!(seen[0]["runId"], seen[1]["runId"]);
        assert!(seen[1]["history"].as_str().unwrap().contains("history"));
    }
}

#[tokio::test]
async fn rejected_mid_loop_custom_compaction_prevents_the_next_provider_call() {
    struct Reject;
    impl rpi_ai::ProviderHooks for Reject {
        fn has_execution_hook(&self, kind: &str) -> bool {
            kind == "custom_compaction"
        }
        fn execution_hook<'a>(
            &'a self,
            _: &'static str,
            event: serde_json::Value,
            _: CancellationToken,
        ) -> rpi_ai::provider::ProviderHookFuture<'a, Result<Option<serde_json::Value>, String>>
        {
            assert_eq!(event["reason"], "threshold");
            Box::pin(async { Err("summary veto".into()) })
        }
    }
    let provider = FauxProvider::new(
        FauxScript::new()
            .with_tool_call(
                "probe",
                serde_json::json!({"text":"large argument ".repeat(100)}),
            )
            .with_text("unreachable"),
    );
    let mut model = provider.default_model().clone();
    model.context_window = 100;
    let harness = AgentHarness::create(AgentHarnessOptions {
        model,
        models: vec![provider.clone()],
        tools: vec![probe_tool("probe")],
        provider_hooks: Some(Arc::new(Reject)),
        compaction: CompactionSettings {
            enabled: true,
            reserve_tokens: 30,
            keep_recent_tokens: 2,
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let result = harness
        .lane("main")
        .prompt_text("start", vec![])
        .await
        .unwrap();
    assert!(
        matches!(&result.outcome,HarnessRunOutcome::Failed{error,..} if error.message.contains("summary veto")),
        "{:?}",
        result.outcome
    );
    assert_eq!(provider.state().call_count.load(Ordering::SeqCst), 1);
    assert!(!harness.lane("main").has_pending_resume().await);
    assert!(harness.active_operation_snapshot().is_none());
}

#[tokio::test]
async fn guarded_selection_rejects_stale_replaced_absent_and_foreign_tools() {
    let h = harness().await;
    let other = harness().await;
    let revision = || h.tool_registry_snapshot().unwrap().revision;
    let query = || vec!["query".to_owned()];
    let first = owned_probe("query", Some(7));
    let previous = [Arc::downgrade(&first.tool)];
    h.set_tools(vec![first], None).await.unwrap();
    let initial = revision();
    assert_eq!(revision(), initial);
    assert!(h
        .apply_tool_selection(
            query(),
            Some(&other.tool_registry_snapshot().unwrap().revision)
        )
        .is_err());
    assert!(h
        .apply_tool_selection(vec!["missing".into()], Some(&initial))
        .is_err());
    h.apply_tool_selection(query(), Some(&initial)).unwrap();
    assert!(h.apply_tool_selection(vec![], Some(&initial)).is_err());
    let selected = revision();
    h.replace_live_tools(&previous, vec![owned_probe("query", Some(8))])
        .unwrap();
    assert!(h.apply_tool_selection(query(), Some(&selected)).is_err());
    assert!(h.tool_registry_snapshot().unwrap().effective.is_empty());
    let current = revision();
    h.apply_tool_selection(query(), Some(&current)).unwrap();
    assert_eq!(h.tool_registry_snapshot().unwrap().effective, query());
    let before = revision();
    h.update_client_tools(&[], vec![probe_tool("remote")], None)
        .unwrap();
    assert_ne!(before, revision());
    let before = revision();
    h.lane("main").set_active_tools(query()).await.unwrap();
    assert_ne!(before, revision());
    h.seal_resources(query()).unwrap();
    assert!(h.apply_tool_selection(query(), Some(&revision())).is_err());
}

#[tokio::test]
async fn only_one_edit_of_a_reviewed_tool_list_commits_and_rebinding_invalidates_it() {
    let h = harness().await;
    h.set_tools(vec![probe_tool("one"), probe_tool("two")], None)
        .await
        .unwrap();
    let reviewed = h.tool_registry_snapshot().unwrap().revision;
    let start = std::sync::Barrier::new(2);
    let winner = std::thread::scope(|scope| {
        let writes = ["one", "two"].map(|name| {
            let (start, h, reviewed) = (&start, &h, &reviewed);
            scope.spawn(move || {
                start.wait();
                h.apply_tool_selection(vec![name.into()], Some(reviewed))
                    .map(|_| name)
            })
        });
        let mut successes = writes
            .into_iter()
            .filter_map(|write| write.join().unwrap().ok());
        let winner = successes.next().unwrap();
        assert!(successes.next().is_none());
        winner
    });
    let selected = h.tool_registry_snapshot().unwrap();
    assert_eq!(selected.effective, [winner]);
    h.set_session(Session::new(h.session().storage(), None))
        .await
        .unwrap();
    assert!(h
        .apply_tool_selection(vec![], Some(&selected.revision))
        .is_err());
    assert_eq!(h.tool_registry_snapshot().unwrap().effective, [winner]);
}

#[tokio::test]
async fn loadout_callbacks_see_originals_and_cannot_patch_a_replaced_selection() {
    use serde_json::{json, Value};
    struct Project {
        pause: bool,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    impl rpi_ai::ProviderHooks for Project {
        fn has_execution_hook(&self, kind: &str) -> bool {
            kind == "prepare_loadout"
        }
        fn prepares_loadout(&self, owner: u64, name: &str) -> bool {
            matches!((owner, name), (7, "first") | (8, "second"))
        }
        fn execution_hook<'a>(
            &'a self,
            kind: &'static str,
            event: Value,
            _: CancellationToken,
        ) -> rpi_ai::provider::ProviderHookFuture<'a, Result<Option<Value>, String>> {
            Box::pin(async move {
                assert_eq!(kind, "prepare_loadout");
                assert_eq!(event["declared"][0]["description"], "probe");
                if self.pause {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                Ok(Some(if event["toolName"] == "first" {
                    json!({"descriptions":{"first":"early"},"hiddenDeclarations":["second"]})
                } else {
                    json!({"descriptions":{"first":"late"},"hiddenDeclarations":["third"]})
                }))
            })
        }
    }
    for change in ["none", "replace", "rebind", "revoke", "cancel"] {
        let h = harness().await;
        let handlers = Arc::new(Project {
            pause: change != "none",
            entered: Default::default(),
            release: Default::default(),
        });
        let hooks: Arc<dyn rpi_ai::ProviderHooks> = handlers.clone();
        h.set_provider_hooks(Some(hooks.clone())).await.unwrap();
        h.set_tools(
            vec![
                owned_probe("first", Some(7)),
                owned_probe("second", Some(8)),
                probe_tool("third"),
            ],
            None,
        )
        .await
        .unwrap();
        let tools = h.tool_registry_snapshot().unwrap().loadout.declared;
        let original: Vec<_> = tools.iter().map(|t| t.schema().clone()).collect();
        let mut request = original.clone();
        let signal = CancellationToken::new();
        let mutate = async {
            if change == "none" {
                return;
            }
            handlers.entered.notified().await;
            match change {
                "replace" => h
                    .set_tools(vec![owned_probe("first", Some(9))], None)
                    .await
                    .unwrap(),
                "rebind" => h
                    .set_session(Session::new(h.session().storage(), None))
                    .await
                    .unwrap(),
                "revoke" => h.set_provider_hooks(None).await.unwrap(),
                _ => signal.cancel(),
            }
            handlers.release.notify_one();
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                h.prepare_loadout(&tools, &mut request, &hooks, &signal),
                mutate
            );
        })
        .await
        .unwrap();
        if change == "none" {
            assert_eq!(request.len(), 1);
            assert_eq!(request[0].description, "late");
            assert_eq!(tools[0].schema().description, "probe");
        } else {
            assert_eq!(request, original, "{change}");
        }
    }
}
