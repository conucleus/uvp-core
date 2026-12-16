//! 状态迁移：原生 Pull 模型的信号事实落账、准入/出生一致性校验与
//! 委托给 `uvp-hook-dsl::rpn::evaluate_hook` 单一源的全量无状态求值。

use serde_json::{json, Value};
use uvp_hook_dsl::rpn::{
    evaluate_hook as evaluate_rpn_hook, evaluate_rpn_ops, RpnDelayEvalError, RpnEvalValue,
    RpnInstruction, RpnSignalFact, RpnStackError, RpnStackOp,
};
use uvp_hook_dsl::EvalState;

use crate::facts::{
    order_key, parse_chain_instructions, BirthSignalRecord, ChainInstruction, HookRuntime,
    OracleOrderState, OracleState, OrderTriggerRecord,
};
use crate::{chain_event_id, seconds_from_iso, value_str, ReplayError, Result};

pub(crate) fn verify_order_trigger_consistency(
    plan_id: &str,
    order_id: &str,
    trigger: &OrderTriggerRecord,
    birth: &BirthSignalRecord,
    mismatches: &mut Vec<Value>,
) {
    let source_mismatch = trigger
        .source_id
        .as_deref()
        .is_some_and(|expected| expected != birth.source_id);
    let signal_mismatch = trigger
        .signal_id
        .as_deref()
        .is_some_and(|expected| expected != birth.signal_id);
    let hook_mismatch = trigger
        .trigger_hook_id
        .as_deref()
        .is_some_and(|expected| !birth.trigger_hook_ids.iter().any(|id| id == expected));
    if source_mismatch || signal_mismatch || hook_mismatch {
        mismatches.push(json!({
            "hook": format!(
                "{plan_id}::{order_id}::{}",
                trigger.trigger_hook_id.as_deref().unwrap_or("<order-trigger>")
            ),
            "occurrence": 0,
            "reason": "order-trigger-mismatch",
            "eventName": "OrderTriggered",
            "triggerHookId": trigger.trigger_hook_id,
            "triggerSourceId": trigger.source_id,
            "triggerSignalId": trigger.signal_id,
            "birthSourceId": birth.source_id,
            "birthSignalId": birth.signal_id,
            "birthTriggerHookIds": birth.trigger_hook_ids,
        }));
    }
}

pub(crate) fn record_signal_submitted(
    state: &mut OracleState,
    event: &Value,
    mismatches: &mut Vec<Value>,
) -> Result<()> {
    let plan_id = value_str(event, "planId")?;
    let zhixu_id = value_str(event, "zhixuId")?;
    let order_id = value_str(event, "orderId")?;
    let okey = order_key(plan_id, order_id);
    let plan = state
        .plans
        .get(plan_id)
        .cloned()
        .ok_or_else(|| ReplayError::Message(format!("chain oracle missing plan {plan_id}")))?;
    let order = state.orders.get_mut(&okey).ok_or_else(|| {
        ReplayError::Message(format!(
            "chain oracle missing order {plan_id}:{zhixu_id}:{order_id}"
        ))
    })?;
    let signal_key = value_str(event, "signalKey")?.to_string();
    if order.signals.contains_key(&signal_key) {
        return Ok(());
    }
    let source_id = value_str(event, "sourceId")?;
    let signal_id = value_str(event, "signalId")?;
    let submitted_at = value_str(event, "submittedAt")?;

    if let Some(admissions) = plan.get("admissions").and_then(Value::as_array) {
        for admission in admissions {
            let matches_signal = admission.get("sourceId").and_then(Value::as_str)
                == Some(source_id)
                && admission.get("signalId").and_then(Value::as_str) == Some(signal_id);
            if !matches_signal {
                continue;
            }
            let instructions = admission
                .get("instructions")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    ReplayError::Message(format!(
                        "chain oracle admission for ({source_id}, {signal_id}) missing instructions"
                    ))
                })?;
            let evaluated = evaluate_instructions(order, instructions, submitted_at)?;
            if evaluated.state != EvalState::Ready {
                let admission_label = admission
                    .get("admissionId")
                    .and_then(Value::as_str)
                    .unwrap_or(&signal_key);
                mismatches.push(json!({
                    "hook": format!("{plan_id}::{order_id}::{admission_label}"),
                    "occurrence": 0,
                    "reason": "admission-rejected",
                    "eventName": "SignalSubmitted",
                    "sourceId": source_id,
                    "signalId": signal_id,
                    "signalKey": signal_key,
                    "evaluatedState": evaluated.state,
                }));
                return Ok(());
            }
        }
    }

    let signal_seq = parse_optional_signal_seq(event)?;
    let birth_channel = order.signals.is_empty();
    let mut signal_record = json!({
        "eventId": chain_event_id(event)?,
        "sourceId": source_id,
        "signalId": signal_id,
        "signalKey": signal_key,
        "senderId": value_str(event, "senderId")?,
        "submittedAt": submitted_at,
    });
    let effective_seq = match signal_seq {
        Some(seq) => {
            signal_record["signalSeq"] = json!(seq);
            order.next_signal_seq = order.next_signal_seq.max(seq);
            seq
        }
        None => {
            let next = order.next_signal_seq.checked_add(1).ok_or_else(|| {
                ReplayError::Message("replay fallback signalSeq overflowed u32".to_string())
            })?;
            order.next_signal_seq = next;
            next
        }
    };
    order
        .signal_arrival_seq
        .insert(signal_key.clone(), effective_seq);
    order.signals.insert(signal_key.clone(), signal_record);

    if birth_channel {
        let trigger_hook_ids =
            collect_trigger_hook_ids(&plan, &signal_key, source_id, signal_id)?;
        let birth = BirthSignalRecord {
            source_id: source_id.to_string(),
            signal_id: signal_id.to_string(),
            trigger_hook_ids,
        };
        if let Some(trigger) = state.order_triggers.get(&okey) {
            verify_order_trigger_consistency(plan_id, order_id, trigger, &birth, mismatches);
        }
        order.birth_signal = Some(birth);
    }
    Ok(())
}

pub(crate) fn hook_is_order_trigger(hook: &Value) -> Result<bool> {
    Ok(matches!(order_trigger_kind(hook)?, "trigger"))
}

fn order_trigger_kind(hook: &Value) -> Result<&str> {
    let kind = hook
        .get("orderTriggerKind")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ReplayError::Message(format!(
                "hook {} must carry an orderTriggerKind field",
                value_str(hook, "hookId").unwrap_or("<unknown>")
            ))
        })?;
    if matches!(kind, "trigger" | "none") {
        Ok(kind)
    } else {
        Err(ReplayError::Message(format!(
            "hook {} carries unsupported orderTriggerKind {kind}",
            value_str(hook, "hookId").unwrap_or("<unknown>")
        )))
    }
}

pub(crate) fn evaluate_instructions(
    order: &OracleOrderState,
    instructions: &[Value],
    now: &str,
) -> Result<RpnEvalValue<i64>> {
    let eval_at_secs = seconds_from_iso(now)?;
    let parsed = parse_chain_instructions(instructions)?;
    let mut ops = Vec::with_capacity(parsed.len());
    for instruction in parsed {
        let op = match instruction {
            ChainInstruction::Signal(raw) => {
                let signal_key = value_str(raw, "signalKey")?;
                let submitted_at = match order.signals.get(signal_key) {
                    Some(signal) => {
                        let ts = seconds_from_iso(value_str(signal, "submittedAt")?)?;
                        (ts <= eval_at_secs).then_some(ts)
                    }
                    None => None,
                };
                RpnStackOp::Signal { submitted_at }
            }
            ChainInstruction::Not => RpnStackOp::Not,
            ChainInstruction::Delay { delay_seconds } => RpnStackOp::Delay { delay_seconds },
            ChainInstruction::And { arity } => RpnStackOp::And { arity },
            ChainInstruction::Or { arity } => RpnStackOp::Or { arity },
        };
        ops.push(op);
    }
    evaluate_rpn_ops_for_replay(&ops, eval_at_secs)
}

pub(crate) fn evaluate_rpn_ops_for_replay(
    ops: &[RpnStackOp<i64>],
    now_secs: i64,
) -> Result<RpnEvalValue<i64>> {
    evaluate_rpn_ops(ops, now_secs).map_err(map_rpn_stack_error)
}

fn map_rpn_stack_error(err: RpnStackError<i64>) -> ReplayError {
    match err {
        RpnStackError::StackUnderflow {
            op,
            required: 1,
            available: 0,
        } => ReplayError::Message(format!(
            "malformed instruction plan: {op} requires one operand on the stack"
        )),
        RpnStackError::StackUnderflow {
            op,
            required,
            available,
        } => ReplayError::Message(format!(
            "malformed instruction plan: {op} requires {required} operands but {available} remain"
        )),
        RpnStackError::InvalidArity { op, .. } => ReplayError::Message(format!(
            "malformed instruction plan: {op} arity must be at least 2"
        )),
        RpnStackError::InvalidFinalStackDepth { depth } => ReplayError::Message(format!(
            "malformed instruction plan: expected exactly one result value, found {depth}"
        )),
        RpnStackError::Delay(RpnDelayEvalError::NonPositiveDelay) => ReplayError::Message(
            "malformed instruction plan: DELAY delaySeconds must be positive".to_string(),
        ),
        RpnStackError::Delay(RpnDelayEvalError::Unanchored) => ReplayError::Message(
            "malformed instruction plan: DELAY requires a positively anchored operand (no positive anchor)".to_string(),
        ),
        RpnStackError::Delay(RpnDelayEvalError::Overflow { .. }) => ReplayError::Message(
            "delay computation overflows the replay timestamp range".to_string(),
        ),
        RpnStackError::Delay(RpnDelayEvalError::NestedDelay) => ReplayError::Message(
            "malformed instruction plan: DELAY requires a non-waiting operand (nested delay)"
                .to_string(),
        ),
    }
}

fn parse_optional_signal_seq(event: &Value) -> Result<Option<u32>> {
    match event.get("signalSeq") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let raw = value.as_u64().ok_or_else(|| {
                ReplayError::Message("signalSeq must be a positive integer (>= 1)".to_string())
            })?;
            if raw == 0 {
                return Err(ReplayError::Message(
                    "signalSeq must be greater than zero".to_string(),
                ));
            }
            u32::try_from(raw)
                .map(Some)
                .map_err(|_| ReplayError::Message(format!("signalSeq {raw} out of u32 range")))
        }
    }
}

fn hook_matches_signal(hook: &Value, signal_key: &str, source_id: &str, signal_id: &str) -> bool {
    let Some(instructions) = hook.get("instructions").and_then(Value::as_array) else {
        return false;
    };
    instructions.iter().any(|instruction| {
        if instruction.get("op").and_then(Value::as_str) != Some("SIGNAL") {
            return false;
        }
        if instruction
            .get("signalKey")
            .and_then(Value::as_str)
            .is_some_and(|key| key.eq_ignore_ascii_case(signal_key))
        {
            return true;
        }
        let same_source = instruction
            .get("sourceId")
            .and_then(Value::as_str)
            .is_some_and(|candidate| candidate.eq_ignore_ascii_case(source_id));
        let same_signal = instruction
            .get("signalId")
            .and_then(Value::as_str)
            .is_some_and(|candidate| candidate.eq_ignore_ascii_case(signal_id));
        same_source && same_signal
    })
}

fn collect_trigger_hook_ids(
    plan: &Value,
    signal_key: &str,
    source_id: &str,
    signal_id: &str,
) -> Result<Vec<String>> {
    let hooks = plan
        .get("compiledHooks")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ReplayError::Message("chain oracle plan missing compiledHooks".to_string())
        })?;
    let mut trigger_hook_ids = Vec::new();
    for hook in hooks {
        if hook_is_order_trigger(hook)?
            && hook_matches_signal(hook, signal_key, source_id, signal_id)
        {
            if let Some(hook_id) = hook.get("hookId").and_then(Value::as_str) {
                trigger_hook_ids.push(hook_id.to_string());
            }
        }
    }
    Ok(trigger_hook_ids)
}

fn build_rpn_instructions(hook_id: &str, instructions: &[Value]) -> Result<Vec<RpnInstruction>> {
    let parsed = parse_chain_instructions(instructions)?;
    let mut rpn = Vec::with_capacity(parsed.len());
    for instruction in parsed {
        let item = match instruction {
            ChainInstruction::Signal(raw) => RpnInstruction::Signal {
                source_id: value_str(raw, "sourceId")
                    .map_err(|_| {
                        ReplayError::Message(format!(
                            "hook {hook_id} SIGNAL instruction missing sourceId"
                        ))
                    })?
                    .to_string(),
                signal_id: value_str(raw, "signalId")
                    .map_err(|_| {
                        ReplayError::Message(format!(
                            "hook {hook_id} SIGNAL instruction missing signalId"
                        ))
                    })?
                    .to_string(),
                source: raw.get("source").and_then(Value::as_str).map(str::to_string),
                signal_name: raw
                    .get("signalName")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            },
            ChainInstruction::Not => RpnInstruction::Not,
            ChainInstruction::Delay { delay_seconds } => RpnInstruction::Delay {
                delay_seconds: u64::try_from(delay_seconds).map_err(|_| {
                    ReplayError::Message(
                        "malformed instruction plan: DELAY delaySeconds must be positive"
                            .to_string(),
                    )
                })?,
            },
            ChainInstruction::And { arity } => RpnInstruction::And {
                arity: u16::try_from(arity).map_err(|_| {
                    ReplayError::Message(format!(
                        "malformed instruction plan: AND arity {arity} out of range"
                    ))
                })?,
            },
            ChainInstruction::Or { arity } => RpnInstruction::Or {
                arity: u16::try_from(arity).map_err(|_| {
                    ReplayError::Message(format!(
                        "malformed instruction plan: OR arity {arity} out of range"
                    ))
                })?,
            },
        };
        rpn.push(item);
    }
    Ok(rpn)
}

pub(crate) fn evaluate_orders(
    state: &mut OracleState,
    option_now: Option<u64>,
) -> Result<()> {
    for order in state.orders.values_mut() {
        let plan = state.plans.get(&order.plan_id).ok_or_else(|| {
            ReplayError::Message(format!("chain oracle missing plan {}", order.plan_id))
        })?;
        let hooks = plan
            .get("compiledHooks")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                ReplayError::Message("chain oracle plan missing compiledHooks".to_string())
            })?;

        let mut signal_facts = Vec::with_capacity(order.signals.len());
        let mut max_submitted_at: u64 = 0;
        for (signal_key, signal) in &order.signals {
            let submitted_at_i64 = seconds_from_iso(value_str(signal, "submittedAt")?)?;
            let submitted_at = u64::try_from(submitted_at_i64).map_err(|_| {
                ReplayError::Message(format!(
                    "replay signal submittedAt {submitted_at_i64} must be non-negative"
                ))
            })?;
            max_submitted_at = max_submitted_at.max(submitted_at);
            let signal_seq = parse_optional_signal_seq(signal)?
                .or_else(|| order.signal_arrival_seq.get(signal_key).copied());
            signal_facts.push(RpnSignalFact {
                source_id: value_str(signal, "sourceId")?.to_string(),
                signal_id: value_str(signal, "signalId")?.to_string(),
                submitted_at,
                signal_seq,
            });
        }
        let eval_now = option_now.unwrap_or(max_submitted_at);

        for hook in hooks {
            let hook_id = value_str(hook, "hookId")?;
            let instructions = hook
                .get("instructions")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    ReplayError::Message(format!("chain oracle hook {hook_id} missing instructions"))
                })?;
            let rpn_instructions = build_rpn_instructions(hook_id, instructions)?;
            let evaluated = evaluate_rpn_hook(&rpn_instructions, &signal_facts, eval_now)
                .map_err(|err| {
                    ReplayError::Message(format!("hook {hook_id} evaluation failed: {err}"))
                })?;
            let (status, due_at) = match evaluated.state {
                EvalState::NeedsMore => ("init".to_string(), None),
                EvalState::Wait => {
                    let due_at = match evaluated.ready_at {
                        Some(secs) => {
                            let secs_i64 = i64::try_from(secs).map_err(|_| {
                                ReplayError::Message(format!(
                                    "wait dueAt {secs} cannot be rendered as a timestamp (delay horizon out of the renderable range): refusing to fold to an undated permanent wait"
                                ))
                            })?;
                            Some(crate::render_due_at(secs_i64)?)
                        }
                        None => None,
                    };
                    ("wait".to_string(), due_at)
                }
                EvalState::Ready => ("ready".to_string(), None),
                EvalState::Impossible => ("cxl".to_string(), None),
            };
            order
                .hook_statuses
                .insert(hook_id.to_string(), HookRuntime { status, due_at });
        }
    }
    Ok(())
}
