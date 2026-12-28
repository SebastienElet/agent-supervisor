mod fixtures;
mod invariants;
mod sim;

use std::error::Error;

use agent_supervisor_domain::{
    AgentStatus, Forge, HerdrId, PullRequestKey, PullRequestNumber, RepositoryId,
    lifecycle::{
        BatchBudget, BatchWorkItem, EscalationQuestion, EscalationReason, EscalationResolution,
        IntentionKind, LifecycleError, NoOpReason, Observation, ObservedCheckout,
        ObservedPullRequest, ObservedSession, ObsolescenceProof, PublishedPullRequest,
        PullRequestLifecycle, ReconcileContext, SessionLifecycle, WorkItemCommand, WorkItemEpoch,
        WorkItemLifecycle, WorkItemOutcome, reconcile, reconcile_batch,
    },
};

use fixtures::{Rng, make_intention, open_pr, other_forge, ready_obs, sha, text, ts, work_item};
use invariants::{assert_step_invariants, is_eligible_for_batch_start};
use sim::{CoverageStats, SimItem};

const SINGLE_ITEM_SEEDS: u64 = 256;
const SINGLE_ITEM_STEPS: usize = 40;
const BATCH_SEEDS: u64 = 128;
const BATCH_STEPS: usize = 24;
const BATCH_ITEMS: usize = 5;

#[test]
fn multi_seed_single_item_state_machine_preserves_all_invariants() -> Result<(), Box<dyn Error>> {
    let mut coverage = CoverageStats::default();
    for seed in 0..SINGLE_ITEM_SEEDS {
        let mut rng = Rng::new(seed);
        let forge = if rng.chance(1, 2) {
            Forge::Github
        } else {
            Forge::Bitbucket
        };
        let mut sim = SimItem::new(work_item(forge, "acme/service", "ISSUE-303", 1)?);
        let mut now_secs = 0_u64;
        for step in 0..SINGLE_ITEM_STEPS {
            now_secs += match rng.next_mod(5) {
                0 => 0,
                1 => 30,
                2 => 120,
                3 => 300,
                _ => 600,
            };
            let obs = sim.gen_observations(&mut rng, now_secs)?;
            let ctx = ReconcileContext {
                now: ts(now_secs)?,
                has_capacity: rng.chance(4, 5),
                completion_confirm_secs: if rng.chance(1, 2) { 300 } else { 60 },
            };
            let cmd = reconcile(&sim.lifecycle, &obs, &ctx);
            coverage.record_command(&cmd);
            assert_step_invariants(seed, step, &sim.lifecycle, &obs, &cmd);
            sim.apply_command(&mut rng, &cmd, &obs, now_secs)?;
            if sim.maybe_reopen(&mut rng)? {
                coverage.reopens += 1;
            }
            if step % 10 == 0 {
                let encoded = serde_json::to_string(&sim.lifecycle)?;
                let decoded: WorkItemLifecycle = serde_json::from_str(&encoded)?;
                assert_eq!(decoded, sim.lifecycle);
            }
        }
    }
    coverage.assert_all_transitions_reached();
    Ok(())
}

fn verify_batch_pass(
    seed: u64,
    step: usize,
    rng: &mut Rng,
    items: &mut [SimItem],
    now_secs: u64,
) -> Result<(), Box<dyn Error>> {
    let mut obs_list = Vec::with_capacity(items.len());
    let mut err_mask = Vec::with_capacity(items.len());
    for sim in items.iter_mut() {
        obs_list.push(sim.gen_observations(rng, now_secs)?);
        err_mask.push(rng.chance(1, 10));
    }
    let batch_items: Vec<BatchWorkItem<'_>> = items
        .iter()
        .zip(obs_list.iter())
        .zip(err_mask.iter())
        .map(|((sim, obs), is_err)| BatchWorkItem {
            lifecycle: &sim.lifecycle,
            observations: if *is_err {
                Err(LifecycleError::NoActiveIntention)
            } else {
                Ok(obs)
            },
        })
        .collect();
    let budget = BatchBudget {
        active_limit: rng.next_usize(5),
        new_starts_per_pass: rng.next_usize(4),
        now: ts(now_secs)?,
        completion_confirm_secs: 300,
    };
    let used_slots = items
        .iter()
        .filter(|sim| sim.lifecycle.consumes_capacity())
        .count();
    let outcomes = reconcile_batch(&batch_items, &budget);
    assert_eq!(outcomes.len(), items.len());

    let mut rem_active = budget.active_limit.saturating_sub(used_slots);
    let mut rem_starts = budget.new_starts_per_pass;
    let mut starts_emitted = 0_usize;

    for ((sim, obs), outcome) in items.iter_mut().zip(obs_list.iter()).zip(outcomes.iter()) {
        match outcome {
            WorkItemOutcome::Failed { work_item_id, .. } => {
                assert_eq!(work_item_id, sim.lifecycle.id());
            }
            WorkItemOutcome::Reconciled {
                work_item_id,
                command,
            } => {
                assert_eq!(work_item_id, sim.lifecycle.id());
                assert_step_invariants(seed, step, &sim.lifecycle, obs, command);
                if is_eligible_for_batch_start(&sim.lifecycle, obs) {
                    if rem_active > 0 && rem_starts > 0 {
                        assert!(matches!(
                            command,
                            WorkItemCommand::StartSession | WorkItemCommand::ResumeSession
                        ));
                    } else {
                        assert_eq!(
                            *command,
                            WorkItemCommand::NoOp {
                                reason: NoOpReason::CapacityExhausted,
                            }
                        );
                    }
                }
                if command.consumes_start_budget() {
                    starts_emitted += 1;
                    assert!(rem_active > 0 && rem_starts > 0);
                    rem_active -= 1;
                    rem_starts -= 1;
                }
                sim.apply_command(rng, command, obs, now_secs)?;
                let _ = sim.maybe_reopen(rng)?;
            }
        }
    }
    assert!(starts_emitted <= budget.new_starts_per_pass);
    assert!(used_slots + starts_emitted <= budget.active_limit.max(used_slots));
    Ok(())
}

#[test]
fn multi_seed_batch_reconciliation_enforces_budget_and_no_silent_starvation()
-> Result<(), Box<dyn Error>> {
    for seed in 0..BATCH_SEEDS {
        let mut rng = Rng::new(seed ^ 0xa5a5_5a5a_f0f0_0f0f);
        let mut items = Vec::with_capacity(BATCH_ITEMS);
        for idx in 0..BATCH_ITEMS {
            let forge = if idx % 2 == 0 {
                Forge::Github
            } else {
                Forge::Bitbucket
            };
            items.push(SimItem::new(work_item(
                forge,
                "acme/batch",
                &format!("B-{idx}"),
                1,
            )?));
        }
        let mut now_secs = 0_u64;
        for step in 0..BATCH_STEPS {
            now_secs += if rng.chance(1, 2) { 90 } else { 310 };
            verify_batch_pass(seed, step, &mut rng, &mut items, now_secs)?;
        }
    }
    Ok(())
}

#[test]
fn multi_seed_negative_identity_and_fencing_guards_reject_invalid_mutations()
-> Result<(), Box<dyn Error>> {
    for seed in 0..128_u64 {
        let mut rng = Rng::new(seed ^ 0x5151_5151_dead_beef);
        let forge = match rng.next_mod(3) {
            0 => Forge::Github,
            1 => Forge::Bitbucket,
            _ => Forge::Gitlab,
        };
        let epoch_val = 1 + rng.next_mod(4);
        let id = work_item(forge, "acme/core", "T-99", epoch_val)?;
        let mut lifecycle = WorkItemLifecycle::new(id.clone());

        let wrong_repo = open_pr(forge, "other/core", 5, id.epoch(), false, 'a')?.to_lifecycle();
        assert!(matches!(
            lifecycle.set_pull_request(wrong_repo),
            Err(LifecycleError::RepositoryMismatch { .. })
        ));
        let wrong_forge =
            open_pr(other_forge(forge), "acme/core", 6, id.epoch(), false, 'b')?.to_lifecycle();
        assert!(matches!(
            lifecycle.set_pull_request(wrong_forge),
            Err(LifecycleError::RepositoryMismatch { .. })
        ));
        let wrong_epoch =
            open_pr(forge, "acme/core", 7, id.epoch().next()?, false, 'c')?.to_lifecycle();
        assert!(matches!(
            lifecycle.set_pull_request(wrong_epoch),
            Err(LifecycleError::EpochMismatch { .. })
        ));

        lifecycle.escalate_to_human(
            EscalationReason::PolicyRequired {
                detail: text("policy")?,
            },
            EscalationQuestion::Custom(text("approve?")?),
            ts(10)?,
        );
        let wrong_proof = EscalationResolution::ProvenObsolete {
            proof: ObsolescenceProof::PullRequestMergedInEpoch {
                pr: PullRequestKey::new(
                    other_forge(forge),
                    RepositoryId::parse("acme/core")?,
                    PullRequestNumber::new(8)?,
                ),
            },
            verified_at: ts(20)?,
        };
        assert!(matches!(
            lifecycle.resolve_human_escalation(&wrong_proof),
            Err(LifecycleError::RepositoryMismatch { .. })
        ));
        assert!(lifecycle.human_escalation().is_awaiting_human());

        let token_num = 2 + rng.next_mod(20);
        let (tok, intent) = make_intention(&id, IntentionKind::StartSession, 1, token_num, 30)?;
        lifecycle.register_intention(intent)?;
        assert!(matches!(
            lifecycle.clear_confirmed_intention(tok),
            Err(LifecycleError::IntentionAlreadyInFlight { .. })
        ));
        lifecycle.mark_intention_dispatched(tok, ts(31)?)?;
        lifecycle.confirm_intention(tok, ts(32)?)?;
        lifecycle.clear_confirmed_intention(tok)?;
        let (_, stale) = make_intention(&id, IntentionKind::ResumeSession, 2, token_num, 33)?;
        assert!(matches!(
            lifecycle.register_intention(stale),
            Err(LifecycleError::StaleFencingToken { .. })
        ));
    }
    Ok(())
}

// Reproduces real defect in lifecycle::reconcile::check_active_intention: a Pending intention
// short-circuits before re-checking AgentStatus::Unknown, published PR, DirtyUnpublishedWork,
// AwaitingHuman escalation, and BatchBudget capacity.
#[test]
#[ignore = "real defect in lifecycle::reconcile: Pending intention bypasses guards and BatchBudget"]
fn counterexample_pending_intention_bypasses_guards_and_budget() -> Result<(), Box<dyn Error>> {
    let id_a = work_item(Forge::Github, "acme/svc", "1", 1)?;
    let id_b = work_item(Forge::Github, "acme/svc", "2", 1)?;
    let mut item_a = WorkItemLifecycle::new(id_a.clone());
    let mut item_b = WorkItemLifecycle::new(id_b.clone());
    let (_, intent_a) = make_intention(&id_a, IntentionKind::StartSession, 1, 1, 0)?;
    let (_, intent_b) = make_intention(&id_b, IntentionKind::StartSession, 1, 1, 0)?;
    item_a.register_intention(intent_a)?;
    item_b.register_intention(intent_b)?;

    let ctx = ReconcileContext {
        now: ts(10)?,
        has_capacity: true,
        completion_confirm_secs: 300,
    };
    let mut violations = Vec::new();

    let mut obs_unknown = ready_obs(10)?;
    obs_unknown.session = Observation::fresh(
        ObservedSession::Live {
            terminal_id: HerdrId::parse("term-1")?,
            session_id: None,
            status: AgentStatus::Unknown,
            completion_seq: None,
        },
        ts(10)?,
    );
    if !reconcile(&item_a, &obs_unknown, &ctx).is_suspended() {
        violations.push("Pending dispatched despite AgentStatus::Unknown");
    }

    let mut obs_pr = ready_obs(10)?;
    obs_pr.pull_request = Observation::fresh(
        ObservedPullRequest::Present(open_pr(
            Forge::Github,
            "acme/svc",
            7,
            WorkItemEpoch::new(1)?,
            false,
            'a',
        )?),
        ts(10)?,
    );
    if reconcile(&item_a, &obs_pr, &ctx).has_external_effect() {
        violations.push("Pending StartSession dispatched despite published PR");
    }

    let mut obs_dirty = ready_obs(10)?;
    obs_dirty.checkout = Observation::fresh(
        ObservedCheckout::DirtyUnpublishedWork {
            branch: text("issue-1")?,
        },
        ts(10)?,
    );
    if reconcile(&item_a, &obs_dirty, &ctx).has_external_effect() {
        violations.push("Pending dispatched despite DirtyUnpublishedWork checkout");
    }

    let mut escalated = item_a.clone();
    escalated.escalate_to_human(
        EscalationReason::PolicyRequired {
            detail: text("approval needed")?,
        },
        EscalationQuestion::Custom(text("Approve?")?),
        ts(5)?,
    );
    if reconcile(&escalated, &ready_obs(10)?, &ctx).has_external_effect() {
        violations.push("Pending dispatched despite AwaitingHuman escalation");
    }

    let ready = ready_obs(10)?;
    let outcomes = reconcile_batch(
        &[
            BatchWorkItem {
                lifecycle: &item_a,
                observations: Ok(&ready),
            },
            BatchWorkItem {
                lifecycle: &item_b,
                observations: Ok(&ready),
            },
        ],
        &BatchBudget {
            active_limit: 1,
            new_starts_per_pass: 1,
            now: ts(10)?,
            completion_confirm_secs: 300,
        },
    );
    let starts = outcomes
        .iter()
        .filter(|outcome| {
            matches!(
                outcome,
                WorkItemOutcome::Reconciled { command, .. } if command.consumes_start_budget()
            )
        })
        .count();
    if starts > 1 {
        violations.push("Pending StartSession batch exceeded BatchBudget");
    }

    assert!(violations.is_empty(), "reconcile defects: {violations:?}");
    Ok(())
}

// Reproduces real defect in lifecycle::reconcile::check_session_state +
// check_pull_request_and_cleanup: CompletionConfirmed emits CleanupWorkspace even when a different
// live terminal is Working or the live terminal lacks a matching completion_seq.
#[test]
#[ignore = "real defect in lifecycle::reconcile: CompletionConfirmed ignores mismatched live terminal/seq"]
fn counterexample_completion_confirmed_cleans_up_on_mismatched_live_session()
-> Result<(), Box<dyn Error>> {
    let id = work_item(Forge::Github, "acme/svc", "308", 1)?;
    let mut item = WorkItemLifecycle::new(id.clone());
    let pr = PublishedPullRequest::for_work_item(&id, PullRequestNumber::new(11)?, sha('a')?, None);
    item.set_pull_request(PullRequestLifecycle::Open {
        pr,
        is_draft: false,
    })?;
    item.set_session(SessionLifecycle::CompletionConfirmed {
        terminal_id: HerdrId::parse("term-1")?,
        completion_seq: 4,
        confirmed_at: ts(10)?,
    });
    let ctx = ReconcileContext {
        now: ts(20)?,
        has_capacity: true,
        completion_confirm_secs: 300,
    };
    let mut violations = Vec::new();

    let mut obs_other_working = ready_obs(20)?;
    obs_other_working.session = Observation::fresh(
        ObservedSession::Live {
            terminal_id: HerdrId::parse("term-2")?,
            session_id: None,
            status: AgentStatus::Working,
            completion_seq: None,
        },
        ts(20)?,
    );
    if matches!(
        reconcile(&item, &obs_other_working, &ctx),
        WorkItemCommand::CleanupWorkspace { .. }
    ) {
        violations.push("CleanupWorkspace emitted while different terminal is Working");
    }

    let mut obs_missing_seq = ready_obs(20)?;
    obs_missing_seq.session = Observation::fresh(
        ObservedSession::Live {
            terminal_id: HerdrId::parse("term-1")?,
            session_id: None,
            status: AgentStatus::Idle,
            completion_seq: None,
        },
        ts(20)?,
    );
    if matches!(
        reconcile(&item, &obs_missing_seq, &ctx),
        WorkItemCommand::CleanupWorkspace { .. }
    ) {
        violations.push("CleanupWorkspace emitted when live completion_seq is None");
    }

    assert!(violations.is_empty(), "reconcile defects: {violations:?}");
    Ok(())
}
