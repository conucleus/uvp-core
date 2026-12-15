//! 定义校验：形状/尺寸闸、执行器绑定、trigger 闭集与阶段激活门、信号引用等
//! 全部编译期校验规则的汇集地。

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use uvp_hook_dsl::{
    decode_compiled_hook, parse_hook, Expr, Gate, ParseHookOutput, ParseHookRequest, Profile,
};
use uvp_model::{ZhixuDefinition, ZhixuExecutor, ZhixuStage};

use crate::lower::{
    build_selected_stage_bindings, flatten_stages, parse_hook_for_profile, value_str, StageEntry,
};
use crate::{join_issues_bounded, CompilerError, Result};

const MAX_STAGE_SOURCE_BYTES: usize = 36;
const MAX_SUPPLIER_ID_BYTES: usize = 36;
const MAX_IDENTIFIER_BYTES: usize = 100;
const MAX_SIGNAL_NAME_BYTES: usize = 100;
const MAX_STAGE_FILE_KEY_BYTES: usize = 128;
const NAME_SLUG_PATTERN: &str = "^[a-z][a-z0-9_-]{0,99}$";

const MAX_STAGE_ENTRIES: usize = 256;
const MAX_HOOKS: usize = 512;
pub(crate) const MAX_ONCHAIN_HOOK_INSTRUCTIONS: usize = 96;
pub(crate) const MAX_ONCHAIN_HOOK_SIGNALS: usize = 64;
pub(crate) const MAX_ONCHAIN_HOOK_DELAYS: usize = 8;

pub(crate) fn expr_instruction_and_delay_counts(expr: &Expr) -> (usize, usize) {
    match expr {
        Expr::Signal(_) => (1, 0),
        Expr::Not(inner) => {
            let (instr, delays) = expr_instruction_and_delay_counts(inner);
            (instr + 1, delays)
        }
        Expr::Delay { expr, .. } => {
            let (instr, delays) = expr_instruction_and_delay_counts(expr);
            (instr + 1, delays + 1)
        }
        Expr::And(terms) | Expr::Or(terms) => {
            let (mut instr, mut delays) = (1, 0);
            for term in terms {
                let (t_instr, t_delays) = expr_instruction_and_delay_counts(term);
                instr += t_instr;
                delays += t_delays;
            }
            (instr, delays)
        }
    }
}

fn collect_expr_signals<'a>(expr: &'a Expr, out: &mut BTreeSet<&'a str>) {
    match expr {
        Expr::Signal(name) => {
            out.insert(name.as_str());
        }
        Expr::Not(inner) | Expr::Delay { expr: inner, .. } => collect_expr_signals(inner, out),
        Expr::And(terms) | Expr::Or(terms) => {
            for term in terms {
                collect_expr_signals(term, out);
            }
        }
    }
}

pub(crate) fn validate_evm_expr_limits(expr: &Expr, path: &str) -> Vec<String> {
    let (instruction_count, delay_count) = expr_instruction_and_delay_counts(expr);
    let mut unique_signals = BTreeSet::new();
    collect_expr_signals(expr, &mut unique_signals);
    let mut issues = Vec::new();
    if instruction_count > MAX_ONCHAIN_HOOK_INSTRUCTIONS {
        issues.push(format!(
            "{path} compiles to {instruction_count} instructions, limit is {MAX_ONCHAIN_HOOK_INSTRUCTIONS}"
        ));
    }
    if unique_signals.len() > MAX_ONCHAIN_HOOK_SIGNALS {
        issues.push(format!(
            "{path} references {} unique signals, limit is {MAX_ONCHAIN_HOOK_SIGNALS}",
            unique_signals.len()
        ));
    }
    if delay_count > MAX_ONCHAIN_HOOK_DELAYS {
        issues.push(format!(
            "{path} contains {delay_count} delay nodes, limit is {MAX_ONCHAIN_HOOK_DELAYS}"
        ));
    }
    issues
}

pub(crate) struct ValidatedDefinition {
    pub(crate) definition: ZhixuDefinition,
    pub(crate) stage_entries: Vec<StageEntry>,
    pub(crate) selected_stage_bindings: Vec<Value>,
}

pub(crate) fn validate_shared_definition(
    definition_value: &Value,
    profile: Profile,
) -> Result<ValidatedDefinition> {
    let definition: ZhixuDefinition = serde_json::from_value(definition_value.clone())
        .map_err(|err| CompilerError::Message(format!("invalid Zhixu definition: {err}")))?;
    let issues = validate_zhixu_shape(&definition);
    if !issues.is_empty() {
        return Err(CompilerError::Issues(join_issues_bounded(&issues)));
    }

    let stage_entries = flatten_stages(&definition)?;
    let stage_ids = stage_entries
        .iter()
        .map(|entry| entry.stage_identifier.clone())
        .collect::<BTreeSet<_>>();
    let selected_stage_bindings = build_selected_stage_bindings(&stage_entries, &stage_ids)?;

    let mut validation_issues = Vec::new();
    validation_issues.extend(validate_stage_executors(
        &stage_entries,
        &selected_stage_bindings,
    ));
    validation_issues.extend(validate_stage_triggers(&stage_entries));
    validation_issues.extend(validate_receive_signal_keys(&stage_entries));
    validation_issues.extend(validate_receive_signal_references(&stage_entries, profile));
    if !validation_issues.is_empty() {
        return Err(CompilerError::Issues(join_issues_bounded(
            &validation_issues,
        )));
    }

    Ok(ValidatedDefinition {
        definition,
        stage_entries,
        selected_stage_bindings,
    })
}

pub(crate) fn validate_zhixu_shape(definition: &ZhixuDefinition) -> Vec<String> {
    let mut issues = Vec::new();
    if definition.api_version != "uvp/v0" {
        issues.push("apiVersion must be uvp/v0".to_string());
    }
    if definition.kind != "Zhixu" {
        issues.push("kind must be Zhixu".to_string());
    }
    if definition.metadata.name.trim().is_empty() {
        issues.push("metadata.name must be non-empty".to_string());
    }
    if definition.metadata.name.len() > MAX_IDENTIFIER_BYTES {
        issues.push(format!(
            "metadata.name {:?} exceeds {MAX_IDENTIFIER_BYTES} bytes",
            definition.metadata.name
        ));
    }
    if !is_name_slug(&definition.metadata.name) {
        issues.push(format!(
            "metadata.name {:?} must match {NAME_SLUG_PATTERN} (definition-local technical label)",
            definition.metadata.name
        ));
    }
    if definition.spec.platform.platform_type.trim().is_empty() {
        issues.push("spec.platform must be an object with a non-empty type".to_string());
    }
    if definition.spec.stages.is_empty() {
        issues.push("spec.stages must contain at least one stage".to_string());
    }
    if definition.spec.stages.len() > MAX_STAGE_ENTRIES {
        issues.push(format!(
            "spec.stages contains {} stages, limit is {MAX_STAGE_ENTRIES}",
            definition.spec.stages.len()
        ));
    }
    let hook_total: usize = definition
        .spec
        .stages
        .iter()
        .map(|stage| stage.receive_signals.len())
        .sum();
    if hook_total > MAX_HOOKS {
        issues.push(format!(
            "definition declares {hook_total} receiveSignals channels (compiled hooks) across spec.stages, limit is {MAX_HOOKS}"
        ));
    }
    let stage_names = definition
        .spec
        .stages
        .iter()
        .map(|stage| stage.name.as_str())
        .collect::<BTreeSet<_>>();
    for (stage_index, stage) in definition.spec.stages.iter().enumerate() {
        if !valid_identifier_part(&stage.name) {
            issues.push(format!(
                "spec.stages[{stage_index}].name must start with an ASCII letter and contain only ASCII letters, digits, '_' or '-': {}",
                stage.name
            ));
        }
        if let Some(executor) = &stage.executor {
            if !uvp_model::is_known_supplier_type(&executor.supplier_type) {
                issues.push(format!(
                    "spec.stages[{stage_index}].executor.supplierType must be one of {} (exact match, whitespace variants rejected), found {:?}",
                    uvp_model::SUPPLIER_TYPES
                        .map(|value| format!("{value:?}"))
                        .join(", "),
                    executor.supplier_type
                ));
            }
        }
        for key in stage.file_resources.keys() {
            let path = format!("spec.stages[{stage_index}].fileResources");
            if let Some(issue) = file_resource_key_issue(&path, key) {
                issues.push(issue);
            }
        }
        issues.extend(validate_file_write_targets(stage, &stage_names));
        if stage.source.trim().is_empty() {
            issues.push(format!(
                "spec.stages[{stage_index}].source must be non-empty"
            ));
        } else {
            if !is_plain_source_identifier(&stage.source) {
                issues.push(format!(
                    "spec.stages[{stage_index}].source must be a plain identifier (ASCII letters, digits, '_' or '-'): {}",
                    stage.source
                ));
            }
            if stage.source.len() > MAX_STAGE_SOURCE_BYTES {
                issues.push(format!(
                    "spec.stages[{stage_index}].source {:?} exceeds {MAX_STAGE_SOURCE_BYTES} bytes",
                    stage.source
                ));
            }
        }
        if stage.name.len() > MAX_IDENTIFIER_BYTES {
            issues.push(format!(
                "spec.stages[{stage_index}] identifier {:?} exceeds {MAX_IDENTIFIER_BYTES} bytes (global_stage.stage_identifier)",
                stage.name
            ));
        }
        for signal in &stage.send_signals {
            let full_name_bytes = if signal.name.contains('.') {
                signal.name.len()
            } else {
                stage.name.len() + 1 + signal.name.len()
            };
            if full_name_bytes > MAX_SIGNAL_NAME_BYTES {
                issues.push(format!(
                    "spec.stages[{stage_index}] ({:?}) sendSignal {:?} exceeds {MAX_SIGNAL_NAME_BYTES} bytes combined (individual_record.signal_name)",
                    stage.name, signal.name
                ));
            }
        }
    }
    issues
}

fn is_plain_source_identifier(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

fn validate_file_write_targets(stage: &ZhixuStage, stage_names: &BTreeSet<&str>) -> Vec<String> {
    let mut issues = Vec::new();
    let mut seen_entries = BTreeSet::new();
    let mut wildcards = BTreeSet::new();
    let mut keyed_stages = BTreeSet::new();
    for target in &stage.file_write_targets {
        let (target_stage, file_key) = match target.split_once('.') {
            Some((stage_name, key)) => (stage_name, Some(key)),
            None => (target.as_str(), None),
        };
        if target_stage.trim().is_empty() {
            issues.push(format!(
                "{}.fileWriteTargets contains an empty stage reference",
                stage.name
            ));
            continue;
        }
        if target_stage == stage.name {
            issues.push(format!(
                "{}.fileWriteTargets must not reference the declaring stage itself (self is implicit)",
                stage.name
            ));
            continue;
        }
        if !stage_names.contains(target_stage) {
            issues.push(format!(
                "{}.fileWriteTargets references unknown stage {}",
                stage.name, target_stage
            ));
            continue;
        }
        if let Some(key) = file_key {
            if key.trim().is_empty() {
                issues.push(format!(
                    "{}.fileWriteTargets[{target:?}] file key must not be empty",
                    stage.name
                ));
                continue;
            }
            if key != key.trim() {
                issues.push(format!(
                    "{}.fileWriteTargets[{target:?}] file key has surrounding whitespace",
                    stage.name
                ));
                continue;
            }
            if key.len() > MAX_STAGE_FILE_KEY_BYTES {
                issues.push(format!(
                    "{}.fileWriteTargets[{target:?}] file key exceeds {MAX_STAGE_FILE_KEY_BYTES} bytes",
                    stage.name
                ));
                continue;
            }
        }
        if !seen_entries.insert(target.as_str()) {
            let msg = if file_key.is_none() {
                format!(
                    "{}.fileWriteTargets contains duplicate target stage {}",
                    stage.name, target_stage
                )
            } else {
                format!(
                    "{}.fileWriteTargets contains duplicate target {}",
                    stage.name, target
                )
            };
            issues.push(msg);
            continue;
        }
        if file_key.is_none() {
            if keyed_stages.contains(target_stage) {
                issues.push(format!(
                    "{}.fileWriteTargets mixes stage wildcard {} with key-scoped target",
                    stage.name, target_stage
                ));
            }
            wildcards.insert(target_stage);
        } else {
            if wildcards.contains(target_stage) {
                issues.push(format!(
                    "{}.fileWriteTargets mixes stage wildcard {} with key-scoped target {}",
                    stage.name, target_stage, target
                ));
            }
            keyed_stages.insert(target_stage);
        }
    }
    issues
}

fn file_resource_key_issue(path: &str, key: &str) -> Option<String> {
    if key.trim().is_empty() {
        return Some(format!("{path} key must not be empty"));
    }
    if key != key.trim() {
        return Some(format!("{path}[{key:?}] key has surrounding whitespace"));
    }
    if key.len() > MAX_STAGE_FILE_KEY_BYTES {
        return Some(format!(
            "{path}[{key:?}] key exceeds {MAX_STAGE_FILE_KEY_BYTES} bytes"
        ));
    }
    None
}

pub(crate) fn is_name_slug(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_IDENTIFIER_BYTES || !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

pub(crate) fn valid_identifier_part(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some(ch) if ch.is_ascii_alphabetic())
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

pub(crate) fn validate_stage_executors(entries: &[StageEntry], bindings: &[Value]) -> Vec<String> {
    let mut issues = Vec::new();
    for entry in entries {
        let Some(executor) = entry.stage.executor.as_ref() else {
            continue;
        };
        let supplier_id = executor.supplier_id.as_deref().unwrap_or("");
        if supplier_id.trim().is_empty() {
            issues.push(format!(
                "{}.executor.supplierID is required when supplierType is {:?}",
                entry.stage_identifier, executor.supplier_type
            ));
        } else if supplier_id != supplier_id.trim() {
            issues.push(format!(
                "{}.executor.supplierID {supplier_id:?} has surrounding whitespace",
                entry.stage_identifier
            ));
        } else if supplier_id.len() > MAX_SUPPLIER_ID_BYTES {
            issues.push(format!(
                "{}.executor.supplierID {supplier_id:?} exceeds 36 bytes (uuid-length executor identity)",
                entry.stage_identifier
            ));
        }
    }
    let mut targets_by_selector: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for binding in bindings {
        targets_by_selector
            .entry(value_str(binding, "selectorStageIdentifier").to_string())
            .or_default()
            .push(value_str(binding, "targetStageIdentifier").to_string());
    }
    let mut anchored = BTreeSet::new();
    let mut queue = VecDeque::new();
    for entry in entries {
        if has_static_executor(entry.stage.executor.as_ref()) {
            anchored.insert(entry.stage_identifier.clone());
            queue.push_back(entry.stage_identifier.clone());
        }
    }
    while let Some(selector) = queue.pop_front() {
        for target in targets_by_selector.get(&selector).into_iter().flatten() {
            if anchored.insert(target.clone()) {
                queue.push_back(target.clone());
            }
        }
    }
    for entry in entries {
        if has_static_executor(entry.stage.executor.as_ref()) {
            continue;
        }
        if anchored.contains(&entry.stage_identifier) {
            continue;
        }
        issues.push(format!(
            "{} has no static executor and is not reachable from a static executor through selectedStages",
            entry.stage_identifier
        ));
    }
    issues
}

pub(crate) fn validate_onchain_stage_activation(entries: &[StageEntry]) -> Vec<String> {
    let mut issues = Vec::new();
    let mut zero_hook_stages = BTreeSet::new();
    for entry in entries {
        if entry.stage.receive_signals.is_empty() {
            if entry.stage.has_trigger() {
                continue;
            }
            zero_hook_stages.insert(entry.stage_identifier.as_str());
            issues.push(format!(
                "{} declares no receiveSignals and no trigger and compiles to zero hooks: the stage can never activate on-chain (activation requires either a trigger signal or a Ready receiveSignals hook via StageActivationWitness) and submitSignal reverts StageNotActive forever (deadlock, no recovery path); declare a trigger signal or declare receiveSignals",
                entry.stage_identifier
            ));
        }
    }

    let trigger_stages: Vec<&str> = entries
        .iter()
        .filter(|entry| entry.stage.has_trigger())
        .map(|entry| entry.stage_identifier.as_str())
        .collect();
    if trigger_stages.is_empty() {
        return issues;
    }

    struct ParsedSendSignal {
        full_name: String,
        is_trigger: bool,
        valid_when: Option<Expr>,
    }

    let mut stage_sends: BTreeMap<&str, Vec<ParsedSendSignal>> = BTreeMap::new();
    let mut parsed_hooks: Vec<(&str, Vec<Expr>)> = Vec::with_capacity(entries.len());
    for entry in entries {
        let stage_id = entry.stage_identifier.as_str();
        let mut sends = Vec::with_capacity(entry.stage.send_signals.len());
        for declared in &entry.stage.send_signals {
            let full_name = if declared.name.contains('.') {
                declared.name.clone()
            } else {
                format!("{stage_id}.{}", declared.name)
            };
            let mut valid_when_exprs = Vec::new();
            if let Some(valid_when) = &declared.valid_when {
                for item in valid_when {
                    if let Ok(parsed) = parse_hook(ParseHookRequest {
                        profile: Profile::EvmStrict,
                        gate: Gate::Filter,
                        hook_name: "ADMIT".to_string(),
                        hook: item.clone(),
                    }) {
                        if let Ok(decoded) = decode_compiled_hook(&parsed.ast, Gate::Filter) {
                            valid_when_exprs.push(decoded.expr);
                        }
                    }
                }
            }
            let valid_when = match valid_when_exprs.len() {
                0 => None,
                1 => valid_when_exprs.pop(),
                _ => Some(Expr::And(valid_when_exprs)),
            };
            sends.push(ParsedSendSignal {
                full_name,
                is_trigger: declared.trigger,
                valid_when,
            });
        }
        stage_sends.insert(stage_id, sends);

        if zero_hook_stages.contains(stage_id) {
            continue;
        }
        let mut exprs = Vec::with_capacity(entry.stage.receive_signals.len());
        for raw_expression in entry.stage.receive_signals.values() {
            if let Ok(parsed) = parse_hook_for_profile("HOOK", raw_expression, Profile::EvmStrict) {
                if let Ok(decoded) = decode_compiled_hook(&parsed.ast, Gate::Hook) {
                    exprs.push(decoded.expr);
                }
            }
        }
        parsed_hooks.push((stage_id, exprs));
    }

    let empty_signals: BTreeSet<String> = BTreeSet::new();
    let empty_forbidden: BTreeSet<&str> = BTreeSet::new();
    let mut materialized: BTreeSet<&str> = BTreeSet::new();
    for &birth_stage in &trigger_stages {
        let mut emittable: BTreeSet<String> = BTreeSet::new();
        if let Some(sends) = stage_sends.get(birth_stage) {
            for signal in sends {
                if !signal.is_trigger {
                    continue;
                }
                let ok = signal.valid_when.as_ref().is_none_or(|expr| {
                    expr_satisfiable_from_signals(expr, &empty_signals, &empty_forbidden)
                });
                if ok {
                    emittable.insert(signal.full_name.clone());
                }
            }
        }
        if emittable.is_empty() {
            continue;
        }
        let mut reachable: BTreeSet<&str> = BTreeSet::from([birth_stage]);
        loop {
            let mut changed = false;
            for &stage_id in &reachable {
                if let Some(sends) = stage_sends.get(stage_id) {
                    for signal in sends {
                        if emittable.contains(&signal.full_name) {
                            continue;
                        }
                        let ok = signal.valid_when.as_ref().is_none_or(|expr| {
                            expr_satisfiable_from_signals(expr, &emittable, &empty_forbidden)
                        });
                        if ok {
                            emittable.insert(signal.full_name.clone());
                            changed = true;
                        }
                    }
                }
            }
            for (stage_id, exprs) in &parsed_hooks {
                if reachable.contains(stage_id) {
                    continue;
                }
                if exprs
                    .iter()
                    .any(|expr| expr_satisfiable_from_signals(expr, &emittable, &empty_forbidden))
                {
                    reachable.insert(stage_id);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        materialized.extend(reachable);
    }

    for entry in entries {
        let stage_id = entry.stage_identifier.as_str();
        if !materialized.contains(stage_id) && !zero_hook_stages.contains(stage_id) {
            issues.push(format!(
                "{stage_id} is not reachable for on-chain activation from any trigger stage (deadlock subgraph: none of its receiveSignals hooks can become Ready from trigger stages alone)"
            ));
        }
    }

    issues
}

fn collect_conjunctive_bare_negatives<'a>(expr: &'a Expr, out: &mut BTreeSet<&'a str>) {
    match expr {
        Expr::Not(inner) => {
            if let Expr::Signal(signal) = inner.as_ref() {
                out.insert(signal.as_str());
            }
        }
        Expr::And(terms) => {
            for term in terms {
                collect_conjunctive_bare_negatives(term, out);
            }
        }
        Expr::Signal(_) | Expr::Delay { .. } | Expr::Or(_) => {}
    }
}

fn expr_satisfiable_from_signals(
    expr: &Expr,
    emittable: &BTreeSet<String>,
    forbidden: &BTreeSet<&str>,
) -> bool {
    match expr {
        Expr::Signal(signal) => {
            emittable.contains(signal.as_str()) && !forbidden.contains(signal.as_str())
        }
        Expr::Not(_) => true,
        Expr::Delay { expr, .. } => expr_satisfiable_from_signals(expr, emittable, forbidden),
        Expr::And(terms) => {
            let mut local_forbidden = forbidden.clone();
            for term in terms {
                collect_conjunctive_bare_negatives(term, &mut local_forbidden);
            }
            terms
                .iter()
                .all(|term| expr_satisfiable_from_signals(term, emittable, &local_forbidden))
        }
        Expr::Or(terms) => terms
            .iter()
            .any(|term| expr_satisfiable_from_signals(term, emittable, forbidden)),
    }
}

pub(crate) fn validate_stage_triggers(entries: &[StageEntry]) -> Vec<String> {
    let mut issues = Vec::new();
    for entry in entries {
        if !entry.stage.has_trigger() {
            continue;
        }
        let static_plain_executor = entry.stage.executor.as_ref().is_some_and(|executor| {
            matches!(
                executor.supplier_type.as_str(),
                "individual" | "organization"
            ) && executor
                .supplier_id
                .as_deref()
                .is_some_and(|supplier_id| !supplier_id.trim().is_empty())
        });
        if !static_plain_executor {
            issues.push(format!(
                "{}.sendSignals trigger requires its own static individual/organization executor with supplierID: trigger stages birth orders and cannot be delegated or patched at runtime",
                entry.stage_identifier
            ));
        }
    }
    issues
}

pub(crate) fn validate_receive_signal_references(
    entries: &[StageEntry],
    profile: Profile,
) -> Vec<String> {
    let mut issues = Vec::new();
    let catalog = SignalReferenceCatalog::new(entries);
    for entry in entries {
        for (hook_name, raw_expression) in &entry.stage.receive_signals {
            let path = format!("{}.receiveSignals.{hook_name}", entry.stage_identifier);
            match parse_hook_for_profile("HOOK", raw_expression, profile) {
                Ok(parsed) => {
                    issues.extend(validate_hook_dependency_references(
                        &parsed, &path, &catalog,
                    ));
                    if profile == Profile::EvmStrict {
                        match decode_compiled_hook(&parsed.ast, Gate::Hook) {
                            Ok(decoded) => {
                                issues.extend(validate_evm_expr_limits(&decoded.expr, &path));
                            }
                            Err(err) => issues.push(format!("{path} is invalid: {err}")),
                        }
                    }
                }
                Err(err) => issues.push(format!("{path} is invalid: {err}")),
            }
        }
    }
    issues
}

pub(crate) fn validate_signal_references(
    hook: &ParseHookOutput,
    path: &str,
    entries: &[StageEntry],
) -> Vec<String> {
    let catalog = SignalReferenceCatalog::new(entries);
    validate_hook_dependency_references(hook, path, &catalog)
}

pub(crate) fn validate_receive_signal_keys(entries: &[StageEntry]) -> Vec<String> {
    let mut issues = Vec::new();
    for entry in entries {
        for hook_name in entry.stage.receive_signals.keys() {
            if hook_name.trim().is_empty() {
                issues.push(format!(
                    "{}.receiveSignals contains an empty hook name",
                    entry.stage_identifier
                ));
                continue;
            }
            if hook_name.contains('.')
                || hook_name.contains('#')
                || hook_name.len() > 36
                || hook_name.chars().any(char::is_whitespace)
            {
                issues.push(format!(
                    "{}.receiveSignals.{hook_name} is invalid: key must be 1-36 bytes and must not contain '.', '#' or whitespace",
                    entry.stage_identifier
                ));
            }
        }
    }
    issues
}

struct SignalReferenceCatalog {
    local_sources: BTreeSet<String>,
    stages_by_identifier: BTreeMap<String, StageEntry>,
}

impl SignalReferenceCatalog {
    fn new(entries: &[StageEntry]) -> Self {
        Self {
            local_sources: entries
                .iter()
                .map(|entry| entry.stage.source.clone())
                .collect(),
            stages_by_identifier: entries
                .iter()
                .map(|entry| (entry.stage_identifier.clone(), entry.clone()))
                .collect(),
        }
    }
}

fn validate_hook_dependency_references(
    hook: &ParseHookOutput,
    path: &str,
    catalog: &SignalReferenceCatalog,
) -> Vec<String> {
    let mut issues = Vec::new();
    let mut seen = BTreeSet::new();
    for dependency in &hook.dependencies {
        let key = format!("{}::{}", dependency.source, dependency.signal_name);
        if !seen.insert(key) {
            continue;
        }
        if !catalog.local_sources.contains(&dependency.source) {
            issues.push(format!(
                "{path} references source {} that is not a declared source in this zhixu",
                dependency.source
            ));
            continue;
        }
        let Some((stage_identifier, signal_name)) = parse_signal_reference(&dependency.signal_name)
        else {
            continue;
        };
        let Some(referenced_stage) = catalog.stages_by_identifier.get(&stage_identifier) else {
            issues.push(format!(
                "{path} references unknown stage {stage_identifier}"
            ));
            continue;
        };
        if referenced_stage.stage.source != dependency.source {
            issues.push(format!(
                "{path} references {stage_identifier} under source {}, but stage source is {}",
                dependency.source, referenced_stage.stage.source
            ));
            continue;
        }
        if !declares_signal_expanding_to(
            &referenced_stage.stage.send_signals,
            &referenced_stage.stage_identifier,
            &dependency.signal_name,
        ) {
            issues.push(format!(
                "{path} references unknown signal {stage_identifier}.{signal_name}"
            ));
        }
    }
    issues
}

pub(crate) fn declares_signal_expanding_to(
    send_signals: &[uvp_model::ZhixuSendSignal],
    stage_identifier: &str,
    full_signal_name: &str,
) -> bool {
    send_signals.iter().any(|declared| {
        if declared.name == full_signal_name {
            return true;
        }
        !declared.name.contains('.')
            && format!("{stage_identifier}.{}", declared.name) == full_signal_name
    })
}

fn parse_signal_reference(signal_name: &str) -> Option<(String, String)> {
    let (stage_identifier, signal) = signal_name.split_once('.')?;
    if signal.is_empty() || stage_identifier.is_empty() {
        return None;
    }
    Some((stage_identifier.to_string(), signal.to_string()))
}

pub(crate) fn valid_signal_declaration(value: &str) -> bool {
    let parts: Vec<&str> = value.split('.').collect();
    matches!(parts.len(), 1 | 2) && parts.iter().all(|part| valid_identifier_part(part))
}

fn has_static_executor(executor: Option<&ZhixuExecutor>) -> bool {
    match executor {
        None => false,
        Some(executor) => executor
            .supplier_id
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty()),
    }
}
