//! An explicitly granted question tool for a named Host's existing mailbox.

use std::{collections::HashSet, sync::Arc, time::Duration};

use async_trait::async_trait;
use rpi_agent::{
    agent_tool::AgentTool,
    error::AgentError,
    types::{AgentToolResult, ToolExecutionMode, ToolResultPartial},
};
use rpi_ai::Tool;
use rpi_extensions::UiDialogMailbox;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

pub(super) fn tool(mailbox: UiDialogMailbox) -> Arc<dyn AgentTool> {
    Arc::new(QuestionTool {
        mailbox,
        schema: Tool {
            name: "ask_user".into(),
            description: "Ask the attached client one question. Supply choices for a selector or omit them for text input.".into(),
            parameters: json!({"type":"object","required":["question"],"properties":{
                "question":{"type":"string","minLength":1,"maxLength":4096},
                "options":{"type":"array","maxItems":6,"items":{"type":"string","maxLength":256}},
                "allowMultiple":{"type":"boolean"},"allowFreeform":{"type":"boolean"},
                "allowComment":{"type":"boolean"},"timeout":{"type":"integer","minimum":1,"maximum":3600}
            }}).into(),
            constrained_sampling: None,
        },
    })
}

struct QuestionTool {
    mailbox: UiDialogMailbox,
    schema: Tool,
}

struct Pending<'a> {
    mailbox: &'a UiDialogMailbox,
    id: String,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let _ = self.mailbox.cancel(&self.id);
        let _ = self.mailbox.forget(&self.id);
    }
}

#[async_trait]
impl AgentTool for QuestionTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }
    fn label(&self) -> &str {
        "ask_user"
    }
    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Sequential
    }

    async fn execute(
        &self,
        call: &str,
        input: Value,
        signal: CancellationToken,
        _: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let question = input["question"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty() && text.len() <= 4096)
            .ok_or_else(|| AgentError::Validation("Provide a nonempty question".into()))?;
        let choices = input
            .get("options")
            .map(|options| {
                let options = options
                    .as_array()
                    .filter(|values| values.len() <= 6)
                    .ok_or_else(|| AgentError::Validation("Use up to six choices".into()))?;
                let mut seen = HashSet::new();
                options
                    .iter()
                    .map(|option| {
                        option
                            .as_str()
                            .map(str::trim)
                            .filter(|item| {
                                !item.is_empty() && item.len() <= 256 && seen.insert(*item)
                            })
                            .ok_or_else(|| {
                                AgentError::Validation(
                                    "Choices must be unique nonempty strings".into(),
                                )
                            })
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        let multiple = !choices.is_empty() && input["allowMultiple"] == true;
        let freeform = choices.is_empty() || input["allowFreeform"].as_bool().unwrap_or(true);
        let comment = input["allowComment"] == true;
        let timeout = input["timeout"].as_u64().map(|value| value.clamp(1, 3600));
        let id = uuid::Uuid::new_v4().to_string();
        self.mailbox.handle(json!({"op":"open","requestId":id,"toolCallId":call,"ui":{
            "kind": if choices.is_empty() {"input"} else {"selector"}, "question":question,
            "options":choices,"allowMultiple":multiple,"allowFreeform":freeform,"allowComment":comment,"timeout":timeout,
        }})).map_err(AgentError::Tool)?;
        let pending = Pending {
            mailbox: &self.mailbox,
            id,
        };
        let result = async {
            loop {
                let reply = pending
                    .mailbox
                    .poll(&pending.id)
                    .map_err(AgentError::Tool)?;
                match reply["status"].as_str() {
                    Some("pending") => tokio::time::sleep(Duration::from_millis(50)).await,
                    Some("answered") => {
                        return validate_answer(
                            reply["answer"].clone(),
                            &choices,
                            multiple,
                            freeform,
                            comment,
                        )
                    }
                    _ => return Err(AgentError::Tool("Question cancelled".into())),
                }
            }
        };
        let timeout = async {
            match timeout {
                Some(seconds) => tokio::time::sleep(Duration::from_secs(seconds)).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            _ = signal.cancelled() => Err(AgentError::Tool("Question cancelled".into())),
            _ = timeout => Err(AgentError::Tool("Question timed out".into())),
            answer = result => answer.map(|answer| AgentToolResult::text(answer.to_string())),
        }
    }
}

fn validate_answer(
    answer: Value,
    choices: &[&str],
    multiple: bool,
    freeform: bool,
    comment: bool,
) -> Result<Value, AgentError> {
    let invalid = || AgentError::Tool("Invalid question answer".into());
    let values = answer["values"]
        .as_array()
        .filter(|values| !values.is_empty() && values.len() <= 6 && (multiple || values.len() == 1))
        .ok_or_else(invalid)?;
    let mut seen = HashSet::new();
    for value in values {
        value
            .as_str()
            .filter(|value| !value.trim().is_empty() && value.len() <= 65_536)
            .filter(|value| (freeform || choices.contains(value)) && seen.insert(*value))
            .ok_or_else(invalid)?;
    }
    let mut result = json!({"values":values});
    if let Some(text) = answer.get("text") {
        let text = text
            .as_str()
            .filter(|text| text.len() <= 65_536)
            .ok_or_else(invalid)?;
        if (choices.is_empty() && values[0] == text) || comment {
            result["text"] = json!(text);
        } else {
            return Err(invalid());
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn explicitly_bound_tool_delivers_question_and_removes_answered_request() {
        let mailbox = UiDialogMailbox::new();
        mailbox.attach();
        let tool = tool(mailbox.clone());
        let worker = tokio::spawn(async move {
            tool.execute(
                "tool-call",
                json!({"question":"Pick an option","options":["first","second"],"allowFreeform":false}),
                CancellationToken::new(),
                Arc::new(|_| {}),
            ).await
        });
        let request = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let Some(request) = mailbox.take_pending() {
                    break request;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(request.ui["kind"], "selector");
        assert_eq!(request.ui["question"], "Pick an option");
        mailbox
            .respond(&request.request_id, json!({"values":["second"]}))
            .unwrap();
        assert!(worker.await.unwrap().is_ok());
        assert!(mailbox.poll(&request.request_id).is_err());
    }

    #[test]
    fn rejects_unoffered_and_duplicate_choices() {
        let choices = ["one", "two"];
        assert!(
            validate_answer(json!({"values":["three"]}), &choices, false, false, false).is_err()
        );
        assert!(validate_answer(
            json!({"values":["one","one"]}),
            &choices,
            true,
            false,
            false
        )
        .is_err());
    }
}
