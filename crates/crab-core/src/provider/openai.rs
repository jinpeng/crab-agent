use crate::provider::sse::parse_chunk;
use crate::provider::{Provider, ProviderError, anthropic, auth::Credentials, responses};
use crate::stream::{StreamAccumulator, StreamEvent};
use crate::types::{AssistantTurn, Message, StopReason};
use async_trait::async_trait;
use eventsource_stream::Eventsource;
use futures::StreamExt;
use serde::Deserialize;

/// Wire protocol used by the streaming HTTP provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiApi {
    #[default]
    ChatCompletions,
    Responses,
    #[serde(alias = "messages")]
    AnthropicMessages,
}

impl std::str::FromStr for OpenAiApi {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "chat_completions" => Ok(Self::ChatCompletions),
            "responses" => Ok(Self::Responses),
            "anthropic_messages" | "messages" => Ok(Self::AnthropicMessages),
            _ => Err(format!(
                "invalid API protocol '{s}': expected 'chat_completions', 'responses' or 'anthropic_messages'"
            )),
        }
    }
}

impl OpenAiApi {
    /// Shared with MCP admission so the budget includes protocol wrappers.
    pub(crate) fn wire_tool(self, schema: &serde_json::Value) -> serde_json::Value {
        use serde_json::json;
        match self {
            Self::ChatCompletions => json!({"type":"function","function":schema}),
            Self::Responses => {
                let mut tool = schema.clone();
                tool["type"] = json!("function");
                tool
            }
            Self::AnthropicMessages => {
                let mut tool = json!({"name":schema["name"],"input_schema":schema["parameters"]});
                if let Some(description) = schema.get("description") {
                    tool["description"] = description.clone();
                }
                tool
            }
        }
    }

    pub(crate) fn defaults(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::AnthropicMessages => (
                "anthropic",
                "https://api.anthropic.com/v1",
                "claude-sonnet-4-6",
            ),
            _ => ("openai", "https://api.openai.com/v1", "gpt-4o-mini"),
        }
    }

    pub(crate) fn env(self, get: &dyn Fn(&str) -> Option<String>, field: &str) -> Option<String> {
        let prefix = if self == Self::AnthropicMessages {
            "ANTHROPIC"
        } else {
            "OPENAI"
        };
        get(&format!("CRAB_{field}")).or_else(|| get(&format!("{prefix}_{field}")))
    }
}

pub struct OpenAiProvider {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
    api: OpenAiApi,
    max_retries: u32,
}

impl OpenAiProvider {
    pub fn resolve() -> Result<Self, ProviderError> {
        if std::env::var("CRAB_API").is_ok() {
            let r = crate::config::resolve_credentials(&Default::default(), None, &|key| {
                std::env::var(key).ok()
            })?;
            return Ok(Self::new(r.base_url, r.api_key, r.model).with_api(r.api));
        }
        let c = Credentials::resolve()?;
        Ok(Self::new(c.base_url, c.api_key, c.model))
    }

    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            client: reqwest::Client::new(),
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            api: OpenAiApi::ChatCompletions,
            max_retries: 3,
        }
    }

    pub fn with_max_retries(mut self, n: u32) -> Self {
        self.max_retries = n;
        self
    }

    pub fn with_api(mut self, api: OpenAiApi) -> Self {
        self.api = api;
        self
    }

    fn request_body(&self, messages: &[Message], tools: &[serde_json::Value]) -> serde_json::Value {
        if self.api == OpenAiApi::AnthropicMessages {
            return anthropic::request_body(&self.model, messages, tools);
        }
        if self.api == OpenAiApi::Responses {
            return responses::request_body(&self.model, messages, tools);
        }

        let msgs: Vec<serde_json::Value> = messages.iter().flat_map(messages_to_openai).collect();
        let mut body = serde_json::json!({
            "model": self.model,
            "messages": msgs,
            "stream": true,
            // 不请求这个字段时多数兼容端点（Kimi 等）在流式响应里不返回
            // usage，token 计数与费用会全部落空；DeepSeek 不请求也返回。
            "stream_options": { "include_usage": true },
        });
        if !tools.is_empty() {
            // OpenAI tool schema: {"type":"function","function":{...}}.
            body["tools"] =
                serde_json::Value::Array(tools.iter().map(|s| self.api.wire_tool(s)).collect());
        }
        body
    }
}

/// Map an internal Message to one-or-more OpenAI chat messages. A user message with
/// several tool_results expands to several `role:tool` messages (OpenAI protocol).
fn messages_to_openai(m: &Message) -> Vec<serde_json::Value> {
    use crate::types::{ContentBlock, Role};
    let role = match m.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    let mut out = Vec::new();
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    for b in &m.content {
        match b {
            ContentBlock::Text { text: t } => text.push_str(t),
            ContentBlock::ToolUse { id, name, input } => {
                tool_calls.push(serde_json::json!({
                    "id": id, "type": "function",
                    "function": { "name": name, "arguments": input.to_string() }
                }));
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                if role == "assistant" {
                    // A ToolResult inside an ASSISTANT message (malformed tool
                    // args, synthesized earlier as a retry hint) must never
                    // become a bare role:"tool" message — the protocol requires
                    // tool messages to answer a preceding assistant tool_calls.
                    // Render it as assistant text so the model still sees the
                    // failure and can retry.
                    text.push_str(&format!(
                        "\n[tool call {tool_use_id}{}]: {content}",
                        if *is_error { " failed" } else { " returned" }
                    ));
                } else {
                    out.push(serde_json::json!({
                        "role": "tool", "tool_call_id": tool_use_id, "content": content
                    }));
                }
            }
        }
    }

    if !text.is_empty() || !tool_calls.is_empty() || (out.is_empty() && !m.content.is_empty()) {
        let mut msg = serde_json::json!({ "role": role });
        if !text.is_empty() {
            msg["content"] = serde_json::Value::String(text);
        }
        if !tool_calls.is_empty() {
            msg["tool_calls"] = serde_json::Value::Array(tool_calls);
        }
        if msg.get("content").is_none() && msg.get("tool_calls").is_none() {
            msg["content"] = serde_json::Value::String(String::new());
        }
        out.insert(0, msg);
    }
    out
}

/// Test seam: messages_to_openai is module-private but the protocol
/// guarantees it provides are agent-level invariants.
#[cfg(test)]
pub(crate) fn messages_to_openai_for_test(m: &crate::types::Message) -> Vec<serde_json::Value> {
    messages_to_openai(m)
}

#[async_trait]
impl Provider for OpenAiProvider {
    async fn complete(
        &self,
        messages: &[Message],
        tools: &[serde_json::Value],
        on_event: Option<&tokio::sync::broadcast::Sender<StreamEvent>>,
    ) -> Result<AssistantTurn, ProviderError> {
        self.complete_with_system(messages, false, tools, on_event)
            .await
    }

    async fn complete_with_system(
        &self,
        messages: &[Message],
        system_prepended: bool,
        tools: &[serde_json::Value],
        on_event: Option<&tokio::sync::broadcast::Sender<StreamEvent>>,
    ) -> Result<AssistantTurn, ProviderError> {
        let body = if self.api == OpenAiApi::AnthropicMessages
            && system_prepended
            && let Some((system, history)) = messages.split_first()
        {
            let mut body = self.request_body(history, tools);
            body["system"] = serde_json::json!(system.content);
            body
        } else {
            self.request_body(messages, tools)
        };
        let mut attempt = 0u32;
        loop {
            match self.complete_once(&body, on_event).await {
                Ok(t) => return Ok(t),
                Err(ProviderError::Api { status, body }) if status == 429 || status >= 500 => {
                    attempt += 1;
                    if attempt > self.max_retries {
                        return Err(ProviderError::Retryable(format!(
                            "gave up after {} attempts: {} {}",
                            self.max_retries, status, body
                        )));
                    }
                    tokio::time::sleep(backoff(attempt)).await;
                }
                Err(ProviderError::Network(e)) => {
                    // Connection failed before any content was produced: safe to retry.
                    attempt += 1;
                    if attempt > self.max_retries {
                        return Err(ProviderError::Retryable(format!("gave up: {e}")));
                    }
                    tokio::time::sleep(backoff(attempt)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn label(&self) -> &str {
        match self.api {
            OpenAiApi::ChatCompletions => "openai-compatible",
            OpenAiApi::Responses => "openai-responses",
            OpenAiApi::AnthropicMessages => "anthropic-messages",
        }
    }

    fn model(&self) -> &str {
        &self.model
    }
}

fn backoff(attempt: u32) -> std::time::Duration {
    std::time::Duration::from_millis(100 * 2u64.pow(attempt.saturating_sub(1)))
}

impl OpenAiProvider {
    /// One attempt. Streaming errors return an interrupted turn (Ok), NOT Err — so the
    /// retry loop above never retries once content has started (Q13).
    async fn complete_once(
        &self,
        body: &serde_json::Value,
        on_event: Option<&tokio::sync::broadcast::Sender<StreamEvent>>,
    ) -> Result<AssistantTurn, ProviderError> {
        let path = match self.api {
            OpenAiApi::ChatCompletions => "chat/completions",
            OpenAiApi::Responses => "responses",
            OpenAiApi::AnthropicMessages => "messages",
        };
        let url = format!("{}/{path}", self.base_url.trim_end_matches('/'));
        let request = self.client.post(&url);
        let request = if self.api == OpenAiApi::AnthropicMessages {
            request
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", "2023-06-01")
        } else {
            request.bearer_auth(&self.api_key)
        };
        let resp = request
            .json(body)
            .send()
            .await
            .map_err(|e| ProviderError::Network(format!("send: {e}")))?;

        let status = resp.status();
        if !status.is_success() {
            let mut body = resp.text().await.unwrap_or_default();
            // Schema-size rejections (e.g. Moonshot's tools schema cap, usually
            // caused by MCP servers shipping oversized tool schemas) get an
            // actionable hint instead of a bare provider message.
            if status.as_u16() == 400
                && body.contains("schema")
                && body.contains("maximum allowed size")
            {
                body.push_str(
                    "\n\n[crab] hint: the combined tool schemas exceed this provider's limit. \
                     Set `mcp_allowlist` on the provider profile in ~/.crab/config.toml to \
                     exclude MCP servers with large tool schemas.",
                );
            }
            return Err(ProviderError::Api {
                status: status.as_u16(),
                body,
            });
        }

        let mut acc = StreamAccumulator::new();
        let mut claude = anthropic::Decoder::default();
        let mut saw_tool_use = false;
        let mut stream = resp.bytes_stream().eventsource();
        while let Some(ev) = stream.next().await {
            match ev {
                Ok(event) => {
                    let events = match self.api {
                        OpenAiApi::ChatCompletions => parse_chunk(&event.data),
                        OpenAiApi::AnthropicMessages => claude.parse(&event.data),
                        OpenAiApi::Responses => responses::parse_chunk(&event.data),
                    }?;
                    for mut se in events {
                        if matches!(se, StreamEvent::ToolUseStart { .. }) {
                            saw_tool_use = true;
                        }
                        // Responses' terminal event carries only status, not a
                        // Chat Completions-style finish_reason. A completed
                        // response that emitted calls must continue the tool loop.
                        if self.api == OpenAiApi::Responses
                            && saw_tool_use
                            && matches!(
                                se,
                                StreamEvent::StreamEnd {
                                    reason: StopReason::EndTurn
                                }
                            )
                        {
                            se = StreamEvent::StreamEnd {
                                reason: StopReason::ToolUse,
                            };
                        }
                        let is_end = matches!(se, StreamEvent::StreamEnd { .. });
                        // Live-push each event before accumulating (P-A side channel).
                        if let Some(tx) = on_event {
                            let _ = tx.send(se.clone());
                        }
                        acc.push(se);
                        if is_end {
                            return Ok(acc.finish()); // terminal event reached: stop consuming the stream
                        }
                    }
                }
                Err(_) => {
                    // Stream broke mid-way: keep partial content, end with Error (no retry, Q13).
                    acc.push(StreamEvent::StreamEnd {
                        reason: StopReason::Error,
                    });
                    let mut t = acc.finish();
                    t.interrupted = true;
                    return Ok(t);
                }
            }
        }
        if self.api == OpenAiApi::AnthropicMessages {
            // EOF before message_stop must never dispatch partial tool calls.
            acc.push(StreamEvent::StreamEnd {
                reason: StopReason::Error,
            });
        }
        Ok(acc.finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Provider;
    use crate::types::{ContentBlock, Message, Role, StopReason};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    pub(crate) fn user(t: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: t.into() }],
        }
    }

    #[test]
    fn assistant_tool_result_renders_as_text_not_naked_tool_role() {
        // Malformed tool args produce a ToolResult INSIDE the assistant message
        // (StreamAccumulator's retry hint). Mapping that to a bare role:"tool"
        // message breaks the OpenAI/DeepSeek protocol on the next request:
        // "Messages with role 'tool' must be a response to a preceding message
        // with 'tool_calls'".
        let m = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "c1".into(),
                content: "invalid tool arguments JSON".into(),
                is_error: true,
            }],
        };
        let out = messages_to_openai(&m);
        assert_eq!(
            out.len(),
            1,
            "one assistant message, no naked role:tool: {out:?}"
        );
        assert_eq!(out[0]["role"], "assistant");
        assert!(
            out[0]["content"]
                .as_str()
                .unwrap()
                .contains("invalid tool arguments"),
            "error detail preserved for the model to retry: {out:?}"
        );
    }

    #[test]
    fn empty_user_message_is_dropped() {
        let m = Message {
            role: Role::User,
            content: vec![],
        };
        assert!(
            messages_to_openai(&m).is_empty(),
            "empty messages add noise"
        );
    }

    #[tokio::test]
    async fn complete_assembles_streamed_text() {
        let server = MockServer::start().await;
        let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let p = OpenAiProvider::new(server.uri(), "sk-test", "gpt-4o-mini");
        let turn = p.complete(&[user("hey")], &[], None).await.unwrap();
        assert_eq!(turn.stop_reason, StopReason::EndTurn);
        match &turn.message.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "hi"),
            other => panic!("expected text, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use crate::provider::{Provider, ProviderError};
    use crate::types::{ContentBlock, Message, Role, StopReason};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    fn user(t: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: t.into() }],
        }
    }

    const OK_SSE: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

    struct Flaky {
        n: Arc<AtomicUsize>,
        fail_times: usize,
    }
    impl Respond for Flaky {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let i = self.n.fetch_add(1, Ordering::SeqCst);
            if i < self.fail_times {
                ResponseTemplate::new(429).set_body_string("rate limited")
            } else {
                ResponseTemplate::new(200)
                    .set_body_string(OK_SSE)
                    .insert_header("content-type", "text/event-stream")
            }
        }
    }

    #[tokio::test]
    async fn retries_429_then_succeeds() {
        let server = MockServer::start().await;
        let n = Arc::new(AtomicUsize::new(0));
        Mock::given(method("POST"))
            .respond_with(Flaky {
                n: n.clone(),
                fail_times: 2,
            })
            .mount(&server)
            .await;
        let p = OpenAiProvider::new(server.uri(), "k", "m").with_max_retries(3);
        let turn = p.complete(&[user("x")], &[], None).await.unwrap();
        assert_eq!(turn.stop_reason, StopReason::EndTurn);
        assert_eq!(n.load(Ordering::SeqCst), 3); // 2 fail + 1 ok
    }

    #[tokio::test]
    async fn gives_up_after_max_retries() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).set_body_string("rl"))
            .mount(&server)
            .await;
        let p = OpenAiProvider::new(server.uri(), "k", "m").with_max_retries(2);
        let r = p.complete(&[user("x")], &[], None).await;
        assert!(matches!(
            r,
            Err(ProviderError::Retryable(_)) | Err(ProviderError::Api { .. })
        ));
    }

    struct CountThenStream {
        n: Arc<AtomicUsize>,
    }
    impl Respond for CountThenStream {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            self.n.fetch_add(1, Ordering::SeqCst);
            // 200 + partial content, then stream ends without [DONE] (no error, just EOF)
            ResponseTemplate::new(200)
                .set_body_string("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n")
                .insert_header("content-type", "text/event-stream")
        }
    }

    #[tokio::test]
    async fn mid_stream_eof_does_not_retry() {
        let server = MockServer::start().await;
        let n = Arc::new(AtomicUsize::new(0));
        Mock::given(method("POST"))
            .respond_with(CountThenStream { n: n.clone() })
            .mount(&server)
            .await;
        let p = OpenAiProvider::new(server.uri(), "k", "m").with_max_retries(3);
        let _turn = p.complete(&[user("x")], &[], None).await.unwrap();
        assert_eq!(n.load(Ordering::SeqCst), 1, "stream started = no retry");
    }
}

#[cfg(test)]
mod tool_mapping_tests {
    use super::*;
    use crate::types::{ContentBlock, Message, Role};

    #[test]
    fn assistant_tool_use_maps_to_tool_calls() {
        let m = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "read".into(),
                input: serde_json::json!({"path":"x"}),
            }],
        };
        let v = messages_to_openai(&m);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0]["role"], "assistant");
        assert_eq!(v[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(v[0]["tool_calls"][0]["function"]["name"], "read");
        // arguments must be stringified JSON (OpenAI protocol)
        assert_eq!(
            v[0]["tool_calls"][0]["function"]["arguments"],
            r#"{"path":"x"}"#
        );
    }

    #[test]
    fn tool_result_maps_to_tool_role_message() {
        let m = Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_1".into(),
                content: "file contents".into(),
                is_error: false,
            }],
        };
        let v = messages_to_openai(&m);
        assert!(v.iter().any(|msg| msg["role"] == "tool"
            && msg["tool_call_id"] == "call_1"
            && msg["content"] == "file contents"));
    }

    #[test]
    fn multiple_tool_results_expand_to_separate_tool_messages() {
        let m = Message {
            role: Role::User,
            content: vec![
                ContentBlock::ToolResult {
                    tool_use_id: "a".into(),
                    content: "ra".into(),
                    is_error: false,
                },
                ContentBlock::ToolResult {
                    tool_use_id: "b".into(),
                    content: "rb".into(),
                    is_error: false,
                },
            ],
        };
        let v = messages_to_openai(&m);
        let tool_msgs: Vec<_> = v.iter().filter(|x| x["role"] == "tool").collect();
        assert_eq!(tool_msgs.len(), 2);
    }
}

#[cfg(test)]
mod tools_in_request_tests {
    use super::*;
    use crate::provider::Provider;
    use crate::types::{ContentBlock, Message, Role};
    use std::sync::Arc;
    use std::sync::Mutex as StdMutex;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    /// Captures the request body so we can assert tools were advertised.
    struct Capture {
        seen: Arc<StdMutex<Vec<serde_json::Value>>>,
    }
    impl Respond for Capture {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap_or_default();
            self.seen.lock().unwrap().push(body);
            ResponseTemplate::new(200)
                .set_body_string("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n")
                .insert_header("content-type", "text/event-stream")
        }
    }

    #[tokio::test]
    async fn schema_size_400_gets_an_actionable_hint() {
        // Moonshot rejects oversized combined tool schemas with a 400 whose
        // body names the schema size limit; crab appends a config hint so the
        // user knows about mcp_allowlist instead of staring at a bare error.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                r#"{"error":{"message":"tools.function.parameters is not a valid moonshot flavored json schema, details: <At path 'root': schema exceeds maximum allowed size>","type":"invalid_request_error"}}"#,
            ))
            .mount(&server)
            .await;
        let p = OpenAiProvider::new(server.uri(), "k", "m");
        let msgs = vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: "hi".into() }],
        }];
        let err = p.complete(&msgs, &[], None).await.unwrap_err();
        let ProviderError::Api { status, body } = err else {
            panic!("expected Api error, got {err:?}");
        };
        assert_eq!(status, 400);
        assert!(
            body.contains("mcp_allowlist"),
            "hint must name the knob: {body}"
        );
    }

    #[tokio::test]
    async fn plain_400_keeps_the_body_untouched() {
        // The hint must not fire for unrelated 400s (e.g. bad messages).
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_string(r#"{"error":{"message":"invalid messages"}}"#),
            )
            .mount(&server)
            .await;
        let p = OpenAiProvider::new(server.uri(), "k", "m");
        let msgs = vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: "hi".into() }],
        }];
        let err = p.complete(&msgs, &[], None).await.unwrap_err();
        let ProviderError::Api { body, .. } = err else {
            panic!("expected Api error, got {err:?}");
        };
        assert!(
            !body.contains("mcp_allowlist"),
            "no hint for plain 400: {body}"
        );
    }

    #[tokio::test]
    async fn request_includes_tools_schema() {
        let server = MockServer::start().await;
        let seen = Arc::new(StdMutex::new(Vec::new()));
        Mock::given(method("POST"))
            .respond_with(Capture { seen: seen.clone() })
            .mount(&server)
            .await;
        let p = OpenAiProvider::new(server.uri(), "k", "m");
        let msgs = vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: "hi".into() }],
        }];
        let tools = vec![serde_json::json!({
            "name": "read", "description": "read a file",
            "parameters": {"type":"object","properties":{"path":{"type":"string"}}}
        })];
        p.complete(&msgs, &tools, None).await.unwrap();

        let body = &seen.lock().unwrap()[0];
        assert!(
            body.get("tools").is_some(),
            "request must carry tools schema"
        );
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["function"]["name"], "read");
    }

    #[tokio::test]
    async fn empty_tools_omits_tools_field() {
        let server = MockServer::start().await;
        let seen = Arc::new(StdMutex::new(Vec::new()));
        Mock::given(method("POST"))
            .respond_with(Capture { seen: seen.clone() })
            .mount(&server)
            .await;
        let p = OpenAiProvider::new(server.uri(), "k", "m");
        let msgs = vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: "hi".into() }],
        }];
        p.complete(&msgs, &[], None).await.unwrap();
        let body = &seen.lock().unwrap()[0];
        assert!(body.get("tools").is_none(), "no tools = no tools field");
    }
}

#[cfg(test)]
mod stream_passthrough_tests {
    use super::*;
    use crate::provider::Provider;
    use crate::stream::StreamEvent;
    use crate::types::{ContentBlock, Message, Role};
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn user(t: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: t.into() }],
        }
    }

    #[tokio::test]
    async fn openai_streams_deltas_to_on_event() {
        let server = MockServer::start().await;
        let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"he\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"llo\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let p = OpenAiProvider::new(server.uri(), "k", "m");
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        let _ = p.complete(&[user("x")], &[], Some(&tx)).await.unwrap();
        drop(tx);
        let mut deltas = Vec::new();
        while let Ok(StreamEvent::TextDelta(s)) = rx.recv().await {
            deltas.push(s);
        }
        assert_eq!(deltas, vec!["he".to_string(), "llo".to_string()]);
    }
}

#[cfg(test)]
mod tools_schema_shape_tests {
    use crate::gate::PermissionGate;
    use crate::state::SessionState;
    use crate::tools::register_all;

    #[test]
    fn real_tool_schemas_have_function_name_and_parameters() {
        // Regression for the DeepSeek 422: schemas() must yield full
        // {name, description, parameters} per tool, not bare parameters.
        let reg = register_all(SessionState::default(), PermissionGate::auto_approve());
        let schemas = reg.schemas();
        assert!(!schemas.is_empty());
        for s in &schemas {
            assert!(s.get("name").is_some(), "schema missing name: {s}");
            assert!(
                s.get("description").is_some(),
                "schema missing description: {s}"
            );
            assert!(
                s.get("parameters").is_some(),
                "schema missing parameters: {s}"
            );
        }
        // spot-check read
        let read = schemas.iter().find(|s| s["name"] == "read").unwrap();
        assert_eq!(read["parameters"]["type"], "object");
    }
}

#[cfg(test)]
mod wire_request_shape_tests {
    use crate::gate::PermissionGate;
    use crate::provider::Provider;
    use crate::provider::openai::OpenAiProvider;
    use crate::state::SessionState;
    use crate::tools::register_all;
    use crate::types::{ContentBlock, Message, Role};
    use std::sync::{Arc, Mutex as StdMutex};
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    struct Capture {
        seen: Arc<StdMutex<Vec<serde_json::Value>>>,
    }
    impl Respond for Capture {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap_or_default();
            self.seen.lock().unwrap().push(body);
            ResponseTemplate::new(200)
                .set_body_string("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
                .insert_header("content-type", "text/event-stream")
        }
    }

    /// Reproduces the DeepSeek 422: the wire request's tools[0].function must have
    /// name/description/parameters. Drives the REAL register_all().schemas() path.
    #[tokio::test]
    async fn wire_request_has_valid_openai_function_tools() {
        let server = MockServer::start().await;
        let seen = Arc::new(StdMutex::new(Vec::new()));
        Mock::given(method("POST"))
            .respond_with(Capture { seen: seen.clone() })
            .mount(&server)
            .await;
        let p = OpenAiProvider::new(server.uri(), "k", "deepseek-chat");
        let tools = register_all(SessionState::default(), PermissionGate::auto_approve()).schemas();
        let msgs = vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: "hi".into() }],
        }];
        p.complete(&msgs, &tools, None).await.unwrap();

        let body = &seen.lock().unwrap()[0];
        let f = &body["tools"][0]["function"];
        assert!(
            f.get("name").is_some(),
            "function.name missing (DeepSeek 422): {f}"
        );
        assert!(
            f.get("description").is_some(),
            "function.description missing: {f}"
        );
        assert!(
            f.get("parameters").is_some(),
            "function.parameters missing: {f}"
        );
    }
}
