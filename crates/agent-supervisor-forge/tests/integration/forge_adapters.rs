use agent_supervisor_config::{Permission, WorkflowForge};
use agent_supervisor_domain::CommitSha;
use agent_supervisor_forge::{
    Bitbucket, Evaluation, ForgePort, Github, Result as ForgeResult, Target,
};
use agent_supervisor_process::command::JsonCommandRunner;
use serde_json::{Value, json};
use std::{cell::RefCell, collections::VecDeque, error::Error};

type TestResult = Result<(), Box<dyn Error>>;
const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct Commands {
    responses: RefCell<VecDeque<Value>>,
    calls: RefCell<Vec<Vec<String>>>,
}
impl Commands {
    fn new(responses: Vec<Value>) -> Self {
        Self {
            responses: RefCell::new(responses.into()),
            calls: RefCell::new(vec![]),
        }
    }
}
impl JsonCommandRunner for Commands {
    fn run(&self, _: &str, args: &[String]) -> ForgeResult<Value> {
        self.calls.borrow_mut().push(args.to_vec());
        self.responses
            .borrow_mut()
            .pop_front()
            .ok_or_else(|| "Unexpected command".to_owned())
    }
}
fn target() -> Target {
    Target {
        context: "work".into(),
        forge: WorkflowForge::Github,
        repository: "acme-corp/service".into(),
        number: 7,
        bot: "1001".into(),
    }
}
fn evidence() -> Value {
    json!({"errors":null,"data":{"repository":{"nameWithOwner":"acme-corp/service","viewerPermission":"WRITE","pullRequest":{
        "headRefOid":SHA,"headRefName":"service-fix","title":"Service fix","body":"Neutral body","state":"OPEN","isDraft":false,"mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","reviewDecision":"APPROVED","viewerCanUpdate":true,
        "closingIssuesReferences":{"nodes":[],"pageInfo":{"hasNextPage":false}},
        "reviewRequests":{"nodes":[{"requestedReviewer":{"databaseId":2001,"name":"work-bot"}}],"pageInfo":{"hasNextPage":false}},
        "commits":{"nodes":[{"commit":{"oid":SHA,"statusCheckRollup":{"state":"SUCCESS"}}}]}
    }}}})
}
fn verdict() -> Result<Evaluation, Box<dyn Error>> {
    Ok(Evaluation {
        head: CommitSha::parse(SHA)?,
        needs_fix: false,
        changes: "Service fix".into(),
        tests: "Passed".into(),
        caveats: "None".into(),
    })
}

#[test]
fn github_uses_account_ids_and_binds_success_to_the_latest_commit() -> TestResult {
    let commands = Commands::new(vec![
        json!({"id":1001,"login":"work-bot","name":"Neutral Bot"}),
        evidence(),
    ]);
    let snapshot = Github {
        commands: &commands,
    }
    .snapshot(&target())?;
    assert_eq!(snapshot.bot, "1001");
    assert_eq!(snapshot.requested_reviewers, ["2001"]);
    assert!(snapshot.ci_green && snapshot.protections_satisfied);
    Ok(())
}

#[test]
fn stale_unknown_and_empty_ci_are_never_green() -> TestResult {
    for replacement in [
        Value::Null,
        json!({"state":"PENDING"}),
        json!({"state":"FAILURE"}),
    ] {
        let mut data = evidence();
        *data
            .pointer_mut("/data/repository/pullRequest/commits/nodes/0/commit/statusCheckRollup")
            .ok_or("fixture path")? = replacement;
        let commands = Commands::new(vec![json!({"id":1001}), data]);
        assert!(
            !Github {
                commands: &commands
            }
            .snapshot(&target())?
            .ci_green
        );
    }
    let mut data = evidence();
    *data
        .pointer_mut("/data/repository/pullRequest/commits/nodes/0/commit/oid")
        .ok_or("fixture path")? = json!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    let commands = Commands::new(vec![json!({"id":1001}), data]);
    assert!(
        !Github {
            commands: &commands
        }
        .snapshot(&target())?
        .ci_green
    );
    Ok(())
}

#[test]
fn incomplete_unknown_or_wrong_repository_evidence_is_refused() -> TestResult {
    for path in ["pagination", "repository", "head", "errors", "missing"] {
        let mut data = evidence();
        match path {
            "pagination" => {
                *data
                    .pointer_mut("/data/repository/pullRequest/reviewRequests/pageInfo/hasNextPage")
                    .ok_or("fixture path")? = json!(true);
            }
            "repository" => {
                *data
                    .pointer_mut("/data/repository/nameWithOwner")
                    .ok_or("fixture path")? = json!("acme-corp/other");
            }
            "head" => {
                *data
                    .pointer_mut("/data/repository/pullRequest/headRefOid")
                    .ok_or("fixture path")? = json!("invalid");
            }
            "errors" => {
                *data.pointer_mut("/errors").ok_or("fixture path")? =
                    json!([{"message":"Partial result"}]);
            }
            _ => {
                *data
                    .pointer_mut("/data/repository/pullRequest/reviewRequests")
                    .ok_or("fixture path")? = Value::Null;
            }
        }
        let commands = Commands::new(vec![json!({"id":1001}), data]);
        assert!(
            Github {
                commands: &commands
            }
            .snapshot(&target())
            .is_err()
        );
    }
    let commands = Commands::new(vec![json!({"name":"work-bot"})]);
    assert!(
        Github {
            commands: &commands
        }
        .snapshot(&target())
        .is_err()
    );
    Ok(())
}

#[test]
fn unmet_or_unknown_protections_require_a_human() -> TestResult {
    for state in ["BLOCKED", "UNKNOWN", "BEHIND", "DIRTY", "UNSTABLE"] {
        let mut data = evidence();
        *data
            .pointer_mut("/data/repository/pullRequest/mergeStateStatus")
            .ok_or("fixture path")? = json!(state);
        let commands = Commands::new(vec![json!({"id":1001}), data]);
        assert!(
            !Github {
                commands: &commands
            }
            .snapshot(&target())?
            .protections_satisfied
        );
    }
    let mut data = evidence();
    *data
        .pointer_mut("/data/repository/pullRequest/reviewDecision")
        .ok_or("fixture path")? = json!("REVIEW_REQUIRED");
    let commands = Commands::new(vec![json!({"id":1001}), data]);
    assert!(
        Github {
            commands: &commands
        }
        .snapshot(&target())?
        .additional_approver
    );
    Ok(())
}

#[test]
fn github_writes_name_the_evaluated_commit_and_merge_never_bypasses_protections() -> TestResult {
    let commands = Commands::new(vec![
        json!({"commit_id":SHA,"state":"COMMENTED"}),
        json!({"commit_id":SHA,"state":"APPROVED"}),
        json!({"merged":true}),
    ]);
    let forge = Github {
        commands: &commands,
    };
    for permission in [Permission::Publish, Permission::Approve, Permission::Merge] {
        forge.write(&target(), permission, &verdict()?)?;
    }
    let calls = commands.calls.borrow();
    for call in calls.iter().take(2) {
        assert!(call.contains(&format!("commit_id={SHA}")));
    }
    assert!(
        calls
            .last()
            .is_some_and(|call| call.contains(&format!("sha={SHA}")))
    );
    assert!(calls.iter().all(|call| {
        !call
            .iter()
            .any(|arg| arg.contains("admin") || arg.contains("auto"))
    }));
    Ok(())
}

#[test]
fn wrong_revision_unconfirmed_reviews_and_rejected_merges_are_errors() -> TestResult {
    for (permission, response) in [
        (
            Permission::Publish,
            json!({"commit_id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","state":"COMMENTED"}),
        ),
        (
            Permission::Approve,
            json!({"commit_id":SHA,"state":"PENDING"}),
        ),
        (Permission::Merge, json!({"merged":false})),
    ] {
        let commands = Commands::new(vec![response]);
        assert!(
            Github {
                commands: &commands
            }
            .write(&target(), permission, &verdict()?)
            .is_err()
        );
    }
    Ok(())
}

#[test]
fn bitbucket_verdicts_use_commit_comments_and_sensitive_operations_wait_for_a_human() -> TestResult
{
    let commands = Commands::new(vec![json!({"id":42})]);
    let forge = Bitbucket {
        commands: &commands,
        context: "work",
    };
    forge.write(&target(), Permission::Publish, &verdict()?)?;
    for permission in [Permission::Approve, Permission::Merge] {
        assert!(forge.write(&target(), permission, &verdict()?).is_err());
    }
    let calls = commands.calls.borrow();
    assert_eq!(calls.len(), 1);
    assert!(calls.first().is_some_and(|call| call.contains(&format!(
        "/repositories/acme-corp/service/commit/{SHA}/comments"
    ))));
    let payload = calls
        .first()
        .ok_or("commit comment call")?
        .windows(2)
        .find_map(|args| match args {
            [flag, payload] if flag == "--input" => Some(payload),
            _ => None,
        })
        .ok_or("commit comment input")?;
    let payload: Value = serde_json::from_str(payload)?;
    assert_eq!(
        payload
            .pointer("/content/raw")
            .and_then(Value::as_str)
            .and_then(|body| body.lines().next()),
        Some("<!-- pr-verdict:7:aaaaaaaaaaaa -->")
    );
    Ok(())
}

#[test]
fn bitbucket_reads_uuid_identity_and_never_treats_unknown_gates_as_satisfied() -> TestResult {
    let bot = "{11111111-1111-1111-1111-111111111111}";
    let reviewer = "{22222222-2222-2222-2222-222222222222}";
    let commands = Commands::new(vec![
        json!({"uuid":bot,"display_name":"work-bot"}),
        json!({
            "destination":{"repository":{"full_name":"acme-corp/service"}},
            "source":{"commit":{"hash":SHA},"branch":{"name":"service-fix"}},
            "reviewers":[{"uuid":reviewer,"display_name":"work-bot"}],
            "state":"OPEN","title":"Service fix","description":"Neutral data"
        }),
    ]);
    let snapshot = Bitbucket {
        commands: &commands,
        context: "work",
    }
    .snapshot(&target())?;
    assert_eq!(snapshot.bot, bot);
    assert_eq!(snapshot.requested_reviewers, [reviewer]);
    assert!(!snapshot.protections_satisfied);
    assert!(!snapshot.can_approve);
    assert!(!snapshot.can_merge);
    Ok(())
}

#[test]
fn github_verdict_requires_the_reviewer_and_the_reviewed_head() -> TestResult {
    use agent_supervisor_domain::{Forge, PullRequestKey, PullRequestNumber, RepositoryId};
    use agent_supervisor_forge::dispatch::{ReviewVerdict, review_verdict};

    let pr = PullRequestKey::new(
        Forge::Github,
        RepositoryId::parse("acme-corp/service")?,
        PullRequestNumber::new(7)?,
    );
    let head = CommitSha::parse(SHA)?;
    let other_head = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    for (author, commit, status, expected) in [
        (1001, SHA, "APPROVED", ReviewVerdict::Published),
        (1002, SHA, "APPROVED", ReviewVerdict::Missing),
        (
            1001,
            other_head,
            "CHANGES_REQUESTED",
            ReviewVerdict::Missing,
        ),
        (1001, SHA, "DISMISSED", ReviewVerdict::Missing),
        (1001, SHA, "COMMENTED", ReviewVerdict::Missing),
    ] {
        let commands = Commands::new(vec![
            json!([[{
                "user": {"id": author}, "commit_id": commit, "state": status,
                "submitted_at": "2026-12-15T14:13:00Z", "body": "Ordinary review text."
            }]]),
            json!([[]]),
        ]);
        assert_eq!(
            review_verdict(&commands, None, &pr, &head, "1001")?,
            expected
        );
    }
    let commands = Commands::new(vec![
        json!([[]]),
        json!([
            [{"user":{"id":1001}, "body":"<!-- pr-verdict:8:aaaaaaaaaaaa -->\nDifferent PR."}],
            [{"user":{"id":1002}, "body":"<!-- pr-verdict:7:aaaaaaaaaaaa -->\nDifferent author."},
             {"user":{"id":1001}, "body":"<!-- pr-verdict:7:aaaaaaaaaaaa -->\nVerdict."}]
        ]),
    ]);
    assert_eq!(
        review_verdict(&commands, None, &pr, &head, "1001")?,
        ReviewVerdict::Published
    );
    assert_eq!(commands.calls.borrow().len(), 2);
    let commands = Commands::new(vec![json!([[{
        "user":{"id":1001}, "state":"APPROVED", "commit_id":null,
        "submitted_at":"2026-12-15T14:13:00Z"
    }]])]);
    assert!(review_verdict(&commands, None, &pr, &head, "1001").is_err());
    Ok(())
}

#[test]
fn bitbucket_verdicts_use_pr_comments_or_commit_comments_scoped_to_the_pr() -> TestResult {
    use agent_supervisor_domain::{Forge, PullRequestKey, PullRequestNumber, RepositoryId};
    use agent_supervisor_forge::dispatch::{ReviewVerdict, review_verdict};

    let pr = PullRequestKey::new(
        Forge::Bitbucket,
        RepositoryId::parse("acme-corp/service")?,
        PullRequestNumber::new(7)?,
    );
    let head = CommitSha::parse(SHA)?;
    let body = "<!-- pr-verdict:7:aaaaaaaaaaaa -->\nVerdict.";
    let marked = json!({"user":{"uuid":"{reviewer}"},"content":{"raw":body}});
    let reply = json!({"user":{"uuid":"{reviewer}"},"content":{"raw":body},"parent":{"id":5}});
    let deleted = json!({"user":{"uuid":"{reviewer}"},"content":{"raw":body},"deleted":true});
    let foreign = json!({"user":{"uuid":"{someone-else}"},"content":{"raw":body}});
    let legacy_body = format!(
        "Evaluated commit: {SHA}\n\n## Changes\nChanges.\n\n## Tests\nPassed.\n\n## Caveats\nNone."
    );
    let legacy = json!({"user":{"uuid":"{reviewer}"},"content":{"raw":legacy_body}});
    for (pr_comments, commit_comments, expected, reads) in [
        (json!([marked]), json!([]), ReviewVerdict::Published, 1),
        (
            json!([reply, deleted, foreign]),
            json!([marked]),
            ReviewVerdict::Published,
            2,
        ),
        (
            json!([]),
            json!([legacy]),
            ReviewVerdict::UnscopedCommitComment,
            2,
        ),
    ] {
        let commands = Commands::new(vec![
            json!({"values":pr_comments}),
            json!({"values":commit_comments}),
        ]);
        assert_eq!(
            review_verdict(&commands, Some("work"), &pr, &head, "reviewer")?,
            expected
        );
        let calls = commands.calls.borrow();
        assert_eq!(calls.len(), reads);
        for call in &*calls {
            assert!(call.windows(2).any(|args| args == ["--context", "work"]));
            assert!(call.windows(2).any(|args| args == ["--method", "GET"]));
        }
        if reads == 2 {
            assert_eq!(
                calls
                    .get(1)
                    .and_then(|call| call.get(1))
                    .ok_or("commit comment request")?,
                &format!("/repositories/acme-corp/service/commit/{SHA}/comments?pagelen=100")
            );
        }
    }

    let commands = Commands::new(vec![
        json!({"values":[],"next":"https://api.bitbucket.org/2.0/repositories/acme-corp/service/pullrequests/7/comments?page=2"}),
        json!({"values":[marked]}),
    ]);
    assert_eq!(
        review_verdict(&commands, None, &pr, &head, "reviewer")?,
        ReviewVerdict::Published
    );
    let commands = Commands::new(vec![
        json!({"values": [], "next":"https://api.bitbucket.org/2.0/repositories/acme-corp/service/pullrequests/8/comments?page=2"}),
    ]);
    assert!(review_verdict(&commands, None, &pr, &head, "reviewer").is_err());
    assert_eq!(commands.calls.borrow().len(), 1);
    Ok(())
}

#[test]
fn github_withdraw_review_request_removes_only_configured_reviewer_and_verifies_confirmation()
-> TestResult {
    use agent_supervisor_forge::WithdrawReviewOutcome;

    let commands = Commands::new(vec![
        json!({"requested_reviewers":[{"login":"casey"}]}),
        json!({"requested_reviewers":[{"login":"work-bot"},{"login":"casey"}]}),
    ]);
    let forge = Github {
        commands: &commands,
    };
    assert_eq!(
        forge.withdraw_review_request(&target(), "work-bot")?,
        WithdrawReviewOutcome::Withdrawn
    );
    let first = commands
        .calls
        .borrow()
        .first()
        .cloned()
        .ok_or("first call")?;
    assert_eq!(
        first,
        vec![
            "api",
            "--hostname",
            "github.com",
            "repos/acme-corp/service/pulls/7/requested_reviewers",
            "--method",
            "DELETE",
            "-f",
            "reviewers[]=work-bot",
        ]
    );
    assert!(
        forge
            .withdraw_review_request(&target(), "work-bot")
            .is_err()
    );
    assert!(
        forge
            .withdraw_review_request(&target(), " bad login")
            .is_err()
    );
    Ok(())
}

#[test]
fn bitbucket_withdraw_review_request_is_unsupported_without_writing() -> TestResult {
    use agent_supervisor_forge::WithdrawReviewOutcome;

    let commands = Commands::new(vec![]);
    let mut bb_target = target();
    bb_target.forge = WorkflowForge::Bitbucket;
    let forge = Bitbucket {
        commands: &commands,
        context: "work",
    };
    assert_eq!(
        forge.withdraw_review_request(&bb_target, "{bot-uuid}")?,
        WithdrawReviewOutcome::Unsupported
    );
    assert!(commands.calls.borrow().is_empty());
    Ok(())
}

#[test]
fn github_snapshot_captures_logins_and_non_user_reviewers_without_dropping_them() -> TestResult {
    let mut data = evidence();
    *data
        .pointer_mut("/data/repository/pullRequest/reviewRequests/nodes")
        .ok_or("nodes")? = json!([
        {"requestedReviewer":{"__typename":"User","login":"work-bot","databaseId":2001}},
        {"requestedReviewer":{"__typename":"Team","slug":"security"}}
    ]);
    let commands = Commands::new(vec![json!({"id":1001}), data]);
    let snapshot = Github {
        commands: &commands,
    }
    .snapshot(&target())?;
    assert_eq!(snapshot.requested_reviewers, ["2001", "team:security"]);
    assert_eq!(
        snapshot.reviewer_logins.get("2001").map(String::as_str),
        Some("work-bot")
    );
    Ok(())
}
