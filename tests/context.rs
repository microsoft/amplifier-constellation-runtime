use agent_runtime::{
    config::{
        Config, DEFAULT_CONTEXT_BYTES, DEFAULT_CONTEXT_WINDOW_TOKENS,
        GEMINI_LARGE_CONTEXT_WINDOW_TOKENS, LARGE_CONTEXT_BYTES, LARGE_CONTEXT_WINDOW_TOKENS, Mode,
        ProviderKind, context_window_tokens_for, default_context_bytes_for,
    },
    context::{
        ActiveTurnCapacity, ContextBudget, DEFAULT_BYTES_PER_TOKEN, MAX_BYTES_PER_TOKEN,
        MIN_BYTES_PER_TOKEN, Policy, TokenCalibrator, history, prepare, prepare_with_target,
    },
    management,
    store::Store,
};
use serde_json::json;

#[test]
fn large_archives_compact_without_discarding_original_messages() {
    let items = vec![
        json!({"role":"user","content":"archived detail ".repeat(3_500_000)}),
        json!({"role":"assistant","content":"Previous work saved."}),
        json!({"role":"user","content":"Inspect the remaining work."}),
    ];
    assert!(!agent_runtime::media::request_fits(&items).unwrap());
    let original_len = items[0]["content"].as_str().unwrap().len();
    let view = prepare(&items, &Policy::default(), 16000, 2).unwrap();
    assert!(agent_runtime::media::request_fits(&view.items).unwrap());
    assert_eq!(view.items.last(), items.last());
    assert_eq!(items[0]["content"].as_str().unwrap().len(), original_len);
    assert_eq!(view.checkpoint.unwrap()["full_history_preserved"], true);
    assert!(
        prepare(
            &items,
            &Policy {
                auto_compact: false,
                ..Policy::default()
            },
            16000,
            2
        )
        .is_err()
    );
}

#[test]
fn small_media_estimate_does_not_bypass_serialized_request_limit() {
    let image = json!({"type":"input_image","image_url":format!("data:image/png;base64,{}", "A".repeat(49 * 1024 * 1024))});
    let current = json!({"role":"user","content":[image]});
    assert!(agent_runtime::media::context_bytes(std::slice::from_ref(&current)).unwrap() < 16000);
    assert!(prepare(std::slice::from_ref(&current), &Policy::default(), 16000, 0).is_err());
    let items = vec![current, json!({"role":"user","content":"New task"})];
    let view = prepare(&items, &Policy::default(), 16000, 1).unwrap();
    assert!(agent_runtime::media::request_fits(&view.items).unwrap());
}

#[test]
fn compaction_preserves_native_tool_pairs_and_complete_original_history() {
    let mut items = vec![];
    for i in 0..8 {
        items.push(
            json!({"role":"user","content":format!("request {i}: {}", "detail ".repeat(800))}),
        );
        items.push(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":format!("reported result {i}")}]}));
    }
    items.push(json!({"role":"user","content":"Current task"}));
    let native = json!({"type":"provider_state","provider":"anthropic","message":{"content":[{"type":"thinking","thinking":"private reasoning","signature":"signed"},{"type":"tool_use","id":"c1","name":"clock","input":{}}]}});
    items.push(native.clone());
    items.push(json!({"type":"function_call","call_id":"c1","name":"clock","arguments":"{}","_provider_shadow":true}));
    items.push(json!({"type":"function_call_output","call_id":"c1","output":"actual observation"}));
    let original = items.clone();
    let view = prepare(&items, &Policy::default(), 7000, 16).unwrap();
    assert_eq!(items, original);
    assert!(view.items.contains(&native));
    assert!(
        view.items
            .iter()
            .any(|v| v["type"] == "function_call" && v["call_id"] == "c1")
    );
    assert!(
        view.items
            .iter()
            .any(|v| v["type"] == "function_call_output" && v["call_id"] == "c1")
    );
    assert!(view.checkpoint.as_ref().unwrap()["full_history_preserved"] == true);
    assert!(!view.items[0].to_string().contains("private reasoning"));
    let archive = history(&items, &json!({"query":"request 0"})).unwrap();
    assert_eq!(archive["items"][0]["item_index"], 0);
    assert!(
        !history(&items, &json!({"include_tools":true}))
            .unwrap()
            .to_string()
            .contains("private reasoning")
    );
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path().to_owned()).unwrap();
    let mut session = store.create(temp.path().join("work"), Mode::Ask).unwrap();
    session.items = items;
    store.save(&session).unwrap();
    assert!(
        store
            .checkpoint(&session.id, "provider1", view.checkpoint.as_ref().unwrap())
            .unwrap()
    );
    assert!(
        !store
            .checkpoint(&session.id, "provider1", view.checkpoint.as_ref().unwrap())
            .unwrap()
    );
    assert_eq!(store.load(&session.id).unwrap().items, original);
}

#[test]
fn active_turn_is_never_pruned_and_archives_are_retrievable_in_utf8_chunks() {
    let large = "🦊".repeat(5000);
    let items = vec![
        json!({"role":"user","content":"old task"}),
        json!({"role":"user","content":large}),
    ];
    assert!(prepare(&items, &Policy::default(), 4096, 1).is_err());
    let first = history(&items, &json!({"start_item":1,"limit":1})).unwrap();
    let next = first["items"][0]["next_text_offset"].as_u64().unwrap();
    let second = history(
        &items,
        &json!({"start_item":1,"text_offset":next,"limit":1}),
    )
    .unwrap();
    assert_eq!(second["items"][0]["text_offset"], next);
    assert_eq!(first["items"][0]["text"].as_str().unwrap().len(), 4096);
}

#[test]
fn active_awareness_does_not_make_fresh_tool_evidence_archivable() {
    let mut items = vec![
        json!({"role":"user","content":"Old completed context ".repeat(2000)}),
        json!({"role":"assistant","content":"Old work finished."}),
        json!({"role":"user","content":"Inspect the requested cells and report actual properties."}),
        json!({"type":"function_call","call_id":"inspect-current","name":"inspect","arguments":"{\"x\":-511,\"y\":65,\"z\":-566}"}),
        json!({"type":"function_call_output","call_id":"inspect-current","output":"{\"position\":{\"x\":-511,\"y\":65,\"z\":-566},\"name\":\"cobblestone\",\"properties\":{}}"}),
    ];
    for i in 0..3 {
        items.push(json!({"role":"user","content":format!("Awareness update {i}; same active prompt, no new assignment.")}));
    }
    let original = items.clone();
    let policy = Policy {
        retain_recent_turns: 1,
        ..Policy::default()
    };
    let view = prepare(&items, &policy, 6000, 2).unwrap();
    assert_eq!(
        items, original,
        "Compaction never changes canonical history"
    );
    for item in &original[2..] {
        assert!(
            view.items.contains(item),
            "Active prompt and observations must stay in the model view: {item}"
        );
    }
    assert!(view.checkpoint.unwrap()["prefix_items"].as_u64().unwrap() <= 2);

    // Once that turn ends, the next controlling prompt may archive it normally.
    items.push(json!({"role":"assistant","content":"Inspection finished."}));
    items.push(json!({"role":"user","content":"An independent next request."}));
    let next = prepare(&items, &policy, 6000, items.len() - 1).unwrap();
    assert!(next.checkpoint.unwrap()["prefix_items"].as_u64().unwrap() > 2);
    assert_eq!(next.items.last(), items.last());
}

#[test]
fn awareness_cannot_hide_an_oversized_active_tool_result() {
    let items = vec![
        json!({"role":"user","content":"Old completed request"}),
        json!({"role":"assistant","content":"Done."}),
        json!({"role":"user","content":"Current inspection"}),
        json!({"type":"function_call","call_id":"current","name":"inspect","arguments":"{}"}),
        json!({"type":"function_call_output","call_id":"current","output":"Current observation ".repeat(1000)}),
        json!({"role":"user","content":"An update during the same turn"}),
    ];
    let original = items.clone();
    let error = prepare(&items, &Policy::default(), 4096, 2)
        .err()
        .expect("The active observation cannot be discarded");
    let limit = error.downcast_ref::<ActiveTurnCapacity>().unwrap();
    assert_eq!(limit.available_bytes, 4096);
    assert!(limit.required_bytes > limit.available_bytes);
    assert_eq!(items, original);
}

#[test]
fn first_turn_continuation_capacity_is_typed_without_rewriting_history() {
    let mut items = vec![
        json!({"role":"user","content":"Inspect the requested work."}),
        json!({"type":"function_call","call_id":"one","name":"inspect","arguments":"{}"}),
        json!({"type":"function_call_output","call_id":"one","output":"Observed detail ".repeat(1000)}),
    ];
    let original = items.clone();
    let error = prepare(&items, &Policy::default(), 4096, 0).err().unwrap();
    assert!(error.is::<ActiveTurnCapacity>());
    assert_eq!(items, original);

    // A distinct, authorized next controlling prompt can archive the completed
    // turn; it does not remove history or repeat the old tool.
    items.push(json!({"role":"user","content":"Report the inspected result."}));
    let view = prepare(&items, &Policy::default(), 4096, 3).unwrap();
    assert_eq!(&items[..3], original);
    assert_eq!(view.items.last(), items.last());
    assert_eq!(view.checkpoint.unwrap()["prefix_items"], 3);
}

#[test]
fn disabled_compaction_and_invalid_boundary_are_not_active_capacity() {
    let items = vec![json!({"role":"user","content":"detail ".repeat(1000)})];
    let disabled = Policy {
        auto_compact: false,
        ..Policy::default()
    };
    assert!(
        !prepare(&items, &disabled, 4096, 0)
            .err()
            .unwrap()
            .is::<ActiveTurnCapacity>()
    );
    assert!(
        !prepare(&items, &Policy::default(), 4096, 1)
            .err()
            .unwrap()
            .is::<ActiveTurnCapacity>()
    );
}

#[test]
fn configuration_rejects_stale_writes_and_preserves_provider_binding() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("state");
    let work = temp.path().join("work");
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir(&work).unwrap();
    let config = Config::initial(work.clone(), "One".into(), "fixture".into());
    std::fs::write(
        home.join("runtime.json"),
        serde_json::to_vec(&config).unwrap(),
    )
    .unwrap();
    let store = Store::open(home.clone()).unwrap();
    let mut session = store.create(work, Mode::Ask).unwrap();
    session.items = vec![json!({"role":"user","content":"preserved"})];
    store.save(&session).unwrap();
    let old = management::inspect(&home).unwrap();
    let revision = old["revision"].as_str().unwrap();
    let mut replacement = config.clone();
    replacement.provider =
        agent_runtime::config::Provider::preset(ProviderKind::Mock, "mock".into());
    let result = management::configure(&home, &replacement, revision).unwrap();
    assert_eq!(result["provider_changed"], true);
    assert!(management::configure(&home, &replacement, revision).is_err());
    assert!(
        store
            .bind_provider(&session.id, &replacement.provider.fingerprint(), false)
            .is_err()
    );
    assert_eq!(store.load(&session.id).unwrap().items, session.items);
    assert!(management::schema()["$defs"]["Native"].is_object());
}

#[test]
fn mid_turn_compaction_compacts_older_consumed_tool_outputs_without_mutating_history() {
    let step1_output = format!("STEP1_DATA_{}", "alpha ".repeat(1000));
    let step2_output = format!("STEP2_DATA_{}", "beta ".repeat(1000));
    let step3_output = format!("STEP3_DATA_{}", "gamma ".repeat(1000));
    let step4a_output = format!("STEP4A_FRESH_{}", "delta ".repeat(600));
    let step4b_output = format!("STEP4B_FRESH_{}", "epsilon ".repeat(600));
    let items = vec![
        json!({"role":"user","content":"Process every batch carefully."}),
        json!({"type":"function_call","call_id":"c1","name":"fetch","arguments":"{\"page\":1}"}),
        json!({"type":"function_call_output","call_id":"c1","output":step1_output}),
        json!({"type":"function_call","call_id":"c2","name":"fetch","arguments":"{\"page\":2}"}),
        json!({"type":"function_call_output","call_id":"c2","output":step2_output}),
        json!({"type":"function_call","call_id":"c3","name":"fetch","arguments":"{\"page\":3}"}),
        json!({"type":"function_call_output","call_id":"c3","output":step3_output}),
        json!({"type":"function_call","call_id":"c4a","name":"fetch","arguments":"{\"page\":4}"}),
        json!({"type":"function_call","call_id":"c4b","name":"fetch","arguments":"{\"page\":5}"}),
        json!({"type":"function_call_output","call_id":"c4a","output":step4a_output}),
        json!({"type":"function_call_output","call_id":"c4b","output":step4b_output}),
    ];
    let original = items.clone();

    // Budget fits controlling prompt + step3 + newest parallel batch (c4a, c4b),
    // so only the oldest two already-consumed outputs (items 2 and 4) compact.
    let view = prepare(&items, &Policy::default(), 17_000, 0).unwrap();
    assert_eq!(items, original, "saved history must remain untouched");
    assert!(agent_runtime::media::context_bytes(&view.items).unwrap() <= 17_000);
    assert_eq!(view.items[0], original[0]);
    for call_id in ["c1", "c2", "c3", "c4a", "c4b"] {
        assert!(
            view.items
                .iter()
                .any(|v| v["type"] == "function_call" && v["call_id"] == call_id),
            "missing call {call_id}"
        );
    }
    let out1 = view.items[2]["output"].as_str().unwrap();
    let out2 = view.items[4]["output"].as_str().unwrap();
    assert!(out1.contains("item 2, call_id=c1"));
    assert!(out1.contains("start_item=2"));
    assert!(out1.contains("include_tools=true"));
    assert!(out2.contains("item 4, call_id=c2"));
    assert_eq!(view.items[6], original[6], "step 3 fits and stays verbatim");
    assert_eq!(
        view.items[9], original[9],
        "newest batch c4a stays verbatim"
    );
    assert_eq!(
        view.items[10], original[10],
        "newest batch c4b stays verbatim"
    );
    let cp1 = view.checkpoint.as_ref().unwrap();
    assert_eq!(cp1["kind"], "extractive");
    assert_eq!(cp1["prefix_items"], 0);
    assert_eq!(cp1["mid_turn_compacted_outputs"], 2);
    assert_eq!(cp1["mid_turn_compacted_items"], json!([2, 4]));
    assert_eq!(cp1["full_history_preserved"], true);

    // Exact original output is retrievable from session_history using start_item=2.
    let recovered = history(
        &items,
        &json!({"start_item": 2, "limit": 1, "include_tools": true}),
    )
    .unwrap();
    assert_eq!(recovered["items"][0]["item_index"], 2);
    assert!(
        recovered["items"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("STEP1_DATA_")
    );

    // Tighter budget compacts step 3 too, while still preserving newest batch (c4a, c4b).
    let view2 = prepare(&items, &Policy::default(), 12_000, 0).unwrap();
    let cp2 = view2.checkpoint.as_ref().unwrap();
    assert_eq!(cp2["mid_turn_compacted_outputs"], 3);
    assert_eq!(cp2["mid_turn_compacted_items"], json!([2, 4, 6]));
    assert_eq!(view2.items[9], original[9]);
    assert_eq!(view2.items[10], original[10]);

    // Store::checkpoint deduplicates identical mid-turn views and records expanded ones.
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path().to_owned()).unwrap();
    let mut session = store.create(temp.path().join("work"), Mode::Ask).unwrap();
    session.items = items.clone();
    store.save(&session).unwrap();
    assert!(store.checkpoint(&session.id, "p1", cp1).unwrap());
    assert!(!store.checkpoint(&session.id, "p1", cp1).unwrap());
    assert!(store.checkpoint(&session.id, "p1", cp2).unwrap());

    // Budget smaller than the newest unconsumed batch still yields ActiveTurnCapacity.
    let err = prepare(&items, &Policy::default(), 4_096, 0).err().unwrap();
    assert!(err.is::<ActiveTurnCapacity>());

    // Combined completed-turn + mid-turn compaction keeps orig_index aligned to `items`.
    let mut multi_turn = vec![
        json!({"role":"user","content":"Earlier completed turn ".repeat(300)}),
        json!({"role":"assistant","content":"Completed."}),
    ];
    let active_start = multi_turn.len();
    multi_turn.extend(items);
    let combined = prepare(&multi_turn, &Policy::default(), 13_500, active_start).unwrap();
    let cp_combined = combined.checkpoint.as_ref().unwrap();
    assert_eq!(cp_combined["prefix_items"], active_start);
    assert_eq!(
        cp_combined["mid_turn_compacted_items"],
        json!([active_start + 2, active_start + 4, active_start + 6])
    );
    let pointer_text = combined.items[1 + 2]["output"].as_str().unwrap();
    assert!(pointer_text.contains(&format!("start_item={}", active_start + 2)));
    let recovered_multi = history(
        &multi_turn,
        &json!({"start_item": active_start + 2, "limit": 1, "include_tools": true}),
    )
    .unwrap();
    assert!(
        recovered_multi["items"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("STEP1_DATA_")
    );
}

#[test]
fn mid_turn_compaction_strips_subsequent_anthropic_thinking_only_in_view() {
    let items = vec![
        json!({"role":"user","content":"Audit the directory."}),
        json!({
            "type":"provider_state",
            "provider":"anthropic",
            "message":{"role":"assistant","content":[
                {"type":"thinking","thinking":"step 1 reasoning","signature":"sig1"},
                {"type":"tool_use","id":"t1","name":"read","input":{}}
            ]}
        }),
        json!({"type":"function_call","call_id":"t1","name":"read","arguments":"{}","_provider_shadow":true}),
        json!({"type":"function_call_output","call_id":"t1","output":"LARGE_STEP1 ".repeat(1000)}),
        json!({
            "type":"provider_state",
            "provider":"anthropic",
            "message":{"role":"assistant","content":[
                {"type":"thinking","thinking":"step 2 reasoning","signature":"sig2"},
                {"type":"redacted_thinking","data":"opaque"},
                {"type":"tool_use","id":"t2","name":"read","input":{}}
            ]}
        }),
        json!({"type":"function_call","call_id":"t2","name":"read","arguments":"{}","_provider_shadow":true}),
        json!({"type":"function_call_output","call_id":"t2","output":"fresh step 2 output"}),
    ];
    let original = items.clone();
    let view = prepare(&items, &Policy::default(), 4_096, 0).unwrap();
    assert_eq!(items, original, "saved Anthropic state must not be mutated");
    assert!(
        view.items[3]["output"]
            .as_str()
            .unwrap()
            .contains("item 3, call_id=t1")
    );
    // Provider state AFTER the compacted output has thinking stripped, tool_use kept.
    let step2_blocks = view.items[4]["message"]["content"].as_array().unwrap();
    assert_eq!(step2_blocks.len(), 1);
    assert_eq!(step2_blocks[0]["type"], "tool_use");
    assert_eq!(step2_blocks[0]["id"], "t2");
    // Newest tool output stays intact.
    assert_eq!(view.items[6], original[6]);
}

#[test]
fn large_context_models_get_higher_default_max_context_bytes() {
    for (kind, model) in [
        (ProviderKind::Gemini, "gemini-4-hydrogen"),
        (ProviderKind::Gemini, "gemini-4-argon"),
        (ProviderKind::Gemini, "gemini-4-neon"),
        (ProviderKind::Gemini, "models/gemini-3.8-flash"),
        (ProviderKind::Gemini, "gemini-3.5-flash-lite"),
        (ProviderKind::Gemini, "gemini-2.5-pro"),
        (ProviderKind::Openai, "gpt-6.2-sol"),
        (ProviderKind::Openai, "gpt-6.3-astra"),
        (ProviderKind::Openai, "gpt-6.1-sol"),
        (ProviderKind::Openai, "gpt-6-astra"),
        (ProviderKind::Anthropic, "claude-sonnet-5-6"),
        (ProviderKind::Anthropic, "claude-opus-5-6"),
        (ProviderKind::Anthropic, "claude-fable-5-2"),
        (ProviderKind::Anthropic, "claude-sonnet-5-5"),
        (ProviderKind::Anthropic, "claude-opus-5-5"),
        (ProviderKind::Anthropic, "claude-fable-5-1"),
    ] {
        assert_eq!(
            default_context_bytes_for(kind, model),
            LARGE_CONTEXT_BYTES,
            "expected 3.5MB default for {kind:?}/{model}"
        );
    }

    for (kind, model) in [
        (ProviderKind::Mock, "gemini-4-hydrogen"),
        (ProviderKind::Mock, "mock"),
        (ProviderKind::Openai, "fixture"),
        (ProviderKind::Openai, "gpt-4o"),
        (ProviderKind::Openai, "gpt-5.2"),
        (ProviderKind::Anthropic, "claude-3-5-sonnet"),
        (ProviderKind::Anthropic, "claude-opus-4-6"),
        (ProviderKind::Gemini, "gemini-2.0-flash"),
        (ProviderKind::Ollama, "llama3"),
    ] {
        assert_eq!(
            default_context_bytes_for(kind, model),
            DEFAULT_CONTEXT_BYTES,
            "expected 768 KiB default for {kind:?}/{model}"
        );
    }

    let temp = tempfile::tempdir().unwrap();
    let large_cfg = Config::initial(temp.path().into(), "Large".into(), "gpt-6.1-sol".into());
    assert_eq!(large_cfg.limits.max_context_bytes, LARGE_CONTEXT_BYTES);
    let small_cfg = Config::initial(temp.path().into(), "Small".into(), "fixture".into());
    assert_eq!(small_cfg.limits.max_context_bytes, DEFAULT_CONTEXT_BYTES);
}

#[test]
fn token_calibrator_and_context_budget_guard_dense_json_within_model_window() {
    let mut cal = TokenCalibrator::default();
    assert_eq!(cal.bytes_per_token(), DEFAULT_BYTES_PER_TOKEN);
    assert!(!cal.is_calibrated());
    assert_eq!(cal.estimate_tokens(3_000), 1_000);
    assert_eq!(cal.estimate_tokens(3_001), 1_001);
    assert_eq!(cal.tokens_to_bytes(1_000), 3_000);

    // Dense JSON (~2.8 bytes/token) updates live calibration.
    cal.observe(280_000, 100_000);
    assert!(cal.is_calibrated());
    assert!((cal.bytes_per_token() - 2.8).abs() < 1e-9);

    // Extreme outliers clamp cleanly to [MIN_BYTES_PER_TOKEN, MAX_BYTES_PER_TOKEN].
    cal.observe(100, 10_000);
    assert_eq!(cal.bytes_per_token(), MIN_BYTES_PER_TOKEN);
    cal.observe(1_000_000, 100);
    assert_eq!(cal.bytes_per_token(), MAX_BYTES_PER_TOKEN);
    assert_eq!(
        TokenCalibrator::from_observed(f64::NAN).bytes_per_token(),
        DEFAULT_BYTES_PER_TOKEN
    );

    // Model context windows map known families accurately with generic 200K fallback.
    assert_eq!(
        context_window_tokens_for(ProviderKind::Gemini, "gemini-4-hydrogen"),
        GEMINI_LARGE_CONTEXT_WINDOW_TOKENS
    );
    assert_eq!(
        context_window_tokens_for(ProviderKind::Gemini, "models/gemini-3.8-flash"),
        GEMINI_LARGE_CONTEXT_WINDOW_TOKENS
    );
    assert_eq!(
        context_window_tokens_for(ProviderKind::Openai, "gpt-6.1-sol"),
        LARGE_CONTEXT_WINDOW_TOKENS
    );
    assert_eq!(
        context_window_tokens_for(ProviderKind::Anthropic, "claude-opus-5-5"),
        LARGE_CONTEXT_WINDOW_TOKENS
    );
    assert_eq!(
        context_window_tokens_for(ProviderKind::Openai, "gpt-5.2"),
        400_000
    );
    assert_eq!(
        context_window_tokens_for(ProviderKind::Anthropic, "claude-opus-4-6"),
        200_000
    );
    assert_eq!(
        context_window_tokens_for(ProviderKind::Openai, "gpt-4o"),
        128_000
    );
    assert_eq!(
        context_window_tokens_for(ProviderKind::Ollama, "local-model"),
        DEFAULT_CONTEXT_WINDOW_TOKENS
    );
    assert_eq!(
        context_window_tokens_for(ProviderKind::Mock, "gemini-4-hydrogen"),
        DEFAULT_CONTEXT_WINDOW_TOKENS
    );

    // Dense JSON (2.8 bytes/token) on Gemini 4 (1,048,576 window, 32,768 output)
    // tightens the effective hard ceiling below a 4 MB transport ceiling so
    // compaction triggers well before Gemini's 1M-token hard rejection.
    let dense = TokenCalibrator::from_observed(2.8);
    let policy = Policy {
        compact_threshold_tokens: 400_000,
        ..Policy::default()
    };
    let budget = ContextBudget::compute(
        GEMINI_LARGE_CONTEXT_WINDOW_TOKENS,
        32_768,
        4_000_000,
        &policy,
        dense,
        30_000,
    )
    .unwrap();
    assert_eq!(budget.window_tokens, 1_048_576);
    assert_eq!(budget.hard_token_limit, 1_048_576 - 32_768 - 104_857);
    assert_eq!(budget.target_tokens, 400_000);
    assert!(
        budget.hard_total_bytes < 2_600_000,
        "expected dense-JSON token ceiling < 2.6MB despite 4MB transport cap, got {}",
        budget.hard_total_bytes
    );
    assert!(budget.soft_items_bytes < budget.hard_items_bytes);
    assert!(dense.estimate_tokens(budget.hard_total_bytes) <= budget.hard_token_limit);

    // Small explicit max_context_bytes (as used by tight local tests) remains respected.
    let tight = ContextBudget::compute(
        DEFAULT_CONTEXT_WINDOW_TOKENS,
        8_192,
        24_000,
        &Policy::default(),
        TokenCalibrator::default(),
        4_000,
    )
    .unwrap();
    assert_eq!(tight.hard_total_bytes, 24_000);
    assert_eq!(tight.hard_items_bytes, 20_000);
    assert_eq!(tight.soft_items_bytes, 20_000);
}

#[test]
fn prepare_with_target_compacts_proactively_without_failing_within_hard_ceiling() {
    let items = vec![
        json!({"role":"user","content":"Process all items."}),
        json!({"type":"function_call","call_id":"c1","name":"fetch","arguments":"{}"}),
        json!({"type":"function_call_output","call_id":"c1","output":"OLD_RESULT ".repeat(600)}),
        json!({"type":"function_call","call_id":"c2","name":"fetch","arguments":"{}"}),
        json!({"type":"function_call_output","call_id":"c2","output":"FRESH_BATCH ".repeat(800)}),
    ];
    let original = items.clone();

    // Soft target (6 KB) is smaller than the fresh batch (~9.6 KB), while the
    // hard ceiling (16 KB) fits the fresh batch once c1 is compacted.
    let view = prepare_with_target(&items, &Policy::default(), 6_000, 16_000, 0).unwrap();
    assert_eq!(items, original);
    assert!(
        view.items[2]["output"]
            .as_str()
            .unwrap()
            .contains("item 2, call_id=c1")
    );
    assert_eq!(
        view.items[4], original[4],
        "fresh batch remains verbatim even when larger than soft target"
    );
    let cp = view.checkpoint.as_ref().unwrap();
    assert_eq!(cp["mid_turn_compacted_outputs"], 1);
    assert_eq!(cp["mid_turn_compacted_items"], json!([2]));

    // With auto_compact disabled, exceeding soft target while under hard ceiling still succeeds.
    let disabled = Policy {
        auto_compact: false,
        ..Policy::default()
    };
    let uncompacted = prepare_with_target(&items, &disabled, 6_000, 32_000, 0).unwrap();
    assert!(uncompacted.checkpoint.is_none());
    assert_eq!(uncompacted.items, original);

    // Exceeding the hard ceiling with auto_compact disabled still errors.
    assert!(prepare_with_target(&items, &disabled, 6_000, 8_000, 0).is_err());

    // Tiny earlier turns are not bloated into a larger archive note when already under hard ceiling.
    let tiny = vec![
        json!({"role":"user","content":"hi"}),
        json!({"role":"assistant","content":"ok"}),
        json!({"role":"user","content":"next"}),
    ];
    let kept = prepare_with_target(&tiny, &Policy::default(), 0, 16_000, 2).unwrap();
    assert!(kept.checkpoint.is_none());
    assert_eq!(kept.items, tiny);
}
