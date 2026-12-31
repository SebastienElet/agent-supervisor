use std::{cell::RefCell, collections::VecDeque, path::Path};

use agent_supervisor_domain::{
    ExternalId, Forge, HerdrId, RepositoryId, Tracker,
    lifecycle::{
        FencingToken, IdempotencyKey, IntentionKind, Repository, TicketIdentity, WorkItemEpoch,
        WorkItemId,
    },
};
use agent_supervisor_forge::dispatch::GithubDispatchAdapter;
use agent_supervisor_process::herdr::{
    AgentStartRequest, DispatchPane, DispatchSession, DispatchSnapshot, HerdrControlError,
    HerdrControlPort, PreparedWorktree, WorktreeCreateOutcome, WorktreeTarget,
};
use agent_supervisor_store::lifecycle::IntentionTarget;

use super::{
    EmptyGh, LaunchEffectOutcome, LaunchEffectRequest, LifecycleExecutionPort,
    LiveGithubLifecyclePort, StubGit, TempDir,
};
use crate::naming::MAX_AGENT_NAME_START_ATTEMPTS;

struct LaunchStubHerdr {
    snapshots: RefCell<VecDeque<DispatchSnapshot>>,
    start_results: RefCell<VecDeque<Result<(), HerdrControlError>>>,
    started_names: RefCell<Vec<String>>,
    removed_workspaces: RefCell<Vec<String>>,
    created_checkout: bool,
}

impl HerdrControlPort for LaunchStubHerdr {
    fn snapshot(&self) -> Result<DispatchSnapshot, HerdrControlError> {
        self.snapshots
            .borrow_mut()
            .pop_front()
            .ok_or_else(|| HerdrControlError::CommandFailed {
                detail: "no snapshot queued".to_owned(),
            })
    }

    fn create_worktree(
        &self,
        _cwd: &Path,
        _branch: &str,
        _label: &str,
        _base: Option<&str>,
    ) -> Result<WorktreeCreateOutcome, HerdrControlError> {
        Ok(WorktreeCreateOutcome::Created(PreparedWorktree {
            workspace_id: HerdrId::parse("w-new").map_err(|err| {
                HerdrControlError::InvalidResponse {
                    detail: err.to_string(),
                }
            })?,
            root_pane_id: Some("pane-new".to_owned()),
            created_checkout: self.created_checkout,
            already_open: false,
        }))
    }

    fn open_worktree(
        &self,
        _cwd: &Path,
        _target: WorktreeTarget<'_>,
        _label: &str,
    ) -> Result<PreparedWorktree, HerdrControlError> {
        Err(HerdrControlError::CommandFailed {
            detail: "unused".to_owned(),
        })
    }

    fn remove_worktree(&self, workspace: &HerdrId) -> Result<(), HerdrControlError> {
        self.removed_workspaces
            .borrow_mut()
            .push(workspace.as_str().to_owned());
        Ok(())
    }

    fn close_workspace(&self, _workspace: &HerdrId) -> Result<(), HerdrControlError> {
        Ok(())
    }

    fn start_agent(&self, request: &AgentStartRequest<'_>) -> Result<(), HerdrControlError> {
        self.started_names
            .borrow_mut()
            .push(request.name.to_owned());
        self.start_results
            .borrow_mut()
            .pop_front()
            .unwrap_or(Ok(()))
    }

    fn prompt_agent(&self, _pane_id: &str, _prompt: &str) -> Result<(), HerdrControlError> {
        Ok(())
    }

    fn send_keys(&self, _pane_id: &str, _keys: &[&str]) -> Result<(), HerdrControlError> {
        Ok(())
    }

    fn focus_pane(&self, _pane_id: &str) -> Result<(), HerdrControlError> {
        Ok(())
    }
}

fn launch_request() -> Result<LaunchEffectRequest, Box<dyn std::error::Error>> {
    let repo = Repository::new(Forge::Github, RepositoryId::parse("acme-corp/service")?);
    let ticket = TicketIdentity::new(Tracker::GithubIssues, ExternalId::parse("7")?);
    let work_item_id = WorkItemId::new(repo, ticket, WorkItemEpoch::INITIAL);
    Ok(LaunchEffectRequest {
        work_item_id,
        idempotency_key: IdempotencyKey::parse("launch-7")?,
        kind: IntentionKind::StartSession,
        fencing_token: FencingToken::new(1)?,
        branch: "issue-7-workflow".to_owned(),
        target: IntentionTarget::default(),
    })
}

#[test]
fn execute_launch_uses_readable_collision_aware_name_and_retries_on_concurrent_conflict()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = TempDir::new()?;
    let pre_snapshot = DispatchSnapshot {
        workspaces: vec![],
        panes: vec![],
        agents: vec![DispatchSession {
            name: Some("issue-7".to_owned()),
            terminal_id: "term-existing".to_owned(),
            pane_id: "pane-existing".to_owned(),
            agent: Some("codex".to_owned()),
            status: "working".to_owned(),
            state_change_seq: 1,
            completion_seq: None,
            managed: true,
        }],
    };
    let post_snapshot = DispatchSnapshot {
        workspaces: vec![],
        panes: vec![DispatchPane {
            workspace_id: Some("w-new".to_owned()),
            terminal_id: Some("term-new".to_owned()),
            pane_id: Some("pane-new".to_owned()),
        }],
        agents: vec![DispatchSession {
            name: Some("issue-7-3".to_owned()),
            terminal_id: "term-new".to_owned(),
            pane_id: "pane-new".to_owned(),
            agent: Some("codex".to_owned()),
            status: "working".to_owned(),
            state_change_seq: 2,
            completion_seq: None,
            managed: true,
        }],
    };
    let taken_err = r#"herdr rejected operation: {"error":{"code":"agent_name_taken","message":"agent name 'issue-7-2' already in use"},"id":"cli:agent:start"}"#;
    let herdr = LaunchStubHerdr {
        snapshots: RefCell::new(VecDeque::from([pre_snapshot, post_snapshot])),
        start_results: RefCell::new(VecDeque::from([
            Err(HerdrControlError::from_cli_error(taken_err.to_owned())),
            Ok(()),
        ])),
        started_names: RefCell::new(Vec::new()),
        removed_workspaces: RefCell::new(Vec::new()),
        created_checkout: true,
    };
    let git = StubGit {
        fail_path: None,
        match_path: None,
    };
    let gh = EmptyGh;
    let github = GithubDispatchAdapter { commands: &gh };
    let port = LiveGithubLifecyclePort {
        herdr: &herdr,
        git: &git,
        github: &github,
        repo_root: &temp.0,
        agent_kind: "codex",
        prompt: "prompt",
    };

    let outcome = port.execute_launch(&launch_request()?);
    assert!(matches!(
        outcome,
        LaunchEffectOutcome::Started { terminal_id, .. } if terminal_id.as_str() == "term-new"
    ));
    assert_eq!(
        herdr.started_names.borrow().as_slice(),
        &["issue-7-2".to_owned(), "issue-7-3".to_owned()]
    );
    assert!(herdr.removed_workspaces.borrow().is_empty());
    Ok(())
}

#[test]
fn execute_launch_rolls_back_fresh_worktree_when_duplicate_name_retries_exhaust()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = TempDir::new()?;
    let empty_snapshot = DispatchSnapshot {
        workspaces: vec![],
        panes: vec![],
        agents: vec![],
    };
    let taken_err = r#"herdr rejected operation: {"error":{"code":"agent_name_taken","message":"duplicate"},"id":"cli:agent:start"}"#;
    let herdr = LaunchStubHerdr {
        snapshots: RefCell::new(VecDeque::from([empty_snapshot])),
        start_results: RefCell::new(
            std::iter::repeat_n(
                Err(HerdrControlError::from_cli_error(taken_err.to_owned())),
                MAX_AGENT_NAME_START_ATTEMPTS,
            )
            .collect(),
        ),
        started_names: RefCell::new(Vec::new()),
        removed_workspaces: RefCell::new(Vec::new()),
        created_checkout: true,
    };
    let git = StubGit {
        fail_path: None,
        match_path: None,
    };
    let gh = EmptyGh;
    let github = GithubDispatchAdapter { commands: &gh };
    let port = LiveGithubLifecyclePort {
        herdr: &herdr,
        git: &git,
        github: &github,
        repo_root: &temp.0,
        agent_kind: "codex",
        prompt: "prompt",
    };

    let outcome = port.execute_launch(&launch_request()?);
    assert!(matches!(outcome, LaunchEffectOutcome::Uncertain { .. }));
    assert_eq!(
        herdr.started_names.borrow().len(),
        MAX_AGENT_NAME_START_ATTEMPTS
    );
    assert_eq!(
        herdr.removed_workspaces.borrow().as_slice(),
        &["w-new".to_owned()]
    );
    Ok(())
}
