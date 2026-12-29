#[path = "dispatch_support/mod.rs"]
pub(crate) mod dispatch_support;

use std::fs;

use agent_supervisor_process::route::{
    CodexbarRunner, CommandOutput, GuardWindow, Provider, RouteDecision, RunnerError,
};
use agent_supervisor_runtime::run::{
    DisabledWakeupDispatcher, WakeupDispatcher, WakeupOutcome,
    dispatch::{FailureClass, WorkflowDispatcher, classify_failure},
};
use agent_supervisor_store::store::DecisionStatus;
use dispatch_support::{
    Commands, Harness, REPO, TestResult, WORK, builders::configure_profile, harness::Quota, now,
};

fn quota_route() -> RouteDecision {
    dispatch_support::harness::quota_route()
}

#[path = "dispatch_support/core_tests/launch_and_quota.rs"]
mod launch_and_quota;

#[path = "dispatch_support/core_tests/recovery.rs"]
mod recovery;

#[path = "dispatch_support/core_tests/profiles.rs"]
mod profiles;

#[path = "dispatch_support/ci_tests.rs"]
mod ci_tests;

#[path = "dispatch_support/run_tests.rs"]
mod run_tests;

#[path = "dispatch_support/session_tests.rs"]
mod session_tests;

#[path = "dispatch_support/reservation_tests.rs"]
mod reservation_tests;

#[path = "dispatch_support/budget_tests.rs"]
mod budget_tests;

#[path = "dispatch_support/fallback_tests.rs"]
mod fallback_tests;

#[path = "dispatch_support/completion_tests.rs"]
mod completion_tests;

#[path = "dispatch_support/replay_tests.rs"]
mod replay_tests;
