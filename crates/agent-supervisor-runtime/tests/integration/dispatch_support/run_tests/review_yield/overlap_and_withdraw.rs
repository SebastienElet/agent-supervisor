use agent_supervisor_domain::RepositoryId;
use agent_supervisor_planning::{CandidateKind, Reason};
use serde_json::json;

use super::*;

#[test]
fn late_assignment_during_running_review_surfaces_overlap_and_blocks_retries() -> TestResult {
    let mut h = Harness::new(false)?;
    configure_yield(&mut h, Some("defer"))?;
    let sole_source = github_source_with_reviewers(&h, Some(&["work-bot"]), None)?;
    h.save_state()?;
    let disp = h.dispatcher()?;
    disp.commands.has_agent.set(false);

    let first = run_review_pass(&h, &sole_source, &disp, 12)?;
    assert_eq!(first.sent_decisions.len(), 1);
    let review_id = first.sent_decisions.first().ok_or("review id")?.clone();

    let assignments = json!([
        {"aliases": ["work-bot", "1001"], "login": "work-bot"},
        {"aliases": ["casey", "2002"], "login": "casey"}
    ]);
    let overlap_source =
        github_source_with_reviewers(&h, Some(&["work-bot", "casey"]), Some(&assignments))?;
    let mid_run = run_review_pass(&h, &overlap_source, &disp, 14)?;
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
    assert!(mid_plan.items.iter().any(|item| {
        item.candidate.id == review_id.as_str() && item.reason == Reason::ReviewOverlap
    }));

    finish_session(&disp, 1);
    let after_stop = run_review_pass(&h, &overlap_source, &disp, 20)?;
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
    h.save_state()?;
    let disp = h.dispatcher()?;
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

    let report = run_review_pass(&h, &source, &disp, 12)?;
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
    bb.save_state()?;

    let bb_disp = dispatch_support::harness::dispatcher_with(bb_cfg, Commands::default());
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
    let bb_source = Source(bb_adapter);
    let bb_report = run_review_pass(&bb, &bb_source, &bb_disp, 12)?;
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
