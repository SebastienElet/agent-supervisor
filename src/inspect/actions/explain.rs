use std::fmt::Write as _;

use agent_supervisor_planning::Reason;
use agent_supervisor_store::store::StateStore;

use super::super::{
    Snapshot,
    action_context::{self, Target},
    tui::TopArgs,
};

pub(super) fn explain(
    store: &StateStore,
    args: &TopArgs,
    target: &Target,
) -> Result<String, String> {
    let Some(item) = target.item.as_ref() else {
        return target
            .detail
            .as_ref()
            .map(|detail| {
                format!(
                    "{detail}\nArbitration: Enter joins the agent; i ignores; r requests a guarded relaunch; A answers a parked direct review question. Unknown repository identities remain read-only. Inspect ? on a queue item for the winning config rule."
                )
            })
            .ok_or_else(|| "Select a planned item or blocked incident first".to_owned());
    };
    let mut text = format!("{}\n{}\n", item.candidate.work_id, item.explanation);
    if let Some(next_retry) = &item.next_retry_at {
        let _ = writeln!(text, "Next retry: {next_retry}");
    }
    if matches!(
        item.reason,
        Reason::NeedsTriage | Reason::Blocked | Reason::RunningDependencyConflict
    ) {
        text.push_str("Arbitration: correct missing metadata or the unique target in the source configuration; resolve dependencies in the forge. Enter joins the agent; i ignores; r requests a guarded relaunch; A answers a parked direct review question. n never overrides this blocker.\n");
    }
    let snapshot = Snapshot::read_at(store, args.state.at.as_deref())?;
    if let Some(input) = &snapshot.planned.input {
        let rule = target
            .repository
            .as_ref()
            .and_then(|repo| input.policy.repositories.get(repo));
        let _ = writeln!(
            text,
            "Saved winning planning rule: planning.repositories[{}] = {}",
            target
                .repository
                .as_ref()
                .map_or("unresolved", |repo| repo.as_str()),
            serde_json::to_string(&rule).map_err(|error| error.to_string())?
        );
    }
    let sources = action_context::sources(args)?;
    if let (Some(dispatch), Some(repo)) = (&sources.dispatch, &target.repository)
        && let Some(entry) = dispatch.entry(repo)
    {
        let resolution = dispatch
            .load_config()
            .map_err(|error| error.to_string())?
            .resolve_with_origins(
                &entry.context,
                entry.forge,
                repo.as_str(),
                entry.bot.as_deref(),
            )
            .map_err(|error| error.to_string())?;
        text.push_str("Current workflow rule winners (saved planning decision shown above):\n");
        for (field, resolved) in resolution.fields {
            let _ = writeln!(text, "{field} = {} <- {}", resolved.value, resolved.winner);
        }
    } else {
        text.push_str("Workflow rule winners unavailable: no direct dispatch configuration.\n");
    }
    Ok(text)
}
