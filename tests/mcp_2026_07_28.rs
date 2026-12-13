use agent_runtime::mcp::Tools;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{Mutex, Notify},
    task::{JoinHandle, JoinSet},
};

#[derive(Clone)]
struct CapturedRequest {
    headers: BTreeMap<String, String>,
    body: Value,
}

#[derive(Clone, Copy)]
enum ServerBehavior {
    Modern {
        with_tasks: bool,
        sse_call: bool,
        drop_tool_call: bool,
    },
    LegacyRpcNotFound,
    LegacyHttp400Plain,
    LegacyHttp404Rpc,
    DiscoverLegacyOnly,
    UnsupportedModernOnly,
    UnsupportedWithHandshakeFallback,
}

struct WireFixture {
    url: String,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    started: Arc<Notify>,
    release: Arc<Notify>,
    task: JoinHandle<()>,
}

impl Drop for WireFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl WireFixture {
    async fn start(behavior: ServerBehavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let copies = (requests.clone(), started.clone(), release.clone());
        let task = tokio::spawn(async move {
            let mut clients = JoinSet::new();
            loop {
                tokio::select! {
                    stream = listener.accept() => {
                        let (stream, _) = stream.unwrap();
                        let (requests, started, release) = copies.clone();
                        clients.spawn(async move {
                            handle_http(stream, requests, started, release, behavior).await;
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
            started,
            release,
            task,
        }
    }

    async fn connect(&self) -> anyhow::Result<Tools> {
        Tools::connect(&[json!({
            "type": "http",
            "name": "modern-fixture",
            "url": self.url,
            "headers": [{"name": "Authorization", "value": "Bearer fixture-token"}]
        })])
        .await
    }
}

async fn write_http(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
) {
    let mut header_block = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        header_block.push_str(&format!("{k}: {v}\r\n"));
    }
    header_block.push_str("\r\n");
    header_block.push_str(body);
    let _ = stream.write_all(header_block.as_bytes()).await;
}

async fn handle_http(
    stream: TcpStream,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    started: Arc<Notify>,
    release: Arc<Notify>,
    behavior: ServerBehavior,
) {
    let mut stream = BufReader::new(stream);
    let mut headers = BTreeMap::new();
    let mut first = true;
    loop {
        let mut line = String::new();
        if stream.read_line(&mut line).await.unwrap() == 0 {
            return;
        }
        if first {
            first = false;
            continue;
        }
        if line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let length = headers
        .get("content-length")
        .unwrap()
        .parse::<usize>()
        .unwrap();
    let mut raw = vec![0; length];
    stream.read_exact(&mut raw).await.unwrap();
    let body: Value = serde_json::from_slice(&raw).unwrap();
    requests.lock().await.push(CapturedRequest {
        headers: headers.clone(),
        body: body.clone(),
    });
    let method = body["method"].as_str().unwrap_or("");
    let id = &body["id"];

    match behavior {
        ServerBehavior::Modern {
            with_tasks,
            sse_call,
            drop_tool_call,
        } => {
            // Verify 2026-07-28 per-request envelope and routing headers on every request.
            assert_eq!(
                headers.get("mcp-protocol-version").map(String::as_str),
                Some("2026-07-28")
            );
            assert_eq!(headers.get("mcp-method").map(String::as_str), Some(method));
            assert!(
                !headers.contains_key("mcp-session-id"),
                "2026-07-28 client must not send Mcp-Session-Id"
            );
            let meta = &body["params"]["_meta"];
            assert_eq!(
                meta["io.modelcontextprotocol/protocolVersion"],
                "2026-07-28"
            );
            assert_eq!(
                meta["io.modelcontextprotocol/clientInfo"]["name"],
                "agent-runtime"
            );
            assert_eq!(
                meta["io.modelcontextprotocol/clientCapabilities"]["extensions"]["io.modelcontextprotocol/tasks"],
                json!({})
            );

            match method {
                "server/discover" => {
                    let mut caps = json!({"tools": {}});
                    if with_tasks {
                        caps["extensions"] = json!({"io.modelcontextprotocol/tasks": {}});
                    }
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "resultType": "complete",
                            "supportedVersions": ["2025-11-25", "2026-07-28"],
                            "capabilities": caps,
                            "instructions": "Use modern fixture tools.",
                            "ttlMs": -10,
                            "cacheScope": "user",
                            "_meta": {
                                "io.modelcontextprotocol/serverInfo": {
                                    "name": "modern-wire-server",
                                    "version": "2.3.0"
                                }
                            }
                        }
                    })
                    .to_string();
                    // Even if a server includes Mcp-Session-Id, modern mode ignores it.
                    write_http(
                        stream.get_mut(),
                        "200 OK",
                        "application/json",
                        &[("Mcp-Session-Id", "ignored-in-modern-mode")],
                        &resp,
                    )
                    .await;
                }
                "tools/list" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "resultType": "complete",
                            "ttlMs": 30000,
                            "cacheScope": "global",
                            "tools": [
                                {
                                    "name": "routed_read",
                                    "description": "Read with x-mcp-header params",
                                    "inputSchema": {
                                        "type": "object",
                                        "properties": {
                                            "tenant": { "type": "string", "x-mcp-header": "Tenant-Id" },
                                            "limit": { "type": "integer", "x-mcp-header": "Page-Limit" },
                                            "exact": { "type": "boolean", "x-mcp-header": "Exact-Match" },
                                            "optionalTag": { "type": "string", "x-mcp-header": "Optional-Tag" }
                                        }
                                    },
                                    "annotations": { "readOnlyHint": true }
                                },
                                {
                                    "name": "caf\u{00e9}_tool",
                                    "description": "Non-ASCII name tool",
                                    "inputSchema": { "type": "object", "properties": {} },
                                    "annotations": { "readOnlyHint": true }
                                },
                                {
                                    "name": "invalid_header_tool",
                                    "description": "Must be dropped per 2026-07-28 spec",
                                    "inputSchema": {
                                        "type": "object",
                                        "properties": {
                                            "ratio": { "type": "number", "x-mcp-header": "Bad-Float" }
                                        }
                                    },
                                    "annotations": { "readOnlyHint": true }
                                },
                                {
                                    "name": "needs_input",
                                    "description": "Returns input_required",
                                    "inputSchema": { "type": "object", "properties": {} },
                                    "annotations": { "readOnlyHint": false }
                                },
                                {
                                    "name": "start_job",
                                    "description": "Returns task handle",
                                    "inputSchema": { "type": "object", "properties": {} },
                                    "annotations": { "readOnlyHint": false }
                                },
                                {
                                    "name": "slow_modern",
                                    "description": "Waits until released or aborted",
                                    "inputSchema": { "type": "object", "properties": {} },
                                    "annotations": { "readOnlyHint": false }
                                }
                            ]
                        }
                    })
                    .to_string();
                    write_http(stream.get_mut(), "200 OK", "application/json", &[], &resp).await;
                }
                "tools/call" => {
                    let tool_name = body["params"]["name"].as_str().unwrap();
                    if drop_tool_call && tool_name == "slow_modern" {
                        // Simulate a mid-stream HTTP drop without a terminal response.
                        let _ = stream
                            .get_mut()
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"jsonrpc\":")
                            .await;
                        return;
                    }
                    if tool_name == "slow_modern" {
                        started.notify_one();
                        release.notified().await;
                    }
                    let result = match tool_name {
                        "needs_input" => json!({
                            "resultType": "input_required",
                            "inputRequests": {
                                "confirm": {
                                    "method": "elicitation/create",
                                    "params": { "message": "Approve external export?" }
                                }
                            },
                            "requestState": "opaque-state-token-123"
                        }),
                        "start_job" => json!({
                            "resultType": "task",
                            "taskId": "job-42",
                            "status": "working",
                            "statusMessage": "Indexing mailbox",
                            "createdAt": "2026-07-28T00:00:00Z",
                            "lastUpdatedAt": "2026-07-28T00:00:01Z",
                            "ttlMs": 60000,
                            "pollIntervalMs": 1000
                        }),
                        _ => json!({
                            "resultType": "complete",
                            "content": [{"type": "text", "text": format!("called:{tool_name}")}],
                            "isError": false
                        }),
                    };
                    let envelope = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result
                    })
                    .to_string();
                    if sse_call {
                        let sse_body =
                            format!("id: 1\ndata:\n\nid: 2\nevent: message\ndata: {envelope}\n\n");
                        write_http(
                            stream.get_mut(),
                            "200 OK",
                            "text/event-stream; charset=utf-8",
                            &[],
                            &sse_body,
                        )
                        .await;
                    } else {
                        write_http(
                            stream.get_mut(),
                            "200 OK",
                            "application/json",
                            &[],
                            &envelope,
                        )
                        .await;
                    }
                }
                "tasks/get" => {
                    let task_id = body["params"]["taskId"].as_str().unwrap();
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "resultType": "complete",
                            "taskId": task_id,
                            "status": "completed",
                            "createdAt": "2026-07-28T00:00:00Z",
                            "lastUpdatedAt": "2026-07-28T00:00:05Z",
                            "ttlMs": 60000,
                            "result": {
                                "resultType": "complete",
                                "content": [{"type": "text", "text": "indexed 12 messages"}]
                            }
                        }
                    })
                    .to_string();
                    write_http(stream.get_mut(), "200 OK", "application/json", &[], &resp).await;
                }
                "tasks/cancel" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "resultType": "complete"
                        }
                    })
                    .to_string();
                    write_http(stream.get_mut(), "200 OK", "application/json", &[], &resp).await;
                }
                other => panic!("Unexpected modern MCP method {other}"),
            }
        }
        ServerBehavior::UnsupportedModernOnly => {
            assert_eq!(method, "server/discover");
            let resp = json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32022,
                    "message": "Unsupported protocol version",
                    "data": {
                        "supported": ["2027-01-01"],
                        "requested": "2026-07-28"
                    }
                }
            })
            .to_string();
            write_http(
                stream.get_mut(),
                "400 Bad Request",
                "application/json",
                &[],
                &resp,
            )
            .await;
        }
        ServerBehavior::LegacyRpcNotFound
        | ServerBehavior::LegacyHttp400Plain
        | ServerBehavior::LegacyHttp404Rpc
        | ServerBehavior::DiscoverLegacyOnly
        | ServerBehavior::UnsupportedWithHandshakeFallback => match method {
            "server/discover" => match behavior {
                ServerBehavior::LegacyRpcNotFound => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32601, "message": "Method not found"}
                    })
                    .to_string();
                    write_http(stream.get_mut(), "200 OK", "application/json", &[], &resp).await;
                }
                ServerBehavior::LegacyHttp400Plain => {
                    write_http(
                        stream.get_mut(),
                        "400 Bad Request",
                        "text/plain",
                        &[],
                        "Unsupported MCP-Protocol-Version",
                    )
                    .await;
                }
                ServerBehavior::LegacyHttp404Rpc => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32601, "message": "Method not found"}
                    })
                    .to_string();
                    write_http(
                        stream.get_mut(),
                        "404 Not Found",
                        "application/json",
                        &[],
                        &resp,
                    )
                    .await;
                }
                ServerBehavior::DiscoverLegacyOnly => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "supportedVersions": ["2025-11-25"],
                            "capabilities": {"tools": {}}
                        }
                    })
                    .to_string();
                    write_http(stream.get_mut(), "200 OK", "application/json", &[], &resp).await;
                }
                ServerBehavior::UnsupportedWithHandshakeFallback => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32022,
                            "message": "Unsupported protocol version",
                            "data": {
                                "supported": ["2025-11-25"],
                                "requested": "2026-07-28"
                            }
                        }
                    })
                    .to_string();
                    write_http(
                        stream.get_mut(),
                        "400 Bad Request",
                        "application/json",
                        &[],
                        &resp,
                    )
                    .await;
                }
                _ => unreachable!(),
            },
            "initialize" => {
                // Probe headers must never leak onto the legacy handshake.
                assert!(!headers.contains_key("mcp-protocol-version"));
                assert!(!headers.contains_key("mcp-method"));
                assert!(body["params"].get("_meta").is_none());
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "legacy-fixture", "version": "1.0"}
                    }
                })
                .to_string();
                write_http(
                    stream.get_mut(),
                    "200 OK",
                    "application/json",
                    &[("Mcp-Session-Id", "legacy-sid")],
                    &resp,
                )
                .await;
            }
            "notifications/initialized" => {
                assert_eq!(
                    headers.get("mcp-session-id").map(String::as_str),
                    Some("legacy-sid")
                );
                assert_eq!(
                    headers.get("mcp-protocol-version").map(String::as_str),
                    Some("2025-11-25")
                );
                write_http(
                    stream.get_mut(),
                    "202 Accepted",
                    "application/json",
                    &[],
                    "",
                )
                .await;
            }
            "tools/list" => {
                assert_eq!(
                    headers.get("mcp-session-id").map(String::as_str),
                    Some("legacy-sid")
                );
                assert!(!headers.contains_key("mcp-method"));
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [{
                            "name": "legacy_ping",
                            "inputSchema": {"type": "object"},
                            "annotations": {"readOnlyHint": true}
                        }]
                    }
                })
                .to_string();
                write_http(stream.get_mut(), "200 OK", "application/json", &[], &resp).await;
            }
            other => panic!("Unexpected legacy method {other}"),
        },
    }
}

#[tokio::test]
async fn modern_2026_07_28_discover_headers_x_mcp_header_sse_and_tasks() {
    let fixture = WireFixture::start(ServerBehavior::Modern {
        with_tasks: true,
        sse_call: true,
        drop_tool_call: false,
    })
    .await;
    let tools = fixture.connect().await.unwrap();

    // Server metadata captured from DiscoverResult + tools/list.
    assert_eq!(tools.servers.len(), 1);
    let server = &tools.servers[0];
    assert_eq!(server.protocol_version, "2026-07-28");
    assert!(server.stateless);
    assert_eq!(
        server.instructions.as_deref(),
        Some("Use modern fixture tools.")
    );
    assert_eq!(
        server.server_info.as_ref().unwrap()["name"],
        "modern-wire-server"
    );
    // Negative ttlMs clamped to 0 per 2026-07-28 caching SHOULD.
    assert_eq!(server.discover_ttl_ms, Some(0));
    assert_eq!(server.discover_cache_scope.as_deref(), Some("user"));
    assert_eq!(server.tools_ttl_ms, Some(30_000));
    assert_eq!(server.tools_cache_scope.as_deref(), Some("global"));

    // Invalid x-mcp-header tool was dropped; valid tools + synthetic task tools are present.
    assert!(!tools.tools.contains_key("mcp_0_invalid_header_tool"));
    assert!(tools.tools.contains_key("mcp_0_routed_read"));
    assert!(tools.tools.contains_key("mcp_0_caf__tool"));
    let tasks_get = tools.tools.get("mcp_0_tasks_get").unwrap();
    assert!(tasks_get.readonly);
    assert_eq!(tasks_get.name, "tasks/get");
    let tasks_cancel = tools.tools.get("mcp_0_tasks_cancel").unwrap();
    assert!(!tasks_cancel.readonly);
    assert_eq!(tasks_cancel.name, "tasks/cancel");

    // 1) Routed tools/call with x-mcp-header params + SSE priming event handling.
    let res = tools
        .call(
            "mcp_0_routed_read",
            json!({
                "tenant": "contoso-\u{00fc}",
                "limit": 50,
                "exact": true
            }),
        )
        .await
        .unwrap();
    assert_eq!(res["resultType"], "complete");
    assert_eq!(res["content"][0]["text"], "called:routed_read");
    {
        let reqs = fixture.requests.lock().await;
        let last = reqs.last().unwrap();
        assert_eq!(
            last.headers.get("mcp-name").map(String::as_str),
            Some("routed_read")
        );
        assert_eq!(
            last.headers.get("mcp-param-tenant-id").map(String::as_str),
            Some(format!("=?base64?{}?=", STANDARD.encode("contoso-\u{00fc}")).as_str())
        );
        assert_eq!(
            last.headers.get("mcp-param-page-limit").map(String::as_str),
            Some("50")
        );
        assert_eq!(
            last.headers
                .get("mcp-param-exact-match")
                .map(String::as_str),
            Some("true")
        );
        assert!(!last.headers.contains_key("mcp-param-optional-tag"));
    }

    // 2) Non-ASCII tool name is base64-encoded in Mcp-Name.
    let non_ascii = tools.call("mcp_0_caf__tool", json!({})).await.unwrap();
    assert_eq!(non_ascii["content"][0]["text"], "called:caf\u{00e9}_tool");
    {
        let reqs = fixture.requests.lock().await;
        let last = reqs.last().unwrap();
        assert_eq!(
            last.headers.get("mcp-name").map(String::as_str),
            Some(format!("=?base64?{}?=", STANDARD.encode("caf\u{00e9}_tool")).as_str())
        );
    }

    // 3) input_required result is preserved verbatim without crashing or auto-retrying.
    let input_req = tools.call("mcp_0_needs_input", json!({})).await.unwrap();
    assert_eq!(input_req["resultType"], "input_required");
    assert_eq!(input_req["requestState"], "opaque-state-token-123");
    assert!(input_req["inputRequests"]["confirm"].is_object());

    // 4) task result is preserved verbatim without implicit polling, and tasks/get + tasks/cancel work.
    let task_res = tools.call("mcp_0_start_job", json!({})).await.unwrap();
    assert_eq!(task_res["resultType"], "task");
    assert_eq!(task_res["taskId"], "job-42");
    assert_eq!(task_res["status"], "working");

    let got = tools
        .call("mcp_0_tasks_get", json!({"taskId": "job-42"}))
        .await
        .unwrap();
    assert_eq!(got["taskId"], "job-42");
    assert_eq!(got["status"], "completed");
    assert_eq!(got["result"]["content"][0]["text"], "indexed 12 messages");
    {
        let reqs = fixture.requests.lock().await;
        let last = reqs.last().unwrap();
        assert_eq!(
            last.headers.get("mcp-method").map(String::as_str),
            Some("tasks/get")
        );
        assert_eq!(
            last.headers.get("mcp-name").map(String::as_str),
            Some("job-42")
        );
    }

    let cancelled = tools
        .call("mcp_0_tasks_cancel", json!({"taskId": "job-\u{00e9}"}))
        .await
        .unwrap();
    assert_eq!(cancelled["resultType"], "complete");
    {
        let reqs = fixture.requests.lock().await;
        let last = reqs.last().unwrap();
        assert_eq!(
            last.headers.get("mcp-method").map(String::as_str),
            Some("tasks/cancel")
        );
        assert_eq!(
            last.headers.get("mcp-name").map(String::as_str),
            Some(format!("=?base64?{}?=", STANDARD.encode("job-\u{00e9}")).as_str())
        );
        // Never sent initialize or notifications/initialized.
        assert!(!reqs.iter().any(|r| r.body["method"] == "initialize"));
        assert!(
            !reqs
                .iter()
                .any(|r| r.body["method"] == "notifications/initialized")
        );
        // needs_input was called exactly once (no auto-retry).
        assert_eq!(
            reqs.iter()
                .filter(|r| r.body["method"] == "tools/call"
                    && r.body["params"]["name"] == "needs_input")
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn modern_server_without_tasks_extension_does_not_expose_task_tools() {
    let fixture = WireFixture::start(ServerBehavior::Modern {
        with_tasks: false,
        sse_call: false,
        drop_tool_call: false,
    })
    .await;
    let tools = fixture.connect().await.unwrap();
    assert_eq!(tools.servers[0].protocol_version, "2026-07-28");
    assert!(!tools.tools.contains_key("mcp_0_tasks_get"));
    assert!(!tools.tools.contains_key("mcp_0_tasks_cancel"));
}

#[tokio::test]
async fn era_auto_negotiation_falls_back_cleanly_or_fails_loud_on_disjoint_modern() {
    for behavior in [
        ServerBehavior::LegacyRpcNotFound,
        ServerBehavior::LegacyHttp400Plain,
        ServerBehavior::LegacyHttp404Rpc,
        ServerBehavior::DiscoverLegacyOnly,
        ServerBehavior::UnsupportedWithHandshakeFallback,
    ] {
        let fixture = WireFixture::start(behavior).await;
        let tools = fixture.connect().await.unwrap();
        assert_eq!(tools.servers[0].protocol_version, "2025-11-25");
        assert!(!tools.servers[0].stateless);
        assert!(tools.tools.contains_key("mcp_0_legacy_ping"));
        assert!(!tools.tools.contains_key("mcp_0_tasks_get"));
    }

    // Disjoint -32022 (no 2026-07-28 and no handshake versions) MUST fail loud without initialize.
    let disjoint = WireFixture::start(ServerBehavior::UnsupportedModernOnly).await;
    let err = disjoint.connect().await.err().unwrap();
    assert!(
        format!("{err:#}").contains("Unsupported MCP version"),
        "unexpected error: {err:#}"
    );
    let reqs = disjoint.requests.lock().await;
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].body["method"], "server/discover");
}

#[tokio::test]
async fn modern_2026_07_28_http_cancellation_aborts_stream_without_posting_notification() {
    let fixture = WireFixture::start(ServerBehavior::Modern {
        with_tasks: true,
        sse_call: false,
        drop_tool_call: false,
    })
    .await;
    let tools = Arc::new(fixture.connect().await.unwrap());

    let calling = tools.clone();
    let call = tokio::spawn(async move { calling.call("mcp_0_slow_modern", json!({})).await });
    tokio::time::timeout(Duration::from_secs(3), fixture.started.notified())
        .await
        .unwrap();
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());

    let reports = tools.cancel_pending().await;
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].transport, "http");
    assert!(!reports[0].notification_sent);
    assert!(!reports[0].quarantined);
    assert!(reports[0].outcome_uncertain);

    // Distinct call succeeds afterwards, and NO notifications/cancelled was ever POSTed.
    let res = tools.call("mcp_0_routed_read", json!({})).await.unwrap();
    assert_eq!(res["content"][0]["text"], "called:routed_read");
    let reqs = fixture.requests.lock().await;
    assert!(
        !reqs
            .iter()
            .any(|r| r.body["method"] == "notifications/cancelled")
    );
    fixture.release.notify_one();
}

#[tokio::test]
async fn modern_2026_07_28_interrupted_http_keeps_distinct_read_guard_without_notification() {
    let fixture = WireFixture::start(ServerBehavior::Modern {
        with_tasks: true,
        sse_call: false,
        drop_tool_call: true,
    })
    .await;
    let tools = fixture.connect().await.unwrap();

    // Interrupted call fails with unknown outcome.
    assert!(tools.call("mcp_0_slow_modern", json!({})).await.is_err());

    // Replay or another mutating call is refused in the same turn.
    assert!(
        tools
            .call("mcp_0_slow_modern", json!({}))
            .await
            .unwrap_err()
            .to_string()
            .contains("unknown outcome")
    );
    assert!(
        tools
            .call("mcp_0_tasks_cancel", json!({"taskId": "job-42"}))
            .await
            .unwrap_err()
            .to_string()
            .contains("unknown outcome")
    );

    // Distinct readonly call (including tasks/get!) may proceed.
    let got = tools
        .call("mcp_0_tasks_get", json!({"taskId": "job-42"}))
        .await
        .unwrap();
    assert_eq!(got["status"], "completed");

    let reports = tools.cancel_pending().await;
    assert_eq!(reports.len(), 1);
    assert!(!reports[0].notification_sent);
    assert!(reports[0].outcome_uncertain);
    let reqs = fixture.requests.lock().await;
    assert!(
        !reqs
            .iter()
            .any(|r| r.body["method"] == "notifications/cancelled")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn modern_2026_07_28_stdio_discover_and_disjoint_rejection() {
    let dir = tempfile::tempdir().unwrap();
    let modern_script = dir.path().join("modern.sh");
    let log_file = dir.path().join("requests.jsonl");
    std::fs::write(
        &modern_script,
        r#"
while IFS= read -r message; do
    printf '%s\n' "$message" >> "$LOG_FILE"
    case "$message" in
        *'"method":"server/discover"'*)
            printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{},"extensions":{"io.modelcontextprotocol/tasks":{}}},"_meta":{"io.modelcontextprotocol/serverInfo":{"name":"stdio-modern","version":"1.0"}}}}'
            ;;
        *'"method":"tools/list"'*)
            printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"resultType":"complete","tools":[{"name":"echo","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}]}}'
            ;;
        *'"method":"tools/call"'*)
            printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"resultType":"complete","content":[{"type":"text","text":"stdio-modern-ok"}]}}'
            ;;
    esac
done
"#,
    )
    .unwrap();
    let tools = Tools::connect(&[json!({
        "type": "stdio",
        "name": "stdio-modern",
        "command": "/bin/sh",
        "args": [modern_script],
        "env": [{"name": "LOG_FILE", "value": log_file}]
    })])
    .await
    .unwrap();
    assert_eq!(tools.servers[0].protocol_version, "2026-07-28");
    assert!(tools.servers[0].stateless);
    assert!(tools.tools.contains_key("mcp_0_tasks_get"));
    assert!(tools.tools.contains_key("mcp_0_tasks_cancel"));
    let res = tools.call("mcp_0_echo", json!({})).await.unwrap();
    assert_eq!(res["content"][0]["text"], "stdio-modern-ok");

    let logged: Vec<Value> = std::fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(logged.len(), 3);
    assert_eq!(logged[0]["method"], "server/discover");
    assert_eq!(logged[1]["method"], "tools/list");
    assert_eq!(logged[2]["method"], "tools/call");
    for msg in &logged {
        assert_eq!(
            msg["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
            "2026-07-28"
        );
    }

    // Disjoint -32022 over stdio must fail loud.
    let disjoint_script = dir.path().join("disjoint.sh");
    std::fs::write(
        &disjoint_script,
        r#"
while IFS= read -r message; do
    printf '%s\n' '{"jsonrpc":"2.0","id":1,"error":{"code":-32022,"message":"Unsupported","data":{"supported":["2028-01-01"],"requested":"2026-07-28"}}}'
done
"#,
    )
    .unwrap();
    let err = Tools::connect(&[json!({
        "type": "stdio",
        "name": "stdio-disjoint",
        "command": "/bin/sh",
        "args": [disjoint_script],
        "env": []
    })])
    .await
    .err()
    .unwrap();
    assert!(format!("{err:#}").contains("Unsupported MCP version"));
}
