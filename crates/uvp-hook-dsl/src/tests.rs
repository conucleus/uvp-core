use super::*;
use serde_json::json;

fn evaluate_compiled(
    hook_name: &str,
    hook: &str,
    profile: Profile,
    signals: Vec<SignalFact>,
    now: &str,
) -> EvalCompiledHookOutput {
    let parsed = parse_hook(ParseHookRequest {
        profile,
        gate: Gate::Hook,
        hook_name: hook_name.to_string(),
        hook: hook.to_string(),
    })
    .unwrap();
    eval_compiled_hook(EvalCompiledHookRequest {
        profile,
        gate: Gate::Hook,
        ast: parsed.cloud_ast,
        signals,
        now: now.to_string(),
    })
    .unwrap()
}

#[test]
fn rejects_deeply_nested_expressions_instead_of_overflowing() {
    let deep = format!("buyer::{}a{}", "(".repeat(50_000), ")".repeat(50_000));
    let err = parse_hook(ParseHookRequest {
        profile: Profile::EvmStrict,
        gate: Gate::Hook,
        hook_name: "HOOK".to_string(),
        hook: deep,
    })
    .unwrap_err();
    assert!(err.to_string().contains("maximum depth of 58"));
}

#[test]
fn parse_depth_cap_keeps_parseable_hooks_evaluable_through_json() {
    let legal = format!("buyer::{}main.cmp +1s{}", "(".repeat(58), ")".repeat(58));
    let parsed = parse_hook(ParseHookRequest {
        profile: Profile::EvmStrict,
        gate: Gate::Hook,
        hook_name: "TIMEOUT".to_string(),
        hook: legal,
    })
    .unwrap();
    let request = json!({
        "profile": "evm_strict",
        "ast": parsed.cloud_ast,
        "signals": [{
            "source": "buyer",
            "signalName": "main.cmp",
            "receivedAt": "2026-04-27T00:00:00.000Z"
        }],
        "now": "2026-04-27T00:01:00.000Z"
    });
    let output = eval_compiled_hook_json(&request.to_string());
    assert!(
        output.contains("\"ok\":true"),
        "deepest legal hook must stay evaluable through the JSON entry: {output}"
    );

    let illegal = format!("buyer::{}main.cmp +1s{}", "(".repeat(59), ")".repeat(59));
    let err = parse_hook(ParseHookRequest {
        profile: Profile::EvmStrict,
        gate: Gate::Hook,
        hook_name: "TIMEOUT".to_string(),
        hook: illegal,
    })
    .unwrap_err();
    assert!(err.to_string().contains("maximum depth of 58"));
}

#[test]
fn rejects_deeply_nested_cloud_ast() {
    let mut root = json!({ "type": "signal", "signal": "main.cmp" });
    for _ in 0..300 {
        root = json!({ "type": "neg", "expr": root });
    }
    let ast = json!({
        "schemaVersion": CLOUD_AST_SCHEMA_VERSION,
        "source": "buyer",
        "mode": "normal",
        "root": root
    });
    let err = eval_compiled_hook(EvalCompiledHookRequest {
        profile: Profile::EvmStrict,
        gate: Gate::Hook,
        ast,
        signals: vec![],
        now: "2026-04-27T00:00:00.000Z".to_string(),
    })
    .unwrap_err();
    assert!(err.to_string().contains("maximum depth of 120"));
}

#[test]
fn rejects_pure_negative_compiled_root() {
    let ast = json!({
        "schemaVersion": CLOUD_AST_SCHEMA_VERSION,
        "source": "buyer",
        "mode": "normal",
        "root": { "type": "neg", "expr": { "type": "signal", "signal": "cancel.cmp" } }
    });
    let err = eval_compiled_hook(EvalCompiledHookRequest {
        profile: Profile::EvmStrict,
        gate: Gate::Hook,
        ast,
        signals: vec![],
        now: "2026-04-27T00:00:00.000Z".to_string(),
    })
    .unwrap_err();
    assert!(err
        .to_string()
        .contains("must contain at least one positive signal anchor"));
}

#[test]
fn cloud_ast_preserves_delay_operand_and_source() {
    let out = parse_hook(ParseHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Hook,
        hook_name: "TIMEOUT".to_string(),
        hook: "buyer::receive.cmp +14d".to_string(),
    })
    .unwrap();

    assert_eq!(out.cloud_ast["source"], json!("buyer"));
    assert_eq!(
        out.cloud_ast["schemaVersion"],
        json!(CLOUD_AST_SCHEMA_VERSION)
    );
    assert_eq!(out.cloud_ast["mode"], json!("normal"));
    assert_eq!(out.cloud_ast["root"]["type"], json!("delay"));
    assert_eq!(out.cloud_ast["root"].get("delay"), None);
    assert_eq!(out.cloud_ast["root"]["rawDuration"], json!("14d"));
    assert_eq!(
        out.cloud_ast["root"]["durationSeconds"],
        json!(14 * 24 * 60 * 60)
    );
}

#[test]
fn filter_gate_rejects_anchorless_and_partially_anchored_delay_operands() {
    let bare_neg_err = parse_hook(ParseHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Filter,
        hook_name: "ADMIT".to_string(),
        hook: "buyer::(~a.cmp)+5s".to_string(),
    })
    .unwrap_err();
    assert!(
        bare_neg_err
            .to_string()
            .contains("delay requires a positive signal anchor"),
        "unexpected error: {bare_neg_err}"
    );

    let or_unanchored_err = parse_hook(ParseHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Filter,
        hook_name: "ADMIT".to_string(),
        hook: "buyer::(~a.cmp | b.cmp)+5s".to_string(),
    })
    .unwrap_err();
    assert!(
        or_unanchored_err
            .to_string()
            .contains("each OR branch must contain a positive signal anchor"),
        "unexpected error: {or_unanchored_err}"
    );

    let nested_or_err = parse_hook(ParseHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Filter,
        hook_name: "ADMIT".to_string(),
        hook: "buyer::(c.cmp & (~a.cmp | b.cmp))+5s".to_string(),
    })
    .unwrap_err();
    assert!(
        nested_or_err
            .to_string()
            .contains("each OR branch must contain a positive signal anchor"),
        "unexpected error: {nested_or_err}"
    );

    assert!(parse_hook(ParseHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Filter,
        hook_name: "ADMIT".to_string(),
        hook: "buyer::(a.cmp & ~b.cmp)+5s".to_string(),
    })
    .is_ok());
    assert!(parse_hook(ParseHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Filter,
        hook_name: "ADMIT".to_string(),
        hook: "buyer::~(a.cmp+5s)".to_string(),
    })
    .is_ok());
}

#[test]
fn or_merges_expires_at_commutatively_across_ready_branches() {
    let eval_case = |hook: &str| {
        let parsed = parse_hook(ParseHookRequest {
            profile: Profile::EvmStrict,
            gate: Gate::Hook,
            hook_name: "OR_VETO".to_string(),
            hook: hook.to_string(),
        })
        .unwrap();
        eval_compiled_hook(EvalCompiledHookRequest {
            profile: Profile::EvmStrict,
            gate: Gate::Hook,
            ast: parsed.cloud_ast,
            signals: vec![
                SignalFact {
                    source: "buyer".to_string(),
                    signal_name: "a.cmp".to_string(),
                    received_at: "2026-04-27T00:00:00.000Z".to_string(),
                },
                SignalFact {
                    source: "buyer".to_string(),
                    signal_name: "b.cmp".to_string(),
                    received_at: "2026-04-27T00:00:01.000Z".to_string(),
                },
                SignalFact {
                    source: "buyer".to_string(),
                    signal_name: "v1.cmp".to_string(),
                    received_at: "2026-04-27T00:00:00.000Z".to_string(),
                },
                SignalFact {
                    source: "buyer".to_string(),
                    signal_name: "v2.cmp".to_string(),
                    received_at: "2026-04-27T00:00:00.000Z".to_string(),
                },
            ],
            now: "2026-04-27T00:00:02.000Z".to_string(),
        })
        .unwrap()
    };

    let lr = eval_case("buyer::(a.cmp & ~(v1.cmp +5s)) | (b.cmp & ~(v2.cmp +10s))");
    let rl = eval_case("buyer::(b.cmp & ~(v2.cmp +10s)) | (a.cmp & ~(v1.cmp +5s))");
    assert_eq!(lr.state, EvalState::Ready);
    assert_eq!(lr.ready_at.as_deref(), Some("2026-04-27T00:00:00.000Z"));
    assert_eq!(lr.expires_at.as_deref(), Some("2026-04-27T00:00:10.000Z"));
    assert_eq!(lr.ready_at, rl.ready_at);
    assert_eq!(lr.expires_at, rl.expires_at);

    let with_unbounded_lr = eval_case("buyer::(a.cmp & ~(v1.cmp +5s)) | b.cmp");
    let with_unbounded_rl = eval_case("buyer::b.cmp | (a.cmp & ~(v1.cmp +5s))");
    assert_eq!(with_unbounded_lr.state, EvalState::Ready);
    assert_eq!(
        with_unbounded_lr.ready_at.as_deref(),
        Some("2026-04-27T00:00:00.000Z")
    );
    assert_eq!(with_unbounded_lr.expires_at, None);
    assert_eq!(with_unbounded_lr.ready_at, with_unbounded_rl.ready_at);
    assert_eq!(with_unbounded_lr.expires_at, with_unbounded_rl.expires_at);
}

#[test]
fn delay_ready_at_overflow_evaluates_to_error_instead_of_panic() {
    let poisoned = json!({
        "schemaVersion": CLOUD_AST_SCHEMA_VERSION,
        "source": "buyer",
        "mode": "normal",
        "root": {
            "type": "delay",
            "expr": { "type": "signal", "signal": "receive.cmp" },
            "rawDuration": "9223372036854775807s",
            "durationSeconds": i64::MAX
        }
    });

    let err = eval_compiled_hook(EvalCompiledHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Hook,
        ast: poisoned,
        signals: vec![SignalFact {
            source: "buyer".to_string(),
            signal_name: "receive.cmp".to_string(),
            received_at: "2026-04-27T00:00:00.900Z".to_string(),
        }],
        now: "2026-04-27T00:00:01.000Z".to_string(),
    })
    .unwrap_err();
    assert!(err.to_string().contains("1825d"), "unexpected error: {err}");
}

#[test]
fn compiled_hook_evaluation_requires_schema_version() {
    let err = eval_compiled_hook(EvalCompiledHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Hook,
        ast: json!({
            "source": "buyer",
            "root": {
                "type": "delay",
                "expr": {"type": "signal", "signal": "receive.cmp"},
                "delay": "14d"
            }
        }),
        signals: Vec::new(),
        now: "2026-04-15T00:00:00Z".to_string(),
    })
    .expect_err("AST missing schemaVersion must not be evaluated");
    assert!(err.to_string().contains("schemaVersion"));
}

#[test]
fn compiled_hook_evaluation_rejects_unknown_node_fields() {
    let err = eval_compiled_hook(EvalCompiledHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Hook,
        ast: json!({
            "schemaVersion": CLOUD_AST_SCHEMA_VERSION,
            "source": "buyer",
            "mode": "normal",
            "root": {
                "type": "delay",
                "expr": {"type": "signal", "signal": "receive.cmp"},
                "delay": "14d"
            }
        }),
        signals: Vec::new(),
        now: "2026-04-15T00:00:00Z".to_string(),
    })
    .expect_err("unknown node fields must not be evaluated");
    assert!(err.to_string().contains("unsupported field: delay"));
}

#[test]
fn signed_raw_duration_is_rejected_at_decode() {
    let poisoned = json!({
        "schemaVersion": CLOUD_AST_SCHEMA_VERSION,
        "source": "buyer",
        "mode": "normal",
        "root": {
            "type": "delay",
            "expr": { "type": "signal", "signal": "receive.cmp" },
            "rawDuration": "+5s",
            "durationSeconds": 5
        }
    });
    let err = eval_compiled_hook(EvalCompiledHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Hook,
        ast: poisoned,
        signals: vec![],
        now: "2026-04-27T00:00:00Z".to_string(),
    })
    .unwrap_err();
    assert!(
        err.to_string().contains("invalid duration"),
        "unexpected error: {err}"
    );
    for raw in ["+5s", "-5s"] {
        let err = duration_to_seconds(raw).unwrap_err();
        assert!(
            err.to_string().contains("invalid duration"),
            "unexpected error for {raw:?}: {err}"
        );
    }
}

#[test]
fn eval_rejects_signal_facts_with_invalid_identity() {
    let parsed = parse_hook(ParseHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Hook,
        hook_name: "TRIGGER".to_string(),
        hook: "buyer::main.cmp".to_string(),
    })
    .unwrap();
    for fact in [
        SignalFact {
            source: "has space".to_string(),
            signal_name: "main.cmp".to_string(),
            received_at: "2026-04-27T00:00:00Z".to_string(),
        },
        SignalFact {
            source: "buyer.ü".to_string(),
            signal_name: "main.cmp".to_string(),
            received_at: "2026-04-27T00:00:00Z".to_string(),
        },
        SignalFact {
            source: "s".repeat(37),
            signal_name: "main.cmp".to_string(),
            received_at: "2026-04-27T00:00:00Z".to_string(),
        },
        SignalFact {
            source: "buyer".to_string(),
            signal_name: "cmp".to_string(),
            received_at: "2026-04-27T00:00:00Z".to_string(),
        },
        SignalFact {
            source: "buyer".to_string(),
            signal_name: "main..cmp".to_string(),
            received_at: "2026-04-27T00:00:00Z".to_string(),
        },
        SignalFact {
            source: "buyer".to_string(),
            signal_name: "a.b.c".to_string(),
            received_at: "2026-04-27T00:00:00Z".to_string(),
        },
        SignalFact {
            source: "buyer".to_string(),
            signal_name: format!("{}.{}", "t".repeat(60), "s".repeat(50)),
            received_at: "2026-04-27T00:00:00Z".to_string(),
        },
    ] {
        let err = eval_compiled_hook(EvalCompiledHookRequest {
            profile: Profile::CloudCompat,
            gate: Gate::Hook,
            ast: parsed.cloud_ast.clone(),
            signals: vec![fact],
            now: "2026-04-27T00:00:00Z".to_string(),
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("signal fact"),
            "unexpected error: {err}"
        );
    }
    eval_compiled_hook(EvalCompiledHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Hook,
        ast: parsed.cloud_ast.clone(),
        signals: vec![SignalFact {
            source: "s".repeat(36),
            signal_name: "main.cmp".to_string(),
            received_at: "2026-04-27T00:00:00Z".to_string(),
        }],
        now: "2026-04-27T00:00:00Z".to_string(),
    })
    .unwrap();
    let unattributed = eval_compiled_hook(EvalCompiledHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Hook,
        ast: parsed.cloud_ast,
        signals: vec![SignalFact {
            source: String::new(),
            signal_name: "main.cmp".to_string(),
            received_at: "2026-04-27T00:00:00Z".to_string(),
        }],
        now: "2026-04-27T00:00:00Z".to_string(),
    })
    .unwrap();
    assert_eq!(unattributed.state, EvalState::NeedsMore);
}

#[test]
fn rejects_duration_overflow() {
    let err = parse_hook(ParseHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Hook,
        hook_name: "TIMEOUT".to_string(),
        hook: "buyer::receive.cmp +9223372036854775807d".to_string(),
    })
    .expect_err("duration overflow must be rejected");
    assert!(err.to_string().contains("duration is too large"));
}

#[test]
fn duration_with_multibyte_tail_fails_bounded_instead_of_panicking() {
    for raw in ["ü", "1ü", "10ü"] {
        let err = duration_to_seconds(raw).unwrap_err();
        assert!(
            err.to_string().contains("invalid duration"),
            "unexpected error for {raw:?}: {err}"
        );
    }
    let bad_unit = duration_to_seconds("10x").unwrap_err();
    assert!(
        bad_unit.to_string().contains("invalid duration"),
        "unexpected error for \"10x\": {bad_unit}"
    );
    assert_eq!(duration_to_seconds("48h").unwrap(), 48 * 60 * 60);
    assert_eq!(duration_to_seconds("1825d").unwrap(), 1825 * 24 * 60 * 60);
}

#[test]
fn signal_facts_with_unknown_keys_are_rejected() {
    let request = json!({
        "profile": "cloud_compat",
        "ast": {
            "schemaVersion": CLOUD_AST_SCHEMA_VERSION,
            "source": "buyer",
            "mode": "normal",
            "root": { "type": "signal", "signal": "main.cmp" }
        },
        "signals": [{
            "sourse": "buyer",
            "signalName": "main.cmp",
            "receivedAt": "2026-04-27T00:00:00Z"
        }],
        "now": "2026-04-27T00:00:00Z"
    });
    let output = eval_compiled_hook_json(&request.to_string());
    assert!(
        output.contains("\"ok\":false") && output.contains("unknown field"),
        "misspelled fact key must be rejected: {output}"
    );

    let legal = json!({
        "profile": "cloud_compat",
        "ast": {
            "schemaVersion": CLOUD_AST_SCHEMA_VERSION,
            "source": "buyer",
            "mode": "normal",
            "root": { "type": "signal", "signal": "main.cmp" }
        },
        "signals": [{
            "signalName": "main.cmp",
            "receivedAt": "2026-04-27T00:00:00Z"
        }],
        "now": "2026-04-27T00:00:00Z"
    });
    let output = eval_compiled_hook_json(&legal.to_string());
    assert!(
        output.contains("\"ok\":true"),
        "missing source stays legal: {output}"
    );
}

#[test]
fn compiled_ast_atoms_with_invalid_identity_are_rejected_at_decode() {
    let ast_with_root = |root: Value, source: &str| {
        json!({
            "schemaVersion": CLOUD_AST_SCHEMA_VERSION,
            "source": source,
            "mode": "normal",
            "root": root
        })
    };
    let poisoned_atoms = [
        ast_with_root(json!({ "type": "signal", "signal": "cmp" }), "buyer"),
        ast_with_root(json!({ "type": "signal", "signal": "ta sk.b" }), "buyer"),
        ast_with_root(
            json!({ "type": "signal", "signal": format!("{}.{}", "a".repeat(60), "s".repeat(50)) }),
            "buyer",
        ),
        ast_with_root(
            json!({ "type": "signal", "signal": "main.cmp" }),
            "has space",
        ),
        ast_with_root(
            json!({ "type": "signal", "signal": "main.cmp" }),
            "s".repeat(37).as_str(),
        ),
    ];
    for ast in poisoned_atoms {
        let err = eval_compiled_hook(EvalCompiledHookRequest {
            profile: Profile::CloudCompat,
            gate: Gate::Hook,
            ast,
            signals: vec![],
            now: "2026-04-27T00:00:00Z".to_string(),
        })
        .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("stage.signal") || message.contains("plain identifier of at most 36"),
            "unexpected error: {message}"
        );
    }
}

#[test]
fn top_level_source_identity_is_validated_on_the_raw_text() {
    let ast_with_root = |root: Value, source: Value| {
        json!({
            "schemaVersion": CLOUD_AST_SCHEMA_VERSION,
            "source": source,
            "mode": "normal",
            "root": root
        })
    };
    for source in [
        json!(" buyer"),
        json!("buyer "),
        json!("buy er"),
        json!(5),
        json!(true),
    ] {
        let err = eval_compiled_hook(EvalCompiledHookRequest {
            profile: Profile::CloudCompat,
            gate: Gate::Hook,
            ast: ast_with_root(
                json!({ "type": "signal", "signal": "main.cmp" }),
                source.clone(),
            ),
            signals: vec![],
            now: "2026-04-27T00:00:00Z".to_string(),
        })
        .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("plain identifier of at most 36")
                || message.contains("must be a string"),
            "poison source {source:?}: {message}"
        );
    }
    let err = eval_compiled_hook(EvalCompiledHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Hook,
        ast: ast_with_root(
            json!({ "type": "signal", "signal": "main.cmp" }),
            Value::Null,
        ),
        signals: vec![],
        now: "2026-04-27T00:00:00Z".to_string(),
    })
    .unwrap_err();
    assert!(
        err.to_string().contains("missing source"),
        "null source: {}",
        err
    );
}

#[test]
fn decaying_veto_expires_at_takes_the_and_minimum() {
    let fact = |signal: &str, received_at: &str| SignalFact {
        source: "buyer".to_string(),
        signal_name: signal.to_string(),
        received_at: received_at.to_string(),
    };
    let both_live = evaluate_compiled(
        "WINDOW",
        "buyer::b.cmp & ~(a1.cmp +5s) & ~(a2.cmp +10s)",
        Profile::EvmStrict,
        vec![
            fact("b.cmp", "2026-04-27T00:00:00.000Z"),
            fact("a1.cmp", "2026-04-27T00:00:01.000Z"),
            fact("a2.cmp", "2026-04-27T00:00:02.000Z"),
        ],
        "2026-04-27T00:00:03.000Z",
    );
    assert_eq!(both_live.state, EvalState::Ready);
    assert_eq!(
        both_live.expires_at.as_deref(),
        Some("2026-04-27T00:00:06.000Z"),
        "min(5s, 10s) decay must win"
    );

    let one_unbounded = evaluate_compiled(
        "WINDOW",
        "buyer::b.cmp & ~(a1.cmp +5s) & ~a2.cmp",
        Profile::EvmStrict,
        vec![
            fact("b.cmp", "2026-04-27T00:00:00.000Z"),
            fact("a1.cmp", "2026-04-27T00:00:01.000Z"),
        ],
        "2026-04-27T00:00:03.000Z",
    );
    assert_eq!(one_unbounded.state, EvalState::Ready);
    assert_eq!(
        one_unbounded.expires_at.as_deref(),
        Some("2026-04-27T00:00:06.000Z"),
        "an unbounded member must not loosen the finite decay"
    );
}

#[test]
fn decaying_veto_inside_an_or_winning_branch_floats_its_expiry() {
    let fact = |signal: &str, received_at: &str| SignalFact {
        source: "buyer".to_string(),
        signal_name: signal.to_string(),
        received_at: received_at.to_string(),
    };
    let veto_branch_wins = evaluate_compiled(
        "ANY",
        "buyer::(b.cmp & ~(a.cmp +5s)) | d.cmp",
        Profile::EvmStrict,
        vec![
            fact("b.cmp", "2026-04-27T00:00:00.000Z"),
            fact("a.cmp", "2026-04-27T00:00:01.000Z"),
        ],
        "2026-04-27T00:00:03.000Z",
    );
    assert_eq!(veto_branch_wins.state, EvalState::Ready);
    assert_eq!(
        veto_branch_wins.expires_at.as_deref(),
        Some("2026-04-27T00:00:06.000Z"),
        "the winning AND branch must float its decay up through the OR"
    );

    let plain_branch_wins = evaluate_compiled(
        "ANY",
        "buyer::(b.cmp & ~(a.cmp +5s)) | d.cmp",
        Profile::EvmStrict,
        vec![
            fact("a.cmp", "2026-04-27T00:00:01.000Z"),
            fact("d.cmp", "2026-04-27T00:00:02.000Z"),
        ],
        "2026-04-27T00:00:03.000Z",
    );
    assert_eq!(plain_branch_wins.state, EvalState::Ready);
    assert_eq!(
        plain_branch_wins.expires_at, None,
        "OR must not take a cross-branch expiry minimum"
    );
}

#[test]
fn decaying_veto_over_a_composite_delay_operand() {
    let fact = |signal: &str, received_at: &str| SignalFact {
        source: "buyer".to_string(),
        signal_name: signal.to_string(),
        received_at: received_at.to_string(),
    };
    let eval = evaluate_compiled(
        "WINDOW",
        "buyer::b.cmp & ~((a.cmp | c.cmp) +5s)",
        Profile::EvmStrict,
        vec![
            fact("b.cmp", "2026-04-27T00:00:00.000Z"),
            fact("a.cmp", "2026-04-27T00:00:01.000Z"),
        ],
        "2026-04-27T00:00:03.000Z",
    );
    assert_eq!(eval.state, EvalState::Ready);
    assert_eq!(eval.expires_at.as_deref(), Some("2026-04-27T00:00:06.000Z"));
}

#[test]
fn decaying_veto_serializes_expires_at_across_the_json_boundary() {
    let fact = |signal: &str, received_at: &str| SignalFact {
        source: "buyer".to_string(),
        signal_name: signal.to_string(),
        received_at: received_at.to_string(),
    };
    let request_for = |signals: Vec<SignalFact>, now: &str| {
        let parsed = parse_hook(ParseHookRequest {
            profile: Profile::EvmStrict,
            gate: Gate::Hook,
            hook_name: "WINDOW".to_string(),
            hook: "buyer::ship.cmp & ~(cancel.cmp +14d)".to_string(),
        })
        .unwrap();
        json!({
            "profile": "evm_strict",
            "ast": parsed.cloud_ast,
            "signals": signals
                .into_iter()
                .map(|fact| json!({
                    "source": fact.source,
                    "signalName": fact.signal_name,
                    "receivedAt": fact.received_at,
                }))
                .collect::<Vec<_>>(),
            "now": now,
        })
    };

    let bounded = eval_compiled_hook_json(
        &request_for(
            vec![
                fact("ship.cmp", "2026-04-27T00:00:05.000Z"),
                fact("cancel.cmp", "2026-04-27T00:00:00.000Z"),
            ],
            "2026-04-27T00:00:10.000Z",
        )
        .to_string(),
    );
    assert!(
        bounded.contains("\"expiresAt\":\"2026-05-11T00:00:00.000Z\""),
        "expiresAt must serialize on the JSON boundary: {bounded}"
    );

    let unbounded = eval_compiled_hook_json(
        &request_for(
            vec![fact("ship.cmp", "2026-04-27T00:00:05.000Z")],
            "2026-04-27T00:00:10.000Z",
        )
        .to_string(),
    );
    assert!(
        !bounded.is_empty() && !unbounded.contains("expiresAt"),
        "absent veto must leave expiresAt out of the envelope: {unbounded}"
    );
}

#[test]
fn gate_rides_the_json_boundary_and_defaults_to_hook() {
    let request = |gate: Option<&str>| {
        let mut envelope = json!({
            "hookName": "ADMIT",
            "hook": "buyer::~(cancel.cmp +14d)"
        });
        if let Some(gate) = gate {
            envelope["gate"] = json!(gate);
        }
        envelope.to_string()
    };
    let hooked = parse_hook_json(&request(None));
    assert!(
        hooked.contains("only allowed as a direct operand of a conjunction"),
        "absent gate must keep hook-gate semantics: {hooked}"
    );
    let filtered = parse_hook_json(&request(Some("filter")));
    assert!(
        filtered.contains("\"ok\":true"),
        "gate=filter must admit the bare veto root: {filtered}"
    );

    let ast = serde_json::from_str::<Value>(&filtered).expect("envelope decodes")["value"]
        ["cloudAst"]
        .clone();
    let eval_request = |gate: Option<&str>| {
        let mut envelope = json!({ "ast": ast, "signals": [], "now": "2026-04-27T00:00:10.000Z" });
        if let Some(gate) = gate {
            envelope["gate"] = json!(gate);
        }
        envelope.to_string()
    };
    let eval_filtered = eval_compiled_hook_json(&eval_request(Some("filter")));
    assert!(
        eval_filtered.contains("\"state\":\"ready\""),
        "gate=filter must evaluate the veto root: {eval_filtered}"
    );
    let eval_hooked = eval_compiled_hook_json(&eval_request(None));
    assert!(
        eval_hooked.contains("only allowed as a direct operand of a conjunction"),
        "absent gate must keep hook-gate decode defense: {eval_hooked}"
    );
}

#[test]
fn cloud_compat_preserves_submillisecond_ready_at_and_expires_at() {
    let parsed_wait = parse_hook(ParseHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Hook,
        hook_name: "WAIT".to_string(),
        hook: "buyer::ship.cmp + 5s".to_string(),
    })
    .expect("wait hook compiles");
    let cloud_wait = eval_compiled_hook(EvalCompiledHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Hook,
        ast: parsed_wait.cloud_ast.clone(),
        signals: vec![SignalFact {
            source: "buyer".to_string(),
            signal_name: "ship.cmp".to_string(),
            received_at: "2026-04-27T00:00:00.123456Z".to_string(),
        }],
        now: "2026-04-27T00:00:01.000Z".to_string(),
    })
    .expect("cloud eval succeeds");
    assert_eq!(
        cloud_wait.ready_at.as_deref(),
        Some("2026-04-27T00:00:05.123456Z")
    );

    let evm_wait = eval_compiled_hook(EvalCompiledHookRequest {
        profile: Profile::EvmStrict,
        gate: Gate::Hook,
        ast: parsed_wait.cloud_ast,
        signals: vec![SignalFact {
            source: "buyer".to_string(),
            signal_name: "ship.cmp".to_string(),
            received_at: "2026-04-27T00:00:00.123456Z".to_string(),
        }],
        now: "2026-04-27T00:00:01.000Z".to_string(),
    })
    .expect("evm eval succeeds");
    assert_eq!(
        evm_wait.ready_at.as_deref(),
        Some("2026-04-27T00:00:05.000Z")
    );

    let parsed_veto = parse_hook(ParseHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Filter,
        hook_name: "ADMIT".to_string(),
        hook: "buyer::~(cancel.cmp + 10s)".to_string(),
    })
    .expect("filter hook compiles");
    let cloud_veto = eval_compiled_hook(EvalCompiledHookRequest {
        profile: Profile::CloudCompat,
        gate: Gate::Filter,
        ast: parsed_veto.cloud_ast,
        signals: vec![SignalFact {
            source: "buyer".to_string(),
            signal_name: "cancel.cmp".to_string(),
            received_at: "2026-04-27T00:00:00.000500Z".to_string(),
        }],
        now: "2026-04-27T00:00:05.000Z".to_string(),
    })
    .expect("cloud veto eval succeeds");
    assert_eq!(
        cloud_veto.expires_at.as_deref(),
        Some("2026-04-27T00:00:10.000500Z")
    );
}
