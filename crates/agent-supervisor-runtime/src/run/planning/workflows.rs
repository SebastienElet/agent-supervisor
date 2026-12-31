use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_config::Action;
use agent_supervisor_domain::{AdapterId, Timestamp};
use agent_supervisor_planning::{
    CandidateKind, HandledGuard, NonLaunchingAction, NonLaunchingStep, Readiness,
    record_handled_guard,
};
use agent_supervisor_process::{herdr::HerdrSnapshot, route::RouteDecision};
use agent_supervisor_store::store::{DecisionStatus, MachineState, StatePaths};

use crate::{
    plan::{Plan, PlanPolicy, PlanSnapshot, plan_with_guards},
    run::{
        DegradedScopes, KIND_FINISHED_WITHOUT_PR, KIND_TICKET_COMMENT, KIND_TICKET_UPDATE,
        RunError, evaluate::KIND_ISSUE_START,
    },
};

use super::{
    decision_candidate,
    guards::{
        collect_ignored_tickets, decision_status_handled_guard,
        finished_without_pr_matches_current_tickets, handled_ticket_revision_guard,
        record_state_handled_guards,
    },
    resolve_profile_route, resolved_snapshot,
};

pub(in crate::run) fn evaluate(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    route: &RouteDecision,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
    policy: &PlanPolicy,
    now: &Timestamp,
    paths: &StatePaths,
) -> Result<Plan, RunError> {
    let snapshot = resolved_snapshot(state, herdr, route, refreshed, policy);
    evaluate_snapshot(state, herdr, policy, now, paths, &snapshot)
}

pub(in crate::run) fn evaluate_snapshot(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
    now: &Timestamp,
    _paths: &StatePaths,
    snapshot: &PlanSnapshot,
) -> Result<Plan, RunError> {
    let mut planning = state.planning().clone();
    let mut handled_guards = BTreeMap::new();
    record_state_handled_guards(
        state,
        policy,
        &mut planning.handled_events,
        &mut handled_guards,
    );
    planning.wakeups = crate::run::extract_wakeup_timestamps(state)?;
    for decision in state.decisions() {
        let Some(candidate) = decision_candidate(decision, state, herdr) else {
            continue;
        };
        if decision.kind().as_str() == KIND_FINISHED_WITHOUT_PR && decision.status().is_active() {
            if finished_without_pr_matches_current_tickets(state, decision) {
                let key = format!("issue:{}", candidate.work_id);
                planning.handled_events.insert(key.clone());
                record_handled_guard(&mut handled_guards, key, HandledGuard::FinishedWithoutPr);
                planning.handled_events.insert(decision.id().to_string());
                record_handled_guard(
                    &mut handled_guards,
                    decision.id().to_string(),
                    HandledGuard::FinishedWithoutPr,
                );
            }
            continue;
        }
        if let Some(guard) = decision_status_handled_guard(decision.status()) {
            let key = format!("issue:{}", candidate.work_id);
            planning.handled_events.insert(key.clone());
            record_handled_guard(&mut handled_guards, key, guard);
        } else if decision.status() == DecisionStatus::Pending
            && matches!(
                decision.kind().as_str(),
                KIND_ISSUE_START | KIND_TICKET_UPDATE
            )
            && crate::run::personal::has_handled_ticket_revision(state, decision.event_ids())
        {
            let guard = handled_ticket_revision_guard(state, &candidate.work_id, policy);
            let key = decision.id().to_string();
            planning.handled_events.insert(key.clone());
            record_handled_guard(&mut handled_guards, key, guard);
        }
    }
    plan_with_guards(snapshot, policy, &planning, &handled_guards, now)
}

pub(super) fn resolve_candidate_workflows(
    snapshot: &mut PlanSnapshot,
    state: &MachineState,
    route: &RouteDecision,
    policy: &PlanPolicy,
) {
    let mut pending_comment_work = BTreeSet::new();
    let mut excluded_candidates = BTreeSet::new();
    for candidate in &mut snapshot.candidates {
        if candidate.kind == CandidateKind::Cleanup {
            continue;
        }
        let Some(resolution) = policy
            .candidate_repository(candidate)
            .and_then(|repo| policy.workflow_resolutions.get(repo))
        else {
            continue;
        };
        let decision = state
            .decisions()
            .iter()
            .find(|decision| decision.id().as_str() == candidate.id);
        match crate::run::dispatch::planning_pr_scope(
            &resolution.resolved,
            candidate.kind,
            Some(&candidate.id),
            decision,
            state,
        ) {
            crate::run::dispatch::PrScopeOutcome::Allowed => {}
            crate::run::dispatch::PrScopeOutcome::ExcludedByPolicy(_) => {
                excluded_candidates.insert(candidate.id.clone());
                continue;
            }
            crate::run::dispatch::PrScopeOutcome::Unavailable => {
                candidate.available = false;
            }
        }
        match crate::run::dispatch::resolved_step_for_candidate(
            resolution, candidate, decision, state,
        ) {
            Ok(resolved) => {
                if candidate.kind == CandidateKind::Resume
                    && decision
                        .is_some_and(|decision| decision.kind().as_str() == KIND_TICKET_COMMENT)
                {
                    pending_comment_work.insert(candidate.work_id.clone());
                }
                candidate.step_score = Some(resolved.priority);
                match resolved.action {
                    Some(Action::Wait) => {
                        snapshot.non_launching_steps.insert(
                            candidate.id.clone(),
                            NonLaunchingStep {
                                action: NonLaunchingAction::Wait,
                                workflow: resolved.workflow,
                                step: resolved.step,
                            },
                        );
                    }
                    Some(Action::Human) => {
                        snapshot.non_launching_steps.insert(
                            candidate.id.clone(),
                            NonLaunchingStep {
                                action: NonLaunchingAction::Human,
                                workflow: resolved.workflow,
                                step: resolved.step,
                            },
                        );
                    }
                    Some(Action::Agent) | None => {
                        if let Some(selection) = resolved.profile_selection {
                            snapshot.profile_routes.insert(
                                candidate.id.clone(),
                                resolve_profile_route(route, selection, policy),
                            );
                        }
                    }
                }
            }
            Err(event) => {
                snapshot
                    .unresolved_workflow_events
                    .insert(candidate.id.clone(), event.to_owned());
            }
        }
    }
    if !excluded_candidates.is_empty() {
        snapshot
            .candidates
            .retain(|candidate| !excluded_candidates.contains(&candidate.id));
        snapshot
            .review_yield_details
            .retain(|id, _| !excluded_candidates.contains(id));
    }
    for candidate in &mut snapshot.candidates {
        if candidate.is_ticket_start() && pending_comment_work.contains(&candidate.work_id) {
            candidate.readiness = Readiness::Blocked;
        }
    }
}

pub(in crate::run) fn refresh_ignored(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    paths: &StatePaths,
) -> Result<(), RunError> {
    let ignored = crate::control::ignored(paths).map_err(RunError::Store)?;
    let mut work = collect_ignored_tickets(state, &ignored);
    for decision in state.decisions().iter().chain(state.history()) {
        if decision
            .event_ids()
            .iter()
            .any(|event| ignored.contains(&crate::control::work_key(event)))
            && let Some(candidate) = decision_candidate(decision, state, herdr)
        {
            work.insert(candidate.work_id);
        }
    }
    state.planning_mut().ignored_work = work;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        error::Error,
        fs,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    use agent_supervisor_domain::{NonEmptyText, RepositoryId};
    use agent_supervisor_planning::{
        Candidate, CandidateKind, HandledGuard, Priority, Readiness, Reason, RepositoryPolicy,
        RepositoryRule, StepTrigger,
    };
    use agent_supervisor_store::store::{
        DecisionId, DecisionKind, DecisionRecord, RunMode, StatePaths, StateStore,
    };

    use crate::{
        control,
        plan::{PlanPolicy, PlanSnapshot},
        run::{KIND_CI_FAILURE, KIND_TICKET_UPDATE, evaluate::KIND_ISSUE_START},
    };

    use super::{
        super::guards::tests::{
            complete_decision, empty_herdr, make_pr, make_state, make_ticket, ts,
        },
        evaluate_snapshot, refresh_ignored,
    };

    fn policy() -> Result<PlanPolicy, Box<dyn Error>> {
        let mut policy = PlanPolicy::default();
        policy.repositories.insert(
            RepositoryId::parse("acme/service")?,
            RepositoryRule {
                policy: RepositoryPolicy::Assigned,
                user: Some("work-bot".to_owned()),
                active_cap: None,
            },
        );
        Ok(policy)
    }

    fn issue_candidate(id: &str, at: &str) -> Result<Candidate, Box<dyn Error>> {
        Ok(Candidate {
            id: id.to_owned(),
            work_id: "acme/service#7".to_owned(),
            repository: Some(RepositoryId::parse("acme/service")?),
            human_request: None,
            trigger: StepTrigger::IssueStart,
            readiness: Readiness::Ready,
            step_score: None,
            kind: CandidateKind::Issue,
            issue: true,
            resume_authorized: false,
            priority: Priority::P2,
            queued_at: ts(at)?,
            author: Some("work-bot".to_owned()),
            assignees: vec!["work-bot".to_owned()],
            labels: Vec::new(),
            open: true,
            linked_pr: false,
            active_session: false,
            metadata_complete: true,
            dependencies: Vec::new(),
            available: true,
        })
    }

    #[test]
    fn evaluate_snapshot_records_pending_decision_id_and_issue_guards() -> Result<(), Box<dyn Error>>
    {
        let at = "2026-12-16T11:00:00Z";
        let policy = policy()?;
        let herdr = empty_herdr()?;
        let cases = [
            (false, KIND_ISSUE_START, HandledGuard::PersistedEvent),
            (true, KIND_TICKET_UPDATE, HandledGuard::MergedPr),
        ];

        for (has_open_pr, pending_kind, expected_guard) in cases {
            let live_ticket = make_ticket("open", has_open_pr, at)?;
            let event = live_ticket.event_id();
            let mut state = make_state(at, vec![live_ticket], Vec::new())?;
            complete_decision(
                &mut state,
                "completed-issue-start",
                KIND_ISSUE_START,
                event.clone(),
                at,
            )?;

            let pending_id = DecisionId::parse("pending-dup-1")?;
            state.insert_pending_decision(DecisionRecord::new_pending(
                pending_id.clone(),
                DecisionKind::parse(pending_kind)?,
                vec![event],
                NonEmptyText::parse("Pending duplicate")?,
                ts(at)?,
            )?)?;

            let snapshot = PlanSnapshot {
                candidates: vec![
                    issue_candidate(pending_id.as_str(), at)?,
                    issue_candidate("issue:acme/service#7", at)?,
                ],
                workload: Vec::new(),
                quota_used_percent: None,
                default_provider_pool: None,
                profile_routes: BTreeMap::new(),
                unresolved_workflow_events: BTreeMap::new(),
                non_launching_steps: BTreeMap::new(),
                review_yield_details: BTreeMap::new(),
            };
            let paths = StatePaths::new(PathBuf::from("/tmp/unused-workflows-test"), RunMode::Live);
            let plan = evaluate_snapshot(&state, &herdr, &policy, &ts(at)?, &paths, &snapshot)?;

            for expected_id in [pending_id.as_str(), "issue:acme/service#7"] {
                let item = plan
                    .items
                    .iter()
                    .find(|item| item.candidate.id == expected_id)
                    .ok_or("missing planned item")?;
                assert_eq!(item.reason, Reason::Handled);
                assert_eq!(item.handled_guard, Some(expected_guard));
            }
        }
        Ok(())
    }

    #[test]
    fn refresh_ignored_retains_work_from_historical_decisions() -> Result<(), Box<dyn Error>> {
        let at = "2026-12-16T11:00:00Z";
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let state_dir = std::env::temp_dir().join(format!(
            "agent-supervisor-workflows-ignored-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&state_dir)?;
        let store = StateStore::new(state_dir.clone(), RunMode::Live);
        let pr = make_pr("open", at)?;
        let pr_event = pr.head_event_id();
        let mut state = make_state(at, Vec::new(), vec![pr])?;
        let history_id = complete_decision(&mut state, "hist-ci-1", KIND_CI_FAILURE, pr_event, at)?;
        assert!(state.decisions().is_empty());
        assert_eq!(state.history().len(), 1);

        let lock = match store.try_acquire_run_lock()? {
            agent_supervisor_store::store::RunLockAcquisition::Acquired(lock) => lock,
            agent_supervisor_store::store::RunLockAcquisition::Busy => return Err("busy".into()),
        };
        lock.save_state(&state)?;
        lock.release()?;

        control::ignore(&store, &history_id)?;
        refresh_ignored(&mut state, &empty_herdr()?, store.paths())?;
        let _ = fs::remove_dir_all(&state_dir);

        assert!(
            state
                .planning()
                .ignored_work
                .contains("pr:github:acme/service#9")
        );
        Ok(())
    }
}
