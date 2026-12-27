use super::*;
use rpi_ai::providers::faux::{FauxProvider, FauxScript};
use rpi_harness::types::AgentHarnessOptions;
use serde_json::json;

#[tokio::test]
async fn combined_model_and_thinking_request_applies_both_or_neither() {
    let provider = FauxProvider::new(FauxScript::new());
    let mut original = provider.default_model().clone();
    original.id = "original".into();
    original.reasoning = true;
    let mut candidate = original.clone();
    candidate.id = "candidate".into();
    candidate.supported_thinking_levels = Some(vec![ThinkingLevel::parse("turbo").unwrap()]);
    let harness = AgentHarness::create(AgentHarnessOptions {
        model: original.clone(),
        models: vec![provider],
        ..Default::default()
    })
    .await
    .unwrap();
    let (host, cell) = HarnessActionHost::new_empty(
        vec![original, candidate],
        std::env::temp_dir(),
        Handle::current(),
        BTreeMap::new(),
        rpi_extensions::ToolCallContext::default(),
    );
    HarnessActionHost::set_harness(&cell, Arc::new(harness.clone()));
    let lane = harness.lane("main");
    lane.set_thinking_level(ThinkingLevel::Low).await.unwrap();

    for (request, expected) in [
        (
            json!({"model": "missing", "level": "low"}),
            "not in catalog",
        ),
        // Supported by the current model, not by the requested one.
        (
            json!({"model": "candidate", "level": "high"}),
            "unsupported",
        ),
        (
            json!({"model": "candidate", "level": "two words"}),
            "invalid",
        ),
        (json!({"model": "candidate"}), "`level`"),
        (json!({"level": "low"}), "`model`"),
    ] {
        let error = host
            .set_model(json!({ "modelAndThinking": request }))
            .await
            .unwrap_err();
        assert!(error.contains(expected), "{request}: {error}");
        assert_eq!(lane.get_model().await.unwrap().id, "original");
        assert_eq!(lane.get_thinking_level().await.unwrap(), ThinkingLevel::Low);
    }

    // A blank substring would otherwise select the first catalog entry.
    for invalid in [
        json!({"modelAndThinking":{"model":"", "level":"high"}}),
        json!({"model":"original", "modelAndThinking":{"model":"candidate", "level":"turbo"}}),
    ] {
        assert!(host.set_model(invalid).await.is_err());
        assert_eq!(lane.get_model().await.unwrap().id, "original");
        assert_eq!(lane.get_thinking_level().await.unwrap(), ThinkingLevel::Low);
    }

    let result = host
        .set_model(json!({"modelAndThinking": {"model": "candidate", "level": "turbo"}}))
        .await
        .unwrap();
    assert_eq!(result["model"], "candidate");
    assert_eq!(lane.get_model().await.unwrap().id, "candidate");
    assert_eq!(lane.get_thinking_level().await.unwrap().as_str(), "turbo");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_reverse_bindings_fail_closed_but_still_reclaim_their_children() {
    let (host, cell) = HarnessActionHost::new_empty(
        vec![],
        std::env::temp_dir(),
        Handle::current(),
        BTreeMap::new(),
        rpi_extensions::ToolCallContext::default(),
    );
    assert!(host
        .get_execution_context(json!({}))
        .await
        .unwrap_err()
        .contains("before harness"));
    let provider = FauxProvider::new(
        FauxScript::new()
            .with_text("slow")
            .with_tokens_per_second(0.1),
    );
    let parent = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        ..Default::default()
    })
    .await
    .unwrap();
    HarnessActionHost::set_harness(&cell, Arc::new(parent.clone()));
    assert!(host.get_execution_context(json!({})).await.is_ok());
    let child = host
        .independent_run(
            7,
            json!({"op":"start","input":"report","maxTurns":8,"timeoutSeconds":300}),
        )
        .await
        .unwrap();
    let id = &child["runId"];
    drop(parent);
    assert!(host
        .get_execution_context(json!({}))
        .await
        .unwrap_err()
        .contains("after harness"));
    assert!(host
        .independent_run(
            7,
            json!({"op":"start","input":"stale","maxTurns":8,"timeoutSeconds":300})
        )
        .await
        .unwrap_err()
        .contains("after harness"));
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let value = host
                .independent_run(7, json!({"op":"poll","runId":id}))
                .await
                .unwrap();
            if value["status"] == "failed" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    assert!(host
        .independent_run(8, json!({"op":"dispose","runId":id}))
        .await
        .is_err());
    host.independent_run(7, json!({"op":"dispose","runId":id}))
        .await
        .unwrap();
    assert!(host
        .independent_run(7, json!({"op":"poll","runId":id}))
        .await
        .is_err());
}

#[tokio::test]
async fn send_actions_parse_and_enforce_expected_session() {
    let (host, cell) = HarnessActionHost::new_empty(
        vec![],
        std::env::temp_dir(),
        Handle::current(),
        BTreeMap::new(),
        rpi_extensions::ToolCallContext::default(),
    );
    let provider = FauxProvider::new(FauxScript::new().with_text("ok"));
    let harness = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        ..Default::default()
    })
    .await
    .unwrap();
    HarnessActionHost::set_harness(&cell, Arc::new(harness.clone()));

    let branch = host
        .get_session_branch(json!({"customTypes":["background-tasks"]}))
        .await
        .unwrap();
    assert_eq!(branch["scopedSend"], true);
    assert_eq!(branch["sessionId"], harness.session_id());

    for (expected, error) in [
        (json!(null), "expected must be an object"),
        (json!({"sessionId": " "}), "non-empty sessionId"),
        (json!({"sessionId": "previous"}), "session changed"),
    ] {
        let args = json!({"text": "stale wake", "expected": expected});
        assert!(host
            .send_message(args.clone())
            .await
            .unwrap_err()
            .contains(error));
        assert!(host
            .send_user_message(args)
            .await
            .unwrap_err()
            .contains(error));
    }
    assert!(harness
        .session()
        .storage()
        .find_entries(&Default::default())
        .await
        .unwrap()
        .is_empty());

    let expected = json!({"sessionId": branch["sessionId"]});
    let appended = host
        .send_message(json!({"text":"context", "expected": expected}))
        .await
        .unwrap();
    assert_eq!(appended["status"], "appended");
    let run = host
        .send_user_message(json!({"text":"wake", "expected": expected}))
        .await
        .unwrap();
    assert_eq!(run["status"], "completed");
}

/// `sendUserMessage` 必须认 `deliverAs`。
///
/// 以前它一律 `prompt_text(..)`：跑着时 lane 忙 → 报错 → 而这个动作是阻塞到
/// 整轮跑完的，桥只看 `dispatched`，错误没人看 → 消息静默丢失；
/// steer / followUp / nextTurn 也都变成「开新一轮」。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_user_message_queues_while_the_lane_is_busy() {
    let (host, cell) = HarnessActionHost::new_empty(
        vec![],
        std::env::temp_dir(),
        Handle::current(),
        BTreeMap::new(),
        rpi_extensions::ToolCallContext::default(),
    );
    // 慢流：跑着的时候才有窗口把消息排进去。
    let provider = FauxProvider::new(
        FauxScript::new()
            .with_text("slow")
            .with_tokens_per_second(0.5),
    );
    let harness = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider.clone()],
        ..Default::default()
    })
    .await
    .unwrap();
    HarnessActionHost::set_harness(&cell, Arc::new(harness.clone()));

    let lane = harness.lane("main");
    let running = tokio::spawn({
        let lane = lane.clone();
        async move { lane.prompt_text("go", Vec::new()).await }
    });
    // Admission precedes the agent's initial drain of the steering queue.
    // Wait until the provider starts so the test observes mid-stream queueing.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while provider
            .state()
            .call_count
            .load(std::sync::atomic::Ordering::Relaxed)
            == 0
        {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the provider must begin streaming");

    let rejected = host
        .send_user_message(json!({"text": "stale wake", "expected": {"sessionId":"previous"}}))
        .await
        .unwrap_err();
    assert!(rejected.contains("session changed"));
    let value = host
        .send_user_message(json!({
            "text": "插队的消息",
            "deliverAs": "steer",
            "expected": {"sessionId": harness.session_id()},
        }))
        .await
        .expect("发消息不能因为 lane 忙就失败");
    assert_eq!(
        value["status"], "queued",
        "跑着时发消息应当进队列，而不是开新一轮或报错：{value}"
    );

    // 队列里真的有它（不是被吞掉）。
    let queued = lane.clear_queue().await.unwrap();
    assert_eq!(
        queued
            .steering
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>(),
        vec!["插队的消息"]
    );

    let _ = lane.abort().await;
    let _ = running.await;
}

/// 中止必须把排队消息**交回调用方**，且每条带着自己的图片。
///
/// 队列 `[仅文字][文字+红图][文字+蓝图]`：队首本来没图，扁平方案必然把后面
/// 那条的图贴到队首上 —— 用户看到的图文对就错了，发出去模型看到的也错。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_queued_message_keeps_its_own_image() {
    let (host, cell) = HarnessActionHost::new_empty(
        vec![],
        std::env::temp_dir(),
        Handle::current(),
        BTreeMap::new(),
        rpi_extensions::ToolCallContext::default(),
    );
    let provider = FauxProvider::new(FauxScript::new().with_text("ok"));
    let harness = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        ..Default::default()
    })
    .await
    .unwrap();
    HarnessActionHost::set_harness(&cell, Arc::new(harness.clone()));

    // 两张**不同**的合法 1x1 PNG（红 / 蓝）。必须是真的 PNG：`steer` 会走
    // `normalize_user_images`，解不出来的会被换成占位文字并丢掉图片。
    let red = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
    let blue = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYPgPAAEDAQAIicLsAAAAAElFTkSuQmCC";
    let image = |data: &str| rpi_ai::types::ImageContent {
        kind: rpi_ai::types::ImageContentType,
        data: data.into(),
        mime_type: "image/png".into(),
    };
    let text_block = |text: &str| {
        rpi_ai::types::Content::Text(rpi_ai::types::TextContent {
            kind: rpi_ai::types::TextContentType,
            text: text.into(),
            text_signature: None,
        })
    };
    let with_image = |text: &str, data: &str| {
        rpi_agent::AgentMessage::User(rpi_ai::types::UserMessage::new(
            rpi_ai::types::UserContent::Blocks(vec![
                text_block(text),
                rpi_ai::types::Content::Image(image(data)),
            ]),
            0,
        ))
    };
    let text_only = |text: &str| {
        rpi_agent::AgentMessage::User(rpi_ai::types::UserMessage::new(
            rpi_ai::types::UserContent::Text(text.into()),
            0,
        ))
    };

    let lane = harness.lane("main");
    lane.steer(text_only("只有文字")).await.unwrap();
    lane.steer(with_image("红色的那句", red)).await.unwrap();
    lane.follow_up(with_image("蓝色的那句", blue))
        .await
        .unwrap();

    let value = host.abort(json!({})).await.unwrap();
    let steer = value["steer"].as_array().expect("steer is an array");
    assert_eq!(steer.len(), 2, "{value}");
    assert_eq!(steer[0]["text"], json!("只有文字"), "{value}");
    assert_eq!(
        steer[0]["images"],
        json!([]),
        "队首本来没图，不能被别的消息的图污染：{value}"
    );
    assert_eq!(steer[1]["text"], json!("红色的那句"), "{value}");
    assert_eq!(
        steer[1]["images"][0]["data"],
        json!(red),
        "图必须跟着它自己的文字：{value}"
    );

    let follow = value["followUp"].as_array().expect("followUp is an array");
    assert_eq!(follow.len(), 1, "{value}");
    assert_eq!(follow[0]["text"], json!("蓝色的那句"), "{value}");
    assert_eq!(
        follow[0]["images"][0]["data"],
        json!(blue),
        "follow-up 的图不能和 steer 的图混淆：{value}"
    );
}

/// 空闲时中止是幂等 no-op，队列照样交回（且分类不变）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abort_reclaims_on_an_idle_lane_and_keeps_queue_kinds() {
    let (host, cell) = HarnessActionHost::new_empty(
        vec![],
        std::env::temp_dir(),
        Handle::current(),
        BTreeMap::new(),
        rpi_extensions::ToolCallContext::default(),
    );
    let provider = FauxProvider::new(FauxScript::new().with_text("ok"));
    let harness = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        ..Default::default()
    })
    .await
    .unwrap();
    HarnessActionHost::set_harness(&cell, Arc::new(harness.clone()));

    let lane = harness.lane("main");
    let msg = |text: &str| {
        rpi_agent::AgentMessage::User(rpi_ai::types::UserMessage::new(
            rpi_ai::types::UserContent::Text(text.into()),
            0,
        ))
    };
    lane.steer(msg("插队的")).await.unwrap();
    lane.follow_up(msg("排队的")).await.unwrap();

    let value = host.abort(json!({})).await.unwrap();
    assert_eq!(value["aborted"], json!(false), "空闲中止是 no-op，不是错误");
    assert_eq!(
        value["steer"],
        json!([{ "text": "插队的", "images": [] }]),
        "{value}"
    );
    assert_eq!(
        value["followUp"],
        json!([{ "text": "排队的", "images": [] }]),
        "follow-up 被当成 steer 恢复的话，会在回合中途投递：{value}"
    );
    // 移交而不是复制：再来一次就空了。
    let again = host.abort(json!({})).await.unwrap();
    assert_eq!(again["steer"], json!([]));
    assert_eq!(again["followUp"], json!([]));
}

#[tokio::test]
async fn background_discovery_requires_an_active_anchor_and_current_project_approval() {
    let ctx = rpi_extensions::ToolCallContext::new("/workspace");
    ctx.set_session_id("first");
    ctx.set_agent_dir("/shared/agent".into());
    ctx.set_project_resources_allowed(true);
    let (host, cell) = HarnessActionHost::new_empty(
        vec![],
        std::env::temp_dir(),
        Handle::current(),
        BTreeMap::new(),
        ctx.clone(),
    );
    assert!(host.live_discovery_context("tool_search").is_none());
    let provider = FauxProvider::new(FauxScript::new());
    let parent = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        tools: vec![rpi_harness::agent_harness::search_tool()],
        ..Default::default()
    })
    .await
    .unwrap();
    HarnessActionHost::set_harness(&cell, Arc::new(parent.clone()));
    let current = || host.live_discovery_context("tool_search").unwrap();
    assert_eq!(current()["projectStartupApproved"], false);
    assert_eq!(current()["agentDir"], "/shared/agent");
    assert!(host.live_discovery_context("disabled").is_none());
    host.set_project_startup_approved(true);
    assert_eq!(current()["projectStartupApproved"], true);
    ctx.set_session_id("second");
    ctx.set_project_resources_allowed(false);
    assert_eq!(current()["sessionId"], "second");
    assert_eq!(current()["projectStartupApproved"], false);
    drop(parent);
    assert!(host.live_discovery_context("tool_search").is_none());
}

#[tokio::test]
async fn set_model_accepts_provider_qualified_id() {
    let catalog = vec![
        rpi_ai::Model::new(
            "shared",
            "Shared Alpha",
            rpi_ai::Api::OpenaiCompletions,
            "alpha",
            "https://alpha.example/v1",
        ),
        rpi_ai::Model::new(
            "shared",
            "Shared Beta",
            rpi_ai::Api::OpenaiCompletions,
            "beta",
            "https://beta.example/v1",
        ),
    ];
    let (host, cell) = HarnessActionHost::new_empty(
        catalog,
        std::env::temp_dir(),
        Handle::current(),
        BTreeMap::new(),
        rpi_extensions::ToolCallContext::default(),
    );
    let provider = FauxProvider::new(FauxScript::new().with_text("ok"));
    let harness = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        ..Default::default()
    })
    .await
    .unwrap();
    HarnessActionHost::set_harness(&cell, Arc::new(harness.clone()));

    let result = host
        .set_model(json!({"model": "beta/shared"}))
        .await
        .unwrap();
    assert_eq!(result["model"], "shared");
    let current = harness.lane("main").get_model().await.unwrap();
    assert_eq!(current.provider, "beta");
    assert_eq!(current.base_url, "https://beta.example/v1");

    assert_eq!(
        host.resolve_model("ALPHA/SHARED").unwrap().provider,
        "alpha"
    );
    assert_eq!(host.resolve_model("shared").unwrap().provider, "alpha");
    assert_eq!(host.resolve_model("hare").unwrap().provider, "alpha");
    assert!(host.resolve_model("gamma/shared").is_none());
}

#[tokio::test]
async fn qualified_model_distinguishes_case_variants_and_preserves_slash_ids() {
    let model = |provider: &str, id: &str| {
        rpi_ai::Model::new(
            id,
            id,
            rpi_ai::Api::OpenaiCompletions,
            provider,
            "http://127.0.0.1:9/v1",
        )
    };
    let (host, _) = HarnessActionHost::new_empty(
        vec![
            model("Beta", "shared"),
            model("beta", "shared"),
            model("alpha", "vendor/other"),
            model("gamma", "beta/shared"),
        ],
        std::env::temp_dir(),
        Handle::current(),
        BTreeMap::new(),
        rpi_extensions::ToolCallContext::default(),
    );
    assert_eq!(host.resolve_model("beta/shared").unwrap().provider, "beta");
    assert!(host.resolve_model("BETA/shared").is_none());
    assert_eq!(
        host.resolve_model("alpha/vendor/other").unwrap().id,
        "vendor/other"
    );
    assert_eq!(
        host.resolve_model("vendor/other").unwrap().provider,
        "alpha"
    );
}

#[tokio::test]
async fn reload_models_requires_an_installed_refresh_callback() {
    let (host, _) = HarnessActionHost::new_empty(
        vec![],
        std::env::temp_dir(),
        Handle::current(),
        BTreeMap::new(),
        rpi_extensions::ToolCallContext::default(),
    );
    assert!(host
        .reload_models(json!({}))
        .await
        .unwrap_err()
        .contains("not configured"));
    assert!(host
        .reload_models(json!({"unexpected": true}))
        .await
        .unwrap_err()
        .contains("empty object"));
    host.set_models_refresh(Arc::new(|| Box::pin(async { Ok(7) })));
    assert_eq!(host.reload_models(json!({})).await.unwrap()["models"], 7);
    host.set_models_refresh(Arc::new(|| {
        Box::pin(async { Err("catalog refresh failed".to_string()) })
    }));
    assert_eq!(
        host.reload_models(json!({})).await.unwrap_err(),
        "catalog refresh failed"
    );
}
