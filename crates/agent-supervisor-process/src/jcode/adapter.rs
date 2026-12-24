use std::{path::Path, process::Command, time::Duration};

use serde_json::{Map, Value};

use crate::command::{CommandOptions, ProcessError, execute_command_raw};

use super::claude::is_not_found;
use super::resource::{build_isolated_command, run_measured_command};
use super::{
    AdapterRequest, AdapterRunResult, AdapterSafetyChecks, AdapterStatus, ExperimentHarness,
    ResourceUsage, SessionCorrelation, VersionVerification, extract_token_usage, map_process_error,
    parse_last_json_object, validate_request,
};

#[must_use]
pub fn verify_jcode_version(
    binary: &Path,
    pinned_version: &str,
    timeout: Duration,
) -> VersionVerification {
    let mut command = Command::new(binary);
    command
        .env_clear()
        .env("JCODE_NO_TELEMETRY", "1")
        .env("DO_NOT_TRACK", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "version",
            "--json",
            "--no-update",
            "--no-serverless",
            "--no-selfdev",
        ]);
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }

    match execute_command_raw(&mut command, None, CommandOptions::new(timeout)) {
        Ok(output) => {
            if output.exit_code != Some(0) {
                return VersionVerification {
                    pinned: pinned_version.to_owned(),
                    observed: None,
                    matched: false,
                    available: true,
                    detail: Some(format!(
                        "jcode version --json exited with code {:?}",
                        output.exit_code
                    )),
                };
            }
            let stdout = String::from_utf8_lossy(&output.stdout);
            let observed = parse_last_json_object(&stdout).and_then(|obj| {
                obj.get("semver")
                    .or_else(|| obj.get("base_semver"))
                    .or_else(|| obj.get("version"))
                    .and_then(Value::as_str)
                    .map(normalize_semver)
            });
            observed.map_or_else(
                || VersionVerification {
                    pinned: pinned_version.to_owned(),
                    observed: None,
                    matched: false,
                    available: true,
                    detail: Some("jcode version --json did not return a semver field".to_owned()),
                },
                |ver| {
                    let matched = ver == pinned_version;
                    let detail = (!matched).then(|| {
                        format!(
                            "pinned jcode version {pinned_version} does not match installed {ver}"
                        )
                    });
                    VersionVerification {
                        pinned: pinned_version.to_owned(),
                        observed: Some(ver),
                        matched,
                        available: true,
                        detail,
                    }
                },
            )
        }
        Err(ref err) if is_not_found(err) => VersionVerification {
            pinned: pinned_version.to_owned(),
            observed: None,
            matched: false,
            available: false,
            detail: Some(format!(
                "jcode executable not found at {}",
                binary.display()
            )),
        },
        Err(err) => VersionVerification {
            pinned: pinned_version.to_owned(),
            observed: None,
            matched: false,
            available: !matches!(err, ProcessError::SpawnFailed(_)),
            detail: Some(err.to_string()),
        },
    }
}

#[must_use]
pub fn run_jcode(request: &AdapterRequest) -> AdapterRunResult {
    if let Err(reason) = validate_request(request) {
        return AdapterRunResult::refused(
            ExperimentHarness::Jcode,
            request,
            AdapterStatus::RefusedUnsafePolicy,
            reason,
        );
    }

    let version = verify_jcode_version(
        &request.binary,
        &request.pinned_jcode_version,
        Duration::from_secs(5),
    );
    if !version.available {
        return AdapterRunResult::refused(
            ExperimentHarness::Jcode,
            request,
            AdapterStatus::Unavailable,
            version
                .detail
                .unwrap_or_else(|| "jcode executable unavailable".to_owned()),
        );
    }
    if !version.matched {
        return AdapterRunResult::refused(
            ExperimentHarness::Jcode,
            request,
            AdapterStatus::RefusedVersionMismatch,
            version
                .detail
                .unwrap_or_else(|| "jcode version does not match pinned version".to_owned()),
        );
    }

    let private_socket = request.isolated_home.join("jcode-experiment.sock");
    let mut args = vec![
        "run".to_owned(),
        "--json".to_owned(),
        "--quiet".to_owned(),
        "--no-update".to_owned(),
        "--no-serverless".to_owned(),
        "--no-selfdev".to_owned(),
        "--socket".to_owned(),
        private_socket.to_string_lossy().into_owned(),
        "-C".to_owned(),
        request.worktree.to_string_lossy().into_owned(),
        "-p".to_owned(),
        request.provider.clone(),
        "-m".to_owned(),
        request.model.clone(),
    ];
    if let Some(session_id) = &request.resume_session_id {
        args.extend(["--resume".to_owned(), session_id.clone()]);
    }
    args.push(request.prompt.clone());

    let mut command = build_isolated_command(
        request.binary.as_os_str(),
        &request.worktree,
        &request.isolated_home,
        &request.allowed_env_vars,
    );
    command
        .env("JCODE_NO_TELEMETRY", "1")
        .env("JCODE_RUN_AUTO_POKE", "0")
        .env("JCODE_RUNTIME_DIR", request.isolated_home.join("jcode-rt"))
        .args(&args);

    match run_measured_command(&mut command, request.timeout) {
        Ok(output) => parse_jcode_output(
            request,
            &output.stdout,
            &output.stderr,
            output.exit_code,
            output.resource_usage,
        ),
        Err(err) => map_process_error(ExperimentHarness::Jcode, request, &err, true),
    }
}

fn parse_jcode_output(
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
        .and_then(|obj| obj.get("session_id").or_else(|| obj.get("session")))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let observed_provider = parsed
        .as_ref()
        .and_then(|obj| obj.get("provider"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let observed_model = parsed
        .as_ref()
        .and_then(|obj| obj.get("model"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let token_usage = parsed.as_ref().and_then(extract_token_usage);
    let interventions = parsed.as_ref().map_or(0, extract_jcode_interventions);
    let reported_error = parsed
        .as_ref()
        .and_then(|obj| obj.get("error"))
        .filter(|value| !value.is_null())
        .map(|value| {
            value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned)
        });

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
    } else if exit_code == Some(0) && reported_error.is_none() && parsed.is_some() {
        (AdapterStatus::Completed, None)
    } else {
        let detail = reported_error.unwrap_or_else(|| {
            if !stderr_text.trim().is_empty() {
                stderr_text.trim().chars().take(240).collect()
            } else if parsed.is_none() {
                "jcode run did not emit a valid JSON result object".to_owned()
            } else {
                format!("jcode run exited with code {exit_code:?}")
            }
        });
        (AdapterStatus::Failed, Some(detail))
    };

    AdapterRunResult {
        harness: ExperimentHarness::Jcode,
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

fn extract_jcode_interventions(obj: &Map<String, Value>) -> u32 {
    let explicit = obj
        .get("interventions")
        .and_then(Value::as_u64)
        .and_then(|count| u32::try_from(count).ok())
        .unwrap_or(0);
    let permissions = obj
        .get("permission_requests")
        .and_then(Value::as_array)
        .and_then(|items| u32::try_from(items.len()).ok())
        .unwrap_or(0);
    let blocked = u32::from(obj.get("blocked").and_then(Value::as_bool).unwrap_or(false));
    explicit.max(permissions).max(blocked)
}

fn normalize_semver(raw: &str) -> String {
    let clean = raw.trim();
    let trimmed = clean.strip_prefix('v').unwrap_or(clean);
    trimmed
        .split(|ch: char| ch.is_whitespace() || ch == '-')
        .next()
        .unwrap_or(trimmed)
        .to_owned()
}
