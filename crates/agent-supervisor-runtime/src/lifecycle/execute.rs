mod finalize;
mod intentions;

use std::collections::BTreeMap;

use agent_supervisor_domain::{
    CoordinatorId, Timestamp,
    lifecycle::{
        BatchBudget, BatchWorkItem, FencingToken, IdempotencyKey, IntentionKind, IntentionState,
        LifecycleError, WorkItemCommand, WorkItemId, WorkItemObservations, WorkItemOutcome,
        reconcile_batch,
    },
};
use agent_supervisor_store::{
    journal::PassJournalEntry,
    lifecycle::{
        CompactionStats, DEFAULT_INTENTION_LEASE_TTL_SECS, IntentionTarget,
        LifecycleRetentionPolicy,
    },
    retention::StoreRetentionPolicy,
    store::{MachineState, PassCommit, RunLock},
};

use crate::run::RunError;

use super::{
    observe::{absorb_observations, default_github_branch},
    ports::{LifecycleExecutionPort, parse_non_empty},
};
use finalize::execute_local_state_command;
use intentions::{dispatch_pending_intention, execute_probe_uncertain, register_and_dispatch};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecyclePassConfig {
    pub owner: CoordinatorId,
    pub active_limit: usize,
    pub new_starts_per_pass: usize,
    pub completion_confirm_secs: u64,
    pub lease_ttl_secs: u64,
    pub retention: LifecycleRetentionPolicy,
}

impl LifecyclePassConfig {
    /// Creates a default lifecycle pass configuration for the given supervisor owner.
    ///
    /// # Errors
    /// Returns [`RunError::Validation`] if `owner` is invalid.
    pub fn with_owner(
        owner: &str,
        active_limit: usize,
        new_starts_per_pass: usize,
        completion_confirm_secs: u64,
    ) -> Result<Self, RunError> {
        Ok(Self {
            owner: CoordinatorId::parse(owner).map_err(RunError::Validation)?,
            active_limit,
            new_starts_per_pass,
            completion_confirm_secs,
            lease_ttl_secs: DEFAULT_INTENTION_LEASE_TTL_SECS,
            retention: LifecycleRetentionPolicy::default(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct BatchItemInput {
    pub work_item_id: WorkItemId,
    pub observations: Result<WorkItemObservations, LifecycleError>,
    pub expected_branch: String,
    pub decision_id: Option<String>,
}

impl BatchItemInput {
    #[must_use]
    pub fn new(
        work_item_id: WorkItemId,
        observations: Result<WorkItemObservations, LifecycleError>,
    ) -> Self {
        let expected_branch = default_github_branch(&work_item_id);
        Self {
            work_item_id,
            observations,
            expected_branch,
            decision_id: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutedItemOutcome {
    Reconciled {
        work_item_id: WorkItemId,
        command: WorkItemCommand,
        intention_key: Option<IdempotencyKey>,
        fencing_token: Option<FencingToken>,
        external_effect_attempted: bool,
    },
    Failed {
        work_item_id: WorkItemId,
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BatchExecutionReport {
    pub outcomes: Vec<ExecutedItemOutcome>,
    pub compaction: CompactionStats,
}

/// Converts any persisted `Dispatched` intention left behind by a crashed run into `Uncertain`
/// and commits that transition before reconciliation so an external probe runs first.
///
/// # Errors
/// Returns [`RunError`] if updating timestamps or persisting state fails.
pub fn recover_crashed_dispatched_intentions(
    lock: &RunLock,
    state: &mut MachineState,
    now: &Timestamp,
) -> Result<usize, RunError> {
    let dispatched: Vec<(WorkItemId, FencingToken)> = state
        .lifecycles()
        .items()
        .values()
        .filter_map(|entry| {
            let intention = entry.lifecycle.active_intention()?;
            matches!(intention.state(), IntentionState::Dispatched { .. })
                .then(|| (entry.lifecycle.id().clone(), intention.fencing_token()))
        })
        .collect();
    if dispatched.is_empty() {
        return Ok(0);
    }
    state.set_updated_at(now.clone()).map_err(RunError::Store)?;
    let reason = parse_non_empty(
        "previous supervisor process ended before confirming dispatched intention",
        "dispatched intention unconfirmed",
    );
    let mut recovered = 0;
    for (id, token) in dispatched {
        if state
            .lifecycles_mut()
            .mark_intention_uncertain(&id, token, reason.clone(), now.clone())
            .is_ok()
        {
            recovered += 1;
        }
    }
    if recovered > 0 {
        lock.save_state(state).map_err(RunError::Store)?;
    }
    Ok(recovered)
}

/// Reconciles and executes a batch of GitHub work items with per-item fault isolation.
///
/// Persists durable `Pending -> Dispatched / Uncertain / Confirmed` outbox transitions, runs
/// external probes on uncertain intentions, and applies explicit bounded compaction.
///
/// # Errors
/// Returns [`RunError`] only on fatal store or clock failures; per-item errors are isolated in
/// [`BatchExecutionReport::outcomes`].
pub fn execute_github_lifecycle_batch(
    lock: &RunLock,
    state: &mut MachineState,
    items: &[BatchItemInput],
    port: &dyn LifecycleExecutionPort,
    config: &LifecyclePassConfig,
    now: &Timestamp,
) -> Result<BatchExecutionReport, RunError> {
    state.set_updated_at(now.clone()).map_err(RunError::Store)?;
    recover_crashed_dispatched_intentions(lock, state, now)?;

    let mut meta_by_id: BTreeMap<WorkItemId, (&str, Option<&str>)> = BTreeMap::new();
    for item in items {
        meta_by_id.insert(
            item.work_item_id.clone(),
            (item.expected_branch.as_str(), item.decision_id.as_deref()),
        );
        let entry = state
            .lifecycles_mut()
            .entry_or_create(item.work_item_id.clone(), now.clone());
        if let Ok(observations) = &item.observations {
            absorb_observations(entry, observations, now);
        }
    }

    let snapshot_lifecycles: Vec<_> = items
        .iter()
        .filter_map(|item| {
            state
                .lifecycles()
                .get(&item.work_item_id)
                .map(|entry| entry.lifecycle.clone())
        })
        .collect();
    let batch_items: Vec<BatchWorkItem<'_>> = items
        .iter()
        .zip(snapshot_lifecycles.iter())
        .map(|(item, lifecycle)| BatchWorkItem {
            lifecycle,
            observations: item.observations.as_ref().map_err(Clone::clone),
        })
        .collect();

    let budget = BatchBudget {
        active_limit: config.active_limit,
        new_starts_per_pass: config.new_starts_per_pass,
        now: now.clone(),
        completion_confirm_secs: config.completion_confirm_secs,
    };
    let planned_outcomes = reconcile_batch(&batch_items, &budget);

    let mut report = BatchExecutionReport {
        outcomes: Vec::with_capacity(planned_outcomes.len()),
        compaction: CompactionStats::default(),
    };
    for outcome in planned_outcomes {
        match outcome {
            WorkItemOutcome::Failed {
                work_item_id,
                error,
            } => {
                report.outcomes.push(ExecutedItemOutcome::Failed {
                    work_item_id,
                    error: error.to_string(),
                });
            }
            WorkItemOutcome::Reconciled {
                work_item_id,
                command,
            } => {
                let (branch, decision_id) =
                    meta_by_id.get(&work_item_id).copied().unwrap_or(("", None));
                let executed = execute_single_command(
                    lock,
                    state,
                    &work_item_id,
                    command,
                    branch,
                    decision_id,
                    port,
                    config,
                    now,
                );
                report.outcomes.push(executed);
            }
        }
    }

    report.compaction = commit_lifecycle_batch(lock, state, &report.outcomes, config, now)?;
    Ok(report)
}

fn commit_lifecycle_batch(
    lock: &RunLock,
    state: &mut MachineState,
    outcomes: &[ExecutedItemOutcome],
    config: &LifecyclePassConfig,
    now: &Timestamp,
) -> Result<CompactionStats, RunError> {
    let retention = StoreRetentionPolicy {
        lifecycle: config.retention,
        ..StoreRetentionPolicy::default()
    };
    let compaction_stats = state.compact(now, &retention);
    let intentions = PassJournalEntry::snapshot_intentions(state.lifecycles());
    let errors: Vec<String> = outcomes
        .iter()
        .filter_map(|outcome| match outcome {
            ExecutedItemOutcome::Failed { error, .. } => Some(error.clone()),
            ExecutedItemOutcome::Reconciled { .. } => None,
        })
        .collect();
    let journal_entry = PassJournalEntry {
        pass_seq: None,
        pass_id: format!("lifecycle-batch:{}:{}", lock.mode(), now.as_str()),
        mode: lock.mode(),
        recorded_at: now.clone(),
        status: "lifecycle_batch".to_owned(),
        state_updated_at: Some(state.updated_at().clone()),
        decisions_created: 0,
        decisions_obsoleted: 0,
        intentions_in_flight: intentions.len(),
        intentions,
        errors,
        compaction: compaction_stats,
    };
    let commit = PassCommit::new()
        .with_state(state)
        .with_journal(journal_entry)
        .with_retention(retention)
        .with_now(now.clone());
    let _ = lock.commit_pass(commit).map_err(RunError::Store)?;
    Ok(CompactionStats {
        items_evicted: compaction_stats.lifecycle_items_evicted,
        outbox_entries_evicted: compaction_stats.outbox_entries_evicted,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "isolates per-work-item command execution with atomic persistence and ports"
)]
fn execute_single_command(
    lock: &RunLock,
    state: &mut MachineState,
    work_item_id: &WorkItemId,
    command: WorkItemCommand,
    branch: &str,
    decision_id: Option<&str>,
    port: &dyn LifecycleExecutionPort,
    config: &LifecyclePassConfig,
    now: &Timestamp,
) -> ExecutedItemOutcome {
    match &command {
        WorkItemCommand::Suspend { .. }
        | WorkItemCommand::NoOp { .. }
        | WorkItemCommand::AwaitHuman { .. } => ExecutedItemOutcome::Reconciled {
            work_item_id: work_item_id.clone(),
            command,
            intention_key: None,
            fencing_token: None,
            external_effect_attempted: false,
        },
        WorkItemCommand::EscalateToHuman { .. }
        | WorkItemCommand::ResolveObsoleteEscalation { .. }
        | WorkItemCommand::ConfirmSessionCompletion { .. } => {
            execute_local_state_command(lock, state, work_item_id, command, decision_id, now)
        }
        WorkItemCommand::StartSession => register_and_dispatch(
            lock,
            state,
            work_item_id,
            command,
            IntentionKind::StartSession,
            branch_target(branch, decision_id, None),
            port,
            config,
            now,
        ),
        WorkItemCommand::ResumeSession => register_and_dispatch(
            lock,
            state,
            work_item_id,
            command,
            IntentionKind::ResumeSession,
            branch_target(branch, decision_id, None),
            port,
            config,
            now,
        ),
        WorkItemCommand::CleanupWorkspace { terminal_id } => register_and_dispatch(
            lock,
            state,
            work_item_id,
            command.clone(),
            IntentionKind::CleanupWorkspace,
            branch_target(branch, decision_id, Some(terminal_id.clone())),
            port,
            config,
            now,
        ),
        WorkItemCommand::DispatchPendingIntention {
            idempotency_key,
            kind,
            fencing_token,
        } => {
            let key = idempotency_key.clone();
            let kind = *kind;
            let token = *fencing_token;
            dispatch_pending_intention(
                lock,
                state,
                work_item_id,
                command,
                key,
                kind,
                token,
                branch,
                port,
                now,
            )
        }
        WorkItemCommand::ProbeUncertainIntention {
            idempotency_key,
            kind,
            fencing_token,
        } => {
            let key = idempotency_key.clone();
            let kind = *kind;
            let token = *fencing_token;
            execute_probe_uncertain(
                lock,
                state,
                work_item_id,
                command,
                key,
                kind,
                token,
                port,
                now,
            )
        }
    }
}

fn branch_target(
    branch: &str,
    decision_id: Option<&str>,
    terminal_id: Option<agent_supervisor_domain::HerdrId>,
) -> IntentionTarget {
    IntentionTarget {
        decision_id: decision_id.map(str::to_owned),
        branch: (!branch.is_empty()).then(|| branch.to_owned()),
        terminal_id,
        pane_id: None,
    }
}
