mod observations;
mod pipeline;
mod projection;
mod tui;

use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

use clap::Args;
use serde_json::{Value, json};

use crate::{
    digest::now_utc_timestamp,
    store::{MachineState, RunMode, StateStore},
};

use observations::Observations;
pub(crate) use observations::record_pass;
use projection::{DecisionRow, QueueRow, decision_rows, history_rows, queue_rows};
pub use tui::{TopArgs, run_top};

#[derive(Debug, Clone, Args)]
pub struct StateArgs {
    #[arg(long, value_name = "PATH", help = "Override the state root directory")]
    pub state_dir: Option<PathBuf>,
    #[arg(long, help = "Use the isolated dry-run state")]
    pub dry_run: bool,
}

impl StateArgs {
    fn store(&self) -> Result<StateStore, String> {
        let mode = if self.dry_run {
            RunMode::DryRun
        } else {
            RunMode::Live
        };
        self.state_dir
            .as_ref()
            .map_or_else(
                || StateStore::default_for_mode(mode),
                |path| Ok(StateStore::new(path, mode)),
            )
            .map_err(|_| "cannot resolve state directory".to_owned())
    }
}

#[derive(Debug, Clone, Args)]
pub struct StatusArgs {
    #[command(flatten)]
    pub state: StateArgs,
    #[arg(long, required = true, help = "Emit scriptable status as JSON")]
    pub json: bool,
}

#[must_use]
pub fn run_status(args: &StatusArgs) -> ExitCode {
    let result = args
        .state
        .store()
        .and_then(|store| Snapshot::read(&store))
        .and_then(|snapshot| {
            serde_json::to_string_pretty(&snapshot.status)
                .map_err(|_| "cannot serialize status".to_owned())
        });
    match result {
        Ok(output) => {
            if writeln!(io::stdout().lock(), "{output}").is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "status: {error}");
            ExitCode::FAILURE
        }
    }
}

struct Snapshot {
    status: Value,
    decisions: Vec<DecisionRow>,
    queue: Vec<QueueRow>,
    events: Vec<String>,
    pipeline: Vec<pipeline::PipelineRow>,
}

impl Snapshot {
    fn read(store: &StateStore) -> Result<Self, String> {
        let state = store
            .load_state()
            .map_err(|_| "cannot read state.json (I/O, schema or mode mismatch)")?;
        let observations =
            Observations::load(store.paths()).map_err(|_| "cannot read observations.json")?;
        let now = now_utc_timestamp().map_err(|_| "cannot read current time")?;
        let decisions = state
            .as_ref()
            .map(|state| decision_rows(state, store, &now, &observations))
            .transpose()?
            .unwrap_or_default();
        let mut queue = state
            .as_ref()
            .map_or_else(Vec::new, |state| queue_rows(state, &decisions));
        for row in &mut queue {
            if observations
                .active_issue_sessions
                .iter()
                .any(|key| row.source.reference == format!("github_issues:{key}"))
            {
                "session already launched".clone_into(&mut row.waiting_for);
            }
        }
        if state.as_ref().map(MachineState::updated_at) == observations.state_updated_at.as_ref() {
            for row in &mut queue {
                if let Some(saved) = observations
                    .queue
                    .iter()
                    .find(|saved| saved.source == row.source)
                {
                    row.priority = saved.priority;
                    row.priority_reason.clone_from(&saved.priority_reason);
                }
            }
        }
        apply_plan(&mut queue, observations.plan.as_ref());
        let counts = [
            "pending", "sent", "claimed", "handled", "expired", "obsolete",
        ]
        .into_iter()
        .map(|status| {
            (
                status.to_owned(),
                json!(decisions.iter().filter(|row| row.status == status).count()),
            )
        })
        .collect::<serde_json::Map<_, _>>();
        let errors: Vec<_> = observations
            .passes
            .iter()
            .rev()
            .flat_map(|pass| {
                pass.errors
                    .iter()
                    .map(move |code| json!({"at": pass.at, "code": code}))
            })
            .collect();
        let mut events: Vec<String> = observations
            .passes
            .iter()
            .rev()
            .map(|pass| format!("{} {} {}", pass.at, pass.outcome, pass.errors.join(", ")))
            .collect();
        if let Some(state) = &state {
            events.extend(
                history_rows(state, store)?
                    .into_iter()
                    .map(|row| format!("{} {} {}", row.at, row.event, row.decision_id)),
            );
        }
        events.extend(observations.passes.iter().flat_map(|pass| {
            pass.events
                .iter()
                .map(move |event| format!("{} detected {event}", pass.at))
        }));
        let cleanup_events = cleanup_events(state.as_ref(), &mut events);
        events.sort_by(|a, b| b.cmp(a));
        events.truncate(100);

        let status = json!({
            "plan": observations.plan,
            "cleanup_events": cleanup_events,
            "mode": store.mode(), "paused": crate::control::is_paused(store.paths()).map_err(|_| "cannot read pause marker")?, "initialized": state.is_some(),
            "last_pass": state.as_ref().map(MachineState::updated_at), "last_attempt": observations.passes.last(),
            "observations_available": !observations.passes.is_empty(),
            "active_issue_sessions": observations.active_issue_sessions,
            "failed_wakeups": (!observations.passes.is_empty()).then(|| observations.passes.iter().filter(|pass| pass.failed_wakeup).count()),
            "recent_errors": errors, "counters": {"decisions": counts,
                "pull_requests": state.iter().flat_map(|state| state.adapters().values()).map(|adapter| adapter.pull_requests().len()).sum::<usize>(),
                "tickets": state.iter().flat_map(|state| state.adapters().values()).map(|adapter| adapter.tickets().len()).sum::<usize>()},
            "coverage": "Recent attempts are bounded to 20; older installations have no pass-failure telemetry."
        });
        let pipeline = pipeline::rows(state.as_ref(), store, &observations, &decisions);
        Ok(Self {
            status,
            decisions,
            queue,
            events,
            pipeline,
        })
    }
}

fn terminal_text(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

fn cleanup_events(state: Option<&MachineState>, events: &mut Vec<String>) -> Vec<Value> {
    let mut rows = Vec::new();
    for record in state.into_iter().flat_map(MachineState::cleanups) {
        for event in &record.events {
            events.push(format!(
                "{} cleanup {}#{} {}",
                event.at, record.repository, record.number, event.outcome
            ));
            rows.push(json!({"at": event.at, "repository": record.repository, "number": record.number, "outcome": event.outcome}));
        }
    }
    rows
}

fn apply_plan(queue: &mut [QueueRow], plan: Option<&crate::plan::Plan>) {
    for row in queue {
        if let Some(item) = plan.into_iter().flat_map(|plan| &plan.items).find(|item| {
            row.source.reference == format!("github_issues:{}", item.candidate.work_id)
                || row.source.reference == item.candidate.work_id.trim_start_matches("pr:")
        }) {
            row.priority = match item.candidate.priority {
                crate::plan::Priority::P0 => 0,
                crate::plan::Priority::P1 => 1,
                crate::plan::Priority::P2 => 2,
                crate::plan::Priority::P3 => 3,
            };
            row.priority_reason = format!("{:?}", item.candidate.priority);
            item.reason.as_str().clone_into(&mut row.waiting_for);
        }
    }
}
