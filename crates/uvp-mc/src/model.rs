//! 状态与时间纪元：状态 =（各事实的落地纪元，当前纪元）。意图事实只在
//! 适格求值为 Ready 时可落；无适格的事实自由落地——世界可观测任何事
//! 实，定义不编码其因果。时间按有限离散切点推进（已锚定截止、未锚定延
//! 时位点的有界反向切点及 ±tick_ms 偏移，不覆盖任意未落地未来信号的
//! 连续相对窗）。一切求值经 uvp-hook-dsl 的真求值器以具体时间戳进行，
//! 语义层无双源；求值错误响亮上抛，绝不折算成「未就绪」。

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, TimeZone, Utc};
use uvp_hook_dsl::{DecodedCompiledHook, EvalState};

use crate::vocab::{DelaySite, Vocabulary};
use crate::{McError, Result};

pub const EPOCH_BASE_SECS: i64 = 1735689600;
pub const EPOCH_BASE_MS: i64 = EPOCH_BASE_SECS * 1000;
pub const MS_PER_SEC: i64 = 1000;
pub const MAX_CUT_POINTS: usize = 256;

pub fn epoch_to_dt(epoch: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(EPOCH_BASE_MS + epoch)
        .single()
        .expect("model-check epochs stay inside the DateTime range")
}

pub fn dt_to_epoch(dt: DateTime<Utc>) -> i64 {
    dt.timestamp_millis() - EPOCH_BASE_MS
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct McState {
    pub fact_epochs: Vec<Option<i64>>,
    pub now: i64,
}

pub type SignalTimes = BTreeMap<String, DateTime<Utc>>;

impl McState {
    pub fn initial(vocab: &Vocabulary) -> Self {
        McState {
            fact_epochs: vec![None; vocab.facts.len()],
            now: 0,
        }
    }

    pub fn signal_times(&self, vocab: &Vocabulary) -> SignalTimes {
        let mut times = BTreeMap::new();
        for (index, epoch) in self.fact_epochs.iter().enumerate() {
            let Some(epoch) = epoch else { continue };
            times.insert(vocab.facts[index].clone(), epoch_to_dt(*epoch));
        }
        times
    }

    pub fn landed_facts(&self) -> Vec<(usize, i64)> {
        let mut out = Vec::new();
        for (index, epoch) in self.fact_epochs.iter().enumerate() {
            if let Some(epoch) = epoch {
                out.push((index, *epoch));
            }
        }
        out
    }
}

fn scoped_times(times: &SignalTimes, source: &str) -> SignalTimes {
    let prefix = format!("{source}::");
    times
        .iter()
        .filter_map(|(fact, dt)| {
            fact.strip_prefix(&prefix)
                .map(|signal| (signal.to_string(), *dt))
        })
        .collect()
}

pub fn eval_state(
    decoded: &DecodedCompiledHook,
    times: &SignalTimes,
    now: i64,
) -> Result<EvalState> {
    let scoped = scoped_times(times, &decoded.source);
    decoded
        .eval(&scoped, epoch_to_dt(now))
        .map(|outcome| outcome.state)
        .map_err(|err| McError::Message(format!("evaluate {err}")))
}

pub fn intent_admissible(
    vocab: &Vocabulary,
    intent_index: usize,
    times: &SignalTimes,
    now: i64,
) -> Result<bool> {
    Ok(eval_state(&vocab.intents[intent_index].decoded, times, now)? == EvalState::Ready)
}

pub fn next_deadline_epoch(
    delay_sites: &[DelaySite],
    times: &SignalTimes,
    now: i64,
) -> Result<Option<i64>> {
    Ok(delay_deadlines(delay_sites, times, now)?
        .future
        .first()
        .copied())
}

struct DelaySummary {
    future: Vec<i64>,
    matured_at_now: bool,
    unanchored_durations_ms: Vec<i64>,
}

fn delay_deadlines(
    delay_sites: &[DelaySite],
    times: &SignalTimes,
    now: i64,
) -> Result<DelaySummary> {
    let mut future = Vec::new();
    let mut matured_at_now = false;
    let mut unanchored_durations_ms = Vec::new();
    let now_dt = epoch_to_dt(now);
    for site in delay_sites {
        let operand = DecodedCompiledHook {
            source: site.source.clone(),
            expr: site.operand.clone(),
        };
        let scoped = scoped_times(times, &site.source);
        let outcome = operand
            .eval(&scoped, now_dt)
            .map_err(|err| McError::Message(format!("evaluate delay operand: {err}")))?;
        if outcome.state != EvalState::Ready {
            let dur_ms = site.duration_seconds.saturating_mul(MS_PER_SEC);
            if dur_ms > 0 {
                unanchored_durations_ms.push(dur_ms);
            }
            continue;
        }
        let Some(ready_at) = outcome.ready_at else {
            continue;
        };
        let candidate = dt_to_epoch(ready_at) + site.duration_seconds.saturating_mul(MS_PER_SEC);
        if candidate > now {
            future.push(candidate);
        } else if candidate == now {
            matured_at_now = true;
        }
    }
    future.sort_unstable();
    future.dedup();
    Ok(DelaySummary {
        future,
        matured_at_now,
        unanchored_durations_ms,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Land { fact: usize },
    Advance { to_epoch: i64 },
}

pub fn enabled_actions(
    vocab: &Vocabulary,
    delay_sites: &[DelaySite],
    relevant: &[bool],
    universe: &[bool],
    state: &McState,
    times: &SignalTimes,
) -> Result<Vec<Action>> {
    let mut out = Vec::new();
    for (fact, epoch) in state.fact_epochs.iter().enumerate() {
        if !universe[fact] || epoch.is_some() {
            continue;
        }
        match vocab.intent_fact.get(&fact) {
            Some(&intent) => {
                if intent_admissible(vocab, intent, times, state.now)? {
                    out.push(Action::Land { fact });
                }
            }
            None => out.push(Action::Land { fact }),
        }
    }
    let summary = delay_deadlines(delay_sites, times, state.now)?;
    if let Some(&to_epoch) = summary.future.first() {
        let at_boundary = summary.matured_at_now
            || state
                .fact_epochs
                .iter()
                .enumerate()
                .any(|(i, epoch)| relevant[i] && *epoch == Some(state.now));
        let has_unlanded_relevant = state
            .fact_epochs
            .iter()
            .enumerate()
            .any(|(i, epoch)| universe[i] && relevant[i] && epoch.is_none());
        if at_boundary && has_unlanded_relevant {
            let mut cuts = vec![state.now, to_epoch];
            let mut reachable: BTreeSet<i64> = summary.future.iter().copied().collect();
            'backward: for dur_ms in summary.unanchored_durations_ms {
                let next_points: Vec<i64> = reachable
                    .iter()
                    .filter_map(|&point| {
                        let critical = point.saturating_sub(dur_ms);
                        (critical > state.now).then_some(critical)
                    })
                    .collect();
                for critical in next_points {
                    if reachable.len() >= MAX_CUT_POINTS {
                        break 'backward;
                    }
                    reachable.insert(critical);
                }
            }
            for critical in reachable {
                if critical > state.now && critical < to_epoch {
                    cuts.push(critical);
                }
            }
            cuts.sort_unstable();
            cuts.dedup();
            let tick_ms = vocab.tick_ms;
            let mut intermediates = Vec::new();
            for pair in cuts.windows(2) {
                let (lo, hi) = (pair[0], pair[1]);
                if lo > state.now {
                    intermediates.push(lo);
                }
                if hi > lo + tick_ms {
                    intermediates.push(lo + tick_ms);
                }
                if hi - tick_ms > lo + tick_ms {
                    intermediates.push(hi - tick_ms);
                }
            }
            intermediates.sort_unstable();
            intermediates.dedup();
            for epoch in intermediates {
                out.push(Action::Advance { to_epoch: epoch });
            }
        }
        out.push(Action::Advance { to_epoch });
    }
    Ok(out)
}

pub fn apply_action(state: &McState, action: Action) -> McState {
    let mut next = state.clone();
    match action {
        Action::Land { fact } => {
            next.fact_epochs[fact] = Some(next.now);
        }
        Action::Advance { to_epoch } => {
            next.now = to_epoch;
        }
    }
    next
}
