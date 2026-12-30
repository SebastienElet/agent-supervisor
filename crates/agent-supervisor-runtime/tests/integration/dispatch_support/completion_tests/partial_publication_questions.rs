use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
};

use agent_supervisor_domain::{
    ActorId, AdapterResult, CommitSha, Forge, HerdrId, NonEmptyText, PullRequestNumber,
    RepositoryId, Timestamp,
};
use agent_supervisor_forge::cleanup::{
    CleanupAuthor, CleanupForgePort, CleanupIssue, CleanupPullRequest, CleanupPullRequestSummary,
};
use agent_supervisor_process::{
    git::{GitRepositoryPort, GitWorktree},
    herdr::{AgentStatus, HerdrWorkspacePort, WorkspaceSummary, WorkspaceWorktree},
};
use agent_supervisor_runtime::{
    cleanup::{CleanupInputs, CleanupPorts, run_with_ports},
    run::{WakeupBatch, WakeupDispatcher, WakeupOutcome},
};
use agent_supervisor_store::store::{DecisionRecord, DecisionStatus, MachineState};
use agent_supervisor_webhook::WebhookBatch as _;

use super::*;
use crate::dispatch::dispatch_support::SHA;

struct CleanupRunResult {
    outcomes: Vec<String>,
    closed: Vec<HerdrId>,
    state: MachineState,
}

type DeliveredQuestion = (String, Option<String>, Option<String>);

struct RecordingNotifications(Rc<RefCell<Vec<WakeupBatch>>>);

impl WakeupDispatcher for RecordingNotifications {
    fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        self.0.borrow_mut().push(batch.clone());
        Ok(WakeupOutcome::Sent)
    }
}

struct PartialPubFixture {
    h: Harness,
    source: MutableAdapter,
    batches: Rc<RefCell<Vec<WakeupBatch>>>,
    dispatcher: WorkflowDispatcher<Commands>,
    checkout: PathBuf,
    branch: String,
    head: CommitSha,
}

impl PartialPubFixture {
    fn launched() -> Result<Self, Box<dyn std::error::Error>> {
        let mut h = Harness::new(false)?;
        h.policy
            .repository_forges
            .insert(RepositoryId::parse(REPO)?, Forge::Github);
        let checkout = h.root.join("checkout-worktree");
        fs::create_dir_all(&checkout)?;
        let initial = h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone();
        let source = MutableAdapter::new(initial);
        let batches = Rc::new(RefCell::new(Vec::new()));
        let mut config = h.config()?;
        config.completion_confirm_secs = NonZeroU32::new(60).ok_or("nonzero")?;
        if let Some(repo) = config.repositories.get_mut(&RepositoryId::parse(REPO)?) {
            repo.checkout.clone_from(&checkout);
        }
        let commands = Commands::default();
        commands.exists.set(false);
        *commands.checkout_path.borrow_mut() = Some(checkout.to_string_lossy().into_owned());
        let dispatcher = WorkflowDispatcher {
            config,
            commands,
            notifications: Box::new(RecordingNotifications(Rc::clone(&batches))),
        };
        let mut fixture = Self {
            h,
            source,
            batches,
            dispatcher,
            checkout,
            branch: "issue-1-workflow".to_owned(),
            head: CommitSha::parse(SHA)?,
        };
        fixture.pass_at("2026-12-15T14:00:00Z")?;
        assert_eq!(
            fixture
                .pass_at("2026-12-15T14:02:00Z")?
                .sent_decisions
                .len(),
            1
        );
        let persisted = fixture.h.store.load_state()?.ok_or("persisted launch")?;
        let launch = persisted
            .planning()
            .session_cleanups
            .get("term-1")
            .and_then(|record| record.launch.as_ref())
            .ok_or("recorded workspace launch")?;
        fixture.branch.clone_from(&launch.branch);
        fixture.checkout.clone_from(&launch.checkout);
        fs::create_dir_all(&fixture.checkout)?;
        Ok(fixture)
    }

    fn pass_at(&self, timestamp: &str) -> Result<RunReport, RunError> {
        run_pass_at(
            &self.h,
            Timestamp::parse(timestamp).map_err(RunError::Validation)?,
            &self.dispatcher.commands,
            &[&self.source],
            &self.dispatcher,
        )
    }

    fn mark_done(&self, completion_seq: u64, seq: u64) {
        self.dispatcher
            .commands
            .completion
            .set(Some(completion_seq));
        self.dispatcher.commands.seq.set(seq);
        "done".clone_into(&mut self.dispatcher.commands.status.borrow_mut());
    }

    fn mark_status(&self, status: &str, seq: u64) {
        self.dispatcher.commands.seq.set(seq);
        status.clone_into(&mut self.dispatcher.commands.status.borrow_mut());
    }

    fn set_partial_merged_pr(&self, ticket_state: &str) -> TestResult {
        let mut raw = serde_json::to_value(self.source.0.borrow().clone())?;
        *raw.pointer_mut("/tickets/0/state").ok_or("ticket state")? = json!(ticket_state);
        *raw.pointer_mut("/tickets/0/has_open_pull_request")
            .ok_or("has_open_pull_request")? = json!(false);
        *raw.pointer_mut("/tickets/0/scheduling/linked_pull_requests")
            .ok_or("linked_pull_requests")? = json!([format!("github:{REPO}#7")]);
        *raw.get_mut("pull_requests").ok_or("pull_requests")? = json!([{
            "forge": "github",
            "repository": REPO,
            "number": 7,
            "title": "Deliver slice 1",
            "author": "work-bot",
            "source_branch": self.branch,
            "destination_branch": "main",
            "state": "merged",
            "is_draft": false,
            "head_sha": SHA,
            "updated_at": "2026-12-15T14:10:00Z",
            "ci_runs": [],
            "reviews": [],
            "requested_reviewers": null,
            "reviewer_assignments": null,
            "review_viewer": null,
            "comments": [],
            "threads": [],
            "tasks": []
        }]);
        self.source.set(serde_json::from_value(raw)?);
        *self.dispatcher.commands.pr_list_response.borrow_mut() = json!([{
            "number": 7,
            "state": "MERGED",
            "isDraft": false,
            "author": {"login": "work-bot"},
            "headRefName": self.branch,
            "headRefOid": SHA,
            "isCrossRepository": false
        }]);
        Ok(())
    }

    fn set_open_pr(&self, draft: bool) -> TestResult {
        let mut raw = serde_json::to_value(self.source.0.borrow().clone())?;
        *raw.pointer_mut("/tickets/0/state").ok_or("ticket state")? = json!("open");
        *raw.pointer_mut("/tickets/0/has_open_pull_request")
            .ok_or("has_open_pull_request")? = json!(true);
        *raw.pointer_mut("/tickets/0/scheduling/linked_pull_requests")
            .ok_or("linked_pull_requests")? = json!([format!("github:{REPO}#7")]);
        *raw.get_mut("pull_requests").ok_or("pull_requests")? = json!([{
            "forge": "github",
            "repository": REPO,
            "number": 7,
            "title": "Deliver slice 1",
            "author": "work-bot",
            "source_branch": self.branch,
            "destination_branch": "main",
            "state": "open",
            "is_draft": draft,
            "head_sha": SHA,
            "updated_at": "2026-12-15T14:10:00Z",
            "ci_runs": [],
            "reviews": [],
            "requested_reviewers": null,
            "reviewer_assignments": null,
            "review_viewer": null,
            "comments": [],
            "threads": [],
            "tasks": []
        }]);
        self.source.set(serde_json::from_value(raw)?);
        *self.dispatcher.commands.pr_list_response.borrow_mut() = json!([{
            "number": 7,
            "state": "OPEN",
            "isDraft": draft,
            "author": {"login": "work-bot"},
            "headRefName": self.branch,
            "headRefOid": SHA,
            "isCrossRepository": false
        }]);
        Ok(())
    }

    fn run_cleanup(
        &self,
        pr_state: &str,
        draft: bool,
        clean_worktree: bool,
        pushed: bool,
    ) -> Result<CleanupRunResult, Box<dyn std::error::Error>> {
        let lock = self.h.lock()?;
        let mut state = lock.load_state()?.ok_or("state")?;
        let snapshot = HerdrSource::read_snapshot(&self.dispatcher.commands)?;
        let completion_seq = self.dispatcher.commands.completion.get();
        let github = StubCleanupGithub {
            pr: CleanupPullRequestSummary {
                number: PullRequestNumber::new(7)?,
                pull_request: CleanupPullRequest {
                    state: pr_state.to_owned(),
                    is_draft: draft,
                    author: CleanupAuthor {
                        login: ActorId::parse("work-bot")?,
                    },
                    head_ref_name: self.branch.clone(),
                    head_ref_oid: self.head.clone(),
                    is_cross_repository: false,
                    base_ref_name: None,
                    merge_commit: None,
                },
            },
        };
        let git = StubCleanupGit {
            root: self.h.root.join("primary"),
            tree: self.checkout.clone(),
            branch: self.branch.clone(),
            head: self.head.clone(),
            clean: clean_worktree,
            pushed,
        };
        let herdr = StubCleanupHerdr {
            workspaces: RefCell::new(vec![WorkspaceSummary {
                id: HerdrId::parse("w1")?,
                label: Some(WORK.to_owned()),
                tab_count: 1,
                pane_count: 1,
                terminal_id: Some(HerdrId::parse("term-1")?),
                pane_id: Some(HerdrId::parse("pane-1")?),
                agent_name: Some("codex".to_owned()),
                agent_status: AgentStatus::Done,
                completion_seq,
                worktree: Some(WorkspaceWorktree {
                    checkout_path: self.checkout.clone(),
                    repo_root: None,
                    is_linked_worktree: true,
                }),
            }]),
            closed: RefCell::new(Vec::new()),
        };
        let adapters: Vec<AdapterResult> = vec![self.source.0.borrow().clone()];
        run_with_ports(
            &lock,
            &mut state,
            &CleanupInputs {
                policy: &self.h.policy,
                snapshot: &snapshot,
                adapters: &adapters,
                sources: &[&self.source],
            },
            &CleanupPorts {
                github: &github,
                git: &git,
                herdr: &herdr,
            },
        )?;
        lock.release()?;
        let reloaded = self.h.store.load_state()?.ok_or("reloaded state")?;
        let outcomes = reloaded
            .planning()
            .session_cleanups
            .get("term-1")
            .map(|record| {
                record
                    .events
                    .iter()
                    .map(|event| event.outcome.clone())
                    .collect()
            })
            .unwrap_or_default();
        Ok(CleanupRunResult {
            outcomes,
            closed: herdr.closed.into_inner(),
            state: reloaded,
        })
    }

    fn delivered_questions(&self) -> Result<Vec<DeliveredQuestion>, Box<dyn std::error::Error>> {
        let mut out = Vec::new();
        for batch in self.batches.borrow().iter() {
            for meta in batch.decision_metadata()? {
                out.push((meta.kind, meta.work_id, meta.question));
            }
        }
        Ok(out)
    }
}

struct StubCleanupGithub {
    pr: CleanupPullRequestSummary,
}

impl CleanupForgePort for StubCleanupGithub {
    fn authenticated_actor(&self) -> Result<ActorId, String> {
        ActorId::parse("work-bot").map_err(|err| err.to_string())
    }

    fn list_pull_requests_for_branch(
        &self,
        _repository: &RepositoryId,
        _branch: &str,
    ) -> Result<Vec<CleanupPullRequestSummary>, String> {
        Ok(vec![self.pr.clone()])
    }

    fn view_issue(
        &self,
        _repository: &RepositoryId,
        _number: PullRequestNumber,
    ) -> Result<CleanupIssue, String> {
        Err("view_issue should not be needed when issue is in adapter".to_owned())
    }
}

struct StubCleanupGit {
    root: PathBuf,
    tree: PathBuf,
    branch: String,
    head: CommitSha,
    clean: bool,
    pushed: bool,
}

impl GitRepositoryPort for StubCleanupGit {
    fn worktrees(&self, _checkout: &Path) -> Result<Vec<GitWorktree>, String> {
        Ok(vec![
            GitWorktree {
                path: self.root.clone(),
                branch: Some("main".to_owned()),
                locked: false,
            },
            GitWorktree {
                path: self.tree.clone(),
                branch: Some(self.branch.clone()),
                locked: false,
            },
        ])
    }

    fn head(&self, _checkout: &Path) -> Result<CommitSha, String> {
        Ok(self.head.clone())
    }

    fn is_worktree_clean(&self, _checkout: &Path) -> Result<bool, String> {
        Ok(self.clean)
    }

    fn remote_contains(&self, _checkout: &Path, _commit: &CommitSha) -> Result<bool, String> {
        Ok(self.pushed)
    }

    fn origin_url(&self, _checkout: &Path) -> Result<String, String> {
        Ok(format!("git@github.com:{REPO}.git"))
    }
}

struct StubCleanupHerdr {
    workspaces: RefCell<Vec<WorkspaceSummary>>,
    closed: RefCell<Vec<HerdrId>>,
}

impl HerdrWorkspacePort for StubCleanupHerdr {
    fn list_workspaces(&self) -> Result<Vec<WorkspaceSummary>, String> {
        Ok(self.workspaces.borrow().clone())
    }

    fn close_workspace(&self, workspace: &HerdrId) -> Result<(), String> {
        self.closed.borrow_mut().push(workspace.clone());
        self.workspaces
            .borrow_mut()
            .retain(|ws| &ws.id != workspace);
        Ok(())
    }
}

#[test]
fn merged_partial_pr_with_unanswered_question_notifies_operator_and_keeps_workspace_open_across_reloads()
-> TestResult {
    let f = PartialPubFixture::launched()?;
    let question = "Slice 1 is merged, but should slice 2 keep the legacy endpoint?";
    save_origin_question(&f.h.store, WORK, question)?;
    f.set_partial_merged_pr("open")?;
    f.mark_done(1, 3);

    let first = f.pass_at("2026-12-15T14:12:00Z")?;
    assert_eq!(first.sent_decisions.len(), 1);
    let delivered = f.delivered_questions()?;
    assert_eq!(
        delivered,
        vec![(
            "agent_question".to_owned(),
            Some(WORK.to_owned()),
            Some(question.to_owned()),
        )]
    );

    let second = f.pass_at("2026-12-15T14:13:00Z")?;
    assert!(second.sent_decisions.is_empty());
    let cleanup = f.run_cleanup("MERGED", false, true, false)?;
    assert_eq!(
        cleanup.outcomes.last().map(String::as_str),
        Some("skipped:pending_human_decision")
    );
    assert!(cleanup.closed.is_empty());

    let third = f.pass_at("2026-12-15T14:50:00Z")?;
    assert!(third.sent_decisions.is_empty());
    assert_eq!(f.batches.borrow().len(), 1);
    let state = f.h.store.load_state()?.ok_or("state")?;
    let active_questions: Vec<_> = state
        .decisions()
        .iter()
        .filter(|d| d.kind().as_str() == "agent_question")
        .collect();
    assert_eq!(active_questions.len(), 1);
    assert_eq!(
        active_questions.first().map(|d| d.status()),
        Some(DecisionStatus::AwaitingHuman)
    );
    let cleanup = f.run_cleanup("MERGED", false, true, false)?;
    assert_eq!(
        cleanup.outcomes.last().map(String::as_str),
        Some("skipped:pending_human_decision")
    );
    assert!(cleanup.closed.is_empty());
    Ok(())
}

#[test]
fn pending_question_from_prior_pass_is_delivered_after_pr_merges_and_state_reloads() -> TestResult {
    let f = PartialPubFixture::launched()?;
    let question = "Should the remaining migration preserve existing rows?";
    save_origin_question(&f.h.store, WORK, question)?;
    f.set_open_pr(false)?;
    f.mark_done(1, 3);

    let lock = f.h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    let origin = state
        .planning()
        .executions
        .get(WORK)
        .ok_or("execution")?
        .decision_id
        .clone();
    let origin_record = state
        .find_decision(&DecisionId::parse(&origin)?)
        .ok_or("origin")?
        .clone();
    let q_id = DecisionId::parse("agent-question-reloaded-pending")?;
    state.insert_pending_decision(agent_supervisor_store::store::DecisionRecord::new_pending(
        q_id.clone(),
        agent_supervisor_store::store::DecisionKind::parse("agent_question")?,
        origin_record.event_ids().to_vec(),
        NonEmptyText::parse("Agent requested an operator decision")?,
        Timestamp::parse("2026-12-15T14:12:00Z")?,
    )?)?;
    state.set_decision_human_context(
        &q_id,
        agent_supervisor_store::store::HumanDecisionContext {
            work_id: NonEmptyText::parse(WORK)?,
            question: Some(NonEmptyText::parse(question)?),
        },
    )?;
    if let Some(exec) = state.planning_mut().executions.get_mut(WORK) {
        exec.completion = Some(agent_supervisor_store::planning::CompletionConfirmation {
            observed_at: Timestamp::parse("2026-12-15T14:12:00Z")?,
            completion_seq: 1,
            confirmed: true,
        });
    }
    state.mark_direct_decision_completed(
        &DecisionId::parse(&origin)?,
        Timestamp::parse("2026-12-15T14:13:00Z")?,
        NonEmptyText::parse("Workflow step completed")?,
    )?;
    lock.save_state(&state)?;
    lock.release()?;

    f.set_partial_merged_pr("open")?;
    let after_merge = f.pass_at("2026-12-15T14:15:00Z")?;
    assert_eq!(after_merge.sent_decisions, vec![q_id.clone()]);
    assert_eq!(
        f.delivered_questions()?,
        vec![(
            "agent_question".to_owned(),
            Some(WORK.to_owned()),
            Some(question.to_owned()),
        )]
    );

    let cleanup = f.run_cleanup("MERGED", false, true, false)?;
    assert_eq!(
        cleanup.outcomes.last().map(String::as_str),
        Some("skipped:pending_human_decision")
    );
    assert!(cleanup.closed.is_empty());

    let repeat = f.pass_at("2026-12-15T14:17:00Z")?;
    assert!(repeat.sent_decisions.is_empty());
    assert_eq!(f.batches.borrow().len(), 1);
    Ok(())
}

#[test]
fn question_superseded_by_later_completion_does_not_notify_and_closes_when_published_and_clean()
-> TestResult {
    let f = PartialPubFixture::launched()?;
    let question = "Which mode should I use for slice 2?";
    save_origin_question(&f.h.store, WORK, question)?;
    f.set_partial_merged_pr("open")?;
    f.mark_done(1, 3);

    let lock = f.h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    let origin = state
        .planning()
        .executions
        .get(WORK)
        .ok_or("execution")?
        .decision_id
        .clone();
    let origin_record = state
        .find_decision(&DecisionId::parse(&origin)?)
        .ok_or("origin")?
        .clone();
    let q_id = DecisionId::parse("agent-question-superseded")?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        q_id.clone(),
        agent_supervisor_store::store::DecisionKind::parse("agent_question")?,
        origin_record.event_ids().to_vec(),
        NonEmptyText::parse("Agent requested an operator decision")?,
        Timestamp::parse("2026-12-15T14:12:00Z")?,
    )?)?;
    state.set_decision_human_context(
        &q_id,
        agent_supervisor_store::store::HumanDecisionContext {
            work_id: NonEmptyText::parse(WORK)?,
            question: Some(NonEmptyText::parse(question)?),
        },
    )?;
    lock.save_state(&state)?;
    lock.release()?;

    f.mark_status("working", 4);
    assert!(f.pass_at("2026-12-15T14:14:00Z")?.sent_decisions.is_empty());

    f.mark_done(2, 5);
    assert!(f.pass_at("2026-12-15T14:20:00Z")?.sent_decisions.is_empty());
    assert!(f.pass_at("2026-12-15T14:21:00Z")?.sent_decisions.is_empty());
    assert!(
        f.batches.borrow().is_empty(),
        "superseded question must not notify"
    );

    let dirty = f.run_cleanup("MERGED", false, false, false)?;
    assert_eq!(
        dirty.outcomes.last().map(String::as_str),
        Some("skipped:dirty_worktree")
    );
    assert!(dirty.closed.is_empty());

    let cleanup = f.run_cleanup("MERGED", false, true, false)?;
    assert_eq!(
        cleanup.outcomes.last().map(String::as_str),
        Some("closed:pull_request_merged")
    );
    assert_eq!(cleanup.closed, vec![HerdrId::parse("w1")?]);
    assert_eq!(
        cleanup
            .state
            .historical_decision(&q_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );
    Ok(())
}

#[test]
fn question_invalidated_by_ticket_closure_does_not_notify_and_allows_cleanup() -> TestResult {
    let f = PartialPubFixture::launched()?;
    let question = "Should we include the optional follow-up?";
    save_origin_question(&f.h.store, WORK, question)?;
    f.set_partial_merged_pr("open")?;
    f.mark_done(1, 3);

    assert_eq!(f.pass_at("2026-12-15T14:12:00Z")?.sent_decisions.len(), 1);
    assert!(f.pass_at("2026-12-15T14:13:00Z")?.sent_decisions.is_empty());
    let cleanup = f.run_cleanup("MERGED", false, true, false)?;
    assert_eq!(
        cleanup.outcomes.last().map(String::as_str),
        Some("skipped:pending_human_decision")
    );
    assert!(cleanup.closed.is_empty());

    f.set_partial_merged_pr("closed")?;
    let after_close = f.pass_at("2026-12-15T14:20:00Z")?;
    assert!(after_close.sent_decisions.is_empty());
    assert_eq!(f.batches.borrow().len(), 1);
    let state = f.h.store.load_state()?.ok_or("state")?;
    assert!(
        state
            .decisions()
            .iter()
            .all(|d| d.kind().as_str() != "agent_question"),
        "closed ticket must retire active agent_question"
    );

    let cleanup = f.run_cleanup("MERGED", false, true, false)?;
    assert_eq!(
        cleanup.outcomes.last().map(String::as_str),
        Some("closed:pull_request_merged")
    );
    assert_eq!(cleanup.closed, vec![HerdrId::parse("w1")?]);
    Ok(())
}

#[test]
fn pending_question_on_closed_ticket_is_obsoleted_before_delivery() -> TestResult {
    let f = PartialPubFixture::launched()?;
    let question = "Should slice 2 change the API contract?";
    save_origin_question(&f.h.store, WORK, question)?;
    f.set_partial_merged_pr("closed")?;
    f.mark_done(1, 3);

    let report = f.pass_at("2026-12-15T14:12:00Z")?;
    assert!(report.sent_decisions.is_empty());
    assert!(f.batches.borrow().is_empty());
    Ok(())
}

#[test]
fn answered_question_stops_blocking_workspace_closure_when_published() -> TestResult {
    let f = PartialPubFixture::launched()?;
    let question = "Should slice 2 keep backward compatibility?";
    save_origin_question(&f.h.store, WORK, question)?;
    f.set_open_pr(false)?;
    f.mark_done(1, 3);

    let first = f.pass_at("2026-12-15T14:12:00Z")?;
    assert_eq!(first.sent_decisions.len(), 1);
    let question_id = first
        .sent_decisions
        .first()
        .ok_or("sent question id")?
        .clone();
    assert!(f.pass_at("2026-12-15T14:13:00Z")?.sent_decisions.is_empty());

    let cleanup = f.run_cleanup("OPEN", false, true, true)?;
    assert_eq!(
        cleanup.outcomes.last().map(String::as_str),
        Some("skipped:pending_human_decision")
    );
    assert!(cleanup.closed.is_empty());

    let lock = f.h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    state.mark_decision_handled(
        &question_id,
        Timestamp::parse("2026-12-15T14:15:00Z")?,
        None,
        Some(NonEmptyText::parse("Operator answered")?),
    )?;
    lock.save_state(&state)?;
    lock.release()?;

    assert!(f.pass_at("2026-12-15T14:16:00Z")?.sent_decisions.is_empty());
    assert_eq!(f.batches.borrow().len(), 1);

    let cleanup = f.run_cleanup("OPEN", false, true, true)?;
    assert_eq!(
        cleanup.outcomes.last().map(String::as_str),
        Some("closed:pull_request_ready")
    );
    assert_eq!(cleanup.closed, vec![HerdrId::parse("w1")?]);
    Ok(())
}

struct SwitchingHerdr<'a> {
    commands: &'a Commands,
    reads: std::cell::Cell<usize>,
    after_first: (&'static str, u64, Option<u64>),
}

impl HerdrSource for SwitchingHerdr<'_> {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        let count = self.reads.get();
        self.reads.set(count + 1);
        if count >= 1 {
            let (status, seq, completion) = self.after_first;
            status.clone_into(&mut self.commands.status.borrow_mut());
            self.commands.seq.set(seq);
            self.commands.completion.set(completion);
        }
        self.commands.read_snapshot()
    }
}

#[test]
fn question_invalidated_before_live_recheck_is_not_delivered() -> TestResult {
    for after_first in [("working", 4, Some(1)), ("done", 5, Some(2))] {
        let f = PartialPubFixture::launched()?;
        let question = "Should slice 2 also update the CLI?";
        save_origin_question(&f.h.store, WORK, question)?;
        f.set_partial_merged_pr("open")?;
        f.mark_done(1, 3);

        let switching = SwitchingHerdr {
            commands: &f.dispatcher.commands,
            reads: std::cell::Cell::new(0),
            after_first,
        };
        let report = run_pass_at(
            &f.h,
            Timestamp::parse("2026-12-15T14:12:00Z")?,
            &switching,
            &[&f.source],
            &f.dispatcher,
        )?;
        assert!(switching.reads.get() >= 2);
        assert!(report.sent_decisions.is_empty());
        assert!(f.batches.borrow().is_empty());
    }
    Ok(())
}
