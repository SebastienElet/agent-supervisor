use agent_supervisor_domain::{CommitSha, Forge, PullRequestKey, PullRequestNumber, RepositoryId};
use agent_supervisor_forge::dispatch::{MergeQueueStatus, approved_merge_queue_state};
use serde_json::{Value, json};

use crate::support::{SHA, StubCommands, TestResult};

fn bb_pr_key() -> Result<PullRequestKey, Box<dyn std::error::Error>> {
    Ok(PullRequestKey::new(
        Forge::Bitbucket,
        RepositoryId::parse("demo/repo")?,
        PullRequestNumber::new(7)?,
    ))
}

fn gh_pr_key() -> Result<PullRequestKey, Box<dyn std::error::Error>> {
    Ok(PullRequestKey::new(
        Forge::Github,
        RepositoryId::parse("acme-corp/service")?,
        PullRequestNumber::new(7)?,
    ))
}

fn bb_pr_json(head: &str, approved: bool, queued: bool, dest: &str) -> Value {
    json!({
        "id": 7,
        "state": "OPEN",
        "draft": false,
        "queued": queued,
        "author": { "uuid": "{author}" },
        "source": { "commit": { "hash": head } },
        "destination": {
            "branch": { "name": dest },
            "repository": { "full_name": "demo/repo" }
        },
        "participants": [
            {
                "user": { "uuid": "{reviewer}" },
                "approved": approved,
                "state": if approved { Value::from("approved") } else { Value::Null }
            }
        ]
    })
}

#[test]
fn bitbucket_detects_approved_pr_outside_and_inside_active_merge_queue() -> TestResult {
    let pr = bb_pr_key()?;
    let head = CommitSha::parse(SHA)?;

    let commands = StubCommands::new(vec![
        bb_pr_json(SHA, true, false, "release/main"),
        json!({
            "values": [
                { "uuid": "{mq-1}", "name": "release/main", "state": "ACTIVE" }
            ]
        }),
        json!({
            "values": [
                { "type": "queued_pullrequest", "status": "QUEUED", "pullrequest": { "id": 9 } }
            ]
        }),
    ]);
    let observed = approved_merge_queue_state(
        &commands,
        Some("work"),
        &pr,
        &head,
        Some("release/main"),
        "reviewer",
    )?;
    assert!(observed.is_open_ready());
    assert!(observed.head_matches);
    assert!(observed.approved_by_reviewer);
    assert_eq!(observed.base_ref_name.as_deref(), Some("release/main"));
    assert_eq!(observed.author.as_deref(), Some("{author}"));
    assert_eq!(observed.queue, MergeQueueStatus::OutsideQueue);
    let calls = commands.calls.borrow();
    assert_eq!(calls.len(), 3);
    assert_eq!(
        calls.get(1).and_then(|c| c.get(1)).map(String::as_str),
        Some("/repositories/demo/repo/merge-queues?target_branch=release%2Fmain&pagelen=100")
    );
    assert_eq!(
        calls.get(2).and_then(|c| c.get(1)).map(String::as_str),
        Some("/repositories/demo/repo/merge-queues/%7Bmq-1%7D/queue?pagelen=100")
    );

    let queued_via_flag = StubCommands::new(vec![bb_pr_json(SHA, true, true, "main")]);
    let observed_flag = approved_merge_queue_state(
        &queued_via_flag,
        Some("work"),
        &pr,
        &head,
        Some("main"),
        "{reviewer}",
    )?;
    assert_eq!(observed_flag.queue, MergeQueueStatus::Queued);
    assert_eq!(queued_via_flag.calls.borrow().len(), 1);

    let queued_via_page2 = StubCommands::new(vec![
        bb_pr_json(SHA, true, false, "main"),
        json!({ "values": [{ "uuid": "{mq-1}", "name": "main", "state": "ACTIVE" }] }),
        json!({
            "values": [{ "status": "PROCESSING", "pullrequest": { "id": 5 } }],
            "next": "https://api.bitbucket.org/2.0/repositories/demo/repo/merge-queues/{mq-1}/queue?page=2&pagelen=100"
        }),
        json!({
            "values": [{ "status": "QUEUED", "pullrequest": { "id": 7 } }]
        }),
    ]);
    let observed_page2 = approved_merge_queue_state(
        &queued_via_page2,
        None,
        &pr,
        &head,
        Some("main"),
        "{reviewer}",
    )?;
    assert_eq!(observed_page2.queue, MergeQueueStatus::Queued);
    assert_eq!(queued_via_page2.calls.borrow().len(), 4);
    Ok(())
}

#[test]
fn bitbucket_handles_unconfigured_unapproved_abbreviated_sha_and_unreadable_queue_states()
-> TestResult {
    let pr = bb_pr_key()?;
    let head = CommitSha::parse(SHA)?;

    let no_queue = StubCommands::new(vec![
        bb_pr_json(&SHA[..12], true, false, "main"),
        json!({ "hash": SHA }),
        json!({ "values": [] }),
    ]);
    let observed =
        approved_merge_queue_state(&no_queue, None, &pr, &head, Some("main"), "{reviewer}")?;
    assert!(observed.head_matches && observed.approved_by_reviewer);
    assert_eq!(observed.queue, MergeQueueStatus::NotConfigured);

    let unapproved = StubCommands::new(vec![bb_pr_json(SHA, false, false, "main")]);
    let observed =
        approved_merge_queue_state(&unapproved, None, &pr, &head, Some("main"), "{reviewer}")?;
    assert!(!observed.approved_by_reviewer);
    assert_eq!(unapproved.calls.borrow().len(), 1);

    let changes_requested = StubCommands::new(vec![json!({
        "id": 7,
        "state": "OPEN",
        "draft": false,
        "queued": false,
        "source": { "commit": { "hash": SHA } },
        "destination": { "branch": { "name": "main" }, "repository": { "full_name": "demo/repo" } },
        "participants": [
            { "user": { "uuid": "{reviewer}" }, "approved": false, "state": "changes_requested" }
        ]
    })]);
    assert!(
        !approved_merge_queue_state(
            &changes_requested,
            None,
            &pr,
            &head,
            Some("main"),
            "{reviewer}",
        )?
        .approved_by_reviewer
    );

    let draining = StubCommands::new(vec![
        bb_pr_json(SHA, true, false, "main"),
        json!({ "values": [{ "uuid": "{mq-1}", "name": "main", "state": "DRAINING" }] }),
        json!({ "values": [] }),
    ]);
    assert!(
        approved_merge_queue_state(&draining, None, &pr, &head, Some("main"), "{reviewer}")
            .is_err()
    );

    let unknown_state = StubCommands::new(vec![
        bb_pr_json(SHA, true, false, "main"),
        json!({ "values": [{ "uuid": "{mq-1}", "name": "main", "state": "UNKNOWN" }] }),
    ]);
    assert!(
        approved_merge_queue_state(&unknown_state, None, &pr, &head, Some("main"), "{reviewer}")
            .is_err()
    );

    let untrusted_next = StubCommands::new(vec![
        bb_pr_json(SHA, true, false, "main"),
        json!({ "values": [{ "uuid": "{mq-1}", "name": "main", "state": "ACTIVE" }] }),
        json!({
            "values": [],
            "next": "https://api.bitbucket.org/2.0/repositories/other/repo/merge-queues/%7Bmq-1%7D/queue?page=2"
        }),
    ]);
    assert!(
        approved_merge_queue_state(
            &untrusted_next,
            None,
            &pr,
            &head,
            Some("main"),
            "{reviewer}"
        )
        .is_err()
    );
    Ok(())
}

fn gh_queue_response(enabled: bool, queued: bool, nodes: &Value) -> Value {
    json!({
        "data": {
            "repository": {
                "nameWithOwner": "acme-corp/service",
                "pullRequest": {
                    "state": "OPEN",
                    "isDraft": false,
                    "headRefOid": SHA,
                    "baseRefName": "main",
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

#[test]
fn github_detects_approval_and_merge_queue_states_and_fails_closed_on_incomplete_data() -> TestResult
{
    let pr = gh_pr_key()?;
    let head = CommitSha::parse(SHA)?;
    let approved =
        json!([{ "state": "APPROVED", "author": { "login": "work-bot", "databaseId": 1001 } }]);

    let outside = StubCommands::new(vec![gh_queue_response(true, false, &approved)]);
    let observed = approved_merge_queue_state(&outside, None, &pr, &head, Some("main"), "1001")?;
    assert!(observed.is_open_ready() && observed.head_matches && observed.approved_by_reviewer);
    assert_eq!(observed.queue, MergeQueueStatus::OutsideQueue);

    let queued = StubCommands::new(vec![gh_queue_response(true, true, &approved)]);
    assert_eq!(
        approved_merge_queue_state(&queued, None, &pr, &head, Some("main"), "work-bot")?.queue,
        MergeQueueStatus::Queued
    );

    let not_configured = StubCommands::new(vec![gh_queue_response(false, false, &approved)]);
    assert_eq!(
        approved_merge_queue_state(&not_configured, None, &pr, &head, Some("main"), "work-bot")?
            .queue,
        MergeQueueStatus::NotConfigured
    );

    let empty_nodes = json!([]);
    let mut wrong_repo = gh_queue_response(true, false, &empty_nodes);
    *wrong_repo
        .pointer_mut("/data/repository/nameWithOwner")
        .ok_or("repo")? = json!("acme-corp/other");
    let mut truncated = gh_queue_response(true, false, &empty_nodes);
    *truncated
        .pointer_mut("/data/repository/pullRequest/latestOpinionatedReviews/pageInfo/hasNextPage")
        .ok_or("pageInfo")? = json!(true);
    let mut missing_flag = gh_queue_response(true, false, &empty_nodes);
    missing_flag
        .pointer_mut("/data/repository/pullRequest")
        .and_then(Value::as_object_mut)
        .ok_or("pr")?
        .remove("isMergeQueueEnabled");

    for bad_response in [
        json!({ "errors": [{ "message": "boom" }], "data": {} }),
        wrong_repo,
        truncated,
        missing_flag,
    ] {
        let commands = StubCommands::new(vec![bad_response]);
        assert!(
            approved_merge_queue_state(&commands, None, &pr, &head, Some("main"), "work-bot")
                .is_err()
        );
    }

    let gitlab_pr = PullRequestKey::new(
        Forge::Gitlab,
        RepositoryId::parse("acme-corp/service")?,
        PullRequestNumber::new(7)?,
    );
    let empty = StubCommands::new(vec![]);
    assert!(
        approved_merge_queue_state(&empty, None, &gitlab_pr, &head, Some("main"), "work-bot")
            .is_err()
    );
    Ok(())
}
