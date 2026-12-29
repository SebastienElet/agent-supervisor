use std::{cell::Cell, error::Error};

use agent_supervisor_domain::{AdapterId, AdapterResult, RepositoryId, Timestamp};
use agent_supervisor_planning::{CandidateKind, Reason};
use agent_supervisor_runtime::run::{
    AdapterSource, RunError, WakeupOutcome, run_pass_with_planning,
};
use serde_json::json;

use crate::runtime_support::{codexbar::StubCodexbar, herdr::StaticHerdr, ts};

use super::{Dispatcher, Harness, Source};

struct Linear;

impl AdapterSource for Linear {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Linear
    }

    fn collect(
        &self,
        _previous: Option<&agent_supervisor_domain::ApiConsumption>,
        now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        let conn = |nodes| json!({"nodes":nodes,"pageInfo":{"hasNextPage":false}});
        agent_supervisor_collect::linear::parse_response(&json!({"data":{"issues":conn(json!([{
            "id":"linear-1", "identifier":"ACME-1", "title":"Expose the result", "state":{"type":"unstarted"},
            "createdAt":"2026-12-14T14:00:00Z", "updatedAt":"2026-12-15T14:00:00Z", "priority":3,
            "description":"Expose a result and run the regression.",
            "creator":{"id":"acme-user"}, "assignee":{"id":"acme-user"}, "labels":conn(json!([])), "comments":conn(json!([]))
        }]))}}).to_string(), now).map_err(RunError::Linear)
    }
}

#[test]
fn run_retains_linear_for_arbitration_and_resolves_only_one_target() -> Result<(), Box<dyn Error>> {
    let mut h = Harness::new()?;
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    for (minute, targets, expected) in [
        (0, vec![], Reason::NeedsTriage),
        (
            2,
            vec!["acme-corp/service", "acme-corp/web"],
            Reason::NeedsTriage,
        ),
        (4, vec!["acme-corp/service"], Reason::Selected),
    ] {
        h.policies.planning.linear_targets.insert(
            "ACME-1".into(),
            targets
                .into_iter()
                .map(RepositoryId::parse)
                .collect::<Result<_, _>>()?,
        );
        let report = run_pass_with_planning(
            &h.store,
            Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z"))?,
            &herdr,
            &[&Linear],
            &codexbar,
            &dispatcher,
            &h.policies,
        )?;
        let plan = report.plan.ok_or("plan")?;
        assert_eq!(plan.items.len(), 1);
        let item = plan.items.first().ok_or("Linear item")?;
        assert_eq!(item.reason, expected);
        assert_eq!(item.candidate.kind, CandidateKind::LinearIssue);
    }
    assert_eq!(dispatcher.calls.get(), 0);
    Ok(())
}

#[test]
fn ticket_queue_age_uses_the_durable_enqueue_time() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Skipped),
    };
    h.pass(0, &source, &dispatcher)?;
    let result = h.pass(2, &source, &dispatcher)?;
    let plan = result.plan.ok_or("plan")?;
    assert_eq!(
        plan.items.first().ok_or("item")?.candidate.queued_at,
        ts("2026-12-15T14:00:00Z")?
    );
    Ok(())
}

#[test]
fn assigned_github_issues_start_with_any_body_structure() -> Result<(), Box<dyn Error>> {
    for body in [
        "## Goal\nExpose a result\n## Acceptance criteria\nThe regression passes",
        "Expose a result and run the regression.",
        "",
    ] {
        let h = Harness::new()?;
        let source = Source::new();
        source.edit("body", json!(body))?;
        let dispatcher = Dispatcher {
            store: &h.store,
            calls: Cell::new(0),
            outcome: Some(WakeupOutcome::Sent),
        };
        let report = h.pass(0, &source, &dispatcher)?;
        assert_eq!(
            report
                .plan
                .ok_or("plan")?
                .items
                .first()
                .ok_or("candidate")?
                .reason,
            Reason::Selected
        );
        let report = h.pass(2, &source, &dispatcher)?;
        assert_eq!(report.sent_decisions.len(), 1);
        assert_eq!(dispatcher.calls.get(), 1);
    }
    Ok(())
}
