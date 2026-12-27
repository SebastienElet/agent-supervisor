mod action_context;
mod actions;
mod activity;
mod explain;
mod footer;
mod format;
mod header;
mod incidents;
mod inspector;
mod inspector_format;
mod interaction;
mod loops;
mod metrics;
mod overlaps;
mod pipeline;
mod pipeline_local;
mod pipeline_plan;
mod pipeline_webhooks;
mod rail;
mod rail_format;
mod self_update;
mod status_digest;
mod timeline;
mod timeline_advisories;
mod timeline_collect;
mod tui;
#[cfg(test)]
mod tui_loaded_tests;
#[cfg(test)]
mod tui_tests;

pub use explain::{ExplainArgs, run_explain};
pub use tui::{TopArgs, run_top};

use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

use agent_supervisor_process::herdr::AgentSnapshot;
use agent_supervisor_runtime::{
    inspection::{RecordedBlockedWebhook, RecordedDelivery, read_snapshot_at},
    observations::{Observations, SelfUpdateObservation},
    plan::{Plan, PlanPolicy},
    projection::{DecisionRow, history_rows},
};
use agent_supervisor_store::store::{MachineState, RunMode, StateStore};
use clap::Args;
use serde_json::Value;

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
    #[arg(long, help = "Emit scriptable status as JSON")]
    pub json: bool,
}

#[must_use]
pub fn run_status(args: &StatusArgs) -> ExitCode {
    let result = args
        .state
        .store()
        .and_then(|store| Snapshot::read_at(&store, args.state.at.as_deref()))
        .and_then(|snapshot| {
            if args.json {
                serde_json::to_string_pretty(&snapshot.status)
                    .map_err(|_| "cannot serialize status".to_owned())
            } else {
                Ok(status_digest::render(&snapshot))
            }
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
    state: Option<MachineState>,
    observations: Observations,
    status: Value,
    decisions: Vec<DecisionRow>,
    deliveries: Vec<RecordedDelivery>,
    blocked_webhooks: Vec<RecordedBlockedWebhook>,
    pipeline: Vec<pipeline::PipelineRow>,
    timeline: Vec<timeline::TimelineEntry>,
    planned: Plan,
    agents: Vec<AgentSnapshot>,
    operator_policy: PlanPolicy,
    self_update: Option<SelfUpdateObservation>,
}

impl Snapshot {
    fn read_at(store: &StateStore, at: Option<&str>) -> Result<Self, String> {
        let projection = read_snapshot_at(store, at)?;
        let mut pipeline = pipeline::rows(
            projection.state.as_ref(),
            store,
            &projection.observations,
            &projection.decisions,
            &projection.evaluated_at,
        );
        pipeline_plan::apply_to_pipeline(&mut pipeline, &projection.planned);
        let history = projection
            .state
            .as_ref()
            .map(|state| history_rows(state, store))
            .transpose()?
            .unwrap_or_default();
        let timeline = timeline::collect(
            projection.state.as_ref(),
            &projection.observations,
            &projection.decisions,
            &history,
            store.mode(),
        );
        Ok(Self {
            state: projection.state,
            observations: projection.observations,
            status: projection.status,
            decisions: projection.decisions,
            deliveries: projection.deliveries,
            blocked_webhooks: projection.blocked_webhooks,
            pipeline,
            timeline,
            planned: projection.planned,
            agents: projection.agents,
            operator_policy: projection.operator_policy,
            self_update: projection.self_update,
        })
    }
}
