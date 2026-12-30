use std::{fs, path::Path, process::Command, time::Duration};

use agent_supervisor_collect::bitbucket::{
    BitbucketConfig, BitbucketEdition, BitbucketError, BktTransport,
};
use agent_supervisor_domain::{
    ActorId, AdapterId, CommitSha, Forge, PullRequest, PullRequestNumber, PullRequestState,
    RepositoryId, Timestamp,
};
use agent_supervisor_forge::cleanup::{
    CleanupAuthor, CleanupMergeCommit, CleanupPullRequest, CleanupPullRequestSummary,
};
use agent_supervisor_process::{git::SystemGitAdapter, herdr::AgentStatus};
use agent_supervisor_runtime::{
    cleanup::{CleanupInputs, CleanupPorts, run_with_ports},
    run::{AdapterSource, BitbucketAdapterSource},
};
use agent_supervisor_store::store::RunMode;
use serde_json::json;

use super::{
    fixture::Fixture,
    ports::{
        ACTOR, BRANCH, Linear, NOW, PrFixtureSpec, REPO, TestResult, adapter, make_pull_request,
    },
};

#[test]
fn bitbucket_squash_closes_only_when_the_local_changes_are_in_the_merge() -> TestResult {
    for (local_content, local_after_merge, merged_ref, reported_repo, outcome) in [
        ("published", false, true, REPO, "closed:pull_request_merged"),
        ("rewritten", false, true, REPO, "closed:pull_request_merged"),
        (
            "post-merge",
            true,
            true,
            REPO,
            "skipped:squash_local_changes_unpublished",
        ),
        (
            "published",
            false,
            false,
            REPO,
            "skipped:squash_not_on_destination",
        ),
        (
            "published",
            false,
            true,
            "fork/service",
            "skipped:squash_merge_unverified",
        ),
    ] {
        let mut fixture = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
        let (local, merge) =
            squash_checkout(&fixture, local_content, local_after_merge, merged_ref)?;
        run_squash_cleanup(
            &mut fixture,
            "done",
            vec![normalized_pr()?],
            &merge_response(reported_repo, &merge[..12]),
        )?;
        assert_eq!(fixture.outcomes()?, [outcome]);
        assert_eq!(
            fixture.herdr.closed.borrow().len(),
            usize::from(outcome.starts_with("closed:"))
        );
        assert_eq!(command(&fixture.git.tree, &["rev-parse", "HEAD"])?, local);
        assert_eq!(command(&fixture.git.root, &["rev-parse", BRANCH])?, local);
    }
    Ok(())
}

#[test]
fn bitbucket_squash_closes_open_ticket_and_rejects_ambiguous_or_post_merge_commits() -> TestResult {
    let mut open_rewritten = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
    let (_, merge) = squash_checkout(&open_rewritten, "amended-before-squash", false, true)?;
    run_squash_cleanup(
        &mut open_rewritten,
        "in_progress",
        vec![normalized_pr()?],
        &merge_response(REPO, &merge[..12]),
    )?;
    assert_eq!(open_rewritten.outcomes()?, ["closed:pull_request_merged"]);
    assert_eq!(open_rewritten.herdr.closed.borrow().len(), 1);

    let mut post_merge = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
    let (_, merge) = squash_checkout(&post_merge, "after-merge", true, true)?;
    run_squash_cleanup(
        &mut post_merge,
        "in_progress",
        vec![normalized_pr()?],
        &merge_response(REPO, &merge[..12]),
    )?;
    assert_eq!(
        post_merge.outcomes()?,
        ["skipped:squash_local_changes_unpublished"]
    );
    assert!(post_merge.herdr.closed.borrow().is_empty());

    let mut ambiguous = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
    let (_, merge) = squash_checkout(&ambiguous, "amended-before-squash", false, true)?;
    let second_pr = make_pull_request(PrFixtureSpec {
        forge: Forge::Bitbucket,
        number: 3,
        title: "Second merged PR",
        destination_branch: Some("develop"),
        state: PullRequestState::Merged,
        is_draft: false,
        head_sha: CommitSha::parse("b".repeat(40))?,
        author: "forge-bot",
        updated_at: Timestamp::parse(NOW)?,
        requested_reviewers: None,
        review_viewer: None,
    })?;
    run_squash_cleanup(
        &mut ambiguous,
        "in_progress",
        vec![normalized_pr()?, second_pr],
        &merge_response(REPO, &merge[..12]),
    )?;
    assert_eq!(ambiguous.outcomes()?, ["skipped:squash_merge_ambiguous"]);
    assert!(ambiguous.herdr.closed.borrow().is_empty());
    Ok(())
}

#[test]
fn github_squash_closes_rewritten_pre_merge_commits_and_rejects_post_merge_or_bad_guards()
-> TestResult {
    for (local_after_merge, merged_ref, author, expected) in [
        (false, true, ACTOR, "closed:pull_request_merged"),
        (
            true,
            true,
            ACTOR,
            "skipped:squash_local_changes_unpublished",
        ),
        (false, false, ACTOR, "skipped:squash_not_on_destination"),
        (
            false,
            true,
            "another-user",
            "skipped:pull_request_owned_by_someone_else",
        ),
    ] {
        let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "example/service#1")?;
        let (_, merge) = github_squash_checkout(
            &fixture,
            "amended-before-squash",
            local_after_merge,
            merged_ref,
        )?;
        fixture.github.prs = vec![CleanupPullRequestSummary {
            number: PullRequestNumber::new(1)?,
            pull_request: CleanupPullRequest {
                state: "MERGED".to_owned(),
                is_draft: false,
                author: CleanupAuthor {
                    login: ActorId::parse(author)?,
                },
                head_ref_name: BRANCH.to_owned(),
                head_ref_oid: CommitSha::parse("e".repeat(40))?,
                is_cross_repository: false,
                base_ref_name: Some("main".to_owned()),
                merge_commit: Some(CleanupMergeCommit {
                    oid: CommitSha::parse(&merge)?,
                }),
            },
        }];
        let git = SystemGitAdapter {
            timeout: Duration::from_secs(5),
        };
        let snapshot = Fixture::snapshot(AgentStatus::Done, false)?;
        let lock = fixture.lock()?;
        run_with_ports(
            &lock,
            &mut fixture.state,
            &CleanupInputs {
                policy: &fixture.policy,
                snapshot: &snapshot,
                adapters: &fixture.adapters,
                sources: &[],
            },
            &CleanupPorts {
                github: &fixture.github,
                git: &git,
                herdr: &fixture.herdr,
            },
        )?;
        lock.release()?;
        assert_eq!(fixture.outcomes()?, [expected]);
        assert_eq!(
            fixture.herdr.closed.borrow().len(),
            usize::from(expected.starts_with("closed:"))
        );
    }
    Ok(())
}

#[test]
fn malformed_or_mismatched_bitbucket_merge_evidence_is_rejected() -> TestResult {
    let pr = normalized_pr()?;
    let hash = "b".repeat(12);
    let valid = merge_response(REPO, &hash);
    assert_eq!(
        bitbucket_source(valid.to_string())?.cleanup_squash_commit(&pr),
        Some(hash.clone())
    );
    let mut full_source = valid.clone();
    *full_source
        .pointer_mut("/source/commit/hash")
        .ok_or("source hash")? = json!("a".repeat(40));
    assert_eq!(
        bitbucket_source(full_source.to_string())?.cleanup_squash_commit(&pr),
        Some(hash)
    );
    for (field, replacement) in [
        ("/id", json!(1)),
        ("/state", json!("OPEN")),
        ("/author/uuid", json!("another-actor")),
        ("/source/branch/name", json!("another-branch")),
        ("/source/commit/hash", json!(null)),
        ("/source/commit/hash", json!("HEAD")),
        ("/source/commit/hash", json!("c".repeat(12))),
        ("/source/commit/hash", json!("a".repeat(64))),
        ("/destination/branch/name", json!("another-destination")),
        ("/destination/repository/full_name", json!("another/repo")),
        ("/merge_commit/hash", json!(null)),
        ("/merge_commit/hash", json!("HEAD")),
    ] {
        let mut response = valid.clone();
        *response.pointer_mut(field).ok_or("merge response field")? = replacement;
        assert_eq!(
            bitbucket_source(response.to_string())?.cleanup_squash_commit(&pr),
            None,
            "{field}"
        );
    }
    assert_eq!(
        bitbucket_source("not JSON".to_owned())?.cleanup_squash_commit(&pr),
        None
    );
    Ok(())
}

#[test]
fn bitbucket_squash_closes_older_published_ancestor_after_later_branch_changes() -> TestResult {
    for merge_destination_twice in [false, true] {
        let mut fixture = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
        let checkout =
            older_published_ancestor_checkout(&fixture, merge_destination_twice, true, false)?;
        let pr = normalized_pr_with_head(CommitSha::parse(&checkout.source_head)?, "forge-bot")?;
        let response = merge_response_with_source(
            REPO,
            &checkout.source_head[..12],
            &checkout.merge[..12],
            "forge-bot",
        );
        run_squash_cleanup(&mut fixture, "done", vec![pr], &response)?;
        assert_eq!(fixture.outcomes()?, ["closed:pull_request_merged"]);
        assert_eq!(fixture.herdr.closed.borrow().len(), 1);
        assert!(fixture.git.tree.is_dir());
        assert_eq!(
            command(&fixture.git.tree, &["rev-parse", "HEAD"])?,
            checkout.local
        );
        assert_eq!(
            command(&fixture.git.root, &["rev-parse", BRANCH])?,
            checkout.local
        );
    }
    Ok(())
}

#[test]
fn bitbucket_squash_ancestor_keeps_workspace_open_when_guards_fail() -> TestResult {
    enum Case {
        DirtyWorktree,
        LocalOnlyCommit,
        MergeNotOnDestination,
        OtherAuthor,
        MismatchedLiveSourceHash,
        SourceHeadAbsentLocally,
    }

    for (case, expected) in [
        (Case::DirtyWorktree, "skipped:dirty_worktree"),
        (
            Case::LocalOnlyCommit,
            "skipped:squash_local_changes_unpublished",
        ),
        (
            Case::MergeNotOnDestination,
            "skipped:squash_not_on_destination",
        ),
        (
            Case::OtherAuthor,
            "skipped:pull_request_owned_by_someone_else",
        ),
        (
            Case::MismatchedLiveSourceHash,
            "skipped:squash_merge_unverified",
        ),
        (Case::SourceHeadAbsentLocally, "closed:pull_request_merged"),
    ] {
        let mut fixture = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
        let merged_ref = !matches!(case, Case::MergeNotOnDestination);
        let local_only = matches!(case, Case::LocalOnlyCommit);
        let checkout = older_published_ancestor_checkout(&fixture, false, merged_ref, local_only)?;
        if matches!(case, Case::DirtyWorktree) {
            fs::write(fixture.git.tree.join("changed"), "uncommitted\n")?;
        }
        let author = if matches!(case, Case::OtherAuthor) {
            "other-bot"
        } else {
            "forge-bot"
        };
        let pr_head = if matches!(case, Case::SourceHeadAbsentLocally) {
            "e".repeat(40)
        } else {
            checkout.source_head.clone()
        };
        let live_source_hash = if matches!(case, Case::MismatchedLiveSourceHash) {
            "c".repeat(12)
        } else {
            pr_head[..12].to_owned()
        };
        let pr = normalized_pr_with_head(CommitSha::parse(&pr_head)?, author)?;
        let response =
            merge_response_with_source(REPO, &live_source_hash, &checkout.merge[..12], author);
        run_squash_cleanup(&mut fixture, "done", vec![pr], &response)?;
        assert_eq!(fixture.outcomes()?, [expected]);
        assert_eq!(
            fixture.herdr.closed.borrow().len(),
            usize::from(expected.starts_with("closed:"))
        );
        assert!(fixture.git.tree.is_dir());
        assert_eq!(
            command(&fixture.git.tree, &["rev-parse", "HEAD"])?,
            checkout.local
        );
        assert_eq!(
            command(&fixture.git.root, &["rev-parse", BRANCH])?,
            checkout.local
        );
    }
    Ok(())
}

fn run_squash_cleanup(
    fixture: &mut Fixture,
    ticket_state: &str,
    prs: Vec<PullRequest>,
    response: &serde_json::Value,
) -> TestResult {
    let git = SystemGitAdapter {
        timeout: Duration::from_secs(5),
    };
    let time = Timestamp::parse(NOW)?;
    fixture.adapters = vec![
        adapter(AdapterId::Bitbucket, time.clone(), prs, vec![])?,
        adapter(
            AdapterId::Linear,
            time,
            vec![],
            vec![fixture.linear_ticket(ticket_state)?],
        )?,
    ];
    let forge = bitbucket_source(response.to_string())?;
    let linear = Linear(fixture.linear_ticket(ticket_state)?);
    let snapshot = Fixture::snapshot(AgentStatus::Done, false)?;
    let lock = fixture.lock()?;
    run_with_ports(
        &lock,
        &mut fixture.state,
        &CleanupInputs {
            policy: &fixture.policy,
            snapshot: &snapshot,
            adapters: &fixture.adapters,
            sources: &[&linear, &forge],
        },
        &CleanupPorts {
            github: &fixture.github,
            git: &git,
            herdr: &fixture.herdr,
        },
    )?;
    lock.release()?;
    Ok(())
}

fn normalized_pr() -> TestResult<PullRequest> {
    normalized_pr_with_head(CommitSha::parse("a".repeat(40))?, "forge-bot")
}

fn normalized_pr_with_head(head_sha: CommitSha, author: &str) -> TestResult<PullRequest> {
    make_pull_request(PrFixtureSpec {
        forge: Forge::Bitbucket,
        number: 2,
        title: "Squashed change",
        destination_branch: Some("develop"),
        state: PullRequestState::Merged,
        is_draft: false,
        head_sha,
        author,
        updated_at: Timestamp::parse(NOW)?,
        requested_reviewers: None,
        review_viewer: None,
    })
}

fn bitbucket_source(response: String) -> TestResult<BitbucketAdapterSource<MergeResponse>> {
    Ok(BitbucketAdapterSource::new(
        BitbucketConfig::new(vec![RepositoryId::parse(REPO)?], BitbucketEdition::Cloud)?,
        MergeResponse(response),
    ))
}

fn merge_response(source_repo: &str, hash: &str) -> serde_json::Value {
    merge_response_with_source(source_repo, &"a".repeat(12), hash, "forge-bot")
}

fn merge_response_with_source(
    source_repo: &str,
    source_hash: &str,
    merge_hash: &str,
    author: &str,
) -> serde_json::Value {
    json!({
        "id": 2, "state": "MERGED", "author": { "uuid": author },
        "source": {
            "branch": { "name": BRANCH },
            "commit": { "hash": source_hash },
            "repository": { "full_name": source_repo }
        },
        "destination": { "branch": { "name": "develop" }, "repository": { "full_name": REPO } },
        "merge_commit": { "hash": merge_hash }
    })
}

struct AncestorCheckout {
    local: String,
    source_head: String,
    merge: String,
}

fn older_published_ancestor_checkout(
    fixture: &Fixture,
    merge_destination_twice: bool,
    merged_ref: bool,
    add_local_only_commit: bool,
) -> TestResult<AncestorCheckout> {
    let root = &fixture.git.root;
    let checkout = &fixture.git.tree;
    init_bitbucket_repo(root)?;
    fs::write(root.join("changed"), "line0\n")?;
    let base = commit_at(root, "base", 1_767_322_800)?;
    command(
        root,
        &[
            "worktree",
            "add",
            "-b",
            BRANCH,
            checkout.to_str().ok_or("checkout path")?,
        ],
    )?;
    fs::write(checkout.join("changed"), "line0\nagent\n")?;
    let published = commit_at(checkout, "published agent commit", 1_767_322_860)?;

    command(root, &["checkout", "-b", "remote-pr", &published])?;
    let (source_head, final_changed) = if merge_destination_twice {
        command(root, &["checkout", "develop"])?;
        fs::write(root.join("dest1"), "d1\n")?;
        let d1 = commit_at(root, "destination 1", 1_767_322_900)?;
        command(root, &["checkout", "remote-pr"])?;
        command(root, &["merge", "--no-ff", "-m", "merge develop 1", &d1])?;
        fs::write(root.join("changed"), "line0\nagent\nd1\n")?;
        commit_at(root, "update after merge 1", 1_767_322_920)?;

        command(root, &["checkout", "develop"])?;
        fs::write(root.join("dest2"), "d2\n")?;
        let d2 = commit_at(root, "destination 2", 1_767_322_940)?;
        command(root, &["checkout", "remote-pr"])?;
        command(root, &["merge", "--no-ff", "-m", "merge develop 2", &d2])?;
        (command(root, &["rev-parse", "HEAD"])?, "line0\nagent\nd1\n")
    } else {
        fs::write(root.join("changed"), "line0\nagent\nreview fix\n")?;
        (
            commit_at(root, "later remote PR commit", 1_767_322_900)?,
            "line0\nagent\nreview fix\n",
        )
    };

    let local = if add_local_only_commit {
        fs::write(checkout.join("local-only"), "unpublished\n")?;
        commit_at(checkout, "genuinely local-only commit", 1_767_323_100)?
    } else {
        published
    };

    command(root, &["checkout", "develop"])?;
    fs::write(root.join("unrelated"), "other work\n")?;
    commit_at(root, "integrated independent work", 1_767_322_960)?;
    fs::write(root.join("changed"), final_changed)?;
    let merge = commit_at(root, "squash from forge", 1_767_323_000)?;
    fs::write(root.join("after"), "later integration\n")?;
    let current = commit_at(root, "advance integration", 1_767_323_060)?;
    command(root, &["branch", "-D", "remote-pr"])?;
    command(
        root,
        &[
            "update-ref",
            "refs/remotes/origin/develop",
            if merged_ref { &current } else { &base },
        ],
    )?;
    Ok(AncestorCheckout {
        local,
        source_head,
        merge,
    })
}

fn init_bitbucket_repo(root: &Path) -> TestResult {
    init_repo(root, "develop", "https://bitbucket.org/example/service.git")
}

fn init_repo(root: &Path, default_branch: &str, origin: &str) -> TestResult {
    command(root, &["init", "-b", default_branch])?;
    command(root, &["config", "user.name", "Cleanup Test"])?;
    command(root, &["config", "user.email", "cleanup@example.invalid"])?;
    command(root, &["remote", "add", "origin", origin])?;
    Ok(())
}

fn github_squash_checkout(
    fixture: &Fixture,
    local_content: &str,
    local_after_merge: bool,
    merged_ref: bool,
) -> TestResult<(String, String)> {
    let root = &fixture.git.root;
    let checkout = &fixture.git.tree;
    init_repo(root, "main", "https://github.com/example/service.git")?;
    fs::write(root.join("changed"), "before")?;
    let base = commit_at(root, "base", 1_767_322_800)?;
    command(
        root,
        &[
            "worktree",
            "add",
            "-b",
            BRANCH,
            checkout.to_str().ok_or("checkout path")?,
        ],
    )?;
    fs::write(checkout.join("changed"), local_content)?;
    let local_time = if local_after_merge {
        1_767_323_100
    } else {
        1_767_322_900
    };
    let local = commit_at(checkout, "local rewritten commit", local_time)?;
    fs::write(root.join("changed"), "published")?;
    let merge = commit_at(root, "github squash merge", 1_767_323_000)?;
    command(
        root,
        &[
            "update-ref",
            "refs/remotes/origin/main",
            if merged_ref { &merge } else { &base },
        ],
    )?;
    Ok((local, merge))
}

fn squash_checkout(
    fixture: &Fixture,
    local_content: &str,
    local_after_merge: bool,
    merged_ref: bool,
) -> TestResult<(String, String)> {
    let root = &fixture.git.root;
    let checkout = &fixture.git.tree;
    init_bitbucket_repo(root)?;
    fs::write(root.join("changed"), "before")?;
    let base = commit_at(root, "base", 1_767_322_800)?;
    command(
        root,
        &[
            "worktree",
            "add",
            "-b",
            BRANCH,
            checkout.to_str().ok_or("checkout path")?,
        ],
    )?;
    fs::write(checkout.join("changed"), local_content)?;
    let local_time = if local_after_merge {
        1_767_323_100
    } else {
        1_767_322_900
    };
    let local = commit_at(checkout, "local original commit", local_time)?;
    fs::write(root.join("unrelated"), "other work")?;
    commit_at(root, "integrated independent work", 1_767_322_950)?;
    fs::write(root.join("changed"), "published")?;
    let merge = commit_at(root, "squash from forge", 1_767_323_000)?;
    fs::write(root.join("after"), "later integration")?;
    let current = commit_at(root, "advance integration", 1_767_323_060)?;
    command(
        root,
        &[
            "update-ref",
            "refs/remotes/origin/develop",
            if merged_ref { &current } else { &base },
        ],
    )?;
    Ok((local, merge))
}

fn commit_at(path: &Path, message: &str, unix_secs: i64) -> TestResult<String> {
    command(path, &["add", "--all"])?;
    let stamp = format!("{unix_secs} +0000");
    let output = Command::new("git")
        .current_dir(path)
        .env("GIT_AUTHOR_DATE", &stamp)
        .env("GIT_COMMITTER_DATE", &stamp)
        .args(["commit", "-m", message])
        .output()?;
    if !output.status.success() {
        return Err(format!("git commit: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    command(path, &["rev-parse", "HEAD"])
}

fn command(path: &Path, args: &[&str]) -> TestResult<String> {
    let output = Command::new("git").current_dir(path).args(args).output()?;
    if !output.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

struct MergeResponse(String);

impl BktTransport for MergeResponse {
    fn get(&self, path: &str) -> Result<String, BitbucketError> {
        match path {
            "/user" => Ok(r#"{"uuid":"forge-bot"}"#.to_owned()),
            "/repositories/example/service/pullrequests/2" => Ok(self.0.clone()),
            _ => Err(BitbucketError::InvalidResponse(format!(
                "unexpected {path}"
            ))),
        }
    }
}
