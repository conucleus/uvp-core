//! uvp-compiler：轨中立 IR 编译器（按 `Profile::{CloudCompat, EvmStrict}` 参数化）、
//! Dock 文档校验与 `uvp.dock.v1` 产物，以及同 Stage Hook 关系 lint。

use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;
use uvp_hook_dsl::Profile;

pub use analysis::compile_zhixu;
pub use dock::{
    compile_dock_artifact, compile_dock_artifact_for_target, DockTarget,
    DOCK_ARTIFACT_SCHEMA_VERSION,
};

pub mod dock;
pub mod lint;

mod analysis;
mod lower;
mod validate;

#[cfg(test)]
mod tests;

#[derive(Debug, Error)]
pub enum CompilerError {
    #[error("{0}")]
    Message(String),
    #[error("compilation failed: {0}")]
    Issues(String),
}

pub(crate) const MAX_ISSUES_STRING_BYTES: usize = 16 * 1024;

pub(crate) fn join_issues_bounded(issues: &[String]) -> String {
    let mut out = String::new();
    let mut remaining = issues.len();
    for issue in issues {
        remaining -= 1;
        let piece = if out.is_empty() {
            issue.clone()
        } else {
            format!("; {issue}")
        };
        if out.len() + piece.len() > MAX_ISSUES_STRING_BYTES {
            out.push_str(&format!(
                "; …({} issues truncated: error string capped at {MAX_ISSUES_STRING_BYTES} bytes)",
                remaining + 1
            ));
            return out;
        }
        out.push_str(&piece);
    }
    out
}

type Result<T> = std::result::Result<T, CompilerError>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompileProfile {
    Cloud,
    #[default]
    Chain,
}

impl CompileProfile {
    pub fn hook_profile(self) -> Profile {
        match self {
            CompileProfile::Cloud => Profile::CloudCompat,
            CompileProfile::Chain => Profile::EvmStrict,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct CompileRequest {
    #[serde(default)]
    pub profile: CompileProfile,
    pub definition: Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct AnalyzeDockRequest {
    #[serde(default = "default_dock_target")]
    pub target: String,
    pub dock: Value,
    pub published: Value,
}

fn default_dock_target() -> String {
    "cloud".to_string()
}

pub fn compile_json(input: &str) -> String {
    let result = serde_json::from_str::<CompileRequest>(input)
        .map_err(|err| CompilerError::Message(format!("invalid compile request: {err}")))
        .and_then(|req| compile_request(&req));
    uvp_model::envelope_json(result)
}

pub fn analyze_dock_json(input: &str) -> String {
    let result = serde_json::from_str::<AnalyzeDockRequest>(input)
        .map_err(|err| CompilerError::Message(format!("invalid analyze dock request: {err}")))
        .and_then(|req| {
            let target = match req.target.as_str() {
                "cloud" => dock::DockTarget::Cloud,
                "chain" => dock::DockTarget::Chain,
                other => {
                    return Err(CompilerError::Message(format!(
                        "unsupported dock target {other:?} (expected \"cloud\" or \"chain\")"
                    )));
                }
            };
            dock::compile_dock_artifact_for_target(&req.dock, &req.published, target)
                .map_err(|issues| dock::dock_error(&issues))
        });
    uvp_model::envelope_json(result)
}

pub fn compile_request(req: &CompileRequest) -> Result<Value> {
    compile_zhixu(&req.definition, req.profile.hook_profile())
}
