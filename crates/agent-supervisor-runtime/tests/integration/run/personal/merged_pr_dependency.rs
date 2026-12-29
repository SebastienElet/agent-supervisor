use std::error::Error;

use agent_supervisor_domain::{
    Dependency, DependencyResolution, ExternalId, NonEmptyText, PullRequest, Ticket, TicketInput,
    TicketKey, TicketState, Tracker,
};
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::run::DisabledWakeupDispatcher;
use agent_supervisor_store::store::RunMode;

use crate::runtime_support::{codexbar::StubCodexbar, temp_root::TempRoot, ts};

use super::super::{adapter_result, pr_open, run_with_result, ticket};

#[test]
fn github_merged_pr_does_not_block_open_issue_as_linked_pr_or_resolve_open_dependency()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("run", "github-merged-pr-follow-up")?;
    let store = tmp.store(RunMode::Live);
    let at = "2026-12-15T14:00:00Z";
    let first = ticket("11", "open", at)?;
    let second = Ticket::new(TicketInput {
        scheduling: agent_supervisor_planning::SchedulingMetadata {
            author: Some("acme-user".into()),
            assignees: vec!["acme-user".into()],
            dependencies: vec![Dependency {
                key: "acme/service#11".to_owned(),
                resolution: DependencyResolution::Open,
                forge_lookup: true,
            }],
            complete: true,
            ..Default::default()
        },
        tracker: Tracker::GithubIssues,
        id: ExternalId::parse("12")?,
        key: TicketKey::parse("acme/service#12")?,
        title: NonEmptyText::parse("Dependent GitHub issue")?,
        state: TicketState::parse("open")?,
        updated_at: ts(at)?,
        coordinator: None,
        has_open_pull_request: false,
        comments: Vec::new(),
    })?;
    let mut pr_value = serde_json::to_value(pr_open(42, 'a', at)?.build()?)?;
    let fields = pr_value.as_object_mut().ok_or("pull request fields")?;
    fields.insert(
        "source_branch".to_owned(),
        serde_json::json!("issue-11-part-1"),
    );
    fields.insert("state".to_owned(), serde_json::json!("merged"));
    let merged_pr: PullRequest = serde_json::from_value(pr_value)?;

    let report = run_with_result(
        &store,
        at,
        adapter_result(
            at,
            vec![merged_pr],
            vec![first.clone(), second.clone()],
            Vec::new(),
        )?,
        &StubCodexbar::codex_eligible(),
        &DisabledWakeupDispatcher,
    )?;
    let plan = report.plan.ok_or("plan")?;
    let reason = |work: &str| {
        plan.items
            .iter()
            .find(|item| item.candidate.work_id == work)
            .map(|item| item.reason)
    };
    assert_eq!(reason("acme/service#11"), Some(Reason::Selected));
    assert_eq!(reason("acme/service#12"), Some(Reason::WaitDependency));

    let mut open_pr_value =
        serde_json::to_value(pr_open(43, 'b', "2026-12-15T14:05:00Z")?.build()?)?;
    open_pr_value
        .as_object_mut()
        .ok_or("pull request fields")?
        .insert(
            "source_branch".to_owned(),
            serde_json::json!("issue-11-part-2"),
        );
    let open_pr: PullRequest = serde_json::from_value(open_pr_value)?;
    let with_open = run_with_result(
        &store,
        "2026-12-15T14:05:00Z",
        adapter_result(
            "2026-12-15T14:05:00Z",
            vec![open_pr],
            vec![first, second],
            Vec::new(),
        )?,
        &StubCodexbar::codex_eligible(),
        &DisabledWakeupDispatcher,
    )?;
    let open_plan = with_open.plan.ok_or("plan with open PR")?;
    assert_eq!(
        open_plan
            .items
            .iter()
            .find(|item| item.candidate.work_id == "acme/service#11")
            .map(|item| item.reason),
        Some(Reason::LinkedPr)
    );
    assert_eq!(
        open_plan
            .items
            .iter()
            .find(|item| item.candidate.work_id == "acme/service#12")
            .map(|item| item.reason),
        Some(Reason::WaitDependency)
    );
    Ok(())
}
