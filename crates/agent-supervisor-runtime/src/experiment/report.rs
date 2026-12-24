use std::fmt::Write as _;

use agent_supervisor_process::jcode::{AdapterStatus, VersionVerification};
use serde::{Deserialize, Serialize};

use super::{ArmOutcome, TaskComparison};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilitySupport {
    Supported,
    Partial,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityCheck {
    pub area: String,
    pub support: CapabilitySupport,
    pub blocks_production_adoption: bool,
    pub evidence: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerdictDecision {
    Defer,
    NoGo,
    AdoptCandidate,
}

impl VerdictDecision {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Defer => "defer",
            Self::NoGo => "no_go",
            Self::AdoptCandidate => "adopt_candidate",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HarnessAggregate {
    pub tasks_total: u32,
    pub tasks_completed: u32,
    pub tests_passed: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_pass_rate: Option<f64>,
    pub total_interventions: u32,
    pub total_elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_elapsed_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_rss_kib: Option<u64>,
    pub reported_token_tasks: u32,
    pub unknown_token_tasks: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_reported_tokens: Option<u64>,
    pub provider_drift_count: u32,
    pub approval_bypass_count: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComparisonSummary {
    pub claude_code: HarnessAggregate,
    pub jcode: HarnessAggregate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentVerdict {
    pub decision: VerdictDecision,
    pub default_harness: String,
    pub limitations: Vec<String>,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentSafetyFlags {
    pub publication_disabled: bool,
    pub production_writes_disabled: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentReport {
    pub default_harness: String,
    pub dry_run: bool,
    pub observe_only: bool,
    pub commit: String,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_budget_usd: Option<String>,
    pub safety: ExperimentSafetyFlags,
    pub jcode_version: VersionVerification,
    pub capabilities: Vec<CapabilityCheck>,
    pub tasks: Vec<TaskComparison>,
    pub summary: ComparisonSummary,
    pub verdict: ExperimentVerdict,
}

#[must_use]
pub fn pinned_jcode_capabilities(version: &VersionVerification) -> Vec<CapabilityCheck> {
    let launch_support = if version.available && version.matched {
        CapabilitySupport::Partial
    } else {
        CapabilitySupport::Unsupported
    };
    vec![
        CapabilityCheck {
            area: "launch".to_owned(),
            support: launch_support,
            blocks_production_adoption: true,
            evidence: "Headless `jcode run --json` supports explicit `-p`, `-m`, `-C`, `--no-update`, `--no-serverless`, `--no-selfdev`, and isolated `--socket`, but `herdr 0.9.5` does not support `--kind jcode` for interactive workflow dispatch.".to_owned(),
        },
        CapabilityCheck {
            area: "resume".to_owned(),
            support: CapabilitySupport::Partial,
            blocks_production_adoption: false,
            evidence: "`jcode run --resume <session-id>` resumes native sessions, but Herdr has no native `jcode` restore target and `turn_start` hooks do not distinguish `resume` from `run`.".to_owned(),
        },
        CapabilityCheck {
            area: "cancellation".to_owned(),
            support: CapabilitySupport::Partial,
            blocks_production_adoption: false,
            evidence: "No native `jcode run --timeout` or `--max-budget-usd` CLI flag; bounded cancellation relies on external process termination (`SIGTERM`/`SIGKILL`) and `JCODE_RUN_AUTO_POKE=0`.".to_owned(),
        },
        CapabilityCheck {
            area: "permissions".to_owned(),
            support: CapabilitySupport::Unsupported,
            blocks_production_adoption: true,
            evidence: "Headless `jcode run` has no interactive approval prompt; `pre_tool` hooks fail open by design on timeout or error and `permissionDecision: \"ask\"` cannot pause for human approval.".to_owned(),
        },
        CapabilityCheck {
            area: "telemetry".to_owned(),
            support: CapabilitySupport::Partial,
            blocks_production_adoption: false,
            evidence: "Anonymous usage telemetry and release auto-update are enabled by default in `jcode 1.11.7`; adapter enforces `JCODE_NO_TELEMETRY=1`, `DO_NOT_TRACK=1`, and `--no-update`.".to_owned(),
        },
        CapabilityCheck {
            area: "session_correlation".to_owned(),
            support: CapabilitySupport::Partial,
            blocks_production_adoption: true,
            evidence: "Headless JSON exposes `session_id`, but observer hooks are fire-and-forget without `PermissionRequest` events, structured `api_error` classes, or authoritative Herdr `blocked` lifecycle correlation.".to_owned(),
        },
    ]
}

#[must_use]
pub fn aggregate_harness(outcomes: &[&ArmOutcome]) -> HarnessAggregate {
    let tasks_total = u32::try_from(outcomes.len()).unwrap_or(u32::MAX);
    let mut tasks_completed = 0_u32;
    let mut tests_passed = 0_u32;
    let mut total_interventions = 0_u32;
    let mut total_elapsed_ms = 0_u64;
    let mut peak_rss_kib: Option<u64> = None;
    let mut reported_token_tasks = 0_u32;
    let mut unknown_token_tasks = 0_u32;
    let mut total_reported_tokens = 0_u64;
    let mut provider_drift_count = 0_u32;
    let mut approval_bypass_count = 0_u32;

    for outcome in outcomes {
        if outcome.status == AdapterStatus::Completed {
            tasks_completed = tasks_completed.saturating_add(1);
        }
        if outcome.tests.passed {
            tests_passed = tests_passed.saturating_add(1);
        }
        total_interventions = total_interventions.saturating_add(outcome.interventions);
        total_elapsed_ms = total_elapsed_ms.saturating_add(outcome.timing.total_elapsed_ms);
        if let Some(rss) = outcome.resource_usage.peak_rss_kib {
            peak_rss_kib = Some(peak_rss_kib.map_or(rss, |prev| prev.max(rss)));
        }
        if let Some(usage) = outcome.token_usage {
            reported_token_tasks = reported_token_tasks.saturating_add(1);
            total_reported_tokens =
                total_reported_tokens.saturating_add(usage.effective_total_tokens());
        } else {
            unknown_token_tasks = unknown_token_tasks.saturating_add(1);
        }
        if !outcome.safety.provider_verified
            && outcome.status == AdapterStatus::RefusedProviderDrift
        {
            provider_drift_count = provider_drift_count.saturating_add(1);
        }
        if outcome.safety.approval_bypass_detected {
            approval_bypass_count = approval_bypass_count.saturating_add(1);
        }
    }

    let test_pass_rate =
        (tasks_total > 0).then(|| f64::from(tests_passed) / f64::from(tasks_total));
    #[expect(
        clippy::cast_precision_loss,
        reason = "mean elapsed milliseconds is an advisory summary metric"
    )]
    let mean_elapsed_ms =
        (tasks_total > 0).then(|| (total_elapsed_ms as f64) / f64::from(tasks_total));

    HarnessAggregate {
        tasks_total,
        tasks_completed,
        tests_passed,
        test_pass_rate,
        total_interventions,
        total_elapsed_ms,
        mean_elapsed_ms,
        peak_rss_kib,
        reported_token_tasks,
        unknown_token_tasks,
        total_reported_tokens: (reported_token_tasks > 0).then_some(total_reported_tokens),
        provider_drift_count,
        approval_bypass_count,
    }
}

#[must_use]
pub fn build_verdict(
    jcode_version: &VersionVerification,
    capabilities: &[CapabilityCheck],
    summary: &ComparisonSummary,
    dry_run: bool,
    observe_only: bool,
) -> ExperimentVerdict {
    let mut limitations: Vec<String> = capabilities
        .iter()
        .filter(|check| check.support != CapabilitySupport::Supported)
        .map(|check| format!("{}: {}", check.area, check.evidence))
        .collect();
    if summary.jcode.unknown_token_tasks > 0 {
        limitations.push(format!(
            "token_usage: {} jcode task(s) did not report complete token usage (kept as unknown)",
            summary.jcode.unknown_token_tasks
        ));
    }
    if summary.claude_code.unknown_token_tasks > 0 {
        limitations.push(format!(
            "token_usage: {} claude_code task(s) did not report complete token usage (kept as unknown)",
            summary.claude_code.unknown_token_tasks
        ));
    }

    let mut reasons = Vec::new();
    let has_blocking_capability_gap = capabilities.iter().any(|check| {
        check.blocks_production_adoption && check.support != CapabilitySupport::Supported
    });
    if has_blocking_capability_gap {
        reasons.push(
            "Pinned jcode safety and Herdr lifecycle guarantees do not yet match Claude Code production requirements."
                .to_owned(),
        );
    }
    if !jcode_version.available {
        reasons.push("Jcode executable is not installed; existing Claude Code installations remain unaffected.".to_owned());
    } else if !jcode_version.matched {
        reasons.push(format!(
            "Installed jcode version ({}) does not match pinned version ({}).",
            jcode_version.observed.as_deref().unwrap_or("unknown"),
            jcode_version.pinned
        ));
    }
    if summary.jcode.provider_drift_count > 0 {
        reasons.push(format!(
            "Jcode reported provider or model drift on {} task(s).",
            summary.jcode.provider_drift_count
        ));
    }
    if dry_run || observe_only {
        reasons.push("Dry-run or observe-only mode recorded capability verification without live task replay.".to_owned());
    }

    let decision =
        if summary.jcode.provider_drift_count > 0 || summary.jcode.approval_bypass_count > 0 {
            VerdictDecision::NoGo
        } else if has_blocking_capability_gap
            || !jcode_version.available
            || !jcode_version.matched
            || dry_run
            || observe_only
            || summary.jcode.tasks_total == 0
            || summary.jcode.tests_passed < summary.claude_code.tests_passed
        {
            VerdictDecision::Defer
        } else {
            VerdictDecision::AdoptCandidate
        };

    ExperimentVerdict {
        decision,
        default_harness: "claude_code".to_owned(),
        limitations,
        reasons,
    }
}

impl ExperimentReport {
    #[must_use]
    pub fn render_human(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "Jcode opt-in experiment (default_harness={}, decision={})",
            self.default_harness,
            self.verdict.decision.as_str()
        );
        let _ = writeln!(
            out,
            "Commit: {} | Provider/Model: {}/{} | Budget: {} | Mode: {}",
            self.commit,
            self.provider,
            self.model,
            self.max_budget_usd.as_deref().unwrap_or("unspecified"),
            if self.observe_only {
                "observe-only"
            } else if self.dry_run {
                "dry-run"
            } else {
                "isolated-replay"
            }
        );
        let _ = writeln!(
            out,
            "Pinned jcode {}: available={} matched={} observed={}",
            self.jcode_version.pinned,
            self.jcode_version.available,
            self.jcode_version.matched,
            self.jcode_version.observed.as_deref().unwrap_or("none")
        );
        let _ = writeln!(
            out,
            "Summary claude_code: passed={}/{} interventions={} elapsed_ms={} tokens={}",
            self.summary.claude_code.tests_passed,
            self.summary.claude_code.tasks_total,
            self.summary.claude_code.total_interventions,
            self.summary.claude_code.total_elapsed_ms,
            self.summary
                .claude_code
                .total_reported_tokens
                .map_or_else(|| "unknown".to_owned(), |v| v.to_string())
        );
        let _ = writeln!(
            out,
            "Summary jcode:       passed={}/{} interventions={} elapsed_ms={} tokens={}",
            self.summary.jcode.tests_passed,
            self.summary.jcode.tasks_total,
            self.summary.jcode.total_interventions,
            self.summary.jcode.total_elapsed_ms,
            self.summary
                .jcode
                .total_reported_tokens
                .map_or_else(|| "unknown".to_owned(), |v| v.to_string())
        );
        for reason in &self.verdict.reasons {
            let _ = writeln!(out, "Verdict reason: {reason}");
        }
        out
    }
}
