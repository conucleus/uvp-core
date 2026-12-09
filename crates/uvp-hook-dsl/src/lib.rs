//! uvp-hook-dsl：hook DSL 的解析、规范化、依赖提取与求值。
//! crate 根只保留语义词汇（Profile/错误通道/版本常量）、JSON 信封入口
//! 与公共导出；生产逻辑见 `parser/`、`ast/`、`dependency/`、`evaluation/`
//! 与 `lint.rs`。

use serde::{Deserialize, Serialize};
use thiserror::Error;

mod ast;
mod dependency;
mod evaluation;
mod parser;

pub mod lint;
pub mod rpn;

pub use lint::{
    contradicts, header_source_diagnostic, lint_hook, lint_hook_in_stage, lint_hook_with_condition,
    lint_yaml_ambiguous_scalars, ready_implies, same_expr, semantic_fingerprint, Category,
    HookLintResult, LintDiagnostic, LintError, LintProof, LintReport, ProofReason, ProofResult,
    RelatedSpan, Severity, Span, SpannedExpr, MAX_LINT_BOOLEAN_DEPTH, MAX_LINT_BOOLEAN_OPERANDS,
    MAX_LINT_NODES, MAX_PAIRWISE_HOOKS,
};

pub use ast::{valid_signal_identity, Compatibility, Expr, HookExpr};
pub use dependency::{Dependency, DependencyKind};
pub use evaluation::{
    decode_compiled_hook, eval_compiled_hook, DecodedCompiledHook, EvalCompiledHookOutput,
    EvalCompiledHookRequest, EvalState, HookEval, SignalFact,
};
pub use parser::{parse_hook, parse_hook_expr_with_spans, ParseHookOutput, ParseHookRequest};
pub use rpn::{
    evaluate_dock_window, evaluate_dock_window_request, evaluate_dock_window_wire_json,
    evaluate_rpn_rule, evaluate_rpn_rule_request, evaluate_rpn_rule_wire_json, EvaluatedAstNode,
    RpnError, RpnErrorPayload, RpnEvalRequest, RpnEvalResult, RpnInstruction, RpnSignalFact,
    MAX_HOOK_DELAY_SECONDS, MAX_INSTRUCTION_DEPTH,
};

#[cfg(test)]
mod tests;

#[cfg(test)]
use parser::duration_to_seconds;
#[cfg(test)]
use serde_json::Value;

pub const CORE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const SEMANTIC_VERSION: &str = "uvp.semantic.v1";
pub const CLOUD_AST_SCHEMA_VERSION: &str = "uvp.cloudAst.v1";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Profile {
    #[default]
    EvmStrict,
    CloudCompat,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gate {
    #[default]
    Hook,
    Filter,
}

#[derive(Debug, Error)]
pub enum HookError {
    #[error("{0}")]
    Message(String),
}

type Result<T> = std::result::Result<T, HookError>;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Envelope<T: Serialize> {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Vec<Diagnostic>>,
}

#[derive(Debug, Serialize)]
pub struct Diagnostic {
    pub message: String,
}

pub fn parse_hook_json(input: &str) -> String {
    let result = serde_json::from_str::<ParseHookRequest>(input)
        .map_err(|err| HookError::Message(format!("invalid parse hook request: {err}")))
        .and_then(parse_hook);
    envelope_json(result)
}

pub fn eval_compiled_hook_json(input: &str) -> String {
    let result = serde_json::from_str::<EvalCompiledHookRequest>(input)
        .map_err(|err| HookError::Message(format!("invalid eval compiled hook request: {err}")))
        .and_then(eval_compiled_hook);
    envelope_json(result)
}

pub fn lint_hook_json(input: &str) -> String {
    let result = serde_json::from_str::<ParseHookRequest>(input)
        .map_err(|err| HookError::Message(format!("invalid lint hook request: {err}")))
        .and_then(|req| {
            lint_hook(req.profile, req.gate, &req.hook_name, &req.hook)
                .map_err(|err| HookError::Message(err.to_string()))
        });
    envelope_json(result)
}

fn envelope_json<T: Serialize>(result: Result<T>) -> String {
    let envelope = match result {
        Ok(value) => Envelope {
            ok: true,
            value: Some(value),
            diagnostics: None,
        },
        Err(err) => Envelope::<T> {
            ok: false,
            value: None,
            diagnostics: Some(vec![Diagnostic {
                message: err.to_string(),
            }]),
        },
    };
    serde_json::to_string(&envelope).unwrap_or_else(|err| {
        serde_json::json!({
            "ok": false,
            "infrastructure": true,
            "diagnostics": [
                { "message": format!("uvp-core response envelope serialization failed: {err}") }
            ]
        })
        .to_string()
    })
}
