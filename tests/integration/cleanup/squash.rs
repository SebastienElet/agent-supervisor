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
        let git = SystemGitAdapter {
            timeout: Duration::from_secs(5),
        };
        let time = Timestamp::parse(NOW)?;
        fixture.adapters = vec![
            adapter(
                AdapterId::Bitbucket,
                time.clone(),
                vec![normalized_pr()?],
                vec![],
            )?,
            adapter(
                AdapterId::Linear,
                time,
                vec![],
                vec![fixture.linear_ticket("done")?],
            )?,
        ];
        let forge = bitbucket_source(merge_response(reported_repo, &merge[..12]).to_string())?;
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
        Some(hash)
    );
    for (field, replacement) in [
        ("/id", json!(1)),
        ("/state", json!("OPEN")),
        ("/author/uuid", json!("another-actor")),
        ("/source/branch/name", json!("another-branch")),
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

fn normalized_pr() -> TestResult<PullRequest> {
    make_pull_request(PrFixtureSpec {
        forge: Forge::Bitbucket,
        number: 2,
        title: "Squashed change",
        destination_branch: Some("develop"),
        state: PullRequestState::Merged,
        is_draft: false,
        head_sha: CommitSha::parse("a".repeat(40))?,
        author: "forge-bot",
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
    json!({
        "id": 2, "state": "MERGED", "author": { "uuid": "forge-bot" },
        "source": { "branch": { "name": BRANCH }, "repository": { "full_name": source_repo } },
        "destination": { "branch": { "name": "develop" }, "repository": { "full_name": REPO } },
        "merge_commit": { "hash": hash }
    })
}

fn squash_checkout(
    fixture: &Fixture,
    local_content: &str,
    merged_ref: bool,
) -> TestResult<(String, String)> {
    let root = &fixture.git.root;
    let checkout = &fixture.git.tree;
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
