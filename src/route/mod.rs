mod parse;
mod runner;

use std::{
    fmt,
    io::{self, Write},
    process::ExitCode,
};

use serde::{Deserialize, Serialize};

pub(crate) use runner::execute_command;

pub use runner::{CodexbarRunner, CommandOutput, RunnerError, SystemCodexbarRunner};

pub const MAX_USED_PERCENT_EXCLUSIVE: f64 = 90.0;
pub const MIN_REMAINING_PERCENT_EXCLUSIVE: f64 = 10.0;

const GUARD_EXIT_INSUFFICIENT_QUOTA: i32 = 1;
const GUARD_EXIT_UNAVAILABLE: i32 = 69;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Agent {
    Codex,
    Agy,
    Grok,
    None,
}

impl Agent {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Grok => "grok",
            Self::None => "none",
        }
    }
}

impl fmt::Display for Agent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Codex,
    Antigravity,
    Cursor,
}

impl Provider {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::Cursor => "cursor",
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardWindow {
    Session,
    Weekly,
}

impl GuardWindow {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Weekly => "weekly",
        }
    }
}

impl fmt::Display for GuardWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowUsage {
    pub name: String,
    pub used_percent: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardStatus {
    Ok,
    InsufficientQuota,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GuardCheck {
    pub window: GuardWindow,
    pub exit_code: Option<i32>,
    pub remaining_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GuardReport {
    pub status: GuardStatus,
    pub checks: Vec<GuardCheck>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateStatus {
    Eligible,
    QuotaExceeded,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateEvaluation {
    pub agent: Agent,
    pub provider: Provider,
    pub status: CandidateStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub windows: Vec<WindowUsage>,
    pub guard: Option<GuardReport>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteDecision {
    pub agent: Agent,
    pub provider: Option<Provider>,
    pub command: Option<Vec<String>>,
    pub evaluations: Vec<CandidateEvaluation>,
}

struct CandidateSpec {
    agent: Agent,
    provider: Provider,
    command: &'static [&'static str],
    guard_windows: &'static [GuardWindow],
}

const CANDIDATES: [CandidateSpec; 3] = [
    CandidateSpec {
        agent: Agent::Codex,
        provider: Provider::Codex,
        command: &["codex"],
        guard_windows: &[GuardWindow::Weekly],
    },
    CandidateSpec {
        agent: Agent::Agy,
        provider: Provider::Antigravity,
        command: &["agy", "--model", "gemini-4-neon-high"],
        guard_windows: &[GuardWindow::Session],
    },
    CandidateSpec {
        agent: Agent::Grok,
        provider: Provider::Cursor,
        command: &["cursor-agent", "--model", "grok-4.7"],
        guard_windows: &[GuardWindow::Session, GuardWindow::Weekly],
    },
];

#[must_use]
pub fn route_default() -> RouteDecision {
    let runner = SystemCodexbarRunner::new();
    route_with_runner(&runner)
}

#[must_use]
pub fn route_with_runner(runner: &dyn CodexbarRunner) -> RouteDecision {
    let mut evaluations = Vec::with_capacity(CANDIDATES.len());

    for candidate in &CANDIDATES {
        let evaluation = evaluate_candidate(runner, candidate);
        let eligible = evaluation.status == CandidateStatus::Eligible;
        evaluations.push(evaluation);
        if eligible {
            return RouteDecision {
                agent: candidate.agent,
                provider: Some(candidate.provider),
                command: Some(
                    candidate
                        .command
                        .iter()
                        .map(|arg| (*arg).to_owned())
                        .collect(),
                ),
                evaluations,
            };
        }
    }

    RouteDecision {
        agent: Agent::None,
        provider: None,
        command: None,
        evaluations,
    }
}

pub(crate) fn route_for_policy(
    runner: &dyn CodexbarRunner,
    policy: &crate::plan::PlanPolicy,
) -> RouteDecision {
    let mut route = route_with_runner(runner);
    for candidate in &CANDIDATES {
        if !route
            .evaluations
            .iter()
            .any(|evaluation| evaluation.provider == candidate.provider)
            && policy.workflow_resolutions.values().any(|resolution| {
                resolution
                    .resolved
                    .workflows
                    .values()
                    .flat_map(|workflow| workflow.steps.values())
                    .flat_map(crate::config::Step::profile_names)
                    .filter_map(|name| resolution.resolved.profiles.get(name))
                    .any(|profile| profile.provider_pool == candidate.provider.as_str())
            })
        {
            route
                .evaluations
                .push(evaluate_candidate(runner, candidate));
        }
    }
    route
}

#[must_use]
pub fn run_cli(json: bool) -> ExitCode {
    let decision = route_default();
    let mut stdout = io::stdout().lock();
    let write_result = if json {
        match serde_json::to_string(&decision) {
            Ok(serialized) => writeln!(stdout, "{serialized}"),
            Err(err) => {
                let _ = writeln!(
                    io::stderr().lock(),
                    "route: failed to serialize JSON: {err}"
                );
                return ExitCode::FAILURE;
            }
        }
    } else {
        writeln!(stdout, "{}", decision.agent)
    };

    if let Err(err) = write_result {
        let _ = writeln!(io::stderr().lock(), "route: failed to write stdout: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn evaluate_candidate(
    runner: &dyn CodexbarRunner,
    candidate: &CandidateSpec,
) -> CandidateEvaluation {
    let usage_output = match runner.run_usage(candidate.provider) {
        Ok(output) => output,
        Err(err) => {
            return unavailable_evaluation(candidate, Vec::new(), None, err.to_string());
        }
    };

    if usage_output.exit_code != Some(0) {
        let reason = usage_output.exit_code.map_or_else(
            || "codexbar usage terminated by signal".to_owned(),
            |code| format!("codexbar usage exited with code {code}"),
        );
        return unavailable_evaluation(candidate, Vec::new(), None, reason);
    }

    let windows = match parse::parse_usage(candidate.provider, &usage_output.stdout) {
        Ok(windows) => windows,
        Err(reason) => return unavailable_evaluation(candidate, Vec::new(), None, reason),
    };

    if let Some(exceeded) = windows
        .iter()
        .find(|window| window.used_percent >= MAX_USED_PERCENT_EXCLUSIVE)
    {
        return CandidateEvaluation {
            agent: candidate.agent,
            provider: candidate.provider,
            status: CandidateStatus::QuotaExceeded,
            reason: Some(format!(
                "window `{}` is at {}% (limit < {}%)",
                exceeded.name, exceeded.used_percent, MAX_USED_PERCENT_EXCLUSIVE
            )),
            windows,
            guard: None,
        };
    }

    let (guard_report, guard_failure_reason) = run_guard_checks(runner, candidate);
    match guard_report.status {
        GuardStatus::Ok => CandidateEvaluation {
            agent: candidate.agent,
            provider: candidate.provider,
            status: CandidateStatus::Eligible,
            reason: None,
            windows,
            guard: Some(guard_report),
        },
        GuardStatus::InsufficientQuota => CandidateEvaluation {
            agent: candidate.agent,
            provider: candidate.provider,
            status: CandidateStatus::QuotaExceeded,
            reason: guard_failure_reason,
            windows,
            guard: Some(guard_report),
        },
        GuardStatus::Unavailable => unavailable_evaluation(
            candidate,
            windows,
            Some(guard_report),
            guard_failure_reason
                .unwrap_or_else(|| "codexbar guard reported unavailable quota".to_owned()),
        ),
    }
}

fn run_guard_checks(
    runner: &dyn CodexbarRunner,
    candidate: &CandidateSpec,
) -> (GuardReport, Option<String>) {
    let mut checks = Vec::with_capacity(candidate.guard_windows.len());

    for &window in candidate.guard_windows {
        let (status, check) = evaluate_guard_window(runner, candidate.provider, window);
        let failure_reason = check.reason.clone();
        checks.push(check);
        if status != GuardStatus::Ok {
            return (GuardReport { status, checks }, failure_reason);
        }
    }

    (
        GuardReport {
            status: GuardStatus::Ok,
            checks,
        },
        None,
    )
}

fn evaluate_guard_window(
    runner: &dyn CodexbarRunner,
    provider: Provider,
    window: GuardWindow,
) -> (GuardStatus, GuardCheck) {
    let output = match runner.run_guard(provider, window) {
        Ok(output) => output,
        Err(err) => {
            return (
                GuardStatus::Unavailable,
                GuardCheck {
                    window,
                    exit_code: None,
                    remaining_percent: None,
                    reason: Some(err.to_string()),
                },
            );
        }
    };

    match output.exit_code {
        Some(0) => match parse::parse_guard_ok(provider, window, &output.stdout) {
            Ok(remaining) if remaining > MIN_REMAINING_PERCENT_EXCLUSIVE => (
                GuardStatus::Ok,
                GuardCheck {
                    window,
                    exit_code: Some(0),
                    remaining_percent: Some(remaining),
                    reason: None,
                },
            ),
            Ok(remaining) => (
                GuardStatus::InsufficientQuota,
                GuardCheck {
                    window,
                    exit_code: Some(0),
                    remaining_percent: Some(remaining),
                    reason: Some(format!(
                        "codexbar guard `{window}` remaining {remaining}% is not strictly above {MIN_REMAINING_PERCENT_EXCLUSIVE}%"
                    )),
                },
            ),
            Err(reason) => (
                GuardStatus::Unavailable,
                GuardCheck {
                    window,
                    exit_code: Some(0),
                    remaining_percent: None,
                    reason: Some(reason),
                },
            ),
        },
        Some(GUARD_EXIT_INSUFFICIENT_QUOTA) => (
            GuardStatus::InsufficientQuota,
            GuardCheck {
                window,
                exit_code: Some(GUARD_EXIT_INSUFFICIENT_QUOTA),
                remaining_percent: None,
                reason: Some(format!(
                    "codexbar guard `{window}` exited with code {GUARD_EXIT_INSUFFICIENT_QUOTA} (insufficient quota)"
                )),
            },
        ),
        Some(GUARD_EXIT_UNAVAILABLE) => (
            GuardStatus::Unavailable,
            GuardCheck {
                window,
                exit_code: Some(GUARD_EXIT_UNAVAILABLE),
                remaining_percent: None,
                reason: Some(format!(
                    "codexbar guard `{window}` exited with code {GUARD_EXIT_UNAVAILABLE} (quota unavailable)"
                )),
            },
        ),
        other => (
            GuardStatus::Unavailable,
            GuardCheck {
                window,
                exit_code: other,
                remaining_percent: None,
                reason: Some(other.map_or_else(
                    || format!("codexbar guard `{window}` terminated by signal"),
                    |code| format!("codexbar guard `{window}` exited with code {code}"),
                )),
            },
        ),
    }
}

const fn unavailable_evaluation(
    candidate: &CandidateSpec,
    windows: Vec<WindowUsage>,
    guard: Option<GuardReport>,
    reason: String,
) -> CandidateEvaluation {
    CandidateEvaluation {
        agent: candidate.agent,
        provider: candidate.provider,
        status: CandidateStatus::Unavailable,
        reason: Some(reason),
        windows,
        guard,
    }
}
