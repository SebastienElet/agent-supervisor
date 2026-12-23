mod action_context;
mod actions;
mod explain;
mod header;
mod incidents;
mod interaction;
mod native_priority;
mod overlaps;
mod pipeline;
mod pipeline_webhooks;
mod planning;
mod priority;
mod self_update;
pub use explain::{ExplainArgs, run_explain};
mod tui;

use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

use agent_supervisor_collect::github::{DigestError, now_utc_timestamp};
use agent_supervisor_domain::Timestamp;
use agent_supervisor_process::herdr::AgentSnapshot;
use agent_supervisor_runtime::{
    control,
    observations::{Observations, SelfUpdateObservation},
    plan::{Plan, PlanPolicy},
    projection::{DecisionRow, decision_rows, history_rows},
};
use agent_supervisor_store::store::{MachineState, RunMode, StateStore};
use clap::Args;
use serde_json::{Value, json};

pub use tui::{TopArgs, run_top};

#[derive(Debug, Clone, Args)]
pub struct StateArgs {
    #[arg(long, value_name = "PATH", help = "Override the state root directory")]
    pub state_dir: Option<PathBuf>,
    #[arg(long, help = "Use the isolated dry-run state")]
    pub dry_run: bool,
    #[arg(long, help = "Evaluate inspection at an explicit UTC timestamp")]
    pub at: Option<String>,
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
        .and_then(|store| Snapshot::read_at(&store, args.state.at.as_deref()))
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

#[derive(Debug, Clone, serde::Serialize)]
pub(super) struct RecordedDelivery {
    pub at: Timestamp,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    pub status_code: u16,
    pub delivery_id: String,
    pub decisions: Vec<String>,
}

struct Snapshot {
    status: Value,
    decisions: Vec<DecisionRow>,
    deliveries: Vec<RecordedDelivery>,
    events: Vec<String>,
    pipeline: Vec<pipeline::PipelineRow>,
    planned: Plan,
    agents: Vec<AgentSnapshot>,
    operator_policy: PlanPolicy,
    self_update: Option<SelfUpdateObservation>,
}

impl Snapshot {
    fn read_at(store: &StateStore, at: Option<&str>) -> Result<Self, String> {
        let mut state = store
            .load_state()
            .map_err(|_| "cannot read state.json (I/O, schema or mode mismatch)")?;
        let observations =
            Observations::load(store.paths()).map_err(|_| "cannot read observations.json")?;
        if let Some(state) = &mut state
            && !observations.adapters.is_empty()
        {
            state.set_live_adapters(&observations.adapters);
        }
        let now = at
            .map_or_else(now_utc_timestamp, |at| {
                Timestamp::parse(at).map_err(DigestError::Validation)
            })
            .map_err(|_| "invalid inspection timestamp")?;
        let decisions = state
            .as_ref()
            .map(|state| decision_rows(state, store, &now, &observations))
            .transpose()?
            .unwrap_or_default();
        let planned = planning::evaluate(state.as_ref(), &observations, store, &now)?;
        let counts = decision_counts(&decisions);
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
        let (events, cleanup_events) = collect_events(state.as_ref(), store, &observations)?;

        let status = json!({
            "decisions": decisions,
            "incidents": state.as_ref().map(|state| &state.planning().incidents),
            "session_events": state.as_ref().map(|state| &state.planning().session_events),
            "plan": planned,
            "planned_queue": planned.items,
            "capacity": planned.capacity,
            "source_observed_at": observations.plan.as_ref().and_then(|plan| plan.input.as_ref()).map(|input| &input.evaluated_at),
            "planning_inputs_available": observations.plan.as_ref().is_some_and(|plan| plan.input.is_some()),
            "next_pass_in": planning::countdown(observations.passes.last().map(|pass| &pass.at), &now),
            "metrics": planning::metrics(&planned, &observations, &now, state.as_ref()),
            "cleanup_events": cleanup_events,
            "self_update": observations.last_self_update,
            "mode": store.mode(), "paused": control::is_paused(store.paths()).map_err(|_| "cannot read pause marker")?, "initialized": state.is_some(),
            "last_pass": state.as_ref().map(MachineState::updated_at), "last_attempt": observations.passes.last(),
            "observations_available": !observations.passes.is_empty(),
            "active_issue_sessions": observations.active_issue_sessions,
            "worktree_overlaps": observations.worktree_overlaps,
            "failed_wakeups": (!observations.passes.is_empty()).then(|| observations.passes.iter().filter(|pass| pass.failed_wakeup).count()),
            "recent_errors": errors, "counters": {"decisions": counts,
                "pull_requests": state.iter().flat_map(|state| state.adapters().values()).map(|adapter| adapter.pull_requests().len()).sum::<usize>(),
                "tickets": state.iter().flat_map(|state| state.adapters().values()).map(|adapter| adapter.tickets().len()).sum::<usize>()},
            "coverage": "Recent attempts are bounded to 20; older installations have no pass-failure telemetry."
        });
        let mut pipeline = pipeline::rows(state.as_ref(), store, &observations, &decisions);
        planning::apply_to_pipeline(&mut pipeline, &planned);
        let deliveries = recorded_deliveries(&observations);
        Ok(Self {
            status,
            decisions,
            deliveries,
            events,
            pipeline,
            operator_policy: planned
                .input
                .as_ref()
                .map_or_else(PlanPolicy::default, |input| input.policy.clone()),
            planned,
            agents: observations.agents.clone(),
            self_update: observations.last_self_update,
        })
    }
}

fn collect_events(
    state: Option<&MachineState>,
    store: &StateStore,
    observations: &Observations,
) -> Result<(Vec<String>, Vec<Value>), String> {
    let mut events: Vec<String> = observations
        .passes
        .iter()
        .rev()
        .map(|pass| format!("{} {} {}", pass.at, pass.outcome, pass.errors.join(", ")))
        .collect();
    if let Some(state) = state {
        events.extend(
            history_rows(state, store)?
                .into_iter()
                .map(|row| format!("{} {} {}", row.at, row.event, row.decision_id)),
        );
        append_session_events(state, &mut events);
    }
    events.extend(observations.passes.iter().flat_map(|pass| {
        pass.events
            .iter()
            .map(move |event| format!("{} detected {event}", pass.at))
    }));
    let cleanup = cleanup_events(state, &mut events);
    events.extend(
        observations
            .last_self_update
            .as_ref()
            .map(self_update::event_line),
    );
    events.sort_by(|a, b| b.cmp(a));
    events.truncate(100);
    Ok((events, cleanup))
}

fn recorded_deliveries(observations: &Observations) -> Vec<RecordedDelivery> {
    observations
        .passes
        .iter()
        .flat_map(|pass| {
            pass.deliveries().into_iter().map(|delivery| {
                let decisions = if delivery.decisions.is_empty() {
                    pass.sent_decisions
                        .iter()
                        .map(ToString::to_string)
                        .collect()
                } else {
                    delivery.decisions.iter().map(ToString::to_string).collect()
                };
                RecordedDelivery {
                    at: pass.at.clone(),
                    destination: delivery.destination.clone(),
                    context: delivery.context.clone(),
                    status_code: delivery.status_code,
                    delivery_id: delivery.delivery_id.clone(),
                    decisions,
                }
            })
        })
        .collect()
}

fn append_session_events(state: &MachineState, events: &mut Vec<String>) {
    events.extend(
        state
            .planning()
            .session_events
            .recent_events
            .iter()
            .map(|event| {
                format!(
                    "{} session {} {} attempt={} {} error={} [{}]",
                    event.timestamp,
                    event.source,
                    event.session,
                    event.attempt,
                    event.kind,
                    event.error_class,
                    event.reconciliation.as_str()
                )
            }),
    );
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

fn decision_counts(decisions: &[DecisionRow]) -> serde_json::Map<String, Value> {
    [
        "pending",
        "sent",
        "claimed",
        "awaiting_human",
        "handled",
        "expired",
        "obsolete",
    ]
    .into_iter()
    .map(|status| {
        (
            status.to_owned(),
            json!(decisions.iter().filter(|row| row.status == status).count()),
        )
    })
    .collect::<serde_json::Map<_, _>>()
}
