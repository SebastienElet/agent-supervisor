use crate::queue_support;
use agent_supervisor_planning::CandidateKind;
use agent_supervisor_runtime::plan::plan;
use agent_supervisor_store::planning::PlanState;
use queue_support::{candidate, now, policy, snapshot};
use std::error::Error;

#[test]
fn one_launch_per_pass_includes_resumes_and_ci_fixes() -> Result<(), Box<dyn Error>> {
    let mut policy = policy()?;
    policy.caps.active_per_repo = 3;
    let mut ci = candidate("ci")?;
    ci.kind = CandidateKind::CiFix;
    let mut resume = candidate("resume")?;
    resume.kind = CandidateKind::Resume;
    let result = plan(
        &snapshot(vec![resume, ci]),
        &policy,
        &PlanState::default(),
        &now()?,
    )?;
    assert_eq!(
        result
            .selected()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        ["ci"]
    );
    Ok(())
}

#[test]
fn review_precedes_ticket_and_busy_review_yields_to_another_repository()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::RepositoryId;
    use agent_supervisor_planning::{Reason, Workload};
    let review = queue_support::review("review")?;
    let mut ticket = candidate("ticket")?;
    let web = RepositoryId::parse("acme-corp/web")?;
    ticket.repository = Some(web.clone());
    let mut policy = policy()?;
    policy.repositories.insert(
        web,
        policy.repositories.values().next().ok_or("rule")?.clone(),
    );
    let mut input = snapshot(vec![ticket, review]);
    let state = PlanState::default();
    let first = plan(&input, &policy, &state, &now()?)?;
    assert_eq!(
        first
            .selected()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        ["review"]
    );
    input.workload.push(Workload {
        work_id: "busy".into(),
        repository: Some(RepositoryId::parse("acme-corp/service")?),
        active_slots: 1,
        manual_slots: 0,
        provider_pool: None,
    });
    let second = plan(&input, &policy, &state, &now()?)?;
    assert_eq!(
        second.items.first().ok_or("review")?.reason,
        Reason::RepositoryCapacity
    );
    assert_eq!(
        second
            .selected()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        ["ticket"]
    );
    Ok(())
}

#[test]
fn all_ordering_keys_are_lexicographic_and_simulation_is_deterministic()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::{ExternalId, Forge, RepositoryId, Timestamp};
    use agent_supervisor_planning::{ForgeRequest, Priority};
    let mut human = candidate("human")?;
    human.priority = Priority::P3;
    human.human_request = Some(ForgeRequest {
        forge: Forge::Github,
        id: ExternalId::parse("comment-one-off")?,
    });
    let mut p0 = candidate("p0")?;
    p0.priority = Priority::P0;
    let mut review = queue_support::review("review")?;
    review.priority = Priority::P3;
    let mut ci = candidate("ci")?;
    ci.kind = CandidateKind::CiFix;
    ci.priority = Priority::P1;
    let mut resume = candidate("resume")?;
    resume.kind = CandidateKind::Resume;
    let mut linear = candidate("linear")?;
    linear.kind = CandidateKind::LinearIssue;
    let mut high = candidate("high")?;
    high.priority = Priority::P1;
    let mut low = candidate("low")?;
    low.priority = Priority::P3;
    let mut old = candidate("old")?;
    old.queued_at = Timestamp::parse("2026-12-14T14:00:00Z")?;
    let mut a = candidate("a")?;
    a.work_id = "zzz".into();
    let mut z = candidate("z")?;
    z.work_id = "aaa".into();
    a.repository = Some(RepositoryId::parse("acme-corp/zzz")?);
    let mut policy = policy()?;
    policy.repositories.insert(
        a.repository.clone().ok_or("repository")?,
        policy.repositories.values().next().ok_or("rule")?.clone(),
    );
    policy.linear_targets.insert(
        linear.work_id.clone(),
        vec![RepositoryId::parse("acme-corp/service")?],
    );
    let mut input = snapshot(vec![
        z, old, high, linear, ci, review, p0, human, resume, low, a,
    ]);
    let state = PlanState::default();
    let first = plan(&input, &policy, &state, &now()?)?;
    assert_eq!(
        first
            .items
            .iter()
            .map(|item| item.candidate.id.as_str())
            .collect::<Vec<_>>(),
        [
            "human", "p0", "review", "ci", "resume", "linear", "high", "old", "a", "z", "low"
        ]
    );
    assert_eq!(plan(&input, &policy, &state, &now()?)?, first);
    input.candidates.reverse();
    assert_eq!(plan(&input, &policy, &state, &now()?)?, first);
    Ok(())
}

#[test]
fn configurable_scores_and_resolved_step_scores_change_selection() -> Result<(), Box<dyn Error>> {
    let mut policy: agent_supervisor_runtime::plan::PlanPolicy =
        serde_json::from_str(r#"{"step_scores":{"github_ticket":101}}"#)?;
    policy.repositories = queue_support::policy()?.repositories;
    let mut input = snapshot(vec![queue_support::review("review")?, candidate("ticket")?]);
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
    assert!(
        serde_json::from_str::<agent_supervisor_runtime::plan::PlanPolicy>(
            r#"{"step_scores":{"unknown":4}}"#
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn linear_requires_one_target_and_ambiguity_requests_arbitration() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::RepositoryId;
    use agent_supervisor_planning::{Reason, RepositoryPolicy};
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
fn several_events_for_one_workflow_share_one_launch() -> Result<(), Box<dyn Error>> {
    let mut ci = candidate("ci")?;
    ci.kind = CandidateKind::CiFix;
    let mut comment = candidate("comment")?;
    comment.kind = CandidateKind::Resume;
    comment.work_id.clone_from(&ci.work_id);
    let input = snapshot(vec![candidate("other-work")?, comment, ci]);
    let result = plan(&input, &policy()?, &PlanState::default(), &now()?)?;
    assert_eq!(
        result
            .selected()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        ["ci", "comment"]
    );
    Ok(())
}

#[test]
fn legacy_snapshot_fields_default_safely_and_invalid_request_facts_are_rejected()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_planning::{Candidate, Priority, Readiness, StepTrigger};
    use serde_json::json;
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
