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
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

fn sse(events: Vec<Value>) -> String {
    events
        .into_iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect()
}

/// Turn 1 calls `read`; turn 2 receives its function_call_output and finishes.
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
            let (first, second) = arguments.split_at(arguments.len() / 2);
            vec![
                json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": {
                        "id": "fc_1", "type": "function_call",
                        "call_id": "call_1", "name": "read", "arguments": ""
                    }
                }),
                json!({
                    "type": "response.function_call_arguments.delta",
                    "item_id": "fc_1", "output_index": 0, "delta": first
                }),
                json!({
                    "type": "response.function_call_arguments.delta",
                    "item_id": "fc_1", "output_index": 0, "delta": second
                }),
                json!({
                    "type": "response.function_call_arguments.done",
                    "item_id": "fc_1", "output_index": 0, "arguments": arguments
                }),
                json!({
                    "type": "response.completed",
                    "response": {
                        "status": "completed",
                        "output": [{
                            "id": "fc_1", "type": "function_call",
                            "call_id": "call_1", "name": "read"
                        }],
                        "usage": {
                            "input_tokens": 20, "output_tokens": 5,
                            "input_tokens_details": {"cached_tokens": 2}
                        }
                    }
                }),
            ]
        } else {
            vec![
                json!({
                    "type": "response.output_text.delta",
                    "item_id": "msg_1", "output_index": 0,
                    "content_index": 0, "delta": "done reading"
                }),
                json!({
                    "type": "response.completed",
                    "response": {
                        "status": "completed",
                        "output": [{
                            "id": "msg_1", "type": "message", "role": "assistant"
                        }],
                        "usage": {
                            "input_tokens": 30, "output_tokens": 2,
                            "input_tokens_details": {"cached_tokens": 4}
                        }
                    }
                }),
            ]
        };
        ResponseTemplate::new(200)
            .set_body_string(sse(events))
            .insert_header("content-type", "text/event-stream")
    }
}

#[tokio::test]
async fn agent_drives_real_read_tool_via_responses_api() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("note.txt");
    std::fs::write(&target, "the answer is 42").unwrap();

    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(TwoTurn {
            target: target.to_str().unwrap().into(),
            calls: calls.clone(),
            requests: requests.clone(),
        })
        .mount(&server)
        .await;

    let provider =
        OpenAiProvider::new(server.uri(), "sk-test", "gpt-test").with_api(OpenAiApi::Responses);
    let tools = register_all(SessionState::default(), PermissionGate::auto_approve());
    let session = Session::create(dir.path()).unwrap();
    let mut agent = Agent::new(
        Box::new(provider),
        tools,
        session,
        AgentConfig {
            ..Default::default()
        },
    );

    let reason = agent.run("read the note".into()).await.unwrap();
    assert_eq!(reason, StopReason::EndTurn);
    assert_eq!(calls.load(Ordering::SeqCst), 2, "two model round-trips");

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["model"], "gpt-test");
    assert_eq!(requests[0]["stream"], true);
    assert!(requests[0].get("messages").is_none());
    assert!(requests[0].get("stream_options").is_none());
    assert_eq!(requests[0]["tools"][0]["type"], "function");
    assert!(requests[0]["tools"][0].get("name").is_some());
    assert!(requests[0]["tools"][0].get("function").is_none());

    let second_input = requests[1]["input"].as_array().unwrap();
    let call = second_input
        .iter()
        .find(|item| item["type"] == "function_call")
        .expect("prior function call is sent back");
    assert_eq!(call["call_id"], "call_1");
    assert_eq!(call["name"], "read");
    let output = second_input
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .expect("tool result is sent back");
    assert_eq!(output["call_id"], "call_1");
    assert!(output["output"].as_str().unwrap().contains("42"));
}
