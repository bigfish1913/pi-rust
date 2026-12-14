use rpi_ai::{
    providers::faux::{faux_assistant_message, FauxProvider, FauxScript, FauxStep},
    types::{StopReason, UserMessage},
};
use rpi_harness::{
    agent_harness::{AgentHarness, AgentLane, CompactionOutcome},
    session::types::{Entry, EntryQuery},
    types::{AgentHarnessOptions, CompactionSettings, RetryPolicy},
};

#[tokio::test]
async fn unusable_summary_does_not_replace_history() {
    let repeated = "## Goal\n- No conversation history was provided.\n## Next steps\n- Please provide the conversation.\n".repeat(8);
    for (summary, valid) in [
        (repeated.as_str(), false),
        ("No conversation history\nwas provided. Please provide the conversation.", false),
        ("## Completed\nFixed a chat bug and added tests.\n## Verification\n- Conversation is empty after logout, as expected.", true),
        ("Conversation is empty after logout, as expected.", true),
        ("## Test output\nConversation is empty.\n## Change\nReset the thread on logout.", true),
        ("No conversation history was provided.", false),
        ("## Goal\n## Progress", false),
        ("## Goal\nPreserve the synthetic task.", true),
        ("#123 tracks the synthetic task.", true),
        ("Regression test expected: 'Nothing to summarize.'", true),
    ] {
        let script = FauxScript::new();
        script.set_responses(vec![FauxStep::text(summary)]);
        let provider = FauxProvider::new(script);
        let h = AgentHarness::create(AgentHarnessOptions {
            model: provider.default_model().clone(),
            models: vec![provider],
            retry: RetryPolicy {
                enabled: false,
                ..Default::default()
            },
            compaction: CompactionSettings {
                enabled: false,
                reserve_tokens: 128,
                keep_recent_tokens: 20,
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        for n in 0..6 {
            h.session()
                .append_message(
                    UserMessage::new(format!("turn {n}: {}", "synthetic task ".repeat(80)), n)
                        .into(),
                )
                .await
                .unwrap();
            h.session()
                .append_message(faux_assistant_message("synthetic reply", StopReason::Stop).into())
                .await
                .unwrap();
        }
        let result = h.compact(None).await.unwrap();
        let entries = h
            .session()
            .find_entries(&EntryQuery::default())
            .await
            .unwrap();
        let compacted = entries
            .iter()
            .any(|entry| matches!(entry, Entry::Compaction(_)));
        assert_eq!(
            matches!(result.outcome, CompactionOutcome::Completed { .. }),
            valid,
            "{summary:?}: {:?}",
            result.outcome
        );
        assert_eq!(compacted, valid, "{summary:?}");
    }
}
