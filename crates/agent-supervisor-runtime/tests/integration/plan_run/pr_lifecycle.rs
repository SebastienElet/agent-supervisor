use super::*;

const GITHUB_COMPLETE_FIXTURE: &str =
    include_str!("../../../../../tests/fixtures/github_graphql_complete.json");
use agent_supervisor_domain::{EventId, NonEmptyText};
use agent_supervisor_store::planning::Reservation;
use agent_supervisor_store::store::{DecisionId, DecisionKind, DecisionRecord, DecisionStatus};

#[test]
fn obsolete_pr_alerts_release_repository_and_pass_capacity_immediately()
-> Result<(), Box<dyn Error>> {
    for pr_state in ["absent", "CLOSED", "MERGED"] {
        for sent in [false, true] {
            let mut h = Harness::new()?;
            h.policies.planning.caps.active_agents = 1;
            h.policies.planning.caps.open_tasks = 1;
            let source = Source::new();
            let dispatcher = Dispatcher {
                store: &h.store,
                calls: Cell::new(0),
                outcome: Some(WakeupOutcome::Sent),
            };
            h.pass(0, &source, &dispatcher)?;
            let mut state = h.store.load_state()?.ok_or("state")?;
            let id = DecisionId::parse("old-blocked-pr")?;
            let at = Timestamp::parse("2026-12-15T13:00:00Z")?;
            let repository = state
                .planning()
                .reservations
                .values()
                .next()
                .map(|r| r.repository.clone())
                .or_else(|| h.policies.planning.repositories.keys().next().cloned())
                .ok_or("repository")?;
            let event: EventId =
                format!("github:{repository}#98:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                    .parse()?;
            state.insert_pending_decision(DecisionRecord::new_pending(
                id.clone(),
                DecisionKind::parse("declared_blocked")?,
                vec![event],
                NonEmptyText::parse("Old blocked PR")?,
                at.clone(),
            )?)?;
            if sent {
                state.mark_decision_sent(&id, at.clone())?;
            }
            let work = format!("pr:github:{repository}#98");
            state.planning_mut().reservations.insert(
                work.clone(),
                Reservation {
                    delivery: ReservationDelivery::Dispatched,
                    candidate_id: id.to_string(),
                    work_id: work.clone(),
                    repository,
                    reserved_at: at,
                    active: true,
                },
            );
            state.planning_mut().executions.insert(
                work.clone(),
                agent_supervisor_runtime::run::dispatch::Execution {
                    profile: None,
                    decision_id: id.to_string(),
                    workflow: "pull_request".into(),
                    step: "review".into(),
                    terminal_id: "old-session".into(),
                    before_seq: 0,
                    before_completion: None,
                    submitted: true,
                    verified: false,
                    expects_pr: false,
                    completion: None,
                },
            );
            let RunLockAcquisition::Acquired(lock) = h.store.try_acquire_run_lock()? else {
                return Err("lock busy".into());
            };
            lock.save_state(&state)?;
            lock.release()?;
            if pr_state != "absent" {
                let fixture: Value = serde_json::from_str(GITHUB_COMPLETE_FIXTURE)?;
                let mut pr = fixture
                    .pointer("/data/r0/pullRequests/nodes/0")
                    .ok_or("pr")?
                    .clone();
                *pr.get_mut("number").ok_or("number")? = json!(98);
                *pr.get_mut("state").ok_or("state")? = json!(pr_state);
                *source
                    .body
                    .borrow_mut()
                    .pointer_mut("/data/r0/pullRequests/nodes")
                    .ok_or("nodes")? = json!([pr]);
            }
            let report = h.pass(2, &source, &dispatcher)?;
            assert_eq!(report.counters.wakeups, 1, "sent={sent}: {report:?}");
            assert_eq!(report.obsoleted_decisions, vec![id.clone()]);
            assert_eq!(report.sent_decisions.len(), 1);
            assert_ne!(report.sent_decisions.first(), Some(&id));
            assert_eq!(dispatcher.calls.get(), 1);
            let state = h.store.load_state()?.ok_or("state")?;
            assert_eq!(
                state.historical_decision(&id).map(DecisionRecord::status),
                Some(DecisionStatus::Obsolete)
            );
            assert!(!state.planning().reservations.contains_key(&work));
            assert!(!state.planning().executions.contains_key(&work));
            assert_eq!(report.plan.ok_or("plan")?.capacity.active.used, 0);
        }
    }
    Ok(())
}
