//! 产物内省：编译秩序定义抽取模型检查词表——声明信号全集、意图（适格
//! 位求值器）、延时位点。守卫不进模型：守卫点火属于执行器与世界的因
//! 果，不是定义的形式后果。求值语义单源在 uvp-hook-dsl，本模块只做结
//! 构提取；检查的探索宇宙由原子的适格闭包（closure）机械派生。

use std::collections::{BTreeMap, BTreeSet};

use uvp_hook_dsl::{
    decode_compiled_hook, parse_hook, DecodedCompiledHook, Expr, Gate, ParseHookRequest, Profile,
};
use uvp_model::ZhixuDefinition;

use crate::checks::Check;
use crate::{McError, Result};

#[derive(Debug, Clone)]
pub struct Intent {
    pub fact: String,
    pub decoded: DecodedCompiledHook,
}

#[derive(Debug, Clone)]
pub struct DelaySite {
    pub source: String,
    pub operand: Expr,
    pub duration_seconds: i64,
}

pub struct Vocabulary {
    pub zhixu_name: String,
    pub tick_ms: i64,
    pub facts: Vec<String>,
    pub fact_index: BTreeMap<String, usize>,
    pub declared: BTreeSet<String>,
    pub intents: Vec<Intent>,
    pub intent_fact: BTreeMap<usize, usize>,
    pub delay_sites: Vec<DelaySite>,
    pub predicates: BTreeMap<String, DecodedCompiledHook>,
}

pub fn parse_predicate(
    raw: &str,
    profile: Profile,
) -> std::result::Result<DecodedCompiledHook, String> {
    let parsed = parse_hook(ParseHookRequest {
        profile,
        gate: Gate::Filter,
        hook_name: "MC_PREDICATE".to_string(),
        hook: raw.to_string(),
    })
    .map_err(|err| format!("predicate {raw:?} does not parse: {err}"))?;
    decode_compiled_hook(&parsed.ast, Gate::Filter)
        .map_err(|err| format!("predicate {raw:?} failed to decode: {err}"))
}

pub fn signal_atoms(expr: &Expr, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(expr: &Expr, source: &str, out: &mut Vec<String>) {
        match expr {
            Expr::Signal(signal) => out.push(format!("{source}::{signal}")),
            Expr::Not(inner) => walk(inner, source, out),
            Expr::Delay { expr, .. } => walk(expr, source, out),
            Expr::And(terms) | Expr::Or(terms) => {
                for term in terms {
                    walk(term, source, out);
                }
            }
        }
    }
    walk(expr, source, &mut out);
    out
}

pub fn positive_signal_atoms(expr: &Expr, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(expr: &Expr, source: &str, positive: bool, out: &mut Vec<String>) {
        match expr {
            Expr::Signal(signal) => {
                if positive {
                    out.push(format!("{source}::{signal}"));
                }
            }
            Expr::Not(inner) => walk(inner, source, !positive, out),
            Expr::Delay { expr, .. } => walk(expr, source, positive, out),
            Expr::And(terms) | Expr::Or(terms) => {
                for term in terms {
                    walk(term, source, positive, out);
                }
            }
        }
    }
    walk(expr, source, true, &mut out);
    out
}

pub fn conjunctive_positive_atoms(expr: &Expr, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(expr: &Expr, source: &str, positive: bool, out: &mut Vec<String>) {
        match expr {
            Expr::Signal(signal) => {
                if positive {
                    out.push(format!("{source}::{signal}"));
                }
            }
            Expr::Not(inner) => walk(inner, source, !positive, out),
            Expr::Delay { expr, .. } => walk(expr, source, positive, out),
            Expr::And(terms) => {
                if positive {
                    for term in terms {
                        walk(term, source, true, out);
                    }
                }
            }
            Expr::Or(terms) => {
                if !positive {
                    for term in terms {
                        walk(term, source, false, out);
                    }
                }
            }
        }
    }
    walk(expr, source, true, &mut out);
    out
}

pub fn negative_signal_atoms(expr: &Expr, source: &str) -> Vec<String> {
    fn conjunctive_negations(expr: &Expr, source: &str, out: &mut Vec<String>) {
        match expr {
            Expr::Not(inner) => {
                if let Expr::Signal(signal) = &**inner {
                    out.push(format!("{source}::{signal}"));
                }
            }
            Expr::And(terms) => {
                for term in terms {
                    conjunctive_negations(term, source, out);
                }
            }
            Expr::Or(_) | Expr::Delay { .. } | Expr::Signal(_) => {}
        }
    }
    let positives: BTreeSet<String> = positive_signal_atoms(expr, source).into_iter().collect();
    let mut candidates = Vec::new();
    conjunctive_negations(expr, source, &mut candidates);
    candidates.sort_unstable();
    candidates.dedup();
    candidates
        .into_iter()
        .filter(|atom| !positives.contains(atom))
        .collect()
}

impl Vocabulary {
    pub fn build(
        definition_value: &serde_json::Value,
        checks: &[Check],
        profile: Profile,
    ) -> Result<Self> {
        let definition: ZhixuDefinition = serde_json::from_value(definition_value.clone())
            .map_err(|err| McError::Message(format!("invalid Zhixu definition: {err}")))?;
        let ir = uvp_compiler::compile_zhixu(definition_value, profile)?;

        let mut declared: BTreeSet<String> = BTreeSet::new();
        for stage in &definition.spec.stages {
            for signal in &stage.send_signals {
                let target_signal_name = if signal.name.contains('.') {
                    signal.name.clone()
                } else {
                    format!("{}.{}", stage.name, signal.name)
                };
                declared.insert(format!("{}::{}", stage.source, target_signal_name));
            }
        }

        let mut fact_set: BTreeMap<String, ()> =
            declared.iter().map(|fact| (fact.clone(), ())).collect();

        let mut intents = Vec::new();
        let mut delay_sites = Vec::new();
        for admission in ir
            .get("admissions")
            .and_then(|value| value.as_array())
            .into_iter()
            .flatten()
        {
            let signal = admission
                .get("signalName")
                .and_then(|value| value.as_str())
                .unwrap_or_default();
            let ast = admission
                .get("ast")
                .ok_or_else(|| McError::Message(format!("admission {signal} is missing ast")))?;
            let source = ast
                .get("source")
                .and_then(|value| value.as_str())
                .unwrap_or_default();
            let decoded = decode_compiled_hook(ast, Gate::Filter)
                .map_err(|err| McError::Message(format!("admission {signal}: {err}")))?;
            for atom in signal_atoms(&decoded.expr, &decoded.source) {
                fact_set.insert(atom, ());
            }
            collect_delay_sites(&decoded, &mut delay_sites);
            intents.push(Intent {
                fact: format!("{source}::{signal}"),
                decoded,
            });
        }

        let mut predicates = BTreeMap::new();
        for check in checks {
            for raw in [&check.when, &check.predicate] {
                let Some(raw) = raw else { continue };
                if predicates.contains_key(raw) {
                    continue;
                }
                let decoded = parse_predicate(raw, profile).map_err(McError::Message)?;
                for atom in signal_atoms(&decoded.expr, &decoded.source) {
                    fact_set.insert(atom, ());
                }
                predicates.insert(raw.clone(), decoded);
            }
        }

        let facts: Vec<String> = fact_set.into_keys().collect();
        let fact_index: BTreeMap<String, usize> = facts
            .iter()
            .enumerate()
            .map(|(index, fact)| (fact.clone(), index))
            .collect();

        let intent_fact: BTreeMap<usize, usize> = intents
            .iter()
            .enumerate()
            .map(|(index, intent)| {
                let fact = fact_index.get(&intent.fact).copied().ok_or_else(|| {
                    let (header_source, signal) = intent
                        .fact
                        .split_once("::")
                        .unwrap_or(("", intent.fact.as_str()));
                    let declared_source = declared
                        .iter()
                        .find_map(|fact| {
                            let (source, rest) = fact.split_once("::")?;
                            (rest == signal).then_some(source)
                        })
                        .unwrap_or("<undeclared>");
                    McError::Message(format!(
                        "mc does not support multi-source definitions yet: {signal} is declared under source {declared_source} but its admission header addresses source {header_source}"
                    ))
                })?;
                Ok((fact, index))
            })
            .collect::<Result<BTreeMap<usize, usize>>>()?;

        let tick_ms = match profile {
            Profile::CloudCompat => 1,
            Profile::EvmStrict => crate::model::MS_PER_SEC,
        };

        Ok(Vocabulary {
            zhixu_name: definition.metadata.name,
            tick_ms,
            facts,
            fact_index,
            declared,
            intents,
            intent_fact,
            delay_sites,
            predicates,
        })
    }

    pub fn positive_closure(&self, seeds: &[usize]) -> BTreeSet<usize> {
        self.collect_closure(seeds, positive_signal_atoms)
    }

    pub fn dependency_closure(&self, seeds: &[usize]) -> BTreeSet<usize> {
        self.collect_closure(seeds, signal_atoms)
    }

    fn collect_closure(
        &self,
        seeds: &[usize],
        extract: fn(&Expr, &str) -> Vec<String>,
    ) -> BTreeSet<usize> {
        let mut out: BTreeSet<usize> = seeds.iter().copied().collect();
        let mut queue: Vec<usize> = seeds.to_vec();
        while let Some(fact) = queue.pop() {
            let Some(&intent) = self.intent_fact.get(&fact) else {
                continue;
            };
            for atom in extract(
                &self.intents[intent].decoded.expr,
                &self.intents[intent].decoded.source,
            ) {
                if let Some(index) = self.fact_index.get(&atom) {
                    if out.insert(*index) {
                        queue.push(*index);
                    }
                }
            }
        }
        out
    }

    pub fn intent_facts(&self) -> Vec<usize> {
        self.intent_fact.keys().copied().collect()
    }

    pub fn delay_sites_for(&self, check: Option<&Check>) -> Vec<DelaySite> {
        let mut sites = self.delay_sites.clone();
        if let Some(check) = check {
            for raw in [&check.when, &check.predicate] {
                let Some(raw) = raw else { continue };
                if let Some(decoded) = self.predicates.get(raw) {
                    collect_delay_sites(decoded, &mut sites);
                }
            }
        }
        sites
    }

    pub fn intent_blockers(&self, fact: usize) -> Vec<usize> {
        let Some(&intent) = self.intent_fact.get(&fact) else {
            return Vec::new();
        };
        negative_signal_atoms(
            &self.intents[intent].decoded.expr,
            &self.intents[intent].decoded.source,
        )
        .iter()
        .filter_map(|atom| self.fact_index.get(atom).copied())
        .collect()
    }
}

fn collect_delay_sites(decoded: &DecodedCompiledHook, sites: &mut Vec<DelaySite>) {
    fn walk(expr: &Expr, source: &str, sites: &mut Vec<DelaySite>) {
        if let Expr::Delay {
            expr: operand,
            duration_seconds,
            ..
        } = expr
        {
            sites.push(DelaySite {
                source: source.to_string(),
                operand: (**operand).clone(),
                duration_seconds: *duration_seconds,
            });
            walk(operand, source, sites);
            return;
        }
        match expr {
            Expr::Not(inner) => walk(inner, source, sites),
            Expr::And(terms) | Expr::Or(terms) => {
                for term in terms {
                    walk(term, source, sites);
                }
            }
            Expr::Signal(_) | Expr::Delay { .. } => {}
        }
    }
    walk(&decoded.expr, &decoded.source, sites);
}
