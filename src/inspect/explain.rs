use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

use clap::Args;
use serde_json::json;

use super::{Snapshot, StateArgs};
use agent_supervisor_config::{WorkflowConfig, WorkflowForge};

#[derive(Debug, Clone, Args)]
pub struct ExplainArgs {
    #[command(flatten)]
    pub state: StateArgs,
    #[arg(long)]
    pub json: bool,
    #[arg(long, requires_all = ["context", "repo"])]
    pub config_dir: Option<PathBuf>,
    #[arg(long, requires = "config_dir")]
    pub context: Option<String>,
    #[arg(long)]
    pub repo: Option<String>,
    #[arg(long, default_value = "github", value_parser = ["github", "bitbucket"])]
    pub forge: String,
    #[arg(long, requires = "config_dir")]
    pub bot: Option<String>,
}

#[must_use]
pub fn run_explain(args: &ExplainArgs) -> ExitCode {
    let result = execute(args);
    match result {
        Ok(output) if writeln!(io::stdout().lock(), "{output}").is_ok() => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "explain: {error}");
            ExitCode::FAILURE
        }
    }
}

fn execute(args: &ExplainArgs) -> Result<String, String> {
    let store = args.state.store()?;
    let snapshot = Snapshot::read_at(&store, args.state.at.as_deref())?;
    let resolution = args
        .config_dir
        .as_ref()
        .map(|directory| {
            let config = WorkflowConfig::load(directory).map_err(|error| error.to_string())?;
            config
                .resolve_with_origins(
                    args.context.as_deref().unwrap_or_default(),
                    if args.forge == "github" {
                        WorkflowForge::Github
                    } else {
                        WorkflowForge::Bitbucket
                    },
                    args.repo.as_deref().unwrap_or_default(),
                    args.bot.as_deref(),
                )
                .map_err(|error| error.to_string())
        })
        .transpose()?;
    if args.json {
        return serde_json::to_string_pretty(&json!({
            "plan": snapshot.planned,
            "deliveries": snapshot.deliveries,
            "resolution": resolution,
            "planning_inputs_available": snapshot.status.get("planning_inputs_available"),
        }))
        .map_err(|error| error.to_string());
    }
    let mut lines = vec!["Plan from saved source observations (no source collection)".to_owned()];
    if snapshot
        .status
        .get("planning_inputs_available")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        lines
            .push("Planning inputs unavailable; run a successful pass to capture them.".to_owned());
    }
    for item in &snapshot.planned.items {
        if args.repo.as_ref().is_none_or(|repo| {
            item.candidate
                .repository
                .as_ref()
                .is_some_and(|id| id.as_str() == repo)
        }) {
            lines.push(format!("{}: {}", item.candidate.work_id, item.explanation));
            if let Some(profile) = &item.profile {
                lines.push(format!("  {profile}"));
            }
            for skipped in &item.skipped_profiles {
                lines.push(format!("  skipped {skipped}"));
            }
        }
    }
    if !snapshot.deliveries.is_empty() {
        lines.push("Webhook deliveries:".to_owned());
        for delivery in &snapshot.deliveries {
            let destination = delivery
                .destination
                .as_deref()
                .unwrap_or("default (AGENT_SUPERVISOR_WEBHOOK_URL)");
            let context = delivery
                .context
                .as_deref()
                .map_or_else(String::new, |ctx| format!(" context={ctx}"));
            lines.push(format!(
                "  {}: destination={destination}{context} status={} delivery_id={} decisions={}",
                delivery.at,
                delivery.status_code,
                delivery.delivery_id,
                delivery.decisions.join(",")
            ));
        }
    }
    if let Some(resolution) = resolution {
        for (field, resolved) in resolution.fields {
            lines.push(format!(
                "{field} = {} <- {}",
                resolved.value, resolved.winner
            ));
        }
    } else if let Some(input) = &snapshot.planned.input {
        lines.push(format!(
            "Planning policy: {}",
            serde_json::to_string(&input.policy).map_err(|error| error.to_string())?
        ));
        lines.push(
            "Use --config-dir, --context and --repo to inspect trusted workflow rule winners."
                .to_owned(),
        );
    }
    Ok(lines.join("\n"))
}
