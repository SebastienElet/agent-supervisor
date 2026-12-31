use std::collections::BTreeSet;

use agent_supervisor_domain::{AdapterId, AdapterResult, EventId, HerdrId, PartialErrorScope};
use agent_supervisor_process::herdr::AgentSnapshot;
use agent_supervisor_store::{
    cleanup::{CloseRequest, SessionCleanup, WorkspaceLaunch},
    control::work_key,
    planning::CompletionConfirmation,
    store::{DecisionId, MachineState},
};

use super::{
    CleanupInputs, CleanupPorts, binding, review,
    workspace::{
        PresentCheckout, VerifiedCheckout, require_done, reverify_fresh_workspace,
        verified_herdr_workspace, verify_checkout,
    },
    worktree::verify_core_ticket_checkout,
};

pub(super) struct PreparedClose {
    pub workspace: HerdrId,
    pub request: CloseRequest,
    pub delivered_event: Option<EventId>,
    pub stale_decisions: Vec<DecisionId>,
    pub clear_origin_question: Option<DecisionId>,
    pub observed_review: Option<review::ObservedReviewVerdict>,
}

pub(super) fn prepare(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    work: &str,
    terminal: &str,
    record: &mut SessionCleanup,
    ignored: &BTreeSet<String>,
) -> Result<PreparedClose, String> {
    if record.work_id != work {
        return Err("workspace_ownership_unverified".to_owned());
    }
    let agent = matching_agent(inputs, record, terminal)?;
    let launch = record
        .launch
        .as_ref()
        .or_else(|| inherited_launch(state, work, agent))
        .ok_or("workspace_ownership_unverified")?
        .clone();
    if record.launch.is_none() {
        record.launch = Some(launch.clone());
    }
    require_done(agent.status())?;
    let bound = binding::bound_execution(state, record, work, terminal)
        .ok_or("workspace_ownership_unverified")?;
    let is_direct_review = DecisionId::parse(bound.decision_id)
        .ok()
        .and_then(|id| state.find_decision(&id))
        .is_some_and(|decision| decision.kind().as_str() == crate::run::REVIEW_REQUESTED);
    if is_direct_review {
        return prepare_review(
            state, inputs, ports, work, terminal, record, agent, &bound, ignored,
        );
    }
    prepare_ticket(
        state, inputs, ports, work, terminal, record, &launch, agent, &bound, ignored,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "ticket cleanup checks confirmed completion, Herdr workspace integrity and explicit open questions"
)]
fn prepare_ticket(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    work: &str,
    terminal: &str,
    record: &SessionCleanup,
    launch: &WorkspaceLaunch,
    agent: &AgentSnapshot,
    bound: &binding::BoundExecution<'_>,
    ignored: &BTreeSet<String>,
) -> Result<PreparedClose, String> {
    let completion = confirmed_completion(bound, agent.completion_seq())?;
    let workspaces = ports.herdr.list_workspaces()?;
    let workspace = verified_herdr_workspace(
        &workspaces,
        agent,
        terminal,
        Some(completion.completion_seq),
    )?;
    if state
        .planning()
        .paused_repositories
        .contains(&launch.repository)
    {
        return Err("repository_paused".to_owned());
    }
    if is_work_excluded(state, inputs, work, terminal, ignored) {
        return Err("work_excluded".to_owned());
    }
    let (stale_decisions, clear_origin_question) =
        check_explicit_ticket_questions(state, inputs, work, bound, completion)?;
    let core_target = launch
        .runtime
        .is_core()
        .then(|| verify_core_ticket_checkout(ports.git, workspace, record, launch))
        .transpose()?;
    reverify_fresh_workspace(
        ports.herdr,
        workspace,
        terminal,
        Some(completion.completion_seq),
    )?;
    Ok(PreparedClose {
        workspace: workspace.id.clone(),
        request: CloseRequest {
            reason: "session_completed".to_owned(),
            merged_pull_request: None,
            repo_root: core_target.as_ref().map(|target| target.repo_root.clone()),
            branch: core_target.map(|target| target.branch),
        },
        delivered_event: current_ticket_event(state, inputs, work, bound),
        stale_decisions,
        clear_origin_question,
        observed_review: None,
    })
}

fn current_ticket_event(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    work: &str,
    bound: &binding::BoundExecution<'_>,
) -> Option<EventId> {
    if work.starts_with("pr:") {
        return None;
    }
    let origin = DecisionId::parse(bound.decision_id)
        .ok()
        .and_then(|id| state.find_decision(&id))?;
    if origin.status() != agent_supervisor_store::store::DecisionStatus::Handled
        || origin.kind().as_str() == crate::run::KIND_POST_MERGE_VALIDATION
    {
        return None;
    }
    inputs
        .adapters
        .iter()
        .chain(state.adapters().values())
        .flat_map(AdapterResult::tickets)
        .find(|ticket| ticket.key().as_str() == work)
        .map(agent_supervisor_domain::Ticket::event_id)
}

fn check_explicit_ticket_questions(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    work: &str,
    bound: &binding::BoundExecution<'_>,
    completion: &CompletionConfirmation,
) -> Result<(Vec<DecisionId>, Option<DecisionId>), String> {
    let ticket_closed = ticket_is_closed(inputs, work);
    let mut stale_decisions = Vec::new();
    for decision in state.decisions() {
        if decision.kind().as_str() != "agent_question" {
            continue;
        }
        let Some(context) = decision
            .human_context()
            .filter(|ctx| ctx.explicit && ctx.question.is_some() && ctx.work_id.as_str() == work)
        else {
            continue;
        };
        let _ = context;
        if ticket_closed || decision.created_at() < &completion.observed_at {
            stale_decisions.push(decision.id().clone());
        } else {
            return Err("pending_human_decision".to_owned());
        }
    }
    let mut clear_origin_question = None;
    if let Some(origin) = DecisionId::parse(bound.decision_id)
        .ok()
        .and_then(|id| state.active_decision(&id))
        && let Some(context) = origin
            .human_context()
            .filter(|ctx| ctx.explicit && ctx.question.is_some())
    {
        let already_resolved_in_history = state.history().iter().any(|decision| {
            decision.kind().as_str() == "agent_question"
                && decision.event_ids() == origin.event_ids()
                && decision
                    .human_context()
                    .is_some_and(|existing| existing.question == context.question)
        });
        if ticket_closed || !stale_decisions.is_empty() || already_resolved_in_history {
            clear_origin_question = Some(origin.id().clone());
        } else {
            return Err("pending_human_decision".to_owned());
        }
    }
    Ok((stale_decisions, clear_origin_question))
}

fn inherited_launch<'a>(
    state: &'a MachineState,
    work: &str,
    agent: &AgentSnapshot,
) -> Option<&'a WorkspaceLaunch> {
    state
        .planning()
        .session_cleanups
        .values()
        .find_map(|prior| {
            let launch = prior.launch.as_ref()?;
            (!prior.closed && prior.work_id == work && launch.root_pane == *agent.pane_id())
                .then_some(launch)
        })
}

fn ticket_is_closed(inputs: &CleanupInputs<'_>, work: &str) -> bool {
    for adapter in inputs.adapters {
        if let Some(ticket) = adapter
            .tickets()
            .iter()
            .find(|ticket| ticket.key().as_str() == work)
        {
            return matches!(
                ticket.state().as_str(),
                "done" | "completed" | "closed" | "canceled" | "cancelled"
            );
        }
    }
    if inputs.policy.linear_target(work).is_some()
        && let Some(linear) = inputs
            .adapters
            .iter()
            .find(|adapter| adapter.adapter() == AdapterId::Linear)
    {
        return linear.partial_errors().iter().all(|error| {
            !matches!(
                error.scope(),
                PartialErrorScope::Adapter | PartialErrorScope::Ticket { .. }
            )
        });
    }
    false
}

fn is_work_excluded(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    work: &str,
    terminal: &str,
    ignored: &BTreeSet<String>,
) -> bool {
    let mut keys = BTreeSet::from([work.to_owned(), format!("herdr:{terminal}")]);
    for adapter in inputs.adapters {
        if let Some(ticket) = adapter
            .tickets()
            .iter()
            .find(|ticket| ticket.key().as_str() == work)
        {
            keys.insert(work_key(&ticket.event_id()));
        }
    }
    keys.iter()
        .any(|key| ignored.contains(key) || state.planning().ignored_work.contains(key))
}

#[expect(
    clippy::too_many_arguments,
    reason = "direct review cleanup keeps its full forge, git cleanliness, verdict and stop verification"
)]
fn prepare_review(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    work: &str,
    terminal: &str,
    record: &SessionCleanup,
    agent: &AgentSnapshot,
    bound: &binding::BoundExecution<'_>,
    ignored: &BTreeSet<String>,
) -> Result<PreparedClose, String> {
    let basis = review_completion_basis(state, bound, terminal, agent.completion_seq())?;
    if basis.is_explicit_review_stop() && record.launch.is_none() {
        return Err("workspace_ownership_unverified".to_owned());
    }
    if agent.issue_key().is_some_and(|key| key.as_str() != work) && !work.starts_with("pr:") {
        return Err("work_item_changed".to_owned());
    }
    let workspaces = ports.herdr.list_workspaces()?;
    let workspace = verified_herdr_workspace(
        &workspaces,
        agent,
        terminal,
        basis.expected_completion_seq(),
    )?;
    let (repo_root, verified_branch, mut outcome) =
        match verify_checkout(ports.git, workspace, record)? {
            VerifiedCheckout::Present {
                repo_root,
                path,
                branch,
            } => (
                repo_root,
                Some(branch.clone()),
                verify_present_review_checkout(
                    state,
                    inputs,
                    ports,
                    record,
                    agent,
                    ignored,
                    &path,
                    &branch,
                    basis.is_explicit_review_stop(),
                )?,
            ),
            VerifiedCheckout::Missing { repo_root } => (
                repo_root,
                record.launch.as_ref().map(|launch| launch.branch.clone()),
                review::completion(
                    state,
                    inputs,
                    ports,
                    record,
                    agent,
                    ignored,
                    None,
                    basis.is_explicit_review_stop(),
                )?,
            ),
        };
    reverify_fresh_workspace(
        ports.herdr,
        workspace,
        terminal,
        basis.expected_completion_seq(),
    )?;
    if workspace.id.runtime().is_core() {
        outcome.request.repo_root = Some(repo_root);
        outcome.request.branch = verified_branch;
    }
    Ok(PreparedClose {
        workspace: workspace.id.clone(),
        request: outcome.request,
        delivered_event: None,
        stale_decisions: outcome.stale_decisions,
        clear_origin_question: None,
        observed_review: outcome.observed_review,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "present review checkout verification joins forge proof, git cleanliness and exclusions"
)]
fn verify_present_review_checkout(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    record: &SessionCleanup,
    agent: &AgentSnapshot,
    ignored: &BTreeSet<String>,
    checkout: &std::path::Path,
    branch: &str,
    explicit_review_stop: bool,
) -> Result<review::ReviewCompletionOutcome, String> {
    let head = ports.git.head(checkout)?;
    let present = PresentCheckout {
        path: checkout,
        branch,
        head: &head,
    };
    let outcome = review::completion(
        state,
        inputs,
        ports,
        record,
        agent,
        ignored,
        Some(present),
        explicit_review_stop,
    )?;
    if ports.git.head(checkout)? != head {
        return Err("checkout_head_changed".to_owned());
    }
    if !ports.git.is_worktree_clean(checkout)? {
        return Err("dirty_worktree".to_owned());
    }
    if outcome.request.merged_pull_request.is_none()
        && !ports.git.remote_contains(checkout, &head)?
    {
        return Err("unpushed_commits".to_owned());
    }
    Ok(outcome)
}

fn confirmed_completion<'a>(
    bound: &binding::BoundExecution<'a>,
    live_completion_seq: Option<u64>,
) -> Result<&'a CompletionConfirmation, String> {
    let Some(completion) = bound.completion.filter(|completion| completion.confirmed) else {
        return Err("completion_unconfirmed".to_owned());
    };
    if live_completion_seq <= bound.before_completion
        || live_completion_seq != Some(completion.completion_seq)
    {
        return Err("completion_unconfirmed".to_owned());
    }
    Ok(completion)
}

fn matching_agent<'a>(
    inputs: &CleanupInputs<'a>,
    record: &SessionCleanup,
    terminal: &str,
) -> Result<&'a AgentSnapshot, String> {
    let mut matching = inputs
        .snapshot
        .agents()
        .iter()
        .filter(|agent| agent.terminal_id().as_str() == terminal);
    let Some(agent) = matching.next() else {
        return Err("agent_unknown".to_owned());
    };
    if matching.next().is_some() {
        return Err("session_ambiguous".to_owned());
    }
    if inputs.snapshot.agents().iter().any(|other| {
        other.workspace_id() == agent.workspace_id() && other.terminal_id() != agent.terminal_id()
    }) {
        return Err("workspace_contains_other_panes".to_owned());
    }
    if inputs
        .snapshot
        .is_workspace_unresolved(agent.workspace_id())
        || record.launch.as_ref().is_some_and(|launch| {
            agent.workspace_id() != &launch.workspace || agent.pane_id() != &launch.root_pane
        })
    {
        return Err("workspace_unknown".to_owned());
    }
    Ok(agent)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReviewCompletionBasis {
    ConfirmedSeq(u64),
    ExplicitReviewStop {
        expected_completion_seq: Option<u64>,
    },
}

impl ReviewCompletionBasis {
    const fn expected_completion_seq(self) -> Option<u64> {
        match self {
            Self::ConfirmedSeq(seq) => Some(seq),
            Self::ExplicitReviewStop {
                expected_completion_seq,
            } => expected_completion_seq,
        }
    }

    const fn is_explicit_review_stop(self) -> bool {
        matches!(self, Self::ExplicitReviewStop { .. })
    }
}

fn review_completion_basis(
    state: &MachineState,
    bound: &binding::BoundExecution<'_>,
    terminal: &str,
    live_completion_seq: Option<u64>,
) -> Result<ReviewCompletionBasis, String> {
    match binding::explicit_review_stop_match(state, bound, terminal) {
        binding::StopMatch::Matching => {
            if live_completion_seq.is_some() && live_completion_seq < bound.before_completion {
                return Err("completion_unconfirmed".to_owned());
            }
            return Ok(ReviewCompletionBasis::ExplicitReviewStop {
                expected_completion_seq: live_completion_seq,
            });
        }
        binding::StopMatch::BindingChanged => {
            return Err("review_stop_binding_changed".to_owned());
        }
        binding::StopMatch::None => {}
    }
    let completion = confirmed_completion(bound, live_completion_seq)?;
    Ok(ReviewCompletionBasis::ConfirmedSeq(
        completion.completion_seq,
    ))
}
