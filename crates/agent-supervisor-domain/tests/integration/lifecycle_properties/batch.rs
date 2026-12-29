use std::error::Error;

use agent_supervisor_domain::{
    Forge,
    lifecycle::{
        BatchBudget, BatchWorkItem, LifecycleError, NoOpReason, WorkItemCommand, WorkItemOutcome,
        reconcile_batch,
    },
};

use super::{
    fixtures::{Rng, ts, work_item},
    invariants::{assert_step_invariants, is_eligible_for_batch_start},
    sim::SimItem,
};

const BATCH_SEEDS: u64 = 128;
const BATCH_STEPS: usize = 24;
const BATCH_ITEMS: usize = 5;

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
