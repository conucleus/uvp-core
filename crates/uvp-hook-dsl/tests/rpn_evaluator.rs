//! RPN 逐节点四态求值器测试：全量消费 `fixtures/hook/semantics.v1.json` 语料、
//! 验证 `evaluate_rpn_rule` 与 `eval_compiled_hook(Profile::EvmStrict)` 及合约约束同口径，
//! 并覆盖无损 AST、u64 溢出、衰减否决组合与畸形 RPN 具名错误码。

use chrono::DateTime;
use serde::Deserialize;
use serde_json::Value;
use uvp_hook_dsl::{
    eval_compiled_hook, evaluate_dock_window, evaluate_hook, evaluate_rpn_rule,
    evaluate_rpn_rule_wire_json, parse_hook, parse_hook_expr_with_spans, EvalCompiledHookRequest,
    EvalState, EvaluatedAstNode, Expr, Gate, ParseHookRequest, Profile, RpnError, RpnErrorPayload,
    RpnEvalResult, RpnInstruction, RpnSignalFact, SignalFact, MAX_HOOK_DELAY_SECONDS,
    MAX_INSTRUCTION_DEPTH,
};

const CORPUS: &str = include_str!("../../../fixtures/hook/semantics.v1.json");

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Corpus {
    eval_cases: Vec<EvalCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EvalCase {
    name: String,
    profile: String,
    #[serde(default)]
    gate: Option<String>,
    hook_name: String,
    hook: String,
    signals: Vec<SignalFact>,
    now: String,
    expect: EvalExpect,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EvalExpect {
    state: String,
    ready_at: Option<String>,
    expires_at: Option<String>,
}

fn lower_expr_to_rpn(source: &str, expr: &Expr, out: &mut Vec<RpnInstruction>) {
    match expr {
        Expr::Signal(signal_name) => out.push(RpnInstruction::Signal {
            source_id: source.to_string(),
            signal_id: signal_name.clone(),
            source: Some(source.to_string()),
            signal_name: Some(signal_name.clone()),
        }),
        Expr::Not(inner) => {
            lower_expr_to_rpn(source, inner, out);
            out.push(RpnInstruction::Not);
        }
        Expr::And(terms) => {
            for term in terms {
                lower_expr_to_rpn(source, term, out);
            }
            out.push(RpnInstruction::And {
                arity: u16::try_from(terms.len()).expect("test arity fits u16"),
            });
        }
        Expr::Or(terms) => {
            for term in terms {
                lower_expr_to_rpn(source, term, out);
            }
            out.push(RpnInstruction::Or {
                arity: u16::try_from(terms.len()).expect("test arity fits u16"),
            });
        }
        Expr::Delay {
            expr,
            duration_seconds,
            ..
        } => {
            lower_expr_to_rpn(source, expr, out);
            out.push(RpnInstruction::Delay {
                delay_seconds: u64::try_from(*duration_seconds).expect("positive delay"),
            });
        }
    }
}

fn iso_to_unix_seconds(raw: &str) -> u64 {
    let parsed = DateTime::parse_from_rfc3339(raw).expect("valid RFC3339 timestamp");
    u64::try_from(parsed.timestamp()).expect("non-negative unix seconds")
}

fn state_str(state: EvalState) -> &'static str {
    match state {
        EvalState::Ready => "ready",
        EvalState::Wait => "wait",
        EvalState::Impossible => "impossible",
        EvalState::NeedsMore => "needs_more",
    }
}

fn gate_from_str(value: &Option<String>) -> Gate {
    match value.as_deref() {
        None | Some("hook") => Gate::Hook,
        Some("filter") => Gate::Filter,
        other => panic!("unexpected gate: {other:?}"),
    }
}

fn sig(source_id: &str, signal_id: &str) -> RpnInstruction {
    RpnInstruction::Signal {
        source_id: source_id.to_string(),
        signal_id: signal_id.to_string(),
        source: Some(source_id.to_string()),
        signal_name: Some(signal_id.to_string()),
    }
}

fn fact(source_id: &str, signal_id: &str, submitted_at: u64) -> RpnSignalFact {
    RpnSignalFact {
        source_id: source_id.to_string(),
        signal_id: signal_id.to_string(),
        submitted_at,
        signal_seq: None,
    }
}

fn fact_with_seq(
    source_id: &str,
    signal_id: &str,
    submitted_at: u64,
    signal_seq: u32,
) -> RpnSignalFact {
    RpnSignalFact {
        source_id: source_id.to_string(),
        signal_id: signal_id.to_string(),
        submitted_at,
        signal_seq: Some(signal_seq),
    }
}

#[test]
fn rpn_evaluator_matches_full_semantic_corpus_eval_cases() {
    let corpus: Corpus = serde_json::from_str(CORPUS).expect("semantic corpus should decode");
    assert!(!corpus.eval_cases.is_empty());

    let subsecond_cloud_only_cases = [
        "cloud delay preserves subsecond timestamp",
        "n-ary and waits on the max due while a ready operand contributes its anchor",
    ];

    for case in corpus.eval_cases {
        let gate = gate_from_str(&case.gate);
        let parsed = parse_hook(ParseHookRequest {
            profile: Profile::EvmStrict,
            gate,
            hook_name: case.hook_name.clone(),
            hook: case.hook.clone(),
        })
        .unwrap_or_else(|err| panic!("{} failed to parse: {err}", case.name));

        let evm_ref = eval_compiled_hook(EvalCompiledHookRequest {
            profile: Profile::EvmStrict,
            gate,
            ast: parsed.ast,
            signals: case
                .signals
                .iter()
                .map(|s| SignalFact {
                    source: s.source.clone(),
                    signal_name: s.signal_name.clone(),
                    received_at: s.received_at.clone(),
                })
                .collect(),
            now: case.now.clone(),
        })
        .unwrap_or_else(|err| panic!("{} failed evm reference eval: {err}", case.name));

        let (hook_expr, _) = parse_hook_expr_with_spans(&case.hook)
            .unwrap_or_else(|err| panic!("{} failed to parse expr: {err}", case.name));
        let mut instructions = Vec::new();
        lower_expr_to_rpn(&hook_expr.source, &hook_expr.condition, &mut instructions);

        let rpn_signals: Vec<RpnSignalFact> = case
            .signals
            .iter()
            .filter(|s| !s.source.is_empty())
            .map(|s| RpnSignalFact {
                source_id: s.source.clone(),
                signal_id: s.signal_name.clone(),
                submitted_at: iso_to_unix_seconds(&s.received_at),
                signal_seq: None,
            })
            .collect();
        let now_secs = iso_to_unix_seconds(&case.now);

        let actual = evaluate_rpn_rule(&instructions, &rpn_signals, now_secs)
            .unwrap_or_else(|err| panic!("{} failed RPN eval: {err}", case.name));

        assert_eq!(actual.state, actual.ast.state(), "{}", case.name);
        assert_eq!(actual.ready_at, actual.ast.ready_at(), "{}", case.name);
        assert_eq!(actual.expires_at, actual.ast.expires_at(), "{}", case.name);
        assert_eq!(actual.anchor_at, actual.ast.anchor_at(), "{}", case.name);

        assert_eq!(
            actual.state, evm_ref.state,
            "state diverged from eval_compiled_hook(EvmStrict) on {}",
            case.name
        );
        assert_eq!(
            actual.ready_at,
            evm_ref.ready_at.as_deref().map(iso_to_unix_seconds),
            "ready_at diverged from eval_compiled_hook(EvmStrict) on {}",
            case.name
        );
        assert_eq!(
            actual.expires_at,
            evm_ref.expires_at.as_deref().map(iso_to_unix_seconds),
            "expires_at diverged from eval_compiled_hook(EvmStrict) on {}",
            case.name
        );

        if case.profile == "evm_strict" || !subsecond_cloud_only_cases.contains(&case.name.as_str())
        {
            assert_eq!(
                state_str(actual.state),
                case.expect.state,
                "corpus expect.state mismatch on {}",
                case.name
            );
            assert_eq!(
                actual.ready_at,
                case.expect.ready_at.as_deref().map(iso_to_unix_seconds),
                "corpus expect.readyAt mismatch on {}",
                case.name
            );
            assert_eq!(
                actual.expires_at,
                case.expect.expires_at.as_deref().map(iso_to_unix_seconds),
                "corpus expect.expiresAt mismatch on {}",
                case.name
            );
        }
    }
}

#[test]
fn lossless_ast_preserves_every_node_state_for_decaying_veto_and_nested_branches() {
    let src_mixed = format!("0x{}", "AaBb".repeat(16));
    let src_lower = format!("0x{}", "aabb".repeat(16));
    let src_upper = format!("0X{}", "AABB".repeat(16));
    let sig1_mixed = format!("0x{}", "11Aa".repeat(16));
    let sig1_lower = format!("0x{}", "11aa".repeat(16));
    let sig2 = format!("0x{}", "2222".repeat(16));
    let sig3 = format!("0x{}", "3333".repeat(16));
    let sig4 = format!("0x{}", "4444".repeat(16));

    let instructions = vec![
        sig(&src_mixed, &sig1_mixed),
        sig(&src_mixed, &sig2),
        RpnInstruction::And { arity: 2 },
        sig(&src_mixed, &sig3),
        RpnInstruction::Or { arity: 2 },
        RpnInstruction::Delay { delay_seconds: 10 },
        sig(&src_mixed, &sig4),
        RpnInstruction::Delay { delay_seconds: 25 },
        RpnInstruction::Not,
        RpnInstruction::And { arity: 2 },
    ];

    let signals = vec![
        fact(&src_lower, &sig1_lower, 100),
        fact(&src_upper, &sig2, 135),
        fact(&src_lower, &sig3, 120),
        fact(&src_lower, &sig4, 125),
    ];

    let result = evaluate_rpn_rule(&instructions, &signals, 140).expect("valid nested rule");
    assert_eq!(result.state, EvalState::Ready);
    assert_eq!(result.ready_at, Some(130));
    assert_eq!(result.expires_at, Some(150));
    assert_eq!(result.anchor_at, Some(130));

    let EvaluatedAstNode::And { terms, .. } = &result.ast else {
        panic!("expected root And");
    };
    assert_eq!(terms.len(), 2);

    let EvaluatedAstNode::Delay {
        delay_seconds,
        state,
        ready_at,
        anchor_at,
        expr,
        ..
    } = &terms[0]
    else {
        panic!("expected left Delay");
    };
    assert_eq!(*delay_seconds, 10);
    assert_eq!(*state, EvalState::Ready);
    assert_eq!(*ready_at, Some(130));
    assert_eq!(*anchor_at, Some(130));

    let EvaluatedAstNode::Or {
        state: or_state,
        ready_at: or_ready_at,
        anchor_at: or_anchor_at,
        terms: or_terms,
        ..
    } = expr.as_ref()
    else {
        panic!("expected Or inside Delay");
    };
    assert_eq!(*or_state, EvalState::Ready);
    assert_eq!(*or_ready_at, Some(120));
    assert_eq!(*or_anchor_at, Some(120));
    assert_eq!(or_terms[0].state(), EvalState::Ready);
    assert_eq!(or_terms[0].anchor_at(), Some(135));
    assert_eq!(or_terms[1].state(), EvalState::Ready);
    assert_eq!(or_terms[1].anchor_at(), Some(120));

    let EvaluatedAstNode::Not {
        state: not_state,
        ready_at: not_ready_at,
        expires_at: not_expires_at,
        anchor_at: not_anchor_at,
        expr: veto_inner,
    } = &terms[1]
    else {
        panic!("expected right Not");
    };
    assert_eq!(*not_state, EvalState::Ready);
    assert_eq!(*not_ready_at, None);
    assert_eq!(*not_expires_at, Some(150));
    assert_eq!(*not_anchor_at, None);
    assert_eq!(veto_inner.state(), EvalState::Wait);
    assert_eq!(veto_inner.ready_at(), Some(150));
    assert_eq!(veto_inner.anchor_at(), Some(125));

    let expired = evaluate_rpn_rule(&instructions, &signals, 150).expect("exact expiry boundary");
    assert_eq!(expired.state, EvalState::Impossible);
    assert_eq!(expired.ready_at, None);
    assert_eq!(expired.expires_at, None);
    let EvaluatedAstNode::And {
        terms: exp_terms, ..
    } = &expired.ast
    else {
        panic!("expected root And");
    };
    assert_eq!(exp_terms[0].state(), EvalState::Ready);
    assert_eq!(exp_terms[1].state(), EvalState::Impossible);
}

#[test]
fn multi_branch_or_and_duplicate_fact_reduction_follow_canonical_semantics() {
    let src_mixed = format!("0x{}", "AaBb".repeat(16));
    let src_lower = format!("0x{}", "aabb".repeat(16));
    let src_upper = format!("0X{}", "AABB".repeat(16));
    let sig_a_mixed = format!("0x{}", "AaCc".repeat(16));
    let sig_a_lower = format!("0x{}", "aacc".repeat(16));

    let or_two_vetoes = vec![
        sig(&src_mixed, &sig_a_mixed),
        sig("buyer", "v1.cmp"),
        RpnInstruction::Delay { delay_seconds: 5 },
        RpnInstruction::Not,
        RpnInstruction::And { arity: 2 },
        sig("buyer", "b.cmp"),
        sig("buyer", "v2.cmp"),
        RpnInstruction::Delay { delay_seconds: 10 },
        RpnInstruction::Not,
        RpnInstruction::And { arity: 2 },
        RpnInstruction::Or { arity: 2 },
    ];
    let signals = vec![
        fact(&src_upper, &sig_a_mixed, 200),
        fact(&src_lower, &sig_a_lower, 100),
        fact("buyer", "b.cmp", 101),
        fact("buyer", "v1.cmp", 100),
        fact("buyer", "v2.cmp", 100),
    ];
    let res = evaluate_rpn_rule(&or_two_vetoes, &signals, 102).expect("valid OR");
    assert_eq!(res.state, EvalState::Ready);
    assert_eq!(res.ready_at, Some(100));
    assert_eq!(res.anchor_at, Some(100));
    assert_eq!(res.expires_at, Some(110));

    let plaintext_case_miss = evaluate_rpn_rule(
        &[sig("StageA", "StageA.Done")],
        &[
            fact("stagea", "StageA.Done", 100),
            fact("StageA", "stagea.done", 100),
            fact("STAGEA", "STAGEA.DONE", 100),
        ],
        120,
    )
    .expect("plaintext identifiers stay case-sensitive");
    assert_eq!(plaintext_case_miss.state, EvalState::NeedsMore);

    let short_hex_case_miss = evaluate_rpn_rule(
        &[sig("0xAaBb", "0x11Aa")],
        &[fact("0xaabb", "0x11aa", 100)],
        120,
    )
    .expect("non-bytes32 short hex strings stay case-sensitive");
    assert_eq!(short_hex_case_miss.state, EvalState::NeedsMore);

    let plaintext_exact_hit = evaluate_rpn_rule(
        &[sig("StageA", "StageA.Done")],
        &[
            fact("StageA", "StageA.Done", 200),
            fact("StageA", "StageA.Done", 100),
        ],
        120,
    )
    .expect("exact plaintext identifier matches and takes earliest timestamp");
    assert_eq!(plaintext_exact_hit.state, EvalState::Ready);
    assert_eq!(plaintext_exact_hit.ready_at, Some(100));

    let filter_unanchored_vs_anchored = vec![
        sig("buyer", "x.cmp"),
        RpnInstruction::Not,
        sig("buyer", "b.cmp"),
        RpnInstruction::Or { arity: 2 },
    ];
    let res2 = evaluate_rpn_rule(
        &filter_unanchored_vs_anchored,
        &[fact("buyer", "b.cmp", 55)],
        60,
    )
    .expect("valid filter OR");
    assert_eq!(res2.state, EvalState::Ready);
    assert_eq!(res2.anchor_at, Some(55));
    assert_eq!(res2.ready_at, Some(55));
    assert_eq!(res2.expires_at, None);
}

#[test]
fn u64_max_boundary_and_overflow_never_wrap_or_panic() {
    let instructions = vec![
        sig("buyer", "pay.cmp"),
        RpnInstruction::Delay { delay_seconds: 5 },
    ];

    let overflow_err = evaluate_rpn_rule(
        &instructions,
        &[fact("buyer", "pay.cmp", u64::MAX - 4)],
        u64::MAX,
    )
    .expect_err("anchor + delay > u64::MAX must error");
    assert_eq!(overflow_err.code(), "DELAY_OVERFLOW");
    assert_eq!(
        overflow_err,
        RpnError::DelayOverflow {
            anchor_at: u64::MAX - 4,
            delay_seconds: 5,
        }
    );

    let max_wait = evaluate_rpn_rule(
        &instructions,
        &[fact("buyer", "pay.cmp", u64::MAX - 5)],
        u64::MAX - 1,
    )
    .expect("exact u64::MAX dueAt must succeed");
    assert_eq!(max_wait.state, EvalState::Wait);
    assert_eq!(max_wait.ready_at, Some(u64::MAX));
    assert_eq!(max_wait.anchor_at, Some(u64::MAX - 5));

    let wire_req = serde_json::json!({
        "instructions": [
            { "op": "SIGNAL", "sourceId": "buyer", "signalId": "pay.cmp" },
            { "op": "DELAY", "delaySeconds": "5" }
        ],
        "signals": [
            { "sourceId": "buyer", "signalId": "pay.cmp", "submittedAt": (u64::MAX - 5).to_string() }
        ],
        "now": u64::MAX.to_string()
    })
    .to_string();
    let wire_resp = evaluate_rpn_rule_wire_json(&wire_req).expect("wire JSON u64::MAX succeeds");
    let decoded: RpnEvalResult = serde_json::from_str(&wire_resp).expect("decodes RpnEvalResult");
    assert_eq!(decoded.state, EvalState::Ready);
    assert_eq!(decoded.ready_at, Some(u64::MAX));
    assert_eq!(decoded.anchor_at, Some(u64::MAX));
    let raw_json: Value = serde_json::from_str(&wire_resp).expect("valid JSON");
    assert_eq!(raw_json["readyAt"], Value::String(u64::MAX.to_string()));
}

#[test]
fn rejects_malformed_rpn_and_invalid_inputs_with_exact_error_codes() {
    let err = evaluate_rpn_rule(&[], &[], 100).unwrap_err();
    assert_eq!(err, RpnError::EmptyInstructions);
    assert_eq!(err.code(), "EMPTY_INSTRUCTIONS");

    let err = evaluate_rpn_rule(&[RpnInstruction::Not], &[], 100).unwrap_err();
    assert_eq!(
        err,
        RpnError::StackUnderflow {
            op: "NOT",
            required: 1,
            available: 0
        }
    );
    assert_eq!(err.code(), "STACK_UNDERFLOW");

    let err =
        evaluate_rpn_rule(&[sig("buyer", "a.cmp"), sig("buyer", "b.cmp")], &[], 100).unwrap_err();
    assert_eq!(err, RpnError::InvalidFinalStackDepth { depth: 2 });
    assert_eq!(err.code(), "INVALID_FINAL_STACK_DEPTH");

    let err = evaluate_rpn_rule(
        &[sig("buyer", "a.cmp"), RpnInstruction::And { arity: 1 }],
        &[],
        100,
    )
    .unwrap_err();
    assert_eq!(
        err,
        RpnError::InvalidArity {
            op: "AND",
            arity: 1
        }
    );
    assert_eq!(err.code(), "INVALID_ARITY");

    let err = evaluate_rpn_rule(
        &[
            sig("buyer", "a.cmp"),
            RpnInstruction::Delay { delay_seconds: 0 },
        ],
        &[],
        100,
    )
    .unwrap_err();
    assert_eq!(err, RpnError::DelayZero);
    assert_eq!(err.code(), "DELAY_ZERO");

    let err = evaluate_rpn_rule(
        &[
            sig("buyer", "a.cmp"),
            RpnInstruction::Delay {
                delay_seconds: MAX_HOOK_DELAY_SECONDS + 1,
            },
        ],
        &[],
        100,
    )
    .unwrap_err();
    assert_eq!(
        err,
        RpnError::DelayTooLong {
            delay_seconds: MAX_HOOK_DELAY_SECONDS + 1,
            max_delay_seconds: MAX_HOOK_DELAY_SECONDS,
        }
    );
    assert_eq!(err.code(), "DELAY_TOO_LONG");

    let err = evaluate_rpn_rule(
        &[
            sig("buyer", "a.cmp"),
            RpnInstruction::Delay { delay_seconds: 5 },
            RpnInstruction::Delay { delay_seconds: 10 },
        ],
        &[],
        100,
    )
    .unwrap_err();
    assert_eq!(err, RpnError::NestedDelay);
    assert_eq!(err.code(), "NESTED_DELAY");

    let err = evaluate_rpn_rule(
        &[
            sig("buyer", "a.cmp"),
            sig("buyer", "b.cmp"),
            RpnInstruction::Delay { delay_seconds: 5 },
            RpnInstruction::Not,
            RpnInstruction::And { arity: 2 },
            RpnInstruction::Delay { delay_seconds: 10 },
        ],
        &[],
        100,
    )
    .unwrap_err();
    assert_eq!(err, RpnError::NestedDelay);
    assert_eq!(err.code(), "NESTED_DELAY");

    let err = evaluate_rpn_rule(
        &[
            sig("buyer", "a.cmp"),
            RpnInstruction::Not,
            RpnInstruction::Not,
        ],
        &[],
        100,
    )
    .unwrap_err();
    assert_eq!(err, RpnError::InvalidNotOperand);
    assert_eq!(err.code(), "INVALID_NOT_OPERAND");

    let err = evaluate_rpn_rule(
        &[
            sig("buyer", "a.cmp"),
            sig("buyer", "b.cmp"),
            RpnInstruction::And { arity: 2 },
            RpnInstruction::Not,
        ],
        &[],
        100,
    )
    .unwrap_err();
    assert_eq!(err, RpnError::InvalidNotOperand);

    let err = evaluate_rpn_rule(
        &[
            sig("buyer", "a.cmp"),
            sig("buyer", "b.cmp"),
            RpnInstruction::Not,
            RpnInstruction::And { arity: 2 },
            RpnInstruction::Delay { delay_seconds: 5 },
            RpnInstruction::Not,
        ],
        &[],
        100,
    )
    .unwrap_err();
    assert_eq!(err, RpnError::NegationInsideVetoDelay);
    assert_eq!(err.code(), "NEGATION_INSIDE_VETO_DELAY");

    let err = evaluate_rpn_rule(
        &[
            sig("buyer", "a.cmp"),
            RpnInstruction::Not,
            RpnInstruction::Delay { delay_seconds: 5 },
        ],
        &[],
        100,
    )
    .unwrap_err();
    assert_eq!(err, RpnError::DelayUnanchored);
    assert_eq!(err.code(), "DELAY_UNANCHORED");

    let err = evaluate_rpn_rule(
        &[
            sig("buyer", "a.cmp"),
            RpnInstruction::Not,
            sig("buyer", "b.cmp"),
            RpnInstruction::Or { arity: 2 },
            RpnInstruction::Delay { delay_seconds: 5 },
        ],
        &[],
        100,
    )
    .unwrap_err();
    assert_eq!(err, RpnError::DelayUnanchoredOrBranch);
    assert_eq!(err.code(), "DELAY_UNANCHORED_OR_BRANCH");

    let err = evaluate_rpn_rule(
        &[
            sig("buyer", "c.cmp"),
            sig("buyer", "a.cmp"),
            RpnInstruction::Not,
            sig("buyer", "b.cmp"),
            RpnInstruction::Or { arity: 2 },
            RpnInstruction::And { arity: 2 },
            RpnInstruction::Delay { delay_seconds: 5 },
        ],
        &[],
        100,
    )
    .unwrap_err();
    assert_eq!(err, RpnError::DelayUnanchoredOrBranch);

    let mut deep = vec![sig("buyer", "a.cmp")];
    for i in 0..=MAX_INSTRUCTION_DEPTH {
        deep.push(sig("buyer", &format!("s{i}.cmp")));
        deep.push(RpnInstruction::And { arity: 2 });
    }
    let err = evaluate_rpn_rule(&deep, &[], 100).unwrap_err();
    assert_eq!(
        err,
        RpnError::MaxDepthExceeded {
            depth: MAX_INSTRUCTION_DEPTH + 1,
            max_depth: MAX_INSTRUCTION_DEPTH,
        }
    );
    assert_eq!(err.code(), "MAX_DEPTH_EXCEEDED");

    let zero32 = format!("0x{}", "0".repeat(64));
    let err = evaluate_rpn_rule(&[sig(&zero32, "a.cmp")], &[], 100).unwrap_err();
    assert_eq!(err, RpnError::ZeroSourceId);
    assert_eq!(err.code(), "ZERO_SOURCE_ID");

    let err = evaluate_rpn_rule(&[sig("buyer", &zero32)], &[], 100).unwrap_err();
    assert_eq!(err, RpnError::ZeroSignalId);
    assert_eq!(err.code(), "ZERO_SIGNAL_ID");

    let err =
        evaluate_rpn_rule(&[sig("buyer", "a.cmp")], &[fact("buyer", "a.cmp", 0)], 100).unwrap_err();
    assert_eq!(err.code(), "ZERO_SIGNAL_TIMESTAMP");

    let bad_wire = evaluate_rpn_rule_wire_json("{\"instructions\":[],\"now\":100}").unwrap_err();
    let payload: RpnErrorPayload = serde_json::from_str(&bad_wire).expect("structured error");
    assert_eq!(payload.code, "INVALID_REQUEST_JSON");
}

#[test]
fn evaluate_hook_latches_on_signal_delay_and_same_second_seq_order() {
    let a_and_not_b = vec![
        sig("buyer", "a.cmp"),
        sig("buyer", "b.cmp"),
        RpnInstruction::Not,
        RpnInstruction::And { arity: 2 },
    ];
    let latched_signal = evaluate_hook(
        &a_and_not_b,
        &[fact("buyer", "a.cmp", 10), fact("buyer", "b.cmp", 20)],
        30,
    )
    .expect("A@10, B@20 should latch Ready at (10, 1)");
    assert_eq!(latched_signal.state, EvalState::Ready);
    assert_eq!(latched_signal.ready_at, Some(10));
    assert_eq!(latched_signal.anchor_at, Some(10));

    let delay_and_not_s2 = vec![
        sig("buyer", "s1.cmp"),
        RpnInstruction::Delay { delay_seconds: 10 },
        sig("buyer", "s2.cmp"),
        RpnInstruction::Not,
        RpnInstruction::And { arity: 2 },
    ];
    let latched_delay = evaluate_hook(
        &delay_and_not_s2,
        &[fact("buyer", "s1.cmp", 10), fact("buyer", "s2.cmp", 25)],
        30,
    )
    .expect("delay(s1, 10s) && !s2 with s1@10, s2@25 should latch Ready at (20, 0)");
    assert_eq!(latched_delay.state, EvalState::Ready);
    assert_eq!(latched_delay.ready_at, Some(20));
    assert_eq!(latched_delay.anchor_at, Some(20));

    let same_second_a_first = evaluate_hook(
        &a_and_not_b,
        &[
            fact_with_seq("buyer", "a.cmp", 10, 1),
            fact_with_seq("buyer", "b.cmp", 10, 2),
        ],
        10,
    )
    .expect("same-second A(seq=1) before B(seq=2) should latch Ready");
    assert_eq!(same_second_a_first.state, EvalState::Ready);
    assert_eq!(same_second_a_first.ready_at, Some(10));

    let same_second_b_first = evaluate_hook(
        &a_and_not_b,
        &[
            fact_with_seq("buyer", "b.cmp", 10, 1),
            fact_with_seq("buyer", "a.cmp", 10, 2),
        ],
        10,
    )
    .expect("same-second B(seq=1) before A(seq=2) should latch Impossible");
    assert_eq!(same_second_b_first.state, EvalState::Impossible);
}

#[test]
fn evaluate_dock_window_prioritizes_delay_expiry_over_same_second_veto() {
    let delay_and_not_s2 = vec![
        sig("buyer", "s1.cmp"),
        RpnInstruction::Delay { delay_seconds: 10 },
        sig("buyer", "s2.cmp"),
        RpnInstruction::Not,
        RpnInstruction::And { arity: 2 },
    ];
    let res = evaluate_dock_window(
        &delay_and_not_s2,
        &[fact("buyer", "s1.cmp", 100), fact("buyer", "s2.cmp", 110)],
        110,
    )
    .expect("delay expiry at T+D precedes veto submitted at T+D");
    assert_eq!(res.state, EvalState::Ready);
    assert_eq!(res.ready_at, Some(110));
    assert_eq!(res.anchor_at, Some(110));
    assert_eq!(res.expires_at, None);

    let vetoed_before_due = evaluate_dock_window(
        &delay_and_not_s2,
        &[fact("buyer", "s1.cmp", 100), fact("buyer", "s2.cmp", 105)],
        110,
    )
    .expect("veto before T+D should latch Impossible");
    assert_eq!(vetoed_before_due.state, EvalState::Impossible);

    let a_and_not_v = vec![
        sig("buyer", "a.cmp"),
        sig("buyer", "v.cmp"),
        RpnInstruction::Not,
        RpnInstruction::And { arity: 2 },
    ];
    let same_second_a_first = evaluate_dock_window(
        &a_and_not_v,
        &[
            fact_with_seq("buyer", "a.cmp", 100, 1),
            fact_with_seq("buyer", "v.cmp", 100, 2),
        ],
        100,
    )
    .expect("same-second A(seq=1) before V(seq=2) should latch Ready");
    assert_eq!(same_second_a_first.state, EvalState::Ready);
    assert_eq!(same_second_a_first.ready_at, Some(100));
    assert_eq!(same_second_a_first.anchor_at, Some(100));

    let same_second_v_first = evaluate_dock_window(
        &a_and_not_v,
        &[
            fact_with_seq("buyer", "v.cmp", 100, 1),
            fact_with_seq("buyer", "a.cmp", 100, 2),
        ],
        100,
    )
    .expect("same-second V(seq=1) before A(seq=2) should latch Impossible");
    assert_eq!(same_second_v_first.state, EvalState::Impossible);
}

#[test]
fn evaluate_hook_rejects_root_decaying_veto() {
    let root_veto = vec![
        sig("buyer", "a.cmp"),
        RpnInstruction::Delay { delay_seconds: 5 },
        RpnInstruction::Not,
    ];
    let err = evaluate_hook(&root_veto, &[fact("buyer", "a.cmp", 100)], 200)
        .expect_err("root decaying veto must be rejected by Hook validation");
    assert_eq!(err, RpnError::VetoAtRoot);
    assert_eq!(err.code(), "VETO_AT_ROOT");
}
