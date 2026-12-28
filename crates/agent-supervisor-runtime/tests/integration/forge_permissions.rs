use crate::forge_support;
use agent_supervisor_config::Permission;
use agent_supervisor_runtime::review::{Outcome, Progress, advance};
use forge_support::{AgentStub, ForgeStub, Harness, NEXT, SHA, TestResult, target};

#[test]
fn opted_in_review_publishes_approves_and_merges_the_evaluated_commit() -> TestResult {
    let harness = Harness::new()?;
    let config = harness.config(
        "work",
        "acme-corp/service",
        "1001",
        &["publish", "approve", "merge"],
        true,
    )?;
    let forge = ForgeStub::new()?;
    let agent = AgentStub::default();
    let mut progress = Progress::default();
    let result = advance(
        &config,
        &target(),
        &forge,
        &agent,
        &mut progress,
        &mut |_| Ok(()),
    )?;
    assert_eq!(result, Outcome::Done);
    let writes = forge.writes.borrow();
    assert_eq!(
        writes.iter().map(|(p, _)| *p).collect::<Vec<_>>(),
        [Permission::Publish, Permission::Approve, Permission::Merge]
    );
    assert!(writes.iter().all(|(_, v)| v.head.as_str() == SHA));
    Ok(())
}

#[test]
fn generic_grants_and_opt_ins_are_rejected() -> TestResult {
    let harness = Harness::new()?;
    for selector in ["*", "acme-corp/*"] {
        assert!(
            harness
                .config("work", selector, "1001", &["approve", "merge"], false)
                .is_err()
        );
        assert!(harness.config("work", selector, "1001", &[], true).is_err());
    }
    let path = harness.0.join("config.toml");
    harness.config("work", "acme-corp/service", "1001", &["publish"], true)?;
    let unknown = std::fs::read_to_string(&path)?.replace(
        "workflow = \"review-loop\"",
        "workflow = \"missing-workflow\"",
    );
    std::fs::write(&path, unknown)?;
    assert!(agent_supervisor_config::WorkflowConfig::load(&harness.0).is_err());
    Ok(())
}

#[test]
fn missing_opt_in_or_request_never_launches_the_coding_agent() -> TestResult {
    let harness = Harness::new()?;
    let forge = ForgeStub::new()?;
    let agent = AgentStub::default();
    for opt_in in [false, true] {
        let config = harness.config(
            "work",
            "acme-corp/service",
            "1001",
            &["publish", "approve", "merge"],
            opt_in,
        )?;
        forge.current.borrow_mut().requested_reviewers = vec!["work-bot".into(), "2002".into()];
        let result = advance(
            &config,
            &target(),
            &forge,
            &agent,
            &mut Progress::default(),
            &mut |_| Ok(()),
        )?;
        assert_eq!(
            result,
            if opt_in {
                Outcome::WaitingForRequest
            } else {
                Outcome::Disabled
            }
        );
    }
    assert_eq!(agent.calls.get(), 0);
    assert!(forge.writes.borrow().is_empty());
    Ok(())
}

#[test]
fn wrong_account_ids_display_names_and_personal_context_never_approve_or_merge() -> TestResult {
    let harness = Harness::new()?;
    for scenario in [
        "wrong_grant",
        "wrong_authenticated_id",
        "display_name",
        "personal",
        "wrong_forge",
    ] {
        let mut target = target();
        let forge = ForgeStub::new()?;
        let grant = match scenario {
            "wrong_grant" => "1002",
            "display_name" => "work-bot",
            _ => "1001",
        };
        if scenario == "personal" {
            target.context = "personal".into();
        }
        if scenario == "display_name" {
            target.bot = "work-bot".into();
            forge.current.borrow_mut().bot = "work-bot".into();
        }
        if scenario == "wrong_forge" {
            target.forge = agent_supervisor_config::WorkflowForge::Bitbucket;
            target.bot = "{11111111-1111-1111-1111-111111111111}".into();
        }
        if scenario == "wrong_authenticated_id" {
            forge.current.borrow_mut().bot = "1002".into();
        }
        let config = if scenario == "wrong_forge" {
            harness.config_for_forge(
                &target.context,
                "bitbucket",
                "acme-corp/service",
                grant,
                &["publish", "approve", "merge"],
                true,
            )?
        } else {
            harness.config(
                &target.context,
                "acme-corp/service",
                grant,
                &["publish", "approve", "merge"],
                true,
            )?
        };
        let result = advance(
            &config,
            &target,
            &forge,
            &AgentStub::default(),
            &mut Progress::default(),
            &mut |_| Ok(()),
        )?;
        assert_ne!(result, Outcome::Done);
        assert!(
            forge
                .writes
                .borrow()
                .iter()
                .all(|(p, _)| *p == Permission::Publish)
        );
    }
    Ok(())
}

#[test]
fn head_changes_stop_writes_and_force_a_new_evaluation() -> TestResult {
    let harness = Harness::new()?;
    let config = harness.config(
        "work",
        "acme-corp/service",
        "1001",
        &["publish", "approve", "merge"],
        true,
    )?;
    for change_at in [2, 3, 4] {
        let forge = ForgeStub::new()?;
        forge.change_at.set(Some(change_at));
        let agent = AgentStub::default();
        let mut progress = Progress::default();
        assert_eq!(
            advance(
                &config,
                &target(),
                &forge,
                &agent,
                &mut progress,
                &mut |_| Ok(())
            )?,
            Outcome::Reverify
        );
        assert!(
            forge
                .writes
                .borrow()
                .iter()
                .all(|(_, v)| v.head.as_str() == SHA)
        );
        assert!(
            !forge
                .writes
                .borrow()
                .iter()
                .any(|(p, _)| *p == Permission::Merge)
        );
        forge.current.borrow_mut().ci_green = false;
        forge.change_at.set(None);
        assert_eq!(
            advance(
                &config,
                &target(),
                &forge,
                &agent,
                &mut progress,
                &mut |_| Ok(())
            )?,
            Outcome::WaitingForCi
        );
        assert_eq!(agent.calls.get(), 2);
        assert_eq!(
            progress.evaluation.as_ref().map(|v| v.head.as_str()),
            Some(NEXT)
        );
        assert!(
            forge
                .writes
                .borrow()
                .iter()
                .filter(|(_, v)| v.head.as_str() == NEXT)
                .all(|(p, _)| *p == Permission::Publish)
        );
    }
    Ok(())
}

#[test]
fn each_permission_is_independent_and_missing_permissions_wait_for_a_human() -> TestResult {
    let harness = Harness::new()?;
    for (grants, expected) in [
        (vec!["approve", "merge"], vec![]),
        (vec!["publish", "merge"], vec![Permission::Publish]),
        (
            vec!["publish", "approve"],
            vec![Permission::Publish, Permission::Approve],
        ),
    ] {
        let config = harness.config("work", "acme-corp/service", "1001", &grants, true)?;
        let forge = ForgeStub::new()?;
        let outcome = advance(
            &config,
            &target(),
            &forge,
            &AgentStub::default(),
            &mut Progress::default(),
            &mut |_| Ok(()),
        )?;
        assert!(matches!(outcome, Outcome::Human(_)));
        assert_eq!(
            forge
                .writes
                .borrow()
                .iter()
                .map(|(p, _)| *p)
                .collect::<Vec<_>>(),
            expected
        );
    }
    Ok(())
}

#[test]
fn missing_protection_approver_ci_or_forge_permission_prevents_sensitive_writes() -> TestResult {
    let harness = Harness::new()?;
    let config = harness.config(
        "work",
        "acme-corp/service",
        "1001",
        &["publish", "approve", "merge"],
        true,
    )?;
    for scenario in [
        "protection",
        "approver",
        "ci",
        "publish",
        "approve",
        "merge",
        "needs_fix",
    ] {
        let forge = ForgeStub::new()?;
        let agent = AgentStub::default();
        {
            let mut s = forge.current.borrow_mut();
            match scenario {
                "protection" => s.protections_satisfied = false,
                "approver" => s.additional_approver = true,
                "ci" => s.ci_green = false,
                "publish" => s.can_publish = false,
                "approve" => s.can_approve = false,
                "merge" => s.can_merge = false,
                _ => agent.needs_fix.set(true),
            }
        }
        let result = advance(
            &config,
            &target(),
            &forge,
            &agent,
            &mut Progress::default(),
            &mut |_| Ok(()),
        )?;
        assert!(matches!(result, Outcome::Human(_) | Outcome::WaitingForCi));
        assert!(
            !forge
                .writes
                .borrow()
                .iter()
                .any(|(p, _)| *p == Permission::Merge)
        );
        if scenario != "merge" {
            assert!(
                !forge
                    .writes
                    .borrow()
                    .iter()
                    .any(|(p, _)| *p == Permission::Approve)
            );
        }
    }
    Ok(())
}

#[test]
fn unavailable_evidence_and_uncertain_writes_never_retry_mutations() -> TestResult {
    let harness = Harness::new()?;
    let config = harness.config(
        "work",
        "acme-corp/service",
        "1001",
        &["publish", "approve", "merge"],
        true,
    )?;
    let forge = ForgeStub::new()?;
    let agent = AgentStub::default();
    let mut progress = Progress::default();
    forge.fail_read.set(true);
    assert!(matches!(
        advance(
            &config,
            &target(),
            &forge,
            &agent,
            &mut progress,
            &mut |_| Ok(())
        )?,
        Outcome::Human(_)
    ));
    assert!(forge.writes.borrow().is_empty());
    forge.fail_read.set(false);
    forge.fail_write.set(true);
    let mut durable = Progress::default();
    assert!(matches!(
        advance(
            &config,
            &target(),
            &forge,
            &agent,
            &mut progress,
            &mut |p| {
                durable = p.clone();
                Ok(())
            }
        )?,
        Outcome::Human(_)
    ));
    assert!(durable.intent.is_some());
    let recovered: Progress = serde_json::from_str(&serde_json::to_string(&durable)?)?;
    progress = recovered;
    assert!(matches!(
        advance(
            &config,
            &target(),
            &forge,
            &agent,
            &mut progress,
            &mut |_| Ok(())
        )?,
        Outcome::Human(_)
    ));
    assert_eq!(forge.writes.borrow().len(), 1);
    Ok(())
}

#[test]
fn failed_checkpoint_prevents_external_write() -> TestResult {
    let harness = Harness::new()?;
    let config = harness.config(
        "work",
        "acme-corp/service",
        "1001",
        &["publish", "approve", "merge"],
        true,
    )?;
    let forge = ForgeStub::new()?;
    assert!(
        advance(
            &config,
            &target(),
            &forge,
            &AgentStub::default(),
            &mut Progress::default(),
            &mut |_| Err("disk full".into())
        )
        .is_err()
    );
    assert!(forge.writes.borrow().is_empty());
    Ok(())
}

#[test]
fn historical_machine_state_defaults_to_no_forge_progress() -> TestResult {
    use agent_supervisor_domain::Timestamp;
    use agent_supervisor_store::store::{MachineState, RunMode};
    let state = MachineState::empty(RunMode::Live, Timestamp::parse("2026-12-15T14:00:00Z")?);
    let mut historical = serde_json::to_value(state)?;
    historical
        .get_mut("planning")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or("planning")?
        .remove("reviews");
    let decoded: MachineState = serde_json::from_value(historical)?;
    assert!(decoded.planning().reviews.is_empty());
    Ok(())
}

struct LockingCheckAgent {
    store: agent_supervisor_store::store::StateStore,
    target: agent_supervisor_runtime::review::Target,
    now: agent_supervisor_domain::Timestamp,
    run_lock_free: std::cell::Cell<bool>,
    review_lock_busy: std::cell::Cell<bool>,
    concurrent_outcome_in_progress: std::cell::Cell<bool>,
}

impl agent_supervisor_runtime::review::CodingAgent for LockingCheckAgent {
    fn evaluate(
        &self,
        config: &agent_supervisor_config::WorkflowConfig,
        target: &agent_supervisor_runtime::review::Target,
        snapshot: &agent_supervisor_runtime::review::Snapshot,
    ) -> agent_supervisor_runtime::review::Result<agent_supervisor_runtime::review::Evaluation>
    {
        use agent_supervisor_domain::CommitSha;
        use agent_supervisor_runtime::review::{
            Evaluation, ReviewLockAcquisition, advance_unlocked, try_acquire_review_lock,
        };
        use agent_supervisor_store::store::{MachineState, RunLockAcquisition, RunMode};
        use std::time::Duration;

        let review_busy = matches!(
            try_acquire_review_lock(self.store.paths(), &self.target)?,
            ReviewLockAcquisition::Busy
        );
        self.review_lock_busy.set(review_busy);

        let concurrent_forge = ForgeStub::new().map_err(|err| err.to_string())?;
        let concurrent_agent = AgentStub::default();
        let concurrent = advance_unlocked(
            &self.store,
            config,
            target,
            &concurrent_forge,
            &concurrent_agent,
            &self.now,
            Duration::from_millis(50),
        )?;
        self.concurrent_outcome_in_progress
            .set(concurrent == Outcome::InProgress && concurrent_agent.calls.get() == 0);

        if let RunLockAcquisition::Acquired(lock) = self
            .store
            .try_acquire_run_lock()
            .map_err(|err| err.to_string())?
        {
            self.run_lock_free.set(true);
            let mut state = lock
                .load_state()
                .map_err(|err| err.to_string())?
                .unwrap_or_else(|| MachineState::empty(RunMode::Live, self.now.clone()));
            state
                .planning_mut()
                .handled_events
                .insert("concurrent-pass-event".to_owned());
            lock.save_state(&state).map_err(|err| err.to_string())?;
            lock.release().map_err(|err| err.to_string())?;
        }

        Ok(Evaluation {
            head: CommitSha::parse(snapshot.head.as_str()).map_err(|err| err.to_string())?,
            needs_fix: false,
            changes: "Reviewed cleanly".into(),
            tests: "Passed".into(),
            caveats: "None".into(),
        })
    }
}

#[test]
fn advance_unlocked_releases_run_lock_during_evaluation_and_preserves_concurrent_state()
-> TestResult {
    use agent_supervisor_domain::Timestamp;
    use agent_supervisor_runtime::review::advance_unlocked;
    use agent_supervisor_store::store::{RunMode, StateStore};
    use std::{cell::Cell, time::Duration};

    let harness = Harness::new()?;
    let config = harness.config(
        "work",
        "acme-corp/service",
        "1001",
        &["publish", "approve", "merge"],
        true,
    )?;
    let state_dir = harness.0.join("state");
    let store = StateStore::new(&state_dir, RunMode::Live);
    let now = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let forge = ForgeStub::new()?;
    let agent = LockingCheckAgent {
        store: store.clone(),
        target: target(),
        now: now.clone(),
        run_lock_free: Cell::new(false),
        review_lock_busy: Cell::new(false),
        concurrent_outcome_in_progress: Cell::new(false),
    };

    let outcome = advance_unlocked(
        &store,
        &config,
        &target(),
        &forge,
        &agent,
        &now,
        Duration::from_millis(200),
    )?;
    assert_eq!(outcome, Outcome::Done);
    assert!(
        agent.run_lock_free.get(),
        "RunLock must be released before CodingAgent::evaluate runs"
    );
    assert!(
        agent.review_lock_busy.get(),
        "Dedicated per-target review lock must be held during CodingAgent::evaluate"
    );
    assert!(
        agent.concurrent_outcome_in_progress.get(),
        "Concurrent advance_unlocked for the same target must return InProgress without running CodingAgent"
    );

    let persisted = store.load_state()?.ok_or("persisted state")?;
    assert!(
        persisted
            .planning()
            .handled_events
            .contains("concurrent-pass-event"),
        "Concurrent state written while CodingAgent ran must not be clobbered"
    );
    let writes = forge.writes.borrow();
    assert_eq!(
        writes.iter().map(|(p, _)| *p).collect::<Vec<_>>(),
        [Permission::Publish, Permission::Approve, Permission::Merge]
    );
    let _ = std::fs::remove_dir_all(&state_dir);
    Ok(())
}

fn enable_review_yield(
    harness: &Harness,
    mode: &str,
) -> Result<agent_supervisor_config::WorkflowConfig, Box<dyn std::error::Error>> {
    let path = harness.0.join("config.toml");
    let raw = std::fs::read_to_string(&path)?.replace(
        "forge = \"github\"",
        &format!("forge = \"github\"\nreview_yield = \"{mode}\""),
    );
    std::fs::write(&path, raw)?;
    Ok(agent_supervisor_config::WorkflowConfig::load(&harness.0)?)
}

#[test]
fn engine_review_yield_policy_defers_and_withdraws_on_supported_forges() -> TestResult {
    use agent_supervisor_forge::WithdrawReviewOutcome;

    let harness = Harness::new()?;
    harness.config(
        "work",
        "acme-corp/service",
        "1001",
        &["publish", "approve", "merge"],
        true,
    )?;

    let defer_config = enable_review_yield(&harness, "defer")?;
    let forge = ForgeStub::new()?;
    forge.current.borrow_mut().requested_reviewers = vec!["2001".into(), "2002".into()];
    let agent = AgentStub::default();
    let mut progress = Progress::default();
    let defer_outcome = advance(
        &defer_config,
        &target(),
        &forge,
        &agent,
        &mut progress,
        &mut |_| Ok(()),
    )?;
    assert!(matches!(defer_outcome, Outcome::Yielded(ref msg) if msg.contains("2002")));
    assert_eq!(agent.calls.get(), 0);
    assert!(!progress.started);
    assert!(forge.writes.borrow().is_empty());
    assert!(forge.withdrawals.borrow().is_empty());

    harness.config(
        "work",
        "acme-corp/service",
        "1001",
        &["publish", "approve", "merge"],
        true,
    )?;
    let withdraw_config = enable_review_yield(&harness, "withdraw")?;
    let gh_forge = ForgeStub::new()?;
    gh_forge.current.borrow_mut().requested_reviewers = vec!["2001".into(), "2002".into()];
    let gh_agent = AgentStub::default();
    let gh_outcome = advance(
        &withdraw_config,
        &target(),
        &gh_forge,
        &gh_agent,
        &mut Progress::default(),
        &mut |_| Ok(()),
    )?;
    assert!(matches!(gh_outcome, Outcome::Yielded(ref msg) if msg.contains("withdrew")));
    assert_eq!(gh_agent.calls.get(), 0);
    assert_eq!(*gh_forge.withdrawals.borrow(), vec!["work-bot".to_owned()]);
    assert!(gh_forge.writes.borrow().is_empty());

    let bb_forge = ForgeStub::new()?;
    bb_forge
        .withdraw_outcome
        .set(WithdrawReviewOutcome::Unsupported);
    bb_forge.current.borrow_mut().requested_reviewers = vec!["2001".into(), "2002".into()];
    let bb_outcome = advance(
        &withdraw_config,
        &target(),
        &bb_forge,
        &AgentStub::default(),
        &mut Progress::default(),
        &mut |_| Ok(()),
    )?;
    assert!(
        matches!(bb_outcome, Outcome::Yielded(ref msg) if msg.contains("leaving assignment in place"))
    );
    assert!(bb_forge.withdrawals.borrow().is_empty());
    assert!(bb_forge.writes.borrow().is_empty());
    Ok(())
}

#[test]
fn engine_review_yield_pauses_in_flight_overlap_and_preserves_authorization_rules() -> TestResult {
    let harness = Harness::new()?;
    harness.config(
        "work",
        "acme-corp/service",
        "1001",
        &["publish", "approve", "merge"],
        true,
    )?;
    let defer_config = enable_review_yield(&harness, "defer")?;

    let overlap_forge = ForgeStub::new()?;
    *overlap_forge.add_reviewer_at.borrow_mut() = Some((2, "2002".into()));
    let overlap_agent = AgentStub::default();
    let mut overlap_progress = Progress::default();
    let overlap_outcome = advance(
        &defer_config,
        &target(),
        &overlap_forge,
        &overlap_agent,
        &mut overlap_progress,
        &mut |_| Ok(()),
    )?;
    assert!(
        matches!(overlap_outcome, Outcome::Human(ref msg) if msg.contains("Reviewer overlap") && msg.contains("2002")),
        "expected in-flight overlap outcome, got {overlap_outcome:?}"
    );
    assert_eq!(overlap_agent.calls.get(), 1);
    assert!(
        overlap_forge.writes.borrow().is_empty(),
        "in-flight overlap must prevent automated publish/approve/merge writes"
    );

    let retry_outcome = advance(
        &defer_config,
        &target(),
        &overlap_forge,
        &overlap_agent,
        &mut overlap_progress,
        &mut |_| Ok(()),
    )?;
    assert!(matches!(retry_outcome, Outcome::Human(ref msg) if msg.contains("Reviewer overlap")));
    assert_eq!(overlap_agent.calls.get(), 1);
    assert!(overlap_forge.writes.borrow().is_empty());

    let sole_forge = ForgeStub::new()?;
    sole_forge.current.borrow_mut().additional_approver = true;
    let auth_outcome = advance(
        &defer_config,
        &target(),
        &sole_forge,
        &AgentStub::default(),
        &mut Progress::default(),
        &mut |_| Ok(()),
    )?;
    assert!(matches!(auth_outcome, Outcome::Human(_)));
    assert_eq!(
        sole_forge
            .writes
            .borrow()
            .iter()
            .map(|(p, _)| *p)
            .collect::<Vec<_>>(),
        vec![Permission::Publish],
        "existing review and merge authorization rules must remain enforced for sole reviewer"
    );
    Ok(())
}
