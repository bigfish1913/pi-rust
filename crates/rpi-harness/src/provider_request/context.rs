//! An editable projection of an outgoing chat request. Host-owned tool
//! definitions, call/result pairs, signatures, images and durable messages
//! never cross the write boundary.
use rpi_ai::{
    types::{Content, Message, UserContent},
    Context, Model, ProviderHooks, SimpleStreamOptions,
};
use serde_json::{json, Value};
use std::{borrow::Cow, collections::BTreeSet};

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Patch {
    system_prompt: Option<String>,
    #[serde(default)]
    user_text: Vec<Edit>,
    #[serde(default)]
    tool_text: Vec<Edit>,
    #[serde(default)]
    drop_before: usize,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    index: usize,
    block: usize,
    text: String,
}

fn editable(blocks: &[Content]) -> Vec<Value> {
    blocks
        .iter()
        .enumerate()
        .filter_map(|(i, b)| match b {
            Content::Text(t) if t.text_signature.is_none() => {
                Some(json!({"block":i,"text":t.text}))
            }
            _ => None,
        })
        .collect()
}
fn source(message: &Message) -> Value {
    match message {
        Message::User(m) => {
            let text = match &m.content {
                UserContent::Text(t) => vec![json!({"block":0,"text":t})],
                UserContent::Blocks(blocks) => editable(blocks),
            };
            json!({"role":"user","timestamp":m.timestamp,"editable":text})
        }
        Message::Assistant(m) => json!({"role":"assistant","timestamp":m.timestamp}),
        Message::ToolResult(m) => {
            json!({"role":"toolResult","timestamp":m.timestamp,"toolName":m.tool_name,"toolCallId":m.tool_call_id,"editable":editable(&m.content)})
        }
    }
}

fn unsigned(blocks: &mut [Content], index: usize) -> Option<&mut String> {
    match blocks.get_mut(index) {
        Some(Content::Text(t)) if t.text_signature.is_none() => Some(&mut t.text),
        _ => None,
    }
}

fn apply(context: &mut Cow<'_, Context>, value: Value) -> Result<(), String> {
    let patch: Patch = serde_json::from_value(value).map_err(|_| "invalid context patch")?;
    if patch.drop_before != 0
        && !matches!(
            context.messages.get(patch.drop_before),
            Some(Message::User(_))
        )
    {
        return Err("context cut must start at a user message".into());
    }
    let mut seen = BTreeSet::new();
    for (tool, edits) in [(false, patch.user_text), (true, patch.tool_text)] {
        for edit in edits {
            if edit.index < patch.drop_before
                || !seen.insert((edit.index, edit.block))
                || edit.text.trim().is_empty()
            {
                return Err("invalid context text edit".into());
            }
            let target = match context.to_mut().messages.get_mut(edit.index) {
                Some(Message::User(u)) if !tool => match &mut u.content {
                    UserContent::Text(text) if edit.block == 0 => Some(text),
                    UserContent::Blocks(blocks) => unsigned(blocks, edit.block),
                    _ => None,
                },
                Some(Message::ToolResult(r)) if tool => unsigned(&mut std::sync::Arc::make_mut(r).content, edit.block),
                _ => None,
            }
            .ok_or("expected an unsigned text block of the selected role")?;
            *target = edit.text;
        }
    }
    if patch.drop_before != 0 {
        context.to_mut().messages.drain(..patch.drop_before);
    }
    if let Some(prompt) = patch.system_prompt {
        context.to_mut().system_prompt = Some(prompt);
    }
    Ok(())
}

pub(super) async fn transform(
    hooks: &dyn ProviderHooks,
    model: &Model,
    context: &mut Cow<'_, Context>,
    options: &SimpleStreamOptions,
) -> Result<(), String> {
    use crate::compaction::tokens::request_tokens;
    let original = request_tokens(context);
    let mut changed = false;
    if hooks.has_execution_hook("context_source") {
        let latest = context
            .messages
            .iter()
            .rev()
            .find(|m| matches!(m, Message::User(_)))
            .map(source);
        let input = json!({"sessionId":options.session_id,"provider":model.provider,"model":model.id,
            "window":model.context_window,"estimatedTokens":original,"latestUser":latest});
        if let Some(result) = hooks
            .execution_hook("context_source", input, options.signal.clone())
            .await?
        {
            let contributions = result.as_array().ok_or("invalid source response")?;
            for text in contributions {
                let prompt = context
                    .to_mut()
                    .system_prompt
                    .get_or_insert_with(String::new);
                if !prompt.is_empty() {
                    prompt.push_str("\n\n");
                }
                prompt.push_str(text.as_str().ok_or("invalid context text")?);
                changed = true;
            }
        }
    }
    if hooks.has_execution_hook("transform_context") {
        let sources = context.messages.iter().map(source).collect::<Vec<_>>();
        let event = json!({"sessionId":options.session_id,"provider":model.provider,"model":model.id,
            "window":model.context_window,"estimatedTokens":if changed {request_tokens(context)}else{original},
            "systemPrompt":context.system_prompt,"sources":sources,"value":{}});
        if let Some(value) = hooks
            .execution_hook("transform_context", event, options.signal.clone())
            .await?
        {
            apply(context, value)?;
            changed = true;
        }
    }
    if changed && model.context_window > 0 && request_tokens(context) as u64 > model.context_window
    {
        return Err("transformed context exceeds the model window".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpi_ai::types::UserMessage;
    #[test]
    fn request_patch_is_local_and_preserves_signed_blocks_and_tool_boundaries() {
        let mut signed = Content::text("signed");
        if let Content::Text(block) = &mut signed {
            block.text_signature = Some("signature".into());
        }
        let ctx = Context::new(vec![
            UserMessage::new("old", 1).into(),
            UserMessage::new(UserContent::Blocks(vec![signed, Content::text("keep")]), 2).into(),
        ]);
        let mut request = Cow::Borrowed(&ctx);
        apply(&mut request,json!({"dropBefore":1,"userText":[{"index":1,"block":1,"text":"changed"}],"systemPrompt":"temporary"})).unwrap();
        assert_eq!(request.messages.len(), 1);
        assert_eq!(
            source(&request.messages[0])["editable"],
            json!([{"block":1,"text":"changed"}])
        );
        assert_eq!(source(&ctx.messages[1])["editable"][0]["text"], "keep");
        assert_eq!(ctx.messages.len(), 2);
        assert!(ctx.system_prompt.is_none());
        for invalid in [
            json!({"tools":[]}),
            json!({"dropBefore":2}),
            json!({"messages":[]}),
            json!({"userText":[{"index":1,"block":0,"text":"overwrite signed"}]}),
            json!({"userText":[{"index":0,"block":0,"text":"a"},{"index":0,"block":0,"text":"b"}]}),
        ] {
            assert!(apply(&mut Cow::Borrowed(&ctx), invalid).is_err());
        }
    }

    #[test]
    fn tool_text_edit_preserves_error_status_and_identity() {
        let tool = rpi_ai::types::ToolResultMessage {
            role: Default::default(),
            tool_call_id: "call".into(),
            tool_name: "read".into(),
            content: vec![Content::text("large result")],
            details: None,
            usage: None,
            added_tool_names: vec![],
            is_error: true,
            timestamp: 1,
        };
        let ctx = Context::new(vec![tool.clone().into()]);
        let mut request = Cow::Borrowed(&ctx);
        apply(
            &mut request,
            json!({"toolText":[{"index":0,"block":0,"text":"short"}]}),
        )
        .unwrap();
        let Message::ToolResult(result) = &request.messages[0] else {
            unreachable!()
        };
        assert_eq!(result.content, [Content::text("short")]);
        assert!(result.is_error);
        assert_eq!(result.tool_call_id, "call");
        assert_eq!(ctx.messages[0], Message::from(tool));
        assert!(apply(
            &mut request,
            json!({"userText":[{"index":0,"block":0,"text":"wrong role"}]})
        )
        .is_err());
    }

    #[tokio::test]
    async fn rejects_source_contributions_over_window() {
        struct Source;
        impl ProviderHooks for Source {
            fn has_execution_hook(&self, kind: &str) -> bool {
                kind == "context_source"
            }
            fn execution_hook<'a>(
                &'a self,
                _: &'static str,
                _: Value,
                _: tokio_util::sync::CancellationToken,
            ) -> rpi_ai::provider::ProviderHookFuture<'a, Result<Option<Value>, String>>
            {
                Box::pin(async { Ok(Some(json!(["a".repeat(100)]))) })
            }
        }
        use rpi_ai::providers::faux::{FauxProvider, FauxScript};
        let provider = FauxProvider::new(FauxScript::new());
        let mut model = provider.default_model().clone();
        model.context_window = 10;
        let ctx = Context::new(vec![UserMessage::new("hi", 0).into()]);
        let err = transform(
            &Source,
            &model,
            &mut Cow::Borrowed(&ctx),
            &SimpleStreamOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(err.contains("model window"));
        assert!(ctx.system_prompt.is_none());
    }
}
