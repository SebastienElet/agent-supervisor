use agent_supervisor_config::{Permission, WorkflowConfig, WorkflowForge};
use serde::Serialize;

pub use agent_supervisor_forge::{CodingAgent, Evaluation, ForgePort, Result, Snapshot, Target};
pub use agent_supervisor_store::planning::Progress;

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", content = "reason", rename_all = "snake_case")]
pub enum Outcome {
    Disabled,
    WaitingForRequest,
    Reverify,
    WaitingForCi,
    Human(String),
    Done,
}

/// Advances a configured review under the current supervisor lock.
///
/// # Errors
/// Returns configuration, evidence or durable checkpoint failures before further effects.
pub fn advance_locked(
    config: &WorkflowConfig,
    target: &Target,
    forge: &dyn ForgePort,
    coding: &dyn CodingAgent,
    lock: &agent_supervisor_store::store::RunLock,
    state: &mut agent_supervisor_store::store::MachineState,
) -> Result<Outcome> {
    if state
        .planning()
        .incidents
        .fix_work
        .contains_key(&format!("{}#{}", target.repository, target.number))
    {
        return Ok(Outcome::Human(
            "Incident-loop fixes require a regression test and human review; automatic approval and merge are disabled".into(),
        ));
    }
    let key = format!(
        "{}/{:?}/{}/{}#{}",
        target.context, target.forge, target.bot, target.repository, target.number
    );
    let mut progress = state
        .planning()
        .reviews
        .get(&key)
        .cloned()
        .unwrap_or_default();
    for _ in 0..3 {
        let outcome = advance(
            config,
            target,
            forge,
            coding,
            &mut progress,
            &mut |progress| {
                state
                    .planning_mut()
                    .reviews
                    .insert(key.clone(), progress.clone());
                lock.save_state(state).map_err(|error| error.to_string())
            },
        )?;
        if outcome != Outcome::Reverify {
            return Ok(outcome);
        }
    }
    Ok(Outcome::Reverify)
}

/// # Errors
/// Returns configuration, evidence or durable checkpoint failures before further effects.
pub fn advance(
    config: &WorkflowConfig,
    target: &Target,
    forge: &dyn ForgePort,
    coding: &dyn CodingAgent,
    progress: &mut Progress,
    checkpoint: &mut dyn FnMut(&Progress) -> Result<()>,
) -> Result<Outcome> {
    let resolved = config
        .resolve(
            &target.context,
            target.forge,
            &target.repository,
            Some(&target.bot),
        )
        .map_err(|e| e.to_string())?;
    let Some(settings) = resolved.review else {
        return Ok(Outcome::Disabled);
    };
    if !resolved.workflows.contains_key(&settings.workflow) {
        return Ok(Outcome::Disabled);
    }
    if target.number == 0
        || !real_id(target.forge, &target.bot)
        || !real_id(target.forge, &settings.reviewer)
    {
        return Ok(Outcome::Human(
            "Stable forge account IDs are required".into(),
        ));
    }
    if let Some(intent) = &progress.intent {
        return Ok(Outcome::Human(format!(
            "Reconcile uncertain {intent} before retrying"
        )));
    }
    if progress.completed.contains(&Permission::Merge) {
        return Ok(Outcome::Done);
    }
    let snapshot = match forge.snapshot(target) {
        Ok(s) => s,
        Err(e) => return Ok(Outcome::Human(e)),
    };
    if snapshot.bot != target.bot || !snapshot.open {
        return Ok(Outcome::Human(
            "Bot identity mismatch or PR is not open".into(),
        ));
    }
    if incident_fix(&snapshot) {
        return Ok(Outcome::Human(
            "Incident-loop fixes require a regression test and human review; automatic approval and merge are disabled"
                .into(),
        ));
    }
    if !progress.started {
        if !snapshot.requested_reviewers.contains(&settings.reviewer) {
            return Ok(Outcome::WaitingForRequest);
        }
        progress.started = true;
        checkpoint(progress)?;
    }
    if progress
        .evaluation
        .as_ref()
        .is_some_and(|evaluation| evaluation.head != snapshot.head)
    {
        progress.evaluation = None;
        progress.completed.clear();
        checkpoint(progress)?;
    }
    if progress.evaluation.is_none() {
        let evaluation = match coding.evaluate(config, target, &snapshot) {
            Ok(e) => e,
            Err(e) => return Ok(Outcome::Human(e)),
        };
        if evaluation.head != snapshot.head {
            return Ok(Outcome::Reverify);
        }
        progress.evaluation = Some(evaluation);
        checkpoint(progress)?;
    }
    let evaluation = progress.evaluation.clone().ok_or("Missing evaluation")?;
    publish(
        target,
        forge,
        &resolved.permissions,
        &evaluation,
        progress,
        checkpoint,
    )
}

fn publish(
    target: &Target,
    forge: &dyn ForgePort,
    permissions: &[Permission],
    evaluation: &Evaluation,
    progress: &mut Progress,
    checkpoint: &mut dyn FnMut(&Progress) -> Result<()>,
) -> Result<Outcome> {
    for permission in [Permission::Publish, Permission::Approve, Permission::Merge] {
        if progress.completed.contains(&permission) {
            continue;
        }
        if !permissions.contains(&permission) {
            return Ok(Outcome::Human(format!("Missing {permission:?} permission")));
        }
        if permission != Permission::Publish && target.context != "work" {
            return Ok(Outcome::Human(
                "Automatic approval and merge require the work context".into(),
            ));
        }
        let current = match forge.snapshot(target) {
            Ok(s) => s,
            Err(e) => return Ok(Outcome::Human(e)),
        };
        if incident_fix(&current) {
            return Ok(Outcome::Human(
                "Incident-loop fixes require a regression test and human review; automatic approval and merge are disabled"
                    .into(),
            ));
        }
        if current.head != evaluation.head {
            return Ok(Outcome::Reverify);
        }
        if current.bot != target.bot || !current.open {
            return Ok(Outcome::Human("Bot identity mismatch or closed PR".into()));
        }
        let allowed = match permission {
            Permission::Publish => current.can_publish,
            Permission::Approve => current.can_approve,
            Permission::Merge => current.can_merge,
        };
        if !allowed {
            return Ok(Outcome::Human(format!("Forge denies {permission:?}")));
        }
        if permission != Permission::Publish {
            if evaluation.needs_fix {
                return Ok(Outcome::Human("Review still requires changes".into()));
            }
            if !current.ci_green {
                return Ok(Outcome::WaitingForCi);
            }
            if !current.protections_satisfied || current.additional_approver {
                return Ok(Outcome::Human(
                    "Branch protections or another approver require a human".into(),
                ));
            }
        }
        progress.intent = Some(format!("{permission:?} on {}", evaluation.head));
        checkpoint(progress)?;
        if let Err(failure) = forge.write(target, permission, evaluation) {
            return Ok(Outcome::Human(failure));
        }
        progress.completed.push(permission);
        progress.intent = None;
        checkpoint(progress)?;
    }
    Ok(Outcome::Done)
}

fn real_id(forge: WorkflowForge, value: &str) -> bool {
    match forge {
        WorkflowForge::Github => value.parse::<u64>().is_ok_and(|id| id > 0),
        WorkflowForge::Bitbucket => value
            .strip_prefix('{')
            .and_then(|v| v.strip_suffix('}'))
            .is_some_and(|v| {
                v.len() == 36
                    && v.bytes().enumerate().all(|(i, b)| {
                        if [8, 13, 18, 23].contains(&i) {
                            b == b'-'
                        } else {
                            b.is_ascii_hexdigit()
                        }
                    })
            }),
    }
}

fn incident_fix(snapshot: &Snapshot) -> bool {
    snapshot
        .description
        .contains("<!-- supervisor-incident-loop -->")
        || snapshot.branch.starts_with("incident/")
}
