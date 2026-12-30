mod closed_ticket_capacity;
mod crash_and_probing;
mod degraded_observations;
mod identity_and_observations;
mod pilot_fixtures;
mod pilot_harness;
mod pilot_mode;
mod pilot_recovery;
mod pilot_rollback;
mod regression_capacity;
mod regression_isolation;
mod regressions;
mod shadow_mode;
mod uncertain_probing;
mod workload_capacity;

use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    error::Error,
    fs,
    path::Path,
};

use agent_supervisor_collect::github::{GithubRepo, RawGraphqlResponse, parse_graphql_response};
use agent_supervisor_domain::{
    AdapterResult, AgentStatus, CommitSha, ExternalId, Forge, HerdrId, NonEmptyText, RepositoryId,
    TicketState, Timestamp, Tracker,
    lifecycle::{
        Observation, ObservedCheckout, ObservedPullRequest, ObservedSession, ObservedTicket,
        ProbeOutcome, Repository, TicketIdentity, WorkItemEpoch, WorkItemId, WorkItemObservations,
    },
};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_runtime::{
    lifecycle::{
        CheckoutInspection, CheckoutInspector, CleanupEffectOutcome, CleanupEffectRequest,
        ExternalProbeResult, LaunchEffectOutcome, LaunchEffectRequest, LifecycleExecutionPort,
        LifecyclePassConfig, ProbeRequest,
    },
    plan::PlanPolicy,
};
use agent_supervisor_store::store::{RunLock, RunLockAcquisition, RunMode, StateStore};
use serde_json::{Value, json};

pub(crate) use crate::runtime_support::{
    TestResult,
    adapter::{RecordingDispatcher, StaticAdapter},
    codexbar::StubCodexbar,
    herdr::StaticHerdr,
    sha,
    temp_root::TempRoot,
    ts,
};

pub(crate) const REPO: &str = "acme-corp/service";

pub(crate) fn temp_root(label: &str) -> Result<TempRoot, Box<dyn Error>> {
    TempRoot::new("unified-lifecycle", label)
}

pub(crate) fn live_store(root: &TempRoot) -> StateStore {
    StateStore::new(root.join("state"), RunMode::Live)
}

pub(crate) fn acquire_lock(store: &StateStore) -> Result<RunLock, Box<dyn Error>> {
    match store.try_acquire_run_lock()? {
        RunLockAcquisition::Acquired(lock) => Ok(lock),
        RunLockAcquisition::Busy => Err("expected run lock".into()),
    }
}

pub(crate) fn work_item(
    repo: &str,
    number: &str,
    epoch: u64,
) -> Result<WorkItemId, Box<dyn Error>> {
    Ok(WorkItemId::new(
        Repository::new(Forge::Github, RepositoryId::parse(repo)?),
        TicketIdentity::new(Tracker::GithubIssues, ExternalId::parse(number)?),
        WorkItemEpoch::new(epoch)?,
    ))
}

pub(crate) fn ready_observations(now: &Timestamp) -> Result<WorkItemObservations, Box<dyn Error>> {
    Ok(WorkItemObservations {
        ticket: Observation::fresh(
            ObservedTicket {
                state: TicketState::parse("open")?,
                assigned_to_supervisor: true,
            },
            now.clone(),
        ),
        pull_request: Observation::fresh(ObservedPullRequest::None, now.clone()),
        session: Observation::fresh(ObservedSession::Absent, now.clone()),
        checkout: Observation::fresh(ObservedCheckout::Absent, now.clone()),
    })
}

pub(crate) fn trusted_policy(repo: &str) -> Result<PlanPolicy, Box<dyn Error>> {
    Ok(PlanPolicy {
        repositories: BTreeMap::from([(
            RepositoryId::parse(repo)?,
            RepositoryRule {
                policy: RepositoryPolicy::Trusted,
                user: Some("work-bot".to_owned()),
                active_cap: None,
            },
        )]),
        ..PlanPolicy::default()
    })
}

pub(crate) fn pass_config(
    active_limit: usize,
    new_starts_per_pass: usize,
) -> Result<LifecyclePassConfig, Box<dyn Error>> {
    Ok(LifecyclePassConfig::with_owner(
        "supervisor-live",
        active_limit,
        new_starts_per_pass,
        300,
    )?)
}

pub(crate) struct MapCheckoutInspector {
    pub inspections: BTreeMap<WorkItemId, CheckoutInspection>,
    pub default: CheckoutInspection,
}

impl MapCheckoutInspector {
    pub(crate) const fn absent() -> Self {
        Self {
            inspections: BTreeMap::new(),
            default: CheckoutInspection::Complete(ObservedCheckout::Absent),
        }
    }
}

impl CheckoutInspector for MapCheckoutInspector {
    fn inspect(
        &self,
        work_item: &WorkItemId,
        _expected_branch: &str,
        _expected_head: Option<&CommitSha>,
    ) -> CheckoutInspection {
        self.inspections
            .get(work_item)
            .cloned()
            .unwrap_or_else(|| self.default.clone())
    }
}

#[derive(Default)]
pub(crate) struct RecordingPort {
    pub probe_results: RefCell<VecDeque<ExternalProbeResult>>,
    pub launch_results: RefCell<VecDeque<LaunchEffectOutcome>>,
    pub cleanup_results: RefCell<VecDeque<CleanupEffectOutcome>>,
    pub probe_calls: RefCell<Vec<WorkItemId>>,
    pub launch_calls: RefCell<Vec<LaunchEffectRequest>>,
    pub cleanup_calls: RefCell<Vec<CleanupEffectRequest>>,
}

impl LifecycleExecutionPort for RecordingPort {
    fn probe_external(&self, request: &ProbeRequest) -> ExternalProbeResult {
        self.probe_calls
            .borrow_mut()
            .push(request.work_item_id.clone());
        self.probe_results
            .borrow_mut()
            .pop_front()
            .unwrap_or(ExternalProbeResult {
                outcome: ProbeOutcome::EffectConfirmedAbsent,
                observed_session: Some(ObservedSession::Absent),
                observed_pr: None,
            })
    }

    fn execute_launch(&self, request: &LaunchEffectRequest) -> LaunchEffectOutcome {
        self.launch_calls.borrow_mut().push(request.clone());
        if let Some(next) = self.launch_results.borrow_mut().pop_front() {
            return next;
        }
        let Ok(terminal_id) = HerdrId::parse(format!(
            "term-{}",
            request.work_item_id.ticket().id().as_str()
        )) else {
            return LaunchEffectOutcome::Uncertain {
                reason: NonEmptyText::parse("invalid test terminal")
                    .unwrap_or_else(|_| unreachable_text()),
                terminal_id: None,
                pane_id: None,
            };
        };
        LaunchEffectOutcome::Started {
            terminal_id,
            pane_id: Some(format!(
                "pane-{}",
                request.work_item_id.ticket().id().as_str()
            )),
            session_id: None,
            status: AgentStatus::Working,
            completion_seq: Some(0),
        }
    }

    fn execute_cleanup(&self, request: &CleanupEffectRequest) -> CleanupEffectOutcome {
        self.cleanup_calls.borrow_mut().push(request.clone());
        self.cleanup_results
            .borrow_mut()
            .pop_front()
            .unwrap_or(CleanupEffectOutcome::Removed)
    }
}

#[expect(clippy::panic, reason = "test-only static non-empty text fallback")]
fn unreachable_text() -> NonEmptyText {
    panic!("static non-empty text failed")
}

pub(crate) struct LinkedPrFixture<'a> {
    pub issue_number: u64,
    pub pr_number: u64,
    pub head_sha: &'a str,
    pub state: &'a str,
}

pub(crate) fn github_issues_adapter(
    repo: &str,
    numbers: &[u64],
    collected_at: Timestamp,
) -> Result<AdapterResult, Box<dyn Error>> {
    github_issues_adapter_with_pr(repo, numbers, None, collected_at)
}

pub(crate) fn github_issues_adapter_with_pr(
    repo: &str,
    numbers: &[u64],
    pr: Option<&LinkedPrFixture<'_>>,
    collected_at: Timestamp,
) -> Result<AdapterResult, Box<dyn Error>> {
    let mut fixture: Value = serde_json::from_str(include_str!(
        "../../../../../tests/fixtures/github_graphql_complete.json"
    ))?;
    let empty = json!({"nodes":[],"pageInfo":{"hasNextPage":false}});
    *fixture
        .pointer_mut("/data/r0/nameWithOwner")
        .ok_or("repo")? = json!(repo);
    fixture
        .get_mut("data")
        .ok_or("data")?
        .as_object_mut()
        .ok_or("data")?
        .retain(|key, _| key == "r0" || key == "rateLimit");
    *fixture
        .pointer_mut("/data/r0/pullRequests")
        .ok_or("pull requests")? = pr.map_or_else(
        || empty.clone(),
        |pr| {
            let pr_node = json!({
                "id": format!("pr-{}", pr.pr_number),
                "number": pr.pr_number,
                "title": format!("Fix #{}", pr.issue_number),
                "state": pr.state,
                "isDraft": false,
                "headRefName": format!("issue-{}-workflow", pr.issue_number),
                "baseRefName": "main",
                "headRefOid": pr.head_sha,
                "updatedAt": "2026-12-28T10:02:00Z",
                "author": {"login": "work-bot"},
                "reviews": empty,
                "reviewRequests": empty,
                "comments": empty,
                "reviewThreads": empty,
                "commits": {"nodes": [{"commit": {"oid": pr.head_sha, "statusCheckRollup": null}}]}
            });
            json!({"nodes": [pr_node], "pageInfo": {"hasNextPage": false}})
        },
    );
    let nodes: Vec<Value> = numbers
        .iter()
        .map(|number| {
            let linked = pr.filter(|pr| *number == pr.issue_number).map_or_else(
                || empty.clone(),
                |pr| {
                    json!({
                        "nodes": [{
                            "number": pr.pr_number,
                            "state": pr.state,
                            "repository": {"nameWithOwner": repo}
                        }],
                        "pageInfo": {"hasNextPage": false}
                    })
                },
            );
            json!({
                "id": format!("work-item-{number}"),
                "number": number,
                "title": format!("Implement issue {number}"),
                "state": "OPEN",
                "body": "Task body",
                "createdAt": "2026-12-28T09:00:00Z",
                "updatedAt": "2026-12-28T10:00:00Z",
                "author": {"login": "work-bot"},
                "assignees": {"nodes": [{"login": "work-bot"}], "pageInfo": {"hasNextPage": false}},
                "labels": empty,
                "projectItems": empty,
                "issueFieldValues": empty,
                "blockedBy": empty,
                "closedByPullRequestsReferences": linked,
                "comments": empty
            })
        })
        .collect();
    *fixture.pointer_mut("/data/r0/issues").ok_or("issues")? = json!({
        "nodes": nodes,
        "pageInfo": {"hasNextPage": false}
    });
    Ok(parse_graphql_response(
        &[GithubRepo::parse(repo)?],
        &RawGraphqlResponse {
            status_code: 200,
            body: fixture.to_string(),
        },
        collected_at,
    )?)
}

pub(crate) fn init_git_repo_with_worktree(
    root: &Path,
    branch: &str,
    worktree_dir: &Path,
) -> Result<CommitSha, Box<dyn Error>> {
    let run_git = |cwd: &Path, args: &[&str]| -> Result<String, Box<dyn Error>> {
        let out = std::process::Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()?;
        if !out.status.success() {
            return Err(format!(
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            )
            .into());
        }
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    };
    fs::create_dir_all(root)?;
    run_git(root, &["init", "-b", "main"])?;
    run_git(root, &["config", "user.name", "Test"])?;
    run_git(root, &["config", "user.email", "test@example.com"])?;
    run_git(
        root,
        &[
            "remote",
            "add",
            "origin",
            "git@github.com:acme-corp/service.git",
        ],
    )?;
    fs::write(root.join("README.md"), "hello\n")?;
    run_git(root, &["add", "README.md"])?;
    run_git(root, &["commit", "-m", "initial"])?;
    let head = run_git(root, &["rev-parse", "HEAD"])?;
    run_git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            branch,
            &worktree_dir.to_string_lossy(),
        ],
    )?;
    Ok(CommitSha::parse(head)?)
}
