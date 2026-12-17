//! 事实与状态模型：Pull 链轨 oracle 的 plan/order 登记簿、信号事实存储、
//! hook 求值状态与 plan 注册门。

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use uvp_hook_dsl::{validate_rpn_shape, RpnError, RpnShapeOp, RpnValidationMode};

use crate::transition::hook_is_order_trigger;
use crate::{value_i64, value_str, ReplayError, Result};

#[derive(Default)]
pub(crate) struct OracleState {
    pub(crate) plans: BTreeMap<String, Value>,
    pub(crate) orders: BTreeMap<String, OracleOrderState>,
    pub(crate) order_triggers: BTreeMap<String, OrderTriggerRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OrderTriggerRecord {
    pub(crate) transaction_hash: String,
    pub(crate) trigger_hook_id: Option<String>,
    pub(crate) signal_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BirthSignalRecord {
    pub(crate) signal_id: String,
    pub(crate) trigger_hook_ids: Vec<String>,
}

#[derive(Default)]
pub(crate) struct OracleOrderState {
    pub(crate) plan_id: String,
    pub(crate) zhixu_id: String,
    pub(crate) order_id: String,
    pub(crate) signals: BTreeMap<String, Value>,
    pub(crate) signal_arrival_seq: BTreeMap<String, u32>,
    pub(crate) next_signal_seq: u32,
    pub(crate) hook_statuses: BTreeMap<String, HookRuntime>,
    pub(crate) birth_signal: Option<BirthSignalRecord>,
}

#[derive(Clone)]
pub(crate) struct HookRuntime {
    pub(crate) status: String,
    pub(crate) due_at: Option<String>,
}

impl OracleState {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "plans": self.plans,
            "orders": self.orders.iter().map(|(key, order)| (key.clone(), order.to_json())).collect::<Map<_, _>>(),
        })
    }
}

impl OracleOrderState {
    fn to_json(&self) -> Value {
        let hook_statuses = self
            .hook_statuses
            .iter()
            .map(|(key, runtime)| (key.clone(), runtime.to_json()))
            .collect::<Map<_, _>>();
        json!({
            "planId": self.plan_id,
            "zhixuId": self.zhixu_id,
            "orderId": self.order_id,
            "signals": self.signals,
            "hookStatuses": hook_statuses,
        })
    }
}

impl HookRuntime {
    fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("status".to_string(), Value::String(self.status.clone()));
        if let Some(due_at) = &self.due_at {
            out.insert("dueAt".to_string(), Value::String(due_at.clone()));
        }
        Value::Object(out)
    }
}

pub(crate) fn validate_plan_registration_gates(plan: &Value) -> Result<()> {
    let hooks = plan
        .get("compiledHooks")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ReplayError::Message("chain oracle plan missing compiledHooks".to_string())
        })?;
    let dependency_index = match plan.get("dependencyIndex") {
        Some(Value::Object(map)) => Some(map),
        Some(Value::Null) | None => None,
        _ => {
            return Err(ReplayError::Message(
                "chain oracle plan dependencyIndex must be an object".to_string(),
            ));
        }
    };
    for hook in hooks {
        validate_hook_registration_shape(hook)?;
        if let Some(dependency_index) = dependency_index {
            validate_hook_dependency_index_mirror(hook, dependency_index)?;
        }
    }
    let mut seen_hook_ids = BTreeSet::new();
    for hook in hooks {
        let hook_id = hook.get("hookId").and_then(Value::as_str).ok_or_else(|| {
            ReplayError::Message("chain oracle plan hook missing hookId".to_string())
        })?;
        if !seen_hook_ids.insert(hook_id) {
            return Err(ReplayError::Message(format!(
                "chain oracle plan carries duplicate hookId {hook_id}: the contract reverts HookAlreadyRegistered, a plan with duplicate ids is not a contract-reachable state"
            )));
        }
    }
    if let Some(admissions) = plan.get("admissions") {
        let admissions = admissions.as_array().ok_or_else(|| {
            ReplayError::Message("chain oracle plan admissions must be an array".to_string())
        })?;
        for admission in admissions {
            validate_admission_registration_shape(admission)?;
        }
    }
    Ok(())
}

fn validate_admission_registration_shape(admission: &Value) -> Result<()> {
    let label = admission
        .get("admissionId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!(
                "{}.{}",
                admission
                    .get("stageIdentifier")
                    .and_then(Value::as_str)
                    .unwrap_or("<unknown-stage>"),
                admission
                    .get("signalName")
                    .and_then(Value::as_str)
                    .unwrap_or("<unknown-signal>")
            )
        });
    match admission.get("signalId").and_then(Value::as_str) {
        Some(raw) if !raw.is_empty() && raw == raw.trim() => {}
        Some(raw) if !raw.trim().is_empty() => {
            return Err(ReplayError::Message(format!(
                "chain oracle admission {label} has leading or trailing whitespace in signalId"
            )));
        }
        _ => {
            return Err(ReplayError::Message(format!(
                "chain oracle admission {label} missing non-empty signalId"
            )));
        }
    }
    let instructions = admission
        .get("instructions")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ReplayError::Message(format!(
                "chain oracle admission {label} missing instructions (the onchain admission track is produced by the TS compiler; a plan compiled by the Rust core does not carry it and cannot be replayed)"
            ))
        })?;
    let ops = parse_rpn_shape_ops(instructions)?;
    validate_rpn_shape(&ops, RpnValidationMode::Filter)
        .map_err(|err| map_rpn_shape_error("admission", &label, err))
}

pub(crate) enum ChainInstruction<'a> {
    Signal(&'a Value),
    Not,
    Delay { delay_seconds: i64 },
    And { arity: usize },
    Or { arity: usize },
}

pub(crate) fn parse_chain_instructions(
    instructions: &[Value],
) -> Result<Vec<ChainInstruction<'_>>> {
    let mut parsed = Vec::with_capacity(instructions.len());
    for instruction in instructions {
        let item = match value_str(instruction, "op")? {
            "SIGNAL" => {
                let signal_key = value_str(instruction, "signalKey")?;
                if signal_key.trim().is_empty() {
                    return Err(ReplayError::Message(
                        "malformed instruction plan: SIGNAL instruction requires non-empty signalKey"
                            .to_string(),
                    ));
                }
                ChainInstruction::Signal(instruction)
            }
            "NOT" => ChainInstruction::Not,
            "DELAY" => ChainInstruction::Delay {
                delay_seconds: value_i64(instruction, "delaySeconds")?,
            },
            op_name @ ("AND" | "OR") => {
                let arity = value_i64(instruction, "arity")?;
                if arity < 2 {
                    return Err(ReplayError::Message(format!(
                        "malformed instruction plan: {op_name} arity must be at least 2"
                    )));
                }
                let arity = usize::try_from(arity).map_err(|_| {
                    ReplayError::Message(format!(
                        "malformed instruction plan: {op_name} arity {arity} out of range"
                    ))
                })?;
                if op_name == "AND" {
                    ChainInstruction::And { arity }
                } else {
                    ChainInstruction::Or { arity }
                }
            }
            other => {
                return Err(ReplayError::Message(format!(
                    "unsupported chain-mode instruction {other}"
                )))
            }
        };
        parsed.push(item);
    }
    Ok(parsed)
}

fn parse_rpn_shape_ops(instructions: &[Value]) -> Result<Vec<RpnShapeOp>> {
    Ok(parse_chain_instructions(instructions)?
        .into_iter()
        .map(|item| match item {
            ChainInstruction::Signal(_) => RpnShapeOp::Signal,
            ChainInstruction::Not => RpnShapeOp::Not,
            ChainInstruction::Delay { delay_seconds } => RpnShapeOp::Delay { delay_seconds },
            ChainInstruction::And { arity } => RpnShapeOp::And { arity },
            ChainInstruction::Or { arity } => RpnShapeOp::Or { arity },
        })
        .collect())
}

fn map_rpn_shape_error(kind: &str, label: &str, err: RpnError) -> ReplayError {
    let message = match err {
        RpnError::EmptyInstructions => format!(
            "malformed instruction plan: {kind} {label} carries no instructions (contract commitPlan reverts InvalidHook)"
        ),
        RpnError::InvalidNotOperand => format!(
            "malformed instruction plan: {kind} {label} applies NOT to a non-bare-SIGNAL operand"
        ),
        RpnError::DelayZero => {
            "malformed instruction plan: DELAY delaySeconds must be positive".to_string()
        }
        RpnError::DelayTooLong {
            delay_seconds,
            max_delay_seconds,
        } => format!(
            "malformed instruction plan: DELAY delaySeconds {delay_seconds} exceeds the maximum allowed delay of {max_delay_seconds}s (1825d)"
        ),
        RpnError::DelayForbidden => format!(
            "malformed instruction plan: order-trigger {kind} {label} must not contain DELAY"
        ),
        RpnError::DelayUnanchored | RpnError::DelayUnanchoredOrBranch => format!(
            "malformed instruction plan: {kind} {label} applies DELAY to an operand with no positive anchor"
        ),
        RpnError::DelayOverVeto => format!(
            "malformed instruction plan: {kind} {label} applies DELAY to an operand containing a decaying veto"
        ),
        RpnError::NestedDelay => format!(
            "malformed instruction plan: {kind} {label} applies DELAY to an operand containing a nested delay"
        ),
        RpnError::VetoUnderOr => format!(
            "malformed instruction plan: {kind} {label} places a decaying veto under an OR branch"
        ),
        RpnError::UnanchoredOrBranch => format!(
            "malformed instruction plan: {kind} {label} has an OR branch without a positive signal anchor"
        ),
        RpnError::VetoAtRoot => format!(
            "malformed instruction plan: {kind} {label} places a decaying veto at the root"
        ),
        RpnError::RootUnanchored => format!(
            "malformed instruction plan: {kind} {label} condition has no positive signal anchor at the root"
        ),
        RpnError::MaxDepthExceeded { max_depth, .. } => format!(
            "malformed instruction plan: {kind} {label} instruction nesting exceeds the maximum depth of {max_depth}"
        ),
        other => format!("malformed instruction plan: {kind} {label}: {other}"),
    };
    ReplayError::Message(message)
}

fn validate_hook_dependency_index_mirror(
    hook: &Value,
    dependency_index: &Map<String, Value>,
) -> Result<()> {
    let hook_id = value_str(hook, "hookId")?.to_string();
    let instructions = hook
        .get("instructions")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ReplayError::Message(format!(
                "chain oracle hook {hook_id} missing instructions (the onchain instruction track is produced by the TS compiler; a plan compiled by the Rust core does not carry it and cannot be replayed)"
            ))
        })?;
    let mut signal_keys: BTreeSet<&str> = BTreeSet::new();
    for instruction in instructions {
        if value_str(instruction, "op")? == "SIGNAL" {
            signal_keys.insert(value_str(instruction, "signalKey")?);
        }
    }
    let mut indexed_keys: BTreeSet<&str> = BTreeSet::new();
    for (key, hook_ids) in dependency_index {
        let hook_ids = hook_ids.as_array().ok_or_else(|| {
            ReplayError::Message(format!(
                "chain oracle dependencyIndex[{key}] must map to an array of hook ids"
            ))
        })?;
        if hook_ids
            .iter()
            .any(|id| id.as_str() == Some(hook_id.as_str()))
        {
            indexed_keys.insert(key);
        }
    }
    if let Some(key) = indexed_keys.difference(&signal_keys).next() {
        return Err(ReplayError::Message(format!(
            "malformed instruction plan: dependencyIndex maps key {key} to hook {hook_id} but the key is not a SIGNAL atom of its instructions (a declared key that never participates in evaluation is a dead index; contract _validateHook reverts HookDependencyKeyMismatch)"
        )));
    }
    if let Some(key) = signal_keys.difference(&indexed_keys).next() {
        return Err(ReplayError::Message(format!(
            "malformed instruction plan: hook {hook_id} references SIGNAL key {key} that dependencyIndex does not map back to it (an unindexed key never triggers evaluation, so the hook would stay Init forever with no alarm; contract _validateHook reverts HookDependencyKeyMismatch)"
        )));
    }
    Ok(())
}

fn validate_hook_registration_shape(hook: &Value) -> Result<()> {
    let hook_id = value_str(hook, "hookId").unwrap_or("<unknown>").to_string();
    let instructions = hook
        .get("instructions")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ReplayError::Message(format!(
                "chain oracle hook {hook_id} missing instructions (the onchain instruction track is produced by the TS compiler; a plan compiled by the Rust core does not carry it and cannot be replayed)"
            ))
        })?;
    let order_trigger = hook_is_order_trigger(hook)?;
    let ops = parse_rpn_shape_ops(instructions)?;
    validate_rpn_shape(
        &ops,
        RpnValidationMode::Hook {
            allow_delay: !order_trigger,
        },
    )
    .map_err(|err| map_rpn_shape_error("hook", &hook_id, err))
}

pub(crate) fn order_key(plan_id: &str, order_id: &str) -> String {
    format!("{plan_id}::{order_id}")
}
