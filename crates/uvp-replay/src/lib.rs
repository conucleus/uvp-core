//! uvp-replay：重放 oracle 家族。链轨（`facts/`、`transition/`、
//! `snapshot/`）以链上事件流重演求值做观察级 diff；云轨（`cloud/`）以
//! DB 事实日志逐点求值复现在线裁决时间线，产出 hook_state 口径的期望
//! 状态。crate 根保留入口（replay_json/replay_chain_events/
//! replay_compiled_hook_json）、请求信封、跨模块共享的 JSON/时间读取
//! 辅助与公共导出。

use chrono::{DateTime, TimeZone, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use thiserror::Error;

pub mod cloud;
mod facts;
mod snapshot;
mod transition;

pub use cloud::{
    replay_compiled_hook, CloudReplayFact, CloudReplayOutcome, CloudReplayRequest, STATUS_CXL,
    STATUS_INIT, STATUS_READY, STATUS_WAIT,
};

use facts::{
    order_key, validate_plan_registration_gates, OracleOrderState, OracleState, OrderTriggerRecord,
};
use snapshot::compare_hook_observations;
use transition::{
    absorb_chain_observation, evaluate_timer_hook, materialize_stage, record_signal_and_evaluate,
    verify_order_trigger_consistency,
};

#[cfg(test)]
mod tests;

#[cfg(test)]
use snapshot::{hook_observation_key, same_hook_observation};
#[cfg(test)]
use transition::{evaluate_hook, evaluate_instructions, evaluate_rpn_ops_for_replay};
#[cfg(test)]
use uvp_hook_dsl::rpn::RpnStackOp;
#[cfg(test)]
use uvp_hook_dsl::EvalState;

#[derive(Debug, Error)]
pub enum ReplayError {
    #[error("{0}")]
    Message(String),
}

type Result<T> = std::result::Result<T, ReplayError>;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ReplayRequest {
    #[serde(default)]
    events: Option<Vec<Value>>,
    #[serde(default)]
    options: ReplayOptions,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ReplayOptions {
    #[serde(default)]
    sort: Option<bool>,
    #[serde(default)]
    strict: Option<bool>,
}

pub fn replay_json(input: &str) -> String {
    let result = parse_replay_request(input).and_then(|(events, options)| {
        let result = replay_chain_events(events, &options)?;
        if options.strict.unwrap_or(true)
            && result
                .get("mismatches")
                .and_then(Value::as_array)
                .is_some_and(|items| !items.is_empty())
        {
            return Err(ReplayError::Message(format!(
                "chain replay mismatched {} hook observation(s)",
                result
                    .get("mismatches")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len)
            )));
        }
        Ok(result)
    });
    envelope_json(result)
}

pub fn replay_compiled_hook_json(input: &str) -> String {
    let result = serde_json::from_str::<cloud::CloudReplayRequest>(input)
        .map_err(|err| ReplayError::Message(format!("invalid cloud replay request: {err}")))
        .and_then(replay_compiled_hook)
        .and_then(|outcome| {
            serde_json::to_value(outcome).map_err(|err| {
                ReplayError::Message(format!("serialize cloud replay outcome: {err}"))
            })
        });
    envelope_json(result)
}

pub fn replay_chain_events(mut events: Vec<Value>, options: &ReplayOptions) -> Result<Value> {
    if options.sort.unwrap_or(true) {
        for event in &events {
            for key in ["blockNumber", "logIndex"] {
                value_i64(event, key).map_err(|err| {
                    ReplayError::Message(format!(
                        "chain oracle event {} (sorting refuses to fold a non-integer to 0): {err}",
                        value_str(event, "eventName").unwrap_or("<unknown>")
                    ))
                })?;
            }
        }
        events.sort_by(|left, right| {
            event_i64(left, "blockNumber")
                .cmp(&event_i64(right, "blockNumber"))
                .then(event_i64(left, "logIndex").cmp(&event_i64(right, "logIndex")))
        });
    }

    let mut state = OracleState::default();
    let mut expected = Vec::new();
    let mut observed = Vec::new();
    let mut extra_mismatches = Vec::new();
    let mut last_status_observations: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();

    for event in &events {
        let event_name = value_str(event, "eventName")?;
        match event_name {
            "PlanRegistered" => {
                let plan = event.get("plan").cloned().ok_or_else(|| {
                    ReplayError::Message("PlanRegistered.plan is required".to_string())
                })?;
                let plan_id = value_str(&plan, "planId")?.to_string();
                validate_plan_registration_gates(&plan)?;
                state.plans.insert(plan_id, plan);
            }
            "OrderRegistered" => {
                let plan_id = value_str(event, "planId")?.to_string();
                let zhixu_id = value_str(event, "zhixuId")?.to_string();
                let order_id = value_str(event, "orderId")?.to_string();
                let key = order_key(&plan_id, &order_id);
                if let Some(existing) = state.orders.get(&key) {
                    if existing.zhixu_id != zhixu_id {
                        return Err(ReplayError::Message(format!(
                            "duplicate OrderRegistered for {key} carries a different zhixuId ({} != {}): a contradictory event stream",
                            existing.zhixu_id, zhixu_id
                        )));
                    }
                } else {
                    state.orders.insert(
                        key,
                        OracleOrderState {
                            plan_id,
                            zhixu_id,
                            order_id,
                            ..OracleOrderState::default()
                        },
                    );
                }
            }
            "SignalSubmitted" => {
                observed.extend(record_signal_and_evaluate(
                    &mut state,
                    event,
                    &mut extra_mismatches,
                )?);
            }
            "TimerPoked" => {
                observed.extend(evaluate_timer_hook(
                    &mut state,
                    event,
                    &mut extra_mismatches,
                )?);
            }
            "HookReady" | "HookStatusChanged" => {
                absorb_chain_observation(
                    &state,
                    &mut expected,
                    &mut last_status_observations,
                    event,
                )?;
            }
            "StageMaterialized" => {
                let plan_id = value_str(event, "planId")?;
                let order_id = value_str(event, "orderId")?;
                let stage_id = value_str(event, "stageId")?;
                let plan = state.plans.get(plan_id).cloned().ok_or_else(|| {
                    ReplayError::Message(format!("chain oracle missing plan {plan_id}"))
                })?;
                let order = state
                    .orders
                    .get_mut(&order_key(plan_id, order_id))
                    .ok_or_else(|| {
                        ReplayError::Message(format!(
                            "chain oracle missing order {plan_id}:{order_id}"
                        ))
                    })?;
                observed.extend(materialize_stage(order, &plan, stage_id)?);
            }
            "OrderTriggered" => {
                let plan_id = value_str(event, "planId")?;
                let order_id = value_str(event, "orderId")?;
                let okey = order_key(plan_id, order_id);
                let record = OrderTriggerRecord {
                    transaction_hash: value_str(event, "transactionHash")?.to_string(),
                    trigger_hook_id: event
                        .get("triggerHookId")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    source_id: event
                        .get("sourceId")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    signal_id: event
                        .get("signalId")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                };
                match state.order_triggers.get(&okey) {
                    Some(existing) if existing.transaction_hash != record.transaction_hash => {
                        return Err(ReplayError::Message(format!(
                            "duplicate OrderTriggered for {okey} carries a different transactionHash ({} != {}): a contradictory event stream",
                            existing.transaction_hash, record.transaction_hash
                        )));
                    }
                    Some(existing) if *existing != record => {
                        return Err(ReplayError::Message(format!(
                            "duplicate OrderTriggered for {okey} carries conflicting trigger metadata: a contradictory event stream"
                        )));
                    }
                    Some(_) => {}
                    None => {
                        if let Some(birth) = state
                            .orders
                            .get(&okey)
                            .and_then(|order| order.birth_signal.as_ref())
                        {
                            verify_order_trigger_consistency(
                                plan_id,
                                order_id,
                                &record,
                                birth,
                                &mut extra_mismatches,
                            );
                        }
                        state.order_triggers.insert(okey, record);
                    }
                }
            }
            "OrderMaterialized" => {}
            other => {
                return Err(ReplayError::Message(format!(
                    "unsupported chain-mode value {other}"
                )))
            }
        }
    }

    let mut mismatches = compare_hook_observations(&expected, &observed);
    mismatches.extend(extra_mismatches);
    Ok(json!({
        "state": state.to_json(),
        "expected": expected,
        "observed": observed,
        "mismatches": mismatches,
    }))
}

fn parse_replay_request(input: &str) -> Result<(Vec<Value>, ReplayOptions)> {
    let value: Value = serde_json::from_str(input)
        .map_err(|err| ReplayError::Message(format!("invalid replay request: {err}")))?;
    if let Some(items) = value.as_array() {
        return Ok((items.clone(), ReplayOptions::default()));
    }
    let request: ReplayRequest = serde_json::from_value(value)
        .map_err(|err| ReplayError::Message(format!("invalid replay request: {err}")))?;
    let events = request.events.ok_or_else(|| {
        ReplayError::Message("replay request is missing the required \"events\" field".to_string())
    })?;
    Ok((events, request.options))
}

fn chain_event_id(event: &Value) -> Result<String> {
    Ok(format!(
        "{}:{}:{}",
        value_i64(event, "blockNumber")?,
        value_i64(event, "logIndex")?,
        value_str(event, "transactionHash")?
    ))
}

fn seconds_from_iso(value: &str) -> Result<i64> {
    DateTime::parse_from_rfc3339(value)
        .map(|timestamp| timestamp.timestamp())
        .map_err(|_| ReplayError::Message(format!("invalid chain oracle timestamp {value}")))
}

fn iso_from_seconds(value: i64) -> Option<String> {
    Some(
        Utc.timestamp_opt(value, 0)
            .single()?
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    )
}

fn render_due_at(seconds: i64) -> Result<String> {
    iso_from_seconds(seconds).ok_or_else(|| {
        ReplayError::Message(format!(
            "wait dueAt {seconds} cannot be rendered as a timestamp (delay horizon out of the renderable range): refusing to fold to an undated permanent wait"
        ))
    })
}

fn field_eq(left: &Value, right: &Value, key: &str) -> bool {
    left.get(key) == right.get(key)
}

fn value_str<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ReplayError::Message(format!("{key} must be a string")))
}

fn value_i64(value: &Value, key: &str) -> Result<i64> {
    value
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| ReplayError::Message(format!("{key} must be an integer")))
}

fn event_i64(value: &Value, key: &str) -> i64 {
    value.get(key).and_then(Value::as_i64).unwrap_or(0)
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Envelope {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostics: Option<Vec<Diagnostic>>,
}

#[derive(Debug, serde::Serialize)]
struct Diagnostic {
    message: String,
}

fn envelope_json(result: Result<Value>) -> String {
    let envelope = match result {
        Ok(value) => Envelope {
            ok: true,
            value: Some(value),
            diagnostics: None,
        },
        Err(err) => Envelope {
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
