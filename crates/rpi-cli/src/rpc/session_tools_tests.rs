#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_tool_call_validates_arguments_and_cancels_only_the_matching_id() {
    use serde_json::{json, Value};
    use tokio::io::AsyncWriteExt;
    let (harness, _) = rpc_test_harness("unused", 0.0).await;
    let (mut client, output, task) =
        start_test_rpc(harness.clone(), rpi_extensions::UiDialogMailbox::new());
    async fn send(client: &mut tokio::io::DuplexStream, msg: Value) {
        client
            .write_all(format!("{msg}\n").as_bytes())
            .await
            .unwrap();
    }
    let ready = output.wait_for(|v| v["type"] == "ready").await;
    assert_eq!(ready["sessionToolsVersion"], 1);
    send(
        &mut client,
        json!({"id":1,"type":"configure_external_tools","tools":[external_definition("lookup")]}),
    )
    .await;
    assert_eq!(output.wait_for(|v| v["id"] == 1).await["success"], true);
    send(
        &mut client,
        json!({"id":2,"type":"list_session_tools","names":["lookup"]}),
    )
    .await;
    let tool = output.wait_for(|v| v["id"] == 2).await["data"]["tools"][0].clone();
    assert_eq!(tool["name"], "lookup");
    let call_id = uuid::Uuid::new_v4().to_string();
    let invalid_id = uuid::Uuid::new_v4().to_string();
    let call = |id: u32, arguments: Value| json!({"id":id,"type":"call_session_tool","name":"lookup","schemaId":tool["schemaId"],"callId":call_id,"arguments":arguments});
    let mut invalid = call(3, json!({}));
    invalid["callId"] = json!(invalid_id);
    send(&mut client, invalid).await;
    assert_eq!(
        output.wait_for(|v| v["id"] == 3).await["data"]["isError"],
        true
    );
    assert!(!output
        .messages()
        .iter()
        .any(|m| m["type"] == "external_tool_request"));
    send(&mut client, call(4, json!({"query":"test"}))).await;
    output
        .wait_for(|v| v["type"] == "external_tool_request")
        .await;
    send(
        &mut client,
        json!({"type":"cancel_session_tool","id":5,"callId":"other"}),
    )
    .await;
    assert_eq!(
        output.wait_for(|v| v["id"] == 5).await["data"]["requested"],
        false
    );
    send(
        &mut client,
        json!({"type":"get_session_tool_call","id":8,"callId":call_id}),
    )
    .await;
    assert_eq!(
        output.wait_for(|v| v["id"] == 8).await["data"]["state"],
        "pending"
    );
    // Failed switches leave the current binding and pending receipt valid.
    assert!(harness
        .set_session(crate::session::ephemeral_session())
        .await
        .is_err());
    send(
        &mut client,
        json!({"type":"get_session_tool_call","id":11,"callId":call_id}),
    )
    .await;
    assert_eq!(
        output.wait_for(|v| v["id"] == 11).await["data"]["state"],
        "pending"
    );
    for (id, behavior) in [(12, "steer"), (13, "followUp")] {
        send(&mut client, json!({"type":"prompt","id":id,"message":"must not leak", "streamingBehavior":behavior})).await;
        let reply = output.wait_for(|v| v["id"] == id).await;
        assert_eq!(reply["success"], false, "{reply}");
    }
    send(
        &mut client,
        json!({"type":"get_queue","id":14,"includeCompleted":true}),
    )
    .await;
    assert_eq!(output.wait_for(|v| v["id"] == 14).await["data"]["count"], 0);
    let tool_run = harness.active_operation_snapshot().unwrap().run_id;
    send(
        &mut client,
        json!({"type":"stop_run_if_current","id":7,"runId":tool_run}),
    )
    .await;
    assert_eq!(
        output.wait_for(|v| v["id"] == 7).await["data"]["stopped"],
        false
    );
    assert!(harness.active_operation_snapshot().is_some());
    send(
        &mut client,
        json!({"type":"cancel_session_tool","id":6,"callId":call_id}),
    )
    .await;
    assert_eq!(
        output.wait_for(|v| v["id"] == 6).await["data"]["requested"],
        true
    );
    assert_eq!(
        output.wait_for(|v| v["id"] == 4).await["data"]["cancelled"],
        true
    );
    send(
        &mut client,
        json!({"type":"get_session_tool_call","id":9,"callId":call_id}),
    )
    .await;
    assert_eq!(
        output.wait_for(|v| v["id"] == 9).await["data"],
        json!({"state":"settled","result":{"callId":call_id,"cancelled":true}})
    );
    send(&mut client, call(10, json!({"query":"duplicate"}))).await;
    assert_eq!(output.wait_for(|v| v["id"] == 10).await["success"], false);
    assert_eq!(
        output
            .messages()
            .iter()
            .filter(|m| m["type"] == "external_tool_request")
            .count(),
        1
    );
    assert!(harness.active_operation_snapshot().is_none());
    assert!(!output
        .messages()
        .iter()
        .any(|v| v["type"] == "agent_settled"));
    send(&mut client, json!({"type":"stop"})).await;
    assert_eq!(task.await.unwrap(), 0);
}

#[tokio::test]
async fn session_tool_receipts_and_schema_ids_expire_on_rebind_but_call_ids_stay_consumed() {
    use serde_json::{json, Value};
    use tokio::io::AsyncWriteExt;
    let (harness, _) = rpc_test_harness("unused", 0.0).await;
    let (mut client, output, task) =
        start_test_rpc(harness.clone(), rpi_extensions::UiDialogMailbox::new());
    async fn request(
        client: &mut tokio::io::DuplexStream,
        output: &RpcOutput,
        mut msg: Value,
    ) -> Value {
        let id = uuid::Uuid::new_v4().to_string();
        msg["id"] = json!(id);
        client
            .write_all(format!("{msg}\n").as_bytes())
            .await
            .unwrap();
        output.wait_for(|v| v["id"] == id).await
    }
    let configured = request(
        &mut client,
        &output,
        json!({"type":"configure_external_tools","tools":[external_definition("lookup")]}),
    )
    .await;
    assert_eq!(configured["success"], true);
    let list = json!({"type":"list_session_tools","names":["lookup"]});
    let schema =
        request(&mut client, &output, list.clone()).await["data"]["tools"][0]["schemaId"].clone();
    let id = uuid::Uuid::new_v4().to_string();
    // Use a validation result so the receipt settles without a remote worker.
    let call = json!({"type":"call_session_tool","name":"lookup","schemaId":schema,"callId":id,"arguments":{}});
    let old = request(&mut client, &output, call.clone()).await;
    assert_eq!(old["data"]["isError"], true, "{old}");
    let query = json!({"type":"get_session_tool_call","callId":id});
    assert_eq!(
        request(&mut client, &output, query.clone()).await["data"]["state"],
        "settled"
    );
    let original = rpi_harness::session::Session::new(harness.session().storage(), None);
    harness
        .set_session(crate::session::ephemeral_session())
        .await
        .unwrap();
    harness.set_session(original).await.unwrap();
    // No RPC frame between the two switches: comparing durable IDs would miss this.
    assert_eq!(
        request(&mut client, &output, query).await["data"],
        json!({"state":"notFound"})
    );
    let mut stale = call.clone();
    stale["callId"] = json!(uuid::Uuid::new_v4().to_string());
    assert_eq!(request(&mut client, &output, stale).await["success"], false);
    let fresh = request(&mut client, &output, list).await["data"]["tools"][0]["schemaId"].clone();
    assert!(fresh.is_string() && fresh != schema);
    let mut duplicate = call;
    duplicate["schemaId"] = fresh;
    let reply = request(&mut client, &output, duplicate).await;
    assert!(
        reply["error"].as_str().unwrap().contains("already used"),
        "{reply}"
    );
    request(&mut client, &output, json!({"type":"stop"})).await;
    assert_eq!(task.await.unwrap(), 0);
}
