//! RPN → AST 逐节点四态求值器：链上 Hook / Admission / Dock Window 指令序列的
//! 单一语义权威，与 `evaluation` 模块、`UVPHookEvaluator.sol` 和
//! `UVPInstructionValidator.sol` 共守四态、锚点、延时与衰减否决语义。

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::evaluation::EvalState;
use crate::parser::{MAX_DELAY_SECONDS, MAX_PARSE_DEPTH};
use crate::CORE_VERSION;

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
    #[error("DELAY delaySeconds {delay_seconds} exceeds maximum {max_delay_seconds}s (1825d)")]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_seq: Option<u32>,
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

    fn eval_value(&self) -> RpnEvalValue<u64> {
        RpnEvalValue {
            state: self.state(),
            ready_at: self.ready_at(),
            expires_at: self.expires_at(),
            anchor_at: self.anchor_at(),
        }
    }
}

pub trait RpnTimestamp: Copy + Ord {
    fn is_positive_delay(self) -> bool;
    fn checked_add_delay(self, delay: Self) -> Option<Self>;
}

impl RpnTimestamp for u64 {
    fn is_positive_delay(self) -> bool {
        self > 0
    }

    fn checked_add_delay(self, delay: Self) -> Option<Self> {
        self.checked_add(delay)
    }
}

impl RpnTimestamp for i64 {
    fn is_positive_delay(self) -> bool {
        self > 0
    }

    fn checked_add_delay(self, delay: Self) -> Option<Self> {
        self.checked_add(delay)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RpnEvalValue<T> {
    pub state: EvalState,
    pub ready_at: Option<T>,
    pub expires_at: Option<T>,
    pub anchor_at: Option<T>,
}

impl<T> RpnEvalValue<T> {
    pub const fn needs_more() -> Self {
        Self {
            state: EvalState::NeedsMore,
            ready_at: None,
            expires_at: None,
            anchor_at: None,
        }
    }

    pub const fn impossible() -> Self {
        Self {
            state: EvalState::Impossible,
            ready_at: None,
            expires_at: None,
            anchor_at: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpnDelayEvalError<T> {
    NonPositiveDelay,
    NestedDelay,
    Unanchored,
    Overflow { anchor_at: T, delay_seconds: T },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpnStackOp<T> {
    Signal { submitted_at: Option<T> },
    Not,
    And { arity: usize },
    Or { arity: usize },
    Delay { delay_seconds: T },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpnStackError<T> {
    StackUnderflow {
        op: &'static str,
        required: usize,
        available: usize,
    },
    InvalidArity {
        op: &'static str,
        arity: usize,
    },
    InvalidFinalStackDepth {
        depth: usize,
    },
    Delay(RpnDelayEvalError<T>),
}

pub fn eval_signal_value<T: Copy>(submitted_at: Option<T>) -> RpnEvalValue<T> {
    match submitted_at {
        Some(ts) => RpnEvalValue {
            state: EvalState::Ready,
            ready_at: Some(ts),
            expires_at: None,
            anchor_at: Some(ts),
        },
        None => RpnEvalValue::needs_more(),
    }
}

pub fn eval_not_value<T: Copy>(inner: RpnEvalValue<T>) -> RpnEvalValue<T> {
    match inner.state {
        EvalState::Ready => RpnEvalValue::impossible(),
        EvalState::Wait => RpnEvalValue {
            state: EvalState::Ready,
            ready_at: None,
            expires_at: inner.ready_at,
            anchor_at: None,
        },
        EvalState::Impossible | EvalState::NeedsMore => RpnEvalValue {
            state: EvalState::Ready,
            ready_at: None,
            expires_at: None,
            anchor_at: None,
        },
    }
}

pub fn eval_delay_value<T: RpnTimestamp>(
    inner: RpnEvalValue<T>,
    delay_seconds: T,
    now: T,
) -> std::result::Result<RpnEvalValue<T>, RpnDelayEvalError<T>> {
    if !delay_seconds.is_positive_delay() {
        return Err(RpnDelayEvalError::NonPositiveDelay);
    }
    match inner.state {
        EvalState::Impossible => Ok(RpnEvalValue::impossible()),
        EvalState::NeedsMore => Ok(RpnEvalValue::needs_more()),
        EvalState::Wait => Err(RpnDelayEvalError::NestedDelay),
        EvalState::Ready => match inner.anchor_at {
            None => Err(RpnDelayEvalError::Unanchored),
            Some(anchor) => {
                let due_at =
                    anchor
                        .checked_add_delay(delay_seconds)
                        .ok_or(RpnDelayEvalError::Overflow {
                            anchor_at: anchor,
                            delay_seconds,
                        })?;
                if now >= due_at {
                    Ok(RpnEvalValue {
                        state: EvalState::Ready,
                        ready_at: Some(due_at),
                        expires_at: None,
                        anchor_at: Some(due_at),
                    })
                } else {
                    Ok(RpnEvalValue {
                        state: EvalState::Wait,
                        ready_at: Some(due_at),
                        expires_at: None,
                        anchor_at: Some(anchor),
                    })
                }
            }
        },
    }
}

pub fn eval_and_values<T: Copy + Ord>(terms: &[RpnEvalValue<T>], now: T) -> RpnEvalValue<T> {
    let mut any_impossible = false;
    let mut any_needs_more = false;
    let mut max_wait_due: Option<T> = None;
    let mut max_anchor: Option<T> = None;
    let mut min_expires: Option<T> = None;

    for term in terms {
        match term.state {
            EvalState::Impossible => {
                any_impossible = true;
            }
            EvalState::NeedsMore => {
                any_needs_more = true;
            }
            EvalState::Wait => {
                if let Some(due) = term.ready_at {
                    max_wait_due = Some(max_wait_due.map_or(due, |cur| cur.max(due)));
                }
                if let Some(anchor) = term.anchor_at {
                    max_anchor = Some(max_anchor.map_or(anchor, |cur| cur.max(anchor)));
                }
            }
            EvalState::Ready => {
                if term.expires_at.is_some_and(|exp| exp <= now) {
                    any_impossible = true;
                }
                if let Some(anchor) = term.anchor_at {
                    max_anchor = Some(max_anchor.map_or(anchor, |cur| cur.max(anchor)));
                }
                if let Some(exp) = term.expires_at {
                    min_expires = Some(min_expires.map_or(exp, |cur| cur.min(exp)));
                }
            }
        }
    }

    if any_impossible {
        RpnEvalValue::impossible()
    } else if any_needs_more {
        RpnEvalValue::needs_more()
    } else if let Some(wait_due) = max_wait_due {
        RpnEvalValue {
            state: EvalState::Wait,
            ready_at: Some(wait_due),
            expires_at: None,
            anchor_at: max_anchor,
        }
    } else {
        RpnEvalValue {
            state: EvalState::Ready,
            ready_at: max_anchor,
            expires_at: min_expires,
            anchor_at: max_anchor,
        }
    }
}

pub fn eval_or_values<T: Copy + Ord>(terms: &[RpnEvalValue<T>]) -> RpnEvalValue<T> {
    let mut any_ready = false;
    let mut winning_ready_anchor: Option<T> = None;
    let mut has_unbounded_ready = false;
    let mut max_ready_expires: Option<T> = None;
    let mut min_wait_due: Option<T> = None;
    let mut min_wait_anchor: Option<T> = None;
    let mut all_impossible = !terms.is_empty();

    for term in terms {
        match term.state {
            EvalState::Ready => {
                all_impossible = false;
                match term.expires_at {
                    None => has_unbounded_ready = true,
                    Some(exp) => {
                        max_ready_expires = Some(max_ready_expires.map_or(exp, |cur| cur.max(exp)));
                    }
                }
                let candidate_anchor = term.anchor_at;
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
                if let Some(due) = term.ready_at {
                    min_wait_due = Some(min_wait_due.map_or(due, |cur| cur.min(due)));
                }
                if let Some(anchor) = term.anchor_at {
                    min_wait_anchor = Some(min_wait_anchor.map_or(anchor, |cur| cur.min(anchor)));
                }
            }
            EvalState::NeedsMore => {
                all_impossible = false;
            }
            EvalState::Impossible => {}
        }
    }

    if any_ready {
        let resolved_expires = if has_unbounded_ready {
            None
        } else {
            max_ready_expires
        };
        RpnEvalValue {
            state: EvalState::Ready,
            ready_at: winning_ready_anchor,
            expires_at: resolved_expires,
            anchor_at: winning_ready_anchor,
        }
    } else if let Some(wait_due) = min_wait_due {
        RpnEvalValue {
            state: EvalState::Wait,
            ready_at: Some(wait_due),
            expires_at: None,
            anchor_at: min_wait_anchor,
        }
    } else if all_impossible {
        RpnEvalValue::impossible()
    } else {
        RpnEvalValue::needs_more()
    }
}

pub fn evaluate_rpn_ops<T: RpnTimestamp>(
    ops: &[RpnStackOp<T>],
    now: T,
) -> std::result::Result<RpnEvalValue<T>, RpnStackError<T>> {
    let mut stack: Vec<RpnEvalValue<T>> = Vec::with_capacity(ops.len());
    for op in ops {
        match *op {
            RpnStackOp::Signal { submitted_at } => {
                stack.push(eval_signal_value(submitted_at));
            }
            RpnStackOp::Not => {
                let Some(operand) = stack.pop() else {
                    return Err(RpnStackError::StackUnderflow {
                        op: "NOT",
                        required: 1,
                        available: 0,
                    });
                };
                stack.push(eval_not_value(operand));
            }
            RpnStackOp::Delay { delay_seconds } => {
                let Some(operand) = stack.pop() else {
                    return Err(RpnStackError::StackUnderflow {
                        op: "DELAY",
                        required: 1,
                        available: 0,
                    });
                };
                let delayed =
                    eval_delay_value(operand, delay_seconds, now).map_err(RpnStackError::Delay)?;
                stack.push(delayed);
            }
            RpnStackOp::And { arity } => {
                if arity < 2 {
                    return Err(RpnStackError::InvalidArity { op: "AND", arity });
                }
                if stack.len() < arity {
                    return Err(RpnStackError::StackUnderflow {
                        op: "AND",
                        required: arity,
                        available: stack.len(),
                    });
                }
                let terms = stack.split_off(stack.len() - arity);
                stack.push(eval_and_values(&terms, now));
            }
            RpnStackOp::Or { arity } => {
                if arity < 2 {
                    return Err(RpnStackError::InvalidArity { op: "OR", arity });
                }
                if stack.len() < arity {
                    return Err(RpnStackError::StackUnderflow {
                        op: "OR",
                        required: arity,
                        available: stack.len(),
                    });
                }
                let terms = stack.split_off(stack.len() - arity);
                stack.push(eval_or_values(&terms));
            }
        }
    }
    if stack.len() != 1 {
        return Err(RpnStackError::InvalidFinalStackDepth { depth: stack.len() });
    }
    let mut top = stack[0];
    if top.state == EvalState::Wait {
        top.expires_at = None;
    }
    Ok(top)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpnEvalResult {
    pub uvp_core_version: String,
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

fn clear_root_expires(ast: &mut EvaluatedAstNode) {
    let expires_slot = match ast {
        EvaluatedAstNode::Signal { expires_at, .. }
        | EvaluatedAstNode::Not { expires_at, .. }
        | EvaluatedAstNode::And { expires_at, .. }
        | EvaluatedAstNode::Or { expires_at, .. }
        | EvaluatedAstNode::Delay { expires_at, .. } => expires_at,
    };
    *expires_slot = None;
}

fn trim_root_wait_expires(ast: &mut EvaluatedAstNode) {
    if ast.state() == EvalState::Wait {
        clear_root_expires(ast);
    }
}

fn build_eval_result(mut ast: EvaluatedAstNode) -> RpnEvalResult {
    trim_root_wait_expires(&mut ast);
    RpnEvalResult {
        uvp_core_version: CORE_VERSION.to_string(),
        state: ast.state(),
        ready_at: ast.ready_at(),
        expires_at: ast.expires_at(),
        anchor_at: ast.anchor_at(),
        ast,
    }
}

fn encode_rpn_eval_wire_json(
    result: std::result::Result<RpnEvalResult, RpnError>,
) -> std::result::Result<String, String> {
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

pub fn evaluate_rpn_rule(
    instructions: &[RpnInstruction],
    signals: &[RpnSignalFact],
    now: u64,
) -> std::result::Result<RpnEvalResult, RpnError> {
    let root = decode_rpn_to_ast(instructions)?;
    let fact_map = build_fact_map(signals, now)?;
    let ast = eval_node(&root, &fact_map, now, false)?;
    Ok(build_eval_result(ast))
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
    encode_rpn_eval_wire_json(result)
}

fn collect_referenced_event_keys(
    node: &RpnAstNode,
    facts: &BTreeMap<(String, String), (u64, u32)>,
    event_keys: &mut BTreeSet<(u64, u32)>,
) {
    match node {
        RpnAstNode::Signal {
            source_id,
            signal_id,
            ..
        } => {
            let key = normalized_key(source_id, signal_id);
            if let Some(&event_key) = facts.get(&key) {
                event_keys.insert(event_key);
            }
        }
        RpnAstNode::Not(inner) | RpnAstNode::Delay { expr: inner, .. } => {
            collect_referenced_event_keys(inner, facts, event_keys);
        }
        RpnAstNode::And(terms) | RpnAstNode::Or(terms) => {
            for term in terms {
                collect_referenced_event_keys(term, facts, event_keys);
            }
        }
    }
}

pub fn evaluate_hook(
    instructions: &[RpnInstruction],
    signals: &[RpnSignalFact],
    now: u64,
) -> std::result::Result<RpnEvalResult, RpnError> {
    let root = decode_rpn_to_ast(instructions)?;
    let fact_map = build_fact_map_with_seq(signals, now)?;

    let mut event_key_set = BTreeSet::new();
    collect_referenced_event_keys(&root, &fact_map, &mut event_key_set);
    let event_keys: Vec<(u64, u32)> = event_key_set.into_iter().collect();

    let mut ast: Option<EvaluatedAstNode> = None;
    let mut next_delay_due: Option<u64> = None;
    let mut current_key: (u64, u32) = (0, 0);
    let mut has_evaluated = false;
    let mut event_idx: usize = 0;
    let max_steps = instructions.len() + 1;

    for _ in 0..max_steps {
        let mut next_key: Option<(u64, u32)> = event_keys.get(event_idx).copied();

        if has_evaluated {
            if let Some(due) = next_delay_due {
                if due <= now {
                    let delay_key = (due, 0);
                    if delay_key > current_key && next_key.is_none_or(|k| delay_key < k) {
                        next_key = Some(delay_key);
                    }
                }
            }
        }

        let Some(eval_key) = next_key else {
            break;
        };

        if event_keys.get(event_idx).copied() == Some(eval_key) {
            event_idx += 1;
        }

        current_key = eval_key;
        has_evaluated = true;
        let evaluated = eval_node_at_key(&root, &fact_map, current_key)?;
        next_delay_due = min_active_delay_due(&evaluated);
        let terminal = matches!(evaluated.state(), EvalState::Impossible | EvalState::Ready);
        ast = Some(evaluated);
        if terminal {
            break;
        }
    }

    let now_key = (now, u32::MAX);
    let final_ast = match ast {
        Some(evaluated)
            if matches!(evaluated.state(), EvalState::Impossible | EvalState::Ready)
                || current_key >= now_key =>
        {
            evaluated
        }
        _ => eval_node_at_key(&root, &fact_map, now_key)?,
    };

    Ok(build_eval_result(final_ast))
}

pub fn evaluate_hook_request(
    request: &RpnEvalRequest,
) -> std::result::Result<RpnEvalResult, RpnError> {
    evaluate_hook(&request.instructions, &request.signals, request.now)
}

pub fn evaluate_hook_wire_json(input_json: &str) -> std::result::Result<String, String> {
    let result = serde_json::from_str::<RpnEvalRequest>(input_json)
        .map_err(|err| RpnError::InvalidRequestJson(err.to_string()))
        .and_then(|req| evaluate_hook_request(&req));
    encode_rpn_eval_wire_json(result)
}

fn collect_referenced_timestamps(
    node: &RpnAstNode,
    facts: &BTreeMap<(String, String), u64>,
    timestamps: &mut BTreeSet<u64>,
) {
    match node {
        RpnAstNode::Signal {
            source_id,
            signal_id,
            ..
        } => {
            let key = normalized_key(source_id, signal_id);
            if let Some(&ts) = facts.get(&key) {
                timestamps.insert(ts);
            }
        }
        RpnAstNode::Not(inner) | RpnAstNode::Delay { expr: inner, .. } => {
            collect_referenced_timestamps(inner, facts, timestamps);
        }
        RpnAstNode::And(terms) | RpnAstNode::Or(terms) => {
            for term in terms {
                collect_referenced_timestamps(term, facts, timestamps);
            }
        }
    }
}

fn min_active_delay_due(node: &EvaluatedAstNode) -> Option<u64> {
    match node {
        EvaluatedAstNode::Signal { .. } => None,
        EvaluatedAstNode::Not { expr, .. } => min_active_delay_due(expr),
        EvaluatedAstNode::Delay {
            state, ready_at, ..
        } => {
            if *state == EvalState::Wait {
                *ready_at
            } else {
                None
            }
        }
        EvaluatedAstNode::And { terms, .. } | EvaluatedAstNode::Or { terms, .. } => {
            terms.iter().filter_map(min_active_delay_due).min()
        }
    }
}

fn is_dock_window_terminal(node: &EvaluatedAstNode) -> bool {
    match node.state() {
        EvalState::Impossible => true,
        EvalState::Ready => node.anchor_at().is_some_and(|anchor| anchor > 0),
        EvalState::Wait | EvalState::NeedsMore => false,
    }
}

pub fn evaluate_dock_window(
    instructions: &[RpnInstruction],
    signals: &[RpnSignalFact],
    now: u64,
) -> std::result::Result<RpnEvalResult, RpnError> {
    let root = decode_rpn_to_ast(instructions)?;
    let fact_map = build_fact_map(signals, now)?;

    let mut timestamp_set = BTreeSet::new();
    collect_referenced_timestamps(&root, &fact_map, &mut timestamp_set);
    let timestamps: Vec<u64> = timestamp_set.into_iter().collect();

    let mut ast: Option<EvaluatedAstNode> = None;
    let mut next_delay_due: Option<u64> = None;
    let mut current_time: u64 = 0;
    let mut ts_idx: usize = 0;
    let mut last_was_delay = false;
    let max_steps = instructions.len() + 1;

    for _ in 0..max_steps {
        let mut next_time: Option<u64> = timestamps.get(ts_idx).copied();
        let mut is_delay_step = false;

        if let Some(due) = next_delay_due {
            if due > current_time && due <= now && next_time.is_none_or(|t| due <= t) {
                next_time = Some(due);
                is_delay_step = true;
            }
        }

        let Some(eval_time) = next_time else {
            break;
        };

        if !is_delay_step && timestamps.get(ts_idx).copied() == Some(eval_time) {
            ts_idx += 1;
        }

        current_time = eval_time;
        last_was_delay = is_delay_step;
        let evaluated = eval_node(&root, &fact_map, current_time, is_delay_step)?;
        next_delay_due = min_active_delay_due(&evaluated);
        let terminal = is_dock_window_terminal(&evaluated);
        ast = Some(evaluated);
        if terminal {
            break;
        }
    }

    let mut final_ast = match ast {
        Some(evaluated)
            if is_dock_window_terminal(&evaluated) || (current_time >= now && !last_was_delay) =>
        {
            evaluated
        }
        _ => eval_node(&root, &fact_map, now, false)?,
    };

    if final_ast.state() == EvalState::Ready && is_dock_window_terminal(&final_ast) {
        clear_root_expires(&mut final_ast);
    }

    Ok(build_eval_result(final_ast))
}

pub fn evaluate_dock_window_request(
    request: &RpnEvalRequest,
) -> std::result::Result<RpnEvalResult, RpnError> {
    evaluate_dock_window(&request.instructions, &request.signals, request.now)
}

pub fn evaluate_dock_window_wire_json(input_json: &str) -> std::result::Result<String, String> {
    let result = serde_json::from_str::<RpnEvalRequest>(input_json)
        .map_err(|err| RpnError::InvalidRequestJson(err.to_string()))
        .and_then(|req| evaluate_dock_window_request(&req));
    encode_rpn_eval_wire_json(result)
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

fn is_bytes32_hex(value: &str) -> bool {
    let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

fn normalize_identifier(value: &str) -> String {
    if is_bytes32_hex(value) {
        value.to_ascii_lowercase()
    } else {
        value.to_string()
    }
}

fn normalized_key(source_id: &str, signal_id: &str) -> (String, String) {
    (
        normalize_identifier(source_id),
        normalize_identifier(signal_id),
    )
}

fn build_fact_map_with_seq(
    signals: &[RpnSignalFact],
    now: u64,
) -> std::result::Result<BTreeMap<(String, String), (u64, u32)>, RpnError> {
    let mut map = BTreeMap::new();
    for fact in signals {
        validate_signal_identity(&fact.source_id, &fact.signal_id)?;
        if fact.submitted_at == 0 {
            return Err(RpnError::ZeroSignalTimestamp {
                source_id: fact.source_id.clone(),
                signal_id: fact.signal_id.clone(),
            });
        }
        if fact.submitted_at > now {
            continue;
        }
        let event_key = (fact.submitted_at, fact.signal_seq.unwrap_or(1));
        let key = normalized_key(&fact.source_id, &fact.signal_id);
        map.entry(key)
            .and_modify(|existing: &mut (u64, u32)| {
                if event_key < *existing {
                    *existing = event_key;
                }
            })
            .or_insert(event_key);
    }
    Ok(map)
}

fn build_fact_map(
    signals: &[RpnSignalFact],
    now: u64,
) -> std::result::Result<BTreeMap<(String, String), u64>, RpnError> {
    Ok(build_fact_map_with_seq(signals, now)?
        .into_iter()
        .map(|(k, (ts, _))| (k, ts))
        .collect())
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
    signal_exclusive: bool,
) -> std::result::Result<EvaluatedAstNode, RpnError> {
    eval_node_with_lookup(
        node,
        &|source_id, signal_id| {
            let key = normalized_key(source_id, signal_id);
            facts.get(&key).copied().filter(|&ts| {
                if signal_exclusive {
                    ts < now
                } else {
                    ts <= now
                }
            })
        },
        now,
    )
}

fn eval_node_at_key(
    node: &RpnAstNode,
    facts: &BTreeMap<(String, String), (u64, u32)>,
    eval_key: (u64, u32),
) -> std::result::Result<EvaluatedAstNode, RpnError> {
    eval_node_with_lookup(
        node,
        &|source_id, signal_id| {
            let key = normalized_key(source_id, signal_id);
            facts
                .get(&key)
                .copied()
                .filter(|&sig_key| sig_key <= eval_key)
                .map(|(ts, _)| ts)
        },
        eval_key.0,
    )
}

fn eval_node_with_lookup<F>(
    node: &RpnAstNode,
    lookup_signal: &F,
    now: u64,
) -> std::result::Result<EvaluatedAstNode, RpnError>
where
    F: Fn(&str, &str) -> Option<u64>,
{
    match node {
        RpnAstNode::Signal {
            source_id,
            signal_id,
            source,
            signal_name,
        } => {
            let submitted_at = lookup_signal(source_id, signal_id);
            let val = eval_signal_value(submitted_at);
            Ok(EvaluatedAstNode::Signal {
                source_id: source_id.clone(),
                signal_id: signal_id.clone(),
                source: source.clone(),
                signal_name: signal_name.clone(),
                state: val.state,
                ready_at: val.ready_at,
                expires_at: val.expires_at,
                anchor_at: val.anchor_at,
                submitted_at,
            })
        }
        RpnAstNode::Not(inner) => {
            let evaluated = eval_node_with_lookup(inner, lookup_signal, now)?;
            let val = eval_not_value(evaluated.eval_value());
            Ok(EvaluatedAstNode::Not {
                state: val.state,
                ready_at: val.ready_at,
                expires_at: val.expires_at,
                anchor_at: val.anchor_at,
                expr: Box::new(evaluated),
            })
        }
        RpnAstNode::Delay {
            delay_seconds,
            expr,
        } => {
            let evaluated = eval_node_with_lookup(expr, lookup_signal, now)?;
            let val =
                eval_delay_value(evaluated.eval_value(), *delay_seconds, now).map_err(|err| {
                    match err {
                        RpnDelayEvalError::NonPositiveDelay => RpnError::DelayZero,
                        RpnDelayEvalError::NestedDelay => RpnError::NestedDelay,
                        RpnDelayEvalError::Unanchored => RpnError::DelayUnanchored,
                        RpnDelayEvalError::Overflow {
                            anchor_at,
                            delay_seconds,
                        } => RpnError::DelayOverflow {
                            anchor_at,
                            delay_seconds,
                        },
                    }
                })?;
            Ok(EvaluatedAstNode::Delay {
                delay_seconds: *delay_seconds,
                state: val.state,
                ready_at: val.ready_at,
                expires_at: val.expires_at,
                anchor_at: val.anchor_at,
                expr: Box::new(evaluated),
            })
        }
        RpnAstNode::And(terms) => {
            let mut evaluated_terms = Vec::with_capacity(terms.len());
            for term in terms {
                evaluated_terms.push(eval_node_with_lookup(term, lookup_signal, now)?);
            }
            let term_values: Vec<RpnEvalValue<u64>> = evaluated_terms
                .iter()
                .map(EvaluatedAstNode::eval_value)
                .collect();
            let val = eval_and_values(&term_values, now);
            Ok(EvaluatedAstNode::And {
                state: val.state,
                ready_at: val.ready_at,
                expires_at: val.expires_at,
                anchor_at: val.anchor_at,
                terms: evaluated_terms,
            })
        }
        RpnAstNode::Or(terms) => {
            let mut evaluated_terms = Vec::with_capacity(terms.len());
            for term in terms {
                evaluated_terms.push(eval_node_with_lookup(term, lookup_signal, now)?);
            }
            let term_values: Vec<RpnEvalValue<u64>> = evaluated_terms
                .iter()
                .map(EvaluatedAstNode::eval_value)
                .collect();
            let val = eval_or_values(&term_values);
            Ok(EvaluatedAstNode::Or {
                state: val.state,
                ready_at: val.ready_at,
                expires_at: val.expires_at,
                anchor_at: val.anchor_at,
                terms: evaluated_terms,
            })
        }
    }
}
