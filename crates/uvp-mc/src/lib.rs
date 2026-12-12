//! uvp-mc：秩序定义的有限状态模型检查器，只裁决定义自身的形式后果。转
//! 移语义：意图按适格落地、无适格事实自由落地、时间按有限离散切点抽象
//! 推进（已锚定截止、未锚定延时位点的有界反向切点与 ±tick_ms 偏移，
//! 不构成对任意未落地未来信号连续相对窗的完备覆盖）——每一步经
//! uvp-hook-dsl 的真求值器裁决，模型即实现，无第二份语义源。不装载任
//! 何因果公理：谁导致谁、回执何时来，是执行器与世界的事，MC 不为之作
//! 证。检查项以数据喂入（CLI flag 或 JSON 请求），探索宇宙由检查原子
//! 的适格闭包机械派生；空检查集触发裸跑套件（死意图检查 + 意图共存矩
//! 阵）。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use uvp_hook_dsl::Profile;

pub mod check;
pub mod checks;
pub mod explore;
pub mod lint;
pub mod lint_hooks;
pub mod model;
pub mod vocab;

#[cfg(test)]
mod tests;

pub use check::{CheckOutcome, Checker, Completeness, Status};
pub use checks::{Check, CheckKind, DEFAULT_MAX_STATES};
pub use lint::{lint, LintFinding, LintReport};
pub use lint_hooks::{lint_hooks, HookConjunctFinding, LintHooksReport};
pub use vocab::Vocabulary;

#[derive(Debug, Error)]
pub enum McError {
    #[error("{0}")]
    Message(String),
}

impl From<uvp_compiler::CompilerError> for McError {
    fn from(err: uvp_compiler::CompilerError) -> Self {
        McError::Message(err.to_string())
    }
}

pub type Result<T> = std::result::Result<T, McError>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum McProfile {
    #[default]
    Cloud,
    Chain,
}

impl McProfile {
    pub fn hook_profile(self) -> Profile {
        match self {
            McProfile::Cloud => Profile::CloudCompat,
            McProfile::Chain => Profile::EvmStrict,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct McCheckRequest {
    #[serde(default)]
    pub profile: McProfile,
    pub definition: Value,
    #[serde(default)]
    pub checks: Vec<Check>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_states: Option<u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct IntentPair {
    pub a: String,
    pub b: String,
    pub coexist: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct McCheckReport {
    pub zhixu_name: String,
    pub passed: bool,
    pub completeness: Completeness,
    pub lint: Value,
    pub checks: Vec<CheckOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intent_pairs: Option<Vec<IntentPair>>,
}

pub fn mc_check(request: McCheckRequest) -> Result<McCheckReport> {
    let vocab = Vocabulary::build(
        &request.definition,
        &request.checks,
        request.profile.hook_profile(),
    )?;
    let has_delay_sites = !vocab.delay_sites.is_empty()
        || request
            .checks
            .iter()
            .any(|check| !vocab.delay_sites_for(Some(check)).is_empty());
    let completeness = if has_delay_sites {
        Completeness::BoundedDiscreteTime
    } else {
        Completeness::ExactUntimed
    };
    let lint_report = lint::lint(&vocab, &request.checks)?;
    if !lint_report.ok() {
        return Ok(McCheckReport {
            zhixu_name: vocab.zhixu_name.clone(),
            passed: false,
            completeness,
            lint: lint_report.to_value(),
            checks: Vec::new(),
            intent_pairs: None,
        });
    }
    let max_states = request.max_states.unwrap_or(DEFAULT_MAX_STATES);
    let (checks, intent_pairs) = if request.checks.is_empty() {
        bare_run(&vocab, max_states)?
    } else {
        let mut checker = Checker::new(&vocab, max_states);
        let mut checks = Vec::with_capacity(request.checks.len());
        for check in &request.checks {
            checks.push(checker.run(check)?);
        }
        (checks, None)
    };
    let passed = checks.iter().all(|outcome| outcome.status == Status::Pass);
    Ok(McCheckReport {
        zhixu_name: vocab.zhixu_name.clone(),
        passed,
        completeness,
        lint: lint_report.to_value(),
        checks,
        intent_pairs,
    })
}

fn bare_run(
    vocab: &Vocabulary,
    max_states: u64,
) -> Result<(Vec<CheckOutcome>, Option<Vec<IntentPair>>)> {
    let mut checker = Checker::new(vocab, max_states);
    let mut checks = Vec::new();
    for fact in vocab.intent_facts() {
        checks.push(checker.run_dead_intent(fact)?);
    }
    let pairs = intent_coexistence(vocab, max_states)?;
    Ok((checks, Some(pairs)))
}

fn intent_coexistence(vocab: &Vocabulary, max_states: u64) -> Result<Vec<IntentPair>> {
    let intents = vocab.intent_facts();
    let mut pairs = Vec::new();
    for (position, &a) in intents.iter().enumerate() {
        for &b in &intents[position + 1..] {
            let universe: Vec<usize> = vocab.positive_closure(&[a, b]).into_iter().collect();
            let graph = explore::explore_universe(
                vocab,
                &vocab.delay_sites,
                &universe,
                max_states,
                Some(&|state| {
                    Ok(
                        (state.fact_epochs[a].is_some() && state.fact_epochs[b].is_some())
                            .then_some(explore::StopKind::Satisfied),
                    )
                }),
                None,
            )?;
            pairs.push(IntentPair {
                a: vocab.facts[a].clone(),
                b: vocab.facts[b].clone(),
                coexist: graph.stopped.is_some(),
            });
        }
    }
    Ok(pairs)
}

pub fn mc_check_json(input: &str) -> String {
    let result = serde_json::from_str::<McCheckRequest>(input)
        .map_err(|err| McError::Message(format!("invalid mc check request: {err}")))
        .and_then(mc_check);
    uvp_model::envelope_json(result)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct McLintRequest {
    #[serde(default)]
    pub profile: McProfile,
    pub definition: Value,
    #[serde(default)]
    pub checks: Vec<Check>,
}

pub fn mc_lint_json(input: &str) -> String {
    let result = serde_json::from_str::<McLintRequest>(input)
        .map_err(|err| McError::Message(format!("invalid mc lint request: {err}")))
        .and_then(|request| {
            let vocab = Vocabulary::build(
                &request.definition,
                &request.checks,
                request.profile.hook_profile(),
            )?;
            Ok(lint::lint(&vocab, &request.checks)?.to_value())
        });
    uvp_model::envelope_json(result)
}
