//! 状态迁移：原生 Pull 模型的信号事实落账、准入/出生一致性校验与
//! 委托给 `uvp-hook-dsl::rpn` 单一源的全量无状态求值。

use serde_json::{json, Value};
use uvp_hook_dsl::rpn::{
    evaluate_hook as evaluate_rpn_hook, evaluate_rpn_rule, RpnInstruction, RpnSignalFact,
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
    let signal_mismatch = trigger
        .signal_id
        .as_deref()
        .is_some_and(|expected| !expected.eq_ignore_ascii_case(&birth.signal_id));
    let hook_mismatch = trigger
        .trigger_hook_id
        .as_deref()
        .is_some_and(|expected| !birth.trigger_hook_ids.iter().any(|id| id == expected));
    if signal_mismatch || hook_mismatch {
        mismatches.push(json!({
            "hook": format!(
                "{plan_id}::{order_id}::{}",
                trigger.trigger_hook_id.as_deref().unwrap_or("<order-trigger>")
            ),
            "occurrence": 0,
            "reason": "order-trigger-mismatch",
            "eventName": "OrderTriggered",
            "triggerHookId": trigger.trigger_hook_id,
            "triggerSignalId": trigger.signal_id,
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
    let signal_id = value_str(event, "signalId")?;
    let submitted_at = value_str(event, "submittedAt")?;

    if let Some(admissions) = plan.get("admissions").and_then(Value::as_array) {
        for admission in admissions {
            let matches_signal = admission
                .get("signalId")
                .and_then(Value::as_str)
                .is_some_and(|expected| expected.eq_ignore_ascii_case(signal_id));
            if !matches_signal {
                continue;
            }
            let instructions = admission
                .get("instructions")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    ReplayError::Message(format!(
                        "chain oracle admission for {signal_id} missing instructions"
                    ))
                })?;
            let admission_label = admission
                .get("admissionId")
                .and_then(Value::as_str)
                .unwrap_or(&signal_key);
            let eval_at_secs_i64 = seconds_from_iso(submitted_at)?;
            let eval_at_secs = u64::try_from(eval_at_secs_i64).map_err(|_| {
                ReplayError::Message(format!(
                    "replay signal submittedAt {eval_at_secs_i64} must be non-negative"
                ))
            })?;
            let (signal_facts, _) = collect_signal_facts(order)?;
            let rpn_instructions = build_rpn_instructions(admission_label, instructions, true)?;
            let evaluated = evaluate_rpn_rule(&rpn_instructions, &signal_facts, eval_at_secs)
                .map_err(|err| {
                    ReplayError::Message(format!(
                        "admission {admission_label} evaluation failed: {err}"
                    ))
                })?;
            if evaluated.state != EvalState::Ready {
                mismatches.push(json!({
                    "hook": format!("{plan_id}::{order_id}::{admission_label}"),
                    "occurrence": 0,
                    "reason": "admission-rejected",
                    "eventName": "SignalSubmitted",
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
        let trigger_hook_ids = collect_trigger_hook_ids(&plan, &signal_key, signal_id)?;
        let birth = BirthSignalRecord {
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

fn hook_matches_signal(hook: &Value, signal_key: &str, signal_id: &str) -> bool {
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
        instruction
            .get("signalId")
            .and_then(Value::as_str)
            .is_some_and(|candidate| candidate.eq_ignore_ascii_case(signal_id))
    })
}

fn collect_trigger_hook_ids(
    plan: &Value,
    signal_key: &str,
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
        if hook_is_order_trigger(hook)? && hook_matches_signal(hook, signal_key, signal_id) {
            if let Some(hook_id) = hook.get("hookId").and_then(Value::as_str) {
                trigger_hook_ids.push(hook_id.to_string());
            }
        }
    }
    Ok(trigger_hook_ids)
}

fn collect_signal_facts(order: &OracleOrderState) -> Result<(Vec<RpnSignalFact>, u64)> {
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
        let signal_id = value_str(signal, "signalId")?;
        signal_facts.push(RpnSignalFact {
            signal_id: signal_id.to_string(),
            submitted_at,
            signal_seq,
        });
        if signal_key != signal_id {
            signal_facts.push(RpnSignalFact {
                signal_id: signal_key.clone(),
                submitted_at,
                signal_seq,
            });
        }
    }
    Ok((signal_facts, max_submitted_at))
}

fn build_rpn_instructions(
    label: &str,
    instructions: &[Value],
    allow_signal_key_fallback: bool,
) -> Result<Vec<RpnInstruction>> {
    let parsed = parse_chain_instructions(instructions)?;
    let mut rpn = Vec::with_capacity(parsed.len());
    for instruction in parsed {
        let item = match instruction {
            ChainInstruction::Signal(raw) => {
                let signal_id = match value_str(raw, "signalId") {
                    Ok(id) => id,
                    Err(_) if allow_signal_key_fallback => {
                        value_str(raw, "signalKey").map_err(|_| {
                            ReplayError::Message(format!(
                                "admission {label} SIGNAL instruction missing signalId/signalKey"
                            ))
                        })?
                    }
                    Err(_) => {
                        return Err(ReplayError::Message(format!(
                            "hook {label} SIGNAL instruction missing signalId"
                        )));
                    }
                };
                RpnInstruction::Signal {
                    signal_id: signal_id.to_string(),
                    signal_name: raw
                        .get("signalName")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                }
            }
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

pub(crate) fn evaluate_orders(state: &mut OracleState, option_now: Option<u64>) -> Result<()> {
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

        let (signal_facts, max_submitted_at) = collect_signal_facts(order)?;
        let eval_now = option_now.unwrap_or(max_submitted_at);

        for hook in hooks {
            let hook_id = value_str(hook, "hookId")?;
            let instructions = hook
                .get("instructions")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    ReplayError::Message(format!(
                        "chain oracle hook {hook_id} missing instructions"
                    ))
                })?;
            let rpn_instructions = build_rpn_instructions(hook_id, instructions, false)?;
            let evaluated =
                evaluate_rpn_hook(&rpn_instructions, &signal_facts, eval_now).map_err(|err| {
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
