use clap::{Parser, Subcommand};
use std::fs;
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "uvp-core")]
#[command(about = "UVP semantic core CLI")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    ParseHook {
        request: String,
    },
    EvalCompiledHook {
        request: String,
    },
    Compile {
        request: String,
    },
    Replay {
        request: String,
    },
    LintHook {
        hook: String,
        #[arg(long, default_value = "evm_strict")]
        profile: String,
    },
    Lint {
        path: String,
        #[arg(long, default_value = "text")]
        format: String,
        #[arg(long = "deny")]
        deny: Vec<String>,
    },
    Version,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Version => {
            println!("{}", uvp_hook_dsl::CORE_VERSION);
            ExitCode::SUCCESS
        }
        Command::Lint { path, format, deny } => run_lint(&path, &format, &deny),
        command => {
            let output = match run(command) {
                Ok(output) => output,
                Err(message) => failure_envelope(&message),
            };
            println!("{output}");
            if envelope_failed(&output) {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
    }
}

fn failure_envelope(message: &str) -> String {
    serde_json::to_string(&serde_json::json!({
        "ok": false,
        "diagnostics": [{ "message": message }],
    }))
    .expect("failure envelope should serialize")
}

fn run(command: Command) -> Result<String, String> {
    match command {
        Command::ParseHook { request } => Ok(uvp_hook_dsl::parse_hook_json(&read_arg(&request)?)),
        Command::EvalCompiledHook { request } => {
            Ok(uvp_hook_dsl::eval_compiled_hook_json(&read_arg(&request)?))
        }
        Command::Compile { request } => Ok(uvp_compiler::compile_json(&read_arg(&request)?)),
        Command::Replay { request } => Ok(uvp_replay::replay_json(&read_arg(&request)?)),
        Command::LintHook { hook, profile } => {
            if !matches!(profile.as_str(), "evm_strict" | "cloud_compat") {
                return Err(format!(
                    "unknown --profile value {profile:?}: expected evm_strict|cloud_compat"
                ));
            }
            let request = serde_json::to_string(&serde_json::json!({
                "profile": profile,
                "hookName": "LINT",
                "hook": read_arg(&hook)?,
            }))
            .map_err(|err| err.to_string())?;
            Ok(uvp_hook_dsl::lint_hook_json(&request))
        }
        Command::Lint { .. } | Command::Version => unreachable!("handled in main"),
    }
}

fn run_lint(path: &str, format: &str, deny: &[String]) -> ExitCode {
    if !matches!(format, "text" | "json") {
        eprintln!("error: unsupported --format value {format:?} (expected \"text\" or \"json\")");
        return ExitCode::FAILURE;
    }
    let deny_policy = match parse_deny_policy(deny) {
        Ok(policy) => policy,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };
    let (definition, raw, is_yaml) = match read_definition_with_source(path) {
        Ok(result) => result,
        Err(err) => {
            eprintln!("failed to read {path}: {err}");
            return ExitCode::FAILURE;
        }
    };
    let request = serde_json::json!({ "definition": definition }).to_string();
    let envelope = uvp_compiler::lint::lint_zhixu_json(&request);
    let mut value: serde_json::Value = match serde_json::from_str(&envelope) {
        Ok(value) => value,
        Err(err) => {
            eprintln!("unparseable lint envelope: {err}: {envelope}");
            return ExitCode::FAILURE;
        }
    };
    if value.get("ok").and_then(|ok| ok.as_bool()) != Some(true) {
        if format == "json" {
            println!("{envelope}");
        } else {
            let messages: Vec<&str> = value
                .get("diagnostics")
                .and_then(|item| item.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.get("message").and_then(|m| m.as_str()))
                        .collect()
                })
                .unwrap_or_default();
            eprintln!("lint did not run: {}", messages.join("; "));
        }
        return ExitCode::FAILURE;
    }
    if is_yaml {
        if let Some(diagnostics) = value
            .get_mut("value")
            .and_then(|report| report.get_mut("diagnostics"))
            .and_then(|item| item.as_array_mut())
        {
            diagnostics.extend(
                uvp_hook_dsl::lint_yaml_ambiguous_scalars(&raw)
                    .into_iter()
                    .map(|diagnostic| serde_json::to_value(&diagnostic).unwrap_or_default()),
            );
        }
    }
    let report = &value["value"];
    match format {
        "json" => println!("{}", serde_json::to_string(&value).unwrap_or(envelope)),
        "text" => print_lint_text(report),
        _ => unreachable!("validated at entry"),
    }
    if denied_by_policy(report, &deny_policy) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn read_definition_with_source(path: &str) -> Result<(serde_json::Value, String, bool), String> {
    let content = fs::read_to_string(path).map_err(|err| err.to_string())?;
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) {
        return Ok((value, content, false));
    }
    let definition =
        serde_yaml_ng::from_str::<serde_json::Value>(&content).map_err(|err| err.to_string())?;
    Ok((definition, content, true))
}

fn print_lint_text(report: &serde_json::Value) {
    let diagnostics = report
        .get("diagnostics")
        .and_then(|item| item.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if diagnostics.is_empty() {
        println!("lint: no diagnostics");
        return;
    }
    for diagnostic in diagnostics {
        let severity = diagnostic
            .get("severity")
            .and_then(|s| s.as_str())
            .unwrap_or("");
        let code = diagnostic
            .get("code")
            .and_then(|c| c.as_str())
            .unwrap_or("");
        let hook = diagnostic
            .get("hookName")
            .and_then(|h| h.as_str())
            .unwrap_or("-");
        let message = diagnostic
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("");
        println!("{severity:<8} {code} [{hook}] {message}");
        if let Some(explanation) = diagnostic.get("explanation").and_then(|e| e.as_str()) {
            println!("         {explanation}");
        }
    }
    println!(
        "lint: {} diagnostic(s) (semantic version {})",
        diagnostics.len(),
        report
            .get("semanticVersion")
            .and_then(|v| v.as_str())
            .unwrap_or("-")
    );
}

fn parse_deny_policy(deny: &[String]) -> Result<Vec<DenyRule>, String> {
    let mut policy = Vec::with_capacity(deny.len());
    for token in deny {
        match token.as_str() {
            "error" => policy.push(DenyRule::Severity("error")),
            "warning" => policy.push(DenyRule::Severity("warning")),
            "info" => policy.push(DenyRule::Severity("info")),
            code if code
                .strip_prefix("UVP-L")
                .is_some_and(|digits| digits.len() == 3 && digits.bytes().all(|b| b.is_ascii_digit())) =>
            {
                policy.push(DenyRule::Code(code.to_string()))
            }
            other => {
                return Err(format!(
                    "unknown --deny value {other:?}: expected error|warning|info or a UVP-L### lint code"
                ))
            }
        }
    }
    Ok(policy)
}

fn denied_by_policy(report: &serde_json::Value, policy: &[DenyRule]) -> bool {
    if policy.is_empty() {
        return false;
    }
    let diagnostics = report
        .get("diagnostics")
        .and_then(|item| item.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    diagnostics.iter().any(|diagnostic| {
        let severity = diagnostic
            .get("severity")
            .and_then(|s| s.as_str())
            .unwrap_or("");
        let code = diagnostic
            .get("code")
            .and_then(|c| c.as_str())
            .unwrap_or("");
        policy.iter().any(|rule| match rule {
            DenyRule::Severity(want) => severity == *want,
            DenyRule::Code(want) => code == want,
        })
    })
}

enum DenyRule {
    Severity(&'static str),
    Code(String),
}

fn envelope_failed(output: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(output)
        .ok()
        .and_then(|value| value.get("ok").and_then(|ok| ok.as_bool()))
        .is_none_or(|ok| !ok)
}

fn read_arg(value: &str) -> Result<String, String> {
    if let Some(path) = value.strip_prefix('@') {
        return fs::read_to_string(path).map_err(|err| format!("failed to read {path}: {err}"));
    }
    Ok(value.to_string())
}
