use std::error::Error;

use agent_supervisor_domain::RepositoryId;
use agent_supervisor_planning::{
    Candidate, CandidateKind, Priority, Readiness, Reason, RepositoryPolicy, StepTrigger,
};
use agent_supervisor_runtime::plan::{PlanPolicy, plan};
use agent_supervisor_store::planning::PlanState;
use serde_json::json;

use crate::queue_support::{candidate, now, policy, review, snapshot};

#[test]
fn configurable_scores_and_resolved_step_scores_change_selection() -> Result<(), Box<dyn Error>> {
    let mut policy: PlanPolicy = serde_json::from_str(r#"{"step_scores":{"github_ticket":101}}"#)?;
    policy.repositories = crate::queue_support::policy()?.repositories;
    let mut input = snapshot(vec![review("review")?, candidate("ticket")?]);
    let state = PlanState::default();
    assert_eq!(
        plan(&input, &policy, &state, &now()?)?
            .selected()
            .next()
            .ok_or("selected")?
            .id,
        "ticket"
    );
    input.candidates.first_mut().ok_or("review")?.step_score = Some(102);
    assert_eq!(
        plan(&input, &policy, &state, &now()?)?
            .selected()
            .next()
            .ok_or("selected")?
            .id,
        "review"
    );
    policy.step_scores.review = i64::MIN;
    input.candidates.first_mut().ok_or("review")?.step_score = Some(i64::MAX);
    assert_eq!(
        plan(&input, &policy, &state, &now()?)?
            .selected()
            .next()
            .ok_or("selected")?
            .id,
        "review"
    );
    assert!(serde_json::from_str::<PlanPolicy>(r#"{"step_scores":{"unknown":4}}"#).is_err());
    Ok(())
}

#[test]
fn linear_requires_one_target_and_ambiguity_requests_arbitration() -> Result<(), Box<dyn Error>> {
    let mut linear = candidate("linear")?;
    linear.kind = CandidateKind::LinearIssue;
    linear.repository = None;
    let work = linear.work_id.clone();
    let service = RepositoryId::parse("acme-corp/service")?;
    let web = RepositoryId::parse("acme-corp/web")?;
    let mut policy = policy()?;
    let input = snapshot(vec![linear]);
    for targets in [vec![], vec![service.clone(), web]] {
        policy.linear_targets.insert(work.clone(), targets);
        let result = plan(&input, &policy, &PlanState::default(), &now()?)?;
        assert_eq!(
            result.items.first().ok_or("item")?.reason,
            Reason::NeedsTriage
        );
        assert!(result.selected().next().is_none());
    }
    policy.linear_targets.insert(work, vec![service.clone()]);
    let result = plan(&input, &policy, &PlanState::default(), &now()?)?;
    assert_eq!(
        result
            .selected()
            .next()
            .ok_or("selected")?
            .repository
            .as_ref(),
        Some(&service)
    );
    policy.repositories.get_mut(&service).ok_or("rule")?.policy = RepositoryPolicy::Observe;
    assert_eq!(
        plan(&input, &policy, &PlanState::default(), &now()?)?
            .items
            .first()
            .ok_or("item")?
            .reason,
        Reason::Observe
    );
    Ok(())
}

#[test]
fn legacy_snapshot_fields_default_safely_and_invalid_request_facts_are_rejected()
-> Result<(), Box<dyn Error>> {
    let mut value = serde_json::to_value(candidate("legacy")?)?;
    let fields = value.as_object_mut().ok_or("candidate")?;
    let age = fields.remove("queued_at").ok_or("queue age")?;
    fields.insert("created_at".into(), age);
    for key in [
        "priority",
        "step_score",
        "human_request",
        "trigger",
        "readiness",
    ] {
        fields.remove(key);
    }
    let decoded: Candidate = serde_json::from_value(value.clone())?;
    assert_eq!(decoded.priority, Priority::P2);
    assert_eq!(decoded.readiness, Readiness::Ready);
    assert_eq!(decoded.trigger, StepTrigger::Automatic);
    assert_eq!(decoded.queued_at, now()?);
    assert_eq!(
        plan(
            &snapshot(vec![decoded]),
            &policy()?,
            &PlanState::default(),
            &now()?
        )?
        .selected()
        .count(),
        1
    );
    for (field, invalid) in [
        ("readiness", json!("unknown")),
        ("trigger", json!({"kind":"review_requested"})),
        ("human_request", json!({"forge":"github", "id":""})),
        (
            "human_request",
            json!({"forge":"unknown", "id":"request-1"}),
        ),
    ] {
        let mut malformed = value.clone();
        malformed
            .as_object_mut()
            .ok_or("candidate")?
            .insert(field.into(), invalid);
        assert!(
            serde_json::from_value::<Candidate>(malformed).is_err(),
            "{field}"
        );
    }
    Ok(())
}
