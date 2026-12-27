use rpi_ai::types::{Usage, UsageCost};
use rpi_harness::{
    agent_harness::AgentHarness,
    session::types::{LaneRecord, RecordQuery},
    types::AgentHarnessOptions,
};

#[tokio::test]
async fn plugin_usage_is_durable_and_host_attributed_as_adjustment() {
    let harness = AgentHarness::create(AgentHarnessOptions::default())
        .await
        .unwrap();
    let leaf = harness
        .session()
        .append_message(rpi_ai::UserMessage::new("anchor", 1).into())
        .await
        .unwrap();
    let mut usage = Usage::zero();
    usage.input = 4;
    usage.output = 3;
    usage.total_tokens = 7;
    usage.cost = UsageCost {
        input: 0.1,
        output: 0.2,
        cache_read: 0.0,
        cache_write: 0.0,
        total: 0.3,
    };
    harness
        .record_plugin_usage(
            usage.clone(),
            serde_json::json!({"kind":"fixture","plugin":"fixture.dylib","toolCallId":"call-1","rootToolCallId":"call-1"}),
            Box::new(|_| true),
        )
        .await
        .unwrap();
    assert!(harness
        .record_plugin_usage(usage.clone(), serde_json::json!({}), Box::new(|_| false))
        .await
        .is_err());
    let stats = harness.session().get_stats().await.unwrap();
    assert_eq!(stats.total_tokens, 7);
    assert_eq!(stats.cost_total, 0.3);
    assert_eq!(stats.message_count, 1);
    let records = harness
        .session()
        .find_records(&RecordQuery::default())
        .await
        .unwrap();
    let Some(LaneRecord::Usage(record)) = records
        .iter()
        .find(|record| matches!(record, LaneRecord::Usage(_)))
    else {
        panic!("missing usage record")
    };
    assert_eq!(
        record.cause,
        rpi_harness::session::types::UsageCause::Adjustment
    );
    assert_eq!(record.entry_id.as_ref(), Some(&leaf));
    assert!(record.run_id.is_none());
    assert_eq!(harness.session().get_leaf_id().await.unwrap(), Some(leaf));
    assert_eq!(record.usage, usage);
    assert_eq!(record.details.as_ref().unwrap()["toolCallId"], "call-1");
}
