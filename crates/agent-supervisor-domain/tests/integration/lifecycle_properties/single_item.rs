use std::error::Error;

use agent_supervisor_domain::{
    Forge, PullRequestKey, PullRequestNumber, RepositoryId,
    lifecycle::{
        EscalationQuestion, EscalationReason, EscalationResolution, IntentionKind, LifecycleError,
        ObsolescenceProof, ReconcileContext, WorkItemCommand, WorkItemLifecycle, reconcile,
    },
};

use super::{
    fixtures::{Rng, make_intention, open_pr, other_forge, text, ts, work_item},
    invariants::assert_step_invariants,
    sim::SimItem,
};

const SINGLE_ITEM_SEEDS: u64 = 256;
const SINGLE_ITEM_STEPS: usize = 40;

#[derive(Default)]
struct CoverageStats {
    starts: usize,
    resumes: usize,
    confirms: usize,
    cleanups: usize,
    probes: usize,
    escalations: usize,
    obsolete_resolutions: usize,
    suspends: usize,
    reopens: usize,
}

impl CoverageStats {
    const fn record_command(&mut self, cmd: &WorkItemCommand) {
        match cmd {
            WorkItemCommand::StartSession => self.starts += 1,
            WorkItemCommand::ResumeSession => self.resumes += 1,
            WorkItemCommand::ConfirmSessionCompletion { .. } => self.confirms += 1,
            WorkItemCommand::CleanupWorkspace { .. } => self.cleanups += 1,
            WorkItemCommand::ProbeUncertainIntention { .. } => self.probes += 1,
            WorkItemCommand::EscalateToHuman { .. } => self.escalations += 1,
            WorkItemCommand::ResolveObsoleteEscalation { .. } => self.obsolete_resolutions += 1,
            WorkItemCommand::Suspend { .. } => self.suspends += 1,
            WorkItemCommand::NoOp { .. }
            | WorkItemCommand::AwaitHuman { .. }
            | WorkItemCommand::DispatchPendingIntention { .. } => {}
        }
    }

    fn assert_all_transitions_reached(&self) {
        assert!(self.starts > 0, "expected StartSession coverage");
        assert!(self.resumes > 0, "expected ResumeSession coverage");
        assert!(
            self.confirms > 0,
            "expected ConfirmSessionCompletion coverage"
        );
        assert!(self.cleanups > 0, "expected CleanupWorkspace coverage");
        assert!(self.probes > 0, "expected ProbeUncertainIntention coverage");
        assert!(self.escalations > 0, "expected Escalation coverage");
        assert!(
            self.obsolete_resolutions > 0,
            "expected ResolveObsoleteEscalation coverage"
        );
        assert!(self.suspends > 0, "expected Suspend coverage");
        assert!(self.reopens > 0, "expected epoch reopen coverage");
    }
}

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
