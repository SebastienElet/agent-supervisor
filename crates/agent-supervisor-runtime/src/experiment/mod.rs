mod report;
mod worktree;

use std::{collections::BTreeSet, path::PathBuf, time::Duration};

use agent_supervisor_domain::ReportedTokenUsage;
use agent_supervisor_process::jcode::{
    AdapterRequest, AdapterRunResult, AdapterSafetyChecks, AdapterStatus, ExperimentHarness,
    PINNED_JCODE_VERSION, ResourceUsage, SessionCorrelation, run_claude_code, run_jcode,
    verify_jcode_version,
};
use serde::{Deserialize, Serialize};

pub use report::{
    CapabilityCheck, CapabilitySupport, ComparisonSummary, ExperimentReport, ExperimentSafetyFlags,
    ExperimentVerdict, HarnessAggregate, VerdictDecision, aggregate_harness, build_verdict,
    pinned_jcode_capabilities,
};
use worktree::{IsolatedWorktree, resolve_commit};

const DEFAULT_TIMEOUT_SECS: u64 = 120;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MatchedTaskSpec {
    pub id: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_prompt: Option<String>,
    pub test_command: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExperimentSpec {
    pub repository: PathBuf,
    pub commit: String,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_budget_usd: Option<String>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_settings: Option<PathBuf>,
    #[serde(default)]
    pub allowed_env_vars: Vec<String>,
    pub tasks: Vec<MatchedTaskSpec>,
}

const fn default_timeout_secs() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

#[derive(Debug, Clone)]
pub struct ExperimentOptions {
    pub claude_bin: PathBuf,
    pub jcode_bin: PathBuf,
    pub pinned_jcode_version: String,
    pub dry_run: bool,
    pub observe_only: bool,
}

impl Default for ExperimentOptions {
    fn default() -> Self {
        Self {
            claude_bin: PathBuf::from("claude"),
            jcode_bin: PathBuf::from("jcode"),
            pinned_jcode_version: PINNED_JCODE_VERSION.to_owned(),
            dry_run: false,
            observe_only: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmTestOutcome {
    pub executed: bool,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmTiming {
    pub agent_elapsed_ms: u64,
    pub test_elapsed_ms: u64,
    pub total_elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmOutcome {
    pub harness: ExperimentHarness,
    pub status: AdapterStatus,
    pub tests: ArmTestOutcome,
    pub interventions: u32,
    pub timing: ArmTiming,
    pub resource_usage: ResourceUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<ReportedTokenUsage>,
    pub session: SessionCorrelation,
    pub safety: AdapterSafetyChecks,
    pub worktree_cleaned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskComparison {
    pub task_id: String,
    pub commit: String,
    pub claude_code: ArmOutcome,
    pub jcode: ArmOutcome,
}

/// Runs the opt-in matched-task comparison between Claude Code (default baseline) and a pinned
/// Jcode binary in fresh isolated worktrees with publication and production writes disabled.
///
/// # Errors
/// Returns a diagnostic if the experiment specification is invalid or the source commit cannot
/// be verified.
pub fn run_jcode_experiment(
    spec: &ExperimentSpec,
    options: &ExperimentOptions,
) -> Result<ExperimentReport, String> {
    validate_spec(spec)?;
    let timeout = Duration::from_secs(spec.timeout_secs);
    let resolved_commit = resolve_commit(
        &spec.repository,
        &spec.commit,
        timeout.min(Duration::from_secs(30)),
    )?;
    let jcode_version = verify_jcode_version(
        &options.jcode_bin,
        &options.pinned_jcode_version,
        Duration::from_secs(5),
    );
    let capabilities = pinned_jcode_capabilities(&jcode_version);

    let mut comparisons = Vec::new();
    if !options.dry_run && !options.observe_only {
        for task in &spec.tasks {
            let claude_outcome = run_task_arm(
                spec,
                options,
                task,
                &resolved_commit,
                ExperimentHarness::ClaudeCode,
            );
            let jcode_outcome = run_task_arm(
                spec,
                options,
                task,
                &resolved_commit,
                ExperimentHarness::Jcode,
            );
            comparisons.push(TaskComparison {
                task_id: task.id.clone(),
                commit: resolved_commit.clone(),
                claude_code: claude_outcome,
                jcode: jcode_outcome,
            });
        }
    }

    let claude_refs: Vec<&ArmOutcome> = comparisons.iter().map(|t| &t.claude_code).collect();
    let jcode_refs: Vec<&ArmOutcome> = comparisons.iter().map(|t| &t.jcode).collect();
    let summary = ComparisonSummary {
        claude_code: aggregate_harness(&claude_refs),
        jcode: aggregate_harness(&jcode_refs),
    };
    let verdict = build_verdict(
        &jcode_version,
        &capabilities,
        &summary,
        options.dry_run,
        options.observe_only,
    );

    Ok(ExperimentReport {
        default_harness: "claude_code".to_owned(),
        dry_run: options.dry_run,
        observe_only: options.observe_only,
        commit: resolved_commit,
        provider: spec.provider.clone(),
        model: spec.model.clone(),
        max_budget_usd: spec.max_budget_usd.clone(),
        safety: ExperimentSafetyFlags {
            publication_disabled: true,
            production_writes_disabled: true,
        },
        jcode_version,
        capabilities,
        tasks: comparisons,
        summary,
        verdict,
    })
}

fn validate_spec(spec: &ExperimentSpec) -> Result<(), String> {
    if spec.provider.trim().is_empty() || spec.provider.eq_ignore_ascii_case("auto") {
        return Err(
            "experiment provider must be an explicit non-auto identifier to prevent silent switching"
                .to_owned(),
        );
    }
    if spec.model.trim().is_empty() || spec.model.starts_with('-') {
        return Err("experiment model must be an explicit non-empty identifier".to_owned());
    }
    if spec.timeout_secs == 0 {
        return Err("experiment timeout_secs must be positive".to_owned());
    }
    if let Some(budget) = &spec.max_budget_usd {
        let parsed = budget
            .parse::<f64>()
            .map_err(|_| "experiment max_budget_usd must be a positive decimal".to_owned())?;
        if !parsed.is_finite() || parsed <= 0.0 || budget.starts_with('-') {
            return Err("experiment max_budget_usd must be a positive decimal".to_owned());
        }
    }
    if spec.tasks.is_empty() {
        return Err("experiment spec must declare at least one matched task".to_owned());
    }
    let mut seen_ids = BTreeSet::new();
    for task in &spec.tasks {
        if task.id.trim().is_empty() || !seen_ids.insert(task.id.clone()) {
            return Err(format!("invalid or duplicate task id {:?}", task.id));
        }
        if task.prompt.trim().is_empty() {
            return Err(format!("task {:?} prompt must not be empty", task.id));
        }
        if task.test_command.is_empty()
            || task
                .test_command
                .first()
                .is_none_or(|program| program.trim().is_empty())
        {
            return Err(format!(
                "task {:?} must declare a non-empty test_command",
                task.id
            ));
        }
    }
    Ok(())
}

fn run_task_arm(
    spec: &ExperimentSpec,
    options: &ExperimentOptions,
    task: &MatchedTaskSpec,
    commit: &str,
    harness: ExperimentHarness,
) -> ArmOutcome {
    let timeout = Duration::from_secs(spec.timeout_secs);
    let label = format!("{}-{}", task.id, harness.as_str());
    let worktree = match IsolatedWorktree::create(&spec.repository, commit, &label, timeout) {
        Ok(wt) => wt,
        Err(err) => return failed_arm(harness, err),
    };

    let binary = match harness {
        ExperimentHarness::ClaudeCode => options.claude_bin.clone(),
        ExperimentHarness::Jcode => options.jcode_bin.clone(),
    };
    let first_request = AdapterRequest {
        binary,
        worktree: worktree.checkout().to_path_buf(),
        isolated_home: worktree.isolated_home().to_path_buf(),
        provider: spec.provider.clone(),
        model: spec.model.clone(),
        prompt: task.prompt.clone(),
        max_budget_usd: spec.max_budget_usd.clone(),
        resume_session_id: None,
        settings_path: spec.claude_settings.clone(),
        allowed_env_vars: spec.allowed_env_vars.clone(),
        timeout,
        pinned_jcode_version: options.pinned_jcode_version.clone(),
    };
    let first = invoke_harness(harness, &first_request);

    let combined = if let Some(resume_prompt) = &task.resume_prompt
        && first.status == AdapterStatus::Completed
        && let Some(session_id) = first.session.session_id.clone()
    {
        let second_request = AdapterRequest {
            prompt: resume_prompt.clone(),
            resume_session_id: Some(session_id),
            ..first_request
        };
        let second = invoke_harness(harness, &second_request);
        merge_turn_results(first, second)
    } else {
        first
    };

    let tests = if combined.status == AdapterStatus::Completed {
        worktree.run_test(&task.test_command, timeout)
    } else {
        skipped_test()
    };

    let cleanup_result = worktree.cleanup();
    let worktree_cleaned = cleanup_result.is_ok();
    let (status, diagnostic) = match cleanup_result {
        Ok(()) => (combined.status, combined.diagnostic),
        Err(cleanup_err) => {
            let merged_diag = combined.diagnostic.map_or_else(
                || cleanup_err.clone(),
                |existing| format!("{existing}; {cleanup_err}"),
            );
            let final_status = if combined.status == AdapterStatus::Completed {
                AdapterStatus::Failed
            } else {
                combined.status
            };
            (final_status, Some(merged_diag))
        }
    };

    let agent_elapsed_ms = combined.resource_usage.elapsed_ms;
    let test_elapsed_ms = tests.elapsed_ms;

    ArmOutcome {
        harness,
        status,
        tests,
        interventions: combined.interventions,
        timing: ArmTiming {
            agent_elapsed_ms,
            test_elapsed_ms,
            total_elapsed_ms: agent_elapsed_ms.saturating_add(test_elapsed_ms),
        },
        resource_usage: combined.resource_usage,
        token_usage: combined.token_usage,
        session: combined.session,
        safety: combined.safety,
        worktree_cleaned,
        diagnostic,
    }
}

fn failed_arm(harness: ExperimentHarness, diagnostic: String) -> ArmOutcome {
    ArmOutcome {
        harness,
        status: AdapterStatus::Failed,
        tests: skipped_test(),
        interventions: 0,
        timing: ArmTiming {
            agent_elapsed_ms: 0,
            test_elapsed_ms: 0,
            total_elapsed_ms: 0,
        },
        resource_usage: ResourceUsage::default(),
        token_usage: None,
        session: SessionCorrelation {
            session_id: None,
            resumed: false,
            correlated: false,
        },
        safety: AdapterSafetyChecks {
            provider_verified: false,
            approval_bypass_detected: false,
            telemetry_disabled: true,
        },
        worktree_cleaned: true,
        diagnostic: Some(diagnostic),
    }
}

fn invoke_harness(harness: ExperimentHarness, request: &AdapterRequest) -> AdapterRunResult {
    match harness {
        ExperimentHarness::ClaudeCode => run_claude_code(request),
        ExperimentHarness::Jcode => run_jcode(request),
    }
}

fn merge_turn_results(first: AdapterRunResult, second: AdapterRunResult) -> AdapterRunResult {
    let token_usage = match (first.token_usage, second.token_usage) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (Some(_), None) | (None, Some(_) | None) => None,
    };
    let peak_rss_kib = match (
        first.resource_usage.peak_rss_kib,
        second.resource_usage.peak_rss_kib,
    ) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(v), None) | (None, Some(v)) => Some(v),
        (None, None) => None,
    };
    let resource_usage = ResourceUsage {
        elapsed_ms: first
            .resource_usage
            .elapsed_ms
            .saturating_add(second.resource_usage.elapsed_ms),
        stdout_bytes: first
            .resource_usage
            .stdout_bytes
            .saturating_add(second.resource_usage.stdout_bytes),
        stderr_bytes: first
            .resource_usage
            .stderr_bytes
            .saturating_add(second.resource_usage.stderr_bytes),
        peak_rss_kib,
    };
    let safety = AdapterSafetyChecks {
        provider_verified: first.safety.provider_verified && second.safety.provider_verified,
        approval_bypass_detected: first.safety.approval_bypass_detected
            || second.safety.approval_bypass_detected,
        telemetry_disabled: first.safety.telemetry_disabled && second.safety.telemetry_disabled,
    };
    AdapterRunResult {
        harness: second.harness,
        status: second.status,
        exit_code: second.exit_code,
        session: second.session,
        requested_provider: second.requested_provider,
        observed_provider: second.observed_provider.or(first.observed_provider),
        requested_model: second.requested_model,
        observed_model: second.observed_model.or(first.observed_model),
        safety,
        interventions: first.interventions.saturating_add(second.interventions),
        token_usage,
        resource_usage,
        diagnostic: second.diagnostic.or(first.diagnostic),
    }
}

const fn skipped_test() -> ArmTestOutcome {
    ArmTestOutcome {
        executed: false,
        passed: false,
        exit_code: None,
        elapsed_ms: 0,
        diagnostic: None,
    }
}
