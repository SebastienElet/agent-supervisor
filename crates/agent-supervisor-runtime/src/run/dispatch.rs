mod ci;
mod ci_logs;
mod command;
pub(super) use ci_logs::collect_new_log_partial_errors;
mod direct_review;
mod dispatcher;
mod entry_skill;
pub(super) use direct_review::{
    is_delivered_direct_review, is_direct_review_continuation, is_merge_queue_recovery_decision,
    is_merge_queue_recovery_eligible, is_review_verdict_wait,
};
mod finish_alerts;
mod herdr;
pub(crate) use herdr::{
    WorkspaceCheckoutInspection, inspect_workspace_checkout, start_agent_session_with_unique_name,
};
mod launch;
mod model;
mod notifications;
mod policy;
pub(crate) use finish_alerts::matches_finished_without_pr_alert;
pub(in crate::run) use finish_alerts::{
    bound_session_status as bound_finished_without_pr_status,
    recheck_from_herdr_snapshot as recheck_finished_without_pr_snapshot,
};
pub(super) use notifications::{NotificationDispatch, is_notification, notify};
mod recovery;
pub(in crate::run) mod review_yield;
mod scope;
pub(super) use recovery::is_dispatch_human_wait;
pub(in crate::run) use recovery::{
    WORKTREE_COLLISION_PREFIX, WORKTREE_DISPATCH_CONFLICT_PREFIX, prune_bindings,
};
pub(super) use review_yield::is_review_overlap_wait;
pub(super) use scope::{PrScopeOutcome, direct_review_step, planning_pr_scope, target_scope};
mod start_alerts;
pub(crate) use start_alerts::matches_start_unverified_alert;
mod workflow;
pub(super) use workflow::resolved_step_for_candidate;

pub use ci::{FailureClass, classify_failure};
pub use command::{CommandRunnerBridge, DispatchCommand, SystemDispatchCommand};
pub use model::{
    DEFAULT_COMPLETION_CONFIRM_SECS, DispatchConfig, DispatchRepository, Execution, Session,
};

use agent_supervisor_domain::{
    CommitSha, ErrorCode, Forge, NonEmptyText, PR_HEAD_CHANGED_CODE, PartialError,
    PartialErrorScope, PullRequest, Timestamp,
};
use agent_supervisor_forge::dispatch::{DispatchForgePort, DispatchLinearPort};
use agent_supervisor_planning::Candidate;
use agent_supervisor_process::{git::GitDispatchPort, herdr::HerdrControlPort};
use agent_supervisor_store::store::{MachineState, RunLock};

use crate::run::{RunError, WakeupBatch, WakeupDispatcher, WakeupOutcome};

pub struct WorkflowDispatcher<C> {
    pub config: DispatchConfig,
    pub commands: C,
    pub notifications: Box<dyn WakeupDispatcher>,
}

fn error(message: impl std::fmt::Display) -> RunError {
    RunError::WakeupDispatch {
        message: message.to_string(),
    }
}

pub(super) enum HeadCheck {
    Match,
    Moved(CommitSha),
    MissingOrInvalid,
}

pub(super) fn check_live_pr_head(expected: &CommitSha, actual: Option<&str>) -> HeadCheck {
    let Some(actual) = actual else {
        return HeadCheck::MissingOrInvalid;
    };
    if actual == expected.as_str() {
        return HeadCheck::Match;
    }
    CommitSha::parse(actual).map_or(HeadCheck::MissingOrInvalid, HeadCheck::Moved)
}

pub(super) fn record_pr_head_changed_diagnostic(
    diagnostics: &mut Vec<PartialError>,
    pr: &PullRequest,
    live_head: Option<&CommitSha>,
) -> Result<(), RunError> {
    let code = ErrorCode::parse(PR_HEAD_CHANGED_CODE).map_err(RunError::Validation)?;
    let detail = live_head.map_or_else(
        || {
            format!(
                "PR head changed before dispatch from {}; deferred",
                pr.head_sha()
            )
        },
        |live| {
            format!(
                "PR head changed before dispatch from {} to {}; deferred",
                pr.head_sha(),
                live
            )
        },
    );
    let message = NonEmptyText::parse(detail).map_err(RunError::Validation)?;
    let entry = PartialError::new(
        PartialErrorScope::PullRequest {
            forge: pr.forge(),
            repository: pr.repository().clone(),
            number: pr.number(),
        },
        Some(code),
        message,
    );
    if !diagnostics.contains(&entry) {
        diagnostics.push(entry);
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct DispatchPorts<'a> {
    herdr: &'a dyn HerdrControlPort,
    git: &'a dyn GitDispatchPort,
    forge: &'a dyn DispatchForgePort,
    linear: &'a dyn DispatchLinearPort,
}

enum SubmitOutcome {
    Delivered(WakeupOutcome),
    StartNotReady(String),
}

impl<C: DispatchCommand> WorkflowDispatcher<C> {
    fn dispatch_review(
        &self,
        lock: &RunLock,
        state: &mut MachineState,
        batch: &WakeupBatch,
    ) -> Result<WakeupOutcome, RunError> {
        use agent_supervisor_config::Permission;
        use agent_supervisor_forge::Target;
        if lock.mode() != agent_supervisor_store::store::RunMode::Live {
            return Ok(WakeupOutcome::Skipped);
        }
        let Some(pr) = ci::pull_request(batch, state).cloned() else {
            return Ok(WakeupOutcome::Skipped);
        };
        let Some(entry) = self.config.entry(pr.repository()) else {
            return Ok(WakeupOutcome::Skipped);
        };
        let Some(bot) = entry.bot.clone() else {
            return Ok(WakeupOutcome::Skipped);
        };
        if Forge::from(entry.forge) != pr.forge() {
            return Ok(WakeupOutcome::Skipped);
        }
        let target = Target {
            context: entry.context.clone(),
            forge: entry.forge,
            repository: pr.repository().to_string(),
            number: pr.number().get(),
            bot,
        };
        let loaded = self.config.load_config()?;
        let resolved = loaded
            .resolve(
                &entry.context,
                entry.forge,
                pr.repository().as_str(),
                Some(&target.bot),
            )
            .map_err(|failure| error(failure.to_string()))?;
        let reviewer = resolved
            .review
            .as_ref()
            .map_or(target.bot.as_str(), |settings| settings.reviewer.as_str());
        let bkt_context = self.config.bkt_context.as_deref().or(Some(&entry.context));
        if !review_yield::check_engine_review_pre_dispatch(
            &self.commands,
            bkt_context,
            state,
            batch,
            &pr,
            reviewer,
            &resolved,
        )? {
            return Ok(WakeupOutcome::Skipped);
        }
        let key = crate::review::review_key(&target);
        if let Some(progress) = state.planning().reviews.get(&key) {
            if progress.completed.contains(&Permission::Merge) {
                return Ok(WakeupOutcome::Sent);
            }
            if progress.intent.is_some()
                || progress.completed.contains(&Permission::Publish)
                    && progress
                        .evaluation
                        .as_ref()
                        .is_some_and(|eval| eval.head == *pr.head_sha() && eval.needs_fix)
            {
                return Ok(WakeupOutcome::Skipped);
            }
        }
        if crate::review::is_review_in_progress(lock.paths(), &target).map_err(error)? {
            return Ok(WakeupOutcome::Skipped);
        }
        let exe = std::env::current_exe()
            .map_err(|err| error(format!("cannot resolve supervisor executable: {err}")))?;
        let args = command::review_worker_args(&self.config, &target, lock.paths().root());
        self.commands
            .spawn_detached(&exe.to_string_lossy(), &args)?;
        Ok(WakeupOutcome::Skipped)
    }

    fn submission_payload<'a>(
        started: &herdr::StartedSession,
        prompt: &'a workflow::LaunchPrompt,
    ) -> Result<(String, Option<&'a str>), RunError> {
        match prompt {
            workflow::LaunchPrompt::Direct(text) => Ok((text.clone(), None)),
            workflow::LaunchPrompt::EntrySkill(dispatch) => {
                let text = if started.started_with_system_prompt_file {
                    dispatch.invocation.clone()
                } else {
                    let context_file = started
                        .context_file
                        .as_deref()
                        .ok_or_else(|| error("missing dispatch context file for entry skill"))?;
                    entry_skill::format_invocation_with_context_file(
                        &dispatch.invocation,
                        context_file,
                    )?
                };
                let claude_skill = (dispatch.harness == agent_supervisor_config::Harness::Claude)
                    .then_some(dispatch.skill.as_str());
                Ok((text, claude_skill))
            }
        }
    }

    fn capture_claude_cursor(
        herdr_port: &dyn HerdrControlPort,
        started: &herdr::StartedSession,
        settings_path: Option<&std::path::Path>,
        fallback_checkout: &std::path::Path,
    ) -> entry_skill::ClaudeTranscriptCursor {
        let pre_snapshot = herdr_port.snapshot().ok();
        let checkout = pre_snapshot
            .as_ref()
            .and_then(|snap| {
                herdr::workspace_checkout_for_terminal(snap, &started.session.terminal_id)
            })
            .unwrap_or(fallback_checkout);
        entry_skill::ClaudeTranscriptCursor::capture(
            settings_path,
            checkout,
            started.claude_session_id.as_deref(),
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "submission atomically commits launch intent, circuit probe state, CI counters and entry skill verification"
    )]
    fn submit(
        herdr_port: &dyn HerdrControlPort,
        lock: &RunLock,
        state: &mut MachineState,
        candidate: &Candidate,
        started: &herdr::StartedSession,
        prompt: &workflow::LaunchPrompt,
        fallback_checkout: &std::path::Path,
        now: &Timestamp,
        ci: Option<ci::CiFixContext>,
    ) -> Result<SubmitOutcome, RunError> {
        let session = &started.session;
        let (submission_text, claude_entry_skill) = Self::submission_payload(started, prompt)?;
        state
            .planning_mut()
            .unconfirmed_entry_skills
            .remove(&candidate.work_id);
        let Some(execution) = state.planning_mut().executions.get_mut(&candidate.work_id) else {
            return Err(error("missing launch intent"));
        };
        execution.terminal_id.clone_from(&session.terminal_id);
        execution.before_seq = session.state_change_seq;
        execution.before_completion = session.completion_seq;
        execution.submitted = true;
        let settings_path = execution
            .profile
            .as_ref()
            .and_then(|profile| profile.definition.settings.clone());
        let probe_pool = execution
            .profile
            .as_ref()
            .map(|profile| profile.definition.provider_pool.clone())
            .or_else(|| {
                super::provider_circuits::infer_pool_from_agent_kind(session.agent.as_deref())
            });
        if let Some(pool) = probe_pool.as_deref() {
            super::provider_circuits::activate_probe_if_due(state, pool, &candidate.work_id, now)?;
        }
        if let Some(ci_fix) = ci {
            state.planning_mut().ci_failures.insert(ci_fix.fingerprint);
            let attempts = state
                .planning_mut()
                .ci_attempts
                .entry(ci_fix.pr_key)
                .or_default();
            *attempts = attempts.saturating_add(1);
        }
        let Some(execution) = state.planning().executions.get(&candidate.work_id) else {
            return Err(error("missing execution"));
        };
        let visit = format!(
            "{}:{}:{}",
            candidate.work_id, execution.workflow, execution.step
        );
        let visits = state.planning_mut().step_visits.entry(visit).or_default();
        *visits = visits.saturating_add(1);
        if candidate.kind == agent_supervisor_planning::CandidateKind::Review {
            direct_review::record_attempt(state, candidate)?;
        }
        recovery::record_submission(state, &candidate.id)?;
        lock.save_state(state).map_err(RunError::Store)?;
        let transcript_cursor = claude_entry_skill.map(|_| {
            Self::capture_claude_cursor(
                herdr_port,
                started,
                settings_path.as_deref(),
                fallback_checkout,
            )
        });
        if let Err(err) = herdr_port.prompt_agent(&session.pane_id, &submission_text) {
            if let Some(reason) =
                herdr::start_not_ready_reason(&err, &["agent_prompt_stalled", "agent_blocked"])
            {
                return Ok(SubmitOutcome::StartNotReady(reason));
            }
            return Err(error(err));
        }
        let Some(execution) = state.planning_mut().executions.get_mut(&candidate.work_id) else {
            return Err(error("missing execution"));
        };
        let snapshot = herdr_port.snapshot().map_err(error)?;
        let observed = herdr::session(&snapshot, &session.terminal_id);
        if !observed.is_some_and(|session| session.started(execution)) {
            return Err(error(
                "prompt accepted without an effective agent start; start remains unverified",
            ));
        }
        if let (Some(skill), Some(cursor)) = (claude_entry_skill, transcript_cursor.as_ref())
            && let Err(reason) =
                cursor.confirm_entry_skill(skill, entry_skill::CLAUDE_ENTRY_SKILL_CONFIRM_TIMEOUT)
        {
            let _ = herdr_port.send_keys(&session.pane_id, &["esc"]);
            state
                .planning_mut()
                .unconfirmed_entry_skills
                .insert(candidate.work_id.clone());
            lock.save_state(state).map_err(RunError::Store)?;
            return Err(error(format!(
                "entry skill '/{skill}' invocation was not confirmed: {reason}"
            )));
        }
        if let Some(execution) = state.planning_mut().executions.get_mut(&candidate.work_id) {
            execution.verified = true;
        }
        recovery::verify_submission(state, &candidate.id)?;
        lock.save_state(state).map_err(RunError::Store)?;
        Ok(SubmitOutcome::Delivered(WakeupOutcome::Sent))
    }
}
