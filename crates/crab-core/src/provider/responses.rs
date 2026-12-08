use crate::provider::ProviderError;
use crate::stream::StreamEvent;
use crate::types::{Message, StopReason};

/// Build an OpenAI Responses API request. Unlike Chat Completions, Responses
/// uses `input`, flat function tool schemas, and top-level function call items.
pub fn request_body(
    model: &str,
    messages: &[Message],
    tools: &[serde_json::Value],
) -> serde_json::Value {
    let input: Vec<serde_json::Value> = messages.iter().flat_map(messages_to_input).collect();
    let mut body = serde_json::json!({
        "model": model,
        "input": input,
        "stream": true,
    });
    if !tools.is_empty() {
        body["tools"] = serde_json::Value::Array(
            tools
                .iter()
                .map(|schema| {
                    let mut tool = schema.clone();
                    tool["type"] = serde_json::Value::String("function".into());
                    tool
                })
                .collect(),
        );
    }
    body
}

/// Map internal history to Responses input items. Function calls and their
/// results are top-level items and use `call_id`, not Chat Completions roles.
fn messages_to_input(m: &Message) -> Vec<serde_json::Value> {
    use crate::types::{ContentBlock, Role};

    let role = match m.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    let mut text = String::new();
    let mut calls = Vec::new();
    let mut results = Vec::new();

    for block in &m.content {
        match block {
            ContentBlock::Text { text: t } => text.push_str(t),
            ContentBlock::ToolUse { id, name, input } => {
                calls.push(serde_json::json!({
                    "type": "function_call",
                    "call_id": id,
                    "name": name,
                    "arguments": input.to_string(),
                }));
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                if m.role == Role::Assistant {
                    // Malformed tool arguments are represented internally as an
                    // assistant ToolResult. Keep the retry hint in assistant text;
                    // a function_call_output without a preceding call is invalid.
                    text.push_str(&format!(
                        "\n[tool call {tool_use_id}{}]: {content}",
                        if *is_error { " failed" } else { " returned" }
                    ));
                } else {
                    results.push(serde_json::json!({
                        "type": "function_call_output",
                        "call_id": tool_use_id,
                        "output": content,
                    }));
                }
            }
        }
    }

    let mut out = Vec::new();
    if !text.is_empty() || (calls.is_empty() && results.is_empty() && !m.content.is_empty()) {
        out.push(serde_json::json!({ "role": role, "content": text }));
    }
    out.extend(calls);
    out.extend(results);
    out
}

/// Parse one Responses SSE data payload into the provider-neutral stream.
/// Unknown event types (created, content_part, annotations, etc.) are ignored.
pub fn parse_chunk(data: &str) -> Result<Vec<StreamEvent>, ProviderError> {
    let data = data.trim();
    if data.is_empty() || data == "[DONE]" {
        return Ok(Vec::new());
    }
    let v: serde_json::Value = serde_json::from_str(data)
        .map_err(|e| ProviderError::Network(format!("bad Responses SSE json: {e}: {data}")))?;
    let mut out = Vec::new();

    match v["type"].as_str() {
        Some("response.output_text.delta") => {
            if let Some(delta) = v["delta"].as_str()
                && !delta.is_empty()
            {
                out.push(StreamEvent::TextDelta(delta.to_string()));
            }
        }
        Some("response.output_item.added") if v["item"]["type"] == "function_call" => {
            let item = &v["item"];
            if let (Some(id), Some(name)) = (
                item["call_id"].as_str().or_else(|| item["id"].as_str()),
                item["name"].as_str(),
            ) {
                out.push(StreamEvent::ToolUseStart {
                    index: output_index(&v),
                    id: id.to_string(),
                    name: name.to_string(),
                });
                // Some compatible servers put all arguments in the added item
                // and do not emit argument delta events.
                if let Some(arguments) = item["arguments"].as_str()
                    && !arguments.is_empty()
                {
                    out.push(StreamEvent::ToolInputDelta {
                        index: output_index(&v),
                        json_fragment: arguments.to_string(),
                    });
                }
            }
        }
        Some("response.function_call_arguments.delta") => {
            if let Some(delta) = v["delta"].as_str()
                && !delta.is_empty()
            {
                out.push(StreamEvent::ToolInputDelta {
                    index: output_index(&v),
                    json_fragment: delta.to_string(),
                });
            }
        }
        Some("response.function_call_arguments.done") => {
            out.push(StreamEvent::ToolUseEnd {
                index: output_index(&v),
            });
        }
        Some("response.output_item.done") if v["item"]["type"] == "function_call" => {
            out.push(StreamEvent::ToolUseEnd {
                index: output_index(&v),
            });
        }
        Some("response.completed") => {
            push_usage(&v["response"]["usage"], &mut out);
            out.push(StreamEvent::StreamEnd {
                reason: StopReason::EndTurn,
            });
        }
        Some("response.incomplete") => {
            push_usage(&v["response"]["usage"], &mut out);
            let reason = if v["response"]["incomplete_details"]["reason"] == "max_output_tokens" {
                StopReason::MaxTokens
            } else {
                StopReason::Error
            };
            out.push(StreamEvent::StreamEnd { reason });
        }
        Some("response.failed") | Some("error") => {
            out.push(StreamEvent::StreamEnd {
                reason: StopReason::Error,
            });
        }
        _ => {}
    }

    Ok(out)
}

fn output_index(v: &serde_json::Value) -> usize {
    v["output_index"].as_u64().unwrap_or(0) as usize
}

fn push_usage(usage: &serde_json::Value, out: &mut Vec<StreamEvent>) {
    if usage.is_null() {
        return;
    }
    out.push(StreamEvent::Usage {
        prompt_tokens: usage["input_tokens"].as_u64().unwrap_or(0) as u32,
        completion_tokens: usage["output_tokens"].as_u64().unwrap_or(0) as u32,
        cache_read_tokens: usage["input_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap_or(0) as u32,
        // Responses does not separately report cache writes.
        cache_write_tokens: 0,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ContentBlock, Role};

    #[test]
    fn request_uses_responses_shape() {
        let messages = vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: "hi".into() }],
        }];
        let tools = vec![serde_json::json!({
            "name": "read", "description": "Read a file",
            "parameters": {"type": "object"}
        })];
        let body = request_body("gpt-test", &messages, &tools);
        assert_eq!(body["model"], "gpt-test");
        assert_eq!(body["input"][0]["role"], "user");
        assert_eq!(body["input"][0]["content"], "hi");
        assert_eq!(body["stream"], true);
        assert!(body.get("messages").is_none());
        assert!(body.get("stream_options").is_none());
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["name"], "read");
        assert!(body["tools"][0].get("function").is_none());
    }

    #[test]
    fn tool_history_uses_function_call_items() {
        let messages = [
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "call_1".into(),
                    name: "read".into(),
                    input: serde_json::json!({"path": "a.rs"}),
                }],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_1".into(),
                    content: "contents".into(),
                    is_error: false,
                }],
            },
        ];
        let input: Vec<_> = messages.iter().flat_map(messages_to_input).collect();
        assert_eq!(input[0]["type"], "function_call");
        assert_eq!(input[0]["call_id"], "call_1");
        assert_eq!(input[0]["arguments"], r#"{"path":"a.rs"}"#);
        assert_eq!(input[1]["type"], "function_call_output");
        assert_eq!(input[1]["call_id"], "call_1");
        assert_eq!(input[1]["output"], "contents");
    }

    #[test]
    fn parses_text_tool_calls_and_usage() {
        let text = parse_chunk(
            r#"{"type":"response.output_text.delta","output_index":0,"delta":"hello"}"#,
        )
        .unwrap();
        assert_eq!(text, vec![StreamEvent::TextDelta("hello".into())]);

        let start = parse_chunk(
            r#"{"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read","arguments":""}}"#,
        )
        .unwrap();
        assert_eq!(
            start,
            vec![StreamEvent::ToolUseStart {
                index: 2,
                id: "call_1".into(),
                name: "read".into(),
            }]
        );
        let delta = parse_chunk(
            r#"{"type":"response.function_call_arguments.delta","output_index":2,"delta":"{\"path\":\"a.rs\"}"}"#,
        )
        .unwrap();
        assert_eq!(
            delta,
            vec![StreamEvent::ToolInputDelta {
                index: 2,
                json_fragment: r#"{"path":"a.rs"}"#.into(),
            }]
        );

        let done = parse_chunk(
            r#"{"type":"response.completed","response":{"status":"completed","output":[],"usage":{"input_tokens":10,"output_tokens":4,"input_tokens_details":{"cached_tokens":3}}}}"#,
        )
        .unwrap();
        assert_eq!(
            done,
            vec![
                StreamEvent::Usage {
                    prompt_tokens: 10,
                    completion_tokens: 4,
                    cache_read_tokens: 3,
                    cache_write_tokens: 0,
                },
                StreamEvent::StreamEnd {
                    reason: StopReason::EndTurn,
                },
            ]
        );
    }

    #[test]
    fn parses_incomplete_and_failed_states() {
        let incomplete = parse_chunk(
            r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
        )
        .unwrap();
        assert!(matches!(
            incomplete.last(),
            Some(StreamEvent::StreamEnd {
                reason: StopReason::MaxTokens
            })
        ));
        let failed = parse_chunk(r#"{"type":"response.failed","response":{}}"#).unwrap();
        assert_eq!(
            failed,
            vec![StreamEvent::StreamEnd {
                reason: StopReason::Error,
            }]
        );
    }

    #[test]
    fn ignores_unrelated_events_and_rejects_bad_json() {
        assert!(
            parse_chunk(r#"{"type":"response.created","response":{}}"#)
                .unwrap()
                .is_empty()
        );
        assert!(parse_chunk("{bad json").is_err());
    }
}
