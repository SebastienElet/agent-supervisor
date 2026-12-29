use std::{error::Error, fs, time::Duration};

use agent_supervisor_domain::{AdapterResult, Comment, Timestamp};
use agent_supervisor_planning::budget::{
    BudgetBlockReason, BudgetGate, BudgetPolicy, GrokBotUsageProbe, GrokBotUsageReading,
    evaluate_budget_gate,
};
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_process::route::{
    CodexbarRunner, CommandOutput, RunnerError, SystemCodexbarRunner,
};
use agent_supervisor_process::usage::{
    GROK_BOT_WINDOW_ID, parse_grok_bot_usage, read_grok_bot_usage,
};
use agent_supervisor_runtime::budget::evaluate_state_budget_gate;
use agent_supervisor_runtime::run::{
    KIND_DECLARED_BLOCKED, KIND_PR_COMMENT, RunError, RunPolicies, RunReport, WakeupDispatcher,
    extract_wakeup_timestamps,
};
use agent_supervisor_store::clock::{Clock, ManualClock};
use agent_supervisor_store::store::{DecisionId, RunMode, StateStore};
use serde_json::{Value, json};

use crate::runtime_support::adapter::{
    RecordingDispatcher, StaticAdapter, github_adapter, record_handled_decisions,
};
use crate::runtime_support::codexbar::{CURSOR_USAGE_OK, StubCodexbar, ok_output};
use crate::runtime_support::fixtures::{PrBuilder, comment};
use crate::runtime_support::herdr::StaticHerdr;
use crate::runtime_support::temp_root::TempRoot;
use crate::runtime_support::ts;
use crate::scheduling::run_pass_with_budget;
use crate::support::write_executable;

fn assert_approx(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "expected {expected}, got {actual}"
    );
}

fn cursor_fixture_with_grok_bot(used_percent: &Value) -> Result<String, Box<dyn Error>> {
    let mut parsed: Value = serde_json::from_str(CURSOR_USAGE_OK)?;
    let extras = parsed
        .as_array_mut()
        .and_then(|arr| arr.first_mut())
        .and_then(|entry| entry.get_mut("usage"))
        .and_then(|usage| usage.get_mut("extraRateWindows"))
        .and_then(Value::as_array_mut)
        .ok_or("cursor fixture missing extraRateWindows")?;
    for item in extras {
        if item.get("id").and_then(Value::as_str) == Some(GROK_BOT_WINDOW_ID) {
            let window = item
                .get_mut("window")
                .and_then(Value::as_object_mut)
                .ok_or("cursor-grok-bot missing window object")?;
            window.insert("usedPercent".to_owned(), used_percent.clone());
        }
    }
    Ok(serde_json::to_string(&parsed)?)
}

fn available_probe(used_percent: f64) -> GrokBotUsageProbe {
    GrokBotUsageProbe::Available(GrokBotUsageReading {
        used_percent,
        window_minutes: Some(10_080),
        resets_at: Some("2026-12-21T07:07:03Z".to_owned()),
    })
}

fn pr_snapshot(at: &Timestamp, comments: Vec<Comment>) -> Result<AdapterResult, Box<dyn Error>> {
    let builder = PrBuilder::open(42, 'a', at.clone())
        .repository("acme-corp/service")
        .author("alice");
    let pr = comments
        .into_iter()
        .fold(builder, PrBuilder::comment)
        .build()?;
    github_adapter(at, vec![pr], Vec::new(), Vec::new())
}

struct BudgetRunHarness {
    _tmp: TempRoot,
    store: StateStore,
    herdr: StaticHerdr,
    clock: ManualClock,
    policies: RunPolicies,
    low_usage_codexbar: StubCodexbar,
    dispatcher: RecordingDispatcher,
    comments: Vec<Comment>,
}

impl BudgetRunHarness {
    fn new(label: &str, start_at: &str, mode: RunMode) -> Result<Self, Box<dyn Error>> {
        let tmp = TempRoot::new("budget", label)?;
        let store = tmp.store(mode);
        let policies = RunPolicies {
            wakeup: WakeupPolicy::default(),
            budget: BudgetPolicy::default()
                .with_weekly_morning_reports_cost_percent(1.86)?
                .with_average_wakeup_cost_percent(0.06)?
                .with_max_grok_bot_usage_percent(85.0)?,
            ..RunPolicies::default()
        };
        let low_usage_codexbar = StubCodexbar::codex_eligible_with_cursor_usage(Ok(ok_output(
            cursor_fixture_with_grok_bot(&json!(42.0))?,
        )));
        Ok(Self {
            _tmp: tmp,
            store,
            herdr: StaticHerdr::ok()?,
            clock: ManualClock::new(ts(start_at)?),
            policies,
            low_usage_codexbar,
            dispatcher: RecordingDispatcher::accepting(),
            comments: Vec::new(),
        })
    }

    fn poll_with(
        &self,
        codexbar: &dyn CodexbarRunner,
        dispatcher: &dyn WakeupDispatcher,
    ) -> Result<RunReport, RunError> {
        let Ok(now) = self.clock.now() else {
            return Err(RunError::InvalidConfig {
                reason: "manual clock failed",
            });
        };
        let Ok(snap) = pr_snapshot(&now, self.comments.clone()) else {
            return Err(RunError::InvalidConfig {
                reason: "snapshot construction failed",
            });
        };
        run_pass_with_budget(
            &self.store,
            now,
            &self.herdr,
            &StaticAdapter::ok(snap),
            codexbar,
            dispatcher,
            &self.policies,
        )
    }

    fn poll_low(&self) -> Result<RunReport, RunError> {
        self.poll_with(&self.low_usage_codexbar, &self.dispatcher)
    }

    fn record_handled(&self, ids: &[DecisionId], at: &Timestamp) -> Result<(), Box<dyn Error>> {
        record_handled_decisions(&self.store, ids, at)
    }
}

mod count_caps;
mod dispatch;
mod limits;
mod payload_errors;
mod runner_errors;
mod weekly_caps;
