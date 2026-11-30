//! Mirrors `packages/agent/test/harness/tools.test.ts` "edit" describe block —
//! disjoint edits + both diff formats, overlap rejection, missing/duplicate
//! target rejection, BOM + CRLF preservation, NFKC/smart-quote fuzzy match,
//! and a no-op edit rejection.

use std::sync::Arc;

use rpi_agent::agent_tool::AgentTool;
use rpi_agent::error::AgentError;
use rpi_tools::{ExecutionToolContext, FileSystem, InMemoryExecutionEnv};
use tokio_util::sync::CancellationToken;

/// Build a fresh in-memory tool context rooted at `/tmp/work`.
fn fresh_context() -> (Arc<InMemoryExecutionEnv>, ExecutionToolContext) {
    let env = Arc::new(InMemoryExecutionEnv::with_cwd("/tmp/work".into()));
    let env_dyn: Arc<dyn rpi_tools::ExecutionEnv> = env.clone();
    let mut_env: Arc<dyn rpi_tools::MutatingEnv> = env.clone();
    let ctx = ExecutionToolContext::new(env_dyn, Some(mut_env));
    (env, ctx)
}

async fn seed(env: &InMemoryExecutionEnv, rel: &str, bytes: Vec<u8>) {
    let abs = env
        .absolute_path(rel, None)
        .await
        .expect("absolute_path for seed");
    env.seed_file(&abs.to_string_lossy(), bytes).await;
}

async fn read_back(env: &InMemoryExecutionEnv, rel: &str) -> String {
    let abs = env
        .absolute_path(rel, None)
        .await
        .expect("absolute_path for read");
    env.read_text_file(&abs.to_string_lossy(), None)
        .await
        .expect("read_text_file")
}

async fn run_edit(
    tool: Arc<dyn AgentTool>,
    params: serde_json::Value,
) -> Result<rpi_agent::types::AgentToolResult, AgentError> {
    let signal = CancellationToken::new();
    let on_update = Arc::new(|_p| ());
    // prepare_arguments folds legacy fields + JSON-string edits, mirroring the
    // TS pre-validation step the loop applies before execute.
    let prepared = tool
        .prepare_arguments(params.clone())
        .unwrap_or_else(|_| params);
    tool.execute("edit-1", prepared, signal, on_update).await
}

fn text_output(r: &rpi_agent::types::AgentToolResult) -> String {
    use rpi_agent::types::TextContentOrImage;
    r.content
        .iter()
        .filter_map(|c| match c {
            TextContentOrImage::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn accepts_single_edit_object_and_json_string_object() {
    let (env, ctx) = fresh_context();
    seed(&env, "single.txt", b"alpha\nbeta\n".to_vec()).await;
    let tool = rpi_tools::create_edit_tool(&ctx);

    run_edit(
        tool.clone(),
        serde_json::json!({
            "path": "single.txt",
            "edits": { "oldText": "alpha", "newText": "ALPHA" }
        }),
    )
    .await
    .expect("single edit object should be normalized");
    assert_eq!(read_back(&env, "single.txt").await, "ALPHA\nbeta\n");

    run_edit(
        tool,
        serde_json::json!({
            "path": "single.txt",
            "edits": "{\"oldText\":\"beta\",\"newText\":\"BETA\"}"
        }),
    )
    .await
    .expect("JSON-string edit object should be normalized");
    assert_eq!(read_back(&env, "single.txt").await, "ALPHA\nBETA\n");
}
#[tokio::test]
async fn applies_disjoint_edits_and_returns_diffs() {
    let (env, ctx) = fresh_context();
    let original = "alpha\nbeta\ngamma\ndelta\n";
    seed(&env, "edit.txt", original.as_bytes().to_vec()).await;

    let tool = rpi_tools::create_edit_tool(&ctx);
    let result = run_edit(
        tool,
        serde_json::json!({
            "path": "edit.txt",
            "edits": [
                { "oldText": "alpha\n", "newText": "ALPHA\n" },
                { "oldText": "gamma\n", "newText": "GAMMA\n" },
            ]
        }),
    )
    .await
    .expect("edit ok");

    assert_eq!(
        text_output(&result),
        "Successfully replaced 2 block(s) in edit.txt."
    );
    let diff = result.details["diff"].as_str().expect("diff present");
    assert!(diff.contains("ALPHA"), "{diff}");
    assert!(diff.contains("GAMMA"), "{diff}");
    let patch = result.details["patch"].as_str().expect("patch present");
    assert!(patch.contains("ALPHA"), "patch should mention ALPHA");
    assert_eq!(
        read_back(&env, "edit.txt").await,
        "ALPHA\nbeta\nGAMMA\ndelta\n"
    );
}

#[tokio::test]
async fn skips_preview_for_oversized_edit_without_skipping_write() {
    let (env, ctx) = fresh_context();
    seed(&env, "large.txt", b"old".to_vec()).await;
    let replacement = "x".repeat(2 * 1024 * 1024 + 1);

    let result = run_edit(
        rpi_tools::create_edit_tool(&ctx),
        serde_json::json!({
            "path": "large.txt",
            "edits": [{ "oldText": "old", "newText": replacement }]
        }),
    )
    .await
    .expect("the edit should succeed");
    assert!(read_back(&env, "large.txt").await == replacement);
    assert_eq!(
        result.details["diff_skipped"],
        "content_too_large",
        "display diff and patch sizes: {:?} and {:?} bytes",
        result.details["diff"].as_str().map(str::len),
        result.details["patch"].as_str().map(str::len)
    );
    assert!(result.details.get("diff").is_none());
    assert!(result.details.get("patch").is_none());
}

#[tokio::test]
async fn rejects_overlapping_edits_and_leaves_file_unchanged() {
    let (env, ctx) = fresh_context();
    seed(&env, "edit.txt", b"one\ntwo\nthree\n".to_vec()).await;
    let tool = rpi_tools::create_edit_tool(&ctx);
    let err = run_edit(
        tool,
        serde_json::json!({
            "path": "edit.txt",
            "edits": [
                { "oldText": "one\ntwo\n", "newText": "ONE\nTWO\n" },
                { "oldText": "two\nthree\n", "newText": "TWO\nTHREE\n" },
            ]
        }),
    )
    .await
    .expect_err("overlap should reject");
    let msg = match err {
        AgentError::Tool(m) => m,
        other => panic!("expected Tool error, got {other:?}"),
    };
    assert!(msg.to_lowercase().contains("overlap"), "got: {msg}");
    assert_eq!(read_back(&env, "edit.txt").await, "one\ntwo\nthree\n");
}

#[tokio::test]
async fn rejects_missing_and_duplicate_target() {
    let (env, ctx) = fresh_context();
    seed(&env, "edit.txt", b"foo foo foo".to_vec()).await;
    let tool = rpi_tools::create_edit_tool(&ctx);

    let err_missing = run_edit(
        tool.clone(),
        serde_json::json!({ "path": "edit.txt", "edits": [{ "oldText": "bar", "newText": "baz" }] }),
    )
    .await
    .expect_err("missing should reject");
    let m1 = match err_missing {
        AgentError::Tool(m) => m,
        other => panic!("expected Tool error, got {other:?}"),
    };
    assert!(m1.contains("Could not find the exact text"), "got: {m1}");

    let err_dup = run_edit(
        tool,
        serde_json::json!({ "path": "edit.txt", "edits": [{ "oldText": "foo", "newText": "bar" }] }),
    )
    .await
    .expect_err("duplicate should reject");
    let m2 = match err_dup {
        AgentError::Tool(m) => m,
        other => panic!("expected Tool error, got {other:?}"),
    };
    assert!(m2.contains("Found 3 occurrences"), "got: {m2}");
}

#[tokio::test]
async fn preserves_bom_and_crlf() {
    let (env, ctx) = fresh_context();
    // BOM + CRLF line endings.
    let body = "\u{FEFF}one\r\ntwo\r\n";
    seed(&env, "edit.txt", body.as_bytes().to_vec()).await;

    let tool = rpi_tools::create_edit_tool(&ctx);
    let _result = run_edit(
        tool,
        serde_json::json!({
            "path": "edit.txt",
            "edits": [{ "oldText": "two", "newText": "TWO" }]
        }),
    )
    .await
    .expect("edit ok");

    assert_eq!(read_back(&env, "edit.txt").await, "\u{FEFF}one\r\nTWO\r\n");
}

#[tokio::test]
async fn fuzzy_matches_smart_quote_apostrophe() {
    // The file uses a right single quote (U+2019); the edit offers an ASCII
    // apostrophe. The fuzzy matcher (NFKC + smart-quote normalization) should
    // still locate the target.
    let (env, ctx) = fresh_context();
    let body = "it\u{2019}s a file\n";
    seed(&env, "edit.txt", body.as_bytes().to_vec()).await;

    let tool = rpi_tools::create_edit_tool(&ctx);
    let result = run_edit(
        tool,
        serde_json::json!({
            "path": "edit.txt",
            "edits": [{ "oldText": "it's a file", "newText": "it is a file" }]
        }),
    )
    .await
    .expect("fuzzy edit ok");
    assert_eq!(
        text_output(&result),
        "Successfully replaced 1 block(s) in edit.txt."
    );
    assert_eq!(read_back(&env, "edit.txt").await, "it is a file\n");
}

#[tokio::test]
async fn rejects_noop_edit() {
    let (env, ctx) = fresh_context();
    seed(&env, "edit.txt", b"alpha\n".to_vec()).await;
    let tool = rpi_tools::create_edit_tool(&ctx);
    let err = run_edit(
        tool,
        serde_json::json!({
            "path": "edit.txt",
            "edits": [{ "oldText": "alpha", "newText": "alpha" }]
        }),
    )
    .await
    .expect_err("no-op should reject");
    let m = match err {
        AgentError::Tool(m) => m,
        other => panic!("expected Tool error, got {other:?}"),
    };
    assert!(
        m.to_lowercase().contains("no change") || m.to_lowercase().contains("no-op"),
        "got: {m}"
    );
}

#[tokio::test]
async fn replaces_an_exact_whitespace_target() {
    let (env, ctx) = fresh_context();
    seed(&env, "edit.txt", b"key\tvalue\n".to_vec()).await;
    run_edit(
        rpi_tools::create_edit_tool(&ctx),
        serde_json::json!({
            "path": "edit.txt",
            "edits": [{ "oldText": "\t", "newText": " " }]
        }),
    )
    .await
    .expect("exact whitespace can be replaced");
    assert_eq!(read_back(&env, "edit.txt").await, "key value\n");
}

#[tokio::test]
async fn missing_whitespace_target_does_not_insert_text_at_start() {
    let (env, ctx) = fresh_context();
    let original = "keep this line\n";
    seed(&env, "edit.txt", original.as_bytes().to_vec()).await;

    for old_text in ["\t", " \n"] {
        let result = run_edit(
            rpi_tools::create_edit_tool(&ctx),
            serde_json::json!({
                "path": "edit.txt",
                "edits": [{ "oldText": old_text, "newText": "unexpected" }]
            }),
        )
        .await;

        assert_eq!(read_back(&env, "edit.txt").await, original);
        let error = result.unwrap_err().to_string();
        assert!(error.contains("Could not find the exact text"), "{error}");
    }
}

#[tokio::test]
async fn missing_whitespace_target_in_blank_file_returns_not_found() {
    let (env, ctx) = fresh_context();
    let original = "   ";
    seed(&env, "edit.txt", original.as_bytes().to_vec()).await;
    let result = run_edit(
        rpi_tools::create_edit_tool(&ctx),
        serde_json::json!({
            "path": "edit.txt",
            "edits": [{ "oldText": "\t", "newText": "unexpected" }]
        }),
    )
    .await;

    assert_eq!(read_back(&env, "edit.txt").await, original);
    let error = result.unwrap_err().to_string();
    assert!(error.contains("Could not find the exact text"), "{error}");
}

#[tokio::test]
async fn fuzzy_batch_preserves_untouched_final_whitespace_line() {
    let (env, ctx) = fresh_context();
    let original = "don’t change   \nit’s time to edit\nother value\n   ";
    seed(&env, "edit.txt", original.as_bytes().to_vec()).await;

    run_edit(
        rpi_tools::create_edit_tool(&ctx),
        serde_json::json!({
            "path": "edit.txt",
            "edits": [
                { "oldText": "value", "newText": "entry" },
                { "oldText": "edit", "newText": "test" },
                { "oldText": "it's time", "newText": "we have time" }
            ]
        }),
    )
    .await
    .expect("fuzzy batch should preserve untouched lines");

    assert_eq!(
        read_back(&env, "edit.txt").await,
        "don’t change   \nwe have time to test\nother entry\n   "
    );
}

#[test]
fn cancelled_edit_waiting_for_match_worker_does_not_write() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let (env, ctx) = fresh_context();
        seed(&env, "edit.txt", b"old\n".to_vec()).await;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let blocker = tokio::task::spawn_blocking(move || {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        entered_rx.await.unwrap();

        let tool = rpi_tools::create_edit_tool(&ctx);
        let signal = CancellationToken::new();
        let execution = tool.execute(
            "cancelled-edit",
            serde_json::json!({
                "path": "edit.txt",
                "edits": [{ "oldText": "old", "newText": "new" }]
            }),
            signal.clone(),
            Arc::new(|_| ()),
        );
        tokio::pin!(execution);
        let queued = futures::poll!(&mut execution).is_pending();
        signal.cancel();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), execution).await;
        release_tx.send(()).unwrap();
        blocker.await.unwrap();

        assert!(queued);
        assert_eq!(read_back(&env, "edit.txt").await, "old\n");
        let error = result
            .expect("cancellation should settle without waiting for the blocking pool")
            .unwrap_err()
            .to_string();
        assert!(error.contains("aborted"), "{error}");
    });
}
