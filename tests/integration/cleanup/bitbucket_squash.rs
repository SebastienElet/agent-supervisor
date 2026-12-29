use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use agent_supervisor_collect::bitbucket::{
    BitbucketConfig, BitbucketError, BitbucketPassHints, BktTransport, digest_bitbucket_with_hints,
};
use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CommitSha,
    ConsumptionUnit, ErrorCode, ExternalId, Forge, HerdrId, NonEmptyText, PartialError,
    PartialErrorScope, RepositoryId, SCHEMA_VERSION, SchedulingMetadata, Ticket, TicketInput,
    TicketKey, TicketState, Timestamp, Tracker,
};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_process::{
    git::{GitRepositoryPort, SystemGitAdapter},
    herdr::AgentStatus,
};
use agent_supervisor_runtime::{
    cleanup::{CleanupInputs, CleanupPorts, run_with_ports},
    inspection::read_snapshot_at,
    plan::PlanPolicy,
    run::{AdapterSource, RunError},
};
use agent_supervisor_store::{
    cleanup::{SessionCleanup, WorkspaceLaunch},
    planning::{CompletionConfirmation, Execution},
    store::{MachineState, RunLockAcquisition, RunMode, StateStore},
};
use serde_json::{Value, json};

use crate::temp::TempDir;

use super::{
    ports::{ACTOR, Github, Herdr, Linear, NOW, REPO, TestResult, adapter},
    snapshot_with_seq,
};

const WORK: &str = "DEMO-1";
const SQUASH_BRANCH: &str = "DEMO-1-feature";
const BITBUCKET_ACTOR: &str = "{forge-bot}";

struct MapBktTransport(BTreeMap<String, Value>);

impl BktTransport for MapBktTransport {
    fn get(&self, path: &str) -> Result<String, BitbucketError> {
        self.0
            .get(path)
            .map(ToString::to_string)
            .ok_or_else(|| BitbucketError::Transport(format!("unexpected bkt path {path}")))
    }
}

struct BitbucketUuidSource;

impl AdapterSource for BitbucketUuidSource {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Bitbucket
    }

    fn cleanup_actor(&self) -> Result<Option<ActorId>, RunError> {
        ActorId::parse(BITBUCKET_ACTOR)
            .map(Some)
            .map_err(RunError::Validation)
    }

    fn collect(
        &self,
        _: Option<&ApiConsumption>,
        at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        adapter(AdapterId::Bitbucket, at, Vec::new(), Vec::new()).map_err(RunError::Validation)
    }
}

fn git(cwd: &Path, args: &[&str]) -> TestResult<String> {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    let output = cmd
        .arg("-C")
        .arg(cwd)
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn rev_parse(cwd: &Path, rev: &str) -> TestResult<CommitSha> {
    Ok(CommitSha::parse(git(cwd, &["rev-parse", rev])?.trim())?)
}

struct RealGitSquashFixture {
    dir: TempDir,
    primary: PathBuf,
    checkout: PathBuf,
    store: StateStore,
    state: MachineState,
    policy: PlanPolicy,
    herdr: Herdr,
    git: SystemGitAdapter,
    pr_head_sha: CommitSha,
    merge_sha: CommitSha,
}

fn setup_squashed_repo(
    dir: &TempDir,
    fetch_destination_after_squash: bool,
) -> TestResult<(PathBuf, PathBuf, CommitSha, CommitSha)> {
    let remote = dir.join("remote.git");
    let primary = dir.join("primary");
    let checkout = dir.join("checkout");
    let integrator = dir.join("integrator");
    fs::create_dir_all(&remote)?;
    git(&remote, &["init", "--bare", "--initial-branch=develop"])?;
    git(
        dir.path(),
        &[
            "clone",
            remote.to_str().ok_or("remote")?,
            primary.to_str().ok_or("primary")?,
        ],
    )?;
    git(&primary, &["checkout", "-B", "develop"])?;
    fs::write(primary.join("app.txt"), "base\n")?;
    fs::write(primary.join("remove.txt"), "old\n")?;
    git(&primary, &["add", "-A"])?;
    git(&primary, &["commit", "-m", "chore: initial base"])?;
    git(&primary, &["push", "-u", "origin", "develop"])?;
    git(
        &primary,
        &[
            "worktree",
            "add",
            "-b",
            SQUASH_BRANCH,
            checkout.to_str().ok_or("checkout")?,
            "origin/develop",
        ],
    )?;

    fs::write(checkout.join("app.txt"), "feature change\n")?;
    fs::write(checkout.join("added.txt"), "new feature file\n")?;
    fs::remove_file(checkout.join("remove.txt"))?;
    git(&checkout, &["add", "-A"])?;
    git(&checkout, &["commit", "-m", "feat: implement DEMO-1"])?;
    let pr_head_sha = rev_parse(&checkout, "HEAD")?;
    git(&checkout, &["push", "-u", "origin", SQUASH_BRANCH])?;

    git(
        dir.path(),
        &[
            "clone",
            remote.to_str().ok_or("remote")?,
            integrator.to_str().ok_or("integrator")?,
        ],
    )?;
    git(
        &integrator,
        &["checkout", "-B", "develop", "origin/develop"],
    )?;
    fs::write(integrator.join("other-before.txt"), "other PR before\n")?;
    git(&integrator, &["add", "other-before.txt"])?;
    git(&integrator, &["commit", "-m", "feat: other PR before"])?;
    git(
        &integrator,
        &["merge", "--squash", &format!("origin/{SQUASH_BRANCH}")],
    )?;
    git(&integrator, &["commit", "-m", "feat: squash DEMO-1 (#42)"])?;
    let merge_sha = rev_parse(&integrator, "HEAD")?;
    fs::write(integrator.join("other-after.txt"), "other PR after\n")?;
    git(&integrator, &["add", "other-after.txt"])?;
    git(&integrator, &["commit", "-m", "feat: other PR after"])?;
    git(&integrator, &["push", "origin", "develop"])?;
    git(&integrator, &["push", "origin", "--delete", SQUASH_BRANCH])?;

    if fetch_destination_after_squash {
        git(&primary, &["fetch", "origin", "--prune"])?;
    } else {
        git(
            &primary,
            &[
                "update-ref",
                "-d",
                &format!("refs/remotes/origin/{SQUASH_BRANCH}"),
            ],
        )?;
    }
    git(
        &checkout,
        &["commit", "--amend", "-m", "feat: local amended DEMO-1"],
    )?;
    git(
        &primary,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("https://bitbucket.org/{REPO}.git"),
        ],
    )?;
    Ok((primary, checkout, pr_head_sha, merge_sha))
}

fn setup_supervisor_state(checkout: &Path) -> TestResult<(MachineState, PlanPolicy, Herdr)> {
    let workspace = HerdrId::parse("w1")?;
    let terminal = HerdrId::parse("terminal-1")?;
    let repo = RepositoryId::parse(REPO)?;
    let time = Timestamp::parse(NOW)?;
    let mut state = MachineState::empty(RunMode::Live, time.clone());
    state.planning_mut().executions.insert(
        WORK.to_owned(),
        Execution {
            profile: None,
            decision_id: "agent-launch".to_owned(),
            workflow: "default".to_owned(),
            step: "implement".to_owned(),
            terminal_id: terminal.to_string(),
            before_seq: 0,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: true,
            completion: Some(CompletionConfirmation {
                observed_at: time,
                completion_seq: 1,
                confirmed: true,
            }),
        },
    );
    state.planning_mut().session_cleanups.insert(
        terminal.to_string(),
        SessionCleanup::new(
            WORK.to_owned(),
            Some(WorkspaceLaunch {
                workspace: workspace.clone(),
                root_pane: HerdrId::parse("w1:p1")?,
                checkout: checkout.to_path_buf(),
                legacy_agent_name: None,
                repository: repo.clone(),
                forge: Forge::Bitbucket,
                branch: SQUASH_BRANCH.to_owned(),
            }),
        ),
    );
    let policy = PlanPolicy {
        repositories: BTreeMap::from([(
            repo.clone(),
            RepositoryRule {
                policy: RepositoryPolicy::Assigned,
                user: Some(ACTOR.to_owned()),
                active_cap: None,
            },
        )]),
        repository_forges: BTreeMap::from([(repo.clone(), Forge::Bitbucket)]),
        linear_targets: BTreeMap::from([(WORK.to_owned(), vec![repo])]),
        ..PlanPolicy::default()
    };
    let herdr = Herdr::new(workspace, terminal, checkout.to_path_buf())?;
    Ok((state, policy, herdr))
}

impl RealGitSquashFixture {
    fn new(label: &str, fetch_destination_after_squash: bool) -> TestResult<Self> {
        let dir = TempDir::new(label)?;
        let (primary, checkout, pr_head_sha, merge_sha) =
            setup_squashed_repo(&dir, fetch_destination_after_squash)?;
        let git_adapter = SystemGitAdapter {
            timeout: Duration::from_secs(5),
        };
        let local_head = git_adapter.head(&checkout)?;
        assert_ne!(local_head, pr_head_sha);
        assert!(!git_adapter.remote_contains(&checkout, &local_head)?);

        let (state, policy, herdr) = setup_supervisor_state(&checkout)?;
        let store = StateStore::new(dir.join("state"), RunMode::Live);
        Ok(Self {
            dir,
            primary,
            checkout,
            store,
            state,
            policy,
            herdr,
            git: git_adapter,
            pr_head_sha,
            merge_sha,
        })
    }

    fn linear_done_ticket() -> TestResult<Ticket> {
        Ok(Ticket::new(TicketInput {
            scheduling: SchedulingMetadata {
                assignees: vec![ACTOR.to_owned()],
                complete: true,
                ..SchedulingMetadata::default()
            },
            tracker: Tracker::Linear,
            id: ExternalId::parse("issue-node")?,
            key: TicketKey::parse(WORK)?,
            title: NonEmptyText::parse("Deliver DEMO-1")?,
            state: TicketState::parse("done")?,
            updated_at: Timestamp::parse(NOW)?,
            coordinator: None,
            has_open_pull_request: false,
            comments: Vec::new(),
        })?)
    }

    fn collect_bitbucket_merges(&self, merged_rows: &[Value]) -> TestResult<AdapterResult> {
        let repo = RepositoryId::parse(REPO)?;
        let short_merge = &self.merge_sha.as_str()[..12];
        let short_head = &self.pr_head_sha.as_str()[..12];
        let merged_endpoint = format!(
            "/repositories/{REPO}/pullrequests?state=MERGED&pagelen=25&q=source.branch.name%20%3D%20%22{SQUASH_BRANCH}%22"
        );
        let transport = MapBktTransport(BTreeMap::from([
            (
                format!("/repositories/{REPO}/pullrequests?state=OPEN&pagelen=50"),
                json!({"values": []}),
            ),
            (merged_endpoint, json!({"values": merged_rows})),
            (
                format!("/repositories/{REPO}/commit/{short_merge}"),
                json!({"hash": self.merge_sha.as_str()}),
            ),
            (
                format!("/repositories/{REPO}/commit/{short_head}"),
                json!({"hash": self.pr_head_sha.as_str()}),
            ),
        ]));
        let hints = BitbucketPassHints {
            merge_targets: BTreeMap::from([(
                repo.clone(),
                BTreeSet::from([format!("branch:{SQUASH_BRANCH}")]),
            )]),
            ..BitbucketPassHints::default()
        };
        let config = BitbucketConfig::cloud_sources(vec![repo], false)?;
        Ok(digest_bitbucket_with_hints(
            &config,
            None,
            &hints,
            Timestamp::parse(NOW)?,
            &transport,
        )?)
    }

    fn merged_pr_json(
        &self,
        id: u64,
        author_uuid: &str,
        destination_branch: Option<&str>,
        merge_hash: Option<&str>,
    ) -> Value {
        let mut pr = json!({
            "id": id,
            "title": "DEMO-1 squash merge",
            "state": "MERGED",
            "draft": false,
            "source": {
                "branch": {"name": SQUASH_BRANCH},
                "commit": {"hash": &self.pr_head_sha.as_str()[..12]}
            },
            "author": {"uuid": author_uuid},
            "updated_on": NOW
        });
        if let Some(dest) = destination_branch
            && let Some(obj) = pr.as_object_mut()
        {
            obj.insert("destination".to_owned(), json!({"branch": {"name": dest}}));
        }
        if let Some(hash) = merge_hash
            && let Some(obj) = pr.as_object_mut()
        {
            obj.insert("merge_commit".to_owned(), json!({"hash": hash}));
        }
        pr
    }

    fn run_cleanup(
        &mut self,
        bitbucket_result: AdapterResult,
        status: AgentStatus,
        completion_seq: Option<u64>,
    ) -> TestResult<Vec<String>> {
        let linear_ticket = Self::linear_done_ticket()?;
        let linear_adapter = adapter(
            AdapterId::Linear,
            Timestamp::parse(NOW)?,
            Vec::new(),
            vec![linear_ticket.clone()],
        )?;
        let linear_source = Linear(linear_ticket);
        let adapters = vec![bitbucket_result, linear_adapter];
        let sources: [&dyn AdapterSource; 2] = [&BitbucketUuidSource, &linear_source];
        let RunLockAcquisition::Acquired(lock) = self.store.try_acquire_run_lock()? else {
            return Err("unexpected busy run lock".into());
        };
        let snapshot = snapshot_with_seq(status, false, completion_seq)?;
        let github = Github(Vec::new());
        run_with_ports(
            &lock,
            &mut self.state,
            &CleanupInputs {
                policy: &self.policy,
                snapshot: &snapshot,
                adapters: &adapters,
                sources: &sources,
            },
            &CleanupPorts {
                github: &github,
                git: &self.git,
                herdr: &self.herdr,
            },
        )?;
        lock.release()?;
        let status = read_snapshot_at(&self.store, Some(NOW))?.status;
        status
            .get("cleanup_events")
            .and_then(Value::as_array)
            .ok_or("cleanup_events")?
            .iter()
            .map(|event| {
                event
                    .get("outcome")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| "missing outcome".into())
            })
            .collect()
    }
}

#[test]
fn verified_bitbucket_squash_closes_workspace_and_retains_worktree_and_branches() -> TestResult {
    let mut fixture = RealGitSquashFixture::new("bb-squash-verified", true)?;
    let pr = fixture.merged_pr_json(
        42,
        BITBUCKET_ACTOR,
        Some("develop"),
        Some(&fixture.merge_sha.as_str()[..12]),
    );
    let bitbucket = fixture.collect_bitbucket_merges(&[pr])?;
    let outcomes = fixture.run_cleanup(bitbucket.clone(), AgentStatus::Done, Some(1))?;
    assert_eq!(outcomes, ["closed:pull_request_merged"]);
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );

    assert!(fixture.checkout.is_dir());
    assert!(
        git(
            &fixture.primary,
            &[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{SQUASH_BRANCH}")
            ]
        )
        .is_ok()
    );
    assert!(
        git(
            &fixture.primary,
            &["rev-parse", "--verify", "refs/heads/develop"]
        )
        .is_ok()
    );

    fixture.state = fixture.store.load_state()?.ok_or("state")?;
    let second = fixture.run_cleanup(bitbucket, AgentStatus::Done, Some(1))?;
    assert_eq!(second, ["closed:pull_request_merged"]);
    assert_eq!(fixture.herdr.closed.borrow().len(), 1);
    Ok(())
}

#[test]
fn differing_local_path_dirty_checkout_and_unconfirmed_session_keep_workspace_open() -> TestResult {
    let mut fixture = RealGitSquashFixture::new("bb-squash-guards", true)?;
    let pr = fixture.merged_pr_json(
        42,
        BITBUCKET_ACTOR,
        Some("develop"),
        Some(&fixture.merge_sha.as_str()[..12]),
    );
    let bitbucket = fixture.collect_bitbucket_merges(&[pr])?;

    let unconfirmed = fixture.run_cleanup(bitbucket.clone(), AgentStatus::Done, Some(2))?;
    assert_eq!(unconfirmed, ["skipped:completion_unconfirmed"]);
    assert!(fixture.herdr.closed.borrow().is_empty());

    fs::write(fixture.checkout.join("untracked.tmp"), "dirty\n")?;
    let dirty = fixture.run_cleanup(bitbucket.clone(), AgentStatus::Done, Some(1))?;
    assert_eq!(
        dirty.last().map(String::as_str),
        Some("skipped:dirty_worktree")
    );
    assert!(fixture.herdr.closed.borrow().is_empty());
    fs::remove_file(fixture.checkout.join("untracked.tmp"))?;

    fs::write(fixture.checkout.join("app.txt"), "unpublished local edit\n")?;
    git(&fixture.checkout, &["add", "app.txt"])?;
    git(&fixture.checkout, &["commit", "-m", "wip: local edit"])?;
    let differing = fixture.run_cleanup(bitbucket, AgentStatus::Done, Some(1))?;
    assert_eq!(
        differing.last().map(String::as_str),
        Some("skipped:local_changes_differ_from_merge")
    );
    assert!(fixture.herdr.closed.borrow().is_empty());
    Ok(())
}

#[test]
fn ambiguous_unavailable_and_uncontained_merges_expose_missing_evidence() -> TestResult {
    let mut fixture = RealGitSquashFixture::new("bb-squash-missing-evidence", true)?;
    let short_merge = fixture.merge_sha.as_str()[..12].to_owned();

    let pr1 = fixture.merged_pr_json(42, BITBUCKET_ACTOR, Some("develop"), Some(&short_merge));
    let pr2 = fixture.merged_pr_json(43, BITBUCKET_ACTOR, Some("develop"), Some(&short_merge));
    let ambiguous = fixture.collect_bitbucket_merges(&[pr1, pr2])?;
    let outcomes = fixture.run_cleanup(ambiguous, AgentStatus::Done, Some(1))?;
    assert_eq!(outcomes, ["skipped:ambiguous_merged_pull_request"]);

    let missing_commit = fixture.collect_bitbucket_merges(&[fixture.merged_pr_json(
        42,
        BITBUCKET_ACTOR,
        Some("develop"),
        None,
    )])?;
    let outcomes = fixture.run_cleanup(missing_commit, AgentStatus::Done, Some(1))?;
    assert_eq!(
        outcomes.last().map(String::as_str),
        Some("skipped:merge_commit_unavailable")
    );

    let missing_destination = fixture.collect_bitbucket_merges(&[fixture.merged_pr_json(
        42,
        BITBUCKET_ACTOR,
        None,
        Some(&short_merge),
    )])?;
    let outcomes = fixture.run_cleanup(missing_destination, AgentStatus::Done, Some(1))?;
    assert_eq!(
        outcomes.last().map(String::as_str),
        Some("skipped:merge_destination_unavailable")
    );

    let wrong_destination = fixture.collect_bitbucket_merges(&[fixture.merged_pr_json(
        42,
        BITBUCKET_ACTOR,
        Some("main"),
        Some(&short_merge),
    )])?;
    let outcomes = fixture.run_cleanup(wrong_destination, AgentStatus::Done, Some(1))?;
    assert_eq!(
        outcomes.last().map(String::as_str),
        Some("skipped:merge_commit_not_on_destination")
    );

    let wrong_author = fixture.collect_bitbucket_merges(&[fixture.merged_pr_json(
        42,
        "{someone-else}",
        Some("develop"),
        Some(&short_merge),
    )])?;
    let outcomes = fixture.run_cleanup(wrong_author, AgentStatus::Done, Some(1))?;
    assert_eq!(
        outcomes.last().map(String::as_str),
        Some("skipped:pull_request_owned_by_someone_else")
    );

    let degraded = AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Bitbucket,
        collected_at: Timestamp::parse(NOW)?,
        api_consumption: ApiConsumption::new(ConsumptionUnit::Requests, 1, None, None, None)?,
        pull_requests: Vec::new(),
        tickets: Vec::new(),
        partial_errors: vec![PartialError::new(
            PartialErrorScope::Repository {
                forge: Forge::Bitbucket,
                repository: RepositoryId::parse(REPO)?,
            },
            Some(ErrorCode::parse("bitbucket_partial")?),
            NonEmptyText::parse("Bitbucket API unavailable")?,
        )],
    })?;
    let outcomes = fixture.run_cleanup(degraded, AgentStatus::Done, Some(1))?;
    assert_eq!(
        outcomes.last().map(String::as_str),
        Some("skipped:merge_evidence_unavailable")
    );

    let no_merge = fixture.collect_bitbucket_merges(&[])?;
    let outcomes = fixture.run_cleanup(no_merge, AgentStatus::Done, Some(1))?;
    assert_eq!(
        outcomes.last().map(String::as_str),
        Some("skipped:unpushed_commits")
    );
    assert!(fixture.herdr.closed.borrow().is_empty());

    let mut unfetched = RealGitSquashFixture::new("bb-squash-unfetched", false)?;
    let pr = unfetched.merged_pr_json(
        42,
        BITBUCKET_ACTOR,
        Some("develop"),
        Some(&unfetched.merge_sha.as_str()[..12]),
    );
    let bitbucket = unfetched.collect_bitbucket_merges(&[pr])?;
    let outcomes = unfetched.run_cleanup(bitbucket, AgentStatus::Done, Some(1))?;
    assert_eq!(outcomes, ["skipped:merge_commit_not_on_destination"]);
    assert!(unfetched.herdr.closed.borrow().is_empty());
    let _ = &fixture.dir;
    Ok(())
}
