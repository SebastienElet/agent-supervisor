use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::AdapterResult;
use agent_supervisor_planning::{HandledGuard, record_handled_guard};
use agent_supervisor_store::store::{DecisionRecord, DecisionStatus, MachineState};

use crate::{plan::PlanPolicy, run::KIND_FINISHED_WITHOUT_PR};

pub(super) const fn decision_status_handled_guard(status: DecisionStatus) -> Option<HandledGuard> {
    match status {
        DecisionStatus::AwaitingHuman => Some(HandledGuard::AwaitingHuman),
        DecisionStatus::Claimed => Some(HandledGuard::DecisionClaimed),
        DecisionStatus::Sent => Some(HandledGuard::DecisionSent),
        DecisionStatus::Pending | DecisionStatus::Handled | DecisionStatus::Obsolete => None,
    }
}

pub(crate) fn status_str_handled_guard(status: &str) -> Option<HandledGuard> {
    let parsed = match status {
        "awaiting_human" => DecisionStatus::AwaitingHuman,
        "claimed" => DecisionStatus::Claimed,
        "sent" => DecisionStatus::Sent,
        _ => return None,
    };
    decision_status_handled_guard(parsed)
}

pub(super) fn handled_ticket_revision_guard(
    state: &MachineState,
    work_id: &str,
    policy: &PlanPolicy,
) -> HandledGuard {
    if crate::run::pr_links::work_is_published(state, work_id, policy) {
        HandledGuard::MergedPr
    } else {
        HandledGuard::PersistedEvent
    }
}

pub(crate) fn record_state_handled_guards(
    state: &MachineState,
    policy: &PlanPolicy,
    handled_events: &mut BTreeSet<String>,
    handled_guards: &mut BTreeMap<String, HandledGuard>,
) {
    for key in &state.planning().handled_events {
        record_handled_guard(handled_guards, key.clone(), HandledGuard::PersistedEvent);
    }
    for ticket in state.adapters().values().flat_map(AdapterResult::tickets) {
        let event = ticket.event_id();
        let issue_key = format!("issue:{}", ticket.key());
        if state.decisions().iter().any(|decision| {
            decision.kind().as_str() == KIND_FINISHED_WITHOUT_PR
                && decision.status().is_active()
                && decision.event_ids().contains(&event)
        }) {
            handled_events.insert(issue_key.clone());
            record_handled_guard(handled_guards, issue_key, HandledGuard::FinishedWithoutPr);
        } else if crate::run::personal::has_handled_ticket_revision(
            state,
            std::slice::from_ref(&event),
        ) {
            let guard = handled_ticket_revision_guard(state, ticket.key().as_str(), policy);
            handled_events.insert(issue_key.clone());
            record_handled_guard(handled_guards, issue_key, guard);
        } else if crate::run::personal::handled_post_merge_validation(state, ticket.key().as_str())
        {
            handled_events.insert(issue_key.clone());
            record_handled_guard(handled_guards, issue_key, HandledGuard::PostMergeValidation);
        }
    }
}

pub(crate) fn finished_without_pr_matches_current_tickets(
    state: &MachineState,
    decision: &DecisionRecord,
) -> bool {
    decision.event_ids().iter().all(|event| {
        let Some((tracker, ticket_id)) = event.ticket() else {
            return true;
        };
        agent_supervisor_domain::find_ticket(state.adapters(), tracker, ticket_id)
            .is_none_or(|ticket| ticket.event_id() == *event)
    })
}

pub(crate) fn collect_ignored_tickets(
    state: &MachineState,
    ignored: &BTreeSet<String>,
) -> BTreeSet<String> {
    state
        .adapters()
        .values()
        .flat_map(AdapterResult::tickets)
        .filter(|ticket| ignored.contains(&crate::control::work_key(&ticket.event_id())))
        .map(|ticket| ticket.key().to_string())
        .collect()
}

pub(crate) fn source_reference_ticket_key(reference: &str) -> Option<&str> {
    reference
        .strip_prefix("github_issues:")
        .or_else(|| reference.strip_prefix("gitlab_issues:"))
        .or_else(|| reference.strip_prefix("linear:"))
}

#[cfg(test)]
pub(super) mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        error::Error,
        num::NonZeroU32,
    };

    use agent_supervisor_domain::{
        AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, EventId,
        ExternalId, NonEmptyText, PullRequest, SCHEMA_VERSION, SchedulingMetadata, Ticket,
        TicketInput, TicketKey, TicketState, Timestamp, Tracker,
    };
    use agent_supervisor_planning::{HandledGuard, record_handled_guard};
    use agent_supervisor_process::herdr::{HerdrSnapshot, HerdrSnapshotInput, SnapshotCounters};
    use agent_supervisor_store::{
        planning::PostMergeValidation,
        store::{DecisionId, DecisionKind, DecisionRecord, MachineState, RunMode},
    };
    use serde_json::json;

    use crate::{
        plan::PlanPolicy,
        run::{
            KIND_FINISHED_WITHOUT_PR, KIND_POST_MERGE_VALIDATION, evaluate::KIND_ISSUE_START,
            planning::decision_candidate,
        },
    };

    use super::{
        finished_without_pr_matches_current_tickets, handled_ticket_revision_guard,
        record_state_handled_guards, source_reference_ticket_key, status_str_handled_guard,
    };

    pub(in crate::run::planning) fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
        Ok(Timestamp::parse(raw)?)
    }

    pub(in crate::run::planning) fn empty_herdr() -> Result<HerdrSnapshot, Box<dyn Error>> {
        Ok(HerdrSnapshot::new(HerdrSnapshotInput {
            schema_version: SCHEMA_VERSION,
            herdr_version: NonEmptyText::parse("1.0.0")?,
            protocol: NonZeroU32::new(1).ok_or("protocol")?,
            counters: SnapshotCounters {
                workspaces: 0,
                tabs: 0,
                panes: 0,
                agents: 0,
                idle: 0,
                working: 0,
                blocked: 0,
                done: 0,
                unknown: 0,
            },
            agents: Vec::new(),
            active_issue_sessions: Vec::new(),
        })?)
    }

    pub(in crate::run::planning) fn make_ticket(
        state_name: &str,
        has_open_pr: bool,
        updated_at: &str,
    ) -> Result<Ticket, Box<dyn Error>> {
        Ok(Ticket::new(TicketInput {
            tracker: Tracker::GithubIssues,
            id: ExternalId::parse("7")?,
            key: TicketKey::parse("acme/service#7")?,
            title: NonEmptyText::parse("Guard test ticket")?,
            state: TicketState::parse(state_name)?,
            coordinator: None,
            has_open_pull_request: has_open_pr,
            updated_at: ts(updated_at)?,
            comments: Vec::new(),
            scheduling: SchedulingMetadata::default(),
        })?)
    }

    pub(in crate::run::planning) fn make_state(
        at: &str,
        tickets: Vec<Ticket>,
        pull_requests: Vec<PullRequest>,
    ) -> Result<MachineState, Box<dyn Error>> {
        let mut state = MachineState::empty(RunMode::Live, ts(at)?);
        state.upsert_adapter(AdapterResult::new(AdapterResultInput {
            schema_version: SCHEMA_VERSION,
            adapter: AdapterId::Github,
            collected_at: ts(at)?,
            api_consumption: ApiConsumption::new(ConsumptionUnit::Requests, 0, None, None, None)?,
            pull_requests,
            tickets,
            partial_errors: Vec::new(),
        })?);
        Ok(state)
    }

    pub(in crate::run::planning) fn complete_decision(
        state: &mut MachineState,
        id: &str,
        kind: &str,
        event: EventId,
        at: &str,
    ) -> Result<DecisionId, Box<dyn Error>> {
        let decision_id = DecisionId::parse(id)?;
        state.insert_pending_decision(DecisionRecord::new_pending(
            decision_id.clone(),
            DecisionKind::parse(kind)?,
            vec![event],
            NonEmptyText::parse("Seed decision")?,
            ts(at)?,
        )?)?;
        state.mark_direct_decision_completed(
            &decision_id,
            ts(at)?,
            NonEmptyText::parse("Completed")?,
        )?;
        Ok(decision_id)
    }

    pub(in crate::run::planning) fn make_pr(
        state_name: &str,
        at: &str,
    ) -> Result<PullRequest, Box<dyn Error>> {
        Ok(serde_json::from_value(json!({
            "forge": "github",
            "repository": "acme/service",
            "number": 9,
            "title": "Fix (#7)",
            "state": state_name,
            "is_draft": false,
            "head_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "source_branch": "issue-7-fix",
            "destination_branch": "main",
            "author": "work-bot",
            "updated_at": at,
            "ci_runs": [],
            "reviews": [],
            "comments": [],
            "threads": [],
            "tasks": [],
            "requested_reviewers": []
        }))?)
    }

    #[test]
    fn selection_precedence_keeps_handled_revision_over_post_merge_validation()
    -> Result<(), Box<dyn Error>> {
        let at = "2026-12-16T11:00:00Z";
        let ticket = make_ticket("open", false, at)?;
        let event = ticket.event_id();
        let mut state = make_state(at, vec![ticket], Vec::new())?;

        complete_decision(
            &mut state,
            "issue-start-1",
            KIND_ISSUE_START,
            event.clone(),
            at,
        )?;
        let pmv_id = complete_decision(
            &mut state,
            "post-merge-1",
            KIND_POST_MERGE_VALIDATION,
            event,
            at,
        )?;
        state.planning_mut().post_merge_validations.insert(
            "acme/service#7".to_owned(),
            PostMergeValidation {
                episode: 1,
                active: true,
                decision_id: Some(pmv_id),
            },
        );

        let mut handled_events = BTreeSet::new();
        let mut handled_guards = BTreeMap::new();
        record_state_handled_guards(
            &state,
            &PlanPolicy::default(),
            &mut handled_events,
            &mut handled_guards,
        );

        assert!(handled_events.contains("issue:acme/service#7"));
        assert_eq!(
            handled_guards.get("issue:acme/service#7").copied(),
            Some(HandledGuard::PersistedEvent)
        );
        Ok(())
    }

    #[test]
    fn merge_precedence_orders_all_guards_with_stored_plan_lowest() {
        let ordered = [
            HandledGuard::FinishedWithoutPr,
            HandledGuard::AwaitingHuman,
            HandledGuard::DecisionSent,
            HandledGuard::DecisionClaimed,
            HandledGuard::PostMergeValidation,
            HandledGuard::MergedPr,
            HandledGuard::PersistedEvent,
            HandledGuard::StoredPlan,
        ];
        for pair in ordered.windows(2) {
            if let [stronger, weaker] = pair {
                assert!(stronger < weaker);
                let mut guards = BTreeMap::new();
                record_handled_guard(&mut guards, "k".to_owned(), *weaker);
                record_handled_guard(&mut guards, "k".to_owned(), *stronger);
                record_handled_guard(&mut guards, "k".to_owned(), HandledGuard::StoredPlan);
                assert_eq!(guards.get("k").copied(), Some(*stronger));
            }
        }
    }

    #[test]
    fn finished_without_pr_stale_revision_clears_state_and_decision_guards()
    -> Result<(), Box<dyn Error>> {
        let t1 = "2026-12-16T11:00:00Z";
        let t2 = "2026-12-16T12:00:00Z";
        let ticket_v1 = make_ticket("open", false, t1)?;
        let event_v1 = ticket_v1.event_id();
        let mut state = make_state(t1, vec![ticket_v1], Vec::new())?;

        let decision_id = DecisionId::parse("finished-without-pr-1")?;
        let decision = DecisionRecord::new_pending(
            decision_id,
            DecisionKind::parse(KIND_FINISHED_WITHOUT_PR)?,
            vec![event_v1],
            NonEmptyText::parse("Stopped before PR")?,
            ts(t1)?,
        )?;
        state.insert_pending_decision(decision.clone())?;

        assert!(decision_candidate(&decision, &state, &empty_herdr()?).is_none());
        assert!(finished_without_pr_matches_current_tickets(
            &state, &decision
        ));

        let mut events = BTreeSet::new();
        let mut guards = BTreeMap::new();
        record_state_handled_guards(&state, &PlanPolicy::default(), &mut events, &mut guards);
        assert_eq!(
            guards.get("issue:acme/service#7").copied(),
            Some(HandledGuard::FinishedWithoutPr)
        );

        let ticket_v2 = make_ticket("open", false, t2)?;
        state.upsert_adapter(AdapterResult::new(AdapterResultInput {
            schema_version: SCHEMA_VERSION,
            adapter: AdapterId::Github,
            collected_at: ts(t2)?,
            api_consumption: ApiConsumption::new(ConsumptionUnit::Requests, 0, None, None, None)?,
            pull_requests: Vec::new(),
            tickets: vec![ticket_v2],
            partial_errors: Vec::new(),
        })?);

        assert!(!finished_without_pr_matches_current_tickets(
            &state, &decision
        ));
        let mut stale_events = BTreeSet::new();
        let mut stale_guards = BTreeMap::new();
        record_state_handled_guards(
            &state,
            &PlanPolicy::default(),
            &mut stale_events,
            &mut stale_guards,
        );
        assert!(!stale_guards.contains_key("issue:acme/service#7"));
        Ok(())
    }

    #[test]
    fn published_ticket_revision_maps_to_merged_pr_across_publication_signals()
    -> Result<(), Box<dyn Error>> {
        let at = "2026-12-16T11:00:00Z";
        let policy = PlanPolicy::default();
        let cases = [
            ("open", false, Vec::new(), HandledGuard::PersistedEvent),
            ("open", true, Vec::new(), HandledGuard::MergedPr),
            ("in_review", false, Vec::new(), HandledGuard::MergedPr),
            ("done", false, Vec::new(), HandledGuard::MergedPr),
            (
                "open",
                false,
                vec![make_pr("open", at)?],
                HandledGuard::MergedPr,
            ),
            (
                "open",
                false,
                vec![make_pr("merged", at)?],
                HandledGuard::MergedPr,
            ),
        ];

        for (ticket_state, has_open_pr, prs, expected) in cases {
            let ticket = make_ticket(ticket_state, has_open_pr, at)?;
            let event = ticket.event_id();
            let mut state = make_state(at, vec![ticket], prs)?;
            complete_decision(&mut state, "issue-start-1", KIND_ISSUE_START, event, at)?;

            assert_eq!(
                handled_ticket_revision_guard(&state, "acme/service#7", &policy),
                expected
            );
            let mut handled_events = BTreeSet::new();
            let mut handled_guards = BTreeMap::new();
            record_state_handled_guards(&state, &policy, &mut handled_events, &mut handled_guards);
            assert_eq!(
                handled_guards.get("issue:acme/service#7").copied(),
                Some(expected)
            );
        }
        Ok(())
    }

    #[test]
    fn status_str_and_source_reference_helpers_cover_expected_inputs() {
        assert_eq!(
            status_str_handled_guard("awaiting_human"),
            Some(HandledGuard::AwaitingHuman)
        );
        assert_eq!(
            status_str_handled_guard("claimed"),
            Some(HandledGuard::DecisionClaimed)
        );
        assert_eq!(
            status_str_handled_guard("sent"),
            Some(HandledGuard::DecisionSent)
        );
        assert_eq!(status_str_handled_guard("pending"), None);
        assert_eq!(status_str_handled_guard("handled"), None);
        assert_eq!(status_str_handled_guard("obsolete"), None);
        assert_eq!(status_str_handled_guard("expired"), None);

        assert_eq!(
            source_reference_ticket_key("github_issues:acme/service#7"),
            Some("acme/service#7")
        );
        assert_eq!(
            source_reference_ticket_key("gitlab_issues:acme/service#42"),
            Some("acme/service#42")
        );
        assert_eq!(source_reference_ticket_key("linear:ENG-10"), Some("ENG-10"));
        assert_eq!(source_reference_ticket_key("github:acme/service#9"), None);
    }
}
