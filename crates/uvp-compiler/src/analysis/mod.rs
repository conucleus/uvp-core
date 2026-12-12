//! 轨中立 IR 编译入口：共享校验 + hook IR + trigger 集 + signal capabilities + admissions，
//! 按 `Profile::{CloudCompat, EvmStrict}` 参数化（仅 `EvmStrict` 跑链上物化门与
//! `Compatibility::Portable` 门）。

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use uvp_hook_dsl::{parse_hook, DependencyKind, Gate, ParseHookOutput, ParseHookRequest, Profile};
use uvp_model::ZhixuSendSignal;

use crate::lower::{normalize_platform_value, parse_hook_for_profile, value_str, StageEntry};
use crate::validate::{
    valid_identifier_part, valid_signal_declaration, validate_onchain_stage_materialization,
    validate_shared_definition,
};
use crate::{join_issues_bounded, CompilerError, Result};

pub fn compile_zhixu(definition_value: &Value, profile: Profile) -> Result<Value> {
    let validated = validate_shared_definition(definition_value, profile)?;
    if profile == Profile::EvmStrict {
        let materialization_issues =
            validate_onchain_stage_materialization(&validated.stage_entries);
        if !materialization_issues.is_empty() {
            return Err(CompilerError::Issues(join_issues_bounded(
                &materialization_issues,
            )));
        }
    }

    let platform = normalize_platform_value(&validated.definition.spec.platform)?;

    let mut stages = Vec::with_capacity(validated.stage_entries.len());
    for entry in &validated.stage_entries {
        stages.push(stage_analysis(entry, profile)?);
    }

    let signal_capabilities = build_signal_capabilities(&validated.stage_entries)?;
    let admissions = build_signal_admissions(&validated.stage_entries, profile)?;

    Ok(json!({
        "zhixuName": validated.definition.metadata.name,
        "platform": platform,
        "stages": stages,
        "selectedStageBindings": validated.selected_stage_bindings,
        "signalCapabilities": signal_capabilities,
        "admissions": admissions,
    }))
}

fn stage_analysis(entry: &StageEntry, profile: Profile) -> Result<Value> {
    let mut stage = Map::new();
    stage.insert(
        "stageIdentifier".to_string(),
        Value::String(entry.stage_identifier.clone()),
    );
    stage.insert(
        "source".to_string(),
        Value::String(entry.stage.source.clone()),
    );
    stage.insert(
        "triggers".to_string(),
        serialized(&entry.stage.trigger_signal_names())?,
    );
    stage.insert(
        "executor".to_string(),
        match &entry.stage.executor {
            Some(executor) => serialized(executor)?,
            None => Value::Null,
        },
    );
    stage.insert(
        "selectedStages".to_string(),
        serialized(&entry.stage.selected_stages)?,
    );
    stage.insert(
        "fileWriteTargets".to_string(),
        serialized(&entry.stage.file_write_targets)?,
    );
    stage.insert(
        "fileResources".to_string(),
        serialized(&entry.stage.file_resources)?,
    );

    let mut send_signals = Vec::with_capacity(entry.stage.send_signals.len());
    for declared in &entry.stage.send_signals {
        let valid_when = match &declared.valid_when {
            Some(items) => serialized(items)?,
            None => Value::Null,
        };
        send_signals.push(json!({
            "name": declared.name,
            "validWhen": valid_when,
        }));
    }
    stage.insert("sendSignals".to_string(), Value::Array(send_signals));

    let mut hooks = Vec::with_capacity(entry.stage.receive_signals.len());
    for (hook_name, raw_expression) in &entry.stage.receive_signals {
        hooks.push(hook_analysis(hook_name, raw_expression, profile)?);
    }
    stage.insert("hooks".to_string(), Value::Array(hooks));

    Ok(Value::Object(stage))
}

fn hook_analysis(hook_name: &str, raw_expression: &str, profile: Profile) -> Result<Value> {
    let parsed = parse_hook_for_profile(hook_name, raw_expression, profile)?;
    Ok(json!({
        "hookName": hook_name,
        "rawExpression": raw_expression,
        "runtimeCondition": parsed.runtime_condition,
        "normalizedExpression": parsed.normalized_expression,
        "ast": parsed.ast,
        "dependencies": serialized(&parsed.dependencies)?,
    }))
}

fn build_signal_capabilities(entries: &[StageEntry]) -> Result<Vec<Value>> {
    let mut capabilities = Vec::new();
    let mut seen = BTreeSet::new();
    let mut current_order_owners: BTreeMap<(String, String), String> = BTreeMap::new();
    for entry in entries {
        for declared_signal in &entry.stage.send_signals {
            let capability = parse_signal_capability(entry, declared_signal)?;
            let key = format!(
                "{}\0{}\0{}",
                value_str(&capability, "stageIdentifier"),
                value_str(&capability, "targetSource"),
                value_str(&capability, "targetSignalName")
            );
            if !seen.insert(key) {
                return Err(CompilerError::Issues(format!(
                    "D031 {}.sendSignals contains duplicate capability {}",
                    entry.stage_identifier, declared_signal.name
                )));
            }
            let fact_key = (
                value_str(&capability, "targetSource").to_string(),
                value_str(&capability, "targetSignalName").to_string(),
            );
            if let Some(owner) = current_order_owners.get(&fact_key) {
                if *owner != entry.stage_identifier {
                    return Err(CompilerError::Issues(format!(
                        "{}.sendSignals declares the current-order fact key ({}, {}) already owned by {}: one capability has one owner (declare the fact key on a single stage)",
                        entry.stage_identifier, fact_key.0, fact_key.1, owner
                    )));
                }
            }
            current_order_owners.insert(fact_key, entry.stage_identifier.clone());
            capabilities.push(capability);
        }
    }
    capabilities.sort_by(|left, right| {
        value_str(left, "stageIdentifier")
            .cmp(value_str(right, "stageIdentifier"))
            .then(value_str(left, "targetSource").cmp(value_str(right, "targetSource")))
            .then(value_str(left, "targetSignalName").cmp(value_str(right, "targetSignalName")))
    });
    Ok(capabilities)
}

fn parse_signal_capability(entry: &StageEntry, declared_signal: &ZhixuSendSignal) -> Result<Value> {
    if declared_signal.name.is_empty() {
        return Err(CompilerError::Issues(format!(
            "D026 {}.sendSignals: name is required and must be non-empty",
            entry.stage_identifier
        )));
    }
    let declared_signal = declared_signal.name.as_str();
    let target_signal_name = if declared_signal.contains('.') {
        if !valid_signal_declaration(declared_signal) {
            return Err(CompilerError::Issues(format!(
                "{}.sendSignals contains invalid canonical signal {:?}: expected stage.signal with identifier-grammar segments",
                entry.stage_identifier, declared_signal
            )));
        }
        if !declared_signal.starts_with(&format!("{}.", entry.stage_identifier)) {
            return Err(CompilerError::Issues(format!(
                "{}.sendSignals contains canonical signal {:?} that does not address the declaring stage: expected {}.<signal> (the two-part form is an explicit self-reference; bare names expand to the same capability)",
                entry.stage_identifier, declared_signal, entry.stage_identifier
            )));
        }
        declared_signal.to_string()
    } else {
        if !valid_identifier_part(declared_signal) {
            return Err(CompilerError::Issues(format!(
                "{}.sendSignals contains invalid signal name {:?}: must start with an ASCII letter and contain only ASCII letters, digits, '_' or '-'",
                entry.stage_identifier, declared_signal
            )));
        }
        format!("{}.{}", entry.stage_identifier, declared_signal)
    };
    Ok(json!({
        "stageIdentifier": entry.stage_identifier,
        "source": entry.stage.source,
        "declaredSignal": declared_signal,
        "targetSource": entry.stage.source,
        "targetSignalName": target_signal_name,
        "targetOrderRelation": "current",
    }))
}

fn build_signal_admissions(entries: &[StageEntry], profile: Profile) -> Result<Vec<Value>> {
    let mut admissions = Vec::new();
    for entry in entries {
        for declared in &entry.stage.send_signals {
            let Some(valid_when) = &declared.valid_when else {
                continue;
            };
            if valid_when.is_empty() {
                return Err(CompilerError::Issues(format!(
                    "D027 {}.sendSignals[{}].validWhen: must be a non-empty array; drop the key to declare unconditional admission",
                    entry.stage_identifier, declared.name
                )));
            }
            let full_name = if declared.name.contains('.') {
                declared.name.clone()
            } else {
                format!("{}.{}", entry.stage_identifier, declared.name)
            };
            let mut parsed_items = Vec::with_capacity(valid_when.len());
            for (index, item) in valid_when.iter().enumerate() {
                if item.trim().is_empty() {
                    return Err(CompilerError::Issues(format!(
                        "D027 {}.sendSignals[{}].validWhen[{index}]: must be a non-blank item; drop the key to declare unconditional admission",
                        entry.stage_identifier, declared.name
                    )));
                }
                let parsed = parse_hook(ParseHookRequest {
                    profile,
                    gate: Gate::Filter,
                    hook_name: "ADMIT".to_string(),
                    hook: item.clone(),
                })
                .map_err(|err| {
                    CompilerError::Issues(format!(
                        "{}.sendSignals[{}].validWhen[{index}] is invalid: {err}",
                        entry.stage_identifier, declared.name
                    ))
                })?;
                if parsed
                    .dependencies
                    .iter()
                    .any(|dependency| dependency.signal_name == full_name)
                {
                    return Err(CompilerError::Issues(format!(
                        "D028 {}.sendSignals[{}].validWhen[{index}]: expression addresses the declaring signal itself ({}); admission judges the pre-state, which never contains the emission being judged",
                        entry.stage_identifier, declared.name, full_name
                    )));
                }
                let admission_issues = crate::validate::validate_signal_references(
                    &parsed,
                    &format!(
                        "{}.sendSignals[{}].validWhen[{index}]",
                        entry.stage_identifier, declared.name
                    ),
                    entries,
                );
                if !admission_issues.is_empty() {
                    return Err(CompilerError::Issues(admission_issues.join("; ")));
                }
                if parsed.source != entry.stage.source {
                    return Err(CompilerError::Issues(format!(
                        "D032 {}.sendSignals[{}].validWhen[{index}]: cross-source validWhen is forbidden (expected owning stage source {}, got {})",
                        entry.stage_identifier, declared.name, entry.stage.source, parsed.source
                    )));
                }
                parsed_items.push(parsed);
            }
            let mut dependencies = Vec::new();
            let mut seen: BTreeSet<(String, String, DependencyKind, Option<i64>)> = BTreeSet::new();
            for parsed in &parsed_items {
                for dependency in &parsed.dependencies {
                    if !seen.insert((
                        dependency.source.clone(),
                        dependency.signal_name.clone(),
                        dependency.kind,
                        dependency.delay_seconds,
                    )) {
                        continue;
                    }
                    dependencies.push(serialized(dependency)?);
                }
            }
            let composed_ast = compose_ast_admission(&parsed_items, valid_when);
            if profile == Profile::EvmStrict {
                let decoded = uvp_hook_dsl::decode_compiled_hook(&composed_ast, Gate::Filter)
                    .map_err(|err| {
                        CompilerError::Issues(format!(
                            "{}.sendSignals[{}].validWhen is invalid: {err}",
                            entry.stage_identifier, declared.name
                        ))
                    })?;
                let limit_issues = crate::validate::validate_evm_expr_limits(
                    &decoded.expr,
                    &format!(
                        "{}.sendSignals[{}].validWhen",
                        entry.stage_identifier, declared.name
                    ),
                );
                if !limit_issues.is_empty() {
                    return Err(CompilerError::Issues(limit_issues.join("; ")));
                }
            }
            let mut admission = Map::new();
            admission.insert(
                "stageIdentifier".to_string(),
                Value::String(entry.stage_identifier.clone()),
            );
            admission.insert("signalName".to_string(), Value::String(full_name));
            admission.insert(
                "rawExpression".to_string(),
                Value::Array(
                    valid_when
                        .iter()
                        .map(|item| Value::String(item.clone()))
                        .collect(),
                ),
            );
            admission.insert(
                "normalizedExpression".to_string(),
                Value::String(compose_normalized_admission(&parsed_items)),
            );
            admission.insert("ast".to_string(), composed_ast);
            admission.insert("dependencies".to_string(), Value::Array(dependencies));
            admissions.push(Value::Object(admission));
        }
    }
    admissions.sort_by(|left, right| {
        value_str(left, "stageIdentifier")
            .cmp(value_str(right, "stageIdentifier"))
            .then(value_str(left, "signalName").cmp(value_str(right, "signalName")))
    });
    Ok(admissions)
}

fn compose_normalized_admission(parsed_items: &[ParseHookOutput]) -> String {
    if parsed_items.len() == 1 {
        return parsed_items[0].normalized_expression.clone();
    }
    let conditions: Vec<String> = parsed_items
        .iter()
        .map(|parsed| {
            let condition = parsed
                .normalized_expression
                .split_once("::")
                .map(|(_, condition)| condition)
                .unwrap_or(parsed.normalized_expression.as_str());
            if has_top_level_or(condition) {
                format!("({condition})")
            } else {
                condition.to_string()
            }
        })
        .collect();
    format!("{}::{}", parsed_items[0].source, conditions.join("&"))
}

fn has_top_level_or(condition: &str) -> bool {
    let mut depth = 0i32;
    for character in condition.chars() {
        match character {
            '(' => depth += 1,
            ')' => depth -= 1,
            '|' if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

fn compose_ast_admission(parsed_items: &[ParseHookOutput], raw_items: &[String]) -> Value {
    if parsed_items.len() == 1 {
        return parsed_items[0].ast.clone();
    }
    let terms: Vec<Value> = parsed_items
        .iter()
        .map(|parsed| parsed.ast["condition"].clone())
        .collect();
    json!({
        "raw": raw_items.join(" & "),
        "source": parsed_items[0].source,
        "condition": {"kind": "and", "terms": terms},
    })
}

fn serialized<T: serde::Serialize>(value: &T) -> Result<Value> {
    serde_json::to_value(value).map_err(|err| CompilerError::Message(err.to_string()))
}
