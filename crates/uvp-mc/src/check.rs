//! 不变量检查：bad_state（坏状态谓词）、admission_closed（终态关断适格
//! 位）。违反给最短事实序列反例。每项检查的探索宇宙由其原子的适格闭包
//! 派生——闭包外原子不参与任何相关求值，窄宇宙与全宇宙在性质上等价；
//! 存在性检查用正位闭包（负位原子是阻断项，见证永不落地），并携停机与
//! 见证必经剪枝提前终止；意图关断按意图逐个独立探索再合并。

use serde_json::{json, Value};
use uvp_hook_dsl::EvalState;

use crate::checks::{Check, CheckKind};
use crate::explore::{self, explore_universe, Graph, StopKind};
use crate::model::{self, Action, McState};
use crate::vocab::{conjunctive_positive_atoms, signal_atoms, Vocabulary};
use crate::{McError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pass,
    Fail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Completeness {
    ExactUntimed,
    BoundedDiscreteTime,
}

impl Completeness {
    pub fn as_str(self) -> &'static str {
        match self {
            Completeness::ExactUntimed => "exact_untimed",
            Completeness::BoundedDiscreteTime => "bounded_discrete_time",
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub struct CheckOutcome {
    pub id: String,
    pub kind: CheckKind,
    pub status: Status,
    pub states: usize,
    pub violation: Option<Value>,
}

pub struct Checker<'v> {
    vocab: &'v Vocabulary,
    max_states: u64,
}

impl<'v> Checker<'v> {
    pub fn new(vocab: &'v Vocabulary, max_states: u64) -> Self {
        Checker { vocab, max_states }
    }

    pub fn run(&mut self, check: &Check) -> Result<CheckOutcome> {
        validate_shape(check)?;
        let mut outcome = match check.kind {
            CheckKind::BadState => bad_state(self.vocab, self.max_states, check)?,
            CheckKind::AdmissionClosed => admission_closed(self.vocab, self.max_states, check)?,
            CheckKind::DeadlockFree => deadlock_free(self.vocab, self.max_states, check)?,
        };
        if outcome.status == Status::Fail {
            if let Some(violation) = outcome.violation.as_mut() {
                violation["check_id"] = Value::String(check.id.clone());
            }
        }
        Ok(outcome)
    }

    pub fn run_dead_intent(&mut self, fact: usize) -> Result<CheckOutcome> {
        let name = self.vocab.facts[fact].clone();
        let &intent = self
            .vocab
            .intent_fact
            .get(&fact)
            .expect("dead-intent probe is only called on intents");
        let vocab = self.vocab;
        let universe: Vec<usize> = vocab.positive_closure(&[fact]).into_iter().collect();
        let graph = explore_universe(
            vocab,
            &vocab.delay_sites,
            &universe,
            self.max_states,
            Some(&|state| {
                if state.fact_epochs[fact].is_some() {
                    return Ok(None);
                }
                let times = state.signal_times(vocab);
                Ok(model::intent_admissible(vocab, intent, &times, state.now)?
                    .then_some(StopKind::Satisfied))
            }),
            None,
        )?;
        let alive = matches!(graph.stopped, Some((_, StopKind::Satisfied)));
        let violation = if alive {
            None
        } else {
            Some(json!({
                "reason": "intent is never admissible in any reachable state: its admission is self-contradictory or depends on intents that can never land",
                "intent": name,
            }))
        };
        Ok(CheckOutcome {
            id: format!("dead-intent:{name}"),
            kind: CheckKind::BadState,
            status: if violation.is_some() {
                Status::Fail
            } else {
                Status::Pass
            },
            states: graph.states.len(),
            violation,
        })
    }
}

fn predicate_holds(vocab: &Vocabulary, raw: Option<&str>, state: &McState) -> Result<bool> {
    let Some(raw) = raw else { return Ok(true) };
    let Some(decoded) = vocab.predicates.get(raw) else {
        return Err(McError::Message(format!(
            "predicate {raw:?} was not parsed during vocabulary build"
        )));
    };
    let times = state.signal_times(vocab);
    Ok(model::eval_state(decoded, &times, state.now)? == EvalState::Ready)
}

fn predicate_atoms(vocab: &Vocabulary, raw: &str) -> Vec<usize> {
    vocab
        .predicates
        .get(raw)
        .map(|decoded| signal_atoms(&decoded.expr, &decoded.source))
        .unwrap_or_default()
        .iter()
        .filter_map(|atom| vocab.fact_index.get(atom).copied())
        .collect()
}

fn bad_state(vocab: &Vocabulary, max_states: u64, check: &Check) -> Result<CheckOutcome> {
    let predicate = check.predicate.as_deref().expect("validated");
    let when = check.when.as_deref();
    let mut seeds = predicate_atoms(vocab, predicate);
    if let Some(when) = when {
        seeds.extend(predicate_atoms(vocab, when));
    }
    let universe: Vec<usize> = vocab.positive_closure(&seeds).into_iter().collect();

    // 见证必经集：谓词合取语境正位原子里的意图（不下降 Or——析取臂的原
    // 子不是必要条件，剪它会把仍能经另一臂长出见证的子树误判为死枝）。
    // 意图被落地阻断项关死后永不复适格（事实不撤回），该子树不可能再长
    // 出见证，整枝剪除。
    let must: Vec<usize> = vocab
        .predicates
        .get(predicate)
        .map(|decoded| conjunctive_positive_atoms(&decoded.expr, &decoded.source))
        .unwrap_or_default()
        .iter()
        .filter_map(|atom| vocab.fact_index.get(atom).copied())
        .filter(|fact| vocab.intent_fact.contains_key(fact))
        .collect();
    let blockers: Vec<Vec<usize>> = must
        .iter()
        .map(|&fact| vocab.intent_blockers(fact))
        .collect();
    let prune_fn = |state: &McState| {
        must.iter().zip(blockers.iter()).any(|(&fact, blocks)| {
            state.fact_epochs[fact].is_none()
                && blocks
                    .iter()
                    .any(|&blocked| state.fact_epochs[blocked].is_some())
        })
    };
    let prune: Option<&explore::PruneCondition<'_>> = (!must.is_empty()).then_some(&prune_fn);

    let delay_sites = vocab.delay_sites_for(Some(check));
    let graph = explore_universe(
        vocab,
        &delay_sites,
        &universe,
        max_states,
        Some(&|state| {
            Ok((predicate_holds(vocab, when, state)?
                && predicate_holds(vocab, Some(predicate), state)?)
            .then_some(StopKind::Violation))
        }),
        prune,
    )?;
    let violation = match graph.stopped {
        Some((position, StopKind::Violation)) => Some(violation_json(
            vocab,
            &graph,
            position,
            "bad-state predicate is ready at this state".to_string(),
        )),
        _ => None,
    };
    Ok(outcome(check, graph.states.len(), violation))
}

fn admission_closed(vocab: &Vocabulary, max_states: u64, check: &Check) -> Result<CheckOutcome> {
    let when = check.when.as_deref().expect("validated");
    let when_atoms = predicate_atoms(vocab, when);
    let mut violation = None;
    let mut states = 0usize;
    'intents: for intent_name in &check.intents {
        let fact = vocab.fact_index.get(intent_name).copied().ok_or_else(|| {
            McError::Message(format!("intent {intent_name:?} is not in the vocabulary"))
        })?;
        let Some(&intent) = vocab.intent_fact.get(&fact) else {
            return Err(McError::Message(format!(
                "intent {intent_name:?} has no admission in the compiled artifact; only gated signals can be checked for closure"
            )));
        };
        let mut seeds = when_atoms.clone();
        seeds.push(fact);
        let universe: Vec<usize> = vocab.positive_closure(&seeds).into_iter().collect();

        let blockers = vocab.intent_blockers(fact);
        let prune_fn = |state: &McState| {
            state.fact_epochs[fact].is_some()
                || blockers
                    .iter()
                    .any(|&blocked| state.fact_epochs[blocked].is_some())
        };

        let delay_sites = vocab.delay_sites_for(Some(check));
        let graph = explore_universe(
            vocab,
            &delay_sites,
            &universe,
            max_states,
            Some(&|state| {
                if state.fact_epochs[fact].is_some() {
                    return Ok(None);
                }
                if !predicate_holds(vocab, Some(when), state)? {
                    return Ok(None);
                }
                let times = state.signal_times(vocab);
                Ok(model::intent_admissible(vocab, intent, &times, state.now)?
                    .then_some(StopKind::Violation))
            }),
            Some(&prune_fn),
        )?;
        states = states.max(graph.states.len());
        if let Some((position, StopKind::Violation)) = graph.stopped {
            violation = Some(violation_json(
                vocab,
                &graph,
                position,
                format!(
                    "intent {intent_name} is still admissible at a state the when-clause closed"
                ),
            ));
            break 'intents;
        }
    }
    Ok(outcome(check, states, violation))
}

fn deadlock_free(vocab: &Vocabulary, max_states: u64, check: &Check) -> Result<CheckOutcome> {
    let predicate = check.predicate.as_deref().expect("validated");
    let when = check.when.as_deref();
    let mut seeds = predicate_atoms(vocab, predicate);
    if let Some(when) = when {
        seeds.extend(predicate_atoms(vocab, when));
    }
    let universe: Vec<usize> = vocab.dependency_closure(&seeds).into_iter().collect();

    let delay_sites = vocab.delay_sites_for(Some(check));
    let graph = explore_universe(vocab, &delay_sites, &universe, max_states, None, None)?;
    let n = graph.states.len();
    let mut rev: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (u, outs) in graph.edges.iter().enumerate() {
        for &v in outs {
            rev[v].push(u);
        }
    }

    let mut can_reach = vec![false; n];
    let mut queue = std::collections::VecDeque::new();
    for (i, state) in graph.states.iter().enumerate() {
        if predicate_holds(vocab, Some(predicate), state)? {
            can_reach[i] = true;
            queue.push_back(i);
        }
    }
    while let Some(v) = queue.pop_front() {
        for &u in &rev[v] {
            if !can_reach[u] {
                can_reach[u] = true;
                queue.push_back(u);
            }
        }
    }

    let mut violation = None;
    for (i, state) in graph.states.iter().enumerate() {
        if !can_reach[i] && predicate_holds(vocab, when, state)? {
            violation = Some(violation_json(
                vocab,
                &graph,
                i,
                "reachable state satisfies `when` but has no path to target `predicate` (deadlock)"
                    .to_string(),
            ));
            break;
        }
    }
    Ok(outcome(check, n, violation))
}

fn outcome(check: &Check, states: usize, violation: Option<Value>) -> CheckOutcome {
    CheckOutcome {
        id: check.id.clone(),
        kind: check.kind,
        status: if violation.is_some() {
            Status::Fail
        } else {
            Status::Pass
        },
        states,
        violation,
    }
}

fn violation_json(vocab: &Vocabulary, graph: &Graph, position: usize, reason: String) -> Value {
    let mut replayed = McState::initial(vocab);
    let mut trace = Vec::new();
    for (_index, action, _canonical_state) in graph.trace_from_root(position) {
        replayed = model::apply_action(&replayed, action);
        let step = match action {
            Action::Land { fact } => json!({
                "land": vocab.facts[fact],
                "at_epoch": replayed.fact_epochs[fact],
            }),
            Action::Advance { to_epoch } => json!({"advance_to_epoch": to_epoch}),
        };
        trace.push(step);
    }
    let facts: Vec<Value> = replayed
        .landed_facts()
        .into_iter()
        .map(|(fact, epoch)| json!({"fact": vocab.facts[fact], "epoch": epoch}))
        .collect();
    json!({
        "reason": reason,
        "state": {"facts": facts, "now": replayed.now},
        "trace": trace,
    })
}

fn validate_shape(check: &Check) -> Result<()> {
    let missing = |field: &str| {
        McError::Message(format!(
            "check {} ({}): {field} is required for this kind",
            check.id,
            check.kind.as_str()
        ))
    };
    match check.kind {
        CheckKind::BadState => {
            if check.predicate.is_none() {
                return Err(missing("predicate"));
            }
        }
        CheckKind::AdmissionClosed => {
            if check.when.is_none() {
                return Err(missing("when"));
            }
            if check.intents.is_empty() {
                return Err(missing("intents"));
            }
        }
        CheckKind::DeadlockFree => {
            if check.predicate.is_none() {
                return Err(missing("predicate"));
            }
        }
    }
    Ok(())
}
