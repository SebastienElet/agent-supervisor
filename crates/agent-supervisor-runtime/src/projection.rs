mod queue;
mod sources;
pub use queue::{QueueRow, queue_rows};
pub use sources::{Source, event_source, pr_source, sources};

use serde::Serialize;

use agent_supervisor_domain::{EventId, Forge, RepositoryId, Timestamp};
use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_store::store::{
    DecisionRecord, DecisionStatus, DecisionTransition, MachineState, StateStore,
};

use crate::{observations::Observations, plan::PlanPolicy, webhook::DecisionRetryPolicy};

#[derive(Debug, Clone, Serialize)]
pub struct DecisionRow {
    pub id: String,
    pub status: String,
    pub kind: String,
    pub reason: String,
    pub sources: Vec<Source>,
    pub updated_at: Timestamp,
    pub event_ids: Vec<EventId>,
    pub sent_count: usize,
    pub next_retry_at: Option<Timestamp>,
    pub retry_limit: u32,
    pub last_sent: Option<Timestamp>,
    pub summary: String,
    pub pending_blocker: Option<&'static str>,
    pub observation_only: bool,
}

/// Builds decision projection rows for inspection and observation recording.
///
/// # Errors
/// Returns an error if retry timestamps cannot be computed.
pub fn decision_rows(
    state: &MachineState,
    _store: &StateStore,
    now: &Timestamp,
    observations: &Observations,
) -> Result<Vec<DecisionRow>, String> {
    let default_policy = PlanPolicy::default();
    let policy = observations
        .plan
        .as_ref()
        .and_then(|plan| plan.input.as_ref())
        .map_or(&default_policy, |input| &input.policy);
    let retry = policy.webhook_retry;
    let mut rows = Vec::new();
    for decision in state.decisions().iter().chain(state.history()) {
        let status = decision.status().as_str().to_owned();
        let mut source = sources(decision, state);
        if source.iter().any(|source| source.url.is_none())
            && let Some(saved) = observations.sources.get(decision.id().as_str())
        {
            source.clone_from(saved);
        }
        let state_dispatchable = crate::run::is_personal(decision, state, policy);
        let observation_only = !decision_dispatchable(
            decision,
            state,
            &source,
            observations,
            policy,
            state_dispatchable,
        );
        let pending_blocker = (status == "pending")
            .then(|| {
                pending_blocker(
                    decision,
                    state,
                    observations,
                    now,
                    observation_only,
                    policy,
                    state_dispatchable,
                )
            })
            .flatten();
        let next_retry_at = webhook_retry_at(decision, state, retry, &status, now)?;
        rows.push(DecisionRow {
            id: decision.id().to_string(),
            status,
            kind: decision.kind().to_string(),
            reason: decision
                .transitions()
                .last()
                .and_then(DecisionTransition::reason)
                .unwrap_or_else(|| decision.summary())
                .to_string(),
            sources: source,
            updated_at: decision.updated_at().clone(),
            event_ids: decision.event_ids().to_vec(),
            next_retry_at,
            retry_limit: retry.max_attempts.get(),
            sent_count: decision
                .transitions()
                .iter()
                .filter(|transition| transition.to() == DecisionStatus::Sent)
                .count(),
            last_sent: decision
                .transitions()
                .iter()
                .rev()
                .find(|transition| transition.to() == DecisionStatus::Sent)
                .map(|transition| transition.at().clone()),
            summary: decision.summary().to_string(),
            pending_blocker,
            observation_only,
        });
    }
    rows.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(rows)
}

#[derive(Debug, Clone, Serialize)]
pub struct HistoryRow {
    pub at: Timestamp,
    pub decision_id: String,
    pub event: &'static str,
}

/// Builds chronological decision history rows for inspection.
///
/// # Errors
/// Never returns an error; kept fallible for caller compatibility.
pub fn history_rows(state: &MachineState, _store: &StateStore) -> Result<Vec<HistoryRow>, String> {
    let mut rows = Vec::new();
    for decision in state.decisions().iter().chain(state.history()) {
        for transition in decision.transitions() {
            let event = match transition.to() {
                DecisionStatus::Sent => "sent",
                DecisionStatus::Claimed => "claimed",
                DecisionStatus::AwaitingHuman => "awaiting_human",
                DecisionStatus::Handled => "acknowledged",
                DecisionStatus::Pending | DecisionStatus::Obsolete => continue,
            };
            rows.push(HistoryRow {
                at: transition.at().clone(),
                decision_id: decision.id().to_string(),
                event,
            });
        }
    }
    rows.sort_by(|a, b| {
        b.at.cmp(&a.at)
            .then_with(|| a.decision_id.cmp(&b.decision_id))
            .then_with(|| a.event.cmp(b.event))
    });
    Ok(rows)
}

fn decision_dispatchable(
    decision: &DecisionRecord,
    state: &MachineState,
    resolved_sources: &[Source],
    observations: &Observations,
    policy: &PlanPolicy,
    state_dispatchable: bool,
) -> bool {
    if decision.event_ids().is_empty() {
        return false;
    }
    for event in decision.event_ids() {
        if let EventId::Herdr { terminal_id, .. } = event
            && let Some(agent) = observations
                .agents
                .iter()
                .find(|agent| agent.terminal_id() == terminal_id)
            && let Some(repo) =
                crate::run::resolve_agent_repository(agent, None, &state.planning().executions)
                    .or_else(|| {
                        agent
                            .issue_key()
                            .and_then(|key| policy.linear_target(key.as_str()).cloned())
                    })
            && !repo_allows_dispatch(&repo, None, policy)
        {
            return false;
        }
    }
    if state_dispatchable {
        return true;
    }
    let only_tickets = decision.event_ids().iter().all(|event| {
        matches!(
            event,
            EventId::Ticket { .. } | EventId::TicketComment { .. }
        )
    });
    only_tickets
        && !resolved_sources.is_empty()
        && resolved_sources
            .iter()
            .all(|src| source_allows_dispatch(src, policy))
}

fn source_allows_dispatch(source: &Source, policy: &PlanPolicy) -> bool {
    let forge = if source.reference.starts_with("github_issues:") {
        Some(Forge::Github)
    } else if source.reference.starts_with("gitlab_issues:") {
        Some(Forge::Gitlab)
    } else {
        None
    };
    let repo = source
        .repository
        .as_deref()
        .and_then(|raw| RepositoryId::parse(raw).ok())
        .or_else(|| {
            source
                .reference
                .strip_prefix("linear:")
                .and_then(|key| policy.linear_target(key).cloned())
        });
    repo.is_some_and(|repo| repo_allows_dispatch(&repo, forge, policy))
}

fn repo_allows_dispatch(repo: &RepositoryId, forge: Option<Forge>, policy: &PlanPolicy) -> bool {
    forge.is_none_or(|f| policy.repository_forges.get(repo).is_none_or(|c| *c == f))
        && policy
            .repositories
            .get(repo)
            .is_some_and(|rule| rule.policy != RepositoryPolicy::Observe)
}

fn pending_blocker(
    decision: &DecisionRecord,
    state: &MachineState,
    observations: &Observations,
    now: &Timestamp,
    observation_only: bool,
    policy: &PlanPolicy,
    state_dispatchable: bool,
) -> Option<&'static str> {
    if observation_only {
        return Some("Observation only · no wake-up");
    }
    if decision.has_unverified_direct_submission() {
        return Some("Direct start unverified");
    }
    if crate::run::has_active_session(decision, state, &observations.active_issue_sessions) {
        return Some("Active issue session");
    }
    if state
        .planning()
        .retry_after
        .get(decision.id().as_str())
        .is_some_and(|until| until > now)
    {
        return Some("Uncertain delivery · inspect before relaunch or wait");
    }
    (state_dispatchable && !crate::run::may_dispatch(decision, state, policy))
        .then_some("Another decision is active")
}

fn webhook_retry_at(
    decision: &DecisionRecord,
    state: &MachineState,
    policy: DecisionRetryPolicy,
    status: &str,
    now: &Timestamp,
) -> Result<Option<Timestamp>, String> {
    if status == "pending" {
        return Ok(state
            .planning()
            .retry_after
            .get(decision.id().as_str())
            .filter(|until| *until > now)
            .cloned());
    }
    if status != "sent" || crate::webhook::is_direct_delivery(decision, state) {
        return Ok(None);
    }
    policy.retry_at(decision).map_err(|error| error.to_string())
}
