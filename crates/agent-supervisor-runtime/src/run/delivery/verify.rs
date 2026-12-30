use std::collections::BTreeMap;

use agent_supervisor_collect::polling::POLL_INTERVAL_CODE;
use agent_supervisor_domain::{
    AdapterResult, ErrorCode, PartialError, PartialErrorScope, Timestamp,
};
use agent_supervisor_planning::{
    Candidate, Reason, StepTrigger,
    budget::{BudgetDeferral, BudgetGate, BudgetPolicy},
    wakeup::WakeupGate,
};
use agent_supervisor_process::{
    herdr::HerdrSnapshot,
    route::{Agent, CodexbarRunner, RouteDecision},
};
use agent_supervisor_store::store::{DecisionRecord, MachineState, StatePaths};

use crate::{
    budget::evaluate_state_budget_gate,
    plan::{Plan, PlanPolicy},
    route::route_for_policy,
    run::{
        DegradedScopes, DispatchResult, DispatchSources, PassInputs, RunError, RunPassOptions,
        debounce, planning,
    },
};

pub(in crate::run) fn delivery_gate(
    state: &MachineState,
    inputs: &PassInputs,
    pending: &[DecisionRecord],
    paths: &StatePaths,
    options: RunPassOptions<'_>,
) -> Result<Option<DispatchResult>, RunError> {
    let has_unmeasured_opt_in = options
        .planning
        .provider_pools
        .values()
        .any(|pool| !pool.requires_measured_quota());
    if pending.is_empty()
        || (inputs.route_decision.agent == Agent::None && !has_unmeasured_opt_in)
        || crate::control::is_paused(paths).map_err(RunError::Store)?
    {
        return Ok(Some(DispatchResult::default()));
    }

    let policy = if pending.iter().any(|decision| {
        planning::decision_candidate(decision, state, &inputs.herdr_snapshot)
            .is_some_and(|candidate| candidate.trigger == StepTrigger::IssueStart)
    }) {
        options.policy.without_debounce()
    } else {
        *options.policy
    };
    Ok(
        match debounce::evaluate_state_wakeup_gate(state, &inputs.now, &policy)? {
            WakeupGate::Allow { .. } => None,
            WakeupGate::Defer(deferral) => Some(DispatchResult {
                wakeup_deferral: Some(deferral),
                ..DispatchResult::default()
            }),
        },
    )
}

pub(in crate::run) fn webhook_budget_deferral(
    state: &MachineState,
    now: &Timestamp,
    codexbar: &dyn CodexbarRunner,
    policy: Option<&BudgetPolicy>,
) -> Result<Option<BudgetDeferral>, RunError> {
    let Some(policy) = policy else {
        return Ok(None);
    };
    match evaluate_state_budget_gate(state, now, codexbar, policy).map_err(RunError::Budget)? {
        BudgetGate::Allow { .. } => Ok(None),
        BudgetGate::Block(deferral) => Ok(Some(deferral)),
    }
}

pub(in crate::run) struct VerifiedDispatch {
    pub plan: Plan,
    pub(super) snapshot: crate::plan::PlanSnapshot,
    pub(super) route: RouteDecision,
    pub(super) adapters: Vec<AdapterResult>,
    pub(super) herdr: HerdrSnapshot,
}

pub(in crate::run) fn verify_dispatch(
    state: &MachineState,
    sources: DispatchSources<'_>,
    policy: &PlanPolicy,
    now: &Timestamp,
    paths: &StatePaths,
    justified_pending: &[DecisionRecord],
    uses_webhook: bool,
) -> Result<VerifiedDispatch, RunError> {
    let fresh_herdr = sources.herdr.read_snapshot().map_err(RunError::Herdr)?;
    let mut verified = state.clone();
    let mut refreshed = BTreeMap::new();
    let mut results = Vec::new();
    for source in sources.adapters {
        let previous = state.adapter(source.adapter_id());
        let collected =
            crate::run::inputs::collect_for_dispatch(*source, state, &fresh_herdr, policy, now)?;
        if collected.adapter() != source.adapter_id() {
            return Err(RunError::AdapterMismatch {
                expected: source.adapter_id(),
                found: collected.adapter(),
            });
        }
        let result = match previous {
            Some(previous) if skipped_only_for_poll_interval(&collected, previous) => {
                previous.clone()
            }
            _ => collected,
        };
        refreshed.insert(
            result.adapter(),
            DegradedScopes::from_adapter_result(&result),
        );
        results.push(result);
    }
    crate::run::pr_links::project(&mut results, Some(state), policy, sources.adapters);
    verified.set_live_adapters(&results);
    crate::run::dispatch::prune_bindings(&mut verified, &fresh_herdr, now)?;
    planning::refresh_ignored(&mut verified, &fresh_herdr, paths)?;
    let route = route_for_policy(sources.codexbar, policy);
    let mut snapshot =
        planning::resolved_snapshot(&verified, &fresh_herdr, &route, &refreshed, policy);
    planning::guard_dispatch(
        &mut snapshot,
        &verified,
        &fresh_herdr,
        sources.herdr,
        justified_pending,
        uses_webhook,
    );
    let planned =
        planning::evaluate_snapshot(&verified, &fresh_herdr, policy, now, paths, &snapshot)?;
    Ok(VerifiedDispatch {
        plan: planned,
        snapshot,
        route,
        adapters: results,
        herdr: fresh_herdr,
    })
}

fn is_poll_interval_error(error: &PartialError) -> bool {
    error.scope() == &PartialErrorScope::Adapter
        && error.code().map(ErrorCode::as_str) == Some(POLL_INTERVAL_CODE)
}

fn skipped_only_for_poll_interval(collected: &AdapterResult, previous: &AdapterResult) -> bool {
    collected
        .partial_errors()
        .iter()
        .any(is_poll_interval_error)
        && collected
            .partial_errors()
            .iter()
            .filter(|error| !is_poll_interval_error(error))
            .all(|error| previous.partial_errors().contains(error))
}

pub(super) fn select_dispatch_batch(
    planned: &Plan,
    justified_pending: &[DecisionRecord],
    limit: usize,
) -> (
    Vec<crate::plan::PlannedItem>,
    Vec<Candidate>,
    Vec<DecisionRecord>,
) {
    let selected_items: Vec<_> = planned
        .items
        .iter()
        .filter(|item| {
            item.reason == Reason::Selected
                && justified_pending
                    .iter()
                    .any(|decision| decision.id().as_str() == item.candidate.id)
        })
        .take(limit)
        .cloned()
        .collect();
    let selected: Vec<_> = selected_items
        .iter()
        .map(|item| item.candidate.clone())
        .collect();
    let decisions: Vec<_> = selected
        .iter()
        .filter_map(|candidate| {
            justified_pending
                .iter()
                .find(|decision| decision.id().as_str() == candidate.id)
                .cloned()
        })
        .collect();
    (selected_items, selected, decisions)
}
