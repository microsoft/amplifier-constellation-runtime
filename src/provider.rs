mod compaction;
mod history;
mod identity;
mod rejection;
mod stream;
mod websocket;

use crate::{
    config::{Config, ProviderAuth, ProviderKind},
    rpc::Peer,
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
pub(crate) use history::FOLLOWS;
use serde_json::{Value, json};
use stream::{Collector, Frames};
use tokio_util::sync::CancellationToken;

const MAX_HTTP_RETRIES: u32 = 3;
const MAX_BACKOFF_SECS: u64 = 15;
const MAX_RETRY_AFTER_SECS: u64 = 30;

#[derive(Debug)]
struct HttpRequestFailure {
    message: String,
    http_status: Option<u16>,
    attempts: u32,
    retryable: bool,
}

impl std::fmt::Display for HttpRequestFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HttpRequestFailure {}

fn is_retryable_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504 | 529)
}

fn is_retryable_transport_error(err: &reqwest::Error) -> bool {
    if err.is_builder() || err.is_redirect() || err.is_decode() {
        return false;
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    while let Some(cause) = source {
        if cause.downcast_ref::<rustls::Error>().is_some() {
            return false;
        }
        source = cause.source();
    }
    err.is_connect() || err.is_timeout() || err.is_request()
}

fn parse_retry_after_seconds(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok()
}

fn retry_delay(attempt: u32, retry_after_header: Option<&str>) -> std::time::Duration {
    if let Some(secs) = retry_after_header
        .and_then(parse_retry_after_seconds)
        .filter(|&secs| secs <= MAX_RETRY_AFTER_SECS)
    {
        return std::time::Duration::from_secs(secs);
    }
    let secs = 1u64
        .checked_shl(attempt.saturating_sub(1).min(10))
        .unwrap_or(MAX_BACKOFF_SECS)
        .min(MAX_BACKOFF_SECS);
    std::time::Duration::from_secs(secs)
}

fn failure_category(http_status: Option<u16>) -> &'static str {
    match http_status {
        Some(429) => "rate_limit",
        Some(500..=599) => "provider_unavailable",
        Some(400 | 422) => "invalid_request",
        Some(401 | 403) => "auth",
        _ => "provider_or_transport",
    }
}

fn failure_event_data(err: &anyhow::Error) -> Value {
    if let Some(failure) = err.downcast_ref::<HttpRequestFailure>() {
        let mut data = json!({
            "stage": "provider_request",
            "category": failure_category(failure.http_status),
            "code": "request_failed",
            "attempts": failure.attempts,
            "retryable": failure.retryable,
        });
        if let Some(status) = failure.http_status {
            data["http_status"] = json!(status);
        }
        data
    } else {
        json!({
            "stage": "provider_request",
            "category": "provider_or_transport",
            "code": "request_failed",
            "attempts": 1,
            "retryable": false,
        })
    }
}

pub struct Provider {
    client: reqwest::Client,
    config: Config,
    key: Option<String>,
    websocket: Option<websocket::Client>,
    compactions: usize,
    context_tokens: u64,
    calibrator: crate::context::TokenCalibrator,
    pub(crate) boundary_inputs: Vec<crate::steering::Input>,
    /// Local observations produced since the last provider response. These are
    /// separate from the refreshed/compacted projection of earlier history.
    pub(crate) continuation_items: Vec<Value>,
}
impl Provider {
    pub fn new(config: &Config) -> Result<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let p = &config.provider;
        let key = if p.kind == ProviderKind::Mock
            || matches!(p.auth, ProviderAuth::None | ProviderAuth::Chatgpt)
        {
            None
        } else {
            std::env::var(&p.api_key_env)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|s| !s.is_empty())
        };
        let required = !matches!(p.auth, ProviderAuth::None | ProviderAuth::Chatgpt)
            && p.kind != ProviderKind::Mock
            && (p.auth != ProviderAuth::Auto
                || matches!(
                    p.kind,
                    ProviderKind::Openai
                        | ProviderKind::AzureOpenai
                        | ProviderKind::Anthropic
                        | ProviderKind::Gemini
                        | ProviderKind::GithubCopilot
                ));
        ensure!(
            !required || key.is_some(),
            "Configure {} in this runtime's private environment",
            p.api_key_env
        );
        ensure!(
            key.as_ref()
                .is_none_or(|v| !v.chars().any(char::is_control)),
            "Model credential contains an unexpected control character"
        );
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(15))
            .read_timeout(std::time::Duration::from_secs(
                config.limits.provider_idle_seconds,
            ));
        if let Some(path) = &p.tls_ca_file {
            for cert in reqwest::Certificate::from_pem_bundle(&std::fs::read(path)?)? {
                builder = builder.add_root_certificate(cert);
            }
        }
        Ok(Self {
            client: builder.build()?,
            config: config.clone(),
            key,
            websocket: None,
            compactions: 0,
            context_tokens: 0,
            calibrator: crate::context::TokenCalibrator::default(),
            boundary_inputs: vec![],
            continuation_items: vec![],
        })
    }
    pub(crate) fn context_tokens(&self) -> u64 {
        self.context_tokens
    }
    pub(crate) fn context_window_tokens(&self) -> usize {
        self.config.context_window_tokens()
    }
    pub(crate) fn calibrator(&self) -> crate::context::TokenCalibrator {
        self.calibrator
    }
    pub(crate) fn set_calibrator(&mut self, calibrator: crate::context::TokenCalibrator) {
        self.calibrator = calibrator;
    }
    pub(crate) fn observe_token_ratio(&mut self, sent_bytes: usize, input_tokens: u64) {
        self.calibrator.observe(sent_bytes, input_tokens);
    }
    pub(crate) fn context_budget(
        &self,
        fixed_bytes: usize,
    ) -> Result<crate::context::ContextBudget> {
        crate::context::ContextBudget::compute(
            self.context_window_tokens(),
            self.config.limits.max_output_tokens,
            self.config.limits.max_context_bytes,
            &self.config.context,
            self.calibrator,
            fixed_bytes,
        )
    }
    async fn headers(
        &self,
        mut request: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder> {
        let p = &self.config.provider;
        if p.auth == ProviderAuth::Chatgpt {
            let token = crate::chatgpt::access_token(
                p.chatgpt_credentials_file
                    .as_ref()
                    .context("ChatGPT sign-in is not configured")?,
            )
            .await?;
            return Ok(request.bearer_auth(token));
        }
        if p.kind == ProviderKind::Anthropic {
            request = request.header("anthropic-version", "2023-06-01");
            let mut betas = p.native.anthropic_betas.clone();
            if self.native_context() && !betas.iter().any(|b| b == "compact-2026-09-04") {
                betas.push("compact-2026-09-04".into());
            }
            if !betas.is_empty() {
                request = request.header("anthropic-beta", betas.join(","));
            }
        }
        if let Some(key) = &self.key {
            let api_key = p.auth == ProviderAuth::ApiKey
                || (p.auth == ProviderAuth::Auto
                    && matches!(
                        p.kind,
                        ProviderKind::Anthropic | ProviderKind::Gemini | ProviderKind::AzureOpenai
                    ));
            if api_key {
                request = request.header(
                    match p.kind {
                        ProviderKind::Anthropic => "x-api-key",
                        ProviderKind::Gemini => "x-goog-api-key",
                        _ => "api-key",
                    },
                    key,
                );
            } else {
                request = request.bearer_auth(key);
            }
        }
        Ok(request)
    }
    /// What a request sends before its messages: the instructions and the
    /// tools as this provider receives them.
    fn request_settings(&self, instructions: &str, tools: &[Value]) -> Result<String> {
        let (_, body) = self.request(instructions, &[], tools)?;
        Ok(history::digest(&json!([instructions, body["tools"]])))
    }
    fn request(
        &self,
        instructions: &str,
        items: &[Value],
        tools: &[Value],
    ) -> Result<(reqwest::Url, Value)> {
        self.request_with_switch(instructions, items, tools, false)
    }
    fn request_with_switch(
        &self,
        instructions: &str,
        items: &[Value],
        tools: &[Value],
        model_switched: bool,
    ) -> Result<(reqwest::Url, Value)> {
        let p = &self.config.provider;
        let mut url = reqwest::Url::parse(&p.endpoint)?;
        let max = self.config.limits.max_output_tokens;
        let tools = if p.native.disable_function_tools {
            &[][..]
        } else {
            tools
        };
        let mut body = match p.kind {
            ProviderKind::Openai | ProviderKind::AzureOpenai | ProviderKind::Vllm => {
                ensure!(
                    items.iter().all(|v| v["type"] != "provider_state"),
                    "Cannot send another provider's state to Responses"
                );
                let mut b = json!({"model":p.model,"instructions":instructions,"input":history::responses(items),"tools":tools,"max_output_tokens":max,"store":false,"stream":true});
                if p.auth == ProviderAuth::Chatgpt {
                    b.as_object_mut().unwrap().remove("max_output_tokens");
                }
                if p.kind != ProviderKind::Vllm {
                    b["include"] = json!(["reasoning.encrypted_content"]);
                    // Workers are the explicit concurrent primitive. Other
                    // tools still execute sequentially in the parent engine.
                    b["parallel_tool_calls"] =
                        json!(tools.iter().any(|tool| tool["name"] == "spawn_worker"));
                }
                // Responses currently rejects response.steer when automatic
                // compaction is enabled. Use /compact at a settled boundary.
                if let Some(e) = &p.reasoning_effort {
                    b["reasoning"] = json!({"effort":e});
                }
                if let Some(version) = &p.api_version {
                    url.query_pairs_mut().append_pair("api-version", version);
                }
                b
            }
            ProviderKind::Anthropic => {
                let ts:Vec<_>=tools.iter().map(|t|json!({"name":t["name"],"description":t["description"],"input_schema":t["parameters"]})).collect();
                let caching = self.config.context.prompt_caching;
                let messages = if caching {
                    history::anthropic_cached(items)?
                } else {
                    history::messages(p.kind, items)?
                };
                let mut b = json!({"model":p.model,"system":instructions,"messages":messages,"tools":ts,"max_tokens":max,"stream":true});
                if caching {
                    b["system"] = json!([{"type":"text","text":instructions,"cache_control":{"type":"ephemeral"}}]);
                    b["cache_control"] = json!({"type":"ephemeral"});
                }
                if let Some(e) = &p.reasoning_effort {
                    b["thinking"] = json!({"type":"adaptive"});
                    b["output_config"] = json!({"effort":e});
                }
                b
            }
            ProviderKind::Gemini => {
                url.path_segments_mut()
                    .map_err(|_| anyhow::anyhow!("Invalid Gemini base URL"))?
                    .pop_if_empty()
                    .push("models")
                    .push(&format!(
                        "{}:streamGenerateContent",
                        p.model.strip_prefix("models/").unwrap_or(&p.model)
                    ));
                url.query_pairs_mut().append_pair("alt", "sse");
                let ts: Vec<_> = tools
                    .iter()
                    .map(|t| {
                        json!({
                            "name": t["name"],
                            "description": t["description"],
                            "parametersJsonSchema": normalize_gemini_schema(&t["parameters"])
                        })
                    })
                    .collect();
                let mut b = json!({"systemInstruction":{"parts":[{"text":instructions}]},"contents":history::messages(p.kind,items)?,"tools":[{"functionDeclarations":ts}],"generationConfig":{"maxOutputTokens":max}});
                if let Some(e) = &p.reasoning_effort {
                    b["generationConfig"]["thinkingConfig"] =
                        json!({"thinkingLevel":e.to_ascii_uppercase()});
                }
                if let Some(budget) = p.thinking_budget_tokens {
                    b["generationConfig"]["thinkingConfig"] = json!({"thinkingBudget":budget});
                }
                b
            }
            ProviderKind::Ollama | ProviderKind::ChatCompletions | ProviderKind::Litellm => {
                let mut messages = vec![json!({"role":"system","content":instructions})];
                messages.extend(history::messages_for_model(
                    p.kind,
                    &p.model,
                    model_switched,
                    items,
                )?);
                let ts:Vec<_>=tools.iter().map(|t|json!({"type":"function","function":{"name":t["name"],"description":t["description"],"parameters":t["parameters"]}})).collect();
                let mut b = json!({"model":p.model,"messages":messages,"tools":ts,"stream":true});
                if p.kind == ProviderKind::Ollama {
                    b["options"] = json!({"num_predict":max});
                    if let Some(e) = &p.reasoning_effort {
                        b["think"] = json!(e);
                    }
                } else {
                    b[p.token_limit_parameter.id()] = json!(max);
                    b["stream_options"] = json!({"include_usage":true});
                    if let Some(e) = &p.reasoning_effort {
                        b["reasoning_effort"] = json!(e);
                    }
                }
                b
            }
            ProviderKind::Mock | ProviderKind::GithubCopilot => {
                bail!("This provider does not use the HTTP transport")
            }
        };
        if tools.is_empty() {
            body.as_object_mut().unwrap().remove("tools");
        }
        if !p.native.tools.is_empty() {
            if matches!(p.kind, ProviderKind::Openai | ProviderKind::AzureOpenai)
                && self.config.limits.max_tool_calls > 0
            {
                body["max_tool_calls"] = json!(self.config.limits.max_tool_calls);
            }
            if !body["tools"].is_array() {
                body["tools"] = json!([]);
            }
            body["tools"]
                .as_array_mut()
                .unwrap()
                .extend(p.native.tools.clone());
        }
        if p.native.computer.is_some() {
            if !body["tools"].is_array() {
                body["tools"] = json!([]);
            }
            body["tools"]
                .as_array_mut()
                .unwrap()
                .push(json!({"type":"computer"}));
        }
        if p.kind == ProviderKind::Anthropic
            && let Some(container) = items
                .iter()
                .rev()
                .find_map(|v| v.get("container").filter(|v| v["id"].is_string()))
        {
            body["container"] = container["id"].clone();
        }
        if p.kind == ProviderKind::Gemini {
            if !p.native.response_modalities.is_empty() {
                body["generationConfig"]["responseModalities"] =
                    json!(p.native.response_modalities);
            }
            if let Some(v) = &p.native.image_config {
                body["generationConfig"]["imageConfig"] = v.clone();
            }
            if let Some(v) = &p.native.speech_config {
                body["generationConfig"]["speechConfig"] = v.clone();
            }
        }
        if let Some(schema) = &p.native.json_schema {
            match p.kind {
                ProviderKind::Openai | ProviderKind::AzureOpenai | ProviderKind::Vllm => {
                    body["text"] = json!({"format":{"type":"json_schema","name":"agent_output","schema":schema,"strict":true}})
                }
                ProviderKind::Anthropic => {
                    body["output_config"]["format"] = json!({"type":"json_schema","schema":schema})
                }
                ProviderKind::Gemini => {
                    body["generationConfig"]["responseMimeType"] = json!("application/json");
                    body["generationConfig"]["responseJsonSchema"] = schema.clone();
                }
                ProviderKind::Ollama => body["format"] = schema.clone(),
                _ => {
                    body["response_format"] = json!({"type":"json_schema","json_schema":{"name":"agent_output","schema":schema,"strict":true}})
                }
            }
        }
        Ok((url, body))
    }
    /// Every top-level field `request` can send for a protocol. A refusal is
    /// described in these words only, whether or not this request used them.
    fn request_fields(kind: ProviderKind) -> &'static [&'static str] {
        match kind {
            ProviderKind::Openai | ProviderKind::AzureOpenai | ProviderKind::Vllm => &[
                "model",
                "instructions",
                "input",
                "tools",
                "max_output_tokens",
                "store",
                "stream",
                "include",
                "parallel_tool_calls",
                "reasoning",
                "max_tool_calls",
                "text",
            ],
            ProviderKind::Anthropic => &[
                "model",
                "system",
                "messages",
                "tools",
                "max_tokens",
                "stream",
                "cache_control",
                "thinking",
                "output_config",
                "container",
            ],
            ProviderKind::Gemini => &["systemInstruction", "contents", "tools", "generationConfig"],
            ProviderKind::Ollama => &[
                "model", "messages", "tools", "stream", "options", "think", "format",
            ],
            ProviderKind::ChatCompletions | ProviderKind::Litellm => &[
                "model",
                "messages",
                "tools",
                "stream",
                "max_tokens",
                "max_completion_tokens",
                "stream_options",
                "reasoning_effort",
                "response_format",
            ],
            ProviderKind::Mock | ProviderKind::GithubCopilot => &[],
        }
    }
    pub async fn complete(
        &mut self,
        instructions: &str,
        items: &[Value],
        tools: &[Value],
        peer: &Peer,
        cancel: &CancellationToken,
        inbox: std::sync::Arc<crate::steering::Inbox>,
    ) -> Result<Value> {
        let mut result = self
            .complete_inner(instructions, items, tools, peer, cancel, inbox.clone())
            .await;
        if let Ok(response) = &mut result {
            self.context_tokens = compaction::context_tokens(&response["usage"]);
            // The reply keeps a record of what it was produced after, so a
            // later view can tell whether its reasoning still follows that.
            if matches!(
                self.config.provider.kind,
                ProviderKind::ChatCompletions | ProviderKind::Litellm | ProviderKind::Ollama
            ) && let Some(reply) = response["output"]
                .as_array_mut()
                .and_then(|output| output.first_mut())
                .filter(|item| item["type"] == "provider_state")
            {
                reply["_model"] = json!(self.config.provider.model);
            }
            if self.config.provider.kind == ProviderKind::Anthropic
                && let Some(reply) = response["output"]
                    .as_array_mut()
                    .and_then(|output| output.first_mut())
                    .filter(|item| item["type"] == "provider_state")
                && let Ok((_, request)) = self
                    .request_settings(instructions, tools)
                    .and_then(|settings| history::anthropic_prefixes(&settings, items))
            {
                reply[history::FOLLOWS] = json!(request);
            }
        }
        if let Err(err) = &result
            && (self.config.provider.kind != ProviderKind::Openai || self.websocket.is_none())
        {
            let _ = inbox.store.event(
                &inbox.sid,
                Some(&inbox.turn),
                "model.failed",
                failure_event_data(err),
            );
        }
        if let Ok(response) = &mut result
            && !self.boundary_inputs.is_empty()
        {
            response["_steering_inputs"] = serde_json::to_value(&self.boundary_inputs)?;
            inbox.state(&self.boundary_inputs, "incorporated", None)?;
            inbox
                .receipts(&self.boundary_inputs, "incorporated", peer)
                .await?;
        }
        self.boundary_inputs.clear();
        result
    }
    async fn complete_inner(
        &mut self,
        instructions: &str,
        items: &[Value],
        tools: &[Value],
        peer: &Peer,
        cancel: &CancellationToken,
        inbox: std::sync::Arc<crate::steering::Inbox>,
    ) -> Result<Value> {
        let sid = inbox.sid.clone();
        let sid = sid.as_str();
        let p = &self.config.provider;
        let mut messages = identity::Messages::default();
        if p.kind == ProviderKind::GithubCopilot {
            inbox.state(&self.boundary_inputs, "submitted", None)?;
            let mut response = crate::copilot::complete(
                &self.config,
                self.key
                    .as_deref()
                    .context("Configure the explicit Copilot credential")?,
                instructions,
                items,
                tools,
                cancel,
            )
            .await?;
            for item in response["output"].as_array().unwrap() {
                if let Some(content) = item["content"].as_array() {
                    for part in content {
                        peer.update(
                            sid,
                            messages.chunk(
                                &json!({"item_id":item["id"]}),
                                part["text"].as_str().unwrap_or(""),
                            ),
                        )
                        .await?;
                    }
                }
            }
            messages.finish(&mut response);
            return Ok(response);
        }
        if p.kind == ProviderKind::Mock {
            let text=p.mock_response.as_deref().unwrap_or("Mock response: this is a deterministic test provider; no model or tools were called.");
            ensure!(!cancel.is_cancelled(), "Cancelled");
            peer.update(sid, messages.chunk(&json!({}), text)).await?;
            let mut response = json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}],"usage":{"mock":true}});
            messages.finish(&mut response);
            return Ok(response);
        }
        let model_switched = inbox.store.has_model_switch(sid)?;
        let (url, body) = self.request_with_switch(instructions, items, tools, model_switched)?;
        if p.kind == ProviderKind::Openai {
            if self.websocket.is_none() {
                self.websocket = Some(
                    websocket::Client::start(self, peer.clone(), inbox, cancel.clone()).await?,
                );
            }
            return self
                .websocket
                .as_mut()
                .unwrap()
                .complete(body, std::mem::take(&mut self.continuation_items))
                .await;
        }
        let mut first_request = Some(
            self.headers(self.client.post(url.clone()))
                .await?
                .json(&body),
        );
        inbox.state(&self.boundary_inputs, "submitted", None)?;
        let response = self
            .send_with_retry(&url, &body, &mut first_request, cancel)
            .await?;
        let mut bytes = response.bytes_stream();
        let mut frames = Frames::default();
        let mut collector = Collector::new(p.kind);
        let ndjson = p.kind == ProviderKind::Ollama;
        loop {
            let next = tokio::select! {_=cancel.cancelled()=>bail!("Cancelled"),v=bytes.next()=>v};
            let Some(chunk) = next else { break };
            for data in frames.feed(&chunk.context("Model stream interrupted")?, ndjson)? {
                if data == "[DONE]" {
                    let mut response = collector.finish()?;
                    messages.finish(&mut response);
                    return Ok(response);
                }
                let event: Value =
                    serde_json::from_str(&data).context("Invalid model stream event")?;
                messages.observe(&event);
                for text in collector.event(event.clone())? {
                    if !text.is_empty() {
                        peer.update(sid, messages.chunk(&event, &text)).await?;
                    }
                }
                let completed = messages.completed(&event);
                peer.complete_public_message(sid, completed).await?;
                if collector.terminal() {
                    let mut response = collector.finish()?;
                    messages.finish(&mut response);
                    return Ok(response);
                }
            }
        }
        for data in frames.finish(ndjson)? {
            if data != "[DONE]" {
                let event: Value = serde_json::from_str(&data)?;
                messages.observe(&event);
                for text in collector.event(event.clone())? {
                    peer.update(sid, messages.chunk(&event, &text)).await?;
                }
                let completed = messages.completed(&event);
                peer.complete_public_message(sid, completed).await?;
            }
        }
        let mut response = collector.finish()?;
        messages.finish(&mut response);
        Ok(response)
    }

    async fn send_with_retry(
        &self,
        url: &reqwest::Url,
        body: &Value,
        first_request: &mut Option<reqwest::RequestBuilder>,
        cancel: &CancellationToken,
    ) -> Result<reqwest::Response> {
        let p = &self.config.provider;
        let max_attempts = MAX_HTTP_RETRIES + 1;
        for attempt in 1..=max_attempts {
            ensure!(!cancel.is_cancelled(), "Cancelled");
            let request = match first_request.take() {
                Some(req) => req,
                None => self
                    .headers(self.client.post(url.clone()))
                    .await?
                    .json(body),
            };
            let sent = tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("Cancelled"),
                r = request.send() => r,
            };
            match sent {
                Ok(response) if response.status().is_success() => return Ok(response),
                Ok(response) => {
                    let status = response.status().as_u16();
                    let retryable = is_retryable_status(status);
                    if retryable && attempt < max_attempts {
                        let retry_after = response
                            .headers()
                            .get(reqwest::header::RETRY_AFTER)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        drop(response);
                        let delay = retry_delay(attempt, retry_after.as_deref());
                        if !delay.is_zero() {
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => bail!("Cancelled"),
                                _ = tokio::time::sleep(delay) => {}
                            }
                        }
                        continue;
                    }
                    let refusal = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => bail!("Cancelled"),
                        v = rejection::Refusal::read(response) => v,
                    };
                    return Err(anyhow::Error::new(HttpRequestFailure {
                        message: refusal.describe(p, status, body),
                        http_status: Some(status),
                        attempts: attempt,
                        retryable,
                    }));
                }
                Err(err) => {
                    // Never replay unacknowledged mid-turn steering inputs after a
                    // post-connect transport drop: the server may have received them.
                    let retryable = is_retryable_transport_error(&err)
                        && (self.boundary_inputs.is_empty() || err.is_connect());
                    if retryable && attempt < max_attempts {
                        let delay = retry_delay(attempt, None);
                        if !delay.is_zero() {
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => bail!("Cancelled"),
                                _ = tokio::time::sleep(delay) => {}
                            }
                        }
                        continue;
                    }
                    return Err(anyhow::Error::new(HttpRequestFailure {
                        message: "Model endpoint could not be reached".into(),
                        http_status: None,
                        attempts: attempt,
                        retryable,
                    }));
                }
            }
        }
        unreachable!("retry loop always returns on the final attempt")
    }
}

impl Provider {
    /// Read a provider file already cited in this session. Destinations are
    /// derived from the configured API origin, never from a model-supplied URL.
    pub async fn file(
        &self,
        items: &[Value],
        id: &str,
        container: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        fn cited(v: &Value, id: &str, container: Option<&str>) -> bool {
            if v["file_id"] == id
                && (container.is_none() || v["container_id"].as_str() == container)
            {
                return true;
            }
            match v {
                Value::Array(a) => a.iter().any(|v| cited(v, id, container)),
                Value::Object(o) => o.values().any(|v| cited(v, id, container)),
                _ => false,
            }
        }
        ensure!(
            items
                .iter()
                .filter(|v| v["role"] != "user")
                .any(|v| cited(v, id, container)),
            "File was not returned by the provider in this session"
        );
        ensure!(
            id.len() <= 200
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
            "Invalid provider file ID"
        );
        let mut url = reqwest::Url::parse(&self.config.provider.endpoint)?;
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| anyhow::anyhow!("Invalid provider URL"))?;
            segments.pop_if_empty().pop();
            if let Some(c) = container {
                ensure!(
                    matches!(
                        self.config.provider.kind,
                        ProviderKind::Openai | ProviderKind::AzureOpenai
                    ),
                    "Container files require Responses"
                );
                ensure!(
                    !c.is_empty()
                        && c.len() <= 200
                        && c.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                    "Invalid container ID"
                );
                segments.push("containers").push(c);
            }
            segments.push("files").push(id).push("content");
        }
        let mut request = self.headers(self.client.get(url)).await?;
        if self.config.provider.kind == ProviderKind::Anthropic {
            request = request.header("anthropic-beta", "files-api-2025-04-14");
        }
        let work = async {
            let r = request
                .send()
                .await
                .map_err(|_| anyhow::anyhow!("Provider file could not be reached"))?;
            ensure!(
                r.status().is_success(),
                "Provider file failed (HTTP {})",
                r.status().as_u16()
            );
            let mime = r
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/octet-stream")
                .split(';')
                .next()
                .unwrap()
                .to_owned();
            let mut stream = r.bytes_stream();
            let mut data = vec![];
            while let Some(c) = stream.next().await {
                let c = c?;
                ensure!(
                    data.len() + c.len() <= 8 * 1024 * 1024,
                    "Provider file exceeds 8 MiB limit"
                );
                data.extend(c);
            }
            use base64::Engine;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&data);
            let content = if matches!(
                mime.as_str(),
                "image/png" | "image/jpeg" | "image/webp" | "image/gif"
            ) {
                json!({"type":"image","mimeType":mime,"data":b64})
            } else {
                json!({"type":"resource","resource":{"uri":format!("provider-file:///{id}"),"mimeType":mime,"blob":b64}})
            };
            Ok(json!({"file_id":id,"mime_type":mime,"bytes":data.len(),"_acp_content":[content]}))
        };
        tokio::select! {biased;_=cancel.cancelled()=>bail!("Provider file download cancelled"),r=work=>r}
    }
}

/// Gemini's `parametersJsonSchema` validator rejects `required` keys not listed in
/// the same node's `properties` (common in JSON Schema 2020-12 `anyOf`/`oneOf`
/// discriminated unions). Push those keys down into branches that define them.
fn normalize_gemini_schema(node: &Value) -> Value {
    match node {
        Value::Array(items) => Value::Array(items.iter().map(normalize_gemini_schema).collect()),
        Value::Object(map) => {
            let mut out: serde_json::Map<String, Value> = map
                .iter()
                .map(|(k, v)| (k.clone(), normalize_gemini_schema(v)))
                .collect();
            let missing: Vec<String> = match out.get("required").and_then(Value::as_array) {
                Some(req) => {
                    let props = out.get("properties").and_then(Value::as_object);
                    req.iter()
                        .filter_map(Value::as_str)
                        .filter(|k| !props.is_some_and(|p| p.contains_key(*k)))
                        .map(str::to_owned)
                        .collect()
                }
                None => Vec::new(),
            };
            if !missing.is_empty() {
                if let Some(req) = out.get_mut("required").and_then(Value::as_array_mut) {
                    req.retain(|v| v.as_str().is_none_or(|k| !missing.iter().any(|m| m == k)));
                    if req.is_empty() {
                        out.remove("required");
                    }
                }
                for branch_key in ["anyOf", "oneOf"] {
                    if let Some(branches) = out.get_mut(branch_key).and_then(Value::as_array_mut) {
                        for branch in branches {
                            if let Some(branch_obj) = branch.as_object_mut() {
                                let add: Vec<String> = branch_obj
                                    .get("properties")
                                    .and_then(Value::as_object)
                                    .map(|props| {
                                        missing
                                            .iter()
                                            .filter(|m| props.contains_key(m.as_str()))
                                            .cloned()
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                if !add.is_empty() {
                                    let req = branch_obj
                                        .entry("required")
                                        .or_insert_with(|| Value::Array(Vec::new()));
                                    if let Some(arr) = req.as_array_mut() {
                                        for m in add {
                                            if !arr.iter().any(|v| v.as_str() == Some(m.as_str())) {
                                                arr.push(Value::String(m));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TokenLimitParameter;

    fn body(kind: ProviderKind, parameter: TokenLimitParameter) -> Value {
        let mut config = Config::initial("/".into(), "Fixture".into(), "fixture".into());
        config.provider = crate::config::Provider::preset(kind, "fixture".into());
        config.provider.endpoint = "http://127.0.0.1:9/v1/chat/completions".into();
        config.provider.token_limit_parameter = parameter;
        let provider = Provider::new(&config).unwrap();
        provider.request("", &[], &[]).unwrap().1
    }

    #[test]
    fn compatible_chat_names_the_output_limit_as_the_owner_selected() {
        for kind in [ProviderKind::ChatCompletions, ProviderKind::Litellm] {
            let default = body(kind, TokenLimitParameter::default());
            assert_eq!(default["max_tokens"], 8192);
            assert!(default.get("max_completion_tokens").is_none());
            let selected = body(kind, TokenLimitParameter::MaxCompletionTokens);
            assert_eq!(selected["max_completion_tokens"], 8192);
            assert!(selected.get("max_tokens").is_none());
            // Only the field's name differs between the two requests.
            let mut renamed = default.clone();
            let limit = renamed.as_object_mut().unwrap().remove("max_tokens");
            renamed["max_completion_tokens"] = limit.unwrap();
            assert_eq!(renamed, selected);
        }
        let ollama = body(ProviderKind::Ollama, TokenLimitParameter::default());
        assert_eq!(ollama["options"]["num_predict"], 8192);
        assert!(ollama.get("max_tokens").is_none());
    }

    #[test]
    fn every_field_a_request_carries_is_in_its_protocols_vocabulary() {
        use ProviderKind::*;
        for kind in [
            AzureOpenai,
            Vllm,
            Anthropic,
            Gemini,
            Ollama,
            ChatCompletions,
            Litellm,
        ] {
            let mut config = Config::initial("/".into(), "Fixture".into(), "fixture".into());
            config.provider = crate::config::Provider::preset(kind, "fixture".into());
            config.provider.endpoint = "http://127.0.0.1:9/v1".into();
            config.provider.auth = ProviderAuth::None;
            config.provider.reasoning_effort = Some("low".into());
            config.provider.token_limit_parameter = match kind {
                Litellm => TokenLimitParameter::MaxCompletionTokens,
                _ => TokenLimitParameter::default(),
            };
            config.provider.native.json_schema = Some(json!({"type":"object"}));
            if kind == AzureOpenai {
                config.provider.native.tools = vec![json!({"type":"web_search"})];
            }
            let items = [json!({"role":"user","content":"hi","container":{"id":"c"}})];
            let tools = [json!({"name":"t","description":"d","parameters":{"type":"object"}})];
            let provider = Provider::new(&config).unwrap();
            let (_, body) = provider.request("", &items, &tools).unwrap();
            for field in body.as_object().unwrap().keys() {
                assert!(
                    Provider::request_fields(kind).contains(&field.as_str()),
                    "{} can send {field}; add it to request_fields",
                    kind.id()
                );
            }
        }
    }

    #[test]
    fn gemini_schema_pushes_parent_required_into_anyof_branches() {
        let schema = json!({
            "type": "object",
            "properties": {
                "capabilities": {
                    "type": ["array", "null"],
                    "items": {
                        "type": ["object", "null"],
                        "required": ["name"],
                        "anyOf": [
                            {"properties": {"name": {"const": "People"}}},
                            {"properties": {"name": {"const": "Email"}, "folders": {"type": "array"}}}
                        ]
                    }
                }
            },
            "required": ["capabilities"]
        });
        let normalized = normalize_gemini_schema(&schema);
        let items = &normalized["properties"]["capabilities"]["items"];
        assert!(items.get("required").is_none());
        assert_eq!(items["anyOf"][0]["required"], json!(["name"]));
        assert_eq!(items["anyOf"][1]["required"], json!(["name"]));
        assert_eq!(normalized["required"], json!(["capabilities"]));
    }

    #[test]
    fn responses_omits_max_tool_calls_when_unlimited_and_sends_when_positive() {
        for kind in [ProviderKind::Openai, ProviderKind::AzureOpenai] {
            let mut config = Config::initial("/".into(), "Fixture".into(), "fixture".into());
            config.provider = crate::config::Provider::preset(kind, "fixture".into());
            config.provider.endpoint = "http://127.0.0.1:9/v1/responses".into();
            config.provider.auth = ProviderAuth::None;
            config.provider.native.tools = vec![json!({"type":"web_search"})];
            assert_eq!(config.limits.max_tool_calls, 0);
            let provider = Provider::new(&config).unwrap();
            let (_, body) = provider.request("", &[], &[]).unwrap();
            assert!(body.get("max_tool_calls").is_none());

            config.limits.max_tool_calls = 12;
            let provider = Provider::new(&config).unwrap();
            let (_, body) = provider.request("", &[], &[]).unwrap();
            assert_eq!(body["max_tool_calls"], 12);
        }
    }

    #[test]
    fn retryable_status_classification_matches_transient_http_codes() {
        for status in [429, 500, 502, 503, 504, 529] {
            assert!(is_retryable_status(status), "status {status} should retry");
        }
        for status in [200, 400, 401, 403, 404, 413, 422] {
            assert!(
                !is_retryable_status(status),
                "status {status} must not retry"
            );
        }
    }

    #[test]
    fn retry_delay_uses_exponential_backoff_and_bounded_retry_after() {
        use std::time::Duration;
        assert_eq!(retry_delay(1, None), Duration::from_secs(1));
        assert_eq!(retry_delay(2, None), Duration::from_secs(2));
        assert_eq!(retry_delay(3, None), Duration::from_secs(4));
        assert_eq!(retry_delay(4, None), Duration::from_secs(8));
        assert_eq!(retry_delay(5, None), Duration::from_secs(15));
        assert_eq!(retry_delay(1, Some("0")), Duration::from_secs(0));
        assert_eq!(retry_delay(1, Some(" 7 ")), Duration::from_secs(7));
        assert_eq!(retry_delay(1, Some("30")), Duration::from_secs(30));
        // Over-cap or non-integer Retry-After falls back to bounded exponential backoff.
        assert_eq!(retry_delay(2, Some("31")), Duration::from_secs(2));
        assert_eq!(retry_delay(2, Some("not-a-number")), Duration::from_secs(2));
    }

    #[test]
    fn failure_event_data_classifies_http_status_without_leaking_text() {
        let err = anyhow::Error::new(HttpRequestFailure {
            message: "PRIVATE_MESSAGE_CANARY".into(),
            http_status: Some(503),
            attempts: 4,
            retryable: true,
        });
        let data = failure_event_data(&err);
        assert_eq!(
            data,
            json!({
                "stage": "provider_request",
                "category": "provider_unavailable",
                "code": "request_failed",
                "http_status": 503,
                "attempts": 4,
                "retryable": true,
            })
        );
        assert!(!data.to_string().contains("PRIVATE_MESSAGE_CANARY"));

        assert_eq!(failure_category(Some(429)), "rate_limit");
        assert_eq!(failure_category(Some(500)), "provider_unavailable");
        assert_eq!(failure_category(Some(529)), "provider_unavailable");
        assert_eq!(failure_category(Some(400)), "invalid_request");
        assert_eq!(failure_category(Some(422)), "invalid_request");
        assert_eq!(failure_category(Some(401)), "auth");
        assert_eq!(failure_category(Some(403)), "auth");
        assert_eq!(failure_category(Some(404)), "provider_or_transport");
        assert_eq!(failure_category(None), "provider_or_transport");
    }
}
