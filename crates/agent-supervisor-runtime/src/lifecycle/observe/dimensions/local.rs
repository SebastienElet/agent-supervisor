use agent_supervisor_domain::{
    NonEmptyText, Timestamp, elapsed_seconds,
    lifecycle::{
        Observation, ObservationCoverage, ObservedCheckout, ObservedSession, UnknownReason,
    },
};
use agent_supervisor_process::herdr::{AgentSnapshot, HerdrSnapshot};
use agent_supervisor_store::lifecycle::{
    LifecycleEntry, RetainedDimension, RetainedWorkItemObservations,
};

use super::super::{CheckoutInspection, GithubObservationContext, github_ticket_work_key};

pub(in crate::lifecycle::observe) fn project_session(
    entry: &LifecycleEntry,
    ctx: &GithubObservationContext<'_>,
) -> Observation<ObservedSession> {
    let entry_runtime = entry.lifecycle.session().terminal_id().map_or_else(
        || {
            ctx.policy
                .herdr_runtime(entry.lifecycle.id().repository().id())
        },
        agent_supervisor_domain::HerdrId::runtime,
    );
    if ctx.herdr.has_unresolved_workspaces()
        || !ctx.herdr.partial_errors().is_empty()
        || ctx.herdr.is_runtime_unavailable(entry_runtime)
    {
        return retain_or_unknown(
            entry.retained.session.as_ref(),
            ctx.now,
            ctx.stale_budget_secs,
            Some("herdr:partial_snapshot"),
            UnknownReason::SourceUnavailable {
                detail: text_or_fallback("herdr snapshot has unresolved workspaces or errors"),
            },
        );
    }
    let Some(agent) = find_matching_agent(entry, ctx.herdr) else {
        return Observation::fresh(ObservedSession::Absent, ctx.now.clone());
    };
    Observation::fresh(
        ObservedSession::Live {
            terminal_id: agent.terminal_id().clone(),
            session_id: None,
            status: agent.status(),
            completion_seq: agent.completion_seq(),
        },
        ctx.now.clone(),
    )
}

pub(in crate::lifecycle::observe) fn project_checkout(
    retained: &RetainedWorkItemObservations,
    ctx: &GithubObservationContext<'_>,
    inspection: CheckoutInspection,
) -> Observation<ObservedCheckout> {
    match inspection {
        CheckoutInspection::Complete(value) => Observation::fresh(value, ctx.now.clone()),
        CheckoutInspection::Partial { scope } => retain_or_unknown(
            retained.checkout.as_ref(),
            ctx.now,
            ctx.stale_budget_secs,
            Some(&scope),
            UnknownReason::PartialRead {
                scope: text_or_fallback(&scope),
            },
        ),
        CheckoutInspection::Unavailable { detail } => retain_or_unknown(
            retained.checkout.as_ref(),
            ctx.now,
            ctx.stale_budget_secs,
            None,
            UnknownReason::SourceUnavailable {
                detail: text_or_fallback(&detail),
            },
        ),
    }
}

pub(super) fn retain_or_unknown<T: Clone>(
    retained: Option<&RetainedDimension<T>>,
    now: &Timestamp,
    stale_budget_secs: u64,
    partial_scope: Option<&str>,
    fallback: UnknownReason,
) -> Observation<T> {
    let coverage = partial_scope.map(|scope| ObservationCoverage::Partial {
        scope: text_or_fallback(scope),
    });
    retain_with_coverage(retained, now, stale_budget_secs, coverage, fallback)
}

pub(super) fn retain_with_coverage<T: Clone>(
    retained: Option<&RetainedDimension<T>>,
    now: &Timestamp,
    stale_budget_secs: u64,
    coverage: Option<ObservationCoverage>,
    fallback: UnknownReason,
) -> Observation<T> {
    let Some(prev) = retained else {
        return Observation::unknown(fallback);
    };
    if !within_stale_budget(&prev.observed_at, now, stale_budget_secs) {
        return Observation::unknown(UnknownReason::StaleBeyondBudget {
            observed_at: prev.observed_at.clone(),
        });
    }
    let Some(coverage) = coverage else {
        return Observation::unknown(fallback);
    };
    Observation::retained(prev.value.clone(), prev.observed_at.clone(), coverage)
}

fn within_stale_budget(observed_at: &Timestamp, now: &Timestamp, stale_budget_secs: u64) -> bool {
    elapsed_seconds(observed_at, now).is_some_and(|age| age <= stale_budget_secs)
}

fn find_matching_agent<'a>(
    entry: &LifecycleEntry,
    herdr: &'a HerdrSnapshot,
) -> Option<&'a AgentSnapshot> {
    if let Some(bound_terminal) = entry.lifecycle.session().terminal_id()
        && let Some(agent) = herdr
            .agents()
            .iter()
            .find(|agent| agent.terminal_id() == bound_terminal && agent.agent().is_some())
    {
        return Some(agent);
    }
    let work_key = github_ticket_work_key(entry.lifecycle.id());
    let expected_repo = entry.lifecycle.id().repository().id();
    herdr.agents().iter().find(|agent| {
        agent.agent().is_some()
            && agent
                .issue_key()
                .is_some_and(|key| key.as_str() == work_key)
            && agent.repository().is_none_or(|repo| repo == expected_repo)
    })
}

pub(super) fn text_or_fallback(raw: &str) -> NonEmptyText {
    NonEmptyText::parse_or_fallback(raw, "unknown")
}
