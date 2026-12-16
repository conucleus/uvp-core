use serde_json::{Map, Number, Value};
use sha3::{Digest, Keccak256};
use thiserror::Error;

pub const DEFINITION_FINGERPRINT_DOMAIN: &str = "uvp:definition-fingerprint:v1";

pub const DOCK_UID_DOMAIN: &str = "uvp:dock-uid:v1";

pub const HOOK_PLAN_HASH_DOMAIN: &str = "uvp:hook-plan-artifact:v1";

pub const ONCHAIN_PLAN_HASH_DOMAIN: &str = "uvp:onchain-hook-plan-artifact:v1";

const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

#[derive(Debug, Error)]
pub enum CanonicalError {
    #[error(
        "float-form JSON number {token:?} is rejected: canonical hash inputs accept integer \
         number literals only (cross-language float formatting diverges)"
    )]
    FloatNumber { token: String },
    #[error(
        "integer JSON number {token:?} exceeds IEEE-754 safe integer range \
         (-(2^53 - 1)..=(2^53 - 1)): rejected to prevent cross-language Rust/JS fingerprint drift"
    )]
    UnsafeInteger { token: String },
}

pub type Result<T> = std::result::Result<T, CanonicalError>;

pub fn canonicalize(value: &Value) -> Result<Value> {
    match value {
        Value::Null | Value::Bool(_) | Value::String(_) => Ok(value.clone()),
        Value::Number(number) => canonicalize_number(number),
        Value::Array(items) => Ok(Value::Array(
            items.iter().map(canonicalize).collect::<Result<Vec<_>>>()?,
        )),
        Value::Object(record) => {
            let mut sorted = Map::new();
            let mut keys = record.keys().collect::<Vec<_>>();
            keys.sort();
            for key in keys {
                sorted.insert(key.clone(), canonicalize(&record[key])?);
            }
            Ok(Value::Object(sorted))
        }
    }
}

pub fn canonical_stringify(value: &Value) -> Result<String> {
    Ok(serde_json::to_string(&canonicalize(value)?).expect("canonical JSON should serialize"))
}

pub fn hash_canonical(domain: &str, payload: &Value) -> Result<String> {
    let canonical = canonical_stringify(payload)?;
    Ok(keccak256_utf8_hex(&format!("{domain}:{canonical}")))
}

fn is_null_or_empty_collection(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
        _ => false,
    }
}

fn normalize_stage_defaults(stage: &mut Map<String, Value>) {
    if stage.get("executor").is_some_and(Value::is_null) {
        stage.remove("executor");
    } else if let Some(executor_obj) = stage.get_mut("executor").and_then(Value::as_object_mut) {
        if executor_obj
            .get("supplierID")
            .is_some_and(|value| value.is_null() || value.as_str() == Some(""))
        {
            executor_obj.remove("supplierID");
        }
    }
    for key in [
        "selectedStages",
        "fileWriteTargets",
        "receiveSignals",
        "fileResources",
        "sendSignals",
    ] {
        if stage.get(key).is_some_and(is_null_or_empty_collection) {
            stage.remove(key);
        }
    }
    let stage_name = stage
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    if let Some(send_signals) = stage
        .get_mut("sendSignals")
        .and_then(|value| value.as_array_mut())
    {
        for signal in send_signals {
            if let Some(signal_obj) = signal.as_object_mut() {
                if let (Some(stage_name), Some(raw_name)) = (
                    stage_name.as_deref(),
                    signal_obj.get("name").and_then(Value::as_str),
                ) {
                    let trimmed = raw_name.trim();
                    if let Some(rest) = trimmed
                        .strip_prefix(stage_name)
                        .and_then(|suffix| suffix.strip_prefix('.'))
                    {
                        if !rest.is_empty() && !rest.contains('.') {
                            signal_obj
                                .insert("name".to_string(), Value::String(rest.to_string()));
                        }
                    }
                }
                if signal_obj
                    .get("trigger")
                    .is_some_and(|value| value.is_null() || *value == Value::Bool(false))
                {
                    signal_obj.remove("trigger");
                }
                if signal_obj
                    .get("validWhen")
                    .is_some_and(is_null_or_empty_collection)
                {
                    signal_obj.remove("validWhen");
                }
            }
        }
    }
}

fn strip_definition_identity_fields(mut definition: Value) -> Value {
    if let Some(root) = definition.as_object_mut() {
        if let Some(metadata) = root
            .get_mut("metadata")
            .and_then(|metadata| metadata.as_object_mut())
        {
            metadata.remove("name");
            metadata.remove("annotations");
            metadata.remove("labels");
        }
        if let Some(spec) = root.get_mut("spec").and_then(|spec| spec.as_object_mut()) {
            spec.remove("platform");
            spec.remove("nucleation");
            if let Some(stages) = spec
                .get_mut("stages")
                .and_then(|stages| stages.as_array_mut())
            {
                for stage in stages {
                    if let Some(stage_obj) = stage.as_object_mut() {
                        normalize_stage_defaults(stage_obj);
                    }
                }
            }
        }
    }
    definition
}

fn strip_dock_display_fields(mut dock: Value) -> Value {
    if let Some(metadata) = dock
        .as_object_mut()
        .and_then(|root| root.get_mut("metadata"))
        .and_then(|metadata| metadata.as_object_mut())
    {
        metadata.remove("name");
        metadata.remove("annotations");
        metadata.remove("labels");
    }
    dock
}

fn content_digest(domain: &str, document: &Value, strip: fn(Value) -> Value) -> Result<String> {
    hash_canonical(domain, &strip(document.clone()))
}

pub fn derive_definition_fingerprint(definition: &Value) -> Result<String> {
    content_digest(
        DEFINITION_FINGERPRINT_DOMAIN,
        definition,
        strip_definition_identity_fields,
    )
}

pub fn derive_definition_fingerprint_json(input_json: &str) -> String {
    let result = serde_json::from_str::<Value>(input_json)
        .map_err(|err| format!("definition is not valid JSON: {err}"))
        .and_then(|definition| {
            if !definition.is_object() {
                return Err("definition must be a JSON object".to_string());
            }
            derive_definition_fingerprint(&definition).map_err(|err| err.to_string())
        });
    uvp_model::envelope_json(result)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockIdentity {
    pub dkid: String,
    pub doc_hash: String,
}

pub fn derive_dock_identity(dock: &Value) -> Result<DockIdentity> {
    let doc_hash = content_digest(DOCK_UID_DOMAIN, dock, strip_dock_display_fields)?;
    Ok(DockIdentity {
        dkid: format!("zd-{}", &doc_hash[2..34]),
        doc_hash,
    })
}

pub fn keccak256_utf8_hex(value: &str) -> String {
    let digest = Keccak256::digest(value.as_bytes());
    format!(
        "0x{}",
        digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    )
}

fn canonicalize_number(number: &Number) -> Result<Value> {
    if number.is_f64() {
        return Err(CanonicalError::FloatNumber {
            token: number.to_string(),
        });
    }
    let within_safe_range = number
        .as_i64()
        .is_some_and(|n| (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&n))
        || number
            .as_u64()
            .is_some_and(|n| n <= MAX_SAFE_INTEGER as u64);
    if !within_safe_range {
        return Err(CanonicalError::UnsafeInteger {
            token: number.to_string(),
        });
    }
    Ok(Value::Number(number.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn definition_fingerprint_is_content_derived_and_track_agnostic() {
        let base = json!({
            "apiVersion": "uvp/v0",
            "kind": "Zhixu",
            "metadata": {
                "name": "weaving_order",
                "annotations": {"origin": "console"},
                "labels": {"domain": "demo"}
            },
            "spec": {
                "platform": {"type": "cloud"},
                "nucleation": {"id": "n1"},
                "stages": [{"name": "main"}]
            }
        });
        let fp = derive_definition_fingerprint(&base).unwrap();
        assert!(fp.starts_with("0x"));
        assert_eq!(fp.len(), 66);
        assert!(fp[2..].chars().all(|c| c.is_ascii_hexdigit()), "{fp}");

        let changed_metadata = json!({
            "apiVersion": "uvp/v0", "kind": "Zhixu",
            "metadata": {
                "name": "renamed_order",
                "annotations": {"origin": "chain"},
                "labels": {"domain": "other", "owner": "someone"}
            },
            "spec": {
                "platform": {"type": "blockchain", "provider": "eth", "network": "base"},
                "nucleation": {"id": "n2"},
                "stages": [{"name": "main"}]
            }
        });
        assert_eq!(fp, derive_definition_fingerprint(&changed_metadata).unwrap());

        let stripped_shell = json!({
            "apiVersion": "uvp/v0", "kind": "Zhixu",
            "metadata": {},
            "spec": {"stages": [{"name": "main"}]}
        });
        assert_eq!(fp, derive_definition_fingerprint(&stripped_shell).unwrap());

        let changed_logic = json!({
            "apiVersion": "uvp/v0", "kind": "Zhixu",
            "metadata": {"name": "weaving_order"},
            "spec": {
                "platform": {"type": "cloud"},
                "nucleation": {"id": "n1"},
                "stages": [{"name": "other"}]
            }
        });
        assert_ne!(fp, derive_definition_fingerprint(&changed_logic).unwrap());

        let reordered = serde_json::from_str::<Value>(
            r#"{"spec":{"stages":[{"name":"main"}],"nucleation":{"id":"n1"},"platform":{"type":"cloud"}},"metadata":{"labels":{"domain":"demo"},"annotations":{"origin":"console"},"name":"weaving_order"},"kind":"Zhixu","apiVersion":"uvp/v0"}"#,
        )
        .unwrap();
        assert_eq!(fp, derive_definition_fingerprint(&reordered).unwrap());
    }

    #[test]
    fn definition_fingerprint_normalizes_empty_stage_defaults_to_match_omitempty() {
        let omitted = json!({
            "apiVersion": "uvp/v0",
            "kind": "Zhixu",
            "metadata": {"name": "omitempty_parity"},
            "spec": {
                "platform": {"type": "cloud"},
                "nucleation": {"id": "n1"},
                "stages": [{
                    "name": "main",
                    "sendSignals": [
                        {"name": "str"},
                        {"name": "cmp"}
                    ]
                }]
            }
        });
        let explicit_defaults = json!({
            "apiVersion": "uvp/v0",
            "kind": "Zhixu",
            "metadata": {"name": "omitempty_parity"},
            "spec": {
                "platform": {"type": "blockchain"},
                "nucleation": {"id": "n2"},
                "stages": [{
                    "name": "main",
                    "selectedStages": [],
                    "fileWriteTargets": [],
                    "receiveSignals": {},
                    "fileResources": [],
                    "sendSignals": [
                        {"name": "str", "trigger": false, "validWhen": []},
                        {"name": "cmp", "trigger": false}
                    ]
                }]
            }
        });
        let explicit_empty_file_resources_obj = json!({
            "apiVersion": "uvp/v0",
            "kind": "Zhixu",
            "metadata": {"name": "omitempty_parity"},
            "spec": {
                "stages": [{
                    "name": "main",
                    "fileResources": {},
                    "sendSignals": [
                        {"name": "str"},
                        {"name": "cmp"}
                    ]
                }]
            }
        });
        let fp = derive_definition_fingerprint(&omitted).unwrap();
        assert_eq!(fp, derive_definition_fingerprint(&explicit_defaults).unwrap());
        assert_eq!(
            fp,
            derive_definition_fingerprint(&explicit_empty_file_resources_obj).unwrap()
        );

        let with_trigger_true = json!({
            "apiVersion": "uvp/v0",
            "kind": "Zhixu",
            "metadata": {"name": "omitempty_parity"},
            "spec": {
                "stages": [{
                    "name": "main",
                    "sendSignals": [
                        {"name": "str", "trigger": true},
                        {"name": "cmp"}
                    ]
                }]
            }
        });
        assert_ne!(fp, derive_definition_fingerprint(&with_trigger_true).unwrap());
    }

    #[test]
    fn definition_fingerprint_normalizes_null_stage_fields_and_tracks_file_resources() {
        let omitted = json!({
            "apiVersion": "uvp/v0",
            "kind": "Zhixu",
            "metadata": {"name": "null_parity"},
            "spec": {
                "stages": [{
                    "name": "main",
                    "sendSignals": [{"name": "str"}]
                }]
            }
        });
        let with_nulls = json!({
            "apiVersion": "uvp/v0",
            "kind": "Zhixu",
            "metadata": {"name": "null_parity"},
            "spec": {
                "stages": [{
                    "name": "main",
                    "executor": null,
                    "fileResources": null,
                    "sendSignals": [{"name": "str", "validWhen": null, "trigger": null}]
                }]
            }
        });
        let base_fp = derive_definition_fingerprint(&omitted).unwrap();
        assert_eq!(base_fp, derive_definition_fingerprint(&with_nulls).unwrap());

        let with_file_v1 = json!({
            "apiVersion": "uvp/v0",
            "kind": "Zhixu",
            "metadata": {"name": "null_parity"},
            "spec": {
                "stages": [{
                    "name": "main",
                    "fileResources": {"spec": {"version": 1}},
                    "sendSignals": [{"name": "str"}]
                }]
            }
        });
        let with_file_v2 = json!({
            "apiVersion": "uvp/v0",
            "kind": "Zhixu",
            "metadata": {"name": "null_parity"},
            "spec": {
                "stages": [{
                    "name": "main",
                    "fileResources": {"spec": {"version": 2}},
                    "sendSignals": [{"name": "str"}]
                }]
            }
        });
        let fp_v1 = derive_definition_fingerprint(&with_file_v1).unwrap();
        let fp_v2 = derive_definition_fingerprint(&with_file_v2).unwrap();
        assert_ne!(base_fp, fp_v1);
        assert_ne!(fp_v1, fp_v2);
    }

    #[test]
    fn definition_fingerprint_rejects_unsafe_integer_above_js_max_safe_integer() {
        let unsafe_int_def = json!({
            "apiVersion": "uvp/v0",
            "kind": "Zhixu",
            "metadata": {"name": "unsafe_int"},
            "spec": {
                "stages": [{
                    "name": "main",
                    "fileResources": {"big": 9007199254740993_u64}
                }]
            }
        });
        let err = derive_definition_fingerprint(&unsafe_int_def).unwrap_err();
        assert!(
            matches!(err, CanonicalError::UnsafeInteger { ref token } if token == "9007199254740993"),
            "expected UnsafeInteger, got {err:?}"
        );
    }

    #[test]
    fn dock_identity_ignores_display_fields_including_labels() {
        let dock = json!({
            "apiVersion": "uvp/v0",
            "kind": "Dock",
            "metadata": {"name": "a_to_b", "annotations": {"note": "v1"}, "labels": {"domain": "demo"}},
            "spec": {"from": {"zhixu": "zx-a"}}
        });
        let renamed = json!({
            "apiVersion": "uvp/v0",
            "kind": "Dock",
            "metadata": {"name": "renamed", "annotations": {"note": "v2"}, "labels": {"domain": "other"}},
            "spec": {"from": {"zhixu": "zx-a"}}
        });
        let empty_labels = json!({
            "apiVersion": "uvp/v0",
            "kind": "Dock",
            "metadata": {"name": "a_to_b", "labels": {}},
            "spec": {"from": {"zhixu": "zx-a"}}
        });
        let changed_spec = json!({
            "apiVersion": "uvp/v0",
            "kind": "Dock",
            "metadata": {"name": "a_to_b"},
            "spec": {"from": {"zhixu": "zx-b"}}
        });
        let base = derive_dock_identity(&dock).unwrap();
        let same = derive_dock_identity(&renamed).unwrap();
        let same_empty = derive_dock_identity(&empty_labels).unwrap();
        let changed = derive_dock_identity(&changed_spec).unwrap();
        assert!(base.dkid.starts_with("zd-") && base.dkid.len() == 35);
        assert_eq!(base, same);
        assert_eq!(base, same_empty);
        assert_ne!(base.doc_hash, changed.doc_hash);
        assert_ne!(base.dkid, changed.dkid);
    }
}
