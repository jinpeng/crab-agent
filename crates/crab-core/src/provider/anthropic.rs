use super::ProviderError;
use crate::stream::StreamEvent;
use crate::types::{ContentBlock, Message, Role, StopReason};
use serde_json::{Value, json};

pub(super) fn request_body(model: &str, messages: &[Message], tools: &[Value]) -> Value {
    // Internal blocks already use the Messages wire format. Synthetic argument
    // errors belong to the assistant and cannot be sent as user tool results.
    let history: Vec<_> = messages.iter().filter_map(|m| {
        let mut blocks = Vec::new();
        for block in &m.content {
            match block {
                ContentBlock::Text { text } if text.is_empty() => continue,
                ContentBlock::ToolResult { tool_use_id, content, .. } if m.role == Role::Assistant =>
                    blocks.push(json!({"type":"text", "text":format!("[tool call {tool_use_id}] {content}")})),
                _ => blocks.push(json!(block)),
            }
        }
        blocks.sort_by_key(|b| b["type"] != "tool_result");
        (!blocks.is_empty()).then(|| json!({"role":m.role,"content":blocks}))
    }).collect();
    let mut body = json!({"model":model,"messages":history,"max_tokens":8192,"stream":true});
    if !tools.is_empty() {
        body["tools"] = tools
            .iter()
            .map(|schema| {
                let mut tool = json!({"name":schema["name"],"input_schema":schema["parameters"]});
                if let Some(description) = schema.get("description") {
                    tool["description"] = description.clone();
                }
                tool
            })
            .collect();
    }
    body
}

#[derive(Default)]
pub(super) struct Decoder {
    // message_delta contains cumulative counts and may omit the input fields.
    usage: Option<[u32; 4]>,
    stop: Option<StopReason>,
    // Blocks are sequential. Keep the initial input as a fallback for tools
    // with no arguments, which can have no input_json_delta at all.
    tool: Option<(usize, Option<Value>)>,
}

fn invalid(message: impl ToString) -> ProviderError {
    ProviderError::Api {
        status: 200,
        body: format!("Anthropic stream: {}", message.to_string()),
    }
}

impl Decoder {
    fn update_usage(&mut self, usage: &Value) {
        if !usage.is_object() {
            return;
        }
        let counts = self.usage.get_or_insert([0; 4]);
        for (count, key) in counts.iter_mut().zip([
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
        ]) {
            if let Some(n) = usage[key].as_u64() {
                *count = n as u32;
            }
        }
    }

    pub(super) fn parse(&mut self, data: &str) -> Result<Vec<StreamEvent>, ProviderError> {
        use StreamEvent::*;
        let event: Value = serde_json::from_str(data).map_err(invalid)?;
        let mut out = Vec::new();
        let index = || {
            event["index"]
                .as_u64()
                .map(|n| n as usize)
                .ok_or_else(|| invalid("missing block index"))
        };
        let delta = &event["delta"];
        match event["type"].as_str() {
            Some("message_start") => self.update_usage(&event["message"]["usage"]),
            Some("content_block_start") => {
                let block = &event["content_block"];
                if block["type"] == "tool_use" {
                    let index = index()?;
                    self.tool = Some((
                        index,
                        Some(block.get("input").cloned().unwrap_or_else(|| json!({}))),
                    ));
                    out.push(ToolUseStart {
                        index,
                        id: block["id"]
                            .as_str()
                            .ok_or_else(|| invalid("missing tool id"))?
                            .into(),
                        name: block["name"]
                            .as_str()
                            .ok_or_else(|| invalid("missing tool name"))?
                            .into(),
                    });
                } else if block["type"] == "text"
                    && let Some(text) = block["text"].as_str().filter(|t| !t.is_empty())
                {
                    out.push(TextDelta(text.into()));
                }
            }
            Some("content_block_delta") => match delta["type"].as_str() {
                Some("text_delta") => out.push(TextDelta(
                    delta["text"]
                        .as_str()
                        .ok_or_else(|| invalid("missing text"))?
                        .into(),
                )),
                Some("input_json_delta") => {
                    let index = index()?;
                    let (_, fallback) = self
                        .tool
                        .as_mut()
                        .filter(|(i, _)| *i == index)
                        .ok_or_else(|| invalid("unexpected tool delta"))?;
                    let fragment = delta["partial_json"]
                        .as_str()
                        .ok_or_else(|| invalid("missing partial_json"))?;
                    if !fragment.is_empty() {
                        *fallback = None;
                        out.push(ToolInputDelta {
                            index,
                            json_fragment: fragment.into(),
                        });
                    }
                }
                _ => {}
            },
            Some("content_block_stop") => {
                if let Some((i, fallback)) = self.tool.take() {
                    if i != index()? {
                        return Err(invalid("unexpected tool stop"));
                    }
                    if let Some(input) = fallback {
                        out.push(ToolInputDelta {
                            index: i,
                            json_fragment: input.to_string(),
                        });
                    }
                    out.push(ToolUseEnd { index: i });
                }
            }
            Some("message_delta") => {
                self.update_usage(&event["usage"]);
                if let Some(reason) = delta["stop_reason"].as_str() {
                    self.stop = Some(match reason {
                        "tool_use" => StopReason::ToolUse,
                        "max_tokens" | "model_context_window_exceeded" => StopReason::MaxTokens,
                        "end_turn" | "stop_sequence" | "refusal" => StopReason::EndTurn,
                        _ => StopReason::Error,
                    });
                }
            }
            Some("message_stop") => {
                if let Some(
                    [
                        input,
                        completion_tokens,
                        cache_read_tokens,
                        cache_write_tokens,
                    ],
                ) = self.usage
                {
                    out.push(Usage {
                        prompt_tokens: input
                            .saturating_add(cache_read_tokens)
                            .saturating_add(cache_write_tokens),
                        completion_tokens,
                        cache_read_tokens,
                        cache_write_tokens,
                    });
                }
                let reason = self
                    .stop
                    .filter(|_| self.tool.is_none())
                    .unwrap_or(StopReason::Error);
                out.push(StreamEnd { reason });
            }
            Some("error") => return Err(invalid(&event["error"])),
            _ => {} // ping and future event types
        }
        Ok(out)
    }
}
