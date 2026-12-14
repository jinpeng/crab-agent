use crab_core::agent::{Agent, AgentConfig};
use crab_core::gate::PermissionGate;
use crab_core::provider::openai::{OpenAiApi, OpenAiProvider};
use crab_core::session::Session;
use crab_core::state::SessionState;
use crab_core::tools::register_all;
use crab_core::types::StopReason;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

fn sse(events: Vec<Value>) -> String {
    events
        .into_iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect()
}

/// Turn 1 calls `read`; turn 2 receives its tool_result and finishes.
struct TwoTurn {
    target: String,
    calls: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Respond for TwoTurn {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
        self.requests.lock().unwrap().push(body);
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let events = if n == 0 {
            let arguments = json!({"path": self.target}).to_string();
            let (first, second) = arguments.split_at(1);
            vec![
                json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"read","input":{}}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":first}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":second}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
                json!({"type":"message_stop"}),
            ]
        } else {
            vec![
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"done reading"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
                json!({"type":"message_stop"}),
            ]
        };
        ResponseTemplate::new(200)
            .set_body_string(sse(events))
            .insert_header("content-type", "text/event-stream")
    }
}

#[tokio::test]
async fn agent_drives_real_read_tool_via_anthropic_messages() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("note.txt");
    std::fs::write(&target, "the answer is 42").unwrap();

    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("anthropic-version", "2023-06-01"))
        .and(header("x-api-key", "sk-test"))
        .respond_with(TwoTurn {
            target: target.to_str().unwrap().into(),
            calls: calls.clone(),
            requests: requests.clone(),
        })
        .mount(&server)
        .await;

    let provider = OpenAiProvider::new(format!("{}/v1/", server.uri()), "sk-test", "claude-test")
        .with_api(OpenAiApi::AnthropicMessages);
    let tools = register_all(SessionState::default(), PermissionGate::auto_approve());
    let session = Session::create(dir.path()).unwrap();
    let mut agent = Agent::new(
        Box::new(provider),
        tools,
        session,
        AgentConfig {
            system_prompt: "Read carefully".into(),
            ..Default::default()
        },
    );

    let reason = agent.run("read the note".into()).await.unwrap();
    assert_eq!(reason, StopReason::EndTurn);
    assert_eq!(calls.load(Ordering::SeqCst), 2, "two model round-trips");

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["model"], "claude-test");
    assert_eq!(requests[0]["stream"], true);
    assert_eq!(requests[0]["system"][0]["text"], "Read carefully");
    assert_eq!(
        requests[0]["messages"][0]["content"][0]["text"],
        "read the note"
    );
    assert_eq!(requests[0]["max_tokens"], 8192);
    assert!(requests[0]["tools"][0]["input_schema"].is_object());
    assert!(requests[0].get("stream_options").is_none());
    let history = requests[1]["messages"].as_array().unwrap();
    let assistant = &history[history.len() - 2];
    assert_eq!(assistant["role"], "assistant");
    assert_eq!(assistant["content"][0]["type"], "tool_use");
    assert_eq!(
        assistant["content"][0]["input"]["path"],
        target.to_str().unwrap()
    );
    let user = history.last().unwrap();
    assert_eq!(user["role"], "user");
    let result = &user["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_use_id"], "toolu_1");
    assert!(result["content"].as_str().unwrap().contains("42"));
}

#[tokio::test]
async fn usage_is_cumulative_and_truncated_streams_are_interrupted() {
    use crab_core::provider::Provider;
    use crab_core::types::ContentBlock;
    for truncated in [false, true] {
        let server = MockServer::start().await;
        let mut events = vec![
            json!({"type":"message_start","message":{"usage":{"input_tokens":12,"cache_read_input_tokens":5,"cache_creation_input_tokens":2,"output_tokens":1}}}),
            json!({"type":"ping"}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":9}}),
        ];
        if !truncated {
            events.push(json!({"type":"message_stop"}));
        }
        Mock::given(path("/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(sse(events))
                    .insert_header("content-type", "text/event-stream"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let provider = OpenAiProvider::new(server.uri(), "test", "claude-test")
            .with_api(OpenAiApi::AnthropicMessages);
        let t = provider.complete(&[], &[], None).await.unwrap();
        assert_eq!(
            t.message.content,
            vec![ContentBlock::Text {
                text: "partial".into()
            }]
        );
        assert_eq!(t.interrupted, truncated);
        if !truncated {
            assert_eq!(t.stop_reason, StopReason::MaxTokens);
            let u = t.usage.unwrap();
            assert_eq!(
                (u.prompt, u.completion, u.cache_read, u.cache_write),
                (19, 9, 5, 2)
            );
        }
    }
}
