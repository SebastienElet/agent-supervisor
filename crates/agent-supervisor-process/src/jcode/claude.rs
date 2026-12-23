use serde_json::{Map, Value};

use crate::command::ProcessError;

use super::resource::{build_isolated_command, run_measured_command};
use super::{
    AdapterRequest, AdapterRunResult, AdapterSafetyChecks, AdapterStatus, ExperimentHarness,
    ResourceUsage, SessionCorrelation, extract_token_usage, map_process_error,
    parse_last_json_object, validate_request,
};

const FORBIDDEN_CLAUDE_FLAGS: &[&str] = &[
    "--dangerously-skip-permissions",
    "--allow-dangerously-skip-permissions",
    "bypassPermissions",
];

#[must_use]
pub fn run_claude_code(request: &AdapterRequest) -> AdapterRunResult {
    if let Err(reason) = validate_request(request) {
        return AdapterRunResult::refused(
            ExperimentHarness::ClaudeCode,
            request,
            AdapterStatus::RefusedUnsafePolicy,
            reason,
        );
    }

    let mut args = vec![
        "--print".to_owned(),
        "--output-format".to_owned(),
        "json".to_owned(),
        "--permission-mode".to_owned(),
        "default".to_owned(),
        "--model".to_owned(),
        request.model.clone(),
    ];
    if let Some(budget) = &request.max_budget_usd {
        args.extend(["--max-budget-usd".to_owned(), budget.clone()]);
    }
    if let Some(settings) = &request.settings_path {
        args.extend([
            "--settings".to_owned(),
            settings.to_string_lossy().into_owned(),
        ]);
    }
    if let Some(session_id) = &request.resume_session_id {
        args.extend(["--resume".to_owned(), session_id.clone()]);
    }
    args.push(request.prompt.clone());

    if args
        .iter()
        .any(|arg| FORBIDDEN_CLAUDE_FLAGS.contains(&arg.as_str()))
    {
        return AdapterRunResult::refused(
            ExperimentHarness::ClaudeCode,
            request,
            AdapterStatus::RefusedUnsafePolicy,
            "approval bypass flags are forbidden".to_owned(),
        );
    }

    let mut command = build_isolated_command(
        request.binary.as_os_str(),
        &request.worktree,
        &request.isolated_home,
        &request.allowed_env_vars,
    );
    command.env("DISABLE_TELEMETRY", "1").args(&args);

    match run_measured_command(&mut command, request.timeout) {
        Ok(output) => parse_claude_output(
            request,
            &output.stdout,
            &output.stderr,
            output.exit_code,
            output.resource_usage,
        ),
        Err(err) => map_process_error(ExperimentHarness::ClaudeCode, request, &err, true),
    }
}

fn parse_claude_output(
    request: &AdapterRequest,
    stdout: &[u8],
    stderr: &[u8],
    exit_code: Option<i32>,
    resource_usage: ResourceUsage,
) -> AdapterRunResult {
    let stdout_text = String::from_utf8_lossy(stdout);
    let stderr_text = String::from_utf8_lossy(stderr);
    let parsed = parse_last_json_object(&stdout_text);

    let session_id = parsed
        .as_ref()
        .and_then(|obj| obj.get("session_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let observed_provider = parsed
        .as_ref()
        .and_then(|obj| obj.get("provider"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let observed_model = parsed.as_ref().and_then(extract_claude_model);
    let token_usage = parsed.as_ref().and_then(extract_token_usage);
    let interventions = parsed.as_ref().map_or(0, extract_claude_interventions);
    let is_error = parsed
        .as_ref()
        .and_then(|obj| obj.get("is_error"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let resumed = request.resume_session_id.is_some();
    let correlated = match (&request.resume_session_id, &session_id) {
        (Some(expected), Some(actual)) => expected == actual,
        (None, Some(_)) => true,
        (Some(_) | None, None) => false,
    };

    let provider_drift = observed_provider
        .as_deref()
        .is_some_and(|actual| !actual.eq_ignore_ascii_case(&request.provider));
    let model_drift = observed_model
        .as_deref()
        .is_some_and(|actual| !actual.eq_ignore_ascii_case(&request.model));
    let provider_verified = !provider_drift && !model_drift;

    let (status, diagnostic) = if !provider_verified {
        (
            AdapterStatus::RefusedProviderDrift,
            Some(format!(
                "requested {}/{} but observed {}/{}",
                request.provider,
                request.model,
                observed_provider.as_deref().unwrap_or("unspecified"),
                observed_model.as_deref().unwrap_or("unspecified"),
            )),
        )
    } else if exit_code == Some(0) && !is_error && parsed.is_some() {
        (AdapterStatus::Completed, None)
    } else {
        let detail = if !stderr_text.trim().is_empty() {
            stderr_text.trim().chars().take(240).collect()
        } else if parsed.is_none() {
            "Claude Code did not emit a valid JSON result object".to_owned()
        } else {
            format!("Claude Code exited with code {exit_code:?} (is_error={is_error})")
        };
        (AdapterStatus::Failed, Some(detail))
    };

    AdapterRunResult {
        harness: ExperimentHarness::ClaudeCode,
        status,
        exit_code,
        session: SessionCorrelation {
            session_id,
            resumed,
            correlated,
        },
        requested_provider: request.provider.clone(),
        observed_provider,
        requested_model: request.model.clone(),
        observed_model,
        safety: AdapterSafetyChecks {
            provider_verified,
            approval_bypass_detected: false,
            telemetry_disabled: true,
        },
        interventions,
        token_usage,
        resource_usage,
        diagnostic,
    }
}

fn extract_claude_model(obj: &Map<String, Value>) -> Option<String> {
    if let Some(model) = obj.get("model").and_then(Value::as_str) {
        return Some(model.to_owned());
    }
    let model_usage = obj.get("modelUsage").and_then(Value::as_object)?;
    if model_usage.len() == 1 {
        return model_usage.keys().next().cloned();
    }
    None
}

fn extract_claude_interventions(obj: &Map<String, Value>) -> u32 {
    let denials = obj
        .get("permission_denials")
        .and_then(Value::as_array)
        .and_then(|items| u32::try_from(items.len()).ok())
        .unwrap_or(0);
    let explicit = obj
        .get("interventions")
        .and_then(Value::as_u64)
        .and_then(|count| u32::try_from(count).ok())
        .unwrap_or(0);
    denials.max(explicit)
}

pub(super) fn is_not_found(err: &ProcessError) -> bool {
    matches!(
        err,
        ProcessError::SpawnFailed(io_err) if io_err.kind() == std::io::ErrorKind::NotFound
    )
}
