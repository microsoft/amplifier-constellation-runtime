//! Session-local MCP connections. Credentials are never stored in session history.
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
};

const CANCEL_TIMEOUT: Duration = Duration::from_millis(500);
const STDIO_CANCEL_GRACE: Duration = Duration::from_millis(100);
const DISCOVER_TIMEOUT: Duration = Duration::from_secs(10);
const REQUIRED_DISCOVER_TIMEOUT: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

const LATEST_MODERN_VERSION: &str = "2026-07-28";
const MODERN_PROTOCOL_VERSIONS: &[&str] = &["2026-07-28"];
const HANDSHAKE_PROTOCOL_VERSIONS: &[&str] =
    &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const LEGACY_INITIALIZE_VERSION: &str = "2025-11-25";
const UNSUPPORTED_PROTOCOL_VERSION_CODE: i64 = -32022;

const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
const EXT_TASKS: &str = "io.modelcontextprotocol/tasks";
const X_MCP_HEADER_KEY: &str = "x-mcp-header";
const MCP_PARAM_HEADER_PREFIX: &str = "Mcp-Param-";

/// Model-only projection of a redundant MCP JSON text fallback. The original
/// result remains in the durable transcript and ACP tool receipts. Only a
/// recorded MCP call can qualify; similarly shaped ordinary tool output cannot.
/// Exact serialization equality deliberately leaves alternate formatting,
/// annotations and unknown content fields alone rather than guessing semantics.
pub fn model_view(items: &[Value]) -> Vec<Value> {
    let mut calls = std::collections::HashMap::new();
    for item in items.iter().filter(|item| item["type"] == "function_call") {
        if let Some(id) = item["call_id"].as_str().filter(|id| !id.is_empty()) {
            let is_mcp = item["name"].as_str().is_some_and(|name| {
                name.strip_prefix("mcp_")
                    .and_then(|rest| rest.split_once('_'))
                    .is_some_and(|(index, tool)| {
                        !index.is_empty()
                            && index.bytes().all(|b| b.is_ascii_digit())
                            && !tool.is_empty()
                    })
            });
            // Ambiguous duplicate IDs never qualify, even if one name is MCP.
            calls
                .entry(id)
                .and_modify(|unique| *unique = false)
                .or_insert(is_mcp);
        }
    }
    items
        .iter()
        .map(|item| {
            if item["type"] != "function_call_output"
                || item["call_id"]
                    .as_str()
                    .is_none_or(|id| calls.get(id) != Some(&true))
            {
                return item.clone();
            }
            let Some(output) = item["output"].as_str() else {
                return item.clone();
            };
            let Ok(mut result) = serde_json::from_str::<Value>(output) else {
                return item.clone();
            };
            let Some(structured) = result.get("structuredContent").filter(|v| v.is_object()) else {
                return item.clone();
            };
            let canonical = structured.to_string();
            let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) else {
                return item.clone();
            };
            let before = content.len();
            content.retain(|block| {
                !block.as_object().is_some_and(|object| {
                    object.len() == 2 && block["type"] == "text" && block["text"] == canonical
                })
            });
            if before == content.len() {
                return item.clone();
            }
            let mut projected = item.clone();
            projected["output"] = json!(result.to_string());
            projected
        })
        .collect()
}

/// Non-secret negotiated server metadata captured during MCP discovery.
#[derive(Debug, Clone)]
pub struct ServerMetadata {
    pub name: String,
    pub index: usize,
    pub protocol_version: String,
    pub stateless: bool,
    pub capabilities: Value,
    pub instructions: Option<String>,
    pub server_info: Option<Value>,
    pub discover_ttl_ms: Option<u64>,
    pub discover_cache_scope: Option<String>,
    pub tools_ttl_ms: Option<u64>,
    pub tools_cache_scope: Option<String>,
}

pub struct Tools {
    peers: Vec<Mutex<Connection>>,
    server_indices: Vec<usize>,
    pub tools: BTreeMap<String, Tool>,
    pub servers: Vec<ServerMetadata>,
    pub unavailable: Vec<Value>,
}

enum ToolKind {
    Call {
        param_headers: Vec<(Vec<String>, String)>,
    },
    TasksGet,
    TasksCancel,
}

pub struct Tool {
    pub server: String,
    pub name: String,
    pub definition: Value,
    pub readonly: bool,
    pub endpoint: Option<String>,
    pub(crate) approval_binding: Option<String>,
    kind: ToolKind,
    index: usize,
}

#[cfg(test)]
impl Tool {
    pub(crate) fn test_fixture(
        server: &str,
        name: &str,
        parameters: Value,
        readonly: bool,
        endpoint: Option<&str>,
        approval_binding: Option<&str>,
    ) -> Self {
        Self {
            server: server.into(),
            name: name.into(),
            definition: json!({
                "name": format!("mcp__{}__{name}", server.replace('-', "_")),
                "parameters": parameters,
            }),
            readonly,
            endpoint: endpoint.map(Into::into),
            approval_binding: approval_binding.map(Into::into),
            kind: ToolKind::Call {
                param_headers: Vec::new(),
            },
            index: 0,
        }
    }
}

/// Delivery is best-effort: even a delivered cancellation does not prove that an
/// external side effect stopped. This report intentionally contains no endpoint
/// URLs, headers, or tool arguments.
#[derive(Debug, serde::Serialize)]
pub struct CancellationReport {
    pub server_index: usize,
    pub request_id: u64,
    pub transport: &'static str,
    pub notification_sent: bool,
    pub quarantined: bool,
    pub outcome_uncertain: bool,
}

struct Connection {
    transport: Option<Transport>,
    next: u64,
    pending: Option<u64>,
    // Keep the original uncertain calls and their cancellation evidence until
    // turn cleanup, separately from the request currently using the transport.
    interrupted_http: Vec<(String, CancellationReport)>,
}

enum Transport {
    Http {
        client: reqwest::Client,
        url: String,
        headers: reqwest::header::HeaderMap,
        session: Option<String>,
        protocol: Option<String>,
        modern: bool,
        approval_binding: String,
    },
    Stdio {
        child: Box<Child>,
        input: ChildStdin,
        output: BufReader<ChildStdout>,
        protocol: Option<String>,
        modern: bool,
        approval_binding: Option<String>,
        #[cfg(unix)]
        pid: u32,
    },
}

enum ExchangeResult {
    /// Normal JSON-RPC message on HTTP 2xx or stdio, or `Value::Null` for notifications.
    Message(Value),
    /// JSON-RPC error object delivered on an HTTP 4xx status (e.g. 400 / 404).
    HttpClientErrorJsonRpc(Value),
    /// Bare HTTP 4xx rejection without a JSON-RPC error body.
    HttpClientError(u16),
}

enum RequestError {
    Rpc { code: Option<i64>, data: Value },
    HttpClientError(u16),
    Other(anyhow::Error),
}

impl RequestError {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::Rpc { .. } => anyhow!("MCP rejected the operation"),
            Self::HttpClientError(status) => anyhow!("MCP request failed (HTTP {status})"),
            Self::Other(err) => err,
        }
    }
}

struct NegotiatedSession {
    protocol_version: String,
    stateless: bool,
    capabilities: Value,
    instructions: Option<String>,
    server_info: Option<Value>,
    discover_ttl_ms: Option<u64>,
    discover_cache_scope: Option<String>,
}

impl Drop for Transport {
    fn drop(&mut self) {
        if let Self::Stdio {
            child,
            #[cfg(unix)]
            pid,
            ..
        } = self
        {
            #[cfg(unix)]
            unsafe {
                libc::kill(-(*pid as i32), libc::SIGKILL);
            }
            let _ = child.start_kill();
        }
    }
}

fn client_info_value() -> Value {
    json!({
        "name": "agent-runtime",
        "version": env!("CARGO_PKG_VERSION"),
    })
}

fn modern_client_capabilities_value() -> Value {
    json!({
        "extensions": {
            EXT_TASKS: {}
        }
    })
}

fn stamp_modern_meta(params: &Value, protocol_version: &str) -> Value {
    let mut map = match params.as_object() {
        Some(obj) => obj.clone(),
        None => serde_json::Map::new(),
    };
    let mut meta = map
        .get("_meta")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    meta.insert(META_PROTOCOL_VERSION.into(), json!(protocol_version));
    meta.insert(META_CLIENT_INFO.into(), client_info_value());
    meta.insert(
        META_CLIENT_CAPABILITIES.into(),
        modern_client_capabilities_value(),
    );
    map.insert("_meta".into(), Value::Object(meta));
    Value::Object(map)
}

fn parse_ttl_ms(value: Option<&Value>) -> Option<u64> {
    let value = value?;
    if let Some(i) = value.as_i64() {
        return Some(i.max(0) as u64);
    }
    if let Some(u) = value.as_u64() {
        return Some(u);
    }
    if let Some(f) = value.as_f64()
        && f.is_finite()
    {
        return Some(if f <= 0.0 { 0 } else { f as u64 });
    }
    None
}

fn parse_supported_versions(value: Option<&Value>) -> Option<Vec<String>> {
    let arr = value?.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        out.push(item.as_str()?.to_owned());
    }
    Some(out)
}

fn highest_mutual_modern_version(supported: &[String]) -> Option<&'static str> {
    MODERN_PROTOCOL_VERSIONS
        .iter()
        .rev()
        .copied()
        .find(|v| supported.iter().any(|s| s == v))
}

fn has_handshake_version(supported: &[String]) -> bool {
    supported
        .iter()
        .any(|s| HANDSHAKE_PROTOCOL_VERSIONS.contains(&s.as_str()))
}

fn name_bearing_header_value<'a>(method: &str, params: &'a Value) -> Option<&'a str> {
    let key = match method {
        "tools/call" | "prompts/get" | "events/poll" | "events/stream" => "name",
        "resources/read" => "uri",
        "tasks/get" | "tasks/update" | "tasks/cancel" => "taskId",
        _ => return None,
    };
    params.get(key).and_then(Value::as_str)
}

pub(crate) fn encode_header_value(value: &str) -> String {
    let header_safe = value.bytes().all(|b| (0x20..=0x7E).contains(&b));
    let trimmed = value.trim() == value;
    let looks_like_sentinel =
        value.starts_with("=?base64?") && value.ends_with("?=") && value.len() >= 11;
    if header_safe && trimmed && !looks_like_sentinel {
        value.to_owned()
    } else {
        format!("=?base64?{}?=", STANDARD.encode(value.as_bytes()))
    }
}

fn is_rfc9110_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Validate and extract `x-mcp-header` annotations from a tool's `inputSchema`.
/// Returns `Err(reason)` if any annotation violates the 2026-07-28 spec; per
/// spec, conforming clients drop tools with invalid `x-mcp-header` annotations.
fn extract_x_mcp_headers(
    input_schema: &Value,
) -> std::result::Result<Vec<(Vec<String>, String)>, String> {
    const SUBSCHEMA_SINGLE: &[&str] = &[
        "items",
        "contains",
        "unevaluatedItems",
        "additionalProperties",
        "propertyNames",
        "unevaluatedProperties",
        "not",
        "if",
        "then",
        "else",
        "contentSchema",
    ];
    const SUBSCHEMA_LIST: &[&str] = &["allOf", "anyOf", "oneOf", "prefixItems"];
    const SUBSCHEMA_MAP: &[&str] = &[
        "patternProperties",
        "dependentSchemas",
        "$defs",
        "definitions",
    ];

    let mut stack: Vec<(Option<Vec<String>>, &Value)> = vec![(Some(Vec::new()), input_schema)];
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<(Vec<String>, String)> = Vec::new();

    while let Some((path, node)) = stack.pop() {
        let Some(schema) = node.as_object() else {
            continue;
        };
        if let Some(header) = schema.get(X_MCP_HEADER_KEY) {
            let Some(prop_path) = path.as_ref().filter(|p| !p.is_empty()) else {
                return Err(format!(
                    "{X_MCP_HEADER_KEY} found at a schema position not reachable via a pure `properties` chain"
                ));
            };
            let Some(token) = header.as_str() else {
                return Err(format!("{X_MCP_HEADER_KEY} must be a string"));
            };
            if !is_rfc9110_token(token)
                || reqwest::header::HeaderName::from_bytes(
                    format!("{MCP_PARAM_HEADER_PREFIX}{token}").as_bytes(),
                )
                .is_err()
            {
                return Err(format!("{X_MCP_HEADER_KEY} is not a valid RFC 9110 token"));
            }
            let prop_type = schema.get("type").and_then(Value::as_str);
            if !matches!(prop_type, Some("string" | "integer" | "boolean")) {
                return Err(format!(
                    "{X_MCP_HEADER_KEY} is only permitted on integer/string/boolean properties"
                ));
            }
            let lower = token.to_ascii_lowercase();
            if !seen.insert(lower) {
                return Err(format!("duplicate {X_MCP_HEADER_KEY} token {token:?}"));
            }
            out.push((prop_path.clone(), token.to_owned()));
        }

        for (kw, val) in schema {
            if kw == "properties"
                && let Some(props) = val.as_object()
            {
                for (name, sub) in props {
                    let next_path = path.as_ref().map(|p| {
                        let mut next = p.clone();
                        next.push(name.clone());
                        next
                    });
                    stack.push((next_path, sub));
                }
            } else if SUBSCHEMA_SINGLE.contains(&kw.as_str()) {
                stack.push((None, val));
            } else if SUBSCHEMA_LIST.contains(&kw.as_str())
                && let Some(items) = val.as_array()
            {
                for sub in items {
                    stack.push((None, sub));
                }
            } else if SUBSCHEMA_MAP.contains(&kw.as_str())
                && let Some(entries) = val.as_object()
            {
                for sub in entries.values() {
                    stack.push((None, sub));
                }
            }
        }
    }

    out.sort();
    Ok(out)
}

fn build_mcp_param_headers(
    param_headers: &[(Vec<String>, String)],
    args: &Value,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (path, token) in param_headers {
        let mut node = args;
        for key in path {
            let Some(obj) = node.as_object() else {
                node = &Value::Null;
                break;
            };
            node = obj.get(key).unwrap_or(&Value::Null);
        }
        let rendered = match node {
            Value::Bool(true) => Some("true".to_owned()),
            Value::Bool(false) => Some("false".to_owned()),
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        };
        if let Some(rendered) = rendered {
            out.push((
                format!("{MCP_PARAM_HEADER_PREFIX}{token}"),
                encode_header_value(&rendered),
            ));
        }
    }
    out
}

impl Tools {
    pub async fn connect(specs: &[Value]) -> Result<Self> {
        Self::connect_with_required_timeout(specs, REQUIRED_DISCOVER_TIMEOUT).await
    }

    async fn connect_with_required_timeout(
        specs: &[Value],
        required_discover_timeout: Duration,
    ) -> Result<Self> {
        let mut set = Self {
            peers: vec![],
            server_indices: vec![],
            tools: BTreeMap::new(),
            servers: vec![],
            unavailable: vec![],
        };
        for (i, spec) in specs.iter().enumerate() {
            let name = spec["name"].as_str().context("MCP server name required")?;
            ensure!(
                !name.is_empty() && name.len() <= 128,
                "Invalid MCP server name"
            );
            let optional = spec["_meta"]["io.github.bkrabach.agent-runtime"]["optional"] == true;
            let index = set.peers.len();
            let connection = async {
                let mut definitions = BTreeMap::new();
                let mut peer = Connection::open(spec).await?;
                let negotiated = peer.negotiate().await?;
                let approval_binding = peer
                    .transport
                    .as_ref()
                    .and_then(Transport::approval_binding)
                    .map(|binding| {
                        crate::approval_policy::digest(
                            "mcp-protocol",
                            &json!({
                                "connection": binding,
                                "protocol": negotiated.protocol_version
                            }),
                        )
                    });
                let endpoint = if spec["type"] == "http" {
                    spec["url"].as_str().map(str::to_owned)
                } else {
                    None
                };
                let mut cursor = Value::Null;
                let mut seen_cursors = HashSet::new();
                let mut tools_ttl_ms = None;
                let mut tools_cache_scope = None;
                loop {
                    let params = if cursor.is_null() {
                        json!({})
                    } else {
                        json!({"cursor": cursor})
                    };
                    let list = peer.request("tools/list", &params).await?;
                    if negotiated.stateless
                        && let Some(rt) = list.get("resultType").and_then(Value::as_str)
                    {
                        ensure!(rt == "complete", "Unexpected MCP tools/list resultType");
                    }
                    if tools_ttl_ms.is_none() {
                        tools_ttl_ms = parse_ttl_ms(list.get("ttlMs"));
                    }
                    if tools_cache_scope.is_none() {
                        tools_cache_scope = list
                            .get("cacheScope")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                    }
                    for tool in list["tools"]
                        .as_array()
                        .context("MCP did not return a tool list")?
                    {
                        let param_headers = if negotiated.stateless {
                            match extract_x_mcp_headers(&tool["inputSchema"]) {
                                Ok(headers) => headers,
                                // Per 2026-07-28 spec: clients MUST drop tools with invalid x-mcp-header annotations.
                                Err(_) => continue,
                            }
                        } else {
                            Vec::new()
                        };
                        let original = tool["name"].as_str().context("MCP tool name missing")?;
                        let alias = format!(
                            "mcp_{i}_{}",
                            original
                                .chars()
                                .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                                    c
                                } else {
                                    '_'
                                })
                                .take(52)
                                .collect::<String>()
                        );
                        ensure!(!definitions.contains_key(&alias), "MCP tool name collision");
                        let definition = json!({
                            "type": "function",
                            "name": alias,
                            "description": format!("[{}] {}", name, tool["description"].as_str().unwrap_or(original)),
                            "parameters": tool["inputSchema"],
                            "strict": false
                        });
                        definitions.insert(
                            alias,
                            Tool {
                                server: name.into(),
                                name: original.into(),
                                definition,
                                readonly: tool["annotations"]["readOnlyHint"] == true,
                                endpoint: endpoint.clone(),
                                approval_binding: approval_binding.clone(),
                                kind: ToolKind::Call { param_headers },
                                index,
                            },
                        );
                    }
                    cursor = list.get("nextCursor").cloned().unwrap_or(Value::Null);
                    if cursor.is_null() {
                        break;
                    }
                    let cursor_key = cursor.to_string();
                    ensure!(
                        seen_cursors.insert(cursor_key),
                        "MCP tools/list returned a repeated pagination cursor"
                    );
                }

                let supports_tasks = negotiated.stateless
                    && negotiated
                        .capabilities
                        .get("extensions")
                        .and_then(|e| e.get(EXT_TASKS))
                        .is_some_and(Value::is_object);
                if supports_tasks {
                    let task_schema = json!({
                        "type": "object",
                        "properties": {
                            "taskId": {
                                "type": "string",
                                "minLength": 1,
                                "maxLength": 8192,
                                "description": "The taskId returned by an earlier MCP task result."
                            }
                        },
                        "required": ["taskId"],
                        "additionalProperties": false
                    });
                    for (suffix, method, description, readonly, kind) in [
                        (
                            "tasks_get",
                            "tasks/get",
                            format!(
                                "[{name}] Inspect the current status and result of an MCP task by taskId (tasks/get). Does not poll automatically."
                            ),
                            true,
                            ToolKind::TasksGet,
                        ),
                        (
                            "tasks_cancel",
                            "tasks/cancel",
                            format!(
                                "[{name}] Request cancellation of a running MCP task by taskId (tasks/cancel)."
                            ),
                            false,
                            ToolKind::TasksCancel,
                        ),
                    ] {
                        let alias = format!("mcp_{i}_{suffix}");
                        ensure!(!definitions.contains_key(&alias), "MCP tool name collision");
                        let definition = json!({
                            "type": "function",
                            "name": alias,
                            "description": description,
                            "parameters": task_schema,
                            "strict": false
                        });
                        definitions.insert(
                            alias,
                            Tool {
                                server: name.into(),
                                name: method.into(),
                                definition,
                                readonly,
                                endpoint: endpoint.clone(),
                                approval_binding: approval_binding.clone(),
                                kind,
                                index,
                            },
                        );
                    }
                }

                let metadata = ServerMetadata {
                    name: name.into(),
                    index: i,
                    protocol_version: negotiated.protocol_version,
                    stateless: negotiated.stateless,
                    capabilities: negotiated.capabilities,
                    instructions: negotiated.instructions,
                    server_info: negotiated.server_info,
                    discover_ttl_ms: negotiated.discover_ttl_ms,
                    discover_cache_scope: negotiated.discover_cache_scope,
                    tools_ttl_ms,
                    tools_cache_scope,
                };
                Ok::<_, anyhow::Error>((peer, definitions, metadata))
            };
            // Optional integrations must not hold unrelated sessions hostage; required
            // integrations still bound total discovery time so a broken server cannot hang
            // pagination forever. No tool calls are retried: this timeout covers discovery only.
            let result = if optional {
                tokio::time::timeout(Duration::from_secs(5), connection)
                    .await
                    .context("Optional MCP discovery timed out")
                    .and_then(|r| r)
            } else {
                tokio::time::timeout(required_discover_timeout, connection)
                    .await
                    .context("MCP discovery timed out")
                    .and_then(|r| r)
            };
            match result {
                Ok((peer, definitions, metadata)) => {
                    set.tools.extend(definitions);
                    set.peers.push(Mutex::new(peer));
                    set.server_indices.push(i);
                    set.servers.push(metadata);
                }
                Err(_) if optional => set.unavailable.push(json!({
                    "name": name,
                    "status": "unavailable",
                    "retry": "Reconnect or reload the session to retry discovery. No tool operation was replayed."
                })),
                Err(error) => {
                    return Err(error.context(format!("Required MCP server {name} could not connect")));
                }
            }
        }
        Ok(set)
    }
    pub async fn call(&self, alias: &str, args: Value) -> Result<Value> {
        let tool = self.tools.get(alias).context("MCP tool not available")?;
        self.peers[tool.index]
            .lock()
            .await
            .call(tool, args, self.server_indices[tool.index])
            .await
    }

    /// Call after the turn's execution future has been dropped, so no tool call
    /// still holds a peer lock. Notification attempts run concurrently and each
    /// is bounded. No interrupted request is replayed or retried here.
    pub async fn cancel_pending(&self) -> Vec<CancellationReport> {
        futures_util::future::join_all(self.peers.iter().enumerate().map(
            |(index, peer)| async move {
                let mut peer = peer.lock().await;
                let pending = peer.cancel_pending(self.server_indices[index]).await;
                let mut reports: Vec<_> = peer
                    .interrupted_http
                    .drain(..)
                    .map(|(_, report)| report)
                    .collect();
                reports.extend(pending);
                reports
            },
        ))
        .await
        .into_iter()
        .flatten()
        .collect()
    }
}

impl Connection {
    async fn open(spec: &Value) -> Result<Self> {
        Ok(Self {
            transport: Some(Transport::open(spec).await?),
            next: 1,
            pending: None,
            interrupted_http: Vec::new(),
        })
    }

    fn set_negotiated(&mut self, protocol: Option<String>, modern: bool) {
        if let Some(transport) = &mut self.transport {
            transport.set_negotiated(protocol, modern);
        }
    }

    async fn negotiate(&mut self) -> Result<NegotiatedSession> {
        // Probe modern 2026-07-28 stateless discovery first.
        self.set_negotiated(Some(LATEST_MODERN_VERSION.into()), true);
        let probe = self
            .send_request("server/discover", &json!({}), &[], DISCOVER_TIMEOUT)
            .await;

        match probe {
            Ok(result) => {
                if let Some(supported) = parse_supported_versions(result.get("supportedVersions"))
                    && let Some(version) = highest_mutual_modern_version(&supported)
                {
                    self.set_negotiated(Some(version.into()), true);
                    let capabilities = result
                        .get("capabilities")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    let instructions = result
                        .get("instructions")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let server_info = result
                        .get("_meta")
                        .and_then(|m| m.get(META_SERVER_INFO))
                        .filter(|v| v.is_object())
                        .cloned();
                    let discover_ttl_ms = parse_ttl_ms(result.get("ttlMs"));
                    let discover_cache_scope = result
                        .get("cacheScope")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    return Ok(NegotiatedSession {
                        protocol_version: version.into(),
                        stateless: true,
                        capabilities,
                        instructions,
                        server_info,
                        discover_ttl_ms,
                        discover_cache_scope,
                    });
                }
                // Non-modern or unparseable DiscoverResult -> fall back to legacy handshake.
            }
            Err(RequestError::Rpc {
                code: Some(UNSUPPORTED_PROTOCOL_VERSION_CODE),
                data,
            }) => {
                if let Some(supported) = parse_supported_versions(data.get("supported"))
                    && highest_mutual_modern_version(&supported).is_none()
                    && !has_handshake_version(&supported)
                {
                    bail!("Unsupported MCP version");
                }
                // Otherwise fall back to legacy handshake.
            }
            Err(RequestError::Rpc { .. }) | Err(RequestError::HttpClientError(_)) => {
                // Any other JSON-RPC error or HTTP 4xx rejection -> fall back to legacy handshake.
            }
            Err(RequestError::Other(err)) => {
                // Transport, TLS, timeout, or 5xx error is never an era verdict.
                return Err(err);
            }
        }

        // Legacy handshake fallback: clear any modern probe state before initialize.
        self.set_negotiated(None, false);
        let init = self
            .request(
                "initialize",
                &json!({
                    "protocolVersion": LEGACY_INITIALIZE_VERSION,
                    "capabilities": {},
                    "clientInfo": client_info_value()
                }),
            )
            .await?;
        let version = init["protocolVersion"]
            .as_str()
            .context("MCP protocol version missing")?;
        ensure!(
            HANDSHAKE_PROTOCOL_VERSIONS.contains(&version),
            "Unsupported MCP version"
        );
        self.set_negotiated(Some(version.into()), false);
        self.notify("notifications/initialized", json!({})).await?;
        Ok(NegotiatedSession {
            protocol_version: version.into(),
            stateless: false,
            capabilities: init
                .get("capabilities")
                .cloned()
                .unwrap_or_else(|| json!({})),
            instructions: init
                .get("instructions")
                .and_then(Value::as_str)
                .map(str::to_owned),
            server_info: init.get("serverInfo").filter(|v| v.is_object()).cloned(),
            discover_ttl_ms: None,
            discover_cache_scope: None,
        })
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        let transport = self
            .transport
            .as_mut()
            .context("MCP connection quarantined; reload the session to reconnect")?;
        let wire_params = if transport.is_modern() {
            stamp_modern_meta(
                &params,
                transport.protocol().unwrap_or(LATEST_MODERN_VERSION),
            )
        } else {
            params
        };
        transport
            .exchange(
                json!({"jsonrpc": "2.0", "method": method, "params": wire_params}),
                &[],
            )
            .await?;
        Ok(())
    }

    async fn call(&mut self, tool: &Tool, args: Value, server_index: usize) -> Result<Value> {
        let (method, params, extra_headers) = match &tool.kind {
            ToolKind::Call { param_headers } => {
                let extra = build_mcp_param_headers(param_headers, &args);
                (
                    "tools/call",
                    json!({"name": tool.name, "arguments": args}),
                    extra,
                )
            }
            ToolKind::TasksGet | ToolKind::TasksCancel => {
                let task_id = args["taskId"]
                    .as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 8192)
                    .context("MCP taskId must be a non-empty string (at most 8192 bytes)")?;
                let method = if matches!(tool.kind, ToolKind::TasksGet) {
                    "tasks/get"
                } else {
                    "tasks/cancel"
                };
                (method, json!({"taskId": task_id}), Vec::new())
            }
        };
        let digest_input = if method == "tools/call" {
            params.clone()
        } else {
            json!({"method": method, "params": params})
        };
        if !self.interrupted_http.is_empty() {
            // This hint can only restrict dispatch. The engine already applied
            // its ordinary mode, endpoint trust and permission checks.
            let key = crate::approval_policy::digest("interrupted-http-tool", &digest_input);
            ensure!(
                tool.readonly && !self.interrupted_http.iter().any(|(call, _)| call == &key),
                "A prior MCP call has an unknown outcome; only a distinct read may proceed in this turn. This call was not sent"
            );
        }
        let id = self.next;
        let result = self
            .send_request(method, &params, &extra_headers, REQUEST_TIMEOUT)
            .await
            .map_err(RequestError::into_anyhow);
        if self.pending == Some(id)
            && let Some(transport @ Transport::Http { .. }) = &mut self.transport
        {
            // The exchange returned without a terminal response. Each HTTP
            // request has its own framing. A dropped request future never
            // reaches here and still requires the ordinary pending cleanup.
            self.pending = None;
            self.interrupted_http.push((
                crate::approval_policy::digest("interrupted-http-tool", &digest_input),
                CancellationReport {
                    server_index,
                    request_id: id,
                    transport: "http",
                    notification_sent: false,
                    quarantined: false,
                    outcome_uncertain: true,
                },
            ));
            let (_, report) = self.interrupted_http.last_mut().unwrap();
            report.notification_sent = transport.notify_cancelled(id).await;
        }
        result
    }

    async fn request(&mut self, method: &str, params: &Value) -> Result<Value> {
        self.send_request(method, params, &[], REQUEST_TIMEOUT)
            .await
            .map_err(RequestError::into_anyhow)
    }

    async fn send_request(
        &mut self,
        method: &str,
        params: &Value,
        extra_headers: &[(String, String)],
        timeout: Duration,
    ) -> std::result::Result<Value, RequestError> {
        if self.pending.is_some() {
            return Err(RequestError::Other(anyhow!(
                "Previous MCP request was interrupted; its outcome is unknown and it must not be replayed automatically"
            )));
        }
        let transport = self.transport.as_mut().ok_or_else(|| {
            RequestError::Other(anyhow!(
                "MCP connection quarantined; reload the session to reconnect"
            ))
        })?;
        let wire_params = if transport.is_modern() {
            stamp_modern_meta(
                params,
                transport.protocol().unwrap_or(LATEST_MODERN_VERSION),
            )
        } else {
            params.clone()
        };
        let id = self.next;
        self.next += 1;
        // This state outlives the request future. Dropping a partially read
        // frame must not make the connection look idle and reusable.
        self.pending = Some(id);
        let outcome = tokio::time::timeout(
            timeout,
            transport.exchange(
                json!({"jsonrpc": "2.0", "id": id, "method": method, "params": wire_params}),
                extra_headers,
            ),
        )
        .await
        .map_err(|_| {
            RequestError::Other(anyhow!(
                "MCP operation timed out; outcome is unknown; do not automatically replay"
            ))
        })?
        .map_err(|err| {
            RequestError::Other(err.context(
                "MCP operation interrupted; outcome is unknown; do not automatically replay",
            ))
        })?;

        match outcome {
            ExchangeResult::HttpClientError(status) => {
                self.pending = None;
                Err(RequestError::HttpClientError(status))
            }
            ExchangeResult::HttpClientErrorJsonRpc(value) => {
                let id_ok = value["id"] == id || value.get("id").is_none_or(Value::is_null);
                if !id_ok {
                    return Err(RequestError::Other(anyhow!(
                        "MCP response ID mismatch; outcome is unknown"
                    )));
                }
                self.pending = None;
                let err = &value["error"];
                Err(RequestError::Rpc {
                    code: err["code"].as_i64(),
                    data: err["data"].clone(),
                })
            }
            ExchangeResult::Message(value) => {
                if value["id"] != id {
                    return Err(RequestError::Other(anyhow!(
                        "MCP response ID mismatch; outcome is unknown"
                    )));
                }
                self.pending = None;
                if let Some(err) = value.get("error") {
                    return Err(RequestError::Rpc {
                        code: err["code"].as_i64(),
                        data: err["data"].clone(),
                    });
                }
                Ok(value["result"].clone())
            }
        }
    }

    async fn cancel_pending(&mut self, server_index: usize) -> Option<CancellationReport> {
        let request_id = self.pending.take()?;
        // Remove the transport before awaiting anything: dropping this cleanup
        // future must also drop/kill stdio, never restore its partial frame.
        let mut transport = self.transport.take()?;
        let stdio = matches!(&transport, Transport::Stdio { .. });
        let notification_sent = transport.notify_cancelled(request_id).await;
        if let Transport::Stdio { child, .. } = &mut transport {
            if notification_sent {
                // Allow a cooperating process to observe the notification and
                // exit. Otherwise Drop terminates it, including its Unix group.
                let _ = tokio::time::timeout(STDIO_CANCEL_GRACE, child.wait()).await;
            }
        } else {
            // HTTP requests own their framing; a later, distinct operation is
            // safe, but this interrupted operation must never be auto-replayed.
            self.transport = Some(transport);
        }
        Some(CancellationReport {
            server_index,
            request_id,
            transport: if stdio { "stdio" } else { "http" },
            notification_sent,
            quarantined: stdio,
            outcome_uncertain: true,
        })
    }
}

impl Transport {
    fn is_modern(&self) -> bool {
        match self {
            Self::Http { modern, .. } | Self::Stdio { modern, .. } => *modern,
        }
    }

    fn protocol(&self) -> Option<&str> {
        match self {
            Self::Http { protocol, .. } | Self::Stdio { protocol, .. } => protocol.as_deref(),
        }
    }

    fn set_negotiated(&mut self, version: Option<String>, is_modern: bool) {
        match self {
            Self::Http {
                protocol,
                modern,
                session,
                ..
            } => {
                *protocol = version;
                *modern = is_modern;
                if is_modern {
                    *session = None;
                }
            }
            Self::Stdio {
                protocol, modern, ..
            } => {
                *protocol = version;
                *modern = is_modern;
            }
        }
    }

    async fn notify_cancelled(&mut self, request_id: u64) -> bool {
        // The 2026-07-28 HTTP wire defines no client-to-server notifications;
        // dropping/aborting the HTTP stream is the cancellation signal.
        if matches!(self, Self::Http { modern: true, .. }) {
            return false;
        }
        let mut params = json!({
            "requestId": request_id,
            "reason": "Client stopped waiting; the operation outcome remains uncertain"
        });
        if self.is_modern() {
            params = stamp_modern_meta(&params, self.protocol().unwrap_or(LATEST_MODERN_VERSION));
        }
        let notification = json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": params
        });
        matches!(
            tokio::time::timeout(CANCEL_TIMEOUT, self.exchange(notification, &[])).await,
            Ok(Ok(_))
        )
    }

    fn approval_binding(&self) -> Option<&str> {
        match self {
            Self::Http {
                approval_binding, ..
            } => Some(approval_binding),
            Self::Stdio {
                approval_binding, ..
            } => approval_binding.as_deref(),
        }
    }
    async fn open(spec: &Value) -> Result<Self> {
        if spec["type"] == "http" {
            let url = spec["url"].as_str().context("MCP URL required")?;
            let parsed = reqwest::Url::parse(url)?;
            ensure!(
                parsed.username().is_empty()
                    && parsed.password().is_none()
                    && parsed.fragment().is_none(),
                "Invalid MCP URL"
            );
            ensure!(
                parsed.scheme() == "https"
                    || (parsed.scheme() == "http"
                        && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))),
                "MCP requires HTTPS or loopback HTTP"
            );
            let mut headers = reqwest::header::HeaderMap::new();
            if let Some(h) = spec["headers"].as_array() {
                ensure!(h.len() <= 24, "Too many MCP headers");
                for h in h {
                    let k = reqwest::header::HeaderName::from_bytes(
                        h["name"].as_str().context("Header name")?.as_bytes(),
                    )?;
                    ensure!(
                        !matches!(
                            k.as_str(),
                            "host"
                                | "content-length"
                                | "transfer-encoding"
                                | "mcp-protocol-version"
                                | "mcp-session-id"
                                | "mcp-method"
                                | "mcp-name"
                        ) && !k.as_str().starts_with("mcp-param-"),
                        "Reserved MCP header"
                    );
                    headers.insert(
                        k,
                        reqwest::header::HeaderValue::from_str(
                            h["value"].as_str().context("Header value")?,
                        )?,
                    );
                }
            }
            let mut builder = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(120))
                .connect_timeout(Duration::from_secs(10));
            let mut extra_ca = Value::Null;
            if parsed.scheme() == "https"
                && let Some(path) = std::env::var_os("SSL_CERT_FILE")
            {
                let pem = std::fs::read(path).context("Read SSL_CERT_FILE for HTTPS MCP")?;
                extra_ca = json!(crate::approval_policy::digest("mcp-ca", &json!(pem)));
                let certificates = reqwest::Certificate::from_pem_bundle(&pem)
                    .context("Parse SSL_CERT_FILE for HTTPS MCP")?;
                ensure!(
                    !certificates.is_empty(),
                    "SSL_CERT_FILE must contain at least one PEM certificate for HTTPS MCP"
                );
                for certificate in certificates {
                    builder = builder.add_root_certificate(certificate);
                }
            }
            let client = builder.build()?;
            // Digest the actual configured transport and effective headers,
            // including credential binding; never expose their values in metadata.
            let approval_binding = http_approval_binding(parsed.as_str(), &headers, &extra_ca);
            Ok(Self::Http {
                client,
                url: url.into(),
                headers,
                session: None,
                protocol: None,
                modern: false,
                approval_binding,
            })
        } else {
            ensure!(
                spec.get("type").is_none() || spec["type"] == "stdio",
                "Unsupported MCP transport"
            );
            let command = spec["command"].as_str().context("MCP command missing")?;
            let args: Vec<String> =
                serde_json::from_value(spec.get("args").cloned().unwrap_or(json!([])))?;
            let mut cmd = Command::new(command);
            cmd.env_clear()
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            for key in ["PATH", "SYSTEMROOT", "WINDIR", "TEMP", "TMP", "LANG"] {
                if let Ok(v) = std::env::var(key) {
                    cmd.env(key, v);
                }
            }
            if let Some(env) = spec["env"].as_array() {
                for e in env {
                    cmd.env(
                        e["name"].as_str().context("MCP env name")?,
                        e["value"].as_str().context("MCP env value")?,
                    );
                }
            }
            #[cfg(unix)]
            cmd.process_group(0);
            let approval_binding = stdio_approval_binding(cmd.as_std());
            let mut child = cmd.spawn().context("MCP server could not start")?;
            #[cfg(unix)]
            let pid = child.id().context("MCP server exited")?;
            Ok(Self::Stdio {
                input: child.stdin.take().unwrap(),
                output: BufReader::new(child.stdout.take().unwrap()),
                child: Box::new(child),
                protocol: None,
                modern: false,
                approval_binding,
                #[cfg(unix)]
                pid,
            })
        }
    }
    async fn exchange(
        &mut self,
        msg: Value,
        extra_headers: &[(String, String)],
    ) -> Result<ExchangeResult> {
        let id = msg.get("id").cloned();
        match self {
            Self::Http {
                client,
                url,
                headers,
                session,
                protocol,
                modern,
                ..
            } => {
                let mut req_headers = headers.clone();
                req_headers.insert(
                    reqwest::header::ACCEPT,
                    reqwest::header::HeaderValue::from_static(
                        "application/json, text/event-stream",
                    ),
                );
                if let Some(proto) = protocol.as_deref() {
                    req_headers.insert(
                        reqwest::header::HeaderName::from_static("mcp-protocol-version"),
                        reqwest::header::HeaderValue::from_str(proto)?,
                    );
                }
                if *modern {
                    if let Some(method) = msg["method"].as_str() {
                        req_headers.insert(
                            reqwest::header::HeaderName::from_static("mcp-method"),
                            reqwest::header::HeaderValue::from_str(method)?,
                        );
                        if let Some(name_value) = name_bearing_header_value(method, &msg["params"])
                        {
                            let encoded = encode_header_value(name_value);
                            req_headers.insert(
                                reqwest::header::HeaderName::from_static("mcp-name"),
                                reqwest::header::HeaderValue::from_str(&encoded)?,
                            );
                        }
                    }
                    for (k, v) in extra_headers {
                        req_headers.insert(
                            reqwest::header::HeaderName::from_bytes(k.as_bytes())?,
                            reqwest::header::HeaderValue::from_str(v)?,
                        );
                    }
                } else if let Some(sid) = session.as_ref() {
                    req_headers.insert(
                        reqwest::header::HeaderName::from_static("mcp-session-id"),
                        reqwest::header::HeaderValue::from_str(sid)?,
                    );
                }
                let response = client
                    .post(url.as_str())
                    .headers(req_headers)
                    .json(&msg)
                    .send()
                    .await
                    .context("MCP endpoint unreachable")?;
                let status = response.status();
                if !status.is_success() {
                    if status.is_client_error() && id.is_some() {
                        let is_json = response
                            .headers()
                            .get("content-type")
                            .and_then(|v| v.to_str().ok())
                            .is_some_and(|v| {
                                v.to_ascii_lowercase().starts_with("application/json")
                            });
                        if is_json {
                            let mut stream = response.bytes_stream();
                            let mut buf = Vec::new();
                            let mut ok = true;
                            while let Some(chunk) = stream.next().await {
                                match chunk {
                                    Ok(bytes) if buf.len() + bytes.len() <= 4 * 1024 * 1024 => {
                                        buf.extend_from_slice(&bytes);
                                    }
                                    _ => {
                                        ok = false;
                                        break;
                                    }
                                }
                            }
                            if ok
                                && let Ok(v) = serde_json::from_slice::<Value>(&buf)
                                && v.get("error").is_some()
                            {
                                return Ok(ExchangeResult::HttpClientErrorJsonRpc(v));
                            }
                        }
                        return Ok(ExchangeResult::HttpClientError(status.as_u16()));
                    }
                    bail!("MCP request failed (HTTP {})", status.as_u16());
                }
                // Only the legacy initialize response can establish the session. Its
                // connection is discarded if the InitializeResult is invalid.
                if !*modern
                    && msg["method"] == "initialize"
                    && let Some(s) = response.headers().get("Mcp-Session-Id")
                {
                    *session = Some(s.to_str()?.to_owned());
                }
                if id.is_none() {
                    return Ok(ExchangeResult::Message(Value::Null));
                }
                ensure!(
                    status != reqwest::StatusCode::ACCEPTED,
                    "MCP server answered a request with 202 Accepted"
                );
                let sse = response
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.to_ascii_lowercase().starts_with("text/event-stream"));
                let mut stream = response.bytes_stream();
                let mut buf = Vec::new();
                let mut total = 0usize;
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk?;
                    total += chunk.len();
                    ensure!(total <= 4 * 1024 * 1024, "MCP response too large");
                    buf.extend_from_slice(&chunk);
                    if sse {
                        while let Some(end) = buf.iter().position(|b| *b == b'\n') {
                            let line = buf.drain(..=end).collect::<Vec<_>>();
                            let line = std::str::from_utf8(&line)?.trim();
                            if let Some(data) = line.strip_prefix("data:") {
                                let payload = data.trim();
                                if payload.is_empty() {
                                    continue;
                                }
                                let v: Value = serde_json::from_str(payload)?;
                                if v.get("id") == id.as_ref() && v.get("method").is_none() {
                                    return Ok(ExchangeResult::Message(v));
                                }
                                ensure!(
                                    v.get("method").is_none() || v.get("id").is_none(),
                                    "MCP server requested an unoffered client capability"
                                );
                            }
                        }
                    }
                }
                ensure!(!sse, "MCP stream ended without response");
                Ok(ExchangeResult::Message(serde_json::from_slice(&buf)?))
            }
            Self::Stdio { input, output, .. } => {
                input.write_all(format!("{msg}\n").as_bytes()).await?;
                input.flush().await?;
                if id.is_none() {
                    return Ok(ExchangeResult::Message(Value::Null));
                }
                while let Some(v) = read_mcp_frame(output).await? {
                    if v.get("method").is_some() {
                        if let Some(callback) = v.get("id") {
                            input
                                .write_all(
                                    format!(
                                        "{}\n",
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": callback,
                                            "error": {
                                                "code": -32601,
                                                "message": "MCP client capability not offered"
                                            }
                                        })
                                    )
                                    .as_bytes(),
                                )
                                .await?;
                            input.flush().await?;
                        }
                        continue;
                    }
                    if v.get("id") == id.as_ref() {
                        return Ok(ExchangeResult::Message(v));
                    }
                }
                bail!("MCP process closed its output")
            }
        }
    }
}

/// Bind the actual configured command, arguments, explicit environment and cwd.
/// Non-UTF8 inputs cannot be represented without loss and therefore offer Once
/// only. No executable is reopened and no additional process is launched.
fn stdio_approval_binding(command: &std::process::Command) -> Option<String> {
    let program = command.get_program().to_str()?;
    let args = command
        .get_args()
        .map(|arg| arg.to_str())
        .collect::<Option<Vec<_>>>()?;
    let environment = command
        .get_envs()
        .map(|(key, value)| Some((key.to_str()?, value?.to_str()?)))
        .collect::<Option<std::collections::BTreeMap<_, _>>>()?;
    let cwd = std::env::current_dir().ok()?;
    let cwd = command.get_current_dir().unwrap_or(&cwd).to_str()?;
    Some(crate::approval_policy::digest(
        "mcp-stdio",
        &json!({
        "command":program,"args":args,"environment":environment,"cwd":cwd}),
    ))
}

fn http_approval_binding(
    url: &str,
    headers: &reqwest::header::HeaderMap,
    extra_ca: &Value,
) -> String {
    let headers: std::collections::BTreeMap<_, _> = headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_bytes()))
        .collect();
    crate::approval_policy::digest(
        "mcp-http",
        &json!({"url":url,"headers":headers,"extraCa":extra_ca}),
    )
}

async fn read_mcp_frame<R: tokio::io::AsyncBufRead + Unpin>(r: &mut R) -> Result<Option<Value>> {
    use tokio::io::AsyncBufReadExt;
    let mut bytes = Vec::new();
    loop {
        let buf = r.fill_buf().await?;
        if buf.is_empty() {
            ensure!(bytes.is_empty(), "Incomplete MCP frame");
            return Ok(None);
        }
        let n = buf
            .iter()
            .position(|b| *b == b'\n')
            .map(|n| n + 1)
            .unwrap_or(buf.len());
        ensure!(bytes.len() + n <= 24 * 1024 * 1024, "MCP frame too large");
        bytes.extend_from_slice(&buf[..n]);
        r.consume(n);
        if bytes.last() == Some(&b'\n') {
            break;
        }
    }
    Ok(Some(serde_json::from_slice(&bytes)?))
}

#[cfg(test)]
mod approval_binding_tests {
    use super::*;

    #[test]
    fn http_binding_tracks_effective_credentials_url_and_loaded_trust_without_exposing_values() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("authorization", "Bearer secret-one".parse().unwrap());
        let ca = json!(crate::approval_policy::digest(
            "mcp-ca",
            &json!(b"private fixture certificate")
        ));
        let first = http_approval_binding("https://fixture.invalid/mcp", &headers, &ca);
        assert_eq!(first.len(), 64);
        assert!(!first.contains("secret-one"));
        assert_ne!(
            first,
            http_approval_binding("https://other.invalid/mcp", &headers, &ca)
        );
        assert_ne!(
            first,
            http_approval_binding("https://fixture.invalid/mcp", &headers, &Value::Null)
        );
        assert_ne!(
            first,
            http_approval_binding(
                "https://fixture.invalid/mcp",
                &headers,
                &json!(crate::approval_policy::digest(
                    "mcp-ca",
                    &json!(b"changed fixture certificate")
                ))
            )
        );
        headers.insert("authorization", "Bearer secret-two".parse().unwrap());
        assert_ne!(
            first,
            http_approval_binding("https://fixture.invalid/mcp", &headers, &ca)
        );
    }

    #[test]
    fn stdio_binding_tracks_actual_argv_path_environment_and_cwd() {
        let mut command = std::process::Command::new("server");
        command
            .env_clear()
            .arg("one")
            .env("PATH", "/first")
            .env("TOKEN", "private-token");
        let first = stdio_approval_binding(&command).unwrap();
        command.env("PATH", "/second");
        assert_ne!(Some(first.clone()), stdio_approval_binding(&command));
        command.env("PATH", "/first").arg("two");
        assert_ne!(Some(first.clone()), stdio_approval_binding(&command));
        let mut equivalent = std::process::Command::new("server");
        equivalent
            .env_clear()
            .arg("one")
            .env("TOKEN", "private-token")
            .env("PATH", "/first");
        assert_eq!(Some(first.clone()), stdio_approval_binding(&equivalent));
        equivalent.env("TOKEN", "changed-token");
        assert_ne!(Some(first.clone()), stdio_approval_binding(&equivalent));
        equivalent
            .env("TOKEN", "private-token")
            .current_dir("different");
        assert_ne!(Some(first), stdio_approval_binding(&equivalent));
    }
}

#[cfg(test)]
mod protocol_2026_07_28_tests {
    use super::*;

    #[test]
    fn encode_header_value_matches_mcp_2026_07_28_wire_codec() {
        assert_eq!(encode_header_value("search"), "search");
        assert_eq!(encode_header_value("my tool/v1"), "my tool/v1");
        assert_eq!(encode_header_value(""), "");
        assert_eq!(
            encode_header_value(" leading"),
            format!("=?base64?{}?=", STANDARD.encode(" leading"))
        );
        assert_eq!(
            encode_header_value("trailing "),
            format!("=?base64?{}?=", STANDARD.encode("trailing "))
        );
        assert_eq!(
            encode_header_value("caf\u{00e9}"),
            format!("=?base64?{}?=", STANDARD.encode("caf\u{00e9}"))
        );
        assert_eq!(
            encode_header_value("line1\nline2"),
            format!("=?base64?{}?=", STANDARD.encode("line1\nline2"))
        );
        // Literal sentinel values must be wrapped so the receiver recovers them verbatim.
        assert_eq!(
            encode_header_value("=?base64?YWJj?="),
            format!("=?base64?{}?=", STANDARD.encode("=?base64?YWJj?="))
        );
        assert_eq!(
            encode_header_value("=?base64??="),
            format!("=?base64?{}?=", STANDARD.encode("=?base64??="))
        );
    }

    #[test]
    fn x_mcp_header_extraction_enforces_schema_rules_and_builds_param_headers() {
        let valid = json!({
            "type": "object",
            "properties": {
                "tenant": { "type": "string", "x-mcp-header": "Tenant-Id" },
                "limit": { "type": "integer", "x-mcp-header": "Page-Limit" },
                "dryRun": { "type": "boolean", "x-mcp-header": "Dry-Run" },
                "nested": {
                    "type": "object",
                    "properties": {
                        "region": { "type": "string", "x-mcp-header": "Region" }
                    }
                },
                "ignoredDefault": {
                    "type": "string",
                    "default": { "x-mcp-header": "not-an-annotation" }
                }
            }
        });
        let map = extract_x_mcp_headers(&valid).unwrap();
        assert_eq!(
            map,
            vec![
                (vec!["dryRun".into()], "Dry-Run".into()),
                (vec!["limit".into()], "Page-Limit".into()),
                (vec!["nested".into(), "region".into()], "Region".into()),
                (vec!["tenant".into()], "Tenant-Id".into()),
            ]
        );
        let built = build_mcp_param_headers(
            &map,
            &json!({
                "tenant": "acme corp",
                "limit": 25,
                "dryRun": true,
                "nested": { "region": "eu-\u{00fc}" }
            }),
        );
        assert_eq!(
            built,
            vec![
                ("Mcp-Param-Dry-Run".into(), "true".into()),
                ("Mcp-Param-Page-Limit".into(), "25".into()),
                (
                    "Mcp-Param-Region".into(),
                    format!("=?base64?{}?=", STANDARD.encode("eu-\u{00fc}"))
                ),
                ("Mcp-Param-Tenant-Id".into(), "acme corp".into()),
            ]
        );
        // Absent or null arguments must omit their headers.
        let sparse = build_mcp_param_headers(&map, &json!({ "tenant": null, "dryRun": false }));
        assert_eq!(sparse, vec![("Mcp-Param-Dry-Run".into(), "false".into())]);

        // Invalid x-mcp-header schemas must be rejected.
        for invalid in [
            json!({ "type": "object", "x-mcp-header": "Root" }),
            json!({ "type": "object", "properties": { "a": { "type": "number", "x-mcp-header": "Float" } } }),
            json!({ "type": "object", "properties": { "a": { "type": "object", "x-mcp-header": "Obj" } } }),
            json!({ "type": "object", "properties": { "a": { "type": "string", "x-mcp-header": "Bad Name" } } }),
            json!({ "type": "object", "properties": { "a": { "type": "string", "x-mcp-header": "" } } }),
            json!({ "type": "object", "properties": { "a": { "type": "string", "x-mcp-header": 123 } } }),
            json!({
                "type": "object",
                "properties": {
                    "a": { "type": "string", "x-mcp-header": "Dup" },
                    "b": { "type": "string", "x-mcp-header": "dup" }
                }
            }),
            json!({
                "type": "object",
                "allOf": [{ "properties": { "a": { "type": "string", "x-mcp-header": "Hidden" } } }]
            }),
        ] {
            assert!(
                extract_x_mcp_headers(&invalid).is_err(),
                "expected invalid schema to fail: {invalid}"
            );
        }
    }

    #[test]
    fn name_bearing_methods_and_meta_stamping_follow_2026_07_28() {
        assert_eq!(
            name_bearing_header_value("tools/call", &json!({"name": "search"})),
            Some("search")
        );
        assert_eq!(
            name_bearing_header_value("prompts/get", &json!({"name": "brief"})),
            Some("brief")
        );
        assert_eq!(
            name_bearing_header_value("resources/read", &json!({"uri": "file:///a"})),
            Some("file:///a")
        );
        for method in ["tasks/get", "tasks/update", "tasks/cancel"] {
            assert_eq!(
                name_bearing_header_value(method, &json!({"taskId": "task-42"})),
                Some("task-42")
            );
        }
        for method in ["events/poll", "events/stream"] {
            assert_eq!(
                name_bearing_header_value(method, &json!({"name": "inbox"})),
                Some("inbox")
            );
        }
        assert_eq!(
            name_bearing_header_value("server/discover", &json!({})),
            None
        );
        assert_eq!(name_bearing_header_value("tools/list", &json!({})), None);

        let stamped = stamp_modern_meta(
            &json!({"name": "search", "_meta": {"custom": 1}}),
            LATEST_MODERN_VERSION,
        );
        assert_eq!(stamped["name"], "search");
        assert_eq!(stamped["_meta"]["custom"], 1);
        assert_eq!(stamped["_meta"][META_PROTOCOL_VERSION], "2026-07-28");
        assert_eq!(stamped["_meta"][META_CLIENT_INFO]["name"], "agent-runtime");
        assert_eq!(
            stamped["_meta"][META_CLIENT_CAPABILITIES]["extensions"][EXT_TASKS],
            json!({})
        );

        assert_eq!(parse_ttl_ms(Some(&json!(60_000))), Some(60_000));
        assert_eq!(parse_ttl_ms(Some(&json!(-50))), Some(0));
        assert_eq!(parse_ttl_ms(Some(&json!(-1.5))), Some(0));
        assert_eq!(parse_ttl_ms(Some(&json!(true))), None);
    }

    #[tokio::test]
    async fn reserved_mcp_routing_headers_are_rejected_in_server_config() {
        for name in [
            "MCP-Protocol-Version",
            "Mcp-Session-Id",
            "Mcp-Method",
            "Mcp-Name",
            "Mcp-Param-Tenant",
        ] {
            let err = Tools::connect(&[json!({
                "type": "http",
                "name": "reserved-header-test",
                "url": "http://127.0.0.1:1/mcp",
                "headers": [{"name": name, "value": "spoofed"}]
            })])
            .await
            .err()
            .expect("reserved header should fail");
            assert!(
                format!("{err:#}").contains("Reserved MCP header"),
                "unexpected error for {name}: {err:#}"
            );
        }
    }

    #[tokio::test]
    async fn connect_allows_more_than_eight_mcp_servers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = sock.read(&mut buf).await else {
                        return;
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    let parsed: Value = serde_json::from_str(body).unwrap_or(json!({}));
                    let id = parsed.get("id").cloned().unwrap_or(json!(1));
                    let method = parsed["method"].as_str().unwrap_or("");
                    let resp_body = match method {
                        "initialize" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": "2025-11-25",
                                "capabilities": {"tools": {}},
                                "serverInfo": {"name": "fixture", "version": "1.0"}
                            }
                        }),
                        "tools/list" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": (0..12).map(|t| json!({
                                    "name": format!("ping_{t}"),
                                    "description": "Ping",
                                    "inputSchema": {"type": "object", "properties": {}}
                                })).collect::<Vec<_>>()
                            }
                        }),
                        _ => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
                    };
                    let payload = serde_json::to_vec(&resp_body).unwrap();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(&payload).await;
                });
            }
        });

        let specs: Vec<Value> = (0..12)
            .map(|n| {
                json!({
                    "type": "http",
                    "name": format!("server-{n}"),
                    "url": format!("http://{addr}/mcp/{n}"),
                    "headers": []
                })
            })
            .collect();
        let tools = Tools::connect(&specs)
            .await
            .expect("connecting 12 MCP servers with 144 tools should succeed");
        assert_eq!(tools.tools.len(), 144);
        assert_eq!(tools.servers.len(), 12);
        drop(tools);
        server.abort();
    }

    #[tokio::test]
    async fn pagination_over_eight_pages_tasks_over_120_tools_and_repeated_cursor_rejection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = sock.read(&mut buf).await else {
                        return;
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    let parsed: Value = serde_json::from_str(body).unwrap_or(json!({}));
                    let id = parsed.get("id").cloned().unwrap_or(json!(1));
                    let method = parsed["method"].as_str().unwrap_or("");
                    let resp_body = match (path, method) {
                        ("/paged", "server/discover") => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "resultType": "complete",
                                "supportedVersions": ["2025-11-25", "2026-07-28"],
                                "capabilities": {"tools": {}, "extensions": {EXT_TASKS: {}}},
                                "_meta": {
                                    "io.modelcontextprotocol/serverInfo": {
                                        "name": "paged-tasks",
                                        "version": "1.0"
                                    }
                                }
                            }
                        }),
                        ("/paged", "tools/list") => {
                            let page: usize = parsed["params"]
                                .get("cursor")
                                .and_then(Value::as_str)
                                .and_then(|c| c.strip_prefix("p"))
                                .and_then(|n| n.parse().ok())
                                .unwrap_or(0);
                            let tools: Vec<Value> = (0..12)
                                .map(|t| {
                                    json!({
                                        "name": format!("tool_{page}_{t}"),
                                        "description": "Paged tool",
                                        "inputSchema": {"type": "object", "properties": {}}
                                    })
                                })
                                .collect();
                            let mut result = json!({"tools": tools, "resultType": "complete"});
                            if page < 10 {
                                result["nextCursor"] = json!(format!("p{}", page + 1));
                            }
                            json!({"jsonrpc": "2.0", "id": id, "result": result})
                        }
                        ("/cycle", "initialize") => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": "2025-11-25",
                                "capabilities": {"tools": {}},
                                "serverInfo": {"name": "cycle", "version": "1.0"}
                            }
                        }),
                        ("/cycle", "tools/list") => {
                            let next = match parsed["params"].get("cursor").and_then(Value::as_str)
                            {
                                None => "a",
                                Some("a") => "b",
                                _ => "a",
                            };
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "tools": [],
                                    "nextCursor": next
                                }
                            })
                        }
                        ("/hang", "initialize") => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": "2025-11-25",
                                "capabilities": {"tools": {}},
                                "serverInfo": {"name": "hang", "version": "1.0"}
                            }
                        }),
                        ("/hang", "tools/list") => {
                            tokio::time::sleep(Duration::from_millis(60)).await;
                            let page: usize = parsed["params"]
                                .get("cursor")
                                .and_then(Value::as_str)
                                .and_then(|c| c.strip_prefix("h"))
                                .and_then(|n| n.parse().ok())
                                .unwrap_or(0);
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "tools": [],
                                    "nextCursor": format!("h{}", page + 1)
                                }
                            })
                        }
                        _ => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
                    };
                    let payload = serde_json::to_vec(&resp_body).unwrap();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(&payload).await;
                });
            }
        });

        // 11 pages * 12 tools = 132 ordinary tools + 2 synthetic task tools = 134 total.
        let paged = Tools::connect(&[json!({
            "type": "http",
            "name": "paged-tasks",
            "url": format!("http://{addr}/paged"),
            "headers": []
        })])
        .await
        .expect("task-enabled server with 11 pages and 132 ordinary tools should succeed");
        assert_eq!(paged.tools.len(), 134);
        assert!(paged.tools.contains_key("mcp_0_tasks_get"));
        assert!(paged.tools.contains_key("mcp_0_tasks_cancel"));
        drop(paged);

        // Repeated cursor cycle fails closed.
        let err = Tools::connect(&[json!({
            "type": "http",
            "name": "cycle",
            "url": format!("http://{addr}/cycle"),
            "headers": []
        })])
        .await
        .err()
        .expect("repeated pagination cursor must fail");
        assert!(
            format!("{err:#}").contains("repeated pagination cursor"),
            "unexpected cycle error: {err:#}"
        );

        // Infinite distinct-cursor pagination terminates under overall discovery timeout.
        let timeout_err = Tools::connect_with_required_timeout(
            &[json!({
                "type": "http",
                "name": "hang",
                "url": format!("http://{addr}/hang"),
                "headers": []
            })],
            Duration::from_millis(180),
        )
        .await
        .err()
        .expect("infinite pagination must terminate at discovery timeout");
        assert!(
            format!("{timeout_err:#}").contains("MCP discovery timed out"),
            "unexpected timeout error: {timeout_err:#}"
        );
        server.abort();
    }
}
