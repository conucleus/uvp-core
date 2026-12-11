//! 状态迁移：链上事件吸收（观察裁剪）、信号登记触发的求值与
//! 委托给 `uvp-hook-dsl::rpn` 单一源的指令栈求值。

use serde_json::{json, Value};
use std::collections::BTreeMap;
use uvp_hook_dsl::rpn::{
    evaluate_rpn_ops, RpnDelayEvalError, RpnEvalValue, RpnStackError, RpnStackOp,
};
use uvp_hook_dsl::EvalState;

use crate::facts::{
    find_hook, order_key, BirthSignalRecord, HookRuntime, OracleOrderState, OracleState,
    OrderTriggerRecord,
};
use crate::snapshot::{base_hook_observation, chain_event_to_expected_observation, same_due_at};
use crate::{chain_event_id, seconds_from_iso, value_i64, value_str, ReplayError, Result};

pub(crate) fn absorb_chain_observation(
    state: &OracleState,
    expected: &mut Vec<Value>,
    last_status: &mut BTreeMap<String, (String, Option<String>)>,
    event: &Value,
) -> Result<()> {
    match value_str(event, "eventName")? {
        "HookReady" => {
            expected.push(chain_event_to_expected_observation(event)?);
            Ok(())
        }
        "HookStatusChanged" => {
            let plan_id = value_str(event, "planId")?;
            let order_id = value_str(event, "orderId")?;
            let hook_id = value_str(event, "hookId")?;
            let status = value_str(event, "status")?.to_string();
            let okey = order_key(plan_id, order_id);
            let key = format!("{okey}#{hook_id}");
            if status == "init" {
                // Only trim benign init emissions before any non-init status was observed,
                // or duplicate init emissions once already back in init.
                if let Some((previous_status, _)) = last_status.get(&key) {
                    if previous_status != "init" {
                        last_status.insert(key, (status, None));
                        expected.push(chain_event_to_expected_observation(event)?);
                    }
                }
                return Ok(());
            }
            if status == "ready" {
                let oracle_ready = state
                    .orders
                    .get(&okey)
                    .and_then(|order| order.hook_statuses.get(hook_id))
                    .is_some_and(|runtime| runtime.status == "ready");
                if oracle_ready {
                    last_status.insert(key, (status, None));
                    return Ok(());
                }
                // Chain claimed ready while oracle does not agree (e.g. premature ready or
                // unmaterialized flags=0 watcher drift): preserve observation so comparison
                // reports a mismatch.
                expected.push(chain_event_to_expected_observation(event)?);
                return Ok(());
            }
            let due_at = event
                .get("dueAt")
                .and_then(Value::as_str)
                .map(str::to_string);
            if last_status
                .get(&key)
                .is_some_and(|(previous_status, previous_due)| {
                    *previous_status == status
                        && same_due_at(previous_due.as_deref(), due_at.as_deref())
                })
            {
                return Ok(());
            }
            last_status.insert(key, (status, due_at));
            expected.push(chain_event_to_expected_observation(event)?);
            Ok(())
        }
        other => Err(ReplayError::Message(format!(
            "unsupported expected observation {other}"
        ))),
    }
}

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

pub(crate) fn record_signal_and_evaluate(
    state: &mut OracleState,
    event: &Value,
    mismatches: &mut Vec<Value>,
) -> Result<Vec<Value>> {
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
        return Ok(Vec::new());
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
                return Ok(Vec::new());
            }
        }
    }

    let birth_channel = order.signals.is_empty();
    order.signals.insert(
        signal_key.clone(),
        json!({
            "eventId": chain_event_id(event)?,
            "sourceId": source_id,
            "signalId": signal_id,
            "signalKey": signal_key,
            "senderId": value_str(event, "senderId")?,
            "submittedAt": submitted_at,
        }),
    );

    let hook_ids = plan
        .get("dependencyIndex")
        .and_then(|index| index.get(value_str(event, "signalKey").unwrap_or_default()))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let hooks = hook_ids
        .iter()
        .map(|hook_id| find_hook(&plan, hook_id.as_str().unwrap_or_default()))
        .collect::<Result<Vec<_>>>()?;
    let mut observations = Vec::new();
    let mut trigger_hooks = Vec::new();
    let mut watcher_hooks = Vec::new();
    for hook in hooks {
        if hook_is_order_trigger(&hook)? {
            if birth_channel {
                trigger_hooks.push(hook);
            }
        } else {
            watcher_hooks.push(hook);
        }
    }
    if birth_channel {
        let trigger_hook_ids = trigger_hooks
            .iter()
            .filter_map(|hook| {
                hook.get("hookId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect::<Vec<_>>();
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
    for hook in &trigger_hooks {
        observations.extend(evaluate_hook(order, &plan, hook, submitted_at)?);
    }
    for hook in &watcher_hooks {
        observations.extend(evaluate_hook(order, &plan, hook, submitted_at)?);
    }
    Ok(observations)
}

pub(crate) fn evaluate_timer_hook(
    state: &mut OracleState,
    event: &Value,
    mismatches: &mut Vec<Value>,
) -> Result<Vec<Value>> {
    let plan_id = value_str(event, "planId")?;
    let zhixu_id = value_str(event, "zhixuId")?;
    let order_id = value_str(event, "orderId")?;
    let okey = order_key(plan_id, order_id);
    let order = state.orders.get_mut(&okey).ok_or_else(|| {
        ReplayError::Message(format!(
            "chain oracle missing order {plan_id}:{zhixu_id}:{order_id}"
        ))
    })?;
    let plan = state.plans.get(&order.plan_id).cloned().ok_or_else(|| {
        ReplayError::Message(format!("chain oracle missing plan {}", order.plan_id))
    })?;
    let hook_id = value_str(event, "hookId")?;
    let hook = find_hook(&plan, hook_id)?;
    let poked_at = value_str(event, "pokedAt")?;
    let runtime = order.hook_statuses.get(hook_id);
    if let Some(event_due_at) = event.get("dueAt").and_then(Value::as_str) {
        let runtime_due_at = runtime.and_then(|item| item.due_at.as_deref());
        if !same_due_at(Some(event_due_at), runtime_due_at) {
            mismatches.push(json!({
                "hook": format!("{plan_id}::{order_id}::{hook_id}"),
                "occurrence": 0,
                "reason": "timer-due-at-mismatch",
                "eventName": "TimerPoked",
                "expectedDueAt": runtime_due_at,
                "observedDueAt": event_due_at,
            }));
        }
    }
    let eligible = match runtime {
        Some(runtime) if runtime.status == "wait" => match runtime.due_at.as_deref() {
            Some(due_at) => seconds_from_iso(poked_at)? >= seconds_from_iso(due_at)?,
            None => false,
        },
        _ => false,
    };
    if !eligible {
        mismatches.push(json!({
            "hook": format!("{plan_id}::{order_id}::{hook_id}"),
            "occurrence": 0,
            "reason": "unexpected-timer-poke",
            "eventName": "TimerPoked",
            "pokedAt": poked_at,
            "runtimeStatus": runtime.map(|item| item.status.as_str()),
            "runtimeDueAt": runtime.and_then(|item| item.due_at.as_deref()),
        }));
        return Ok(Vec::new());
    }
    evaluate_hook(order, &plan, &hook, poked_at)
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

fn hook_emits_ready(hook: &Value) -> Result<bool> {
    match hook.get("emitReady") {
        Some(Value::Bool(value)) => Ok(*value),
        _ => Err(ReplayError::Message(format!(
            "hook {} emitReady must be a boolean",
            value_str(hook, "hookId").unwrap_or("<unknown>")
        ))),
    }
}

fn hook_ready_observation(order: &OracleOrderState, hook: &Value) -> Result<Value> {
    let mut ready = base_hook_observation("HookReady", order, value_str(hook, "hookId")?);
    ready.insert(
        "stageIdentifier".to_string(),
        Value::String(value_str(hook, "stageIdentifier")?.to_string()),
    );
    ready.insert(
        "hookName".to_string(),
        Value::String(value_str(hook, "hookName")?.to_string()),
    );
    Ok(Value::Object(ready))
}

pub(crate) fn materialize_stage(
    order: &mut OracleOrderState,
    plan: &Value,
    stage_id: &str,
) -> Result<Vec<Value>> {
    order.materialized_stages.insert(stage_id.to_string(), true);
    let hooks = plan
        .get("compiledHooks")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ReplayError::Message("chain oracle plan missing compiledHooks".to_string())
        })?;
    for hook in hooks {
        if value_str(hook, "stageId")? == stage_id {
            order
                .hook_statuses
                .entry(value_str(hook, "hookId")?.to_string())
                .or_insert_with(HookRuntime::init);
        }
    }
    let mut observations = Vec::new();
    for hook in hooks {
        if value_str(hook, "stageId")? != stage_id {
            continue;
        }
        let hook_id = value_str(hook, "hookId")?;
        let should_flush = order
            .hook_statuses
            .get(hook_id)
            .is_some_and(|runtime| runtime.status == "ready" && !runtime.ready_emitted);
        if !should_flush {
            continue;
        }
        let observation = hook_ready_observation(order, hook)?;
        if let Some(runtime) = order.hook_statuses.get_mut(hook_id) {
            runtime.ready_emitted = true;
        }
        observations.push(observation);
    }
    Ok(observations)
}

pub(crate) fn evaluate_hook(
    order: &mut OracleOrderState,
    plan: &Value,
    hook: &Value,
    now: &str,
) -> Result<Vec<Value>> {
    let hook_id = value_str(hook, "hookId")?;
    let emits_ready = hook_emits_ready(hook)?;
    let is_trigger = hook_is_order_trigger(hook)?;
    let previous = order
        .hook_statuses
        .get(hook_id)
        .cloned()
        .unwrap_or_else(HookRuntime::init);
    if previous.status == "cxl" || previous.status == "ready" {
        return Ok(Vec::new());
    }
    let stage_id = value_str(hook, "stageId")?;
    let stage_materialized = order
        .materialized_stages
        .get(stage_id)
        .copied()
        .unwrap_or(false);

    let instructions = hook
        .get("instructions")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ReplayError::Message(format!("chain oracle hook {hook_id} missing instructions"))
        })?;
    let now_secs = seconds_from_iso(now)?;

    let mut historical_result = None;
    if previous.status == "wait" {
        if let Some(prev_due_iso) = previous.due_at.as_deref() {
            let mut eval_due_at = seconds_from_iso(prev_due_iso)?;
            while eval_due_at > 0 && eval_due_at <= now_secs {
                let stepped = evaluate_instructions_at(order, instructions, eval_due_at, true)?;
                match stepped.state {
                    EvalState::Ready | EvalState::Impossible => {
                        historical_result = Some(stepped);
                        break;
                    }
                    EvalState::Wait => match stepped.ready_at {
                        Some(new_due) if new_due > eval_due_at => {
                            eval_due_at = new_due;
                        }
                        _ => break,
                    },
                    EvalState::NeedsMore => break,
                }
            }
        }
    }
    let result = match historical_result {
        Some(resolved) => resolved,
        None => evaluate_instructions_at(order, instructions, now_secs, false)?,
    };
    let mut next = HookRuntime {
        status: "init".to_string(),
        due_at: None,
        ready_emitted: previous.ready_emitted,
    };
    match result.state {
        EvalState::Impossible => {
            next.status = "cxl".to_string();
        }
        EvalState::Wait => {
            next.status = "wait".to_string();
            next.due_at = result.ready_at.map(crate::render_due_at).transpose()?;
        }
        EvalState::Ready => {
            next.status = "ready".to_string();
        }
        EvalState::NeedsMore => {}
    }
    order
        .hook_statuses
        .insert(hook_id.to_string(), next.clone());

    let mut observations = Vec::new();
    if (previous.status != next.status || previous.due_at != next.due_at) && next.status == "wait" {
        let mut waiting = base_hook_observation("HookStatusChanged", order, hook_id);
        waiting.insert("status".to_string(), Value::String("wait".to_string()));
        if let Some(due_at) = &next.due_at {
            waiting.insert("dueAt".to_string(), Value::String(due_at.clone()));
        }
        observations.push(Value::Object(waiting));
    }
    if previous.status == "wait" && next.status == "init" {
        let mut changed = base_hook_observation("HookStatusChanged", order, hook_id);
        changed.insert("status".to_string(), Value::String("init".to_string()));
        observations.push(Value::Object(changed));
    }
    if previous.status != next.status && next.status == "cxl" {
        let mut changed = base_hook_observation("HookStatusChanged", order, hook_id);
        changed.insert("status".to_string(), Value::String("cxl".to_string()));
        observations.push(Value::Object(changed));
    }
    if next.status == "ready" && !next.ready_emitted {
        if stage_materialized {
            next.ready_emitted = true;
            order.hook_statuses.insert(hook_id.to_string(), next);
            observations.push(hook_ready_observation(order, hook)?);
        } else if is_trigger || emits_ready {
            observations.extend(materialize_stage(order, plan, stage_id)?);
        }
    }
    Ok(observations)
}

pub(crate) fn evaluate_instructions(
    order: &OracleOrderState,
    instructions: &[Value],
    now: &str,
) -> Result<RpnEvalValue<i64>> {
    evaluate_instructions_at(order, instructions, seconds_from_iso(now)?, false)
}

fn evaluate_instructions_at(
    order: &OracleOrderState,
    instructions: &[Value],
    eval_at_secs: i64,
    hide_future_signals: bool,
) -> Result<RpnEvalValue<i64>> {
    let mut ops = Vec::with_capacity(instructions.len());
    for instruction in instructions {
        match value_str(instruction, "op")? {
            "SIGNAL" => {
                let signal_key = value_str(instruction, "signalKey")?;
                let submitted_at = match order.signals.get(signal_key) {
                    Some(signal) => {
                        let ts = seconds_from_iso(value_str(signal, "submittedAt")?)?;
                        if hide_future_signals && ts > eval_at_secs {
                            None
                        } else {
                            Some(ts)
                        }
                    }
                    None => None,
                };
                ops.push(RpnStackOp::Signal { submitted_at });
            }
            "NOT" => ops.push(RpnStackOp::Not),
            "DELAY" => {
                let delay_seconds = value_i64(instruction, "delaySeconds")?;
                ops.push(RpnStackOp::Delay { delay_seconds });
            }
            "AND" | "OR" => {
                let op_name = value_str(instruction, "op")?;
                let arity = value_i64(instruction, "arity")?;
                if arity < 2 {
                    return Err(ReplayError::Message(format!(
                        "malformed instruction plan: {op_name} arity must be at least 2"
                    )));
                }
                let arity = arity as usize;
                if op_name == "AND" {
                    ops.push(RpnStackOp::And { arity });
                } else {
                    ops.push(RpnStackOp::Or { arity });
                }
            }
            other => {
                return Err(ReplayError::Message(format!(
                    "unsupported chain-mode instruction {other}"
                )))
            }
        }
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
