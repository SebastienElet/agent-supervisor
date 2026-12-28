mod lock;

use std::time::Duration;

use agent_supervisor_config::{Permission, ResolvedWorkflowConfig, WorkflowConfig, WorkflowForge};
use agent_supervisor_domain::Timestamp;
use agent_supervisor_store::store::{MachineState, RunLock, StateStore};
use serde::Serialize;

pub use agent_supervisor_forge::{CodingAgent, Evaluation, ForgePort, Result, Snapshot, Target};
pub use agent_supervisor_store::planning::Progress;
use lock::acquire_run_lock_briefly;
pub use lock::{
    ReviewLock, ReviewLockAcquisition, is_review_in_progress, review_key, review_lock_path,
    try_acquire_review_lock,
};

const INCIDENT_FIX_REASON: &str = "Incident-loop fixes require a regression test and human review; automatic approval and merge are disabled";

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", content = "reason", rename_all = "snake_case")]
pub enum Outcome {
    Disabled,
    WaitingForRequest,
    InProgress,
    Reverify,
    WaitingForCi,
    Human(String),
    Done,
}

fn has_incident_fix_work(state: &MachineState, target: &Target) -> bool {
    state
        .planning()
        .incidents
        .fix_work
        .contains_key(&format!("{}#{}", target.repository, target.number))
}

/// Advances a configured review without holding [`RunLock`] during [`CodingAgent::evaluate`],
/// using a dedicated per-target review lock to prevent duplicate concurrent reviews.
///
/// # Errors
/// Returns configuration, lock, evidence, or durable checkpoint failures before further effects.
pub fn advance_unlocked(
    store: &StateStore,
    config: &WorkflowConfig,
    target: &Target,
    forge: &dyn ForgePort,
    coding: &dyn CodingAgent,
    now: &Timestamp,
    lock_wait: Duration,
) -> Result<Outcome> {
    let review_lock = match try_acquire_review_lock(store.paths(), target)? {
        ReviewLockAcquisition::Acquired(lock) => lock,
        ReviewLockAcquisition::Busy => return Ok(Outcome::InProgress),
    };
    let key = review_key(target);
    let outcome =
        advance_unlocked_inner(store, config, target, forge, coding, now, lock_wait, &key);
    let release_result = review_lock.release();
    let outcome = outcome?;
    release_result?;
    Ok(outcome)
}

#[expect(
    clippy::too_many_arguments,
    reason = "coordinates unlocked coding evaluation with brief locked state checkpoints"
)]
fn advance_unlocked_inner(
    store: &StateStore,
    config: &WorkflowConfig,
    target: &Target,
    forge: &dyn ForgePort,
    coding: &dyn CodingAgent,
    now: &Timestamp,
    lock_wait: Duration,
    key: &str,
) -> Result<Outcome> {
    for _ in 0..3 {
        let lock = acquire_run_lock_briefly(store, lock_wait)?;
        let mut state = lock
            .load_state()
            .map_err(|error| error.to_string())?
            .unwrap_or_else(|| MachineState::empty(store.mode(), now.clone()));
        if has_incident_fix_work(&state, target) {
            lock.release().map_err(|error| error.to_string())?;
            return Ok(Outcome::Human(INCIDENT_FIX_REASON.into()));
        }
        let mut progress = state
            .planning()
            .reviews
            .get(key)
            .cloned()
            .unwrap_or_default();
        let prepared = prepare_step(config, target, forge, &mut progress, &mut |progress| {
            state
                .planning_mut()
                .reviews
                .insert(key.to_owned(), progress.clone());
            lock.save_state(&state).map_err(|error| error.to_string())
        })?;
        match prepared {
            StepPreparation::Finished(outcome) => {
                lock.release().map_err(|error| error.to_string())?;
                return Ok(outcome);
            }
            StepPreparation::ReadyToPublish {
                resolved,
                evaluation,
            } => {
                let outcome = publish(
                    target,
                    forge,
                    &resolved.permissions,
                    &evaluation,
                    &mut progress,
                    &mut |progress| {
                        state
                            .planning_mut()
                            .reviews
                            .insert(key.to_owned(), progress.clone());
                        lock.save_state(&state).map_err(|error| error.to_string())
                    },
                )?;
                lock.release().map_err(|error| error.to_string())?;
                if outcome != Outcome::Reverify {
                    return Ok(outcome);
                }
            }
            StepPreparation::NeedsEvaluation { resolved, snapshot } => {
                lock.release().map_err(|error| error.to_string())?;
                let evaluation = match coding.evaluate(config, target, &snapshot) {
                    Ok(evaluation) => evaluation,
                    Err(failure) => return Ok(Outcome::Human(failure)),
                };
                if evaluation.head != snapshot.head {
                    continue;
                }
                let outcome = publish_after_evaluation(
                    store,
                    target,
                    forge,
                    &resolved.permissions,
                    &evaluation,
                    now,
                    lock_wait,
                    key,
                )?;
                if outcome != Outcome::Reverify {
                    return Ok(outcome);
                }
            }
        }
    }
    Ok(Outcome::Reverify)
}

#[expect(
    clippy::too_many_arguments,
    reason = "reloads state under a brief RunLock to checkpoint evaluation and publish forge actions"
)]
fn publish_after_evaluation(
    store: &StateStore,
    target: &Target,
    forge: &dyn ForgePort,
    permissions: &[Permission],
    evaluation: &Evaluation,
    now: &Timestamp,
    lock_wait: Duration,
    key: &str,
) -> Result<Outcome> {
    let lock = acquire_run_lock_briefly(store, lock_wait)?;
    let mut state = lock
        .load_state()
        .map_err(|error| error.to_string())?
        .unwrap_or_else(|| MachineState::empty(store.mode(), now.clone()));
    if has_incident_fix_work(&state, target) {
        lock.release().map_err(|error| error.to_string())?;
        return Ok(Outcome::Human(INCIDENT_FIX_REASON.into()));
    }
    let mut progress = state
        .planning()
        .reviews
        .get(key)
        .cloned()
        .unwrap_or_default();
    if let Some(intent) = &progress.intent {
        lock.release().map_err(|error| error.to_string())?;
        return Ok(Outcome::Human(format!(
            "Reconcile uncertain {intent} before retrying"
        )));
    }
    if progress.completed.contains(&Permission::Merge) {
        lock.release().map_err(|error| error.to_string())?;
        return Ok(Outcome::Done);
    }
    progress.started = true;
    progress.evaluation = Some(evaluation.clone());
    state
        .planning_mut()
        .reviews
        .insert(key.to_owned(), progress.clone());
    lock.save_state(&state).map_err(|error| error.to_string())?;
    let outcome = publish(
        target,
        forge,
        permissions,
        evaluation,
        &mut progress,
        &mut |progress| {
            state
                .planning_mut()
                .reviews
                .insert(key.to_owned(), progress.clone());
            lock.save_state(&state).map_err(|error| error.to_string())
        },
    )?;
    lock.release().map_err(|error| error.to_string())?;
    Ok(outcome)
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
    lock: &RunLock,
    state: &mut MachineState,
) -> Result<Outcome> {
    if has_incident_fix_work(state, target) {
        return Ok(Outcome::Human(INCIDENT_FIX_REASON.into()));
    }
    let key = review_key(target);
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

enum StepPreparation {
    Finished(Outcome),
    NeedsEvaluation {
        resolved: ResolvedWorkflowConfig,
        snapshot: Snapshot,
    },
    ReadyToPublish {
        resolved: ResolvedWorkflowConfig,
        evaluation: Evaluation,
    },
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
    match prepare_step(config, target, forge, progress, checkpoint)? {
        StepPreparation::Finished(outcome) => Ok(outcome),
        StepPreparation::NeedsEvaluation { resolved, snapshot } => {
            let evaluation = match coding.evaluate(config, target, &snapshot) {
                Ok(e) => e,
                Err(e) => return Ok(Outcome::Human(e)),
            };
            if evaluation.head != snapshot.head {
                return Ok(Outcome::Reverify);
            }
            progress.evaluation = Some(evaluation.clone());
            checkpoint(progress)?;
            publish(
                target,
                forge,
                &resolved.permissions,
                &evaluation,
                progress,
                checkpoint,
            )
        }
        StepPreparation::ReadyToPublish {
            resolved,
            evaluation,
        } => publish(
            target,
            forge,
            &resolved.permissions,
            &evaluation,
            progress,
            checkpoint,
        ),
    }
}

fn prepare_step(
    config: &WorkflowConfig,
    target: &Target,
    forge: &dyn ForgePort,
    progress: &mut Progress,
    checkpoint: &mut dyn FnMut(&Progress) -> Result<()>,
) -> Result<StepPreparation> {
    let resolved = config
        .resolve(
            &target.context,
            target.forge,
            &target.repository,
            Some(&target.bot),
        )
        .map_err(|e| e.to_string())?;
    let Some(settings) = &resolved.review else {
        return Ok(StepPreparation::Finished(Outcome::Disabled));
    };
    if !resolved.workflows.contains_key(&settings.workflow) {
        return Ok(StepPreparation::Finished(Outcome::Disabled));
    }
    if target.number == 0
        || !real_id(target.forge, &target.bot)
        || !real_id(target.forge, &settings.reviewer)
    {
        return Ok(StepPreparation::Finished(Outcome::Human(
            "Stable forge account IDs are required".into(),
        )));
    }
    if let Some(intent) = &progress.intent {
        return Ok(StepPreparation::Finished(Outcome::Human(format!(
            "Reconcile uncertain {intent} before retrying"
        ))));
    }
    if progress.completed.contains(&Permission::Merge) {
        return Ok(StepPreparation::Finished(Outcome::Done));
    }
    let snapshot = match forge.snapshot(target) {
        Ok(s) => s,
        Err(e) => return Ok(StepPreparation::Finished(Outcome::Human(e))),
    };
    if snapshot.bot != target.bot || !snapshot.open {
        return Ok(StepPreparation::Finished(Outcome::Human(
            "Bot identity mismatch or PR is not open".into(),
        )));
    }
    if incident_fix(&snapshot) {
        return Ok(StepPreparation::Finished(Outcome::Human(
            INCIDENT_FIX_REASON.into(),
        )));
    }
    if !progress.started {
        if !snapshot.requested_reviewers.contains(&settings.reviewer) {
            return Ok(StepPreparation::Finished(Outcome::WaitingForRequest));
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
    Ok(match progress.evaluation.clone() {
        None => StepPreparation::NeedsEvaluation { resolved, snapshot },
        Some(evaluation) => StepPreparation::ReadyToPublish {
            resolved,
            evaluation,
        },
    })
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
