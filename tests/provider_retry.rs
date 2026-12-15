use agent_runtime::{
    config::{Config, Mode, ProviderAuth, ProviderKind},
    engine::Turn,
    mcp, observability,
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
    sync::Notify,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

enum MockResponse {
    Http {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
    DropConnection,
}

struct MockServer {
    base_url: String,
    calls: Arc<AtomicUsize>,
    first_call: Arc<Notify>,
    task: JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockServer {
    async fn start(responder: impl Fn(usize) -> MockResponse + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let first_call = Arc::new(Notify::new());
        let responder = Arc::new(responder);
        let calls_ref = calls.clone();
        let first_ref = first_call.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let calls = calls_ref.clone();
                let first = first_ref.clone();
                let responder = responder.clone();
                tokio::spawn(async move {
                    serve_once(stream, calls, first, responder).await;
                });
            }
        });
        Self {
            base_url,
            calls,
            first_call,
            task,
        }
    }
}

async fn serve_once(
    stream: TcpStream,
    calls: Arc<AtomicUsize>,
    first_call: Arc<Notify>,
    responder: Arc<dyn Fn(usize) -> MockResponse + Send + Sync>,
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
    if call == 1 {
        first_call.notify_waiters();
    }
    match responder(call) {
        MockResponse::DropConnection => {
            drop(reader);
        }
        MockResponse::Http {
            status,
            headers,
            body,
        } => {
            let reason = match status {
                200 => "OK",
                400 => "Bad Request",
                429 => "Too Many Requests",
                503 => "Service Unavailable",
                _ => "Error",
            };
            let mut raw = format!("HTTP/1.1 {status} {reason}\r\n");
            for (k, v) in headers {
                raw.push_str(&format!("{k}: {v}\r\n"));
            }
            raw.push_str(&format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            ));
            let _ = reader.into_inner().write_all(raw.as_bytes()).await;
        }
    }
}

fn gemini_sse_ok(text: &str) -> MockResponse {
    let event = json!({
        "candidates": [{
            "content": {"role": "model", "parts": [{"text": text}]},
            "finishReason": "STOP"
        }],
        "usageMetadata": {"promptTokenCount": 12, "candidatesTokenCount": 4}
    });
    MockResponse::Http {
        status: 200,
        headers: vec![("Content-Type".into(), "text/event-stream".into())],
        body: format!("data: {event}\n\n"),
    }
}

fn chat_sse_ok(text: &str) -> MockResponse {
    let chunk = json!({
        "choices": [{
            "delta": {"content": text},
            "finish_reason": "stop"
        }]
    });
    let usage = json!({
        "choices": [],
        "usage": {"prompt_tokens": 12, "completion_tokens": 4, "total_tokens": 16}
    });
    MockResponse::Http {
        status: 200,
        headers: vec![("Content-Type".into(), "text/event-stream".into())],
        body: format!("data: {chunk}\n\ndata: {usage}\n\ndata: [DONE]\n\n"),
    }
}

fn test_config(workspace: &std::path::Path, kind: ProviderKind, endpoint: String) -> Config {
    let mut config = Config::initial(workspace.to_path_buf(), "Fixture".into(), "fixture".into());
    config.mode = Mode::Ask;
    config.provider = agent_runtime::config::Provider::preset(kind, "fixture".into());
    config.provider.endpoint = endpoint;
    config.provider.auth = ProviderAuth::None;
    config.provider.reasoning_effort = None;
    config
}

async fn run_turn_with_cancel(
    config: &Config,
    store: &Store,
    session_id: &str,
    cancel: CancellationToken,
) -> (anyhow::Result<Value>, Vec<Value>) {
    let (agent_stream, client_stream) = tokio::io::duplex(256 * 1024);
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
        cancel,
        inbox,
    };
    let result = turn
        .run(vec![json!({"type": "text", "text": "hello"})])
        .await;
    peer.send(json!({"jsonrpc": "2.0", "method": "_test/flush"}))
        .await
        .unwrap();
    done_rx.await.unwrap();
    drop(peer);
    drop(connection);
    let frames = collector.await.unwrap();
    let updates = frames
        .into_iter()
        .filter(|frame| frame["method"] == "session/update")
        .map(|frame| frame["params"]["update"].clone())
        .collect();
    (result, updates)
}

fn model_failed_events(state_dir: &std::path::Path) -> Vec<Value> {
    let db = rusqlite::Connection::open(state_dir.join("history.sqlite3")).unwrap();
    let mut stmt = db
        .prepare("SELECT data FROM events WHERE kind = 'model.failed' ORDER BY seq ASC")
        .unwrap();
    stmt.query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|raw| serde_json::from_str(&raw.unwrap()).unwrap())
        .collect()
}

#[tokio::test]
async fn gemini_retries_transient_503_twice_and_succeeds_without_duplicate_output() {
    let server = MockServer::start(|call| {
        if call <= 2 {
            MockResponse::Http {
                status: 503,
                headers: vec![("Retry-After".into(), "0".into())],
                body: r#"{"error":{"message":"PRIVATE_TRANSIENT_BODY"}}"#.into(),
            }
        } else {
            gemini_sse_ok("Recovered reply")
        }
    })
    .await;
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let state_dir = temp.path().join("state");
    let store = Store::open(state_dir.clone()).unwrap();
    let session = store.create(work.clone(), Mode::Ask).unwrap();
    let config = test_config(
        &work,
        ProviderKind::Gemini,
        format!("{}/v1beta", server.base_url),
    );

    let (result, updates) =
        run_turn_with_cancel(&config, &store, &session.id, CancellationToken::new()).await;
    assert_eq!(result.unwrap()["stopReason"], "end_turn");
    assert_eq!(server.calls.load(Ordering::SeqCst), 3);
    assert!(model_failed_events(&state_dir).is_empty());

    let text_chunks: Vec<&str> = updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|u| u["content"]["text"].as_str())
        .collect();
    assert_eq!(text_chunks, vec!["Recovered reply"]);
}

#[tokio::test]
async fn chat_completions_retries_429_with_retry_after_zero_and_succeeds() {
    let server = MockServer::start(|call| {
        if call == 1 {
            MockResponse::Http {
                status: 429,
                headers: vec![("Retry-After".into(), "0".into())],
                body: r#"{"error":{"message":"PRIVATE_RATE_LIMIT"}}"#.into(),
            }
        } else {
            chat_sse_ok("Rate-limit recovered")
        }
    })
    .await;
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let state_dir = temp.path().join("state");
    let store = Store::open(state_dir.clone()).unwrap();
    let session = store.create(work.clone(), Mode::Ask).unwrap();
    let config = test_config(
        &work,
        ProviderKind::ChatCompletions,
        format!("{}/v1/chat/completions", server.base_url),
    );

    let (result, updates) =
        run_turn_with_cancel(&config, &store, &session.id, CancellationToken::new()).await;
    assert_eq!(result.unwrap()["stopReason"], "end_turn");
    assert_eq!(server.calls.load(Ordering::SeqCst), 2);
    assert!(model_failed_events(&state_dir).is_empty());

    let text_chunks: Vec<&str> = updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|u| u["content"]["text"].as_str())
        .collect();
    assert_eq!(text_chunks, vec!["Rate-limit recovered"]);
}

#[tokio::test]
async fn http_400_fails_immediately_without_retry_and_records_status_in_model_failed() {
    let server = MockServer::start(|_| MockResponse::Http {
        status: 400,
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: r#"{"error":{"type":"invalid_request_error","message":"PRIVATE_400_CANARY"}}"#.into(),
    })
    .await;
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let state_dir = temp.path().join("state");
    let store = Store::open(state_dir.clone()).unwrap();
    let session = store.create(work.clone(), Mode::Ask).unwrap();
    let config = test_config(
        &work,
        ProviderKind::Gemini,
        format!("{}/v1beta", server.base_url),
    );

    let (result, _) =
        run_turn_with_cancel(&config, &store, &session.id, CancellationToken::new()).await;
    let err = result.unwrap_err().to_string();
    assert!(err.contains("HTTP 400"), "unexpected error: {err}");
    assert!(!err.contains("PRIVATE_400_CANARY"));
    assert_eq!(server.calls.load(Ordering::SeqCst), 1);

    let failures = model_failed_events(&state_dir);
    assert_eq!(failures.len(), 1);
    assert_eq!(
        failures[0],
        json!({
            "stage": "provider_request",
            "category": "invalid_request",
            "code": "request_failed",
            "http_status": 400,
            "attempts": 1,
            "retryable": false,
        })
    );

    let report = observability::inspect(&store).unwrap();
    assert_eq!(report["latest_failure"]["category"], "invalid_request");
    assert_eq!(report["latest_failure"]["http_status"], 400);
    assert_eq!(report["latest_failure"]["attempts"], 1);
    assert_eq!(report["latest_failure"]["retryable"], false);
}

#[tokio::test]
async fn persistent_503_exhausts_retries_and_records_four_attempts() {
    let server = MockServer::start(|_| MockResponse::Http {
        status: 503,
        headers: vec![("Retry-After".into(), "0".into())],
        body: r#"{"error":{"message":"PRIVATE_503_CANARY"}}"#.into(),
    })
    .await;
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let state_dir = temp.path().join("state");
    let store = Store::open(state_dir.clone()).unwrap();
    let session = store.create(work.clone(), Mode::Ask).unwrap();
    let config = test_config(
        &work,
        ProviderKind::Gemini,
        format!("{}/v1beta", server.base_url),
    );

    let (result, _) =
        run_turn_with_cancel(&config, &store, &session.id, CancellationToken::new()).await;
    let err = result.unwrap_err().to_string();
    assert!(err.contains("HTTP 503"), "unexpected error: {err}");
    assert!(!err.contains("PRIVATE_503_CANARY"));
    assert_eq!(server.calls.load(Ordering::SeqCst), 4);

    let failures = model_failed_events(&state_dir);
    assert_eq!(failures.len(), 1);
    assert_eq!(
        failures[0],
        json!({
            "stage": "provider_request",
            "category": "provider_unavailable",
            "code": "request_failed",
            "http_status": 503,
            "attempts": 4,
            "retryable": true,
        })
    );
    assert!(!failures[0].to_string().contains("PRIVATE_503_CANARY"));
}

#[tokio::test]
async fn cancellation_interrupts_retry_backoff_sleep_immediately() {
    let server = MockServer::start(|_| MockResponse::Http {
        status: 503,
        headers: vec![("Retry-After".into(), "30".into())],
        body: String::new(),
    })
    .await;
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let state_dir = temp.path().join("state");
    let store = Store::open(state_dir.clone()).unwrap();
    let session = store.create(work.clone(), Mode::Ask).unwrap();
    let config = test_config(
        &work,
        ProviderKind::Gemini,
        format!("{}/v1beta", server.base_url),
    );

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let first_call = server.first_call.clone();
    tokio::spawn(async move {
        first_call.notified().await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        cancel_trigger.cancel();
    });

    let started = std::time::Instant::now();
    let (result, _) = run_turn_with_cancel(&config, &store, &session.id, cancel).await;
    let elapsed = started.elapsed();

    assert_eq!(result.unwrap()["stopReason"], "cancelled");
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "cancellation waited too long: {elapsed:?}"
    );
    assert_eq!(server.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn pre_response_connection_drop_retries_and_succeeds() {
    let server = MockServer::start(|call| {
        if call == 1 {
            MockResponse::DropConnection
        } else {
            gemini_sse_ok("Recovered after connection reset")
        }
    })
    .await;
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let state_dir = temp.path().join("state");
    let store = Store::open(state_dir.clone()).unwrap();
    let session = store.create(work.clone(), Mode::Ask).unwrap();
    let config = test_config(
        &work,
        ProviderKind::Gemini,
        format!("{}/v1beta", server.base_url),
    );

    let (result, updates) =
        run_turn_with_cancel(&config, &store, &session.id, CancellationToken::new()).await;
    assert_eq!(result.unwrap()["stopReason"], "end_turn");
    assert_eq!(server.calls.load(Ordering::SeqCst), 2);
    let text_chunks: Vec<&str> = updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|u| u["content"]["text"].as_str())
        .collect();
    assert_eq!(text_chunks, vec!["Recovered after connection reset"]);
}
