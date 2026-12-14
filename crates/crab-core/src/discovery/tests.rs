use super::*;
use crate::agent::{Agent, AgentConfig};
use crate::mcp::tests::helper_config;
use crate::provider::openai::OpenAiProvider;
use crate::session::Session;
use crate::tool::ToolRegistry;
use crate::types::StopReason;
use std::sync::atomic::{AtomicUsize, Ordering};
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::method};

async fn manager(api: OpenAiApi, gate: PermissionGate) -> McpManager {
    let profile = ProviderProfile {
        mcp_loading: McpLoading::OnDemand,
        mcp_allowlist: Some(vec!["docs".into()]),
        ..Default::default()
    };
    let mut cfg = helper_config();
    cfg.summary = Some("Document search".into());
    let servers = BTreeMap::from([("docs".into(), cfg), ("private".into(), helper_config())]);
    McpManager::new(servers, gate, api, Some(&profile)).await
}

async fn query(m: &mut McpManager, s: &mut Selection, q: Value) -> Value {
    let text = m
        .search(q, s, true, &CancellationToken::new())
        .await
        .unwrap();
    assert!(text.len() <= LIMIT);
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
async fn listing_is_local_and_discovery_does_not_grant_permission() {
    let mut m = manager(OpenAiApi::AnthropicMessages, PermissionGate::auto_deny()).await;
    let mut s = Selection::default();
    let list = query(&mut m, &mut s, json!({})).await;
    assert_eq!(list["matches"].as_array().unwrap().len(), 1);
    assert!(!list.to_string().contains("private"));
    assert!(
        m.search(
            json!({"server":"private"}),
            &mut s,
            true,
            &CancellationToken::new()
        )
        .await
        .is_err()
    );
    assert_eq!(m.connected_count(), 0);
    query(&mut m, &mut s, json!({"server":"docs"})).await;
    assert_eq!(m.schemas(&s).len(), 1);
    query(&mut m, &mut s, json!({"server":"docs","query":"ECHO"})).await;
    assert_eq!(m.schemas(&s).len(), 2);
    assert_eq!(m.generation(), 1);
    assert!(
        m.invoke("docs__echo", json!({"text":"x"}), 1)
            .await
            .is_err()
    );
    assert_eq!(m.schemas(&Selection::default()).len(), 1);
    m.shutdown().await;
    assert_eq!(m.connected_count(), 0);
}

#[tokio::test]
async fn large_catalog_skips_oversized_tools_and_bounds_pages_and_selection() {
    let mut m = manager(OpenAiApi::Responses, PermissionGate::auto_approve()).await;
    let mut s = Selection::default();
    query(&mut m, &mut s, json!({"server":"docs"})).await;
    let catalog = m.live.get_mut("docs").unwrap();
    catalog.tools.clear();
    for n in 0..207 {
        let name = format!("find_{n:03}");
        let desc = if n == 0 {
            "x".repeat(166648)
        } else {
            "搜索".repeat(100)
        };
        catalog.tools.insert(
            format!("docs__{name}"),
            serde_json::from_value(
                json!({"name":name,"description":desc,"inputSchema":{"type":"object"}}),
            )
            .unwrap(),
        );
    }
    let page = query(&mut m, &mut s, json!({"server":"docs","query":"find"})).await;
    assert_eq!(page["matches"][0]["state"], "schema_too_large");
    assert_eq!(page["matches"][1]["state"], "active");
    assert!(page["next"].is_string());
    assert!(
        m.search(
            json!({"server":"docs","query":"other","cursor":page["next"]}),
            &mut s,
            true,
            &CancellationToken::new()
        )
        .await
        .is_err()
    );
    query(
        &mut m,
        &mut s,
        json!({"server":"docs","query":"find","cursor":page["next"]}),
    )
    .await;
    assert!(s.active.len() <= 6);
    let page = query(
        &mut m,
        &mut s,
        json!({"server":"docs","query":"docs__find_205","replace":true}),
    )
    .await;
    assert_eq!(page["matches"][0]["name"], "docs__find_205");
    assert_eq!(s.active.len(), 1);
    query(&mut m, &mut s, json!({"server":"docs","query":"搜索"})).await;
    assert!(m.schemas(&s).iter().all(|v| v["name"] != SEARCH));
    assert!(m.schemas(&s).iter().map(|v| m.cost(v)).sum::<usize>() <= m.budget);
    m.shutdown().await;
}

#[tokio::test]
async fn failed_server_cools_down_and_empty_allowlist_removes_search() {
    let cfg = McpServerConfig {
        command: Some("/nonexistent/crab-test".into()),
        ..Default::default()
    };
    let servers = BTreeMap::from([("missing".into(), cfg)]);
    let mut p = ProviderProfile {
        mcp_loading: McpLoading::OnDemand,
        ..Default::default()
    };
    let mut m = McpManager::new(
        servers.clone(),
        PermissionGate::auto_deny(),
        OpenAiApi::Responses,
        Some(&p),
    )
    .await;
    let token = CancellationToken::new();
    assert!(m.ensure("missing", &token).await.is_err());
    assert!(
        m.ensure("missing", &token)
            .await
            .unwrap_err()
            .contains("cooldown")
    );
    p.mcp_allowlist = Some(vec![]);
    let m = McpManager::new(
        servers,
        PermissionGate::auto_deny(),
        OpenAiApi::Responses,
        Some(&p),
    )
    .await;
    assert!(m.schemas(&Selection::default()).is_empty());
}

fn response(api: OpenAiApi, n: usize) -> ResponseTemplate {
    let mut calls = vec![];
    if n == 0 {
        calls.push(("search", SEARCH, json!({"server":"docs","query":"echo"})));
        // Same-response guess must be rejected even though search succeeds.
        calls.push(("guess", "docs__echo", json!({"text":"forbidden"})));
    } else if n == 1 {
        calls.push(("allowed", "docs__echo", json!({"text":"confirmed"})));
    }
    let done = calls.is_empty();
    let mut events = vec![];
    for (i, (id, name, input)) in calls.into_iter().enumerate() {
        match api {
            OpenAiApi::ChatCompletions=>events.push(json!({"choices":[{"delta":{"tool_calls":[{"index":i,"id":id,"function":{"name":name,"arguments":input.to_string()}}]}}]})),
            OpenAiApi::Responses=>{
                events.push(json!({"type":"response.output_item.added","output_index":i,"item":{"type":"function_call","call_id":id,"name":name}}));
                events.push(json!({"type":"response.function_call_arguments.delta","output_index":i,"delta":input.to_string()}));
            }
            OpenAiApi::AnthropicMessages=>{
                events.push(json!({"type":"content_block_start","index":i,"content_block":{"type":"tool_use","id":id,"name":name,"input":input}}));
                events.push(json!({"type":"content_block_stop","index":i}));
            }
        }
    }
    match api {
        OpenAiApi::ChatCompletions => events.push(
            json!({"choices":[{"delta":{},"finish_reason":if done{"stop"}else{"tool_calls"}}]}),
        ),
        OpenAiApi::Responses => {
            events.push(json!({"type":"response.completed","response":{"status":"completed"}}))
        }
        OpenAiApi::AnthropicMessages => {
            events.push(json!({"type":"message_delta","delta":{"stop_reason":if done{"end_turn"}else{"tool_use"}}}));
            events.push(json!({"type":"message_stop"}));
        }
    }
    let body = events
        .iter()
        .map(|v| format!("data: {v}\n\n"))
        .collect::<String>();
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

#[tokio::test]
async fn all_protocols_search_then_call_real_stdio_then_reset() {
    for api in [
        OpenAiApi::ChatCompletions,
        OpenAiApi::Responses,
        OpenAiApi::AnthropicMessages,
    ] {
        let server = MockServer::start().await;
        let n = AtomicUsize::new(0);
        Mock::given(method("POST"))
            .respond_with(move |_: &Request| response(api, n.fetch_add(1, Ordering::SeqCst)))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let provider = OpenAiProvider::new(server.uri(), "test", "model").with_api(api);
        let mut agent = Agent::new(
            Box::new(provider),
            ToolRegistry::new(),
            Session::create(dir.path()).unwrap(),
            AgentConfig::default(),
        );
        agent.set_mcp_manager(manager(api, PermissionGate::auto_approve()).await);
        assert_eq!(agent.run("echo".into()).await.unwrap(), StopReason::EndTurn);
        assert_eq!(
            agent.run("hello".into()).await.unwrap(),
            StopReason::EndTurn
        );
        agent.shutdown_mcp().await;
        let reqs = server.received_requests().await.unwrap();
        let bodies = reqs
            .iter()
            .map(|r| r.body_json::<Value>().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(bodies.len(), 4, "{api:?}");
        for (i, body) in bodies.iter().enumerate() {
            let tools = &body["tools"];
            assert_eq!(
                tools.as_array().unwrap().len(),
                if i == 1 || i == 2 { 2 } else { 1 }
            );
            assert!(tools.to_string().contains(SEARCH));
            assert!(!tools.to_string().contains("docs__boom"));
            assert!(tools.to_string().len() <= 32768);
        }
        assert!(bodies[1].to_string().contains("unknown tool: docs__echo"));
        assert!(bodies[2].to_string().contains("echo: confirmed"));
        assert!(!bodies[2].to_string().contains("echo: forbidden"));
    }
}

#[tokio::test]
async fn eager_still_lists_and_calls_without_a_search() {
    let mut m = McpManager::new(
        BTreeMap::from([("docs".into(), helper_config())]),
        PermissionGate::auto_approve(),
        OpenAiApi::ChatCompletions,
        None,
    )
    .await;
    assert_eq!(m.connected_count(), 1);
    let tools = m.schemas(&Selection::default());
    assert_eq!(tools.len(), 2);
    assert!(tools.iter().all(|t| t["name"] != SEARCH));
    assert_eq!(
        m.invoke("docs__echo", json!({"text":"ok"}), m.generation())
            .await
            .unwrap(),
        "echo: ok"
    );
    m.shutdown().await;
}

#[tokio::test]
async fn cancellation_does_not_cache_a_failure_and_stale_requests_cannot_invoke() {
    let mut m = manager(OpenAiApi::ChatCompletions, PermissionGate::auto_approve()).await;
    let token = CancellationToken::new();
    token.cancel();
    assert!(m.ensure("docs", &token).await.is_err());
    assert_eq!(m.connected_count(), 0);
    let mut s = Selection::default();
    query(&mut m, &mut s, json!({"server":"docs","query":"echo"})).await;
    let previous = m.generation();
    m.shutdown().await;
    m.ensure("docs", &CancellationToken::new()).await.unwrap();
    assert_eq!(m.schemas(&s).len(), 1);
    assert!(
        m.invoke("docs__echo", json!({"text":"stale"}), previous)
            .await
            .is_err()
    );
    m.shutdown().await;
}

#[tokio::test]
async fn wire_budget_counts_separators_and_wrappers_for_all_protocols() {
    for api in [
        OpenAiApi::ChatCompletions,
        OpenAiApi::Responses,
        OpenAiApi::AnthropicMessages,
    ] {
        let mut m = manager(api, PermissionGate::auto_approve()).await;
        let mut s = Selection::default();
        query(&mut m, &mut s, json!({"server":"docs","query":"echo"})).await;
        let tools = m.schemas(&s);
        assert_eq!(tools.len(), 2);
        let mut wire = vec![api.wire_tool(&json!({"name":"read","parameters":{"type":"object"}}))];
        let before = json!(wire).to_string().len();
        wire.extend(tools.iter().map(|t| api.wire_tool(t)));
        let exact = json!(wire).to_string().len() - before;
        m.budget = exact - 1;
        let mut selection = Selection::default();
        let res = query(
            &mut m,
            &mut selection,
            json!({"server":"docs","query":"echo"}),
        )
        .await;
        assert_eq!(res["matches"][0]["required_bytes"], exact);
        assert!(selection.active.is_empty());
        m.budget = exact;
        query(
            &mut m,
            &mut selection,
            json!({"server":"docs","query":"echo"}),
        )
        .await;
        assert_eq!(m.schemas(&selection), tools);
        m.shutdown().await;
    }
}
