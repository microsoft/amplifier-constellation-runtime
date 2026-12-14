use agent_runtime::{
    config::{Config, Mode, ProviderAuth, ProviderKind},
    engine::Turn,
    mcp,
    rpc::Peer,
    store::Store,
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

struct SseServer {
    url: String,
    calls: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Drop for SseServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl SseServer {
    async fn start(responder: impl Fn(usize) -> Vec<Value> + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let responder = Arc::new(responder);
        let calls_ref = calls.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let calls = calls_ref.clone();
                let responder = responder.clone();
                tokio::spawn(async move {
                    serve_sse(stream, calls, responder).await;
                });
            }
        });
        Self { url, calls, task }
    }
}

async fn serve_sse(
    stream: TcpStream,
    calls: Arc<AtomicUsize>,
    responder: Arc<dyn Fn(usize) -> Vec<Value> + Send + Sync>,
) {
    let mut reader = BufReader::new(stream);
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = v.trim().parse().unwrap_or(0);
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
    }
    let mut body = vec![0u8; length];
    if reader.read_exact(&mut body).await.is_err() {
        return;
    }
    let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
    let events = responder(call);
    let mut payload = String::new();
    for event in events {
        payload.push_str("data: ");
        payload.push_str(&event.to_string());
        payload.push_str("\n\n");
    }
    payload.push_str("data: [DONE]\n\n");
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    let _ = reader.into_inner().write_all(response.as_bytes()).await;
}

fn chat_tool_call_events(call_id: &str, name: &str, args: &str, prompt_tokens: u64) -> Vec<Value> {
    vec![
        json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": call_id,
                        "type": "function",
                        "function": {"name": name, "arguments": args}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }),
        json!({
            "choices": [],
            "usage": {
                "prompt_tokens": prompt_tokens,
                "completion_tokens": 20,
                "total_tokens": prompt_tokens + 20,
                "prompt_tokens_details": {"cached_tokens": 50},
                "completion_tokens_details": {"reasoning_tokens": 5}
            }
        }),
    ]
}

fn chat_text_events(text: &str, prompt_tokens: u64) -> Vec<Value> {
    vec![
        json!({
            "choices": [{
                "delta": {"content": text},
                "finish_reason": "stop"
            }]
        }),
        json!({
            "choices": [],
            "usage": {
                "prompt_tokens": prompt_tokens,
                "completion_tokens": 20,
                "total_tokens": prompt_tokens + 20,
                "prompt_tokens_details": {"cached_tokens": 50},
                "completion_tokens_details": {"reasoning_tokens": 5}
            }
        }),
    ]
}

async fn run_turn(
    config: &Config,
    store: &Store,
    session_id: &str,
    prompt_text: &str,
) -> (Value, Vec<Value>) {
    let (agent_stream, client_stream) = tokio::io::duplex(512 * 1024);
    let (reader, writer) = tokio::io::split(agent_stream);
    let connection = amplifier_acp_connection::Connection::agent(reader, writer, 1024 * 1024)
        .await
        .unwrap();
    let peer = Peer::new(connection.sender.clone());
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let collector = tokio::spawn(async move {
        let mut lines = BufReader::new(client_stream).lines();
        let mut frames = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(value) = serde_json::from_str::<Value>(&line) {
                if value["method"] == "_test/flush" {
                    let _ = done_tx.send(());
                    break;
                }
                frames.push(value);
            }
        }
        frames
    });

    let session = store.load(session_id).unwrap();
    let inbox = Arc::new(agent_runtime::steering::Inbox::new(store.clone(), session_id).unwrap());
    let turn = Turn {
        config,
        store,
        peer: &peer,
        session,
        mcp: Arc::new(mcp::Tools::connect(&[]).await.unwrap()),
        cancel: CancellationToken::new(),
        inbox,
    };
    let result = turn
        .run(vec![json!({"type": "text", "text": prompt_text})])
        .await
        .unwrap();
    // Send a FIFO sentinel through the same outbound channel so every update
    // emitted during the turn is flushed to the duplex reader before teardown.
    peer.send(json!({"jsonrpc": "2.0", "method": "_test/flush"}))
        .await
        .unwrap();
    done_rx.await.unwrap();
    drop(peer);
    drop(connection);
    let frames = collector.await.unwrap();
    let updates = frames
        .into_iter()
        .filter(|f| f["method"] == "session/update")
        .map(|f| f["params"]["update"].clone())
        .collect();
    (result, updates)
}

#[tokio::test]
async fn default_unlimited_turn_runs_past_sixteen_calls_and_emits_usage_updates() {
    let server = SseServer::start(|call| {
        let prompt_tokens = 100 + (call as u64) * 10;
        if call < 20 {
            chat_tool_call_events(
                &format!("call-{call}"),
                "workspace_list",
                "{}",
                prompt_tokens,
            )
        } else {
            chat_text_events("Completed 20 model calls", prompt_tokens)
        }
    })
    .await;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("state");
    let work = temp.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    let mut config = Config::initial(work.clone(), "Unlimited".into(), "fixture-model".into());
    assert_eq!(config.limits.max_model_calls, 0);
    assert_eq!(config.limits.max_tool_calls, 0);
    config.provider = agent_runtime::config::Provider::preset(
        ProviderKind::ChatCompletions,
        "fixture-model".into(),
    );
    config.provider.endpoint = server.url.clone();
    config.provider.auth = ProviderAuth::None;
    config.validate(&home).unwrap();

    let store = Store::open(home).unwrap();
    let session = store.create(work, Mode::ReadOnly).unwrap();

    let (result, updates) = run_turn(&config, &store, &session.id, "Sweep 19 items").await;
    assert_eq!(result["stopReason"], "end_turn");
    assert_eq!(server.calls.load(Ordering::SeqCst), 20);

    let meta = &result["_meta"]["io.github.bkrabach.agent-runtime"];
    assert_eq!(meta["state"], "completed");
    assert_eq!(meta["stopCause"], "end_turn");
    assert_eq!(meta["modelCalls"], 20);
    assert_eq!(meta["toolCalls"], 19);
    // Sum of (100 + 10*i) for i=1..=20 is 20*100 + 10*(20*21/2) = 2000 + 2100 = 4100.
    assert_eq!(meta["usage"]["inputTokens"], 4100);
    assert_eq!(meta["usage"]["outputTokens"], 400);
    assert_eq!(meta["usage"]["cacheReadTokens"], 1000);
    assert_eq!(meta["usage"]["reasoningTokens"], 100);
    assert_eq!(meta["usage"]["totalTokens"], 4500);

    let turn_id = meta["turnId"].as_str().unwrap();
    let usage_updates: Vec<&Value> = updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "usage_update")
        .collect();
    assert_eq!(usage_updates.len(), 40);
    for i in 1..=20usize {
        let running = usage_updates[(i - 1) * 2];
        let completed = usage_updates[(i - 1) * 2 + 1];
        let expected_call_id = format!("{turn_id}:llm:{i}");
        assert_eq!(running["size"], config.context_window_tokens() as u64);
        assert!(running["used"].as_u64().is_some_and(|used| used > 0));
        let r_meta = &running["_meta"]["io.github.bkrabach.agent-runtime"];
        assert_eq!(r_meta["kind"], "llm");
        assert_eq!(r_meta["turnId"], turn_id);
        assert_eq!(r_meta["callId"], expected_call_id);
        assert_eq!(r_meta["index"], i);
        assert_eq!(r_meta["phase"], "running");
        assert_eq!(r_meta["provider"], "chat-completions");
        assert_eq!(r_meta["model"], "fixture-model");

        let expected_prompt = 100 + (i as u64) * 10;
        assert_eq!(completed["used"], expected_prompt + 20);
        assert_eq!(completed["size"], config.context_window_tokens() as u64);
        let c_meta = &completed["_meta"]["io.github.bkrabach.agent-runtime"];
        assert_eq!(c_meta["kind"], "llm");
        assert_eq!(c_meta["turnId"], turn_id);
        assert_eq!(c_meta["callId"], expected_call_id);
        assert_eq!(c_meta["index"], i);
        assert_eq!(c_meta["phase"], "completed");
        assert_eq!(c_meta["provider"], "chat-completions");
        assert_eq!(c_meta["model"], "fixture-model");
        assert!(c_meta["elapsedMs"].as_u64().is_some());
        assert_eq!(c_meta["usage"]["inputTokens"], expected_prompt);
        assert_eq!(c_meta["usage"]["outputTokens"], 20);
        assert_eq!(c_meta["usage"]["cacheReadTokens"], 50);
        assert_eq!(c_meta["usage"]["reasoningTokens"], 5);
        assert_eq!(c_meta["usage"]["totalTokens"], expected_prompt + 20);
    }
}

#[tokio::test]
async fn explicit_positive_caps_still_stop_with_budget_reasons() {
    // Model-call cap of 2.
    let model_server = SseServer::start(|call| {
        chat_tool_call_events(&format!("m-{call}"), "workspace_list", "{}", 100)
    })
    .await;
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("state-m");
    let work = temp.path().join("work-m");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let mut config = Config::initial(work.clone(), "CappedModel".into(), "fixture".into());
    config.provider =
        agent_runtime::config::Provider::preset(ProviderKind::ChatCompletions, "fixture".into());
    config.provider.endpoint = model_server.url.clone();
    config.provider.auth = ProviderAuth::None;
    config.limits.max_model_calls = 2;
    config.limits.max_tool_calls = 0;
    config.validate(&home).unwrap();

    let store = Store::open(home).unwrap();
    let session = store.create(work, Mode::ReadOnly).unwrap();
    let (result, _) = run_turn(&config, &store, &session.id, "Loop").await;
    assert_eq!(result["stopReason"], "max_turn_requests");
    let meta = &result["_meta"]["io.github.bkrabach.agent-runtime"];
    assert_eq!(meta["stopCause"], "max_turn_requests");
    assert_eq!(meta["modelCalls"], 2);
    assert_eq!(meta["toolCalls"], 2);

    // Tool-call cap of 1 (with 2 tool calls returned by first model response).
    let tool_server = SseServer::start(|_| {
        vec![
            json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "t-1",
                                "type": "function",
                                "function": {"name": "workspace_list", "arguments": "{}"}
                            },
                            {
                                "index": 1,
                                "id": "t-2",
                                "type": "function",
                                "function": {"name": "workspace_list", "arguments": "{}"}
                            }
                        ]
                    },
                    "finish_reason": "tool_calls"
                }]
            }),
            json!({"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110}}),
        ]
    })
    .await;
    let home2 = temp.path().join("state-t");
    let work2 = temp.path().join("work-t");
    std::fs::create_dir_all(&home2).unwrap();
    std::fs::create_dir_all(&work2).unwrap();
    let mut config2 = Config::initial(work2.clone(), "CappedTool".into(), "fixture".into());
    config2.provider =
        agent_runtime::config::Provider::preset(ProviderKind::ChatCompletions, "fixture".into());
    config2.provider.endpoint = tool_server.url.clone();
    config2.provider.auth = ProviderAuth::None;
    config2.limits.max_model_calls = 0;
    config2.limits.max_tool_calls = 1;
    config2.validate(&home2).unwrap();

    let store2 = Store::open(home2).unwrap();
    let session2 = store2.create(work2, Mode::ReadOnly).unwrap();
    let (result2, _) = run_turn(&config2, &store2, &session2.id, "Two tools").await;
    assert_eq!(result2["stopReason"], "max_turn_requests");
    let meta2 = &result2["_meta"]["io.github.bkrabach.agent-runtime"];
    assert_eq!(meta2["stopCause"], "tool_call_budget");
    assert_eq!(meta2["modelCalls"], 1);
    assert_eq!(meta2["toolCalls"], 1);
}

#[tokio::test]
async fn local_compaction_emits_compaction_update_with_summary() {
    let server = SseServer::start(|_| chat_text_events("Compacted ok", 500)).await;
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("state");
    let work = temp.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    let mut config = Config::initial(work.clone(), "Compact".into(), "fixture".into());
    config.provider =
        agent_runtime::config::Provider::preset(ProviderKind::ChatCompletions, "fixture".into());
    config.provider.endpoint = server.url.clone();
    config.provider.auth = ProviderAuth::None;
    config.limits.max_context_bytes = 20_000;
    config.context.provider_compaction = false;
    config.context.retain_recent_turns = 1;
    config.validate(&home).unwrap();

    let store = Store::open(home).unwrap();
    let session = store.create(work, Mode::ReadOnly).unwrap();
    let mut compactions = Vec::new();
    for i in 0..6 {
        let padding = "archive detail ".repeat(300);
        let (result, updates) = run_turn(
            &config,
            &store,
            &session.id,
            &format!("PRIVATE_SECRET_{i} {padding}"),
        )
        .await;
        assert_eq!(result["stopReason"], "end_turn");
        compactions.extend(
            updates
                .into_iter()
                .filter(|u| u["sessionUpdate"] == "compaction_update"),
        );
    }
    assert!(
        !compactions.is_empty(),
        "expected at least one local compaction_update notification"
    );
    let c = &compactions[0];
    assert!(c["compactionId"].as_str().unwrap().starts_with("local-"));
    assert_eq!(c["status"], "completed");
    let summary = c["summary"].as_array().expect("summary content blocks");
    assert_eq!(summary.len(), 1);
    assert_eq!(summary[0]["type"], "text");
    let text = summary[0]["text"].as_str().unwrap();
    assert!(text.contains("Compacted"));
    assert!(!text.contains("PRIVATE_SECRET"));
}

#[tokio::test]
async fn mid_turn_tool_compaction_keeps_long_sweep_running_and_emits_compaction_update() {
    let server = SseServer::start(|call| {
        if call <= 5 {
            let idx = call - 1;
            let path = format!("batch-{idx}.txt");
            let args = json!({"path": path}).to_string();
            vec![
                json!({
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": format!("read-{idx}"),
                                "type": "function",
                                "function": {"name": "workspace_read", "arguments": args}
                            }]
                        },
                        "finish_reason": "tool_calls"
                    }]
                }),
                json!({
                    "choices": [],
                    "usage": {"prompt_tokens": 200, "completion_tokens": 20, "total_tokens": 220}
                }),
            ]
        } else {
            chat_text_events("All 5 batches processed.", 250)
        }
    })
    .await;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("state");
    let work = temp.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    for i in 0..5 {
        let body = format!("BATCH_MARKER_{i}\n{}", "record payload line\n".repeat(250));
        std::fs::write(work.join(format!("batch-{i}.txt")), body).unwrap();
    }

    let mut config = Config::initial(work.clone(), "Sweep".into(), "fixture".into());
    config.provider =
        agent_runtime::config::Provider::preset(ProviderKind::ChatCompletions, "fixture".into());
    config.provider.endpoint = server.url.clone();
    config.provider.auth = ProviderAuth::None;
    config.limits.max_context_bytes = 28_000;
    config.context.provider_compaction = false;
    config.validate(&home).unwrap();

    let store = Store::open(home).unwrap();
    let session = store.create(work, Mode::ReadOnly).unwrap();
    let (result, updates) = run_turn(&config, &store, &session.id, "Read all 5 batches.").await;
    assert_eq!(result["stopReason"], "end_turn");
    let meta = &result["_meta"]["io.github.bkrabach.agent-runtime"];
    assert_eq!(meta["modelCalls"], 6);
    assert_eq!(meta["toolCalls"], 5);

    let compactions: Vec<_> = updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "compaction_update")
        .collect();
    assert!(
        !compactions.is_empty(),
        "expected mid-turn compaction_update notifications"
    );
    let summary = compactions[0]["summary"][0]["text"].as_str().unwrap();
    assert!(
        summary.contains("earlier tool outputs in this turn"),
        "unexpected summary: {summary}"
    );

    // Every original tool output remains intact in durable SQLite history.
    let saved = store.load(&session.id).unwrap();
    let tool_outputs: Vec<&str> = saved
        .items
        .iter()
        .filter(|i| i["type"] == "function_call_output")
        .filter_map(|i| i["output"].as_str())
        .collect();
    assert_eq!(tool_outputs.len(), 5);
    for (i, output) in tool_outputs.iter().enumerate() {
        assert!(
            output.contains(&format!("BATCH_MARKER_{i}")),
            "missing original marker {i} in saved history"
        );
    }
}

#[tokio::test]
async fn token_calibrated_compaction_triggers_before_byte_limit_and_persists_ratio() {
    // Provider reports dense tokenization (~2.0 bytes/token) via high prompt_tokens.
    // Even with a large 4 MB max_context_bytes ceiling, calibrated token budgeting
    // triggers mid-turn compaction against compact_threshold_tokens and records
    // token telemetry in model.started / model.finished / context.compacted.
    let server = SseServer::start(|call| {
        if call <= 4 {
            let idx = call - 1;
            let path = format!("dense-{idx}.json");
            let args = json!({"path": path}).to_string();
            // Call 1 sends ~5.5 KB -> reporting 2750 prompt_tokens calibrates ~2.0 bytes/token.
            let prompt_tokens = match call {
                1 => 2_750,
                2 => 5_500,
                3 => 8_000,
                _ => 9_000,
            };
            vec![
                json!({
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": format!("dense-{idx}"),
                                "type": "function",
                                "function": {"name": "workspace_read", "arguments": args}
                            }]
                        },
                        "finish_reason": "tool_calls"
                    }]
                }),
                json!({
                    "choices": [],
                    "usage": {
                        "prompt_tokens": prompt_tokens,
                        "completion_tokens": 20,
                        "total_tokens": prompt_tokens + 20
                    }
                }),
            ]
        } else {
            chat_text_events("Token-budgeted sweep finished.", 4_000)
        }
    })
    .await;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("state");
    let work = temp.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    for i in 0..4 {
        let body = format!(
            "{{\"batch\":\"DENSE_MARKER_{i}\",\"ids\":[{}]}}",
            (0..220)
                .map(|j| format!("\"id-{i}-{j:04}-ABCDEF0123456789\""))
                .collect::<Vec<_>>()
                .join(",")
        );
        std::fs::write(work.join(format!("dense-{i}.json")), body).unwrap();
    }

    let mut config = Config::initial(work.clone(), "Dense".into(), "fixture".into());
    config.provider =
        agent_runtime::config::Provider::preset(ProviderKind::ChatCompletions, "fixture".into());
    config.provider.endpoint = server.url.clone();
    config.provider.auth = ProviderAuth::None;
    // Large byte ceiling (4 MB), tight token threshold (8,000 tokens).
    config.limits.max_context_bytes = 4_000_000;
    config.context.compact_threshold_tokens = 8_000;
    config.context.provider_compaction = false;
    config.validate(&home).unwrap();

    let store = Store::open(home).unwrap();
    let session = store.create(work, Mode::ReadOnly).unwrap();
    let (result, updates) =
        run_turn(&config, &store, &session.id, "Read 4 dense JSON files.").await;
    assert_eq!(result["stopReason"], "end_turn");
    let meta = &result["_meta"]["io.github.bkrabach.agent-runtime"];
    assert_eq!(meta["modelCalls"], 5);
    assert_eq!(meta["toolCalls"], 4);

    // Mid-turn compaction fired purely on calibrated token budget (total bytes << 4 MB).
    let compactions: Vec<_> = updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "compaction_update")
        .collect();
    assert!(
        !compactions.is_empty(),
        "expected token-driven mid-turn compaction well below 4 MB byte ceiling"
    );
    let summary = compactions[0]["summary"][0]["text"].as_str().unwrap();
    assert!(
        summary.contains("tokens"),
        "expected token summary: {summary}"
    );

    // Events include calibrated bytes_per_token, estimated_input_tokens, and token_budget.
    let events = store.events(&session.id).unwrap();
    let events = events.as_array().unwrap();
    let started: Vec<&Value> = events
        .iter()
        .filter(|e| e["kind"] == "model.started")
        .collect();
    assert_eq!(started.len(), 5);
    // Events are ordered newest-first; the latest model.started is calibrated.
    assert_eq!(started[0]["data"]["calibrator_calibrated"], true);
    assert!(
        started[0]["data"]["estimated_input_tokens"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(started[0]["data"]["token_budget"].as_u64().unwrap() > 0);
    assert_eq!(started[0]["data"]["compact_target_tokens"], 8_000);
    assert!(started[0]["data"]["bytes_per_token"].as_f64().unwrap() < 3.0);

    let compacted_events: Vec<&Value> = events
        .iter()
        .filter(|e| e["kind"] == "context.compacted")
        .collect();
    assert!(!compacted_events.is_empty());
    assert!(
        compacted_events[0]["data"]["estimated_model_tokens"]
            .as_u64()
            .unwrap()
            < compacted_events[0]["data"]["estimated_original_tokens"]
                .as_u64()
                .unwrap()
    );
    assert_eq!(compacted_events[0]["data"]["compact_target_tokens"], 8_000);

    // Calibrated ratio is persisted and loaded by subsequent turns in the same session.
    let persisted_bpt = store
        .latest_bytes_per_token(&session.id)
        .unwrap()
        .expect("expected persisted calibrated bytes_per_token");
    assert!(
        (1.5..=4.5).contains(&persisted_bpt),
        "unexpected persisted bytes_per_token: {persisted_bpt}"
    );

    // Complete original JSON outputs remain untouched in SQLite history.
    let saved = store.load(&session.id).unwrap();
    for i in 0..4 {
        assert!(
            saved.items.iter().any(|item| item["output"]
                .as_str()
                .is_some_and(|s| s.contains(&format!("DENSE_MARKER_{i}")))),
            "missing DENSE_MARKER_{i} in durable history"
        );
    }
}
