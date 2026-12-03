//! RPN → AST 逐节点四态求值器：链上 Hook / Admission / Dock Window 指令序列的
//! 单一语义权威，与 `evaluation` 模块、`UVPHookEvaluator.sol` 和
//! `UVPInstructionValidator.sol` 共守四态、锚点、延时与衰减否决语义。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::evaluation::EvalState;
use crate::parser::{MAX_DELAY_SECONDS, MAX_PARSE_DEPTH};
use crate::{CORE_VERSION, SEMANTIC_VERSION};

pub const MAX_HOOK_DELAY_SECONDS: u64 = MAX_DELAY_SECONDS as u64;
pub const MAX_INSTRUCTION_DEPTH: usize = MAX_PARSE_DEPTH;

mod u64_decimal {
    use serde::{de, Deserializer, Serializer};

    pub fn serialize<S>(value: &u64, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<u64, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = <String as serde::Deserialize>::deserialize(deserializer)?;
        parse_u64_decimal(&raw).map_err(de::Error::custom)
    }

    pub(super) fn parse_u64_decimal(raw: &str) -> Result<u64, String> {
        if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "expected unsigned decimal integer string, got {raw:?}"
            ));
        }
        raw.parse::<u64>()
            .map_err(|err| format!("invalid u64 decimal string {raw:?}: {err}"))
    }
}

mod opt_u64_decimal {
    use serde::{de, Deserialize, Deserializer, Serializer};

    use super::u64_decimal::parse_u64_decimal;

    pub fn serialize<S>(value: &Option<u64>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match value {
            Some(v) => serializer.serialize_str(&v.to_string()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = Option::<String>::deserialize(deserializer)?;
        match raw {
            Some(text) => parse_u64_decimal(&text)
                .map(Some)
                .map_err(de::Error::custom),
            None => Ok(None),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RpnError {
    #[error("invalid RPN evaluation request JSON: {0}")]
    InvalidRequestJson(String),
    #[error("instruction list must not be empty")]
    EmptyInstructions,
    #[error("{field} must be a non-empty trimmed identifier, got {value:?}")]
    InvalidSignalIdentity { field: &'static str, value: String },
    #[error("sourceId must not be zero bytes32")]
    ZeroSourceId,
    #[error("signalId must not be zero bytes32")]
    ZeroSignalId,
    #[error("signal fact ({source_id}, {signal_id}) submittedAt must be greater than zero")]
    ZeroSignalTimestamp {
        source_id: String,
        signal_id: String,
    },
    #[error("{op} requires {required} stack operand(s), found {available}")]
    StackUnderflow {
        op: &'static str,
        required: usize,
        available: usize,
    },
    #[error("RPN evaluation must leave exactly 1 root expression on the stack, found {depth}")]
    InvalidFinalStackDepth { depth: usize },
    #[error("{op} arity must be at least 2, got {arity}")]
    InvalidArity { op: &'static str, arity: u16 },
    #[error("NOT operand must be a bare SIGNAL or a DELAY expression")]
    InvalidNotOperand,
    #[error("DELAY delaySeconds must be greater than zero")]
    DelayZero,
    #[error("DELAY delaySeconds {delay_seconds} exceeds maximum {max_delay_seconds}s (30d)")]
    DelayTooLong {
        delay_seconds: u64,
        max_delay_seconds: u64,
    },
    #[error("DELAY operand must contain a positive signal anchor")]
    DelayUnanchored,
    #[error("each OR branch inside a DELAY operand must contain a positive signal anchor")]
    DelayUnanchoredOrBranch,
    #[error("nested DELAY inside another DELAY operand is forbidden")]
    NestedDelay,
    #[error("RPN instruction tree depth {depth} exceeds maximum {max_depth}")]
    MaxDepthExceeded { depth: usize, max_depth: usize },
    #[error("DELAY timestamp overflow: anchor {anchor_at} + {delay_seconds}s exceeds u64::MAX")]
    DelayOverflow { anchor_at: u64, delay_seconds: u64 },
}

impl RpnError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidRequestJson(_) => "INVALID_REQUEST_JSON",
            Self::EmptyInstructions => "EMPTY_INSTRUCTIONS",
            Self::InvalidSignalIdentity { .. } => "INVALID_SIGNAL_IDENTITY",
            Self::ZeroSourceId => "ZERO_SOURCE_ID",
            Self::ZeroSignalId => "ZERO_SIGNAL_ID",
            Self::ZeroSignalTimestamp { .. } => "ZERO_SIGNAL_TIMESTAMP",
            Self::StackUnderflow { .. } => "STACK_UNDERFLOW",
            Self::InvalidFinalStackDepth { .. } => "INVALID_FINAL_STACK_DEPTH",
            Self::InvalidArity { .. } => "INVALID_ARITY",
            Self::InvalidNotOperand => "INVALID_NOT_OPERAND",
            Self::DelayZero => "DELAY_ZERO",
            Self::DelayTooLong { .. } => "DELAY_TOO_LONG",
            Self::DelayUnanchored => "DELAY_UNANCHORED",
            Self::DelayUnanchoredOrBranch => "DELAY_UNANCHORED_OR_BRANCH",
            Self::NestedDelay => "NESTED_DELAY",
            Self::MaxDepthExceeded { .. } => "MAX_DEPTH_EXCEEDED",
            Self::DelayOverflow { .. } => "DELAY_OVERFLOW",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpnErrorPayload {
    pub code: String,
    pub message: String,
}

impl From<&RpnError> for RpnErrorPayload {
    fn from(err: &RpnError) -> Self {
        Self {
            code: err.code().to_string(),
            message: err.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "UPPERCASE", deny_unknown_fields)]
pub enum RpnInstruction {
    Signal {
        #[serde(rename = "sourceId")]
        source_id: String,
        #[serde(rename = "signalId")]
        signal_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            rename = "signalName"
        )]
        signal_name: Option<String>,
    },
    Not,
    And {
        arity: u16,
    },
    Or {
        arity: u16,
    },
    Delay {
        #[serde(rename = "delaySeconds", with = "u64_decimal")]
        delay_seconds: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct RpnSignalFact {
    pub source_id: String,
    pub signal_id: String,
    #[serde(with = "u64_decimal")]
    pub submitted_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct RpnEvalRequest {
    pub instructions: Vec<RpnInstruction>,
    #[serde(default)]
    pub signals: Vec<RpnSignalFact>,
    #[serde(with = "u64_decimal")]
    pub now: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EvaluatedAstNode {
    #[serde(rename_all = "camelCase")]
    Signal {
        source_id: String,
        signal_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal_name: Option<String>,
        state: EvalState,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_u64_decimal"
        )]
        ready_at: Option<u64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_u64_decimal"
        )]
        expires_at: Option<u64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_u64_decimal"
        )]
        anchor_at: Option<u64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_u64_decimal"
        )]
        submitted_at: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Not {
        state: EvalState,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_u64_decimal"
        )]
        ready_at: Option<u64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_u64_decimal"
        )]
        expires_at: Option<u64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_u64_decimal"
        )]
        anchor_at: Option<u64>,
        expr: Box<EvaluatedAstNode>,
    },
    #[serde(rename_all = "camelCase")]
    And {
        state: EvalState,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_u64_decimal"
        )]
        ready_at: Option<u64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_u64_decimal"
        )]
        expires_at: Option<u64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_u64_decimal"
        )]
        anchor_at: Option<u64>,
        terms: Vec<EvaluatedAstNode>,
    },
    #[serde(rename_all = "camelCase")]
    Or {
        state: EvalState,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_u64_decimal"
        )]
        ready_at: Option<u64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_u64_decimal"
        )]
        expires_at: Option<u64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_u64_decimal"
        )]
        anchor_at: Option<u64>,
        terms: Vec<EvaluatedAstNode>,
    },
    #[serde(rename_all = "camelCase")]
    Delay {
        #[serde(with = "u64_decimal")]
        delay_seconds: u64,
        state: EvalState,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_u64_decimal"
        )]
        ready_at: Option<u64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_u64_decimal"
        )]
        expires_at: Option<u64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_u64_decimal"
        )]
        anchor_at: Option<u64>,
        expr: Box<EvaluatedAstNode>,
    },
}

impl EvaluatedAstNode {
    pub const fn state(&self) -> EvalState {
        match self {
            Self::Signal { state, .. }
            | Self::Not { state, .. }
            | Self::And { state, .. }
            | Self::Or { state, .. }
            | Self::Delay { state, .. } => *state,
        }
    }

    pub const fn ready_at(&self) -> Option<u64> {
        match self {
            Self::Signal { ready_at, .. }
            | Self::Not { ready_at, .. }
            | Self::And { ready_at, .. }
            | Self::Or { ready_at, .. }
            | Self::Delay { ready_at, .. } => *ready_at,
        }
    }

    pub const fn expires_at(&self) -> Option<u64> {
        match self {
            Self::Signal { expires_at, .. }
            | Self::Not { expires_at, .. }
            | Self::And { expires_at, .. }
            | Self::Or { expires_at, .. }
            | Self::Delay { expires_at, .. } => *expires_at,
        }
    }

    pub const fn anchor_at(&self) -> Option<u64> {
        match self {
            Self::Signal { anchor_at, .. }
            | Self::Not { anchor_at, .. }
            | Self::And { anchor_at, .. }
            | Self::Or { anchor_at, .. }
            | Self::Delay { anchor_at, .. } => *anchor_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpnEvalResult {
    pub uvp_core_version: String,
    pub semantic_version: String,
    pub state: EvalState,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "opt_u64_decimal"
    )]
    pub ready_at: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "opt_u64_decimal"
    )]
    pub expires_at: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "opt_u64_decimal"
    )]
    pub anchor_at: Option<u64>,
    pub ast: EvaluatedAstNode,
}

enum RpnAstNode {
    Signal {
        source_id: String,
        signal_id: String,
        source: Option<String>,
        signal_name: Option<String>,
    },
    Not(Box<RpnAstNode>),
    And(Vec<RpnAstNode>),
    Or(Vec<RpnAstNode>),
    Delay {
        delay_seconds: u64,
        expr: Box<RpnAstNode>,
    },
}

struct StackFrame {
    node: RpnAstNode,
    is_bare_signal: bool,
    is_delay_result: bool,
    has_delay_inside: bool,
    has_pos_anchor: bool,
    has_unanchored_or_inside: bool,
    depth: usize,
}

pub fn evaluate_rpn_rule(
    instructions: &[RpnInstruction],
    signals: &[RpnSignalFact],
    now: u64,
) -> std::result::Result<RpnEvalResult, RpnError> {
    let root = decode_rpn_to_ast(instructions)?;
    let fact_map = build_fact_map(signals)?;
    let ast = eval_node(&root, &fact_map, now)?;
    Ok(RpnEvalResult {
        uvp_core_version: CORE_VERSION.to_string(),
        semantic_version: SEMANTIC_VERSION.to_string(),
        state: ast.state(),
        ready_at: ast.ready_at(),
        expires_at: ast.expires_at(),
        anchor_at: ast.anchor_at(),
        ast,
    })
}

pub fn evaluate_rpn_rule_request(
    request: &RpnEvalRequest,
) -> std::result::Result<RpnEvalResult, RpnError> {
    evaluate_rpn_rule(&request.instructions, &request.signals, request.now)
}

pub fn evaluate_rpn_rule_wire_json(input_json: &str) -> std::result::Result<String, String> {
    let result = serde_json::from_str::<RpnEvalRequest>(input_json)
        .map_err(|err| RpnError::InvalidRequestJson(err.to_string()))
        .and_then(|req| evaluate_rpn_rule_request(&req));
    match result {
        Ok(output) => serde_json::to_string(&output).map_err(|err| {
            let payload = RpnErrorPayload {
                code: "SERIALIZATION_ERROR".to_string(),
                message: err.to_string(),
            };
            serde_json::to_string(&payload).unwrap_or_else(|_| {
                "{\"code\":\"SERIALIZATION_ERROR\",\"message\":\"failed to serialize result\"}"
                    .to_string()
            })
        }),
        Err(err) => {
            let payload = RpnErrorPayload::from(&err);
            Err(serde_json::to_string(&payload).unwrap_or_else(|_| {
                format!(
                    "{{\"code\":\"{}\",\"message\":\"failed to serialize error\"}}",
                    err.code()
                )
            }))
        }
    }
}

fn validate_signal_identity(source_id: &str, signal_id: &str) -> std::result::Result<(), RpnError> {
    if source_id.is_empty() || source_id != source_id.trim() {
        return Err(RpnError::InvalidSignalIdentity {
            field: "sourceId",
            value: source_id.to_string(),
        });
    }
    if is_zero_bytes32(source_id) {
        return Err(RpnError::ZeroSourceId);
    }
    if signal_id.is_empty() || signal_id != signal_id.trim() {
        return Err(RpnError::InvalidSignalIdentity {
            field: "signalId",
            value: signal_id.to_string(),
        });
    }
    if is_zero_bytes32(signal_id) {
        return Err(RpnError::ZeroSignalId);
    }
    Ok(())
}

fn is_zero_bytes32(value: &str) -> bool {
    let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|b| b == b'0')
}

fn normalized_key(source_id: &str, signal_id: &str) -> (String, String) {
    (
        source_id.to_ascii_lowercase(),
        signal_id.to_ascii_lowercase(),
    )
}

fn build_fact_map(
    signals: &[RpnSignalFact],
) -> std::result::Result<BTreeMap<(String, String), u64>, RpnError> {
    let mut map = BTreeMap::new();
    for fact in signals {
        validate_signal_identity(&fact.source_id, &fact.signal_id)?;
        if fact.submitted_at == 0 {
            return Err(RpnError::ZeroSignalTimestamp {
                source_id: fact.source_id.clone(),
                signal_id: fact.signal_id.clone(),
            });
        }
        let key = normalized_key(&fact.source_id, &fact.signal_id);
        map.entry(key)
            .and_modify(|existing: &mut u64| {
                if fact.submitted_at < *existing {
                    *existing = fact.submitted_at;
                }
            })
            .or_insert(fact.submitted_at);
    }
    Ok(map)
}

fn decode_rpn_to_ast(instructions: &[RpnInstruction]) -> std::result::Result<RpnAstNode, RpnError> {
    if instructions.is_empty() {
        return Err(RpnError::EmptyInstructions);
    }
    let mut stack: Vec<StackFrame> = Vec::with_capacity(instructions.len());
    for instruction in instructions {
        match instruction {
            RpnInstruction::Signal {
                source_id,
                signal_id,
                source,
                signal_name,
            } => {
                validate_signal_identity(source_id, signal_id)?;
                stack.push(StackFrame {
                    node: RpnAstNode::Signal {
                        source_id: source_id.clone(),
                        signal_id: signal_id.clone(),
                        source: source.clone(),
                        signal_name: signal_name.clone(),
                    },
                    is_bare_signal: true,
                    is_delay_result: false,
                    has_delay_inside: false,
                    has_pos_anchor: true,
                    has_unanchored_or_inside: false,
                    depth: 0,
                });
            }
            RpnInstruction::Not => {
                let Some(operand) = stack.pop() else {
                    return Err(RpnError::StackUnderflow {
                        op: "NOT",
                        required: 1,
                        available: 0,
                    });
                };
                if !operand.is_bare_signal && !operand.is_delay_result {
                    return Err(RpnError::InvalidNotOperand);
                }
                let depth = operand.depth + 1;
                if depth > MAX_INSTRUCTION_DEPTH {
                    return Err(RpnError::MaxDepthExceeded {
                        depth,
                        max_depth: MAX_INSTRUCTION_DEPTH,
                    });
                }
                stack.push(StackFrame {
                    node: RpnAstNode::Not(Box::new(operand.node)),
                    is_bare_signal: false,
                    is_delay_result: false,
                    has_delay_inside: operand.has_delay_inside,
                    has_pos_anchor: false,
                    has_unanchored_or_inside: operand.has_unanchored_or_inside,
                    depth,
                });
            }
            RpnInstruction::Delay { delay_seconds } => {
                let Some(operand) = stack.pop() else {
                    return Err(RpnError::StackUnderflow {
                        op: "DELAY",
                        required: 1,
                        available: 0,
                    });
                };
                if *delay_seconds == 0 {
                    return Err(RpnError::DelayZero);
                }
                if *delay_seconds > MAX_HOOK_DELAY_SECONDS {
                    return Err(RpnError::DelayTooLong {
                        delay_seconds: *delay_seconds,
                        max_delay_seconds: MAX_HOOK_DELAY_SECONDS,
                    });
                }
                if operand.has_unanchored_or_inside {
                    return Err(RpnError::DelayUnanchoredOrBranch);
                }
                if !operand.has_pos_anchor {
                    return Err(RpnError::DelayUnanchored);
                }
                if operand.has_delay_inside {
                    return Err(RpnError::NestedDelay);
                }
                let depth = operand.depth + 1;
                if depth > MAX_INSTRUCTION_DEPTH {
                    return Err(RpnError::MaxDepthExceeded {
                        depth,
                        max_depth: MAX_INSTRUCTION_DEPTH,
                    });
                }
                stack.push(StackFrame {
                    node: RpnAstNode::Delay {
                        delay_seconds: *delay_seconds,
                        expr: Box::new(operand.node),
                    },
                    is_bare_signal: false,
                    is_delay_result: true,
                    has_delay_inside: true,
                    has_pos_anchor: true,
                    has_unanchored_or_inside: false,
                    depth,
                });
            }
            RpnInstruction::And { arity } | RpnInstruction::Or { arity } => {
                let is_or = matches!(instruction, RpnInstruction::Or { .. });
                let op_name = if is_or { "OR" } else { "AND" };
                if *arity < 2 {
                    return Err(RpnError::InvalidArity {
                        op: op_name,
                        arity: *arity,
                    });
                }
                let count = usize::from(*arity);
                if stack.len() < count {
                    return Err(RpnError::StackUnderflow {
                        op: op_name,
                        required: count,
                        available: stack.len(),
                    });
                }
                let frames = stack.split_off(stack.len() - count);
                let mut has_delay_inside = false;
                let mut any_pos_anchor = false;
                let mut all_pos_anchor = true;
                let mut any_unanchored_or_inside = false;
                let mut max_child_depth = 0usize;
                let mut nodes = Vec::with_capacity(frames.len());
                for frame in frames {
                    has_delay_inside |= frame.has_delay_inside;
                    any_pos_anchor |= frame.has_pos_anchor;
                    all_pos_anchor &= frame.has_pos_anchor;
                    any_unanchored_or_inside |= frame.has_unanchored_or_inside;
                    if frame.depth > max_child_depth {
                        max_child_depth = frame.depth;
                    }
                    nodes.push(frame.node);
                }
                let depth = max_child_depth + 1;
                if depth > MAX_INSTRUCTION_DEPTH {
                    return Err(RpnError::MaxDepthExceeded {
                        depth,
                        max_depth: MAX_INSTRUCTION_DEPTH,
                    });
                }
                let (node, has_pos_anchor, has_unanchored_or_inside) = if is_or {
                    (
                        RpnAstNode::Or(nodes),
                        all_pos_anchor,
                        any_unanchored_or_inside || !all_pos_anchor,
                    )
                } else {
                    (
                        RpnAstNode::And(nodes),
                        any_pos_anchor,
                        any_unanchored_or_inside,
                    )
                };
                stack.push(StackFrame {
                    node,
                    is_bare_signal: false,
                    is_delay_result: false,
                    has_delay_inside,
                    has_pos_anchor,
                    has_unanchored_or_inside,
                    depth,
                });
            }
        }
    }
    if stack.len() != 1 {
        return Err(RpnError::InvalidFinalStackDepth { depth: stack.len() });
    }
    Ok(stack.remove(0).node)
}

fn eval_node(
    node: &RpnAstNode,
    facts: &BTreeMap<(String, String), u64>,
    now: u64,
) -> std::result::Result<EvaluatedAstNode, RpnError> {
    match node {
        RpnAstNode::Signal {
            source_id,
            signal_id,
            source,
            signal_name,
        } => {
            let key = normalized_key(source_id, signal_id);
            if let Some(&submitted_at) = facts.get(&key) {
                Ok(EvaluatedAstNode::Signal {
                    source_id: source_id.clone(),
                    signal_id: signal_id.clone(),
                    source: source.clone(),
                    signal_name: signal_name.clone(),
                    state: EvalState::Ready,
                    ready_at: Some(submitted_at),
                    expires_at: None,
                    anchor_at: Some(submitted_at),
                    submitted_at: Some(submitted_at),
                })
            } else {
                Ok(EvaluatedAstNode::Signal {
                    source_id: source_id.clone(),
                    signal_id: signal_id.clone(),
                    source: source.clone(),
                    signal_name: signal_name.clone(),
                    state: EvalState::NeedsMore,
                    ready_at: None,
                    expires_at: None,
                    anchor_at: None,
                    submitted_at: None,
                })
            }
        }
        RpnAstNode::Not(inner) => {
            let evaluated = eval_node(inner, facts, now)?;
            let (state, expires_at) = match evaluated.state() {
                EvalState::Ready => (EvalState::Impossible, None),
                EvalState::Wait => (EvalState::Ready, evaluated.ready_at()),
                EvalState::Impossible | EvalState::NeedsMore => (EvalState::Ready, None),
            };
            Ok(EvaluatedAstNode::Not {
                state,
                ready_at: None,
                expires_at,
                anchor_at: None,
                expr: Box::new(evaluated),
            })
        }
        RpnAstNode::Delay {
            delay_seconds,
            expr,
        } => {
            let evaluated = eval_node(expr, facts, now)?;
            let (state, ready_at, anchor_at) = match evaluated.state() {
                EvalState::Impossible => (EvalState::Impossible, None, None),
                EvalState::NeedsMore => (EvalState::NeedsMore, None, None),
                EvalState::Wait => return Err(RpnError::NestedDelay),
                EvalState::Ready => match evaluated.anchor_at() {
                    None => (EvalState::NeedsMore, None, None),
                    Some(anchor) => {
                        let due_at =
                            anchor
                                .checked_add(*delay_seconds)
                                .ok_or(RpnError::DelayOverflow {
                                    anchor_at: anchor,
                                    delay_seconds: *delay_seconds,
                                })?;
                        if now >= due_at {
                            (EvalState::Ready, Some(due_at), Some(due_at))
                        } else {
                            (EvalState::Wait, Some(due_at), Some(anchor))
                        }
                    }
                },
            };
            Ok(EvaluatedAstNode::Delay {
                delay_seconds: *delay_seconds,
                state,
                ready_at,
                expires_at: None,
                anchor_at,
                expr: Box::new(evaluated),
            })
        }
        RpnAstNode::And(terms) => {
            let mut evaluated_terms = Vec::with_capacity(terms.len());
            for term in terms {
                evaluated_terms.push(eval_node(term, facts, now)?);
            }

            let mut any_impossible = false;
            let mut any_needs_more = false;
            let mut max_wait_due: Option<u64> = None;
            let mut max_anchor: Option<u64> = None;
            let mut min_expires: Option<u64> = None;

            for term in &evaluated_terms {
                match term.state() {
                    EvalState::Impossible => {
                        any_impossible = true;
                    }
                    EvalState::NeedsMore => {
                        any_needs_more = true;
                    }
                    EvalState::Wait => {
                        if let Some(due) = term.ready_at() {
                            max_wait_due = Some(max_wait_due.map_or(due, |cur| cur.max(due)));
                        }
                        if let Some(anchor) = term.anchor_at() {
                            max_anchor = Some(max_anchor.map_or(anchor, |cur| cur.max(anchor)));
                        }
                    }
                    EvalState::Ready => {
                        if term.expires_at().is_some_and(|exp| exp <= now) {
                            any_impossible = true;
                        }
                        if let Some(anchor) = term.anchor_at() {
                            max_anchor = Some(max_anchor.map_or(anchor, |cur| cur.max(anchor)));
                        }
                        if let Some(exp) = term.expires_at() {
                            min_expires = Some(min_expires.map_or(exp, |cur| cur.min(exp)));
                        }
                    }
                }
            }

            let (state, ready_at, expires_at, anchor_at) = if any_impossible {
                (EvalState::Impossible, None, None, None)
            } else if any_needs_more {
                (EvalState::NeedsMore, None, None, None)
            } else if let Some(wait_due) = max_wait_due {
                (EvalState::Wait, Some(wait_due), None, max_anchor)
            } else {
                (EvalState::Ready, max_anchor, min_expires, max_anchor)
            };

            Ok(EvaluatedAstNode::And {
                state,
                ready_at,
                expires_at,
                anchor_at,
                terms: evaluated_terms,
            })
        }
        RpnAstNode::Or(terms) => {
            let mut evaluated_terms = Vec::with_capacity(terms.len());
            for term in terms {
                evaluated_terms.push(eval_node(term, facts, now)?);
            }

            let mut any_ready = false;
            let mut winning_ready_anchor: Option<u64> = None;
            let mut has_unbounded_ready = false;
            let mut max_ready_expires: Option<u64> = None;
            let mut min_wait_due: Option<u64> = None;
            let mut min_wait_anchor: Option<u64> = None;
            let mut all_impossible = true;

            for term in &evaluated_terms {
                match term.state() {
                    EvalState::Ready => {
                        all_impossible = false;
                        match term.expires_at() {
                            None => has_unbounded_ready = true,
                            Some(exp) => {
                                max_ready_expires =
                                    Some(max_ready_expires.map_or(exp, |cur| cur.max(exp)));
                            }
                        }
                        let candidate_anchor = term.anchor_at();
                        if !any_ready {
                            any_ready = true;
                            winning_ready_anchor = candidate_anchor;
                        } else {
                            let better = match (candidate_anchor, winning_ready_anchor) {
                                (Some(candidate), Some(incumbent)) => candidate < incumbent,
                                (Some(_), None) => true,
                                (None, _) => false,
                            };
                            if better {
                                winning_ready_anchor = candidate_anchor;
                            }
                        }
                    }
                    EvalState::Wait => {
                        all_impossible = false;
                        if let Some(due) = term.ready_at() {
                            min_wait_due = Some(min_wait_due.map_or(due, |cur| cur.min(due)));
                        }
                        if let Some(anchor) = term.anchor_at() {
                            min_wait_anchor =
                                Some(min_wait_anchor.map_or(anchor, |cur| cur.min(anchor)));
                        }
                    }
                    EvalState::NeedsMore => {
                        all_impossible = false;
                    }
                    EvalState::Impossible => {}
                }
            }

            let (state, ready_at, expires_at, anchor_at) = if any_ready {
                let resolved_expires = if has_unbounded_ready {
                    None
                } else {
                    max_ready_expires
                };
                (
                    EvalState::Ready,
                    winning_ready_anchor,
                    resolved_expires,
                    winning_ready_anchor,
                )
            } else if let Some(wait_due) = min_wait_due {
                (EvalState::Wait, Some(wait_due), None, min_wait_anchor)
            } else if all_impossible {
                (EvalState::Impossible, None, None, None)
            } else {
                (EvalState::NeedsMore, None, None, None)
            };

            Ok(EvaluatedAstNode::Or {
                state,
                ready_at,
                expires_at,
                anchor_at,
                terms: evaluated_terms,
            })
        }
    }
}
