use std::{
    fmt::Write as _,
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
    #[arg(long, requires = "repo")]
    pub config_dir: Option<PathBuf>,
    #[arg(long, requires = "config_dir")]
    pub context: Option<String>,
    #[arg(long)]
    pub repo: Option<String>,
    #[arg(long, value_parser = ["github", "bitbucket"])]
    pub forge: Option<String>,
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

fn resolve_config(
    args: &ExplainArgs,
) -> Result<Option<agent_supervisor_config::WorkflowResolution>, String> {
    args.config_dir
        .as_ref()
        .map(|directory| {
            let config = WorkflowConfig::load(directory).map_err(|error| error.to_string())?;
            let repo = args.repo.as_deref().unwrap_or_default();
            let (context, forge) = match (&args.context, &args.forge) {
                (Some(ctx), Some(forge)) => (
                    ctx.as_str(),
                    if forge == "github" {
                        WorkflowForge::Github
                    } else {
                        WorkflowForge::Bitbucket
                    },
                ),
                (Some(ctx), None) => {
                    let forge = config
                        .find_repository_context(repo)
                        .filter(|(found_ctx, _)| found_ctx == ctx)
                        .map_or(WorkflowForge::Github, |(_, forge)| forge);
                    (ctx.as_str(), forge)
                }
                (None, explicit_forge) => {
                    let (found_ctx, found_forge) = config
                        .find_repository_context(repo)
                        .ok_or_else(|| format!("unknown repository {repo:?} in config.toml"))?;
                    let forge = explicit_forge.as_deref().map_or(found_forge, |value| {
                        if value == "github" {
                            WorkflowForge::Github
                        } else {
                            WorkflowForge::Bitbucket
                        }
                    });
                    (found_ctx, forge)
                }
            };
            config
                .resolve_with_origins(context, forge, repo, args.bot.as_deref())
                .map_err(|error| error.to_string())
        })
        .transpose()
}

fn execute(args: &ExplainArgs) -> Result<String, String> {
    let store = args.state.store()?;
    let snapshot = Snapshot::read_at(&store, args.state.at.as_deref())?;
    let resolution = resolve_config(args)?;
    if args.json {
        return serde_json::to_string_pretty(&json!({
            "plan": snapshot.planned,
            "deliveries": snapshot.deliveries,
            "blocked_webhooks": snapshot.blocked_webhooks,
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
    append_provider_pools(&mut lines, &snapshot.planned.capacity.provider_pools);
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
    if !snapshot.blocked_webhooks.is_empty() {
        lines.push("Blocked webhooks:".to_owned());
        for blocked in &snapshot.blocked_webhooks {
            lines.push(format!(
                "  {}: decision={} reason={}",
                blocked.at, blocked.decision_id, blocked.reason
            ));
        }
    }
    if let Some(resolution) = resolution {
        if snapshot.planned.input.is_some() {
            lines.push(format!(
                "Effective caps.new_starts_per_pass = {} <- {}",
                snapshot.planned.new_starts_per_pass.value,
                snapshot.planned.new_starts_per_pass.origin
            ));
        }
        for (field, resolved) in resolution.fields {
            lines.push(format!(
                "{field} = {} <- {}",
                resolved.value, resolved.winner
            ));
        }
    } else {
        lines.push(format!(
            "caps.new_starts_per_pass = {} <- {}",
            snapshot.planned.new_starts_per_pass.value, snapshot.planned.new_starts_per_pass.origin
        ));
        if let Some(input) = &snapshot.planned.input {
            lines.push(format!(
                "Planning policy: {}",
                serde_json::to_string(&input.policy).map_err(|error| error.to_string())?
            ));
            lines.push(
                "Use --config-dir and --repo (with optional --context) to inspect trusted workflow rule winners."
                    .to_owned(),
            );
        }
    }
    Ok(lines.join("\n"))
}

fn append_provider_pools(
    lines: &mut Vec<String>,
    pools: &std::collections::BTreeMap<String, agent_supervisor_planning::ProviderPoolStatus>,
) {
    if pools.is_empty() {
        return;
    }
    lines.push("Provider pools:".to_owned());
    for (name, pool) in pools {
        let limit = pool
            .limit
            .map_or_else(|| "-".to_owned(), |value| value.to_string());
        let circuit = if pool.probe_ready {
            "probe_ready"
        } else {
            pool.circuit.as_str()
        };
        let mut line = format!("  {name}: used={}/{limit} circuit={circuit}", pool.used);
        if let Some(reason) = &pool.reason {
            let _ = write!(line, " reason={reason}");
        }
        if let Some(next_retry) = &pool.next_retry_at {
            let _ = write!(line, " next_retry={next_retry}");
        }
        if let Some(probe) = &pool.probe_work_id {
            let _ = write!(line, " probe={probe}");
        }
        lines.push(line);
    }
}
