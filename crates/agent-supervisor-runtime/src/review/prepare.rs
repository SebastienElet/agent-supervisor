use agent_supervisor_config::{Permission, ResolvedWorkflowConfig, WorkflowConfig, WorkflowForge};

use super::{Evaluation, ForgePort, Outcome, Progress, Result, Snapshot, Target, yield_policy};

pub(super) enum StepPreparation {
    Finished(Outcome),
    NeedsEvaluation {
        resolved: ResolvedWorkflowConfig,
        reviewer: String,
        snapshot: Snapshot,
    },
    ReadyToPublish {
        resolved: ResolvedWorkflowConfig,
        reviewer: String,
        evaluation: Evaluation,
    },
}

pub(super) fn prepare_step(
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
    let reviewer = settings.reviewer.clone();
    if !progress.started {
        if !snapshot
            .requested_reviewers
            .iter()
            .any(|assigned| yield_policy::same_account(assigned, &reviewer))
        {
            return Ok(StepPreparation::Finished(Outcome::WaitingForRequest));
        }
        if let Some(outcome) = yield_policy::check_before_start(
            target,
            forge,
            &reviewer,
            resolved.review_yield,
            &snapshot,
        ) {
            return Ok(StepPreparation::Finished(outcome));
        }
        progress.started = true;
        checkpoint(progress)?;
    } else if let Some(outcome) =
        yield_policy::check_in_flight_overlap(&reviewer, resolved.review_yield, &snapshot)
    {
        return Ok(StepPreparation::Finished(outcome));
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
        None => StepPreparation::NeedsEvaluation {
            resolved,
            reviewer,
            snapshot,
        },
        Some(evaluation) => StepPreparation::ReadyToPublish {
            resolved,
            reviewer,
            evaluation,
        },
    })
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
