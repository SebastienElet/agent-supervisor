mod action_context;
mod actions;
mod explain;
mod header;
mod incidents;
mod interaction;
mod loops;
mod overlaps;
mod pipeline;
mod pipeline_plan;
mod pipeline_webhooks;
mod self_update;
pub use explain::{ExplainArgs, run_explain};
mod tui;

use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

use agent_supervisor_process::herdr::AgentSnapshot;
use agent_supervisor_runtime::{
    inspection::{RecordedDelivery, read_snapshot_at},
    observations::SelfUpdateObservation,
    plan::{Plan, PlanPolicy},
    projection::DecisionRow,
};
use agent_supervisor_store::store::{RunMode, StateStore};
use clap::Args;
use serde_json::Value;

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
        let projection = read_snapshot_at(store, at)?;
        let mut pipeline = pipeline::rows(
            projection.state.as_ref(),
            store,
            &projection.observations,
            &projection.decisions,
        );
        pipeline_plan::apply_to_pipeline(&mut pipeline, &projection.planned);
        Ok(Self {
            status: projection.status,
            decisions: projection.decisions,
            deliveries: projection.deliveries,
            events: projection.events,
            pipeline,
            planned: projection.planned,
            agents: projection.agents,
            operator_policy: projection.operator_policy,
            self_update: projection.self_update,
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
