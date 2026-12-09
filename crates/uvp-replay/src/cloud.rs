//! 云轨重放走带：把云侧持久化的事实日志（依赖信号集，按受理因果序）
//! 逐条喂给纯函数 kernel，复现在线裁决的时间线，产出 hook_state 口径的
//! 期望状态。与 `transition/`（链轨事件 oracle）同属重放 oracle 家族：
//! 链轨以链上事件流为真理源做观察级 diff，云轨以 DB 事实日志为真理源
//! 做终态 diff——两者输入域与输出域互不重叠，不共享状态模型。

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use uvp_hook_dsl::{
    decode_compiled_hook, valid_signal_identity, DecodedCompiledHook, EvalState, Gate,
};

use crate::{ReplayError, Result};

const MATURITY_DECISION_SLACK_MS: i64 = 1;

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
        if arrived_at > now {
            continue;
        }
        facts.push((fact.signal_name.clone(), arrived_at));
    }
    // 走带防线：按 arrived_at 稳定排序。entry().or_insert 的「保最早」语
    // 义保的是先见值而非最小值——若调用方喂入乱序（后到事实时刻更早），
    // or_insert 会把较晚时刻钉进信号集，与 eval API 的保最早分叉。生产
    // 调用方（云轨 fact log 查询）已按受理序升序喂入，此排序对合法输入
    // 是幂等防线；稳定排序同时刻重复事实保持受理序，先见语义不变。
    facts.sort_by_key(|(_, arrived_at)| *arrived_at);

    let mut signals: BTreeMap<String, DateTime<Utc>> = BTreeMap::new();
    let mut status = STATUS_INIT;
    let mut terminal = false;
    let mut in_maturity_grace = false;
    let mut wait_due_at: Option<DateTime<Utc>> = None;
    let mut index = 0usize;
    while index < facts.len() {
        if terminal {
            break;
        }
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
        )?;
        while !terminal {
            let (mut due_at, slack_ms) = match step.state {
                EvalState::Wait => {
                    let Some(due_at) = step.ready_at else {
                        break;
                    };
                    (due_at, MATURITY_DECISION_SLACK_MS)
                }
                EvalState::Ready => {
                    let Some(boundary) =
                        next_ready_boundary(&decoded, &signals, current_at, &step)?
                    else {
                        break;
                    };
                    (boundary, 0)
                }
                EvalState::Impossible | EvalState::NeedsMore => break,
            };
            let mut decision_at = decision_time(due_at, slack_ms)?;
            let expected_state = step.state;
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
                )?;
                if terminal || step.state != expected_state {
                    break;
                }
                let next_due = match expected_state {
                    EvalState::Wait => step.ready_at,
                    EvalState::Ready => next_ready_boundary(&decoded, &signals, current_at, &step)?,
                    EvalState::Impossible | EvalState::NeedsMore => None,
                };
                if let Some(new_due_at) = next_due {
                    if new_due_at != due_at {
                        due_at = new_due_at;
                        decision_at = decision_time(due_at, slack_ms)?;
                    }
                } else {
                    break;
                }
            }
            if terminal || step.state != expected_state {
                continue;
            }
            if expected_state == EvalState::Ready
                && next_ready_boundary(&decoded, &signals, current_at, &step)?.is_none()
            {
                break;
            }
            if decision_at > now {
                // 处于 [due_at, due_at + 1ms) 宽限窗内或尚未到达 due_at：保持 wait，
                // 不超前时钟求值、也不在宽限窗内提前截断为 now 造成 ready↔cxl 非单调翻转。
                if slack_ms > 0 && now >= due_at {
                    in_maturity_grace = true;
                    wait_due_at = Some(due_at);
                }
                break;
            }
            while index < facts.len() && facts[index].1 <= decision_at {
                let (name, arrived_at) = facts[index].clone();
                signals.entry(name).or_insert(arrived_at);
                index += 1;
            }
            current_at = decision_at;
            step = eval_step(
                &decoded,
                &signals,
                current_at,
                &mut status,
                &mut terminal,
                &mut wait_due_at,
            )?;
        }
        if in_maturity_grace {
            break;
        }
    }
    if !terminal && !in_maturity_grace {
        eval_step(
            &decoded,
            &signals,
            now,
            &mut status,
            &mut terminal,
            &mut wait_due_at,
        )?;
    }
    let due_at = if status == STATUS_WAIT {
        wait_due_at.map(format_cloud_time)
    } else {
        None
    };
    Ok(CloudReplayOutcome { status, due_at })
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

fn decision_time(due_at: DateTime<Utc>, slack_ms: i64) -> Result<DateTime<Utc>> {
    if slack_ms == 0 {
        return Ok(due_at);
    }
    due_at
        .checked_add_signed(chrono::Duration::milliseconds(slack_ms))
        .ok_or_else(|| {
            ReplayError::Message(
                "maturity decision point overflows the replay timestamp range".to_string(),
            )
        })
}

fn eval_step(
    decoded: &DecodedCompiledHook,
    signals: &BTreeMap<String, DateTime<Utc>>,
    at: DateTime<Utc>,
    status: &mut &'static str,
    terminal: &mut bool,
    wait_due_at: &mut Option<DateTime<Utc>>,
) -> Result<uvp_hook_dsl::HookEval> {
    let evaluated = decoded
        .eval(signals, at)
        .map_err(|err| ReplayError::Message(err.to_string()))?;
    match evaluated.state {
        EvalState::Ready => {
            *status = STATUS_READY;
            *terminal = evaluated.ready_at.is_some();
            *wait_due_at = None;
        }
        EvalState::Impossible => {
            *status = STATUS_CXL;
            *terminal = true;
            *wait_due_at = None;
        }
        EvalState::Wait => {
            *status = STATUS_WAIT;
            *wait_due_at = evaluated.ready_at;
        }
        EvalState::NeedsMore => {
            *status = STATUS_INIT;
            *wait_due_at = None;
        }
    }
    Ok(evaluated)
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

    fn cloud_ast(hook: &str) -> serde_json::Value {
        let output = parse_hook(ParseHookRequest {
            profile: Profile::CloudCompat,
            gate: Gate::Hook,
            hook_name: "TEST".to_string(),
            hook: hook.to_string(),
        })
        .expect("test hook must compile");
        output.cloud_ast
    }

    fn iso(seconds_ago: i64) -> String {
        (Utc::now() - chrono::Duration::seconds(seconds_ago))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    fn walk(hook: &str, facts: &[(&str, String)], now: &str) -> Result<CloudReplayOutcome> {
        replay_compiled_hook(CloudReplayRequest {
            ast: cloud_ast(hook),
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

    const READY_FIRST: &str = "src::b.ready & ~b.rejected";
    const HOLD: &str = "src::b.approved + 1h & ~b.rejected";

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
            "src::b.approved + 1h",
            &[("b.approved", "2026-04-27T00:00:00.000Z".to_string())],
            "2026-04-27T00:30:00.000Z",
        )
        .expect("replay must succeed");
        assert_eq!(outcome.status, STATUS_WAIT);
        assert_eq!(outcome.due_at.as_deref(), Some("2026-04-27T01:00:00.000Z"));
        let serialized = serde_json::to_value(&outcome).expect("serialize outcome");
        assert_eq!(serialized["dueAt"], "2026-04-27T01:00:00.000Z");
    }

    #[test]
    fn matured_wait_without_poke_closes_terminal_at_now() {
        let outcome = walk(
            "src::b.approved + 1h",
            &[("b.approved", iso(3 * 3600))],
            &iso(0),
        )
        .expect("replay must succeed");
        assert_eq!(outcome.status, STATUS_READY);
        assert_eq!(outcome.due_at, None);
        let serialized = serde_json::to_value(&outcome).expect("serialize outcome");
        assert!(serialized.get("dueAt").is_none());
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
    fn re_arrival_is_inert_for_the_pending_window() {
        let outcome = walk(
            "src::b.approved + 2h",
            &[("b.approved", iso(3600)), ("b.approved", iso(1800))],
            &iso(0),
        )
        .expect("replay must succeed");
        assert_eq!(outcome.status, STATUS_WAIT);
    }

    #[test]
    fn duplicate_fact_keeps_the_earliest_arrival_like_the_eval_api() {
        // 首条事实 T-10000s 的 +2h 成熟于 T-2800s（已过），重复事实 T-5000s
        // 落在其后且自身 +2h（T+2200s）超出 now：保留最早到达时间须裁决 READY，
        // 若误按后到覆盖则给 WAIT。
        let outcome = walk(
            "src::b.approved + 2h",
            &[("b.approved", iso(10000)), ("b.approved", iso(5000))],
            &iso(0),
        )
        .expect("replay must succeed");
        assert_eq!(
            outcome.status, STATUS_READY,
            "重复事实归约须与 eval API 同语义（保留最早 received_at）"
        );
    }

    #[test]
    fn out_of_order_facts_are_normalized_into_the_same_walk() {
        // 排序防线钉：乱序喂入（后到事实时刻更早）与正序喂入必须归约到
        // 同一条走带——否则 or_insert 的「保最早」只是在保先见，语义正
        // 确性将依赖调用方的排序纪律。
        let hook = "src::b.approved + 2h";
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
        // 判别形状：a.start 在 T-10800s 落地，+4h 到期于 T+3600s；随后 b.fast
        // 在 T-7200s 落地，+1h 到期于 T-3600s（ready_at 缩短）；c.cancel 在
        // T-1800s 落地。若内层 Wait 循环不刷新 decision_at，会继续吞掉 T-1800s
        // 的 c.cancel 判成 CXL；刷新后在 T-3600s+slack 裁决 READY。
        let outcome = walk(
            "src::(a.start + 4h | b.fast + 1h) & ~c.cancel",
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
    fn grace_window_is_not_pierced_by_unrelated_fact_before_negative() {
        let outcome = walk(
            "src::b.approved + 5s & ~b.rejected",
            &[
                ("b.approved", "2026-04-27T00:00:00.000Z".to_string()),
                ("b.unrelated", "2026-04-27T00:00:05.000Z".to_string()),
                ("b.rejected", "2026-04-27T00:00:05.001Z".to_string()),
            ],
            "2026-04-27T00:00:10.000Z",
        )
        .expect("replay must succeed");
        assert_eq!(outcome.status, STATUS_CXL);
    }

    #[test]
    fn replay_does_not_evaluate_past_now_within_maturity_slack() {
        let hook = "src::(a.start + 5s) & ~(c.veto + 5s)";
        let facts = [
            ("a.start", "2026-04-27T00:00:00.000Z".to_string()),
            ("c.veto", "2026-04-27T00:00:00.0005Z".to_string()),
        ];
        // 在 [due_at, due_at + 1ms) 宽限窗内保持 wait，不提前落盘 ready，也不超前时钟求值。
        let at_due = walk(hook, &facts, "2026-04-27T00:00:05.000Z").expect("replay at due_at");
        assert_eq!(at_due.status, STATUS_WAIT);
        assert_eq!(at_due.due_at.as_deref(), Some("2026-04-27T00:00:05.000Z"));
        let in_grace =
            walk(hook, &facts, "2026-04-27T00:00:05.0002Z").expect("replay inside grace window");
        assert_eq!(in_grace.status, STATUS_WAIT);
        assert_eq!(in_grace.due_at.as_deref(), Some("2026-04-27T00:00:05.000Z"));
        // 宽限期满（due_at + 1ms）及之后稳定落定 cxl，零非单调翻转。
        let at_decision =
            walk(hook, &facts, "2026-04-27T00:00:05.001Z").expect("replay at decision_at");
        assert_eq!(at_decision.status, STATUS_CXL);
        assert_eq!(at_decision.due_at, None);
        assert_eq!(
            walk(hook, &facts, "2026-04-27T00:00:05.002Z")
                .expect("replay after decision_at")
                .status,
            STATUS_CXL
        );
    }

    #[test]
    fn wait_shifting_to_later_deadline_clears_stale_grace_window() {
        let outcome = walk(
            "src::((a.start + 10s) & ~a.cancel) | (b.fast & ~b.veto) | (c.slow + 60s)",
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
            ast: json!({"schemaVersion": "uvp.cloudAst.v1", "mode": "normal"}),
            gate: None,
            facts: vec![],
            now: iso(0),
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("missing field") || err.to_string().contains("source"),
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
    fn malformed_timestamp_fails_loudly() {
        let err = walk(
            READY_FIRST,
            &[("b.ready", "not-a-timestamp".to_string())],
            &iso(0),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("timestamp") || err.to_string().contains("RFC3339"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn filter_gate_replays_bare_veto_and_rejects_unknown_gate() {
        let ast = parse_hook(ParseHookRequest {
            profile: Profile::CloudCompat,
            gate: Gate::Filter,
            hook_name: "DOCK".to_string(),
            hook: "src::~(b.cancel + 5s)".to_string(),
        })
        .expect("filter expression must compile")
        .cloud_ast;

        let default_hook_err = replay_compiled_hook(CloudReplayRequest {
            ast: ast.clone(),
            gate: None,
            facts: vec![],
            now: iso(0),
        })
        .unwrap_err();
        assert!(
            default_hook_err.to_string().contains("decaying") || default_hook_err.to_string().contains("AND"),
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
}
