//! 云轨重放走带：按受理因果序把依赖信号事实日志喂给纯函数 kernel，产出 hook_state 口径的期望状态。

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use uvp_hook_dsl::{
    decode_compiled_hook, valid_signal_identity, DecodedCompiledHook, EvalState, Expr, Gate,
};

use crate::{ReplayError, Result};

pub const MAX_REPLAY_STEPS: usize = 10_000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct CloudReplayRequest {
    pub ast: serde_json::Value,
    #[serde(default)]
    pub gate: Option<String>,
    #[serde(default)]
    pub facts: Vec<CloudReplayFact>,
    pub now: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct CloudReplayFact {
    pub signal_name: String,
    pub arrived_at: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudReplayOutcome {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

pub const STATUS_READY: &str = "ready";
pub const STATUS_WAIT: &str = "wait";
pub const STATUS_CXL: &str = "cxl";
pub const STATUS_INIT: &str = "init";

pub fn replay_compiled_hook(request: CloudReplayRequest) -> Result<CloudReplayOutcome> {
    let gate = match request.gate.as_deref() {
        None | Some("") | Some("hook") => Gate::Hook,
        Some("filter") => Gate::Filter,
        Some(other) => {
            return Err(ReplayError::Message(format!(
                "unsupported replay gate: {other:?}"
            )))
        }
    };
    let decoded = decode_compiled_hook(&request.ast, gate)
        .map_err(|err| ReplayError::Message(err.to_string()))?;
    let mut dependencies = BTreeSet::new();
    collect_expr_dependencies(&decoded.expr, &mut dependencies);
    let now = parse_cloud_time(&request.now)?;
    let mut facts = Vec::with_capacity(request.facts.len());
    for fact in &request.facts {
        if !valid_signal_identity(&fact.signal_name) {
            return Err(ReplayError::Message(format!(
                "replay fact signal_name must use stage.signal and be at most 100 characters: {:?}",
                fact.signal_name
            )));
        }
        let arrived_at = parse_cloud_time(&fact.arrived_at)?;
        if arrived_at > now || !dependencies.contains(fact.signal_name.as_str()) {
            continue;
        }
        facts.push((fact.signal_name.clone(), arrived_at));
    }
    facts.sort_by_key(|(_, arrived_at)| *arrived_at);

    let mut signals: BTreeMap<String, DateTime<Utc>> = BTreeMap::new();
    let mut status = STATUS_INIT;
    let mut terminal = false;
    let mut wait_due_at: Option<DateTime<Utc>> = None;
    let mut ready_expires_at: Option<DateTime<Utc>> = None;
    let mut steps = 0usize;
    let mut index = 0usize;
    while index < facts.len() && !terminal {
        let (name, arrived_at) = facts[index].clone();
        signals.entry(name).or_insert(arrived_at);
        index += 1;
        let mut current_at = arrived_at;
        let mut step = eval_step(
            &decoded,
            &signals,
            current_at,
            &mut status,
            &mut terminal,
            &mut wait_due_at,
            &mut ready_expires_at,
            &mut steps,
        )?;
        while !terminal {
            let Some(mut due_at) = next_step_boundary(&decoded, &signals, current_at, &step)?
            else {
                break;
            };
            let expected_state = step.state;
            let mut boundary_cleared = false;
            while index < facts.len() && facts[index].1 < due_at {
                let (name, arrived_at) = facts[index].clone();
                signals.entry(name).or_insert(arrived_at);
                index += 1;
                current_at = arrived_at;
                step = eval_step(
                    &decoded,
                    &signals,
                    current_at,
                    &mut status,
                    &mut terminal,
                    &mut wait_due_at,
                    &mut ready_expires_at,
                    &mut steps,
                )?;
                if terminal || step.state != expected_state {
                    break;
                }
                if let Some(new_due_at) =
                    next_step_boundary(&decoded, &signals, current_at, &step)?
                {
                    if new_due_at != due_at {
                        due_at = new_due_at;
                    }
                } else {
                    boundary_cleared = true;
                    break;
                }
            }
            if terminal || step.state != expected_state {
                continue;
            }
            if boundary_cleared || due_at > now {
                break;
            }
            current_at = due_at;
            step = eval_step(
                &decoded,
                &signals,
                current_at,
                &mut status,
                &mut terminal,
                &mut wait_due_at,
                &mut ready_expires_at,
                &mut steps,
            )?;
        }
    }
    if !terminal {
        eval_step(
            &decoded,
            &signals,
            now,
            &mut status,
            &mut terminal,
            &mut wait_due_at,
            &mut ready_expires_at,
            &mut steps,
        )?;
    }
    let due_at = if status == STATUS_WAIT {
        wait_due_at.map(format_cloud_time)
    } else {
        None
    };
    let expires_at = if status == STATUS_READY {
        ready_expires_at.map(format_cloud_time)
    } else {
        None
    };
    Ok(CloudReplayOutcome {
        status,
        due_at,
        expires_at,
    })
}

fn next_step_boundary(
    decoded: &DecodedCompiledHook,
    signals: &BTreeMap<String, DateTime<Utc>>,
    at: DateTime<Utc>,
    step: &uvp_hook_dsl::HookEval,
) -> Result<Option<DateTime<Utc>>> {
    match step.state {
        EvalState::Wait => {
            let Some(wait_due) = step.ready_at else {
                return Ok(None);
            };
            let inner_due = decoded
                .min_active_delay_due(signals, at)
                .map_err(|err| ReplayError::Message(err.to_string()))?;
            if let Some(inner_due) = inner_due {
                if inner_due < wait_due {
                    return Ok(Some(inner_due));
                }
            }
            Ok(Some(wait_due))
        }
        EvalState::Ready => next_ready_boundary(decoded, signals, at, step),
        EvalState::NeedsMore => decoded
            .min_active_delay_due(signals, at)
            .map_err(|err| ReplayError::Message(err.to_string())),
        EvalState::Impossible => Ok(None),
    }
}

fn next_ready_boundary(
    decoded: &DecodedCompiledHook,
    signals: &BTreeMap<String, DateTime<Utc>>,
    at: DateTime<Utc>,
    step: &uvp_hook_dsl::HookEval,
) -> Result<Option<DateTime<Utc>>> {
    let inner_delay_due = decoded
        .min_active_delay_due(signals, at)
        .map_err(|err| ReplayError::Message(err.to_string()))?;
    Ok([step.expires_at, inner_delay_due]
        .into_iter()
        .flatten()
        .min())
}

fn eval_step(
    decoded: &DecodedCompiledHook,
    signals: &BTreeMap<String, DateTime<Utc>>,
    at: DateTime<Utc>,
    status: &mut &'static str,
    terminal: &mut bool,
    wait_due_at: &mut Option<DateTime<Utc>>,
    ready_expires_at: &mut Option<DateTime<Utc>>,
    steps: &mut usize,
) -> Result<uvp_hook_dsl::HookEval> {
    if *steps >= MAX_REPLAY_STEPS {
        return Err(ReplayError::Message(format!(
            "replay step budget exceeded ({MAX_REPLAY_STEPS})"
        )));
    }
    *steps += 1;
    let evaluated = decoded
        .eval(signals, at)
        .map_err(|err| ReplayError::Message(err.to_string()))?;
    match evaluated.state {
        EvalState::Ready => {
            *status = STATUS_READY;
            *terminal = evaluated.ready_at.is_some();
            *wait_due_at = None;
            *ready_expires_at = if *terminal {
                None
            } else {
                evaluated.expires_at
            };
        }
        EvalState::Impossible => {
            *status = STATUS_CXL;
            *terminal = true;
            *wait_due_at = None;
            *ready_expires_at = None;
        }
        EvalState::Wait => {
            *status = STATUS_WAIT;
            *wait_due_at = evaluated.ready_at;
            *ready_expires_at = None;
        }
        EvalState::NeedsMore => {
            *status = STATUS_INIT;
            *wait_due_at = None;
            *ready_expires_at = None;
        }
    }
    Ok(evaluated)
}

fn collect_expr_dependencies<'a>(expr: &'a Expr, out: &mut BTreeSet<&'a str>) {
    match expr {
        Expr::Signal(name) => {
            out.insert(name.as_str());
        }
        Expr::Not(inner) | Expr::Delay { expr: inner, .. } => {
            collect_expr_dependencies(inner, out);
        }
        Expr::And(terms) | Expr::Or(terms) => {
            for term in terms {
                collect_expr_dependencies(term, out);
            }
        }
    }
}

fn format_cloud_time(ts: DateTime<Utc>) -> String {
    let fmt = if ts.timestamp_subsec_nanos().is_multiple_of(1_000_000) {
        SecondsFormat::Millis
    } else {
        SecondsFormat::AutoSi
    };
    ts.to_rfc3339_opts(fmt, true)
}

fn parse_cloud_time(value: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|timestamp| timestamp.with_timezone(&Utc))
        .map_err(|err| ReplayError::Message(format!("invalid replay timestamp {value:?}: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use uvp_hook_dsl::{parse_hook, ParseHookRequest, Profile};

    fn compiled_ast(hook: &str) -> serde_json::Value {
        let output = parse_hook(ParseHookRequest {
            profile: Profile::CloudCompat,
            gate: Gate::Hook,
            hook_name: "TEST".to_string(),
            hook: hook.to_string(),
        })
        .expect("test hook must compile");
        output.ast
    }

    fn iso(seconds_ago: i64) -> String {
        (Utc::now() - chrono::Duration::seconds(seconds_ago))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    fn walk(hook: &str, facts: &[(&str, String)], now: &str) -> Result<CloudReplayOutcome> {
        replay_compiled_hook(CloudReplayRequest {
            ast: compiled_ast(hook),
            gate: None,
            facts: facts
                .iter()
                .map(|(name, arrived_at)| CloudReplayFact {
                    signal_name: (*name).to_string(),
                    arrived_at: arrived_at.clone(),
                })
                .collect(),
            now: now.to_string(),
        })
    }

    const READY_FIRST: &str = "b.ready & ~b.rejected";
    const HOLD: &str = "b.approved + 1h & ~b.rejected";

    #[test]
    fn terminal_ready_absorbs_late_negative_dependency() {
        let outcome = walk(
            READY_FIRST,
            &[("b.ready", iso(3600)), ("b.rejected", iso(1800))],
            &iso(0),
        )
        .expect("replay must succeed");
        assert_eq!(outcome.status, STATUS_READY);
    }

    #[test]
    fn negative_dependency_wins_when_it_arrives_first() {
        let outcome = walk(
            READY_FIRST,
            &[("b.rejected", iso(3600)), ("b.ready", iso(1800))],
            &iso(0),
        )
        .expect("replay must succeed");
        assert_eq!(outcome.status, STATUS_CXL);
    }

    #[test]
    fn maturity_before_late_negative_adjudicates_terminal_ready() {
        let outcome = walk(
            HOLD,
            &[("b.approved", iso(3 * 3600)), ("b.rejected", iso(3600))],
            &iso(0),
        )
        .expect("replay must succeed");
        assert_eq!(outcome.status, STATUS_READY);
    }

    #[test]
    fn negative_before_maturity_adjudicates_cxl_at_arrival() {
        let outcome = walk(
            HOLD,
            &[("b.approved", iso(3 * 3600)), ("b.rejected", iso(150 * 60))],
            &iso(0),
        )
        .expect("replay must succeed");
        assert_eq!(outcome.status, STATUS_CXL);
    }

    #[test]
    fn unexpired_wait_closes_as_wait_at_now() {
        let outcome = walk(
            "b.approved + 1h",
            &[("b.approved", "2026-04-27T00:00:00.000Z".to_string())],
            "2026-04-27T00:30:00.000Z",
        )
        .expect("replay must succeed");
        assert_eq!(outcome.status, STATUS_WAIT);
        assert_eq!(outcome.due_at.as_deref(), Some("2026-04-27T01:00:00.000Z"));
    }

    #[test]
    fn matured_wait_without_poke_closes_terminal_at_now() {
        let outcome = walk(
            "b.approved + 1h",
            &[("b.approved", iso(3 * 3600))],
            &iso(0),
        )
        .expect("replay must succeed");
        assert_eq!(outcome.status, STATUS_READY);
        assert_eq!(outcome.due_at, None);
    }

    #[test]
    fn empty_fact_log_stays_non_terminal() {
        let outcome = walk(READY_FIRST, &[], &iso(0)).expect("replay must succeed");
        assert_eq!(outcome.status, STATUS_INIT);
        assert_eq!(outcome.due_at, None);
    }

    #[test]
    fn facts_beyond_dependency_set_do_not_change_the_verdict() {
        let outcome = walk(
            READY_FIRST,
            &[("b.ready", iso(3600)), ("b.unrelated", iso(1800))],
            &iso(0),
        )
        .expect("replay must succeed");
        assert_eq!(outcome.status, STATUS_READY);
    }

    #[test]
    fn out_of_order_facts_are_normalized_into_the_same_walk() {
        let hook = "b.approved + 2h";
        let ordered = walk(
            hook,
            &[("b.approved", iso(10000)), ("b.approved", iso(5000))],
            &iso(0),
        )
        .expect("replay must succeed");
        let reversed = walk(
            hook,
            &[("b.approved", iso(5000)), ("b.approved", iso(10000))],
            &iso(0),
        )
        .expect("replay must succeed");
        assert_eq!(ordered.status, reversed.status);
        assert_eq!(
            reversed.status, STATUS_READY,
            "earliest arrival (T-10000s) must win regardless of feed order"
        );
    }

    #[test]
    fn or_delay_shortening_refreshes_decision_at() {
        let outcome = walk(
            "(a.start + 4h | b.fast + 1h) & ~c.cancel",
            &[
                ("a.start", iso(10800)),
                ("b.fast", iso(7200)),
                ("c.cancel", iso(1800)),
            ],
            &iso(0),
        )
        .expect("replay must succeed");
        assert_eq!(outcome.status, STATUS_READY);
    }

    #[test]
    fn negative_after_exact_due_does_not_cancel_matured_delay() {
        let outcome = walk(
            "b.approved + 5s & ~b.rejected",
            &[
                ("b.approved", "2026-04-27T00:00:00.000Z".to_string()),
                ("b.rejected", "2026-04-27T00:00:05.001Z".to_string()),
            ],
            "2026-04-27T00:00:10.000Z",
        )
        .expect("replay must succeed");
        assert_eq!(outcome.status, STATUS_READY);
    }

    #[test]
    fn negative_at_exact_due_does_not_cancel_matured_delay() {
        let facts = [
            ("b.approved", "2026-04-27T00:00:00.000Z".to_string()),
            ("b.rejected", "2026-04-27T00:00:05.000Z".to_string()),
        ];
        let at_due = walk(
            "b.approved + 5s & ~b.rejected",
            &facts,
            "2026-04-27T00:00:05.000Z",
        )
        .expect("replay at exact due must succeed");
        assert_eq!(at_due.status, STATUS_READY);

        let after_due = walk(
            "b.approved + 5s & ~b.rejected",
            &facts,
            "2026-04-27T00:00:10.000Z",
        )
        .expect("replay after exact due must succeed");
        assert_eq!(after_due.status, STATUS_READY);

        let positive_at_due = walk(
            "b.approved + 5s & b.confirmed",
            &[
                ("b.approved", "2026-04-27T00:00:00.000Z".to_string()),
                ("b.confirmed", "2026-04-27T00:00:05.000Z".to_string()),
            ],
            "2026-04-27T00:00:05.000Z",
        )
        .expect("positive fact at exact due must still be consumed");
        assert_eq!(positive_at_due.status, STATUS_READY);
    }

    #[test]
    fn unrelated_fact_before_due_with_negative_keeps_cxl() {
        let outcome = walk(
            "b.approved + 5s & ~b.rejected",
            &[
                ("b.approved", "2026-04-27T00:00:00.000Z".to_string()),
                ("b.unrelated", "2026-04-27T00:00:04.999Z".to_string()),
                ("b.rejected", "2026-04-27T00:00:04.999Z".to_string()),
            ],
            "2026-04-27T00:00:10.000Z",
        )
        .expect("replay must succeed");
        assert_eq!(outcome.status, STATUS_CXL);
    }

    #[test]
    fn replay_adjudicates_at_exact_due_without_maturity_slack() {
        let hook = "(a.start + 5s) & ~(c.veto + 5s)";
        let facts = [
            ("a.start", "2026-04-27T00:00:00.000Z".to_string()),
            ("c.veto", "2026-04-27T00:00:00.0005Z".to_string()),
        ];
        let before_due =
            walk(hook, &facts, "2026-04-27T00:00:04.9999Z").expect("replay before due_at");
        assert_eq!(before_due.status, STATUS_WAIT);
        assert_eq!(before_due.due_at.as_deref(), Some("2026-04-27T00:00:05.000Z"));
        let at_due = walk(hook, &facts, "2026-04-27T00:00:05.000Z").expect("replay at due_at");
        assert_eq!(at_due.status, STATUS_READY);
        assert_eq!(at_due.due_at, None);

        let same_due_facts = [
            ("a.start", "2026-04-27T00:00:00.000Z".to_string()),
            ("c.veto", "2026-04-27T00:00:00.000Z".to_string()),
        ];
        let same_due =
            walk(hook, &same_due_facts, "2026-04-27T00:00:05.000Z").expect("replay at tied due");
        assert_eq!(same_due.status, STATUS_CXL);
        assert_eq!(same_due.due_at, None);
    }

    #[test]
    fn wait_shifting_to_later_deadline_replaces_stale_due_at() {
        let outcome = walk(
            "((a.start + 10s) & ~a.cancel) | (b.fast & ~b.veto) | (c.slow + 60s)",
            &[
                ("a.start", "2026-04-27T00:00:00.000Z".to_string()),
                ("c.slow", "2026-04-27T00:00:00.000Z".to_string()),
                ("a.cancel", "2026-04-27T00:00:05.000Z".to_string()),
                ("b.fast", "2026-04-27T00:00:10.0002Z".to_string()),
                ("b.veto", "2026-04-27T00:00:10.0005Z".to_string()),
            ],
            "2026-04-27T00:00:20.000Z",
        )
        .expect("replay must succeed");
        assert_eq!(outcome.status, STATUS_READY);
    }

    #[test]
    fn malformed_ast_fails_loudly() {
        let err = replay_compiled_hook(CloudReplayRequest {
            ast: json!({"bogus": 1, "condition": {"kind": "signal", "signalName": "a.b"}}),
            gate: None,
            facts: vec![],
            now: iso(0),
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("unsupported field"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn malformed_fact_identity_fails_loudly() {
        let err = walk(
            READY_FIRST,
            &[("not-a-two-part-signal", iso(3600))],
            &iso(0),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("signal") || err.to_string().contains("stage"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn filter_gate_replays_bare_veto_and_rejects_unknown_gate() {
        let ast = parse_hook(ParseHookRequest {
            profile: Profile::CloudCompat,
            gate: Gate::Filter,
            hook_name: "DOCK".to_string(),
            hook: "~(b.cancel + 5s)".to_string(),
        })
        .expect("filter expression must compile")
        .ast;

        let default_hook_err = replay_compiled_hook(CloudReplayRequest {
            ast: ast.clone(),
            gate: None,
            facts: vec![],
            now: iso(0),
        })
        .unwrap_err();
        assert!(
            default_hook_err.to_string().contains("decaying")
                || default_hook_err.to_string().contains("AND"),
            "unexpected default hook gate error: {default_hook_err}"
        );

        let filtered = replay_compiled_hook(CloudReplayRequest {
            ast: ast.clone(),
            gate: Some("filter".to_string()),
            facts: vec![],
            now: iso(0),
        })
        .expect("filter gate must replay bare veto");
        assert_eq!(filtered.status, STATUS_READY);

        let unknown_err = replay_compiled_hook(CloudReplayRequest {
            ast,
            gate: Some("bogus".to_string()),
            facts: vec![],
            now: iso(0),
        })
        .unwrap_err();
        assert!(
            unknown_err.to_string().contains("gate") || unknown_err.to_string().contains("bogus"),
            "unexpected unknown gate error: {unknown_err}"
        );
    }

    #[test]
    fn nested_and_wait_does_not_wake_early_for_decaying_veto_expiry() {
        let hook = "(a.s + 10s) & ~(v.s + 15s) & (c.s + 20s)";
        let t0 = "2026-04-27T00:00:00.000Z".to_string();
        let facts = [("a.s", t0.clone()), ("v.s", t0.clone()), ("c.s", t0)];

        let waiting =
            walk(hook, &facts, "2026-04-27T00:00:05.000Z").expect("wait before veto expiry");
        assert_eq!(waiting.status, STATUS_WAIT);
        assert_eq!(waiting.due_at.as_deref(), Some("2026-04-27T00:00:20.000Z"));

        let expired = walk(hook, &facts, "2026-04-27T00:00:20.001Z")
            .expect("cxl when evaluated at delay maturity boundary");
        assert_eq!(expired.status, STATUS_CXL);
        assert_eq!(expired.due_at, None);
    }
}
