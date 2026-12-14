//! Owner-listed ACP choices. Saved choices never grant a new provider route.
use crate::config::Config;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, path::Path};

#[derive(Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelOption {
    pub model: String,
    pub name: String,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub reasoning_efforts: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub route: String,
    pub model: String,
    pub reasoning_effort: Option<String>,
}

pub fn options(config: &Config) -> Vec<ModelOption> {
    if config.model_options.is_empty() {
        vec![ModelOption {
            model: config.provider.model.clone(),
            name: config.provider.model.clone(),
            reasoning_effort: config.provider.reasoning_effort.clone(),
            reasoning_efforts: config
                .provider
                .reasoning_effort
                .clone()
                .into_iter()
                .collect(),
        }]
    } else {
        config.model_options.clone()
    }
}

pub fn validate_options(config: &Config, home: &Path) -> Result<()> {
    if config.model_options.is_empty() {
        return Ok(());
    }
    ensure!(
        config.model_options.len() <= 32,
        "Too many configured model options"
    );
    let mut ids = HashSet::new();
    for choice in &config.model_options {
        ensure!(ids.insert(&choice.model), "Duplicate model option");
        ensure!(
            !choice.name.trim().is_empty() && choice.name.len() <= 200,
            "Invalid model option name"
        );
        ensure!(
            choice.reasoning_efforts.len() <= 8,
            "Too many reasoning choices"
        );
        let efforts: HashSet<_> = choice.reasoning_efforts.iter().collect();
        ensure!(
            efforts.len() == choice.reasoning_efforts.len(),
            "Duplicate reasoning option"
        );
        ensure!(
            choice.reasoning_effort.as_ref().map_or_else(
                || efforts.is_empty() || choice.reasoning_efforts.iter().any(|e| e == "default"),
                |v| efforts.contains(v)
            ),
            "Default reasoning effort must be offered"
        );
        for effort in std::iter::once(choice.reasoning_effort.clone()).chain(
            choice
                .reasoning_efforts
                .iter()
                .map(|e| (e != "default").then(|| e.clone())),
        ) {
            let mut candidate = config.clone();
            candidate.model_options.clear();
            candidate.provider.model = choice.model.clone();
            candidate.provider.reasoning_effort = effort;
            candidate.validate(home)?;
        }
    }
    let current = config
        .model_options
        .iter()
        .find(|c| c.model == config.provider.model)
        .context("Configured default model must be in model_options")?;
    ensure!(
        current.reasoning_effort == config.provider.reasoning_effort,
        "Default model reasoning must match provider configuration"
    );
    Ok(())
}

fn sorted_json(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let fields: std::collections::BTreeMap<_, _> =
                map.into_iter().map(|(k, v)| (k, sorted_json(v))).collect();
            serde_json::to_value(fields).unwrap()
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted_json).collect()),
        v => v,
    }
}

/// Identifies the provider route and account selector — not secrets, the
/// selected model, reasoning effort, native tool grants, or wire-spelling flags.
pub fn route(config: &Config) -> String {
    let p = &config.provider;
    let identity = json!({
        "kind": p.kind,
        "endpoint": p.endpoint,
        "api_version": p.api_version,
        "auth": p.auth,
        "api_key_env": p.api_key_env,
        "chatgpt_credentials_file": p.chatgpt_credentials_file,
    });
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&sorted_json(identity)).unwrap())
    )
}

/// Legacy route digest written by earlier runtimes that hashed the full
/// `config.provider` struct (minus model/reasoning/opt-in/token_limit_parameter).
fn legacy_route(provider: &crate::config::Provider) -> String {
    let mut value = serde_json::to_value(provider).unwrap();
    let map = value.as_object_mut().unwrap();
    map.remove("model");
    map.remove("reasoning_effort");
    map.remove("allow_unverified_model");
    map.remove("token_limit_parameter");
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&sorted_json(value)).unwrap())
    )
}

pub fn route_matches(config: &Config, saved_route: &str) -> bool {
    if saved_route == route(config) || saved_route == legacy_route(&config.provider) {
        return true;
    }
    // Also recognize legacy sessions saved before native.tools was added.
    if !config.provider.native.tools.is_empty() {
        let mut without_tools = config.provider.clone();
        without_tools.native.tools.clear();
        if saved_route == legacy_route(&without_tools) {
            return true;
        }
    }
    false
}

pub fn apply(config: &Config, selection: &Selection) -> Result<Config> {
    ensure!(
        route_matches(config, &selection.route),
        "Saved model choice belongs to a different provider route or account configuration; restore that configuration or start a new session"
    );
    let choices = options(config);
    let choice = choices.iter().find(|c| c.model == selection.model)
        .context("Saved model is no longer offered; restore the configured option or start a new session")?;
    ensure!(
        selection.reasoning_effort.as_ref().map_or_else(
            || choice.reasoning_efforts.is_empty()
                || choice.reasoning_efforts.iter().any(|e| e == "default"),
            |e| choice.reasoning_efforts.contains(e)
        ),
        "Saved reasoning effort is no longer offered; restore the configured option"
    );
    let mut selected = config.clone();
    selected.provider.model = selection.model.clone();
    selected.provider.reasoning_effort = selection.reasoning_effort.clone();
    Ok(selected)
}

pub fn config_options(config: &Config) -> Vec<Value> {
    let choices = options(config);
    let mut result = vec![
        json!({"id":"model","name":"Model","category":"model","type":"select","currentValue":config.provider.model,
        "options":choices.iter().map(|c|json!({"value":c.model,"name":c.name})).collect::<Vec<_>>()}),
    ];
    let choice = choices
        .iter()
        .find(|c| c.model == config.provider.model)
        .unwrap();
    if !choice.reasoning_efforts.is_empty() {
        let efforts: Vec<_> = choice
            .reasoning_efforts
            .iter()
            .map(|e| json!({"value":e,"name":if e == "default" { "Provider default" } else { e }}))
            .collect();
        result.push(json!({"id":"reasoning_effort","name":"Reasoning effort","category":"thought_level","type":"select",
            "currentValue":config.provider.reasoning_effort.as_deref().unwrap_or("default"),"options":efforts}));
    }
    result
}

pub fn allows(config: &Config, key: &str, value: &str) -> bool {
    let choices = options(config);
    match key {
        "model" => choices.iter().any(|c| c.model == value),
        "reasoning_effort" => choices
            .iter()
            .find(|c| c.model == config.provider.model)
            .is_some_and(|c| c.reasoning_efforts.iter().any(|e| e == value)),
        _ => false,
    }
}

fn portable_provider_state(
    kind: crate::config::ProviderKind,
    item: &Value,
    object: &serde_json::Map<String, Value>,
) -> bool {
    use crate::config::ProviderKind;
    if item["provider"].as_str() != Some(kind.id()) {
        return false;
    }
    if !object.keys().all(|k| {
        matches!(
            k.as_str(),
            "type" | "provider" | "message" | "_follows_sha256" | "_model"
        )
    }) {
        return false;
    }
    let Some(msg) = item["message"].as_object() else {
        return false;
    };
    match kind {
        ProviderKind::ChatCompletions | ProviderKind::Litellm | ProviderKind::Ollama => {
            msg.get("role").and_then(Value::as_str) == Some("assistant")
                && msg.keys().all(|k| {
                    matches!(
                        k.as_str(),
                        "role"
                            | "content"
                            | "tool_calls"
                            | "reasoning"
                            | "reasoning_content"
                            | "thinking"
                    )
                })
        }
        ProviderKind::Anthropic => {
            msg.get("role").and_then(Value::as_str) == Some("assistant")
                && msg.keys().all(|k| matches!(k.as_str(), "role" | "content"))
                && msg
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|parts| {
                        parts
                            .iter()
                            .all(|p| matches!(p["type"].as_str(), Some("text" | "tool_use")))
                    })
        }
        ProviderKind::Gemini => {
            msg.get("role").and_then(Value::as_str) == Some("model")
                && msg.keys().all(|k| matches!(k.as_str(), "role" | "parts"))
                && msg
                    .get("parts")
                    .and_then(Value::as_array)
                    .is_some_and(|parts| {
                        parts.iter().all(|p| {
                            p.as_object().is_some_and(|o| {
                                p["thought"] != true
                                    && !o.contains_key("thoughtSignature")
                                    && o.keys()
                                        .all(|k| matches!(k.as_str(), "text" | "functionCall"))
                            })
                        })
                    })
        }
        _ => false,
    }
}

/// Same-route portability check: allow plain text, settled tool call/output pairs,
/// and non-signed same-provider assistant state. Refuse opaque encrypted reasoning,
/// compaction, signed thinking/thought blocks, foreign provider state, unpaired
/// tool calls, user media, and active (uncompacted) tool images.
pub fn portable_history(
    kind: crate::config::ProviderKind,
    items: &[Value],
    active_window_start: usize,
) -> bool {
    use crate::config::ProviderKind;
    let mut call_ids = HashSet::new();
    let mut output_ids = HashSet::new();
    for item in items {
        if item["type"] == "function_call" {
            let Some(id) = item["call_id"].as_str().filter(|s| !s.is_empty()) else {
                return false;
            };
            if !call_ids.insert(id) {
                return false;
            }
        } else if item["type"] == "function_call_output" {
            let Some(id) = item["call_id"].as_str().filter(|s| !s.is_empty()) else {
                return false;
            };
            if !output_ids.insert(id) {
                return false;
            }
        }
    }
    if call_ids != output_ids {
        return false;
    }
    let uses_provider_state = matches!(
        kind,
        ProviderKind::ChatCompletions
            | ProviderKind::Litellm
            | ProviderKind::Ollama
            | ProviderKind::Anthropic
            | ProviderKind::Gemini
    );
    items.iter().enumerate().all(|(idx, item)| {
        let Some(object) = item.as_object() else {
            return false;
        };
        if item["type"] == "provider_state" {
            return uses_provider_state && portable_provider_state(kind, item, object);
        }
        if item["type"] == "function_call" {
            return object.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "type"
                        | "call_id"
                        | "name"
                        | "arguments"
                        | "_wire_call_id"
                        | "_provider_shadow"
                        | "id"
                        | "status"
                )
            }) && item["name"].is_string()
                && item["arguments"].is_string();
        }
        if item["type"] == "function_call_output" {
            let archived = idx < active_window_start;
            return object.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "type" | "call_id" | "output" | "_acp_content" | "_tool_images"
                )
            }) && item["output"].is_string()
                && item
                    .get("_acp_content")
                    .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty))
                && (archived
                    || item
                        .get("_tool_images")
                        .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty)));
        }
        let allow_shadow = uses_provider_state && item["role"].as_str() == Some("assistant");
        matches!(item["role"].as_str(), Some("user" | "assistant"))
            && item.get("type").is_none_or(|v| v == "message")
            && object.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "type"
                        | "role"
                        | "content"
                        | "_acp_prompt"
                        | "_acp_message_id"
                        | "id"
                        | "status"
                ) || (allow_shadow && k == "_provider_shadow")
            })
            && (item["content"].is_string()
                || item["content"].as_array().is_some_and(|parts| {
                    parts.iter().all(|part| {
                        matches!(
                            part["type"].as_str(),
                            Some("text" | "input_text" | "output_text")
                        ) && part["text"].is_string()
                            && part.as_object().is_some_and(|p| {
                                p.keys()
                                    .all(|k| matches!(k.as_str(), "type" | "text" | "annotations"))
                                    && p.get("annotations")
                                        .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty))
                            })
                    })
                }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderKind;

    #[test]
    fn chat_completions_plain_and_settled_tool_history_is_portable() {
        let items = vec![
            json!({"role": "user", "content": "hi"}),
            json!({"type": "provider_state", "provider": "chat-completions", "_model": "m1",
                   "message": {"role": "assistant", "content": "ok", "reasoning": "thought"}}),
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}], "_provider_shadow": true}),
            json!({"type": "function_call", "call_id": "c1", "name": "workspace_list", "arguments": "{}", "_provider_shadow": true}),
            json!({"type": "function_call_output", "call_id": "c1", "output": "[]"}),
        ];
        assert!(portable_history(ProviderKind::ChatCompletions, &items, 0));
        // Foreign provider state must still be refused.
        assert!(!portable_history(ProviderKind::Openai, &items, 0));
    }

    #[test]
    fn anthropic_and_gemini_refuse_signed_or_thought_blocks_only() {
        let anthropic_ok = vec![json!({
            "type": "provider_state", "provider": "anthropic", "_follows_sha256": "abc",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "hi"}]}
        })];
        let anthropic_signed = vec![json!({
            "type": "provider_state", "provider": "anthropic",
            "message": {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "x", "signature": "sig"},
                {"type": "text", "text": "hi"}
            ]}
        })];
        assert!(portable_history(ProviderKind::Anthropic, &anthropic_ok, 0));
        assert!(!portable_history(
            ProviderKind::Anthropic,
            &anthropic_signed,
            0
        ));

        let gemini_ok = vec![json!({
            "type": "provider_state", "provider": "gemini",
            "message": {"role": "model", "parts": [{"text": "hi"}]}
        })];
        let gemini_sig = vec![json!({
            "type": "provider_state", "provider": "gemini",
            "message": {"role": "model", "parts": [{"text": "hi", "thoughtSignature": "sig"}]}
        })];
        assert!(portable_history(ProviderKind::Gemini, &gemini_ok, 0));
        assert!(!portable_history(ProviderKind::Gemini, &gemini_sig, 0));
    }

    #[test]
    fn active_vs_archived_tool_images_and_unpaired_calls() {
        let with_img = vec![
            json!({"role": "user", "content": "old"}),
            json!({"type": "function_call", "call_id": "c1", "name": "snap", "arguments": "{}"}),
            json!({"type": "function_call_output", "call_id": "c1", "output": "ok", "_tool_images": [{"mimeType": "image/png", "data": "AA"}]}),
            json!({"role": "user", "content": "recent"}),
        ];
        // Active window starts at 0: image is active -> refused.
        assert!(!portable_history(
            ProviderKind::ChatCompletions,
            &with_img,
            0
        ));
        // Active window starts at 3: index 2 is archived -> allowed.
        assert!(portable_history(
            ProviderKind::ChatCompletions,
            &with_img,
            3
        ));
        // Unpaired function_call -> refused even if archived.
        let unpaired = vec![
            json!({"type": "function_call", "call_id": "c1", "name": "snap", "arguments": "{}"}),
        ];
        assert!(!portable_history(
            ProviderKind::ChatCompletions,
            &unpaired,
            1
        ));
    }
}
