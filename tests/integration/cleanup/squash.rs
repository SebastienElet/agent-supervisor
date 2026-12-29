use std::{fs, path::Path, process::Command, time::Duration};

use agent_supervisor_collect::bitbucket::{
    BitbucketConfig, BitbucketEdition, BitbucketError, BktTransport,
};
use agent_supervisor_domain::{
    AdapterId, CommitSha, Forge, PullRequest, PullRequestState, RepositoryId, Timestamp,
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
    ports::{BRANCH, Linear, NOW, PrFixtureSpec, REPO, TestResult, adapter, make_pull_request},
};

#[test]
fn bitbucket_squash_closes_only_when_the_local_changes_are_in_the_merge() -> TestResult {
    for (local_content, merged_ref, reported_repo, outcome) in [
        ("published", true, REPO, "closed:pull_request_merged"),
        (
            "private",
            true,
            REPO,
            "skipped:squash_local_changes_unpublished",
        ),
        (
            "published",
            false,
            REPO,
            "skipped:squash_not_on_destination",
        ),
        (
            "published",
            true,
            "fork/service",
            "skipped:squash_merge_unverified",
        ),
    ] {
        let mut fixture = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
        let (local, merge) = squash_checkout(&fixture, local_content, merged_ref)?;
        run_squash_cleanup(
            &mut fixture,
            normalized_pr()?,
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
        run_squash_cleanup(&mut fixture, pr, &response)?;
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
        (
            Case::SourceHeadAbsentLocally,
            "skipped:squash_local_changes_unpublished",
        ),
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
        run_squash_cleanup(&mut fixture, pr, &response)?;
        assert_eq!(fixture.outcomes()?, [expected]);
        assert!(fixture.herdr.closed.borrow().is_empty());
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
    pr: PullRequest,
    response: &serde_json::Value,
) -> TestResult {
    let git = SystemGitAdapter {
        timeout: Duration::from_secs(5),
    };
    let time = Timestamp::parse(NOW)?;
    fixture.adapters = vec![
        adapter(AdapterId::Bitbucket, time.clone(), vec![pr], vec![])?,
        adapter(
            AdapterId::Linear,
            time,
            vec![],
            vec![fixture.linear_ticket("done")?],
        )?,
    ];
    let forge = bitbucket_source(response.to_string())?;
    let linear = Linear(fixture.linear_ticket("done")?);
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
    let base = commit(root, "base")?;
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
    let published = commit(checkout, "published agent commit")?;

    command(root, &["checkout", "-b", "remote-pr", &published])?;
    let (source_head, final_changed) = if merge_destination_twice {
        command(root, &["checkout", "develop"])?;
        fs::write(root.join("dest1"), "d1\n")?;
        let d1 = commit(root, "destination 1")?;
        command(root, &["checkout", "remote-pr"])?;
        command(root, &["merge", "--no-ff", "-m", "merge develop 1", &d1])?;
        fs::write(root.join("changed"), "line0\nagent\nd1\n")?;
        commit(root, "update after merge 1")?;

        command(root, &["checkout", "develop"])?;
        fs::write(root.join("dest2"), "d2\n")?;
        let d2 = commit(root, "destination 2")?;
        command(root, &["checkout", "remote-pr"])?;
        command(root, &["merge", "--no-ff", "-m", "merge develop 2", &d2])?;
        (command(root, &["rev-parse", "HEAD"])?, "line0\nagent\nd1\n")
    } else {
        fs::write(root.join("changed"), "line0\nagent\nreview fix\n")?;
        (
            commit(root, "later remote PR commit")?,
            "line0\nagent\nreview fix\n",
        )
    };

    let local = if add_local_only_commit {
        fs::write(checkout.join("local-only"), "unpublished\n")?;
        commit(checkout, "genuinely local-only commit")?
    } else {
        published
    };

    command(root, &["checkout", "develop"])?;
    fs::write(root.join("unrelated"), "other work\n")?;
    commit(root, "integrated independent work")?;
    fs::write(root.join("changed"), final_changed)?;
    let merge = commit(root, "squash from forge")?;
    fs::write(root.join("after"), "later integration\n")?;
    let current = commit(root, "advance integration")?;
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
    command(root, &["init", "-b", "develop"])?;
    command(root, &["config", "user.name", "Cleanup Test"])?;
    command(root, &["config", "user.email", "cleanup@example.invalid"])?;
    command(
        root,
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/example/service.git",
        ],
    )?;
    Ok(())
}

fn squash_checkout(
    fixture: &Fixture,
    local_content: &str,
    merged_ref: bool,
) -> TestResult<(String, String)> {
    let root = &fixture.git.root;
    let checkout = &fixture.git.tree;
    init_bitbucket_repo(root)?;
    fs::write(root.join("changed"), "before")?;
    let base = commit(root, "base")?;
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
    let local = commit(checkout, "local original commit")?;
    fs::write(root.join("unrelated"), "other work")?;
    commit(root, "integrated independent work")?;
    fs::write(root.join("changed"), "published")?;
    let merge = commit(root, "squash from forge")?;
    fs::write(root.join("after"), "later integration")?;
    let current = commit(root, "advance integration")?;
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

fn commit(path: &Path, message: &str) -> TestResult<String> {
    command(path, &["add", "--all"])?;
    command(path, &["commit", "-m", message])?;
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
