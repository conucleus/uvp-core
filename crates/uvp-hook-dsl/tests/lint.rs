//! UVP Core Lint v1 回归门：正例语料 fixtures/hook/lint.v1.json 与负回归
//! 钉住 PRD 109 §23 的 lint 规则面。

use serde_json::Value;
use uvp_hook_dsl::{
    lint_hook, lint_hook_json, lint_yaml_ambiguous_scalars, Expr, Gate, Profile, SpannedExpr,
    MAX_LINT_BOOLEAN_DEPTH, MAX_LINT_BOOLEAN_OPERANDS,
};

const CORPUS: &str = include_str!("../../../fixtures/hook/lint.v1.json");

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LintCorpus {
    schema_version: String,
    cases: Vec<LintCase>,
    #[serde(rename = "invalidCases")]
    invalid_cases: Vec<InvalidCase>,
    #[serde(default, rename = "yamlScalarCases")]
    yaml_scalar_cases: Vec<YamlScalarCase>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LintCase {
    name: String,
    hook_name: String,
    hook: String,
    expect_codes: Vec<String>,
    #[serde(default)]
    forbidden_message_substrings: Vec<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct YamlScalarCase {
    name: String,
    yaml: String,
    expect_codes: Vec<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct InvalidCase {
    name: String,
    hook_name: String,
    hook: String,
    message_contains: String,
}

fn load_corpus() -> LintCorpus {
    let corpus: LintCorpus =
        serde_json::from_str(CORPUS).expect("lint corpus fixture should parse");
    assert_eq!(
        corpus.schema_version, "uvp.hookLintCorpus.v1",
        "lint corpus schemaVersion drifted; migrate this consumer before trusting the file"
    );
    corpus
}

fn codes(report: &uvp_hook_dsl::LintReport) -> Vec<String> {
    let mut codes: Vec<String> = report
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code.to_string())
        .collect();
    codes.sort();
    codes.dedup();
    codes
}

#[test]
fn lint_corpus_positive_and_negative_cases() {
    let corpus = load_corpus();
    assert!(!corpus.cases.is_empty());
    for case in &corpus.cases {
        let report = lint_hook(Profile::EvmStrict, Gate::Hook, &case.hook_name, &case.hook)
            .unwrap_or_else(|err| panic!("case {:?} must be a legal hook: {err}", case.name));
        let mut expected = case.expect_codes.clone();
        expected.sort();
        assert_eq!(
            codes(&report),
            expected,
            "case {:?} ({}) produced unexpected diagnostics: {:?}",
            case.name,
            case.hook,
            report
                .diagnostics
                .iter()
                .map(|diagnostic| format!("{} {}", diagnostic.code, diagnostic.message))
                .collect::<Vec<_>>()
        );
        for substring in &case.forbidden_message_substrings {
            for diagnostic in &report.diagnostics {
                let hay = format!(
                    "{} {}",
                    diagnostic.message,
                    diagnostic.explanation.clone().unwrap_or_default()
                );
                assert!(
                    !hay.contains(substring.as_str()),
                    "case {:?} must not suggest {substring:?}: {}",
                    case.name,
                    hay
                );
            }
        }
    }
}

#[test]
fn lint_corpus_yaml_scalar_advisories() {
    let corpus = load_corpus();
    for case in &corpus.yaml_scalar_cases {
        let diagnostics = lint_yaml_ambiguous_scalars(&case.yaml);
        let mut actual: Vec<String> = diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code.to_string())
            .collect();
        actual.sort();
        actual.dedup();
        let mut expected = case.expect_codes.clone();
        expected.sort();
        expected.dedup();
        assert_eq!(
            actual,
            expected,
            "case {:?} ({:?}) produced unexpected diagnostics: {:?}",
            case.name,
            case.yaml,
            diagnostics
                .iter()
                .map(|diagnostic| diagnostic.message.clone())
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn lint_corpus_semantic_validation_rejections() {
    let corpus = load_corpus();
    for case in &corpus.invalid_cases {
        match lint_hook(Profile::EvmStrict, Gate::Hook, &case.hook_name, &case.hook) {
            Err(err) => assert!(
                err.to_string().contains(&case.message_contains),
                "case {:?}: unexpected error {err}",
                case.name
            ),
            Ok(report) => panic!(
                "case {:?} must be rejected by semantic validation, got {:?}",
                case.name,
                codes(&report)
            ),
        }
    }
}

#[test]
fn diagnostic_spans_point_at_real_source_fragments() {
    let report = lint_hook(Profile::EvmStrict, Gate::Hook, "DUP", "pay.cmp  &  pay.cmp").unwrap();
    let duplicate = report
        .diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == "UVP-L001")
        .expect("duplicate-term must fire");
    let condition = "pay.cmp  &  pay.cmp";
    let primary = duplicate.primary_span.expect("span must be present");
    assert_eq!(&condition[primary.start_byte..primary.end_byte], "pay.cmp");
    assert_eq!(duplicate.related_spans.len(), 1);
    let related = duplicate.related_spans[0].span;
    assert_eq!(&condition[related.start_byte..related.end_byte], "pay.cmp");
    assert!(related.start_byte > primary.end_byte);

    let report = lint_hook(
        Profile::EvmStrict,
        Gate::Hook,
        "ABS",
        "pay.cmp & (pay.cmp | refund.cmp)",
    )
    .unwrap();
    let absorption = report
        .diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == "UVP-L003")
        .expect("absorption must fire");
    let condition = "pay.cmp & (pay.cmp | refund.cmp)";
    let primary = absorption.primary_span.expect("span must be present");
    assert_eq!(
        &condition[primary.start_byte..primary.end_byte],
        "pay.cmp | refund.cmp"
    );
}

#[test]
fn excessive_boolean_depth_is_reported() {
    let mut condition = String::from("a.cmp");
    for _ in 0..(MAX_LINT_BOOLEAN_DEPTH + 1) {
        condition = format!("({condition} & b.cmp)");
    }
    let report = lint_hook(Profile::EvmStrict, Gate::Hook, "DEEP", &condition).unwrap();
    assert!(
        report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "UVP-L006"),
        "depth {} must exceed the budget: {:?}",
        MAX_LINT_BOOLEAN_DEPTH + 1,
        codes(&report)
    );

    let mut condition = String::from("a.cmp");
    for _ in 0..MAX_LINT_BOOLEAN_DEPTH {
        condition = format!("({condition} & b.cmp)");
    }
    let report = lint_hook(Profile::EvmStrict, Gate::Hook, "DEEP", &condition).unwrap();
    assert!(
        !report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "UVP-L006"),
        "depth exactly at the budget must stay silent: {:?}",
        codes(&report)
    );
}

#[test]
fn excessive_operand_count_is_reported() {
    let operands = (0..(MAX_LINT_BOOLEAN_OPERANDS + 1))
        .map(|index| format!("s{index}.cmp"))
        .collect::<Vec<_>>()
        .join(" & ");
    let report = lint_hook(Profile::EvmStrict, Gate::Hook, "WIDE", &operands).unwrap();
    assert!(
        report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "UVP-L007"),
        "{}/{} operands must exceed the budget: {:?}",
        MAX_LINT_BOOLEAN_OPERANDS + 1,
        MAX_LINT_BOOLEAN_OPERANDS,
        codes(&report)
    );
}

#[test]
fn lint_hook_json_envelope_shape() {
    let envelope =
        lint_hook_json(r#"{"profile": "evm_strict", "hookName": "DUP", "hook": "a.cmp & a.cmp"}"#);
    let value: Value = serde_json::from_str(&envelope).unwrap();
    assert_eq!(value["ok"], Value::Bool(true));
    let diagnostic = &value["value"]["diagnostics"][0];
    assert_eq!(diagnostic["code"], Value::String("UVP-L001".to_string()));
    assert_eq!(diagnostic["severity"], Value::String("warning".to_string()));
    assert_eq!(
        diagnostic["category"],
        Value::String("redundancy".to_string())
    );
    assert_eq!(diagnostic["hookName"], Value::String("DUP".to_string()));
    assert!(diagnostic["primarySpan"]["startByte"].is_u64());
    assert_eq!(
        diagnostic["proof"]["kind"],
        Value::String("duplicate_term".to_string())
    );

    let envelope = lint_hook_json(r#"{"hookName": "TAUT", "hook": "a.cmp | ~a.cmp"}"#);
    let value: Value = serde_json::from_str(&envelope).unwrap();
    assert_eq!(value["ok"], Value::Bool(false));
    assert!(value["value"].is_null());
}

#[test]
fn ready_implies_soundness_spot_checks() {
    use uvp_hook_dsl::ready_implies;
    use uvp_hook_dsl::ProofResult::{Proven, Unknown};

    let signal = |name: &str| Expr::Signal(name.to_string());
    let a = signal("a.cmp");
    let b = signal("b.cmp");

    assert!(matches!(
        ready_implies(&Expr::And(vec![a.clone(), b.clone()]), &a),
        Proven(_)
    ));
    assert!(matches!(
        ready_implies(&a, &Expr::And(vec![a.clone(), b.clone()])),
        Unknown
    ));
    assert!(matches!(
        ready_implies(&a, &Expr::Or(vec![a.clone(), b.clone()])),
        Proven(_)
    ));
    assert!(matches!(
        ready_implies(&Expr::Or(vec![a.clone(), b.clone()]), &a),
        Unknown
    ));
    let delay = |expr: Expr, seconds: i64| Expr::Delay {
        expr: Box::new(expr),
        raw_duration: format!("{seconds}s"),
        duration_seconds: seconds,
    };
    assert!(matches!(
        ready_implies(&delay(a.clone(), 10), &delay(a.clone(), 5)),
        Proven(uvp_hook_dsl::ProofReason::DelayDominance)
    ));
    assert!(matches!(
        ready_implies(&delay(a.clone(), 5), &delay(a.clone(), 10)),
        Unknown
    ));
    assert!(matches!(
        ready_implies(&delay(a.clone(), 10), &a),
        Proven(_)
    ));
    assert!(matches!(ready_implies(&a, &delay(a.clone(), 10)), Unknown));
    assert!(matches!(ready_implies(&a, &b), Unknown));
}

#[test]
fn spanned_tree_matches_parser_side_table() {
    for hook in [
        "a.cmp",
        "a.cmp & ~b.cmp",
        "(a.cmp +10s) & (b.cmp | c.cmp)",
        "~a.cmp & (b.cmp & c.cmp)",
    ] {
        let (hook_expr, spans) =
            uvp_hook_dsl::parse_hook_expr_with_spans(hook).expect("hook must parse");
        let count = count_nodes(&hook_expr.condition);
        assert_eq!(
            spans.len(),
            count,
            "span side table must have one entry per AST node for {hook}"
        );
        let tree = SpannedExpr::build(&hook_expr.condition, &spans);
        assert_span_nesting(&tree, hook);
    }
}

fn count_nodes(expr: &Expr) -> usize {
    match expr {
        Expr::Signal(_) => 1,
        Expr::Not(inner) => 1 + count_nodes(inner),
        Expr::And(terms) | Expr::Or(terms) => 1 + terms.iter().map(count_nodes).sum::<usize>(),
        Expr::Delay { expr: inner, .. } => 1 + count_nodes(inner),
    }
}

fn assert_span_nesting(node: &SpannedExpr, hook: &str) {
    for child in &node.children {
        assert!(
            child.span.start_byte >= node.span.start_byte
                && child.span.end_byte <= node.span.end_byte,
            "child span {:?} must nest inside parent span {:?} for {hook}",
            child.span,
            node.span
        );
        assert_span_nesting(child, hook);
    }
}

#[test]
fn random_expressions_never_panic_in_lint() {
    let mut rng = Lcg::new(0x2026_0909);
    for iteration in 0..2000 {
        let hook = generate_random_hook(&mut rng);
        let result = std::panic::catch_unwind(|| {
            lint_hook(
                Profile::EvmStrict,
                Gate::Hook,
                &format!("R{iteration}"),
                &hook,
            )
        });
        assert!(
            result.is_ok(),
            "lint must never panic on generated hook {hook:?} (iteration {iteration})"
        );
    }
}

struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Lcg(seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407))
    }
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 16
    }
    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound.max(1)
    }
}

fn generate_random_hook(rng: &mut Lcg) -> String {
    let signal_count = 1 + rng.below(4) as usize;
    let signal = |index: usize| format!("s{index}.cmp");
    let mut operands = Vec::new();
    for index in 0..signal_count {
        let name = signal(index);
        operands.push(match rng.below(6) {
            0 => name,
            1 => name,
            2 => format!("~{name}"),
            3 => format!("({name} +{}s)", 1 + rng.below(30)),
            4 => format!("({name} +{}s)", 1 + rng.below(30)),
            _ => format!("({name} | t{index}.cmp)"),
        });
    }
    operands[0] = match rng.below(2) {
        0 => signal(0),
        _ => format!("({} +{}s)", signal(0), 1 + rng.below(30)),
    };
    if rng.below(2) == 0 {
        operands.join(" & ")
    } else {
        operands
            .iter()
            .map(|operand| {
                if operand.starts_with('~') {
                    format!("({operand} & {})", signal(0))
                } else {
                    operand.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" | ")
    }
}

#[test]
fn lint_gate_filter_accepts_admission_forms() {
    let filter_request =
        r#"{"profile":"cloud_compat","gate":"filter","hookName":"ADMIT","hook":"~(cancel.cmp +14d)"}"#;
    let envelope = lint_hook_json(filter_request);
    assert!(envelope.contains("\"ok\":true"), "{envelope}");

    let hook_request =
        r#"{"profile":"cloud_compat","gate":"hook","hookName":"ADMIT","hook":"~(cancel.cmp +14d)"}"#;
    let envelope = lint_hook_json(hook_request);
    assert!(envelope.contains("\"ok\":false"), "{envelope}");
}

#[test]
fn yaml_ambiguous_scalars_catch_sequence_first_fields_and_flow_collections() {
    let yaml = "\
stages:
  - name: yes
  - name: 010
  - name: \"yes\"
  - name: '010'
  - name: main # yes 010
  # - name: on
  - {name: yes, trigger: on}
  - {name: \"yes\", code: '010'}
  sendSignals: [{name: 010}, {name: \"no\"}]
";
    let diagnostics = lint_yaml_ambiguous_scalars(yaml);
    let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(
        diagnostics.len(),
        5,
        "expected exactly 5 UVP-L030 findings (seq yes, seq 010, flow yes, flow on, nested flow 010), got: {messages:?}"
    );
    assert!(diagnostics.iter().all(|d| d.code == "UVP-L030"));
    assert!(messages
        .iter()
        .any(|m| m.contains("`yes`") && m.contains("line 2")));
    assert!(messages
        .iter()
        .any(|m| m.contains("`010`") && m.contains("line 3")));
    assert!(messages
        .iter()
        .any(|m| m.contains("`yes`") && m.contains("line 8")));
    assert!(messages
        .iter()
        .any(|m| m.contains("`on`") && m.contains("line 8")));
    assert!(messages
        .iter()
        .any(|m| m.contains("`010`") && m.contains("line 10")));
}

#[test]
fn yaml_ambiguous_scalars_checks_keys_multiline_flow_octal_and_sequence_block_scalars() {
    let yaml = "\
receiveSignals:
  on: order.created
  mode: 0o755
items: [
  yes,
  {a: 012},
]
notes:
  - |
    yes
    on
";
    let diagnostics = lint_yaml_ambiguous_scalars(yaml);
    let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(
        diagnostics.len(),
        4,
        "expected 4 findings (key on, octal 0o755, multiline yes, nested 012) and zero from `- |` block body, got: {messages:?}"
    );
    assert!(messages
        .iter()
        .any(|m| m.contains("`on`") && m.contains("line 2")));
    assert!(messages
        .iter()
        .any(|m| m.contains("`0o755`") && m.contains("line 3")));
    assert!(messages
        .iter()
        .any(|m| m.contains("`yes`") && m.contains("line 5")));
    assert!(messages
        .iter()
        .any(|m| m.contains("`012`") && m.contains("line 6")));
}

#[test]
fn yaml_ambiguous_scalars_handles_adjacent_flow_mappings_on_one_line() {
    let yaml = "items: [\n  {a: yes}, {b: no}\n]\n";
    let diagnostics = lint_yaml_ambiguous_scalars(yaml);
    let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(
        diagnostics.len(),
        2,
        "expected both `yes` and `no` from adjacent flow mappings, got: {messages:?}"
    );
    assert!(messages
        .iter()
        .any(|m| m.contains("`yes`") && m.contains("line 2")));
    assert!(messages
        .iter()
        .any(|m| m.contains("`no`") && m.contains("line 2")));
}

#[test]
fn yaml_ambiguous_scalars_checks_single_item_line_inside_multiline_flow_collection() {
    let yaml = "config: {\n  flag: yes\n}\n";
    let diagnostics = lint_yaml_ambiguous_scalars(yaml);
    let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(
        diagnostics.len(),
        1,
        "expected `yes` on single-item multiline flow line, got: {messages:?}"
    );
    assert!(messages
        .iter()
        .any(|m| m.contains("`yes`") && m.contains("line 2")));
}
