use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uvp_replay::{replay_chain_events, ReplayOptions};

const CORPUS: &str = include_str!("../../../fixtures/hook/semantics.v1.json");
const CORPUS_META: &str = include_str!("../../../fixtures/hook/semantics.v1.meta.json");

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Corpus {
    schema_version: String,
    replay_cases: Vec<ReplayCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplayCase {
    name: String,
    #[serde(default)]
    options: ReplayOptions,
    events: Vec<Value>,
    expect: ReplayExpect,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplayExpect {
    #[serde(default)]
    mismatch_count: usize,
    #[serde(default)]
    order_key: Option<String>,
    #[serde(default)]
    signal_key: Option<String>,
    #[serde(default)]
    sender_id: Option<String>,
    #[serde(default)]
    event_id: Option<String>,
    #[serde(default)]
    final_hook_statuses:
        Option<std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>>,
    #[serde(default)]
    final_hook_due_ats:
        Option<std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>>,
    #[serde(default)]
    state_order_keys: Option<Vec<String>>,
    #[serde(default)]
    mismatch_details: Option<Vec<MismatchDetail>>,
    #[serde(default)]
    error_contains: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MismatchDetail {
    reason: String,
    hook: String,
    occurrence: i64,
}

#[test]
fn corpus_is_pinned_by_content_sha256() {
    let meta: Value =
        serde_json::from_str(CORPUS_META).expect("semantic corpus meta fixture should decode");
    assert_eq!(
        meta["algorithm"], "sha256",
        "本钉只实现 sha256；改算法须三线 harness 同批迁移"
    );
    let declared = meta["contentSha256"]
        .as_str()
        .expect("meta 携带 contentSha256");
    let digest = Sha256::digest(CORPUS.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(
        hex, declared,
        "语义语料内容与 fixtures/hook/semantics.v1.meta.json 声明的 sha256 不一致：\
         语料改动必须在同一提交里重算并更新 meta 的 contentSha256，\
         否则三线（Rust/TS/链轨）任一检出旧语料都无人报警"
    );
}

#[test]
fn replays_semantic_corpus() {
    let corpus: Corpus = serde_json::from_str(CORPUS).expect("semantic corpus should decode");
    assert_eq!(
        corpus.schema_version, "uvp.hookSemanticsCorpus.v1",
        "corpus schemaVersion drifted; migrate every consumer before shipping the new file"
    );
    for case in corpus.replay_cases {
        if let Some(expected) = &case.expect.error_contains {
            let err = replay_chain_events(case.events, &case.options)
                .expect_err(format!("{} must fail loudly", case.name).as_str());
            assert!(
                err.to_string().contains(expected),
                "{} error {err:?} did not contain {expected:?}",
                case.name
            );
            continue;
        }
        let result = replay_chain_events(case.events, &case.options)
            .unwrap_or_else(|err| panic!("{} failed to replay: {err}", case.name));
        let mismatches = result["mismatches"]
            .as_array()
            .expect("mismatches should be an array");

        assert_eq!(
            mismatches.len(),
            case.expect.mismatch_count,
            "{}: mismatches={mismatches:?}",
            case.name
        );

        if let Some(order_key) = &case.expect.order_key {
            let signal_key = case
                .expect
                .signal_key
                .as_deref()
                .unwrap_or_else(|| panic!("{} pins orderKey without signalKey", case.name));
            let signal = &result["state"]["orders"][order_key]["signals"][signal_key];
            let sender_id = case.expect.sender_id.as_deref().unwrap_or_default();
            let event_id = case.expect.event_id.as_deref().unwrap_or_default();
            assert_eq!(signal["senderId"], sender_id, "{}", case.name);
            assert_eq!(signal["eventId"], event_id, "{}", case.name);
        }

        if let Some(details) = &case.expect.mismatch_details {
            assert_eq!(
                mismatches.len(),
                details.len(),
                "{} mismatch set size",
                case.name
            );
            for (index, detail) in details.iter().enumerate() {
                assert_eq!(
                    mismatches[index]["reason"], detail.reason,
                    "{} mismatch[{index}] reason",
                    case.name
                );
                assert_eq!(
                    mismatches[index]["hook"], detail.hook,
                    "{} mismatch[{index}] hook",
                    case.name
                );
                assert_eq!(
                    mismatches[index]["occurrence"], detail.occurrence,
                    "{} mismatch[{index}] occurrence",
                    case.name
                );
            }
        }
        if let Some(finals) = &case.expect.final_hook_statuses {
            for (order_key, hooks) in finals {
                for (hook_id, status) in hooks {
                    let actual =
                        &result["state"]["orders"][order_key]["hookStatuses"][hook_id]["status"];
                    assert_eq!(actual.as_str().unwrap_or_default(), status, "{}", case.name);
                }
            }
        }
        if let Some(due_ats) = &case.expect.final_hook_due_ats {
            for (order_key, hooks) in due_ats {
                for (hook_id, due_at) in hooks {
                    let actual =
                        &result["state"]["orders"][order_key]["hookStatuses"][hook_id]["dueAt"];
                    assert_eq!(actual.as_str().unwrap_or_default(), due_at, "{}", case.name);
                }
            }
        }
        if let Some(order_keys) = &case.expect.state_order_keys {
            let orders = result["state"]["orders"]
                .as_object()
                .expect("state orders should be an object");
            for key in order_keys {
                assert!(
                    orders.contains_key(key),
                    "{} missing order {key}",
                    case.name
                );
            }
        }
    }
}
