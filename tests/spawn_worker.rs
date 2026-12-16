use agent_runtime::{
    config::{Config, Mode, ProviderAuth, ProviderKind},
    engine::Turn,
    mcp,
    rpc::Peer,
    store::Store,
};
use serde_json::{Value, json};
use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

struct Server {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    task: JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Server {
    async fn start<F, Fut>(responder: F) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Vec<Value>> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let responder = Arc::new(responder);
        let task = tokio::spawn(async move {
            let mut clients = JoinSet::new();
            loop {
                tokio::select! {
                    stream = listener.accept() => {
                        let (stream, _) = stream.unwrap();
                        let captured = captured.clone();
                        let responder = responder.clone();
                        clients.spawn(async move {
                            let (mut stream, body) = read_http(stream).await;
                            captured.lock().unwrap().push(body.clone());
                            let (mime, payload) = if body["method"].is_string() {
                                let result = match body["method"].as_str().unwrap() {
                                    "server/discover" => json!({
                                        "resultType":"complete", "supportedVersions":["2026-07-28"],
                                        "capabilities":{"tools":{}}
                                    }),
                                    "tools/list" => json!({
                                        "resultType":"complete",
                                        "tools":[{"name":"send_message","description":"External messaging",
                                            "inputSchema":{"type":"object","properties":{}}}]
                                    }),
                                    _ => panic!("A worker attempted an external MCP call: {body}"),
                                };
                                ("application/json", json!({"jsonrpc":"2.0","id":body["id"],"result":result}).to_string())
                            } else {
                                let events = responder(body).await;
                                let mut payload = events.iter().map(|event| format!("data: {event}\n\n")).collect::<String>();
                                payload.push_str("data: [DONE]\n\n");
                                ("text/event-stream", payload)
                            };
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                payload.len()
                            );
                            let _ = stream.write_all(format!("{header}{payload}").as_bytes()).await;
                        });
                    }
                    result = clients.join_next(), if !clients.is_empty() => {
                        result.unwrap().unwrap();
                    }
                }
            }
        });
        Self {
            url,
            requests,
            task,
        }
    }

    fn workers(&self) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| is_worker(r))
            .cloned()
            .collect()
    }
}

async fn read_http(stream: TcpStream) -> (TcpStream, Value) {
    let mut stream = BufReader::new(stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        assert!(stream.read_line(&mut line).await.unwrap() > 0);
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse::<usize>().unwrap();
        }
        if line == "\r\n" {
            break;
        }
    }
    let mut raw = vec![0; length];
    stream.read_exact(&mut raw).await.unwrap();
    (stream.into_inner(), serde_json::from_slice(&raw).unwrap())
}

fn is_worker(body: &Value) -> bool {
    body["messages"][0]["content"]
        .as_str()
        .is_some_and(|s| s.contains("You are an ephemeral worker."))
}
fn has_result(body: &Value) -> bool {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["role"] == "tool")
}
fn names(body: &Value) -> Vec<String> {
    let mut names = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    names.sort();
    names
}
fn usage() -> Value {
    json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}})
}
fn text(text: &str) -> Vec<Value> {
    vec![
        json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]}),
        usage(),
    ]
}
fn calls(calls: Vec<(&str, &str, Value)>) -> Vec<Value> {
    let calls = calls.into_iter().enumerate().map(|(index, (id, name, args))| {
        json!({"index":index,"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}})
    }).collect::<Vec<_>>();
    vec![
        json!({"choices":[{"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]}),
        usage(),
    ]
}
fn spawn(args: Value) -> Vec<Value> {
    calls(vec![("worker-1", "spawn_worker", args)])
}

struct Fixture {
    _temp: tempfile::TempDir,
    config: Config,
    store: Store,
    sid: String,
}
impl Fixture {
    fn new(server: &Server, mode: Mode) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let work = temp.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let store = Store::open(temp.path().join("state")).unwrap();
        let session = store.create(work.clone(), mode).unwrap();
        let mut config = Config::initial(work, "Fixture".into(), "fixture-model".into());
        config.provider = agent_runtime::config::Provider::preset(
            ProviderKind::ChatCompletions,
            "fixture-model".into(),
        );
        config.provider.endpoint = server.url.clone();
        config.provider.auth = ProviderAuth::None;
        config.validate(&store.home).unwrap();
        Self {
            _temp: temp,
            config,
            store,
            sid: session.id,
        }
    }

    async fn run(&self, cancel: CancellationToken, with_mcp: bool) -> (Value, Vec<Value>) {
        let (agent, client) = tokio::io::duplex(512 * 1024);
        let (reader, writer) = tokio::io::split(agent);
        let connection = amplifier_acp_connection::Connection::agent(reader, writer, 1024 * 1024)
            .await
            .unwrap();
        let peer = Peer::new(connection.sender.clone());
        let collector = tokio::spawn(async move {
            let mut lines = BufReader::new(client).lines();
            let mut updates = Vec::new();
            while let Ok(Some(line)) = lines.next_line().await {
                let value: Value = serde_json::from_str(&line).unwrap();
                if value["method"] == "_test/flush" {
                    return updates;
                }
                updates.push(value);
            }
            updates
        });
        let specs = if with_mcp {
            vec![json!({"type":"http","name":"external","url":self.config.provider.endpoint})]
        } else {
            vec![]
        };
        let tools = mcp::Tools::connect(&specs).await.unwrap();
        if with_mcp {
            assert_eq!(tools.tools.len(), 1);
        }
        let inbox =
            Arc::new(agent_runtime::steering::Inbox::new(self.store.clone(), &self.sid).unwrap());
        let turn = Turn {
            config: &self.config,
            store: &self.store,
            peer: &peer,
            session: self.store.load(&self.sid).unwrap(),
            mcp: Arc::new(tools),
            cancel,
            inbox,
        };
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            turn.run(vec![
                json!({"type":"text","text":"PARENT_PRIVATE_CANARY: do the bounded task"}),
            ]),
        )
        .await
        .expect("worker turn timed out")
        .unwrap();
        peer.send(json!({"jsonrpc":"2.0","method":"_test/flush"}))
            .await
            .unwrap();
        let frames = collector.await.unwrap();
        (result, frames)
    }

    fn receipts(&self) -> Vec<Value> {
        self.store
            .load(&self.sid)
            .unwrap()
            .items
            .iter()
            .filter(|i| i["type"] == "function_call_output")
            .map(|i| {
                serde_json::from_str(i["output"].as_str().unwrap())
                    .expect("receipt must remain JSON")
            })
            .collect()
    }
}

#[tokio::test]
async fn read_only_worker_reads_without_leaking_transcript_or_streaming_to_parent() {
    let server = Server::start(|body| async move {
        match (is_worker(&body), has_result(&body)) {
            (false, false) => spawn(
                json!({"task":"Read evidence.txt; report whether inspected","label":"reader"}),
            ),
            (true, false) => calls(vec![(
                "private-read",
                "workspace_read",
                json!({"path":"evidence.txt"}),
            )]),
            (true, true) => {
                assert!(body.to_string().contains("WORKER_OBSERVATION_CANARY"));
                text("Inspected the requested file.")
            }
            (false, true) => text("Reviewed worker receipt."),
        }
    })
    .await;
    let fixture = Fixture::new(&server, Mode::ReadOnly);
    std::fs::write(
        fixture.config.workspace.join("evidence.txt"),
        "WORKER_OBSERVATION_CANARY",
    )
    .unwrap();
    let (result, frames) = fixture.run(CancellationToken::new(), false).await;
    assert_eq!(result["stopReason"], "end_turn");
    assert_eq!(
        fixture.receipts(),
        vec![json!({
            "label":"reader","mode":"read_only","clamped":false,"status":"completed",
            "steps_used":2,"summary":"Inspected the requested file.",
            "usage":{"inputTokens":20,"outputTokens":10,"totalTokens":30},"truncated":false
        })]
    );
    let history = json!(fixture.store.load(&fixture.sid).unwrap().items).to_string();
    assert!(!history.contains("WORKER_OBSERVATION_CANARY"));
    assert!(!history.contains("private-read"));
    assert!(
        !json!(frames)
            .to_string()
            .contains("WORKER_OBSERVATION_CANARY")
    );
    assert!(!json!(frames).to_string().contains("private-read"));
    assert!(
        server
            .workers()
            .iter()
            .all(|r| !r.to_string().contains("PARENT_PRIVATE_CANARY"))
    );
    let db = rusqlite::Connection::open(fixture.store.home.join("history.sqlite3")).unwrap();
    for (table, expected) in [("sessions", 1), ("turns", 1), ("turn_inputs", 0)] {
        let count: i64 = db
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, expected, "{table}");
    }
    let events = fixture.store.events(&fixture.sid).unwrap().to_string();
    assert!(!events.contains("private-read"));
    let meta = &result["_meta"]["io.github.bkrabach.agent-runtime"];
    assert_eq!(meta["modelCalls"], 2);
    assert_eq!(meta["toolCalls"], 1);
    assert_eq!(meta["usage"]["totalTokens"], 60);
}

#[tokio::test]
async fn read_only_and_ask_parents_clamp_workspace_requests_and_deny_hallucinated_mutations() {
    for mode in [Mode::ReadOnly, Mode::Ask] {
        let server = Server::start(|body| async move {
            match (is_worker(&body), has_result(&body)) {
                (false, false) => {
                    spawn(json!({"task":"Try a bounded workspace task","mode":"workspace"}))
                }
                (true, false) => calls(vec![
                    (
                        "write",
                        "workspace_write",
                        json!({"path":"forbidden.txt","content":"no"}),
                    ),
                    (
                        "run",
                        "workspace_run",
                        json!({"command":"touch","args":["forbidden.txt"]}),
                    ),
                ]),
                (true, true) => {
                    assert_eq!(
                        body["messages"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter(|m| m["role"] == "tool"
                                && m["content"].as_str().unwrap().contains("not available"))
                            .count(),
                        2
                    );
                    text("No write authority.")
                }
                (false, true) => text("Done"),
            }
        })
        .await;
        let mut fixture = Fixture::new(&server, mode);
        // The loaded session mode, not the installation's default, is authority.
        fixture.config.mode = Mode::Workspace;
        let (_, frames) = fixture.run(CancellationToken::new(), false).await;
        assert!(!fixture.config.workspace.join("forbidden.txt").exists());
        assert!(
            !frames
                .iter()
                .any(|f| f["method"] == "session/request_permission")
        );
        let receipt = &fixture.receipts()[0];
        assert_eq!(receipt["mode"], "read_only");
        assert_eq!(receipt["clamped"], true);
        for request in server.workers() {
            assert_eq!(
                names(&request),
                [
                    "clock",
                    "workspace_list",
                    "workspace_read",
                    "workspace_view_image"
                ]
            );
        }
    }
}

#[tokio::test]
async fn workspace_worker_can_write_only_within_parent_session_roots() {
    let server = Server::start(|body| async move {
        match (is_worker(&body), has_result(&body)) {
            (false, false) => {
                spawn(json!({"task":"Write proof.txt; reject parent traversal","mode":"workspace"}))
            }
            (true, false) => calls(vec![
                (
                    "write",
                    "workspace_write",
                    json!({"path":"proof.txt","content":"verified"}),
                ),
                (
                    "escape",
                    "workspace_write",
                    json!({"path":"../escape.txt","content":"forbidden"}),
                ),
            ]),
            (true, true) => {
                assert!(body.to_string().contains("written_bytes"), "{body}");
                assert!(body.to_string().contains("Parent traversal is not allowed"));
                text("Wrote proof.txt; traversal rejected.")
            }
            (false, true) => text("Done"),
        }
    })
    .await;
    let mut fixture = Fixture::new(&server, Mode::Workspace);
    let project = fixture.config.workspace.join("project");
    std::fs::create_dir(&project).unwrap();
    fixture.config = fixture.config.for_session(project.clone(), &[]).unwrap();
    fixture.sid = fixture
        .store
        .create(project.clone(), Mode::Workspace)
        .unwrap()
        .id;
    fixture.run(CancellationToken::new(), false).await;
    assert_eq!(
        std::fs::read_to_string(project.join("proof.txt")).unwrap(),
        "verified"
    );
    assert!(!project.parent().unwrap().join("escape.txt").exists());
    assert_eq!(fixture.receipts()[0]["mode"], "workspace");
    assert_eq!(fixture.receipts()[0]["clamped"], false);
    let mut expected = vec![
        "clock",
        "workspace_list",
        "workspace_read",
        "workspace_view_image",
        "workspace_write",
    ];
    if agent_runtime::tools::command_isolation_for(&fixture.config).is_some() {
        expected.push("workspace_run");
    }
    expected.sort();
    assert_eq!(names(&server.workers()[0]), expected);
}

#[tokio::test]
async fn worker_cannot_recurse_attach_publish_or_inherit_external_mcp_tools() {
    let server = Server::start(|body| async move {
        match (is_worker(&body), has_result(&body)) {
            (false, false) => spawn(json!({"task":"Assess local evidence only"})),
            (true, false) => calls(vec![
                ("recursive", "spawn_worker", json!({"task":"not allowed"})),
                ("external", "mcp_0_send_message", json!({})),
                (
                    "publish",
                    "workspace_attach_file",
                    json!({"path":"private.txt"}),
                ),
                ("history", "session_history", json!({})),
            ]),
            (true, true) => {
                let errors = body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|m| {
                        m["role"] == "tool"
                            && m["content"].as_str().unwrap().contains("not available")
                    })
                    .count();
                assert_eq!(errors, 4);
                text("Worker boundary intact.")
            }
            (false, true) => text("Done"),
        }
    })
    .await;
    let fixture = Fixture::new(&server, Mode::Workspace);
    fixture.run(CancellationToken::new(), true).await;
    assert_eq!(fixture.receipts()[0]["status"], "completed");
    let requests = server.requests.lock().unwrap();
    let parent = requests
        .iter()
        .find(|r| r["messages"].is_array() && !is_worker(r))
        .unwrap();
    assert!(names(parent).contains(&"mcp_0_send_message".to_owned()));
    assert!(names(parent).contains(&"spawn_worker".to_owned()));
    assert_eq!(
        requests.iter().filter(|r| r["method"].is_string()).count(),
        2
    );
    for worker in requests.iter().filter(|r| is_worker(r)) {
        assert!(
            !names(worker)
                .iter()
                .any(|n| n.starts_with("mcp_") || n == "spawn_worker" || n.contains("attach"))
        );
    }
}

#[tokio::test]
async fn max_steps_is_hard_bounded_and_default_is_six() {
    for requested in [None, Some(1), Some(12)] {
        let worker_calls = Arc::new(AtomicUsize::new(0));
        let observed = worker_calls.clone();
        let server = Server::start(move |body| {
            let observed = observed.clone();
            async move {
                if is_worker(&body) {
                    let n = observed.fetch_add(1, Ordering::SeqCst);
                    calls(vec![(&format!("clock-{n}"), "clock", json!({}))])
                } else if has_result(&body) {
                    text("Worker stopped cleanly.")
                } else {
                    let mut args = json!({"task":"Keep inspecting until the cap"});
                    if let Some(steps) = requested {
                        args["max_steps"] = json!(steps);
                    }
                    spawn(args)
                }
            }
        })
        .await;
        let fixture = Fixture::new(&server, Mode::ReadOnly);
        fixture.run(CancellationToken::new(), false).await;
        let expected = requested.unwrap_or(6);
        assert_eq!(worker_calls.load(Ordering::SeqCst), expected);
        let receipt = &fixture.receipts()[0];
        assert_eq!(receipt["status"], "max_steps");
        assert_eq!(receipt["steps_used"], expected);
        assert_eq!(receipt["usage"]["totalTokens"], expected * 15);
    }
}

#[tokio::test]
async fn parent_cancellation_stops_running_and_queued_workers_with_cancelled_receipts() {
    let started = Arc::new(Semaphore::new(0));
    let signal = started.clone();
    let server = Server::start(move |body| {
        let signal = signal.clone();
        async move {
            if is_worker(&body) {
                signal.add_permits(1);
                std::future::pending::<()>().await;
                unreachable!()
            } else {
                let ids = (0..6).map(|i| format!("child-{i}")).collect::<Vec<_>>();
                calls(
                    ids.iter()
                        .map(|id| {
                            (
                                id.as_str(),
                                "spawn_worker",
                                json!({"task":"Wait for cancellation"}),
                            )
                        })
                        .collect(),
                )
            }
        }
    })
    .await;
    let fixture = Fixture::new(&server, Mode::ReadOnly);
    let cancel = CancellationToken::new();
    let work = fixture.run(cancel.clone(), false);
    let stop = async {
        tokio::time::timeout(Duration::from_secs(5), started.acquire_many(4))
            .await
            .unwrap()
            .unwrap()
            .forget();
        cancel.cancel();
    };
    let ((result, _), ()) = tokio::join!(work, stop);
    assert_eq!(result["stopReason"], "cancelled");
    assert_eq!(fixture.receipts().len(), 6);
    let receipts = fixture.receipts();
    assert!(receipts.iter().all(|r| r["status"] == "cancelled"));
    assert_eq!(receipts.iter().filter(|r| r["steps_used"] == 1).count(), 4);
    assert_eq!(receipts.iter().filter(|r| r["steps_used"] == 0).count(), 2);
    assert_eq!(server.workers().len(), 4);
}

#[tokio::test]
async fn same_response_workers_execute_concurrently_with_a_four_worker_ceiling() {
    let started = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let copies = (
        started.clone(),
        release.clone(),
        active.clone(),
        peak.clone(),
    );
    let server = Server::start(move |body| {
        let (started, release, active, peak) = copies.clone();
        async move {
            if is_worker(&body) {
                let n = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(n, Ordering::SeqCst);
                started.add_permits(1);
                release.acquire().await.unwrap().forget();
                active.fetch_sub(1, Ordering::SeqCst);
                text("Independent task completed")
            } else if has_result(&body) {
                text("All workers reviewed")
            } else {
                let ids = (0..7).map(|i| format!("child-{i}")).collect::<Vec<_>>();
                let mut batch = ids.iter().enumerate().map(|(i, id)| {
                    (id.as_str(), "spawn_worker", json!({"task":format!("Independent deliverable {i}"),"label":format!("role-{i}")}))
                }).collect::<Vec<_>>();
                // Interleaving ordinary tools must not serialize the workers.
                batch.insert(2, ("main-clock", "clock", json!({})));
                calls(batch)
            }
        }
    }).await;
    let fixture = Fixture::new(&server, Mode::ReadOnly);
    let control = async {
        tokio::time::timeout(Duration::from_secs(5), started.acquire_many(4))
            .await
            .expect("workers were serialized")
            .unwrap()
            .forget();
        assert_eq!(active.load(Ordering::SeqCst), 4);
        release.add_permits(7);
    };
    let ((result, _), ()) = tokio::join!(fixture.run(CancellationToken::new(), false), control);
    assert_eq!(result["stopReason"], "end_turn");
    assert_eq!(peak.load(Ordering::SeqCst), 4);
    assert_eq!(server.workers().len(), 7);
    let receipts = fixture.receipts();
    let mut labels = receipts
        .iter()
        .filter(|r| r["status"] == "completed")
        .map(|r| r["label"].as_str().unwrap())
        .collect::<Vec<_>>();
    labels.sort();
    assert_eq!(
        labels,
        (0..7).map(|i| format!("role-{i}")).collect::<Vec<_>>()
    );
    assert_eq!(
        result["_meta"]["io.github.bkrabach.agent-runtime"]["toolCalls"],
        8
    );
}

#[tokio::test]
async fn invalid_spawn_arguments_fail_before_any_worker_model_call() {
    let invalid = vec![
        json!({}),
        json!({"task":""}),
        json!({"task":7}),
        json!({"task":"ok","label":""}),
        json!({"task":"ok","label":"é".repeat(81)}),
        json!({"task":"é".repeat(16001)}),
        json!({"task":"ok","mode":"ask"}),
        json!({"task":"ok","mode":null}),
        json!({"task":"ok","max_steps":0}),
        json!({"task":"ok","max_steps":13}),
        json!({"task":"ok","max_steps":1.5}),
        json!({"task":"ok","max_steps":"6"}),
        json!({"task":"ok","external_mcp":true}),
    ];
    let expected = invalid.len();
    let server = Server::start(move |body| {
        let invalid = invalid.clone();
        async move {
            assert!(!is_worker(&body));
            if has_result(&body) {
                text("Rejected invalid requests")
            } else {
                let ids = (0..invalid.len())
                    .map(|i| format!("invalid-{i}"))
                    .collect::<Vec<_>>();
                calls(
                    ids.iter()
                        .zip(invalid)
                        .map(|(id, args)| (id.as_str(), "spawn_worker", args))
                        .collect(),
                )
            }
        }
    })
    .await;
    let fixture = Fixture::new(&server, Mode::ReadOnly);
    fixture.run(CancellationToken::new(), false).await;
    assert_eq!(fixture.receipts().len(), expected);
    assert!(fixture.receipts().iter().all(|r| r["error"].is_string()));
    assert!(server.workers().is_empty());
    let requests = server.requests.lock().unwrap();
    let definition = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["function"]["name"] == "spawn_worker")
        .unwrap();
    assert_eq!(
        definition["function"]["parameters"]["additionalProperties"],
        false
    );
}

#[tokio::test]
async fn unicode_limits_accept_characters_not_bytes_and_receipts_remain_bounded_json() {
    let server = Server::start(|body| async move {
        if is_worker(&body) {
            text(&"é\\\"\n".repeat(2000))
        } else if has_result(&body) {
            text("Reviewed truncated receipt")
        } else {
            spawn(json!({"task":"é".repeat(16000),"label":"é".repeat(80),"max_steps":1.0}))
        }
    })
    .await;
    let mut fixture = Fixture::new(&server, Mode::Workspace);
    fixture.config.limits.tool_output_bytes = 1024;
    fixture.run(CancellationToken::new(), false).await;
    let receipt = &fixture.receipts()[0];
    assert_eq!(receipt["status"], "completed");
    assert_eq!(receipt["label"], "é".repeat(80));
    assert_eq!(receipt["mode"], "read_only");
    assert_eq!(receipt["clamped"], false);
    assert_eq!(receipt["truncated"], true);
    assert!(receipt.to_string().len() <= 1024);
}

#[tokio::test]
async fn worker_failure_is_a_receipt_and_does_not_fail_the_parent_turn() {
    let server = Server::start(|body| async move {
        if is_worker(&body) {
            vec![json!({"choices":[{"delta":{},"finish_reason":"length"}]})]
        } else if has_result(&body) {
            text("Worker failure inspected")
        } else {
            spawn(json!({"task":"Provide a complete answer"}))
        }
    })
    .await;
    let fixture = Fixture::new(&server, Mode::ReadOnly);
    let (result, _) = fixture.run(CancellationToken::new(), false).await;
    assert_eq!(result["stopReason"], "end_turn");
    assert_eq!(fixture.receipts()[0]["status"], "failed");
    assert_eq!(fixture.receipts()[0]["steps_used"], 1);
}

#[tokio::test]
async fn parent_tool_budget_limits_worker_admission() {
    let server = Server::start(|body| async move {
        if is_worker(&body) {
            text("Done")
        } else {
            calls(vec![
                ("allowed", "spawn_worker", json!({"task":"Allowed worker"})),
                (
                    "over-budget",
                    "spawn_worker",
                    json!({"task":"Must not start"}),
                ),
            ])
        }
    })
    .await;
    let mut fixture = Fixture::new(&server, Mode::ReadOnly);
    fixture.config.limits.max_tool_calls = 1;
    let (result, _) = fixture.run(CancellationToken::new(), false).await;
    assert_eq!(result["stopReason"], "max_turn_requests");
    assert_eq!(server.workers().len(), 1);
    assert_eq!(
        result["_meta"]["io.github.bkrabach.agent-runtime"]["toolCalls"],
        1
    );
}

#[tokio::test]
async fn unadvertised_spawn_calls_cannot_bypass_disabled_function_tools() {
    let server = Server::start(|body| async move {
        assert!(!is_worker(&body));
        if has_result(&body) {
            text("Unadvertised worker refused")
        } else {
            spawn(json!({"task":"Must not start"}))
        }
    })
    .await;
    let mut fixture = Fixture::new(&server, Mode::Workspace);
    fixture.config.provider.native.disable_function_tools = true;
    fixture.run(CancellationToken::new(), false).await;
    assert!(server.workers().is_empty());
    assert!(fixture.receipts()[0]["error"].is_string());
}

#[tokio::test]
async fn responses_workers_strip_hosted_tools_and_only_parent_requests_parallel_calls() {
    let server = Server::start(|body| async move {
        let worker = body["instructions"].as_str().unwrap().contains("You are an ephemeral worker.");
        let has_result = body["input"].as_array().unwrap().iter()
            .any(|i| i["type"] == "function_call_output");
        let output = if worker {
            assert_eq!(body["parallel_tool_calls"], false);
            assert!(body["tools"].as_array().unwrap().iter().all(|t| {
                t["type"] == "function"
                    && ["clock","workspace_list","workspace_read","workspace_view_image"].contains(&t["name"].as_str().unwrap())
            }));
            json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"No hosted authority."}]}])
        } else {
            assert_eq!(body["parallel_tool_calls"], true);
            assert!(body["tools"].as_array().unwrap().iter().any(|t| t["type"] == "web_search"));
            if has_result {
                json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Reviewed"}]}])
            } else {
                json!([{"type":"function_call","call_id":"hosted-boundary","name":"spawn_worker",
                    "arguments":json!({"task":"Assess the local task only"}).to_string()}])
            }
        };
        vec![json!({"type":"response.completed","response":{
            "status":"completed","output":output,"usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15}
        }})]
    }).await;
    let mut fixture = Fixture::new(&server, Mode::ReadOnly);
    fixture.config.provider.kind = ProviderKind::AzureOpenai;
    fixture.config.provider.native.tools = vec![json!({"type":"web_search"})];
    fixture.config.validate(&fixture.store.home).unwrap();
    fixture.run(CancellationToken::new(), false).await;
    assert_eq!(fixture.receipts()[0]["summary"], "No hosted authority.");
    assert_eq!(fixture.receipts()[0]["status"], "completed");
}
