use std::fmt::Write;

use super::*;
use crate::dispatch::dispatch_support::{REPO, SHA};
use agent_supervisor_domain::{AdapterResultInput, RepositoryId};
use agent_supervisor_planning::{CandidateKind, Reason};
use agent_supervisor_runtime::run::RunReport;
use serde_json::{Value, json};

struct BitbucketSource(AdapterResult);

impl AdapterSource for BitbucketSource {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Bitbucket
    }

    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        _now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.0.clone())
    }
}

fn configure_yield(h: &mut Harness, yield_setting: Option<&str>) -> TestResult {
    let path = h.root.join("config.toml");
    let base = fs::read_to_string(&path)?;
    let repo_line = yield_setting
        .map(|mode| format!("review_yield = \"{mode}\"\n"))
        .unwrap_or_default();
    let mut config = format!(
        "{base}\n{repo_line}[caps]\nactive_agents = 1\nactive_per_repo = 1\nnew_starts_per_pass = 1\n"
    );
    write!(
        config,
        r#"
[profiles.reviewer]
harness = "codex"
provider_pool = "codex"

[workflows.ticket.steps.review]
on = ["review_requested"]
priority = 100
action = "agent"
profile = "reviewer"
prompt = "prompts/review.md"
variables = ["pr.head"]
required_variables = ["pr.head"]
"#
    )?;
    fs::write(h.root.join("prompts/review.md"), "Review head {{pr.head}}")?;
    fs::write(path, config)?;
    h.config()?.configure_policy(&mut h.policy)?;
    Ok(())
}

fn github_source_with_reviewers(
    h: &Harness,
    requested: Option<&[&str]>,
    assignments: Option<&Value>,
) -> Result<Source, Box<dyn std::error::Error>> {
    let mut adapter: AdapterResultInput = serde_json::from_value(serde_json::to_value(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?,
    )?)?;
    adapter.pull_requests = vec![serde_json::from_value(json!({
        "forge": "github",
        "repository": REPO,
        "number": 7,
        "title": "Review target",
        "state": "open",
        "is_draft": false,
        "head_sha": SHA,
        "author": "contributor",
        "destination_branch": "develop",
        "updated_at": now()?.as_str(),
        "ci_runs": [],
        "reviews": [],
        "comments": [],
        "threads": [],
        "tasks": [],
        "requested_reviewers": requested,
        "reviewer_assignments": assignments,
    }))?];
    Ok(Source(AdapterResult::new(adapter)?))
}

fn graphql_recheck(head: &str, has_next_page: bool, reviewers: &[Value]) -> Value {
    json!({
        "data": {
            "repository": {
                "nameWithOwner": REPO,
                "pullRequest": {
                    "headRefOid": head,
                    "baseRefName": "develop",
                    "state": "OPEN",
                    "isDraft": false,
                    "author": { "login": "contributor" },
                    "reviewRequests": {
                        "pageInfo": { "hasNextPage": has_next_page },
                        "nodes": reviewers
                    }
                }
            }
        }
    })
}

fn user_reviewer(login: &str, id: u64) -> Value {
    json!({
        "requestedReviewer": {
            "__typename": "User",
            "login": login,
            "databaseId": id
        }
    })
}

fn save(h: &Harness) -> TestResult {
    let lock = h.lock()?;
    lock.save_state(&h.state)?;
    lock.release()?;
    Ok(())
}

fn dispatcher(h: &Harness) -> Result<WorkflowDispatcher<Commands>, Box<dyn std::error::Error>> {
    Ok(WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    })
}

fn run(
    h: &Harness,
    source: &dyn AdapterSource,
    dispatcher: &WorkflowDispatcher<Commands>,
    minute: u8,
) -> Result<RunReport, RunError> {
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    run_pass_with_planning(
        &h.store,
        Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z")).map_err(RunError::Validation)?,
        &dispatcher.commands,
        &[source],
        &Quota,
        dispatcher,
        &policies,
    )
}

#[test]
fn default_disabled_policy_launches_review_even_when_other_reviewers_are_assigned() -> TestResult {
    let mut h = Harness::new(false)?;
    configure_yield(&mut h, None)?;
    let source = github_source_with_reviewers(&h, Some(&["work-bot", "casey"]), None)?;
    save(&h)?;
    let disp = dispatcher(&h)?;
    disp.commands.has_agent.set(false);

    let report = run(&h, &source, &disp, 12)?;
    assert_eq!(report.sent_decisions.len(), 1);
    let plan = report.plan.ok_or("plan")?;
    assert_eq!(
        plan.selected().next().map(|c| c.kind),
        Some(CandidateKind::Review)
    );
    assert!(
        disp.commands
            .calls
            .borrow()
            .iter()
            .any(|(_, args)| args.iter().any(|arg| arg.contains("Review head")))
    );
    Ok(())
}

#[test]
fn sole_reviewer_with_grouped_aliases_proceeds_under_enabled_policy() -> TestResult {
    for mode in ["defer", "withdraw"] {
        let mut h = Harness::new(false)?;
        configure_yield(&mut h, Some(mode))?;
        let assignments = json!([{"aliases": ["work-bot", "1001"], "login": "work-bot"}]);
        let source =
            github_source_with_reviewers(&h, Some(&["work-bot", "1001"]), Some(&assignments))?;
        save(&h)?;
        let disp = dispatcher(&h)?;
        disp.commands.has_agent.set(false);

        let report = run(&h, &source, &disp, 12)?;
        assert_eq!(report.sent_decisions.len(), 1);
        let plan = report.plan.ok_or("plan")?;
        assert_eq!(
            plan.selected().next().map(|c| c.kind),
            Some(CandidateKind::Review)
        );
        assert!(
            !disp
                .commands
                .calls
                .borrow()
                .iter()
                .any(|(_, args)| args.iter().any(|arg| arg == "DELETE"))
        );
    }
    Ok(())
}

#[test]
fn multiple_reviewers_yield_records_reason_and_leaves_capacity_for_other_work() -> TestResult {
    let mut h = Harness::new(false)?;
    configure_yield(&mut h, Some("defer"))?;
    let assignments = json!([
        {"aliases": ["work-bot", "1001"], "login": "work-bot"},
        {"aliases": ["casey", "2002"], "login": "casey"}
    ]);
    let source =
        github_source_with_reviewers(&h, Some(&["work-bot", "casey"]), Some(&assignments))?;
    save(&h)?;
    let disp = dispatcher(&h)?;
    disp.commands.has_agent.set(false);

    let report = run(&h, &source, &disp, 12)?;
    let plan = report.plan.ok_or("plan")?;
    let review_item = plan
        .items
        .iter()
        .find(|item| item.candidate.kind == CandidateKind::Review)
        .ok_or("review item")?;
    assert_eq!(review_item.reason, Reason::ReviewYielded);
    assert!(
        review_item.explanation.contains("casey"),
        "expected explanation to name other reviewer, got: {}",
        review_item.explanation
    );
    assert_eq!(
        plan.selected().next().map(|c| c.kind),
        Some(CandidateKind::Issue),
        "yielding must leave start capacity available for eligible issue work"
    );
    assert_eq!(report.sent_decisions.len(), 1);
    assert!(
        !disp
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(_, args)| args.iter().any(|arg| arg.contains("Review head")))
    );
    assert!(
        !disp
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(_, args)| args.iter().any(|arg| arg == "DELETE"))
    );
    Ok(())
}

#[test]
fn incomplete_reviewer_data_defers_safely_and_leaves_capacity_available() -> TestResult {
    let mut h = Harness::new(false)?;
    configure_yield(&mut h, Some("defer"))?;
    let source = github_source_with_reviewers(&h, None, None)?;
    save(&h)?;
    let disp = dispatcher(&h)?;
    disp.commands.has_agent.set(false);

    let report = run(&h, &source, &disp, 12)?;
    let plan = report.plan.ok_or("plan")?;
    let review_item = plan
        .items
        .iter()
        .find(|item| item.candidate.kind == CandidateKind::Review)
        .ok_or("incomplete review item")?;
    assert_eq!(review_item.reason, Reason::ReviewersIncomplete);
    assert!(
        review_item.explanation.contains("incomplete"),
        "expected incomplete reviewer explanation, got: {}",
        review_item.explanation
    );
    assert_eq!(
        plan.selected().next().map(|c| c.kind),
        Some(CandidateKind::Issue)
    );
    assert_eq!(report.sent_decisions.len(), 1);
    assert!(
        !disp
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(_, args)| args.iter().any(|arg| arg.contains("Review head")))
    );
    Ok(())
}

#[test]
fn pre_dispatch_recheck_skips_late_assignment_incomplete_or_moved_head_without_spending_slot()
-> TestResult {
    let both = [
        user_reviewer("work-bot", 1001),
        user_reviewer("casey", 2002),
    ];
    let sole = [user_reviewer("work-bot", 1001)];
    let cases = [
        (
            "defer",
            Ok(graphql_recheck(SHA, false, &both)),
            false,
            false,
        ),
        (
            "withdraw",
            Ok(graphql_recheck(SHA, false, &both)),
            true,
            true,
        ),
        ("defer", Ok(graphql_recheck(SHA, true, &sole)), false, false),
        (
            "defer",
            Err("github api unreachable".to_owned()),
            false,
            false,
        ),
        (
            "defer",
            Ok(graphql_recheck(
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                false,
                &sole,
            )),
            false,
            false,
        ),
    ];
    for (mode, response, expect_delete, expect_obsolete) in cases {
        let mut h = Harness::new(false)?;
        configure_yield(&mut h, Some(mode))?;
        let source = github_source_with_reviewers(&h, Some(&["work-bot"]), None)?;
        save(&h)?;
        let disp = dispatcher(&h)?;
        disp.commands.has_agent.set(false);
        disp.commands
            .reviewer_recheck_responses
            .borrow_mut()
            .push_back(response);
        *disp.commands.withdrawal_response.borrow_mut() =
            Ok(json!({"requested_reviewers": [{"login": "casey"}]}));

        let report = run(&h, &source, &disp, 12)?;
        assert!(report.sent_decisions.is_empty());
        assert_eq!(report.counters.wakeups, 0);
        let state = h.store.load_state()?.ok_or("state")?;
        assert!(state.planning().direct_reviews.is_empty());
        assert!(state.planning().executions.is_empty());
        assert!(state.planning().wakeups.is_empty());
        assert!(
            !disp
                .commands
                .calls
                .borrow()
                .iter()
                .any(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"))
        );
        let delete_calls: Vec<_> = disp
            .commands
            .calls
            .borrow()
            .iter()
            .filter(|(_, args)| args.iter().any(|arg| arg == "DELETE"))
            .cloned()
            .collect();
        assert_eq!(delete_calls.len(), usize::from(expect_delete));
        if expect_delete {
            let args = &delete_calls.first().ok_or("delete call")?.1;
            assert!(args.iter().any(|arg| arg == "reviewers[]=work-bot"));
            assert!(!args.iter().any(|arg| arg.contains("casey")));
        }
        assert_eq!(
            state.history().iter().any(|decision| {
                decision.kind().as_str() == "review_requested"
                    && decision.status() == DecisionStatus::Obsolete
            }),
            expect_obsolete
        );
    }
    Ok(())
}

#[test]
fn late_assignment_during_running_review_surfaces_overlap_and_blocks_retries() -> TestResult {
    let mut h = Harness::new(false)?;
    configure_yield(&mut h, Some("defer"))?;
    let sole_source = github_source_with_reviewers(&h, Some(&["work-bot"]), None)?;
    save(&h)?;
    let disp = dispatcher(&h)?;
    disp.commands.has_agent.set(false);

    let first = run(&h, &sole_source, &disp, 12)?;
    assert_eq!(first.sent_decisions.len(), 1);
    let review_id = first.sent_decisions.first().ok_or("review id")?.clone();

    let assignments = json!([
        {"aliases": ["work-bot", "1001"], "login": "work-bot"},
        {"aliases": ["casey", "2002"], "login": "casey"}
    ]);
    let overlap_source =
        github_source_with_reviewers(&h, Some(&["work-bot", "casey"]), Some(&assignments))?;
    let mid_run = run(&h, &overlap_source, &disp, 14)?;
    assert!(mid_run.sent_decisions.is_empty());
    let state = h.store.load_state()?.ok_or("state")?;
    let parked = state.active_decision(&review_id).ok_or("parked overlap")?;
    assert_eq!(parked.status(), DecisionStatus::AwaitingHuman);
    let overlap_reason = parked
        .transitions()
        .last()
        .and_then(|t| t.reason())
        .map(|r| r.as_str().to_owned())
        .ok_or("overlap reason")?;
    assert!(
        overlap_reason.contains("Another reviewer was assigned during an active review")
            && overlap_reason.contains("casey"),
        "unexpected overlap reason: {overlap_reason}"
    );
    let mid_plan = mid_run.plan.ok_or("mid plan")?;
    assert!(mid_plan.items.iter().any(
        |item| item.candidate.id == review_id.as_str() && item.reason == Reason::ReviewOverlap
    ));

    disp.commands.completion.set(Some(1));
    "done".clone_into(&mut disp.commands.status.borrow_mut());
    let after_stop = run(&h, &overlap_source, &disp, 20)?;
    assert!(
        !after_stop.sent_decisions.contains(&review_id),
        "overlap review must not retry after agent stops without verdict"
    );
    let final_state = h.store.load_state()?.ok_or("final state")?;
    assert_eq!(
        final_state
            .active_decision(&review_id)
            .ok_or("still parked")?
            .status(),
        DecisionStatus::AwaitingHuman
    );
    assert_eq!(
        final_state
            .planning()
            .direct_reviews
            .values()
            .next()
            .ok_or("direct review")?
            .attempts,
        1
    );
    assert_eq!(
        disp.commands
            .calls
            .borrow()
            .iter()
            .filter(|(_, args)| args.iter().any(|arg| arg.contains("Review head")))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn github_withdraw_removes_only_configured_account_and_frees_capacity() -> TestResult {
    let mut h = Harness::new(false)?;
    configure_yield(&mut h, Some("withdraw"))?;
    let assignments = json!([
        {"aliases": ["work-bot", "1001"], "login": "work-bot"},
        {"aliases": ["casey", "2002"], "login": "casey"}
    ]);
    let source =
        github_source_with_reviewers(&h, Some(&["work-bot", "casey"]), Some(&assignments))?;
    save(&h)?;
    let disp = dispatcher(&h)?;
    disp.commands.has_agent.set(false);
    disp.commands
        .reviewer_recheck_responses
        .borrow_mut()
        .push_back(Ok(graphql_recheck(
            SHA,
            false,
            &[
                user_reviewer("work-bot", 1001),
                user_reviewer("casey", 2002),
            ],
        )));
    *disp.commands.withdrawal_response.borrow_mut() =
        Ok(json!({"requested_reviewers": [{"login": "casey"}]}));

    let report = run(&h, &source, &disp, 12)?;
    assert_eq!(report.sent_decisions.len(), 1);
    let plan = report.plan.ok_or("plan")?;
    assert_eq!(
        plan.selected().next().map(|c| c.kind),
        Some(CandidateKind::Issue)
    );
    let gh_deletes: Vec<_> = disp
        .commands
        .calls
        .borrow()
        .iter()
        .filter(|(prog, args)| prog == "gh" && args.iter().any(|arg| arg == "DELETE"))
        .cloned()
        .collect();
    assert_eq!(gh_deletes.len(), 1);
    assert!(
        gh_deletes
            .first()
            .ok_or("gh delete")?
            .1
            .iter()
            .any(|arg| arg == "reviewers[]=work-bot")
    );
    let state = h.store.load_state()?.ok_or("state")?;
    assert!(state.history().iter().any(|decision| {
        decision.kind().as_str() == "review_requested"
            && decision.status() == DecisionStatus::Obsolete
            && decision
                .transitions()
                .last()
                .and_then(|t| t.reason())
                .is_some_and(|r| r.as_str().contains("withdrew"))
    }));
    Ok(())
}

#[test]
fn bitbucket_cloud_withdraw_policy_defers_safely_without_writing() -> TestResult {
    let mut bb = Harness::new(false)?;
    configure_yield(&mut bb, Some("withdraw"))?;
    let path = bb.root.join("config.toml");
    let config = fs::read_to_string(&path)?.replace("forge = \"github\"", "forge = \"bitbucket\"");
    fs::write(&path, config)?;
    let mut bb_cfg = bb.config()?;
    let entry = bb_cfg
        .repositories
        .get_mut(&RepositoryId::parse(REPO)?)
        .ok_or("repo entry")?;
    entry.forge = agent_supervisor_config::WorkflowForge::Bitbucket;
    bb_cfg.configure_policy(&mut bb.policy)?;

    let bot_uuid = "{11111111-1111-1111-1111-111111111111}";
    let casey_uuid = "{22222222-2222-2222-2222-222222222222}";
    let bb_adapter = AdapterResult::new(serde_json::from_value(json!({
        "schema_version": agent_supervisor_domain::SCHEMA_VERSION,
        "adapter": "bitbucket",
        "collected_at": now()?.as_str(),
        "api_consumption": {"unit": "requests", "consumed": 1, "remaining": null, "limit": 1000, "reset_at": null},
        "pull_requests": [{
            "forge": "bitbucket",
            "repository": REPO,
            "number": 7,
            "title": "Bitbucket review target",
            "state": "open",
            "is_draft": false,
            "head_sha": SHA,
            "author": "{33333333-3333-3333-3333-333333333333}",
            "destination_branch": "develop",
            "updated_at": now()?.as_str(),
            "ci_runs": [],
            "reviews": [],
            "requested_reviewers": [bot_uuid],
            "reviewer_assignments": [
                {"aliases": [bot_uuid], "login": null},
                {"aliases": [casey_uuid], "login": null}
            ],
            "review_viewer": bot_uuid,
            "comments": [],
            "threads": [],
            "tasks": []
        }],
        "tickets": [],
        "partial_errors": []
    }))?)?;
    bb.state.upsert_adapter(bb_adapter.clone());
    save(&bb)?;

    let bb_disp = WorkflowDispatcher {
        config: bb_cfg,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    bb_disp.commands.has_agent.set(false);
    bb_disp
        .commands
        .bkt_responses
        .borrow_mut()
        .push_back(Ok(json!({
            "id": 7,
            "state": "OPEN",
            "draft": false,
            "source": {"commit": {"hash": SHA}},
            "destination": {"branch": {"name": "develop"}, "repository": {"full_name": REPO}},
            "author": {"uuid": "{33333333-3333-3333-3333-333333333333}"},
            "reviewers": [{"uuid": bot_uuid}, {"uuid": casey_uuid}]
        })));
    let bb_source = BitbucketSource(bb_adapter);
    let bb_report = run(&bb, &bb_source, &bb_disp, 12)?;
    let bb_plan = bb_report.plan.ok_or("bb plan")?;
    let bb_review = bb_plan
        .items
        .iter()
        .find(|item| item.candidate.kind == CandidateKind::Review)
        .ok_or("bb review")?;
    assert_eq!(bb_review.reason, Reason::ReviewYielded);
    assert!(
        !bb_disp
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(prog, args)| prog == "bkt" && args.iter().any(|a| a == "PUT" || a == "DELETE")),
        "Bitbucket Cloud must never issue a PUT/DELETE reviewer update"
    );
    assert!(
        !bb_disp
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(_, args)| args.iter().any(|arg| arg.contains("Review head")))
    );
    Ok(())
}
