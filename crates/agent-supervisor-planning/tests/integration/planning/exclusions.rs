use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{RepositoryId, Timestamp};
use agent_supervisor_planning::{
    Candidate, CapacityCaps, NonLaunchingAction, NonLaunchingStep, Reason, RepositoryPolicy,
    RepositoryRule, plan,
};

use super::support::{
    PolicyFixture, StateFixture, TestResult, base_snapshot, repo, test_candidate, ts, wide_caps,
};

fn scored_issue(
    id: &str,
    work_id: &str,
    repository: &RepositoryId,
    score: i64,
    now: &Timestamp,
) -> Candidate {
    let mut candidate = test_candidate(id, work_id, repository, now);
    candidate.step_score = Some(score);
    candidate.author = Some("work-bot".to_owned());
    candidate.assignees = vec!["work-bot".to_owned()];
    candidate
}

#[test]
fn non_launching_workflow_steps_stay_visible_without_consuming_slots() -> TestResult {
    let now = ts("2026-12-15T14:00:00Z")?;
    let repo_alpha = repo("acme-corp/alpha")?;
    let repo_beta = repo("acme-corp/beta")?;
    let repo_service = repo("acme-corp/service")?;
    let mut policy_fixture =
        PolicyFixture::trusted(&["acme-corp/alpha", "acme-corp/beta", "acme-corp/service"])?
            .with_caps(CapacityCaps {
                active_agents: 1,
                open_tasks: 1,
                active_per_repo: 1,
                new_starts_per_pass: 1,
            });
    for rule in policy_fixture.repositories.values_mut() {
        rule.user = Some("work-bot".to_owned());
    }
    let state_fixture = StateFixture::default();
    let policy = policy_fixture.as_policy();
    let state = state_fixture.as_state();

    let mut snapshot = base_snapshot::<String>(vec![
        scored_issue("cand-agent", "acme-corp/service#1", &repo_service, 60, &now),
        scored_issue("cand-wait", "acme-corp/alpha#2", &repo_alpha, 999, &now),
        scored_issue("cand-human", "acme-corp/beta#3", &repo_beta, 998, &now),
    ]);
    snapshot.default_provider_pool = Some("codex".to_owned());
    snapshot.non_launching_steps = BTreeMap::from([
        (
            "cand-wait".to_owned(),
            NonLaunchingStep {
                action: NonLaunchingAction::Wait,
                workflow: "ticket".to_owned(),
                step: "wait".to_owned(),
            },
        ),
        (
            "cand-human".to_owned(),
            NonLaunchingStep {
                action: NonLaunchingAction::Human,
                workflow: "ticket".to_owned(),
                step: "human".to_owned(),
            },
        ),
    ]);

    let result = plan(&snapshot, &policy, &state, &now)?;
    let first = result.items.first().ok_or("first item")?;
    let second = result.items.get(1).ok_or("second item")?;
    let third = result.items.get(2).ok_or("third item")?;
    assert_eq!(first.candidate.id, "cand-wait");
    assert_eq!(first.reason, Reason::WorkflowWait);
    assert!(!first.excluded());
    assert_eq!(first.provider_pool, None);
    assert_eq!(first.explanation, "WAIT workflow step ticket.wait (wait)");
    assert_eq!(second.candidate.id, "cand-human");
    assert_eq!(second.reason, Reason::WorkflowHuman);
    assert!(!second.excluded());
    assert_eq!(second.provider_pool, None);
    assert_eq!(
        second.explanation,
        "HUMAN workflow step ticket.human (human)"
    );
    assert_eq!(third.candidate.id, "cand-agent");
    assert_eq!(third.reason, Reason::Selected);
    assert_eq!(third.explanation, "READY");

    snapshot.quota_used_percent = None;
    let no_quota = plan(&snapshot, &policy, &state, &now)?;
    assert_eq!(
        no_quota.items.first().map(|item| item.reason),
        Some(Reason::WorkflowWait)
    );
    assert_eq!(
        no_quota.items.get(1).map(|item| item.reason),
        Some(Reason::WorkflowHuman)
    );
    assert_eq!(
        no_quota.items.get(2).map(|item| item.reason),
        Some(Reason::QuotaUnknown)
    );
    Ok(())
}

#[test]
fn static_exclusions_and_handled_state_take_precedence_over_degraded_availability() -> TestResult {
    let now = ts("2026-12-15T14:00:00Z")?;
    let service = repo("acme/service")?;
    let mut policy_fixture = PolicyFixture::trusted(&[])?.with_caps(wide_caps());
    policy_fixture.repositories.insert(
        service.clone(),
        RepositoryRule {
            policy: RepositoryPolicy::Assigned,
            user: Some("alice".into()),
            active_cap: None,
        },
    );

    let make = |id: &str, work_id: &str| {
        let mut candidate = test_candidate(id, work_id, &service, &now);
        candidate.available = false;
        candidate.author = Some("teammate".into());
        candidate.assignees = vec!["alice".into()];
        candidate
    };

    let mut unassigned = make("issue:acme/service#1", "acme/service#1");
    unassigned.assignees.clear();

    let mut assigned_elsewhere = make("issue:acme/service#2", "acme/service#2");
    assigned_elsewhere.assignees = vec!["bob".into()];

    let mut closed = make("issue:acme/service#3", "acme/service#3");
    closed.open = false;

    let mut no_agent = make("issue:acme/service#4", "acme/service#4");
    no_agent.labels.push("no-agent".into());

    let mut needs_design = make("issue:acme/service#5", "acme/service#5");
    needs_design.labels.push("needs-design".into());

    let mut linked_pr = make("issue:acme/service#6", "acme/service#6");
    linked_pr.linked_pr = true;

    let snapshot = base_snapshot::<()>(vec![
        unassigned,
        assigned_elsewhere,
        closed,
        no_agent,
        needs_design,
        linked_pr,
        make("issue:acme/service#7", "acme/service#7"),
        make("issue:acme/service#8", "acme/service#8"),
        make("issue:acme/service#9", "acme/service#9"),
    ]);
    let mut state_fixture = StateFixture::default();
    state_fixture.handled_events = BTreeSet::from(["issue:acme/service#7".to_owned()]);
    state_fixture.ignored_work = BTreeSet::from(["acme/service#8".to_owned()]);

    let result = plan(
        &snapshot,
        &policy_fixture.as_policy(),
        &state_fixture.as_state(),
        &now,
    )?;
    let by_id: BTreeMap<_, _> = result
        .items
        .iter()
        .map(|item| (item.candidate.id.as_str(), item.reason))
        .collect();
    assert_eq!(
        by_id.get("issue:acme/service#1"),
        Some(&Reason::NotAssigned)
    );
    assert_eq!(
        by_id.get("issue:acme/service#2"),
        Some(&Reason::AssignedElsewhere)
    );
    assert_eq!(by_id.get("issue:acme/service#3"), Some(&Reason::Closed));
    assert_eq!(by_id.get("issue:acme/service#4"), Some(&Reason::NoAgent));
    assert_eq!(
        by_id.get("issue:acme/service#5"),
        Some(&Reason::NeedsDesign)
    );
    assert_eq!(by_id.get("issue:acme/service#6"), Some(&Reason::LinkedPr));
    assert_eq!(by_id.get("issue:acme/service#7"), Some(&Reason::Handled));
    assert_eq!(by_id.get("issue:acme/service#8"), Some(&Reason::Ignored));
    assert_eq!(by_id.get("issue:acme/service#9"), Some(&Reason::Degraded));
    Ok(())
}

#[test]
fn open_linked_pr_takes_precedence_over_cleanup_closed_guard() -> TestResult {
    let now = ts("2026-12-16T11:00:00Z")?;
    let repository = repo("acme/service")?;
    let mut policy_fixture = PolicyFixture::trusted(&["acme/service"])?.with_caps(wide_caps());
    policy_fixture.repositories.insert(
        repository.clone(),
        RepositoryRule {
            policy: RepositoryPolicy::Assigned,
            user: Some("work-bot".to_owned()),
            active_cap: None,
        },
    );
    let mut linked = test_candidate("issue:acme/service#7", "acme/service#7", &repository, &now);
    linked.assignees = vec!["work-bot".to_owned()];
    linked.linked_pr = true;
    let snapshot = base_snapshot::<()>(vec![linked]);
    let mut state_fixture = StateFixture::default();
    state_fixture.closed_ticket_starts = BTreeSet::from(["acme/service#7".to_owned()]);
    state_fixture.closed_ticket_guards.insert(
        "acme/service#7".to_owned(),
        agent_supervisor_planning::HandledGuard::CleanupClosed,
    );

    let result = plan(
        &snapshot,
        &policy_fixture.as_policy(),
        &state_fixture.as_state(),
        &now,
    )?;
    let item = result
        .items
        .iter()
        .find(|item| item.candidate.work_id == "acme/service#7")
        .ok_or("candidate")?;
    assert_eq!(item.reason, Reason::LinkedPr);
    assert_eq!(item.handled_guard, None);
    Ok(())
}
