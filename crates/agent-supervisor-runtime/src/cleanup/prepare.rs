use std::collections::BTreeSet;

use agent_supervisor_domain::{EventId, HerdrId};
use agent_supervisor_store::{
    cleanup::{CloseRequest, SessionCleanup},
    store::{DecisionId, MachineState},
};

use super::{
    CleanupInputs, CleanupPorts, binding, legacy, publication,
    workspace::{
        PresentCheckout, VerifiedCheckout, eligible_workspace, require_done, verify_checkout,
    },
};

pub(super) struct PreparedClose {
    pub workspace: HerdrId,
    pub request: CloseRequest,
    pub stale_decisions: Vec<DecisionId>,
    pub observed_review_event: Option<EventId>,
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
    require_done(agent.status())?;
    let basis = completion_basis(state, record, work, terminal, agent.completion_seq())?;
    if basis.is_explicit_review_stop() && record.launch.is_none() {
        return Err("workspace_ownership_unverified".to_owned());
    }
    if agent.issue_key().is_some_and(|key| key.as_str() != work) && !work.starts_with("pr:") {
        return Err("work_item_changed".to_owned());
    }
    let workspaces = ports.herdr.list_workspaces()?;
    let workspace = eligible_workspace(&workspaces, agent.workspace_id(), terminal)?;
    if workspace.completion_seq != basis.expected_completion_seq() {
        return Err("completion_unconfirmed".to_owned());
    }
    if workspace.pane_id.as_ref() != Some(agent.pane_id()) {
        return Err("workspace_unknown".to_owned());
    }
    let reused_launch = legacy::reused_launch(state, record, agent, workspace);
    let legacy_name = if reused_launch.is_none()
        && record
            .launch
            .as_ref()
            .is_none_or(|launch| launch.legacy_agent_name.is_some())
    {
        Some(legacy::verify_identity(state, record, terminal, workspace)?)
    } else {
        None
    };
    let checkout = verify_checkout(
        ports.git,
        inputs.policy,
        workspace,
        record,
        reused_launch,
        legacy_name,
    )?;
    let (outcome, working_branch) = match checkout {
        VerifiedCheckout::Present { path, branch } => (
            verify_present_checkout(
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
            Some(branch),
        ),
        VerifiedCheckout::Missing => (
            publication::completion(
                state,
                inputs,
                ports,
                record,
                agent,
                ignored,
                None,
                basis.is_explicit_review_stop(),
            )?,
            None,
        ),
    };
    let fresh = ports.herdr.list_workspaces()?;
    let fresh_workspace = eligible_workspace(&fresh, &workspace.id, terminal)?;
    if fresh_workspace.completion_seq != basis.expected_completion_seq() {
        return Err("completion_unconfirmed".to_owned());
    }
    if fresh_workspace != workspace {
        return Err("workspace_changed".to_owned());
    }
    record_close_metadata(
        state,
        inputs,
        record,
        work,
        terminal,
        working_branch,
        &outcome.request.reason,
    );
    Ok(PreparedClose {
        workspace: workspace.id.clone(),
        request: outcome.request,
        stale_decisions: outcome.stale_decisions,
        observed_review_event: outcome.observed_review_event,
    })
}

fn record_close_metadata(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    record: &mut SessionCleanup,
    work: &str,
    terminal: &str,
    working_branch: Option<String>,
    reason: &str,
) {
    if let Some(branch) = working_branch
        && matches!(reason, "pull_request_ready" | "pull_request_merged")
        && let Some(launch) = record.launch.as_mut()
    {
        launch.branch = branch;
    }
    if !work.starts_with("pr:")
        && !matches!(reason, "review_stopped" | "delivered_without_pr")
        && let Some(delivered_event) =
            resolve_delivered_ticket_event(state, inputs, record, work, terminal)
    {
        record.delivered_event = Some(delivered_event);
    }
}

fn resolve_delivered_ticket_event(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    record: &SessionCleanup,
    work: &str,
    terminal: &str,
) -> Option<agent_supervisor_domain::EventId> {
    let bound = binding::bound_execution(state, record, work, terminal);
    let live_ticket = inputs
        .adapters
        .iter()
        .flat_map(agent_supervisor_domain::AdapterResult::tickets)
        .find(|ticket| ticket.key().as_str() == work);
    if let Some(ticket) = live_ticket
        && ticket.state().is_open_for_work()
        && bound
            .as_ref()
            .and_then(|execution| execution.completion)
            .is_some_and(|completion| ticket.updated_at() <= &completion.observed_at)
    {
        return Some(ticket.event_id());
    }
    bound
        .and_then(|execution| crate::run::ticket_event_from_decision(state, execution.decision_id))
        .or_else(|| record.delivered_event.clone())
        .or_else(|| live_ticket.map(agent_supervisor_domain::Ticket::event_id))
}

#[expect(
    clippy::too_many_arguments,
    reason = "present checkout verification joins forge proof, git cleanliness, squash fallback and exclusions"
)]
fn verify_present_checkout(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    record: &SessionCleanup,
    agent: &agent_supervisor_process::herdr::AgentSnapshot,
    ignored: &BTreeSet<String>,
    checkout: &std::path::Path,
    branch: &str,
    explicit_review_stop: bool,
) -> Result<publication::CompletionOutcome, String> {
    let head = ports.git.head(checkout)?;
    let present = PresentCheckout {
        path: checkout,
        branch,
        head: &head,
    };
    let outcome = publication::completion(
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

fn matching_agent<'a>(
    inputs: &CleanupInputs<'a>,
    record: &SessionCleanup,
    terminal: &str,
) -> Result<&'a agent_supervisor_process::herdr::AgentSnapshot, String> {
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
enum CompletionBasis {
    ConfirmedSeq(u64),
    ExplicitReviewStop {
        expected_completion_seq: Option<u64>,
    },
}

impl CompletionBasis {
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

fn completion_basis(
    state: &MachineState,
    record: &SessionCleanup,
    work: &str,
    terminal: &str,
    live_completion_seq: Option<u64>,
) -> Result<CompletionBasis, String> {
    let Some(execution) = binding::bound_execution(state, record, work, terminal) else {
        return Err("workspace_ownership_unverified".to_owned());
    };
    match binding::explicit_review_stop_match(state, &execution, terminal) {
        binding::StopMatch::Matching => {
            if live_completion_seq.is_some() && live_completion_seq < execution.before_completion {
                return Err("completion_unconfirmed".to_owned());
            }
            return Ok(CompletionBasis::ExplicitReviewStop {
                expected_completion_seq: live_completion_seq,
            });
        }
        binding::StopMatch::BindingChanged => {
            return Err("review_stop_binding_changed".to_owned());
        }
        binding::StopMatch::None => {}
    }
    let Some(completion) = execution
        .completion
        .filter(|completion| completion.confirmed)
    else {
        return Err("completion_unconfirmed".to_owned());
    };
    if live_completion_seq <= execution.before_completion
        || live_completion_seq != Some(completion.completion_seq)
    {
        return Err("completion_unconfirmed".to_owned());
    }
    Ok(CompletionBasis::ConfirmedSeq(completion.completion_seq))
}
