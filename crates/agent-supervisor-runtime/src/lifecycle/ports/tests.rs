mod launch;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_domain::{
    CommitSha, ExternalId, Forge, HerdrId, RepositoryId, Tracker,
    lifecycle::{
        FencingToken, IdempotencyKey, IntentionKind, ObservedSession, ProbeOutcome, Repository,
        TicketIdentity, UnknownReason, WorkItemEpoch, WorkItemId,
    },
};
use agent_supervisor_forge::dispatch::GithubDispatchAdapter;
use agent_supervisor_process::{
    command::{JsonCommandRunner, TextCommandRunner},
    git::GitDispatchPort,
    herdr::{
        AgentStartRequest, DispatchPane, DispatchSession, DispatchSnapshot, DispatchWorkspace,
        HerdrControlError, HerdrControlPort, PreparedWorktree, WorktreeCreateOutcome,
        WorktreeTarget,
    },
};
use agent_supervisor_store::lifecycle::IntentionTarget;
use serde_json::{Value, json};

use super::{
    LaunchEffectOutcome, LaunchEffectRequest, LifecycleExecutionPort, LiveGithubLifecyclePort,
    ProbeRequest,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "lifecycle-ports-missing-wt-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct StubHerdr(DispatchSnapshot);

impl HerdrControlPort for StubHerdr {
    fn snapshot(&self) -> Result<DispatchSnapshot, HerdrControlError> {
        Ok(self.0.clone())
    }

    fn create_worktree(
        &self,
        _cwd: &Path,
        _branch: &str,
        _label: &str,
        _base: Option<&str>,
    ) -> Result<WorktreeCreateOutcome, HerdrControlError> {
        Err(HerdrControlError::CommandFailed {
            detail: "unused".to_owned(),
        })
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

    fn remove_worktree(&self, _workspace: &HerdrId) -> Result<(), HerdrControlError> {
        Ok(())
    }

    fn close_workspace(&self, _workspace: &HerdrId) -> Result<(), HerdrControlError> {
        Ok(())
    }

    fn start_agent(&self, _request: &AgentStartRequest<'_>) -> Result<(), HerdrControlError> {
        Ok(())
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

struct StubGit {
    fail_path: Option<String>,
    match_path: Option<String>,
}

impl GitDispatchPort for StubGit {
    fn list_worktrees(
        &self,
        _cwd: &Path,
    ) -> Result<Vec<agent_supervisor_process::git::GitWorktree>, String> {
        Ok(Vec::new())
    }

    fn worktree_path(&self, _cwd: &Path, _branch: &str) -> Result<Option<PathBuf>, String> {
        Ok(None)
    }

    fn worktree_exists(&self, _cwd: &Path, _branch: &str) -> Result<bool, String> {
        Ok(false)
    }

    fn remove_worktree(&self, _cwd: &Path, _path: &Path) -> Result<(), String> {
        Ok(())
    }

    fn delete_branch(&self, _cwd: &Path, _branch: &str) -> Result<(), String> {
        Ok(())
    }

    fn current_branch(&self, path: &str) -> Result<String, String> {
        if self.fail_path.as_deref() == Some(path) {
            return Err("fatal: cannot change to path: No such file or directory".to_owned());
        }
        if self.match_path.as_deref() == Some(path) {
            return Ok("issue-7-fix".to_owned());
        }
        Err("fatal: not a git repository".to_owned())
    }

    fn repository_matches(
        &self,
        path: &str,
        _forge: Forge,
        _repository: &str,
    ) -> Result<bool, String> {
        Ok(self.match_path.as_deref() == Some(path))
    }

    fn head_commit(&self, _path: &str) -> Result<CommitSha, String> {
        Err("unused".to_owned())
    }

    fn commit_exists(&self, _cwd: &Path, _commit: &CommitSha) -> Result<bool, String> {
        Ok(false)
    }

    fn is_worktree_clean(&self, _path: &str) -> Result<bool, String> {
        Ok(true)
    }

    fn fetch_ref(&self, _cwd: &Path, _refspec: &str) -> Result<CommitSha, String> {
        Err("unused".to_owned())
    }

    fn is_ancestor(&self, _path: &str, _ancestor: &str, _descendant: &str) -> Result<bool, String> {
        Ok(false)
    }

    fn merge_ff_only(&self, _path: &str, _target: &str) -> Result<(), String> {
        Ok(())
    }
}

struct EmptyGh;

impl JsonCommandRunner for EmptyGh {
    fn run(&self, _program: &str, _args: &[String]) -> Result<Value, String> {
        Ok(json!([]))
    }
}

impl TextCommandRunner for EmptyGh {
    fn run_text(&self, _program: &str, _args: &[String]) -> Result<String, String> {
        Ok(String::new())
    }
}

fn probe_request() -> Result<ProbeRequest, Box<dyn std::error::Error>> {
    let repo = Repository::new(Forge::Github, RepositoryId::parse("acme-corp/service")?);
    let ticket = TicketIdentity::new(Tracker::GithubIssues, ExternalId::parse("7")?);
    let work_item_id = WorkItemId::new(repo, ticket, WorkItemEpoch::INITIAL);
    Ok(ProbeRequest {
        work_item_id,
        idempotency_key: IdempotencyKey::parse("key-7")?,
        kind: IntentionKind::StartSession,
        fencing_token: FencingToken::new(1)?,
        target: IntentionTarget {
            terminal_id: None,
            branch: Some("issue-7-fix".to_owned()),
            ..IntentionTarget::default()
        },
    })
}

#[test]
fn probe_skips_missing_checkout_and_still_finds_later_valid_workspace()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = TempDir::new()?;
    let missing = temp.0.join("deleted").to_string_lossy().into_owned();
    let valid = temp.0.join("valid");
    fs::create_dir_all(&valid)?;
    let valid_str = valid.to_string_lossy().into_owned();

    let snapshot = DispatchSnapshot {
        workspaces: vec![
            DispatchWorkspace {
                workspace_id: Some("w-none".to_owned()),
                checkout_path: None,
            },
            DispatchWorkspace {
                workspace_id: Some("w-missing".to_owned()),
                checkout_path: Some(missing.clone()),
            },
            DispatchWorkspace {
                workspace_id: Some("w-valid".to_owned()),
                checkout_path: Some(valid_str.clone()),
            },
        ],
        panes: vec![DispatchPane {
            workspace_id: Some("w-valid".to_owned()),
            terminal_id: Some("term-valid".to_owned()),
            pane_id: Some("pane-valid".to_owned()),
        }],
        agents: vec![DispatchSession {
            name: None,
            terminal_id: "term-valid".to_owned(),
            pane_id: "pane-valid".to_owned(),
            agent: Some("codex".to_owned()),
            status: "working".to_owned(),
            state_change_seq: 1,
            completion_seq: None,
            managed: true,
        }],
    };
    let herdr = StubHerdr(snapshot);
    let git = StubGit {
        fail_path: Some(missing),
        match_path: Some(valid_str),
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

    let result = port.probe_external(&probe_request()?);
    assert_eq!(result.outcome, ProbeOutcome::EffectObserved);
    assert!(matches!(
        result.observed_session,
        Some(ObservedSession::Live { terminal_id, .. }) if terminal_id.as_str() == "term-valid"
    ));
    Ok(())
}

#[test]
fn probe_reports_source_unavailable_on_git_error_in_existing_checkout()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = TempDir::new()?;
    let existing = temp.0.join("existing");
    fs::create_dir_all(&existing)?;
    let existing_str = existing.to_string_lossy().into_owned();

    let snapshot = DispatchSnapshot {
        workspaces: vec![DispatchWorkspace {
            workspace_id: Some("w-err".to_owned()),
            checkout_path: Some(existing_str.clone()),
        }],
        panes: vec![],
        agents: vec![],
    };
    let herdr = StubHerdr(snapshot);
    let git = StubGit {
        fail_path: Some(existing_str),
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

    let result = port.probe_external(&probe_request()?);
    assert!(matches!(
        result.outcome,
        ProbeOutcome::StillUnknown {
            reason: UnknownReason::SourceUnavailable { .. }
        }
    ));
    Ok(())
}
