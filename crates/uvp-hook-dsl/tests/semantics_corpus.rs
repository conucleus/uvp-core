use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uvp_hook_dsl::{
    eval_compiled_hook, parse_hook, EvalCompiledHookRequest, Gate, ParseHookRequest, Profile,
    SignalFact,
};

const CORPUS: &str = include_str!("../../../fixtures/hook/semantics.v1.json");
const CORPUS_META: &str = include_str!("../../../fixtures/hook/semantics.v1.meta.json");

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Corpus {
    schema_version: String,
    parse_cases: Vec<ParseCase>,
    eval_cases: Vec<EvalCase>,
    invalid_cases: Vec<InvalidCase>,
    delay_literal_cases: Vec<DelayLiteralCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ParseCase {
    name: String,
    profile: String,
    #[serde(default)]
    gate: Option<String>,
    hook_name: String,
    hook: String,
    expect: ParseExpect,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ParseExpect {
    source: String,
    runtime_condition: String,
    normalized_expression: String,
    dependencies: Vec<Value>,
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
    reason_contains: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InvalidCase {
    name: String,
    profile: String,
    #[serde(default)]
    gate: Option<String>,
    hook_name: String,
    hook: String,
    message_contains: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DelayLiteralCase {
    name: String,
    literal: String,
    seconds: Option<i64>,
}

#[test]
fn corpus_is_pinned_by_content_sha256() {
    let meta: Value =
        serde_json::from_str(CORPUS_META).expect("semantic corpus meta fixture should decode");
    assert_eq!(
        meta["algorithm"], "sha256",
        "本钉只实现 sha256；改算法须三线 harness 同批迁移"
    );
    let declared = meta["contentSha256"]
        .as_str()
        .expect("meta 携带 contentSha256");
    let digest = Sha256::digest(CORPUS.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(
        hex, declared,
        "语义语料内容与 fixtures/hook/semantics.v1.meta.json 声明的 sha256 不一致：\
         语料改动必须在同一提交里重算并更新 meta 的 contentSha256，\
         否则三线（Rust/TS/链轨）任一检出旧语料都无人报警"
    );
}

fn load_corpus() -> Corpus {
    let corpus: Corpus = serde_json::from_str(CORPUS).expect("semantic corpus should decode");
    assert_eq!(
        corpus.schema_version, "uvp.hookSemanticsCorpus.v1",
        "corpus schemaVersion drifted; migrate every consumer before shipping the new file"
    );
    corpus
}

fn profile(value: &str) -> Profile {
    match value {
        "cloud_compat" => Profile::CloudCompat,
        "evm_strict" => Profile::EvmStrict,
        other => panic!("unknown profile {other}"),
    }
}

fn gate(value: &Option<String>) -> Gate {
    match value.as_deref() {
        None | Some("hook") => Gate::Hook,
        Some("filter") => Gate::Filter,
        other => panic!("unknown gate {other:?}"),
    }
}

#[test]
fn parses_semantic_corpus() {
    for case in load_corpus().parse_cases {
        let output = parse_hook(ParseHookRequest {
            profile: profile(&case.profile),
            gate: gate(&case.gate),
            hook_name: case.hook_name.clone(),
            hook: case.hook.clone(),
        })
        .unwrap_or_else(|err| panic!("{} failed to parse: {err}", case.name));
        let output_value = serde_json::to_value(&output).expect("parse output should serialize");

        assert_eq!(output.source, case.expect.source, "{}", case.name);
        assert_eq!(
            output.runtime_condition, case.expect.runtime_condition,
            "{}",
            case.name
        );
        assert_eq!(
            output.normalized_expression, case.expect.normalized_expression,
            "{}",
            case.name
        );
        assert_eq!(
            output_value["dependencies"],
            Value::Array(case.expect.dependencies),
            "{}",
            case.name
        );
    }
}

#[test]
fn evaluates_semantic_corpus() {
    for case in load_corpus().eval_cases {
        let profile = profile(&case.profile);
        let gate = gate(&case.gate);
        let parsed = parse_hook(ParseHookRequest {
            profile,
            gate,
            hook_name: case.hook_name.clone(),
            hook: case.hook.clone(),
        })
        .unwrap_or_else(|err| panic!("{} failed to parse for eval: {err}", case.name));
        let output = eval_compiled_hook(EvalCompiledHookRequest {
            profile,
            gate,
            ast: parsed.cloud_ast,
            signals: case.signals,
            now: case.now,
        })
        .unwrap_or_else(|err| panic!("{} failed to eval compiled AST: {err}", case.name));
        let output_value = serde_json::to_value(&output).expect("eval output should serialize");

        assert_eq!(output_value["state"], case.expect.state, "{}", case.name);
        assert_eq!(
            output.ready_at, case.expect.ready_at,
            "readyAt mismatch: {}",
            case.name
        );
        assert_eq!(
            output.expires_at, case.expect.expires_at,
            "expiresAt mismatch: {}",
            case.name
        );
        if let Some(expected) = case.expect.reason_contains {
            let reason = output.reason.unwrap_or_default();
            assert!(
                reason.contains(&expected),
                "{} reason {reason:?} did not contain {expected:?}",
                case.name
            );
        }
    }
}

#[test]
fn rejects_invalid_semantic_corpus() {
    for case in load_corpus().invalid_cases {
        let err = parse_hook(ParseHookRequest {
            profile: profile(&case.profile),
            gate: gate(&case.gate),
            hook_name: case.hook_name.clone(),
            hook: case.hook.clone(),
        })
        .unwrap_err();
        assert!(
            err.to_string().contains(&case.message_contains),
            "{} error {:?} did not contain {:?}",
            case.name,
            err.to_string(),
            case.message_contains
        );
    }
}

fn find_delay_seconds(node: &Value) -> Option<i64> {
    match node {
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("delay") {
                return map.get("durationSeconds").and_then(Value::as_i64);
            }
            map.values().find_map(find_delay_seconds)
        }
        Value::Array(items) => items.iter().find_map(find_delay_seconds),
        _ => None,
    }
}

#[test]
fn parses_delay_literal_corpus() {
    for case in load_corpus().delay_literal_cases {
        let result = parse_hook(ParseHookRequest {
            profile: Profile::CloudCompat,
            gate: Gate::Hook,
            hook_name: "TIMEOUT".to_string(),
            hook: format!("buyer::(a.cmp + {})", case.literal),
        });
        match case.seconds {
            Some(expected) => {
                let output =
                    result.unwrap_or_else(|err| panic!("{} failed to parse: {err}", case.name));
                let seconds = find_delay_seconds(&output.cloud_ast)
                    .unwrap_or_else(|| panic!("{} produced no delay node", case.name));
                assert_eq!(seconds, expected, "{}", case.name);
            }
            None => {
                let err = result
                    .expect_err(&format!("{} must be rejected", case.name))
                    .to_string();
                assert!(
                    err.contains("duration")
                        || err.contains("delay")
                        || err.contains("syntax")
                        || err.contains("unexpected")
                        || err.contains("invalid"),
                    "{} unexpected error: {err}",
                    case.name
                );
            }
        }
    }
}
