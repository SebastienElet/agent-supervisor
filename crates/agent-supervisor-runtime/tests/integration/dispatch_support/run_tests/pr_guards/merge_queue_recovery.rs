use agent_supervisor_config::WorkflowForge;
use agent_supervisor_domain::{
    AdapterResult, AdapterResultInput, HerdrId, NonEmptyText, SCHEMA_VERSION,
};
use agent_supervisor_planning::Reason;
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, HumanDecisionContext,
};
use serde_json::{Value, json};

use super::{super::review_support::prompts_sent, *};
use crate::dispatch::dispatch_support::{
    harness::{StaticAdapter, dispatcher_with},
    minute_ts,
};

const HEAD_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const HEAD_C: &str = "cccccccccccccccccccccccccccccccccccccccc";
const BB_REVIEWER: &str = "{reviewer-uuid}";

fn gh_queue(head: &str, approved: bool, enabled: bool, queued: bool) -> Value {
    let nodes = if approved {
        json!([{ "state": "APPROVED", "author": { "login": "work-bot", "databaseId": 1001 } }])
    } else {
        json!([])
    };
    json!({
        "data": {
            "repository": {
                "nameWithOwner": REPO,
                "pullRequest": {
                    "state": "OPEN",
                    "isDraft": false,
                    "headRefOid": head,
                    "baseRefName": "develop",
                    "author": { "login": "contributor" },
                    "isMergeQueueEnabled": enabled,
                    "isInMergeQueue": queued,
                    "latestOpinionatedReviews": {
                        "pageInfo": { "hasNextPage": false },
                        "nodes": nodes
                    }
                }
            }
        }
    })
}

fn gh_source(
    h: &Harness,
    head: &str,
    requested: bool,
    is_draft: bool,
    destination: &str,
    other_reviewer: Option<&str>,
) -> Result<StaticAdapter, Box<dyn std::error::Error>> {
    let mut reviewers = Vec::new();
    if requested {
        reviewers.push("work-bot");
    }
    if let Some(other) = other_reviewer {
        reviewers.push(other);
    }
    github_source_with_pr(
        h,
        json!({
            "forge": "github",
            "repository": REPO,
            "number": 7,
            "title": "Improve behavior",
            "state": "open",
            "is_draft": is_draft,
            "head_sha": head,
            "author": "contributor",
            "destination_branch": destination,
            "updated_at": now()?.as_str(),
            "ci_runs": [],
            "reviews": [],
            "comments": [],
            "threads": [],
            "tasks": [],
            "requested_reviewers": reviewers,
        }),
    )
}

fn configure_pr_fix_review(h: &mut Harness, repo_settings: &str) -> TestResult {
    configure(h, repo_settings, Some("codex"))?;
    let path = h.root.join("config.toml");
    let config = fs::read_to_string(&path)?
        .replace(
            "skills = [\"implement\", \"tdd\"]",
            "skills = [\"implement\", \"tdd\", \"pr-fix\"]",
        )
        .replace(
            "variables = [\"pr.head\"]\nrequired_variables = [\"pr.head\"]",
            "skills = [\"pr-fix\"]\nentry_skill = \"pr-fix\"\nentry_skill_args = \"{{pr.id}} — fix, approve natively, then merge (or enqueue) once qualified\"\nvariables = [\"pr.id\", \"pr.head\"]\nrequired_variables = [\"pr.id\", \"pr.head\"]",
        );
    fs::write(&path, config)?;
    h.config()?.configure_policy(&mut h.policy)?;
    Ok(())
}

fn bitbucket_source(
    head: &str,
    requested: bool,
    destination: &str,
) -> Result<StaticAdapter, Box<dyn std::error::Error>> {
    let requested_reviewers = if requested { vec![BB_REVIEWER] } else { vec![] };
    let input: AdapterResultInput = serde_json::from_value(json!({
        "schema_version": SCHEMA_VERSION,
        "adapter": "bitbucket",
        "collected_at": now()?.as_str(),
        "api_consumption": { "unit": "requests", "consumed": 1, "remaining": 999, "limit": 1000, "reset_at": null },
        "pull_requests": [{
            "forge": "bitbucket",
            "repository": REPO,
            "number": 7,
            "title": "DEMO-1 change",
            "source_branch": "issue-1-workflow",
            "destination_branch": destination,
            "state": "open",
            "is_draft": false,
            "head_sha": head,
            "author": "{author-uuid}",
            "updated_at": now()?.as_str(),
            "ci_runs": [],
            "reviews": [],
            "requested_reviewers": requested_reviewers,
            "reviewer_assignments": [{ "aliases": [BB_REVIEWER] }],
            "review_viewer": BB_REVIEWER,
            "comments": [],
            "threads": [],
            "tasks": []
        }],
        "tickets": [],
        "partial_errors": []
    }))?;
    Ok(StaticAdapter(AdapterResult::new(input)?))
}

fn bitbucket_dispatcher(
    h: &mut Harness,
) -> Result<WorkflowDispatcher<Commands>, Box<dyn std::error::Error>> {
    configure_pr_fix_review(h, "")?;
    let path = h.root.join("config.toml");
    let config = fs::read_to_string(&path)?.replace("forge = \"github\"", "forge = \"bitbucket\"");
    fs::write(&path, config)?;
    let mut dispatch = h.config()?;
    for entry in dispatch.repositories.values_mut() {
        entry.forge = WorkflowForge::Bitbucket;
    }
    h.policy.repository_forges.insert(
        agent_supervisor_domain::RepositoryId::parse(REPO)?,
        agent_supervisor_domain::Forge::Bitbucket,
    );
    dispatch.configure_policy(&mut h.policy)?;
    let dispatcher = dispatcher_with(dispatch, Commands::default());
    dispatcher.commands.has_agent.set(false);
    dispatcher
        .commands
        .origin_responses
        .borrow_mut()
        .extend((0..16).map(|_| format!("git@bitbucket.org:{REPO}.git")));
    Ok(dispatcher)
}

fn bb_pr_response(head: &str, approved: bool, queued: bool) -> Value {
    json!({
        "id": 7,
        "title": "DEMO-1 change",
        "description": "Neutral body",
        "state": "OPEN",
        "draft": false,
        "queued": queued,
        "author": { "uuid": "{author-uuid}" },
        "source": { "commit": { "hash": head }, "branch": { "name": "issue-1-workflow" } },
        "destination": {
            "branch": { "name": "develop" },
            "repository": { "full_name": REPO }
        },
        "participants": [{
            "user": { "uuid": BB_REVIEWER },
            "approved": approved,
            "state": if approved { Value::from("approved") } else { Value::Null }
        }]
    })
}

fn push_bb_outside_queue(dispatcher: &WorkflowDispatcher<Commands>, head: &str) {
    let mut bkt = dispatcher.commands.bkt_responses.borrow_mut();
    bkt.push_back(Ok(bb_pr_response(head, true, false)));
    bkt.push_back(Ok(json!({
        "values": [{ "uuid": "{mq-1}", "name": "develop", "state": "ACTIVE" }]
    })));
    bkt.push_back(Ok(json!({ "values": [] })));
}

fn set_gh_head_and_approval(
    dispatcher: &WorkflowDispatcher<Commands>,
    prev_head: &str,
    new_head: &str,
    submitted_at: &str,
) {
    new_head.clone_into(&mut dispatcher.commands.pr_head.borrow_mut());
    *dispatcher.commands.local_head.borrow_mut() = Ok(new_head.to_owned());
    dispatcher
        .commands
        .ancestor_pairs
        .borrow_mut()
        .push((prev_head.to_owned(), new_head.to_owned()));
    *dispatcher.commands.review_lookup.borrow_mut() = Ok(json!([[{
        "user": {"id": 1001, "login": "work-bot"},
        "state": "APPROVED",
        "commit_id": new_head,
        "submitted_at": submitted_at,
        "body": ""
    }]]));
}

fn push_gh_outside_pair(dispatcher: &WorkflowDispatcher<Commands>, head: &str) {
    dispatcher
        .commands
        .merge_queue_responses
        .borrow_mut()
        .extend([
            Ok(gh_queue(head, true, true, false)),
            Ok(gh_queue(head, true, true, false)),
        ]);
}

fn max_recovery_attempts(h: &Harness) -> Result<u8, Box<dyn std::error::Error>> {
    let state = h.store.load_state()?.ok_or("state")?;
    Ok(state
        .planning()
        .direct_reviews
        .values()
        .map(|review| review.recovery_attempts)
        .max()
        .unwrap_or(0))
}

#[test]
fn approved_pr_left_outside_merge_queue_recovers_with_pr_fix_and_caps_at_two_across_head_changes()
-> TestResult {
    let mut h = Harness::new(false)?;
    configure_pr_fix_review(&mut h, "")?;
    let source_a_req = gh_source(&h, SHA, true, false, "develop", None)?;
    let initial_id = park_review(&mut h, &source_a_req, None)?;
    h.save_state()?;

    let dispatcher = h.dispatcher()?;
    dispatcher.commands.has_agent.set(false);
    assert_eq!(
        run_review_pass(&h, &source_a_req, &dispatcher, 12)?.sent_decisions,
        std::slice::from_ref(&initial_id)
    );
    finish_session(&dispatcher, 1);
    run_review_pass(&h, &source_a_req, &dispatcher, 14)?;
    publish_review_verdict(&dispatcher, "work-bot", "2026-12-15T14:13:00Z");
    let source_a_approved = gh_source(&h, SHA, false, false, "develop", None)?;

    dispatcher
        .commands
        .merge_queue_responses
        .borrow_mut()
        .push_back(Ok(gh_queue(SHA, true, true, true)));
    assert!(
        run_review_pass(&h, &source_a_approved, &dispatcher, 20)?
            .sent_decisions
            .is_empty()
    );
    assert_eq!(
        h.store
            .load_state()?
            .ok_or("state")?
            .find_decision(&initial_id)
            .ok_or("initial")?
            .status(),
        DecisionStatus::Handled
    );

    push_gh_outside_pair(&dispatcher, SHA);
    let rec1 = run_review_pass(&h, &source_a_approved, &dispatcher, 22)?;
    assert_eq!(rec1.sent_decisions.len(), 1);
    assert!(
        prompts_sent(&dispatcher)
            .get(1)
            .is_some_and(|p| p.starts_with(
                "$pr-fix 7 — fix, approve natively, then merge (or enqueue) once qualified — Context file: "
            ))
    );
    assert_eq!(max_recovery_attempts(&h)?, 1);

    let source_b = gh_source(&h, HEAD_B, false, false, "develop", None)?;
    set_gh_head_and_approval(&dispatcher, SHA, HEAD_B, "2026-12-15T14:25:00Z");
    finish_session(&dispatcher, 2);
    run_review_pass(&h, &source_b, &dispatcher, 24)?;
    dispatcher
        .commands
        .merge_queue_responses
        .borrow_mut()
        .push_back(Ok(gh_queue(HEAD_B, true, true, true)));
    assert!(
        run_review_pass(&h, &source_b, &dispatcher, 30)?
            .sent_decisions
            .is_empty()
    );

    push_gh_outside_pair(&dispatcher, HEAD_B);
    assert_eq!(
        run_review_pass(&h, &source_b, &dispatcher, 32)?
            .sent_decisions
            .len(),
        1
    );
    assert_eq!(max_recovery_attempts(&h)?, 2);

    let source_c = gh_source(&h, HEAD_C, false, false, "develop", None)?;
    set_gh_head_and_approval(&dispatcher, HEAD_B, HEAD_C, "2026-12-15T14:35:00Z");
    finish_session(&dispatcher, 3);
    run_review_pass(&h, &source_c, &dispatcher, 34)?;
    dispatcher
        .commands
        .merge_queue_responses
        .borrow_mut()
        .push_back(Ok(gh_queue(HEAD_C, true, true, false)));
    let parked = run_review_pass(&h, &source_c, &dispatcher, 40)?;
    assert!(parked.sent_decisions.is_empty());
    assert_eq!(prompts_sent(&dispatcher).len(), 3);
    assert!(
        parked
            .plan
            .ok_or("parked plan")?
            .items
            .iter()
            .any(|item| item.reason == Reason::ReviewVerdictHuman)
    );
    Ok(())
}

#[test]
fn initial_queue_failure_after_approval_with_verdict_recovers_and_completes_when_queued()
-> TestResult {
    let mut h = Harness::new(false)?;
    configure_pr_fix_review(&mut h, "")?;
    let source_req = gh_source(&h, SHA, true, false, "develop", None)?;
    let initial_id = park_review(&mut h, &source_req, None)?;
    h.save_state()?;

    let dispatcher = h.dispatcher()?;
    dispatcher.commands.has_agent.set(false);
    assert_eq!(
        run_review_pass(&h, &source_req, &dispatcher, 12)?.sent_decisions,
        std::slice::from_ref(&initial_id)
    );
    finish_session(&dispatcher, 1);
    run_review_pass(&h, &source_req, &dispatcher, 14)?;
    publish_review_verdict(&dispatcher, "work-bot", "2026-12-15T14:13:00Z");
    let source_approved = gh_source(&h, SHA, false, false, "develop", None)?;

    dispatcher
        .commands
        .merge_queue_responses
        .borrow_mut()
        .extend([
            Ok(gh_queue(SHA, true, true, false)),
            Ok(gh_queue(SHA, true, true, false)),
        ]);
    let rec1 = run_review_pass(&h, &source_approved, &dispatcher, 22)?;
    assert_eq!(rec1.sent_decisions.len(), 1);
    let rec1_id = rec1.sent_decisions.first().ok_or("rec1")?.clone();
    assert_eq!(max_recovery_attempts(&h)?, 1);

    finish_session(&dispatcher, 2);
    run_review_pass(&h, &source_approved, &dispatcher, 24)?;
    dispatcher
        .commands
        .merge_queue_responses
        .borrow_mut()
        .push_back(Ok(gh_queue(SHA, true, true, true)));
    let queued = run_review_pass(&h, &source_approved, &dispatcher, 32)?;
    assert!(queued.sent_decisions.is_empty());
    assert_eq!(
        h.store
            .load_state()?
            .ok_or("state")?
            .find_decision(&rec1_id)
            .ok_or("rec1")?
            .status(),
        DecisionStatus::Handled
    );
    Ok(())
}

#[test]
fn bitbucket_approved_without_verdict_recovers_instead_of_obsoleting_and_parks_after_two()
-> TestResult {
    let mut h = Harness::new(false)?;
    let dispatcher = bitbucket_dispatcher(&mut h)?;
    let source_req = bitbucket_source(SHA, true, "develop")?;
    let initial_id = park_review(&mut h, &source_req, None)?;
    h.save_state()?;

    {
        let mut bkt = dispatcher.commands.bkt_responses.borrow_mut();
        bkt.push_back(Ok(json!({ "values": [] })));
        bkt.push_back(Ok(json!({ "values": [] })));
        bkt.push_back(Ok(bb_pr_response(SHA, false, false)));
        bkt.push_back(Ok(bb_pr_response(SHA, false, false)));
    }
    assert_eq!(
        run_review_pass(&h, &source_req, &dispatcher, 12)?.sent_decisions,
        std::slice::from_ref(&initial_id)
    );

    let source_approved = bitbucket_source(SHA, false, "develop")?;
    finish_session(&dispatcher, 1);
    run_review_pass(&h, &source_approved, &dispatcher, 14)?;

    {
        let mut bkt = dispatcher.commands.bkt_responses.borrow_mut();
        bkt.push_back(Ok(json!({ "values": [] })));
        bkt.push_back(Ok(json!({ "values": [] })));
        bkt.push_back(Err("merge-queues unavailable".to_owned()));
    }
    assert!(
        run_review_pass(&h, &source_approved, &dispatcher, 20)?
            .sent_decisions
            .is_empty()
    );
    assert_eq!(
        h.store
            .load_state()?
            .ok_or("state unreadable")?
            .active_decision(&initial_id)
            .ok_or("kept")?
            .status(),
        DecisionStatus::Sent
    );

    {
        let mut bkt = dispatcher.commands.bkt_responses.borrow_mut();
        bkt.push_back(Ok(json!({ "values": [] })));
        bkt.push_back(Ok(json!({ "values": [] })));
        bkt.push_back(Ok(bb_pr_response(SHA, true, true)));
    }
    assert!(
        run_review_pass(&h, &source_approved, &dispatcher, 22)?
            .sent_decisions
            .is_empty()
    );

    {
        let mut bkt = dispatcher.commands.bkt_responses.borrow_mut();
        bkt.push_back(Ok(json!({ "values": [] })));
        bkt.push_back(Ok(json!({ "values": [] })));
    }
    push_bb_outside_queue(&dispatcher, SHA);
    push_bb_outside_queue(&dispatcher, SHA);
    {
        let mut bkt = dispatcher.commands.bkt_responses.borrow_mut();
        bkt.push_back(Ok(bb_pr_response(SHA, true, false)));
        bkt.push_back(Ok(bb_pr_response(SHA, true, false)));
    }
    let rec1 = run_review_pass(&h, &source_approved, &dispatcher, 24)?;
    assert_eq!(rec1.sent_decisions.len(), 1);
    let rec_id = rec1.sent_decisions.first().ok_or("rec1")?.clone();

    finish_session(&dispatcher, 2);
    run_review_pass(&h, &source_approved, &dispatcher, 26)?;
    push_bb_outside_queue(&dispatcher, SHA);
    push_bb_outside_queue(&dispatcher, SHA);
    {
        let mut bkt = dispatcher.commands.bkt_responses.borrow_mut();
        bkt.push_back(Ok(bb_pr_response(SHA, true, false)));
        bkt.push_back(Ok(bb_pr_response(SHA, true, false)));
    }
    assert_eq!(
        run_review_pass(&h, &source_approved, &dispatcher, 34)?.sent_decisions,
        std::slice::from_ref(&rec_id)
    );

    finish_session(&dispatcher, 3);
    run_review_pass(&h, &source_approved, &dispatcher, 36)?;
    push_bb_outside_queue(&dispatcher, SHA);
    let parked = run_review_pass(&h, &source_approved, &dispatcher, 44)?;
    assert!(parked.sent_decisions.is_empty());
    assert_eq!(
        h.store
            .load_state()?
            .ok_or("parked state")?
            .active_decision(&rec_id)
            .ok_or("parked")?
            .status(),
        DecisionStatus::AwaitingHuman
    );
    assert_eq!(prompts_sent(&dispatcher).len(), 3);
    Ok(())
}

#[test]
fn merge_queue_recovery_ignores_unsupervised_prs_and_stopped_reviews() -> TestResult {
    let mut h = Harness::new(false)?;
    configure_pr_fix_review(&mut h, "")?;
    let source_approved = gh_source(&h, SHA, false, false, "develop", None)?;
    h.save_state()?;
    let dispatcher = h.dispatcher()?;
    dispatcher.commands.has_agent.set(false);
    dispatcher
        .commands
        .merge_queue_responses
        .borrow_mut()
        .push_back(Ok(gh_queue(SHA, true, true, false)));
    let unsupervised = run_review_pass(&h, &source_approved, &dispatcher, 12)?;
    let state = h.store.load_state()?.ok_or("unsupervised state")?;
    assert!(state.planning().direct_reviews.is_empty());
    assert!(!unsupervised.sent_decisions.iter().any(|id| {
        state
            .find_decision(id)
            .is_some_and(|d| d.kind().as_str() == "review_requested")
    }));

    let mut h = Harness::new(false)?;
    configure_pr_fix_review(&mut h, "")?;
    let source_req = gh_source(&h, SHA, true, false, "develop", None)?;
    let initial_id = park_review(&mut h, &source_req, None)?;
    h.save_state()?;
    let dispatcher = h.dispatcher()?;
    dispatcher.commands.has_agent.set(false);
    assert_eq!(
        run_review_pass(&h, &source_req, &dispatcher, 12)?.sent_decisions,
        std::slice::from_ref(&initial_id)
    );
    {
        let lock = h.lock()?;
        let mut state = lock.load_state()?.ok_or("stop state")?;
        state.record_direct_review_stop(
            &initial_id,
            Some(&HerdrId::parse("term-1")?),
            minute_ts(14, 13)?,
        )?;
        lock.save_state(&state)?;
        lock.release()?;
    }
    finish_session(&dispatcher, 1);
    run_review_pass(&h, &source_req, &dispatcher, 14)?;
    let source_approved = gh_source(&h, SHA, false, false, "develop", None)?;
    dispatcher
        .commands
        .merge_queue_responses
        .borrow_mut()
        .push_back(Ok(gh_queue(SHA, true, true, false)));
    assert!(
        run_review_pass(&h, &source_approved, &dispatcher, 20)?
            .sent_decisions
            .is_empty()
    );
    assert_eq!(prompts_sent(&dispatcher).len(), 1);
    Ok(())
}

#[test]
fn merge_queue_recovery_does_not_override_open_human_questions() -> TestResult {
    let mut h = Harness::new(false)?;
    configure_pr_fix_review(&mut h, "")?;
    let source_req = gh_source(&h, SHA, true, false, "develop", None)?;
    let initial_id = park_review(&mut h, &source_req, None)?;
    h.save_state()?;
    let dispatcher = h.dispatcher()?;
    dispatcher.commands.has_agent.set(false);
    assert_eq!(
        run_review_pass(&h, &source_req, &dispatcher, 12)?.sent_decisions,
        std::slice::from_ref(&initial_id)
    );
    finish_session(&dispatcher, 1);
    run_review_pass(&h, &source_req, &dispatcher, 14)?;
    let pr_event = source_req
        .0
        .pull_requests()
        .first()
        .ok_or("pr")?
        .head_event_id();
    let q_id = DecisionId::parse("open-mq-question")?;
    {
        let lock = h.lock()?;
        let mut state = lock.load_state()?.ok_or("state")?;
        state.insert_pending_decision(DecisionRecord::new_pending(
            q_id.clone(),
            DecisionKind::parse("agent_question")?,
            vec![pr_event],
            NonEmptyText::parse("Agent requested an operator decision")?,
            minute_ts(14, 15)?,
        )?)?;
        state.set_decision_human_context(
            &q_id,
            HumanDecisionContext {
                work_id: NonEmptyText::parse(format!("pr:github:{REPO}#7"))?,
                question: Some(NonEmptyText::parse("Rerun failed pipeline step?")?),
                explicit: true,
            },
        )?;
        state.await_decision_human(
            &q_id,
            minute_ts(14, 15)?,
            NonEmptyText::parse("Waiting for operator")?,
        )?;
        lock.save_state(&state)?;
        lock.release()?;
    }
    publish_review_verdict(&dispatcher, "work-bot", "2026-12-15T14:15:00Z");
    let source_approved = gh_source(&h, SHA, false, false, "develop", None)?;
    dispatcher
        .commands
        .merge_queue_responses
        .borrow_mut()
        .push_back(Ok(gh_queue(SHA, true, true, false)));
    assert!(
        run_review_pass(&h, &source_approved, &dispatcher, 20)?
            .sent_decisions
            .is_empty()
    );
    assert_eq!(
        h.store
            .load_state()?
            .ok_or("question state")?
            .active_decision(&q_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::AwaitingHuman)
    );
    Ok(())
}

#[test]
fn merge_queue_recovery_honors_draft_destination_and_review_yield_rules() -> TestResult {
    let mut h = Harness::new(false)?;
    configure_pr_fix_review(&mut h, "exclude_destination_branches = [\"staging\"]")?;
    let source_req = gh_source(&h, SHA, true, false, "develop", None)?;
    let initial_id = park_review(&mut h, &source_req, None)?;
    h.save_state()?;
    let dispatcher = h.dispatcher()?;
    dispatcher.commands.has_agent.set(false);
    assert_eq!(
        run_review_pass(&h, &source_req, &dispatcher, 12)?.sent_decisions,
        std::slice::from_ref(&initial_id)
    );
    finish_session(&dispatcher, 1);
    run_review_pass(&h, &source_req, &dispatcher, 14)?;
    publish_review_verdict(&dispatcher, "work-bot", "2026-12-15T14:13:00Z");
    let source_queued = gh_source(&h, SHA, false, false, "develop", None)?;
    dispatcher
        .commands
        .merge_queue_responses
        .borrow_mut()
        .push_back(Ok(gh_queue(SHA, true, true, true)));
    run_review_pass(&h, &source_queued, &dispatcher, 20)?;

    let draft_source = gh_source(&h, SHA, false, true, "develop", None)?;
    assert!(
        run_review_pass(&h, &draft_source, &dispatcher, 22)?
            .sent_decisions
            .is_empty()
    );
    let excluded_dest = gh_source(&h, SHA, false, false, "staging", None)?;
    assert!(
        run_review_pass(&h, &excluded_dest, &dispatcher, 24)?
            .sent_decisions
            .is_empty()
    );

    let mut h = Harness::new(false)?;
    configure_pr_fix_review(&mut h, "review_yield = \"defer\"")?;
    let source_req = gh_source(&h, SHA, true, false, "develop", None)?;
    let initial_id = park_review(&mut h, &source_req, None)?;
    h.save_state()?;
    let dispatcher = h.dispatcher()?;
    dispatcher.commands.has_agent.set(false);
    assert_eq!(
        run_review_pass(&h, &source_req, &dispatcher, 12)?.sent_decisions,
        std::slice::from_ref(&initial_id)
    );
    finish_session(&dispatcher, 1);
    run_review_pass(&h, &source_req, &dispatcher, 14)?;
    publish_review_verdict(&dispatcher, "work-bot", "2026-12-15T14:13:00Z");
    let approved_with_other = gh_source(&h, SHA, false, false, "develop", Some("alice"))?;
    dispatcher
        .commands
        .merge_queue_responses
        .borrow_mut()
        .push_back(Ok(gh_queue(SHA, true, true, false)));
    assert!(
        run_review_pass(&h, &approved_with_other, &dispatcher, 20)?
            .sent_decisions
            .is_empty()
    );
    let approved_no_other = gh_source(&h, SHA, false, false, "develop", None)?;
    dispatcher
        .commands
        .merge_queue_responses
        .borrow_mut()
        .extend([
            Ok(gh_queue(SHA, true, true, false)),
            Ok(gh_queue(SHA, true, true, false)),
        ]);
    let empty_reviewers = json!({
        "data": {
            "repository": {
                "nameWithOwner": REPO,
                "pullRequest": {
                    "headRefOid": SHA,
                    "baseRefName": "develop",
                    "state": "OPEN",
                    "isDraft": false,
                    "author": { "login": "contributor" },
                    "reviewRequests": { "pageInfo": { "hasNextPage": false }, "nodes": [] }
                }
            }
        }
    });
    dispatcher
        .commands
        .reviewer_recheck_responses
        .borrow_mut()
        .extend([Ok(empty_reviewers.clone()), Ok(empty_reviewers)]);
    assert_eq!(
        run_review_pass(&h, &approved_no_other, &dispatcher, 22)?
            .sent_decisions
            .len(),
        1
    );
    Ok(())
}
