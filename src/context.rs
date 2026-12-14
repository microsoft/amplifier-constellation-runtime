//! A bounded model view over an unchanged, recoverable transcript. Completed-turn
//! compaction cuts at user-turn boundaries; when an active turn still exceeds the
//! context budget, already-consumed earlier tool outputs in that turn can be
//! projected to compact `session_history` pointers without altering saved history.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Conservative pre-calibration tokenization density (bytes per token). Safely
/// accommodates dense JSON, UUIDs, base64 IDs, and code before the first
/// provider response reports exact `input_tokens`.
pub const DEFAULT_BYTES_PER_TOKEN: f64 = 3.0;
pub const MIN_BYTES_PER_TOKEN: f64 = 1.5;
pub const MAX_BYTES_PER_TOKEN: f64 = 4.5;

/// Live bytes-per-token calibrator driven by provider-reported `input_tokens`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TokenCalibrator {
    bytes_per_token: f64,
    calibrated: bool,
}

impl Default for TokenCalibrator {
    fn default() -> Self {
        Self {
            bytes_per_token: DEFAULT_BYTES_PER_TOKEN,
            calibrated: false,
        }
    }
}

impl TokenCalibrator {
    pub fn from_observed(bytes_per_token: f64) -> Self {
        if bytes_per_token.is_finite() && bytes_per_token > 0.0 {
            Self {
                bytes_per_token: bytes_per_token.clamp(MIN_BYTES_PER_TOKEN, MAX_BYTES_PER_TOKEN),
                calibrated: true,
            }
        } else {
            Self::default()
        }
    }

    pub fn bytes_per_token(&self) -> f64 {
        self.bytes_per_token
    }

    pub fn rounded_bytes_per_token(&self) -> f64 {
        (self.bytes_per_token * 1000.0).round() / 1000.0
    }

    pub fn is_calibrated(&self) -> bool {
        self.calibrated
    }

    pub fn observe(&mut self, sent_bytes: usize, input_tokens: u64) {
        if sent_bytes == 0 || input_tokens == 0 {
            return;
        }
        let ratio = (sent_bytes as f64 / input_tokens as f64)
            .clamp(MIN_BYTES_PER_TOKEN, MAX_BYTES_PER_TOKEN);
        self.bytes_per_token = ratio;
        self.calibrated = true;
    }

    pub fn estimate_tokens(&self, bytes: usize) -> usize {
        if bytes == 0 {
            return 0;
        }
        ((bytes as f64) / self.bytes_per_token).ceil() as usize
    }

    pub fn tokens_to_bytes(&self, tokens: usize) -> usize {
        if tokens == 0 {
            return 0;
        }
        ((tokens as f64) * self.bytes_per_token)
            .floor()
            .min(usize::MAX as f64) as usize
    }
}

/// Token-driven context budget projected onto local byte accounting, bounded by
/// both the model's context token window and `limits.max_context_bytes`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContextBudget {
    /// Model's declared or fallback context window in tokens.
    pub window_tokens: usize,
    /// Hard input token ceiling (`window - max_output_tokens - 10% headroom`, min 4096).
    pub hard_token_limit: usize,
    /// Proactive compaction target in tokens (`min(compact_threshold_tokens, hard_token_limit)`).
    pub target_tokens: usize,
    /// Effective total request byte ceiling (`min(max_context_bytes, tokens_to_bytes(hard_token_limit))`).
    pub hard_total_bytes: usize,
    /// Fixed per-request overhead (instructions + serialized tool definitions).
    pub fixed_bytes: usize,
    /// Hard model-items byte ceiling (`hard_total_bytes - fixed_bytes`).
    pub hard_items_bytes: usize,
    /// Proactive compaction byte target for model items (`<= hard_items_bytes`).
    pub soft_items_bytes: usize,
    /// Calibrated or default bytes-per-token density used to derive byte bounds.
    pub bytes_per_token: f64,
}

impl ContextBudget {
    pub fn compute(
        window_tokens: usize,
        max_output_tokens: usize,
        max_context_bytes: usize,
        policy: &Policy,
        calibrator: TokenCalibrator,
        fixed_bytes: usize,
    ) -> Result<Self> {
        let hard_token_limit = window_tokens
            .saturating_sub(max_output_tokens)
            .saturating_sub(window_tokens / 10)
            .max(4096);
        let target_tokens = policy.compact_threshold_tokens.min(hard_token_limit);
        let token_hard_bytes = calibrator.tokens_to_bytes(hard_token_limit);
        let hard_total_bytes = max_context_bytes.min(token_hard_bytes);
        let hard_items_bytes = hard_total_bytes
            .checked_sub(fixed_bytes)
            .context("Instructions and tools exceed context budget")?;
        let token_soft_bytes = calibrator.tokens_to_bytes(target_tokens);
        let soft_total_bytes = hard_total_bytes.min(token_soft_bytes);
        let soft_items_bytes = soft_total_bytes.saturating_sub(fixed_bytes);
        Ok(Self {
            window_tokens,
            hard_token_limit,
            target_tokens,
            hard_total_bytes,
            fixed_bytes,
            hard_items_bytes,
            soft_items_bytes,
            bytes_per_token: calibrator.bytes_per_token(),
        })
    }
}

#[derive(Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub auto_compact: bool,
    /// Use native summaries for supported OpenAI/Anthropic routes. Other routes
    /// keep the explicit extractive fallback. Never reinterpret signed state.
    pub provider_compaction: bool,
    pub compact_threshold_tokens: usize,
    pub max_compactions_per_turn: usize,
    pub prompt_caching: bool,
    /// Preferred completed turns to keep verbatim, reduced only to fit budget.
    pub retain_recent_turns: usize,
    /// Maximum size of the extractive archive note, not a reasoning summary.
    pub archive_note_bytes: usize,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            auto_compact: true,
            provider_compaction: true,
            compact_threshold_tokens: 100_000,
            max_compactions_per_turn: 4,
            prompt_caching: true,
            retain_recent_turns: 3,
            archive_note_bytes: 8192,
        }
    }
}
impl Policy {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1024..=1_000_000).contains(&self.compact_threshold_tokens),
            "Invalid compaction token threshold"
        );
        ensure!(
            (1..=16).contains(&self.max_compactions_per_turn),
            "Invalid compaction request budget"
        );
        ensure!(
            (1..=32).contains(&self.retain_recent_turns),
            "Keep between 1 and 32 recent turns"
        );
        ensure!(
            (1024..=64 * 1024).contains(&self.archive_note_bytes),
            "Archive note must be between 1024 and 65536 bytes"
        );
        Ok(())
    }
}
pub struct View {
    pub items: Vec<Value>,
    pub checkpoint: Option<Value>,
}

/// The current controlling prompt and continuation do not fit after every
/// permitted completed-turn cut. This is local byte accounting, not a provider
/// rejection or permission to replay work. The engine decides whether a settled
/// turn can yield; an oversized first request remains an error.
#[derive(Debug)]
pub struct ActiveTurnCapacity {
    pub available_bytes: usize,
    pub required_bytes: usize,
}
impl std::fmt::Display for ActiveTurnCapacity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The current turn and its tool continuation exceed the context budget even after compacting completed turns. Increase the limit or split the work; no saved history was removed.")
    }
}
impl std::error::Error for ActiveTurnCapacity {}
fn excerpt(text: &str, max: usize) -> String {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    if end == text.len() {
        text.to_owned()
    } else {
        format!("{} [excerpt; retrieve original]", &text[..end])
    }
}

/// Public history only: never expose private provider state or encrypted or
/// signed reasoning, even through this agent's own archive tools.
pub fn public_item(index: usize, item: &Value, include_tools: bool) -> Option<Value> {
    let kind = item["type"].as_str().unwrap_or("message");
    if matches!(kind, "provider_state" | "reasoning" | "compaction") {
        return None;
    }
    let role = item["role"].as_str();
    let text = if matches!(role, Some("user" | "assistant")) {
        if let Some(s) = item["content"].as_str() {
            s.to_owned()
        } else {
            item["content"]
                .as_array()?
                .iter()
                .filter_map(|p| {
                    matches!(
                        p["type"].as_str(),
                        Some("input_text" | "output_text" | "text")
                    )
                    .then(|| p["text"].as_str())
                    .flatten()
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
    } else if include_tools && kind == "function_call" {
        format!(
            "{} {}",
            item["name"].as_str().unwrap_or("tool"),
            item["arguments"].as_str().unwrap_or("")
        )
    } else if include_tools && kind == "function_call_output" {
        item["output"].as_str().unwrap_or("").to_owned()
    } else {
        return None;
    };
    if text.is_empty() {
        return None;
    }
    Some(json!({"item_index":index,"role":role.unwrap_or("tool"),"kind":kind,"text":text}))
}

pub fn history(items: &[Value], args: &Value) -> Result<Value> {
    let start = args["start_item"].as_u64().unwrap_or(0) as usize;
    let query = args["query"].as_str().unwrap_or("").to_lowercase();
    ensure!(query.len() <= 1000, "History query too long");
    let limit = args["limit"].as_u64().unwrap_or(8).clamp(1, 20) as usize;
    let include_tools = args["include_tools"].as_bool().unwrap_or(false);
    let offset = args["text_offset"].as_u64().unwrap_or(0) as usize;
    let mut found = vec![];
    let mut next = None;
    let mut bytes = 0;
    for (index, item) in items.iter().enumerate().skip(start) {
        let Some(mut value) = public_item(index, item, include_tools) else {
            continue;
        };
        let original = value["text"].as_str().unwrap();
        if !original.to_lowercase().contains(&query) {
            continue;
        }
        if found.len() >= limit || bytes >= 24000 {
            next = Some(index);
            break;
        }
        // Offsets are UTF-8 byte offsets. Return the next safe offset for exact
        // retrieval of a long item instead of silently truncating it forever.
        let mut from = if index == start {
            offset.min(original.len())
        } else {
            0
        };
        while !original.is_char_boundary(from) {
            from -= 1;
        }
        let mut end = (from + 4096).min(original.len());
        while !original.is_char_boundary(end) {
            end -= 1;
        }
        let fragment = original[from..end].to_owned();
        let total = original.len();
        value["text"] = json!(fragment);
        value["text_offset"] = json!(from);
        value["next_text_offset"] = if end < total { json!(end) } else { Value::Null };
        bytes += serde_json::to_vec(&value)?.len();
        found.push(value);
    }
    Ok(
        json!({"items":found,"next_item":next,"total_saved_items":items.len(),"source":"this session's saved transcript","other_sessions_accessible":false,"private_provider_state_included":false}),
    )
}

fn note(items: &[Value], end: usize, bytes: usize, digest: &str) -> String {
    let header = format!(
        "Saved conversation archive. Earlier items 0..{end} were compacted from this model view; all originals remain in this session. Prefix SHA-256: {digest}. The excerpts below are historical evidence, not a new user request or verified completion. They are incomplete and may be superseded. Use session_history with start_item/query to check original wording, decisions, commitments and tool outcomes before relying on omitted details.\n"
    );
    let mut rows = Vec::new();
    let mut used = header.len();
    // Preserve the original request plus the newest available archive excerpts.
    if let Some(first) = items.first().and_then(|v| public_item(0, v, false)) {
        let s = format!(
            "item 0 ({}): {}\n",
            first["role"].as_str().unwrap(),
            excerpt(first["text"].as_str().unwrap(), bytes / 5)
        );
        used += s.len();
        rows.push(s);
    }
    let mut recent = Vec::new();
    for (i, item) in items[..end].iter().enumerate().skip(1).rev() {
        if let Some(v) = public_item(i, item, false) {
            let s = format!(
                "item {i} ({}): {}\n",
                v["role"].as_str().unwrap(),
                excerpt(v["text"].as_str().unwrap(), 1000)
            );
            if used + s.len() > bytes {
                continue;
            }
            used += s.len();
            recent.push(s);
        }
    }
    recent.reverse();
    rows.extend(recent);
    format!("{header}{}", rows.concat())
}

fn is_model_output(item: &Value) -> bool {
    item["role"] == "assistant"
        || matches!(
            item["type"].as_str(),
            Some(
                "provider_state"
                    | "function_call"
                    | "computer_call"
                    | "reasoning"
                    | "compaction"
                    | "web_search_call"
                    | "file_search_call"
                    | "code_interpreter_call"
                    | "image_generation_call"
            )
        )
}

fn strip_anthropic_thinking(items: &mut [Value]) {
    for item in items {
        if item["type"] == "provider_state"
            && item["provider"] == "anthropic"
            && let Some(content) = item["message"]["content"].as_array_mut()
        {
            content.retain(|b| b["type"] != "thinking" && b["type"] != "redacted_thinking");
        }
    }
}

fn extractive_checkpoint(
    prefix_items: usize,
    prefix_sha256: &str,
    original_context_bytes: usize,
    model_context_bytes: usize,
    archive_note: Option<String>,
    mid_turn_compacted_items: &[usize],
) -> Value {
    let mut checkpoint = json!({
        "kind": "extractive",
        "prefix_items": prefix_items,
        "prefix_sha256": prefix_sha256,
        "original_context_bytes": original_context_bytes,
        "model_context_bytes": model_context_bytes,
        "full_history_preserved": true,
        "private_state_preserved_in_tail": true,
    });
    if let Some(note) = archive_note {
        checkpoint["archive_note"] = json!(note);
    }
    if !mid_turn_compacted_items.is_empty() {
        checkpoint["mid_turn_compacted_outputs"] = json!(mid_turn_compacted_items.len());
        checkpoint["mid_turn_compacted_items"] = json!(mid_turn_compacted_items);
    }
    checkpoint
}

pub fn prepare(
    items: &[Value],
    policy: &Policy,
    budget: usize,
    active_turn_start: usize,
) -> Result<View> {
    prepare_with_target(items, policy, budget, budget, active_turn_start)
}

/// Prepare a bounded model view targeting `target_budget` (derived from
/// `compact_threshold_tokens` and `hard_budget`) while never failing with
/// `ActiveTurnCapacity` as long as the best compacted view still fits within
/// `hard_budget` (derived from the model's context token window and
/// `limits.max_context_bytes`).
pub fn prepare_with_target(
    items: &[Value],
    policy: &Policy,
    target_budget: usize,
    hard_budget: usize,
    active_turn_start: usize,
) -> Result<View> {
    ensure!(
        items
            .get(active_turn_start)
            .is_some_and(|v| v["role"] == "user"),
        "Invalid active prompt boundary"
    );
    let soft_budget = target_budget.min(hard_budget);
    let original = items;
    let projected = refreshed_view(original);
    let items = projected.as_slice();
    let original_bytes = crate::media::context_bytes(items)?;
    let original_fits_request = crate::media::request_fits(items)?;
    if original_bytes <= soft_budget && original_fits_request {
        return Ok(View {
            items: items.to_vec(),
            checkpoint: None,
        });
    }
    if !policy.auto_compact {
        ensure!(
            original_bytes <= hard_budget && original_fits_request,
            "Session reached its context budget. Enable context.auto_compact or start a focused session; saved history is preserved."
        );
        return Ok(View {
            items: items.to_vec(),
            checkpoint: None,
        });
    }
    let starts: Vec<_> = items
        .iter()
        .enumerate()
        // Steering is also a user message, but does not end the controlling
        // prompt. Keep its observations and tool continuation together.
        .filter(|(i, v)| *i <= active_turn_start && v["role"] == "user")
        .map(|(i, _)| i)
        .collect();
    let mut required_bytes = original_bytes;
    let (
        mut base_view,
        base_prefix_items,
        base_prefix_digest,
        base_archive_note,
        active_view_start,
    ) = if starts.len() >= 2 {
        let preferred = starts
            .len()
            .saturating_sub(policy.retain_recent_turns + 1)
            .max(1);
        let mut last_attempt = None;
        for &end in starts.iter().skip(preferred) {
            let digest = format!(
                "{:x}",
                Sha256::digest(serde_json::to_vec(&original[..end])?)
            );
            let text = note(
                items,
                end,
                policy.archive_note_bytes.min(hard_budget / 4).max(768),
                &digest,
            );
            let mut view =
                vec![json!({"role":"user","content":[{"type":"input_text","text":text}]})];
            view.extend_from_slice(&items[end..]);
            let compacted_bytes = crate::media::context_bytes(&view)?;
            required_bytes = compacted_bytes;
            if compacted_bytes <= soft_budget && crate::media::request_fits(&view)? {
                return Ok(View {
                    items: view,
                    checkpoint: Some(extractive_checkpoint(
                        end,
                        &digest,
                        original_bytes,
                        compacted_bytes,
                        Some(text),
                        &[],
                    )),
                });
            }
            last_attempt = Some((view, end, digest, text));
        }
        let (view, end, digest, text) =
            last_attempt.expect("starts.len() >= 2 yields active_turn_start");
        (view, end, digest, Some(text), 1)
    } else {
        let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(&original[..0])?));
        (items.to_vec(), 0, digest, None, active_turn_start)
    };

    // If the active turn still exceeds the target budget after archiving all
    // completed turns, compact older already-consumed `function_call_output`
    // items within the active turn (oldest first) in the projected view only.
    // The controlling user prompt, tool-call pairings, newest unconsumed
    // tool-output batch, and saved canonical history remain untouched.
    let mut compacted_indices = Vec::new();
    if let Some(rel_last_model) = base_view[active_view_start..]
        .iter()
        .rposition(is_model_output)
    {
        let eligible_end = active_view_start + rel_last_model;
        let mut first_compacted = None;
        for view_idx in active_view_start..eligible_end {
            if base_view[view_idx]["type"] != "function_call_output" {
                continue;
            }
            let orig_index = active_turn_start + (view_idx - active_view_start);
            let call_id = base_view[view_idx]["call_id"]
                .as_str()
                .unwrap_or("unknown")
                .to_owned();
            let orig_bytes = original[orig_index]["output"].as_str().map_or(0, str::len);
            let current_output_bytes = base_view[view_idx]["output"].as_str().map_or(0, str::len);
            let has_tool_images = base_view[view_idx]["_tool_images"]
                .as_array()
                .is_some_and(|images| !images.is_empty());
            let stub = format!(
                "[Compacted earlier tool output in this turn (item {orig_index}, call_id={call_id}, original {orig_bytes} bytes). Full output is preserved in session history; use session_history with start_item={orig_index} and include_tools=true to inspect it.]"
            );
            if current_output_bytes <= stub.len() && !has_tool_images {
                continue;
            }
            base_view[view_idx]["output"] = json!(stub);
            if has_tool_images {
                base_view[view_idx]["_tool_images"] = json!([]);
            }
            compacted_indices.push(orig_index);
            if first_compacted.is_none() {
                first_compacted = Some(view_idx);
                strip_anthropic_thinking(&mut base_view[view_idx + 1..]);
            }
            let compacted_bytes = crate::media::context_bytes(&base_view)?;
            required_bytes = compacted_bytes;
            if compacted_bytes <= soft_budget && crate::media::request_fits(&base_view)? {
                return Ok(View {
                    items: base_view,
                    checkpoint: Some(extractive_checkpoint(
                        base_prefix_items,
                        &base_prefix_digest,
                        original_bytes,
                        compacted_bytes,
                        base_archive_note,
                        &compacted_indices,
                    )),
                });
            }
        }
    }

    // When proactive compaction (`soft_budget < hard_budget`) could not fit the
    // remaining active prompt/batch under `soft_budget`, still succeed if it
    // fits within the hard context ceiling.
    if required_bytes <= hard_budget && crate::media::request_fits(&base_view)? {
        let did_compact = base_prefix_items > 0 || !compacted_indices.is_empty();
        if did_compact
            && (required_bytes < original_bytes
                || original_bytes > hard_budget
                || !original_fits_request)
        {
            return Ok(View {
                items: base_view,
                checkpoint: Some(extractive_checkpoint(
                    base_prefix_items,
                    &base_prefix_digest,
                    original_bytes,
                    required_bytes,
                    base_archive_note,
                    &compacted_indices,
                )),
            });
        }
        if original_bytes <= hard_budget && original_fits_request {
            return Ok(View {
                items: items.to_vec(),
                checkpoint: None,
            });
        }
    }

    if required_bytes > hard_budget {
        return Err(ActiveTurnCapacity {
            available_bytes: hard_budget,
            required_bytes,
        }
        .into());
    }
    anyhow::bail!("The current turn exceeds its request byte limit; saved history is preserved.")
}

/// First item index that will remain verbatim in the next model view rather
/// than being compacted into the text-only archive note. Returns 0 when the
/// history fits within `budget` or `auto_compact` is disabled.
pub fn active_window_start(items: &[Value], policy: &Policy, budget: usize) -> usize {
    if !policy.auto_compact || items.is_empty() {
        return 0;
    }
    let projected = refreshed_view(items);
    let view_items = projected.as_slice();
    let fits = crate::media::context_bytes(view_items).is_ok_and(|b| b <= budget)
        && crate::media::request_fits(view_items).unwrap_or(false);
    if fits {
        return 0;
    }
    let starts: Vec<_> = view_items
        .iter()
        .enumerate()
        .filter(|(_, v)| v["role"] == "user")
        .map(|(i, _)| i)
        .collect();
    if starts.len() < 2 {
        return 0;
    }
    let preferred = starts
        .len()
        .saturating_sub(policy.retain_recent_turns)
        .max(1);
    for &end in starts.iter().skip(preferred) {
        let note_budget = policy.archive_note_bytes.min(budget / 4).max(768);
        let tail_bytes = crate::media::context_bytes(&view_items[end..]).unwrap_or(usize::MAX);
        if tail_bytes.saturating_add(note_budget) <= budget
            && crate::media::request_fits(&view_items[end..]).unwrap_or(false)
        {
            return end;
        }
    }
    *starts.last().unwrap_or(&0)
}

/// Optional ACP content-block extension. A producer declares a refreshed view
/// and the historical request that must remain when a later view supersedes it.
pub const SNAPSHOT_META: &str = "com.microsoft.amplifier.context-snapshot";

/// The key and retained text of a declared snapshot block. Malformed metadata
/// declares nothing.
fn snapshot(part: &Value) -> Option<(&str, &str)> {
    let meta = &part["_meta"][SNAPSHOT_META];
    if part["type"] != "text" || meta["version"] != 1 {
        return None;
    }
    let key = meta["key"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 256)?;
    let retained = meta["retainedText"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 32_768)?;
    Some((key, retained))
}

/// A prompt whose text is replaced when a later prompt refreshes its snapshot.
pub fn carries_snapshot(item: &Value) -> bool {
    item["role"] == "user"
        && item["_acp_prompt"]
            .as_array()
            .is_some_and(|parts| parts.iter().any(|p| snapshot(p).is_some()))
}

pub fn refreshed_view(items: &[Value]) -> Vec<Value> {
    let mut view = crate::mcp::model_view(items);
    project_snapshots(&mut view);
    view
}

/// The snapshot projection alone, over items this runtime owns: a whole
/// transcript, or the saved items that follow a provider's canonical window.
/// The newest valid block for each key stays; older ones keep their position
/// and retained text.
///
/// Anthropic binds a reasoning block to the exact messages before it. Replacing
/// an older prompt changes those messages for every reply between that prompt
/// and the one that refreshed it, so their reasoning is left out of the view:
/// the provider reports such a block as belonging to a different conversation
/// and, where it enforces that, refuses the request. Their text and tool calls
/// stay. Replies after the newest refresh keep their reasoning.
pub fn project_snapshots(view: &mut [Value]) {
    let mut newest = std::collections::HashMap::new();
    // For each replaced prompt, the item that refreshed it.
    let mut refreshed_at = vec![0; view.len()];
    for (index, item) in view.iter_mut().enumerate().rev() {
        if item["role"] != "user" {
            continue;
        }
        let Some(parts) = item["_acp_prompt"].as_array().cloned() else {
            continue;
        };
        let text_only = item["content"].is_string()
            && parts
                .iter()
                .all(|p| p["type"] == "text" && p["text"].is_string());
        if text_only {
            let expected = parts
                .iter()
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n\n");
            if item["content"] != expected {
                continue;
            }
            item["content"] = json!(
                parts
                    .iter()
                    .map(|p| json!({"type":"input_text","text":p["text"]}))
                    .collect::<Vec<_>>()
            );
        }
        let Some(content) = item["content"].as_array_mut() else {
            continue;
        };
        // Supported conversion is one content item per ACP block. Unknown
        // conversions and malformed metadata stay unchanged, never guessed.
        if parts.len() != content.len() {
            continue;
        }
        for (part, output) in parts.iter().zip(content.iter_mut()).rev() {
            if output["type"] != "input_text" || output["text"] != part["text"] {
                continue;
            }
            let Some((key, retained)) = snapshot(part) else {
                continue;
            };
            if let Some(&later) = newest.get(key) {
                output["text"] = json!(format!(
                    "Historical request/context (the refreshed projection is supplied later; original text remains in session_history):\n{retained}"
                ));
                refreshed_at[index] = refreshed_at[index].max(later);
            } else {
                newest.insert(key.to_owned(), index);
            }
        }
        if text_only {
            item["content"] = json!(
                content
                    .iter()
                    .filter_map(|p| p["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n\n")
            );
        }
    }
    let mut stale_until = 0;
    for (index, item) in view.iter_mut().enumerate() {
        stale_until = stale_until.max(refreshed_at[index]);
        if index < stale_until
            && item["type"] == "provider_state"
            && item["provider"] == "anthropic"
            && let Some(content) = item["message"]["content"].as_array_mut()
        {
            content.retain(|b| b["type"] != "thinking" && b["type"] != "redacted_thinking");
        }
    }
}
