use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_collect::bitbucket::{
    BUDGET_EXHAUSTED_CODE, BitbucketPassHints, DEFAULT_MAX_REQUESTS_PER_PASS,
    digest_bitbucket_with_hints,
};
use agent_supervisor_domain::{CommitSha, ErrorCode, Forge, PullRequestKey, PullRequestNumber};

use super::*;

fn active_cloud_pr(
    id: u64,
    short_hash: &str,
    updated_on: &str,
    comment_count: u64,
    task_count: u64,
) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "title": format!("PR #{id}"),
        "state": "OPEN",
        "draft": false,
        "comment_count": comment_count,
        "task_count": task_count,
        "source": { "commit": { "hash": short_hash } },
        "author": { "uuid": "{alice}" },
        "updated_on": updated_on
    })
}

struct ActiveTwoRepoFixture {
    config: BitbucketConfig,
    transport: FixtureTransport,
    all_heads: BTreeMap<PullRequestKey, CommitSha>,
}

fn build_active_two_repo_fixture(
    prs_per_repo: u64,
) -> Result<ActiveTwoRepoFixture, Box<dyn Error>> {
    let mut responses = serde_json::Map::new();
    let mut all_heads = BTreeMap::new();
    let repos = ["acme/api", "acme/web"];
    for (repo_idx, repo) in repos.iter().enumerate() {
        let repo_id = RepositoryId::parse(*repo)?;
        let mut values = Vec::new();
        for id in 1..=prs_per_repo {
            let full_sha = format!("{repo_idx:01x}{id:011x}{id:028x}");
            let short_sha = full_sha.get(..12).ok_or("short sha")?;
            all_heads.insert(
                PullRequestKey::new(
                    Forge::Bitbucket,
                    repo_id.clone(),
                    PullRequestNumber::new(id)?,
                ),
                CommitSha::parse(&full_sha)?,
            );
            let comment_count = u64::from(id.rem_euclid(2) == 0);
            let task_count = u64::from(id.rem_euclid(5) == 0);
            let updated_on = format!(
                "2026-12-16T10:{:02}:{:02}Z",
                id.div_euclid(60),
                id.rem_euclid(60)
            );
            values.push(active_cloud_pr(
                id,
                short_sha,
                &updated_on,
                comment_count,
                task_count,
            ));
            responses.insert(
                format!("/repositories/{repo}/commit/{short_sha}"),
                serde_json::json!({ "type": "commit", "hash": full_sha }),
            );
            responses.insert(
                format!("/repositories/{repo}/commit/{full_sha}/statuses?pagelen=100"),
                serde_json::json!({
                    "values": [{
                        "key": "ci/build",
                        "state": if id.rem_euclid(7) == 0 { "NOT_RUN" } else { "SUCCESSFUL" },
                        "updated_on": "2026-12-16T11:00:00Z"
                    }]
                }),
            );
            responses.insert(
                format!("/repositories/{repo}/pullrequests/{id}/comments?pagelen=100"),
                serde_json::json!({ "values": [] }),
            );
            responses.insert(
                format!("/repositories/{repo}/pullrequests/{id}/tasks?pagelen=100"),
                serde_json::json!({ "values": [] }),
            );
            responses.insert(
                format!("/repositories/{repo}/pipelines?target.commit.hash={full_sha}&pagelen=100"),
                serde_json::json!({ "values": [] }),
            );
        }
        responses.insert(
            format!("/repositories/{repo}/pullrequests?state=OPEN&pagelen=50"),
            serde_json::json!({ "values": values }),
        );
    }
    let repo_ids = repos
        .iter()
        .map(|repo| RepositoryId::parse(*repo))
        .collect::<Result<Vec<_>, _>>()?;
    let config = BitbucketConfig::cloud_sources(repo_ids, false)?;
    let transport = FixtureTransport {
        responses: serde_json::Value::Object(responses),
        calls: RefCell::new(Vec::new()),
    };
    Ok(ActiveTwoRepoFixture {
        config,
        transport,
        all_heads,
    })
}

#[test]
fn not_run_ci_state_is_mapped_to_completed_skipped_for_statuses_and_steps()
-> Result<(), Box<dyn Error>> {
    let mut transport = FixtureTransport::cloud()?;
    *transport
        .first_mut(STATUSES)?
        .get_mut("state")
        .ok_or("missing status state")? = "NOT_RUN".into();
    *transport
        .first_mut(PIPELINES)?
        .get_mut("state")
        .ok_or("missing pipeline state")? = serde_json::json!({ "name": "NOT_RUN" });
    *transport
        .first_mut(PIPELINES)?
        .get_mut("completed_on")
        .ok_or("missing pipeline completed_on")? = serde_json::Value::Null;
    *transport
        .first_mut(STEPS)?
        .get_mut("state")
        .ok_or("missing step state")? = serde_json::json!({
        "name": "COMPLETED",
        "result": { "name": "NOT_RUN" }
    });
    *transport
        .first_mut(STEPS)?
        .get_mut("started_on")
        .ok_or("missing started_on")? = serde_json::Value::Null;
    *transport
        .first_mut(STEPS)?
        .get_mut("completed_on")
        .ok_or("missing completed_on")? = serde_json::Value::Null;

    let result = collect(&transport)?;
    assert!(!result.is_partial(), "{:?}", result.partial_errors());
    let pr = result.pull_requests().first().ok_or("missing PR")?;
    let status_run = pr
        .ci_runs()
        .iter()
        .find(|run| run.id().as_str().starts_with("status/"))
        .ok_or("missing status run")?;
    assert_eq!(status_run.status(), CiStatus::Completed);
    assert_eq!(status_run.conclusion(), Some(CiConclusion::Skipped));
    let pipeline_run = pr
        .ci_runs()
        .iter()
        .find(|run| run.id().as_str().starts_with("pipeline/"))
        .ok_or("missing pipeline run")?;
    assert_eq!(pipeline_run.status(), CiStatus::Completed);
    assert_eq!(pipeline_run.conclusion(), Some(CiConclusion::Skipped));
    let step_run = pr
        .ci_runs()
        .iter()
        .find(|run| run.id().as_str().starts_with("step/"))
        .ok_or("missing step run")?;
    assert_eq!(step_run.status(), CiStatus::Completed);
    assert_eq!(step_run.conclusion(), Some(CiConclusion::Skipped));
    assert_eq!(step_run.updated_at(), None);

    *transport
        .first_mut(STEPS)?
        .get_mut("started_on")
        .ok_or("missing started_on")? = "not-a-timestamp".into();
    assert!(collect(&transport)?.is_partial());
    Ok(())
}

#[test]
fn cloud_commit_sha_cache_reuses_heads_in_pass_and_across_passes_and_refreshes_on_push()
-> Result<(), Box<dyn Error>> {
    let short_a = "a1b2c3d4e5f6";
    let full_a = "a1b2c3d4e5f60123456789abcdef0123456789ab";
    let short_b = "b1c2d3e4f5a6";
    let full_b = "b1c2d3e4f5a60123456789abcdef0123456789cd";
    let mut responses = serde_json::Map::new();
    responses.insert(
        PRS.to_owned(),
        serde_json::json!({
            "values": [
                active_cloud_pr(1, short_a, "2026-12-16T11:00:00Z", 0, 0),
                active_cloud_pr(2, short_a, "2026-12-16T11:00:00Z", 0, 0),
            ]
        }),
    );
    responses.insert(
        format!("/repositories/acme/service/commit/{short_a}"),
        serde_json::json!({ "type": "commit", "hash": full_a }),
    );
    responses.insert(
        format!("/repositories/acme/service/commit/{short_b}"),
        serde_json::json!({ "type": "commit", "hash": full_b }),
    );
    for sha in [full_a, full_b] {
        responses.insert(
            format!("/repositories/acme/service/commit/{sha}/statuses?pagelen=100"),
            serde_json::json!({ "values": [] }),
        );
        responses.insert(
            format!("/repositories/acme/service/pipelines?target.commit.hash={sha}&pagelen=100"),
            serde_json::json!({ "values": [] }),
        );
    }

    let mut transport = FixtureTransport {
        responses: serde_json::Value::Object(responses),
        calls: RefCell::new(Vec::new()),
    };
    let pass1 = collect(&transport)?;
    assert!(!pass1.is_partial(), "{:?}", pass1.partial_errors());
    assert_eq!(pass1.pull_requests().len(), 2);
    let commit_calls_pass1 = transport
        .calls
        .borrow()
        .iter()
        .filter(|path| path.ends_with(&format!("/commit/{short_a}")))
        .count();
    assert_eq!(
        commit_calls_pass1, 1,
        "shared abbreviated commit hash must be resolved only once per pass"
    );

    transport.calls.borrow_mut().clear();
    let pass2 = digest_bitbucket(
        &config()?,
        Some(&pass1),
        Timestamp::parse("2026-12-16T12:10:00Z")?,
        &transport,
    )?;
    assert!(!pass2.is_partial(), "{:?}", pass2.partial_errors());
    assert!(
        !transport
            .calls
            .borrow()
            .iter()
            .any(|path| path.ends_with(short_a)),
        "unchanged abbreviated commit hash must be reused from previous pass"
    );

    *transport
        .response_mut(PRS)?
        .pointer_mut("/values/0/source/commit/hash")
        .ok_or("PR 1 hash")? = short_b.into();
    transport.calls.borrow_mut().clear();
    let pass3 = digest_bitbucket(
        &config()?,
        Some(&pass2),
        Timestamp::parse("2026-12-16T12:20:00Z")?,
        &transport,
    )?;
    assert!(!pass3.is_partial(), "{:?}", pass3.partial_errors());
    assert!(
        transport
            .calls
            .borrow()
            .iter()
            .any(|path| path.ends_with(short_b)),
        "updated PR head must resolve the new commit SHA"
    );
    assert!(
        pass3
            .pull_requests()
            .iter()
            .any(|pr| pr.number().get() == 1 && pr.head_sha().as_str() == full_b)
    );
    Ok(())
}

#[test]
fn cloud_zero_counts_skip_comments_and_tasks_unless_pr_had_open_task() -> Result<(), Box<dyn Error>>
{
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let mut transport = FixtureTransport::cloud()?;
    let pr = transport.first_mut(PRS)?;
    pr.as_object_mut()
        .ok_or("pr object")?
        .insert("comment_count".to_owned(), 0.into());
    pr.as_object_mut()
        .ok_or("pr object")?
        .insert("task_count".to_owned(), 0.into());
    transport
        .responses
        .as_object_mut()
        .ok_or("responses")?
        .remove(COMMENTS);
    transport
        .responses
        .as_object_mut()
        .ok_or("responses")?
        .remove(TASKS);

    let result = collect(&transport)?;
    assert!(!result.is_partial(), "{:?}", result.partial_errors());
    assert_eq!(result.api_consumption().consumed(), 4);
    assert!(
        !transport
            .calls
            .borrow()
            .iter()
            .any(|path| path.contains("/comments") || path.contains("/tasks"))
    );

    let mut resolved_transport = FixtureTransport::cloud()?;
    *resolved_transport
        .first_mut(TASKS)?
        .get_mut("state")
        .ok_or("task state")? = "RESOLVED".into();
    let pr = resolved_transport.first_mut(PRS)?;
    pr.as_object_mut()
        .ok_or("pr object")?
        .insert("comment_count".to_owned(), 0.into());
    pr.as_object_mut()
        .ok_or("pr object")?
        .insert("task_count".to_owned(), 0.into());
    let hints = BitbucketPassHints {
        known_heads: BTreeMap::from([(
            PullRequestKey::new(
                Forge::Bitbucket,
                RepositoryId::parse("acme/service")?,
                PullRequestNumber::new(42)?,
            ),
            CommitSha::parse(sha)?,
        )]),
        open_task_prs: BTreeSet::from([PullRequestKey::new(
            Forge::Bitbucket,
            RepositoryId::parse("acme/service")?,
            PullRequestNumber::new(42)?,
        )]),
        merge_targets: BTreeMap::new(),
    };
    let after_resolution = digest_bitbucket_with_hints(
        &config()?,
        None,
        &hints,
        Timestamp::parse("2026-12-16T12:10:00Z")?,
        &resolved_transport,
    )?;
    assert!(
        !after_resolution.is_partial(),
        "{:?}",
        after_resolution.partial_errors()
    );
    assert!(
        resolved_transport
            .calls
            .borrow()
            .iter()
            .any(|path| path == TASKS),
        "PR with previously open task must still fetch /tasks when task_count drops to 0"
    );
    assert!(
        events(&after_resolution)
            .contains(&"bitbucket:acme/service#42:task=9223372036854775807:resolved".to_owned())
    );
    Ok(())
}

#[test]
fn active_two_repo_cloud_collection_covers_all_prs_without_starvation() -> Result<(), Box<dyn Error>>
{
    let ActiveTwoRepoFixture {
        config: cfg,
        transport,
        all_heads,
    } = build_active_two_repo_fixture(30)?;
    assert_eq!(cfg.max_requests_per_pass(), DEFAULT_MAX_REQUESTS_PER_PASS);

    let pass1 = digest_bitbucket(
        &cfg,
        None,
        Timestamp::parse("2026-12-16T12:00:00Z")?,
        &transport,
    )?;
    assert!(
        pass1
            .pull_requests()
            .iter()
            .any(|pr| pr.repository().as_str() == "acme/api"),
        "expected PRs from acme/api on pass 1"
    );
    assert!(
        pass1
            .pull_requests()
            .iter()
            .any(|pr| pr.repository().as_str() == "acme/web"),
        "expected PRs from acme/web on pass 1 (no repo starvation)"
    );

    let pass2 = digest_bitbucket(
        &cfg,
        Some(&pass1),
        Timestamp::parse("2026-12-16T12:10:00Z")?,
        &transport,
    )?;
    let seen_two_passes: BTreeSet<_> = pass1
        .pull_requests()
        .iter()
        .chain(pass2.pull_requests())
        .map(|pr| (pr.repository().as_str().to_owned(), pr.number().get()))
        .collect();
    assert_eq!(
        seen_two_passes.len(),
        60,
        "all 60 PRs across both repos must be collected across two cold passes"
    );

    let warm_hints = BitbucketPassHints {
        known_heads: all_heads,
        open_task_prs: BTreeSet::new(),
        merge_targets: BTreeMap::new(),
    };
    let warm = digest_bitbucket_with_hints(
        &cfg,
        Some(&pass2),
        &warm_hints,
        Timestamp::parse("2026-12-16T12:20:00Z")?,
        &transport,
    )?;
    assert!(
        !warm.is_partial(),
        "warm pass of 60 active PRs should fit in default budget: {:?}",
        warm.partial_errors()
    );
    assert_eq!(warm.pull_requests().len(), 60);
    assert!(warm.api_consumption().consumed() <= DEFAULT_MAX_REQUESTS_PER_PASS);
    Ok(())
}

#[test]
fn tight_budget_rotates_fairly_across_repositories_and_marks_budget_exhausted_code()
-> Result<(), Box<dyn Error>> {
    let ActiveTwoRepoFixture {
        config: base_cfg,
        transport,
        all_heads,
    } = build_active_two_repo_fixture(8)?;
    let cfg = base_cfg.with_polling(600, 1000, 18)?;
    let hints = BitbucketPassHints {
        known_heads: all_heads,
        open_task_prs: BTreeSet::new(),
        merge_targets: BTreeMap::new(),
    };

    let pass1 = digest_bitbucket_with_hints(
        &cfg,
        None,
        &hints,
        Timestamp::parse("2026-12-16T12:00:00Z")?,
        &transport,
    )?;
    assert!(pass1.is_partial());
    assert!(pass1.partial_errors().iter().all(|error| matches!(
        error.code().map(ErrorCode::as_str),
        Some(BUDGET_EXHAUSTED_CODE | agent_supervisor_domain::BITBUCKET_DISCUSSION_PARTIAL)
    )));

    let pass2 = digest_bitbucket_with_hints(
        &cfg,
        Some(&pass1),
        &hints,
        Timestamp::parse("2026-12-16T12:10:00Z")?,
        &transport,
    )?;
    let pass3 = digest_bitbucket_with_hints(
        &cfg,
        Some(&pass2),
        &hints,
        Timestamp::parse("2026-12-16T12:20:00Z")?,
        &transport,
    )?;
    let seen: BTreeSet<_> = pass1
        .pull_requests()
        .iter()
        .chain(pass2.pull_requests())
        .chain(pass3.pull_requests())
        .map(|pr| (pr.repository().as_str().to_owned(), pr.number().get()))
        .collect();
    assert_eq!(
        seen.len(),
        16,
        "tight budget must rotate through all 16 PRs across both repos"
    );
    Ok(())
}

fn review_and_pipeline_fixture() -> Result<ActiveTwoRepoFixture, Box<dyn Error>> {
    let ActiveTwoRepoFixture {
        config,
        mut transport,
        all_heads,
    } = build_active_two_repo_fixture(21)?;
    let repos: BTreeSet<_> = config.repositories().iter().cloned().collect();
    let config = config.with_review_repositories(repos.clone());
    let mut sample = FixtureTransport::cloud()?;
    let pipeline = sample.first_mut(PIPELINES)?.clone();
    let steps = sample.response_mut(STEPS)?.clone();
    let comments = sample.response_mut(COMMENTS)?.clone();
    let tasks = sample.response_mut(TASKS)?.clone();
    let replies = transport.responses.as_object_mut().ok_or("response map")?;
    replies.insert("/user".to_owned(), serde_json::json!({"uuid":"{reader}"}));
    for (key, sha) in &all_heads {
        let repo = key.repository();
        let number = key.number();
        let root = format!("/repositories/{repo}/pullrequests/{number}");
        replies.insert(format!("{root}/comments?pagelen=100"), comments.clone());
        replies.insert(format!("{root}/tasks?pagelen=100"), tasks.clone());
        let uuid = format!("pipeline-{number}");
        let mut pipeline = pipeline.clone();
        *pipeline.get_mut("uuid").ok_or("pipeline UUID")? = serde_json::json!(uuid);
        *pipeline
            .pointer_mut("/target/commit/hash")
            .ok_or("pipeline head")? = serde_json::json!(sha);
        replies.insert(
            format!("/repositories/{repo}/pipelines?target.commit.hash={sha}&pagelen=100"),
            serde_json::json!({"values": [pipeline]}),
        );
        replies.insert(
            format!("/repositories/{repo}/pipelines/{uuid}/steps?pagelen=100"),
            steps.clone(),
        );
    }
    for repo in repos {
        let endpoint = format!("/repositories/{repo}/pullrequests?state=OPEN&pagelen=50");
        let mut listing = replies.remove(&endpoint).ok_or("PR listing")?;
        let listed = listing
            .get_mut("values")
            .and_then(serde_json::Value::as_array_mut)
            .ok_or("listed pull requests")?;
        for pr in listed {
            let pr = pr.as_object_mut().ok_or("listed pull request")?;
            pr.insert("comment_count".to_owned(), 2.into());
            pr.insert(
                "reviewers".to_owned(),
                serde_json::json!([{"uuid":"{reader}"}]),
            );
            pr.insert("participants".to_owned(), serde_json::json!([]));
        }
        replies.insert(
            format!("{endpoint}&fields=%2Bvalues.reviewers%2C%2Bvalues.participants"),
            listing,
        );
    }
    Ok(ActiveTwoRepoFixture {
        config,
        transport,
        all_heads,
    })
}

#[test]
fn cloud_budget_keeps_discussions_complete_while_pipeline_steps_rotate()
-> Result<(), Box<dyn Error>> {
    let ActiveTwoRepoFixture {
        config,
        transport,
        all_heads,
    } = review_and_pipeline_fixture()?;
    let hints = BitbucketPassHints {
        known_heads: all_heads,
        ..BitbucketPassHints::default()
    };
    let mut previous = None;
    let mut seen_steps = BTreeSet::new();
    for time in ["2026-12-16T12:00:00Z", "2026-12-16T12:10:00Z"] {
        transport.calls.borrow_mut().clear();
        let result = digest_bitbucket_with_hints(
            &config,
            previous.as_ref(),
            &hints,
            Timestamp::parse(time)?,
            &transport,
        )?;
        assert_eq!(
            result.api_consumption().consumed(),
            DEFAULT_MAX_REQUESTS_PER_PASS
        );
        assert_eq!(result.pull_requests().len(), 42);
        assert!(!result.partial_errors().is_empty());
        assert!(result.partial_errors().iter().all(|error| {
            error.code().map(ErrorCode::as_str)
                == Some(agent_supervisor_domain::BITBUCKET_STEPS_PARTIAL)
        }));
        let calls = transport.calls.borrow();
        let first_step = calls
            .iter()
            .position(|path| path.contains("/steps?"))
            .ok_or("no steps")?;
        let last_discussion = calls
            .iter()
            .rposition(|path| path.contains("/comments?") || path.contains("/tasks?"))
            .ok_or("no discussion")?;
        assert!(last_discussion < first_step);
        let degraded = agent_supervisor_domain::DegradedScopes::from_adapter_result(&result);
        for pr in result.pull_requests() {
            assert_eq!(pr.comments().len(), 2);
            assert_eq!(
                pr.tasks().len(),
                usize::from(pr.number().get().is_multiple_of(5))
            );
            assert_eq!(pr.requested_reviewers().ok_or("reviewers")?.len(), 1);
            assert!(!degraded.covers_pr(&pr.key()));
            for event in pr.event_ids() {
                if matches!(event, EventId::Comment { .. } | EventId::Task { .. }) {
                    assert!(!degraded.covers_pr_event(&event, &pr.key()));
                }
            }
            if pr
                .ci_runs()
                .iter()
                .any(|run| run.id().as_str().starts_with("step/"))
            {
                seen_steps.insert(pr.key());
            }
        }
        previous = Some(result);
    }
    assert_eq!(
        seen_steps.len(),
        42,
        "deferred steps must be read on the next pass"
    );
    Ok(())
}

#[test]
fn cloud_discussion_is_refreshed_when_pr_head_and_timestamp_are_unchanged()
-> Result<(), Box<dyn Error>> {
    let mut transport = FixtureTransport::cloud()?;
    let previous = collect(&transport)?;
    *transport
        .first_mut(COMMENTS)?
        .get_mut("updated_on")
        .ok_or("comment timestamp")? = "2026-12-16T12:01:00Z".into();
    *transport
        .first_mut(TASKS)?
        .get_mut("state")
        .ok_or("task state")? = "RESOLVED".into();
    let result = digest_bitbucket(
        &config()?,
        Some(&previous),
        Timestamp::parse("2026-12-16T12:10:00Z")?,
        &transport,
    )?;
    assert!(!result.is_partial());
    let pr = result.pull_requests().first().ok_or("PR")?;
    assert!(pr.comments().iter().any(|comment| {
        comment.id().as_str() == "9007199254740993"
            && comment.updated_at().as_str() == "2026-12-16T12:01:00Z"
    }));
    let changes = reconcile_snapshot(&snapshot(&previous), &result).new_events;
    assert!(changes.iter().any(|event| matches!(
        event,
        EventId::Task {
            state: TaskState::Resolved,
            ..
        }
    )));
    Ok(())
}

#[test]
fn merged_lookup_rejects_open_and_prefix_matches() -> Result<(), Box<dyn Error>> {
    let mut transport = FixtureTransport::cloud()?;
    let filter = concat!(
        "title%20%7E%20%22ACME-17%22%20OR%20title%20%7E%20%22acme-17%22",
        "%20OR%20source.branch.name%20%7E%20%22ACME-17%22",
        "%20OR%20source.branch.name%20%7E%20%22acme-17%22"
    );
    let endpoint =
        format!("/repositories/acme/service/pullrequests?state=MERGED&pagelen=25&q={filter}");
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let mut prefix = active_cloud_pr(10, sha, "2026-12-16T10:00:00Z", 0, 0);
    let prefix_fields = prefix.as_object_mut().ok_or("prefixed PR")?;
    prefix_fields.insert("state".to_owned(), "MERGED".into());
    prefix_fields.insert("title".to_owned(), "Implement ACME-170".into());
    let mut open = active_cloud_pr(11, sha, "2026-12-16T10:00:00Z", 0, 0);
    open.as_object_mut()
        .ok_or("open PR")?
        .insert("title".to_owned(), "Implement ACME-17".into());
    let mut merged = active_cloud_pr(12, sha, "2026-12-16T10:00:00Z", 0, 0);
    let merged_fields = merged.as_object_mut().ok_or("merged PR")?;
    merged_fields.insert("state".to_owned(), "MERGED".into());
    merged_fields.insert(
        "source".to_owned(),
        serde_json::json!({
            "commit": {"hash": sha},
            "branch": {"name": "feature/acme-17-workflow"}
        }),
    );
    let hints = BitbucketPassHints {
        merge_targets: BTreeMap::from([(
            RepositoryId::parse("acme/service")?,
            BTreeSet::from(["ACME-17".to_owned()]),
        )]),
        ..BitbucketPassHints::default()
    };
    for (rows, expected) in [
        (vec![prefix.clone(), open.clone()], None),
        (vec![prefix, open, merged], Some(12)),
    ] {
        transport
            .responses
            .as_object_mut()
            .ok_or("response map")?
            .insert(endpoint.clone(), serde_json::json!({"values": rows}));
        let result = digest_bitbucket_with_hints(
            &config()?,
            None,
            &hints,
            Timestamp::parse("2026-12-16T12:00:00Z")?,
            &transport,
        )?;
        assert!(!result.is_partial());
        assert_eq!(
            result
                .pull_requests()
                .iter()
                .find(|pr| pr.state() == agent_supervisor_domain::PullRequestState::Merged)
                .map(|pr| pr.number().get()),
            expected,
        );
    }
    Ok(())
}

fn saturated_70_pr_fixture(
    include_tasks: bool,
) -> Result<(BitbucketConfig, FixtureTransport), Box<dyn Error>> {
    let repo = "demo/repo";
    let repo_id = RepositoryId::parse(repo)?;
    let page1 = format!("/repositories/{repo}/pullrequests?state=OPEN&pagelen=50");
    let page2 = format!("{page1}&page=2");
    let mut responses = serde_json::Map::new();
    let mut first_page = Vec::with_capacity(50);
    let mut second_page = Vec::with_capacity(20);
    let mut sample = FixtureTransport::cloud()?;
    let template_pipeline = sample.first_mut(PIPELINES)?.clone();
    let template_steps = sample.response_mut(STEPS)?.clone();
    let template_comments = sample.response_mut(COMMENTS)?.clone();
    let template_tasks = sample.response_mut(TASKS)?.clone();
    for id in 1..=70_u64 {
        let sha = format!("{id:040x}");
        let pr = active_cloud_pr(
            id,
            &sha,
            "2026-12-16T11:00:00Z",
            1,
            u64::from(include_tasks),
        );
        if id <= 50 {
            first_page.push(pr);
        } else {
            second_page.push(pr);
        }
        responses.insert(
            format!("/repositories/{repo}/commit/{sha}/statuses?pagelen=100"),
            serde_json::json!({ "values": [] }),
        );
        let uuid = format!("pipeline-{id}");
        let mut pipeline = template_pipeline.clone();
        *pipeline.get_mut("uuid").ok_or("pipeline uuid")? = serde_json::json!(uuid);
        *pipeline
            .pointer_mut("/target/commit/hash")
            .ok_or("pipeline head")? = serde_json::json!(sha);
        responses.insert(
            format!("/repositories/{repo}/pipelines?target.commit.hash={sha}&pagelen=100"),
            serde_json::json!({ "values": [pipeline] }),
        );
        responses.insert(
            format!("/repositories/{repo}/pipelines/{uuid}/steps?pagelen=100"),
            template_steps.clone(),
        );
        responses.insert(
            format!("/repositories/{repo}/pullrequests/{id}/comments?pagelen=100"),
            template_comments.clone(),
        );
        if include_tasks {
            responses.insert(
                format!("/repositories/{repo}/pullrequests/{id}/tasks?pagelen=100"),
                template_tasks.clone(),
            );
        }
    }
    responses.insert(
        page1,
        serde_json::json!({
            "values": first_page,
            "next": format!("https://api.bitbucket.org/2.0{page2}")
        }),
    );
    responses.insert(
        page2,
        serde_json::json!({ "values": second_page, "next": null }),
    );
    let config = BitbucketConfig::cloud_sources(vec![repo_id], false)?;
    let transport = FixtureTransport {
        responses: serde_json::Value::Object(responses),
        calls: RefCell::new(Vec::new()),
    };
    Ok((config, transport))
}

#[test]
fn saturated_70_pr_cloud_budget_rotates_discussions_and_steps_without_starvation()
-> Result<(), Box<dyn Error>> {
    for (include_tasks, expected_discussion_share, expected_step_share) in
        [(true, 8_usize, 8_usize), (false, 16_usize, 8_usize)]
    {
        let (config, transport) = saturated_70_pr_fixture(include_tasks)?;
        let discussion_bound = 70_usize.div_ceil(expected_discussion_share) + 1;
        let step_bound = 70_usize.div_ceil(expected_step_share) + 1;
        let max_polls = discussion_bound.max(step_bound);
        let mut previous = None;
        let mut seen_discussions = BTreeSet::new();
        let mut seen_steps = BTreeSet::new();
        let mut all_discussions_by = None;
        let mut all_steps_by = None;

        for poll in 1..=max_polls {
            let minutes = u64::try_from(poll - 1)? * 10;
            let at = format!(
                "2026-12-16T{:02}:{:02}:00Z",
                12 + minutes.div_euclid(60),
                minutes.rem_euclid(60)
            );
            transport.calls.borrow_mut().clear();
            let result = digest_bitbucket(
                &config,
                previous.as_ref(),
                Timestamp::parse(&at)?,
                &transport,
            )?;
            let consumed = result.api_consumption().consumed();
            assert!(
                consumed <= DEFAULT_MAX_REQUESTS_PER_PASS,
                "poll {poll} consumed {consumed} > {DEFAULT_MAX_REQUESTS_PER_PASS}"
            );
            assert_eq!(
                u64::try_from(transport.calls.borrow().len())?,
                consumed,
                "transport call count must match reported consumption"
            );
            assert_eq!(result.pull_requests().len(), 70);
            assert!(result.partial_errors().iter().all(|error| {
                error
                    .code()
                    .map(ErrorCode::as_str)
                    .is_some_and(agent_supervisor_domain::is_deferred_read_code)
            }));
            for pr in result.pull_requests() {
                let has_comments = !pr.comments().is_empty();
                let has_tasks = !include_tasks || !pr.tasks().is_empty();
                if has_comments && has_tasks {
                    seen_discussions.insert(pr.key());
                }
                if pr
                    .ci_runs()
                    .iter()
                    .any(|run| run.id().as_str().starts_with("step/"))
                {
                    seen_steps.insert(pr.key());
                }
            }
            if seen_discussions.len() == 70 && all_discussions_by.is_none() {
                all_discussions_by = Some(poll);
            }
            if seen_steps.len() == 70 && all_steps_by.is_none() {
                all_steps_by = Some(poll);
            }
            previous = Some(result);
        }
        assert!(
            all_discussions_by.is_some_and(|poll| poll <= discussion_bound),
            "include_tasks={include_tasks}: discussions read by {all_discussions_by:?} (bound {discussion_bound}), seen={}",
            seen_discussions.len()
        );
        assert!(
            all_steps_by.is_some_and(|poll| poll <= step_bound),
            "include_tasks={include_tasks}: steps read by {all_steps_by:?} (bound {step_bound}), seen={}",
            seen_steps.len()
        );
    }
    Ok(())
}

#[test]
fn tight_two_request_detail_budget_alternates_between_discussion_and_steps()
-> Result<(), Box<dyn Error>> {
    let config = config()?.with_polling(600, 1000, 5)?;
    let transport = FixtureTransport::cloud()?;
    let pass1 = digest_bitbucket(
        &config,
        None,
        Timestamp::parse("2026-12-16T12:00:00Z")?,
        &transport,
    )?;
    assert_eq!(pass1.api_consumption().consumed(), 5);
    let pr1 = pass1.pull_requests().first().ok_or("pass1 PR")?;
    assert_eq!(pr1.comments().len(), 2);
    assert_eq!(pr1.tasks().len(), 1);
    assert!(pass1.partial_errors().iter().any(|error| {
        error.code().map(ErrorCode::as_str)
            == Some(agent_supervisor_domain::BITBUCKET_STEPS_PARTIAL)
    }));

    let pass2 = digest_bitbucket(
        &config,
        Some(&pass1),
        Timestamp::parse("2026-12-16T12:10:00Z")?,
        &transport,
    )?;
    assert!(pass2.api_consumption().consumed() <= 5);
    let pr2 = pass2.pull_requests().first().ok_or("pass2 PR")?;
    assert!(
        pr2.ci_runs()
            .iter()
            .any(|run| run.id().as_str().starts_with("step/")),
        "deferred steps must make progress on pass 2 even when only 2 detail requests remain"
    );
    assert!(pass2.partial_errors().iter().any(|error| {
        error.code().map(ErrorCode::as_str)
            == Some(agent_supervisor_domain::BITBUCKET_DISCUSSION_PARTIAL)
    }));

    let pass3 = digest_bitbucket(
        &config,
        Some(&pass2),
        Timestamp::parse("2026-12-16T12:20:00Z")?,
        &transport,
    )?;
    assert!(pass3.api_consumption().consumed() <= 5);
    let pr3 = pass3.pull_requests().first().ok_or("pass3 PR")?;
    assert_eq!(pr3.comments().len(), 2);
    assert_eq!(pr3.tasks().len(), 1);
    Ok(())
}

#[test]
fn tight_two_request_detail_budget_across_three_prs_never_starves_discussions()
-> Result<(), Box<dyn Error>> {
    let repo = "demo/repo";
    let mut responses = serde_json::Map::new();
    let mut values = Vec::new();
    let mut sample = FixtureTransport::cloud()?;
    let template_pipeline = sample.first_mut(PIPELINES)?.clone();
    let template_steps = sample.response_mut(STEPS)?.clone();
    let template_comments = sample.response_mut(COMMENTS)?.clone();
    let template_tasks = sample.response_mut(TASKS)?.clone();
    for id in 1..=3_u64 {
        let sha = format!("{id:040x}");
        values.push(active_cloud_pr(id, &sha, "2026-12-16T11:00:00Z", 1, 1));
        responses.insert(
            format!("/repositories/{repo}/commit/{sha}/statuses?pagelen=100"),
            serde_json::json!({ "values": [] }),
        );
        let uuid = format!("pipeline-{id}");
        let mut pipeline = template_pipeline.clone();
        *pipeline.get_mut("uuid").ok_or("pipeline uuid")? = serde_json::json!(uuid);
        *pipeline
            .pointer_mut("/target/commit/hash")
            .ok_or("pipeline head")? = serde_json::json!(sha);
        responses.insert(
            format!("/repositories/{repo}/pipelines?target.commit.hash={sha}&pagelen=100"),
            serde_json::json!({ "values": [pipeline] }),
        );
        responses.insert(
            format!("/repositories/{repo}/pipelines/{uuid}/steps?pagelen=100"),
            template_steps.clone(),
        );
        responses.insert(
            format!("/repositories/{repo}/pullrequests/{id}/comments?pagelen=100"),
            template_comments.clone(),
        );
        responses.insert(
            format!("/repositories/{repo}/pullrequests/{id}/tasks?pagelen=100"),
            template_tasks.clone(),
        );
    }
    responses.insert(
        format!("/repositories/{repo}/pullrequests?state=OPEN&pagelen=50"),
        serde_json::json!({ "values": values, "next": null }),
    );
    let config = BitbucketConfig::cloud_sources(vec![RepositoryId::parse(repo)?], false)?
        .with_polling(600, 1000, 9)?;
    let transport = FixtureTransport {
        responses: serde_json::Value::Object(responses),
        calls: RefCell::new(Vec::new()),
    };
    let mut previous = None;
    let mut seen_discussions = BTreeSet::new();
    let mut seen_steps = BTreeSet::new();
    for poll in 0..5_u64 {
        let at = format!("2026-12-16T12:{:02}:00Z", poll * 10);
        let result = digest_bitbucket(
            &config,
            previous.as_ref(),
            Timestamp::parse(&at)?,
            &transport,
        )?;
        assert!(result.api_consumption().consumed() <= 9);
        for pr in result.pull_requests() {
            if !pr.comments().is_empty() && !pr.tasks().is_empty() {
                seen_discussions.insert(pr.key());
            }
            if pr
                .ci_runs()
                .iter()
                .any(|run| run.id().as_str().starts_with("step/"))
            {
                seen_steps.insert(pr.key());
            }
        }
        previous = Some(result);
    }
    assert_eq!(seen_discussions.len(), 3);
    assert_eq!(seen_steps.len(), 3);
    Ok(())
}
