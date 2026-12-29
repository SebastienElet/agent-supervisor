use std::error::Error;

use agent_supervisor_domain::{ExternalId, Forge, RepositoryId, Timestamp};
use agent_supervisor_planning::{CandidateKind, ForgeRequest, Priority, Reason, Workload};
use agent_supervisor_runtime::plan::plan;
use agent_supervisor_store::planning::PlanState;

use crate::queue_support::{candidate, now, policy, review, snapshot};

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
    let review = review("review")?;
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
    let mut human = candidate("human")?;
    human.priority = Priority::P3;
    human.human_request = Some(ForgeRequest {
        forge: Forge::Github,
        id: ExternalId::parse("comment-one-off")?,
    });
    let mut p0 = candidate("p0")?;
    p0.priority = Priority::P0;
    let mut review = review("review")?;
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
