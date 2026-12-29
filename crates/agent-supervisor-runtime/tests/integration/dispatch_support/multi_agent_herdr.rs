use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot};
use agent_supervisor_runtime::run::{HerdrSource, RunError};
use serde_json::{Value, json};

use super::{REPO, SHA, builders::flag_value, multi_agent::MultiAgentCommands};

impl MultiAgentCommands {
    pub(super) fn snapshot_json(&self) -> Value {
        let state = self.state.borrow();
        let workspaces: Vec<_> = state
            .sessions
            .iter()
            .map(|session| {
                json!({
                    "workspace_id": session.workspace_id,
                    "worktree": {"checkout_path": session.checkout_path},
                })
            })
            .collect();
        let panes: Vec<_> = state
            .sessions
            .iter()
            .map(|session| {
                json!({
                    "workspace_id": session.workspace_id,
                    "terminal_id": session.terminal_id,
                    "pane_id": session.pane_id,
                })
            })
            .collect();
        let agents: Vec<_> = state
            .sessions
            .iter()
            .filter_map(|session| {
                if self.omit_null_agents_in_snapshot && session.agent.is_none() {
                    return None;
                }
                Some(json!({
                    "terminal_id": session.terminal_id,
                    "pane_id": session.pane_id,
                    "agent": session.agent,
                    "agent_status": session.status,
                    "state_change_seq": session.seq,
                    "completion_seq": session.completion_seq,
                }))
            })
            .collect();
        json!({
            "result": {
                "snapshot": {
                    "workspaces": workspaces,
                    "panes": panes,
                    "agents": agents,
                }
            }
        })
    }

    pub(super) fn gh_command(&self, words: &[&str]) -> Result<Value, RunError> {
        match words {
            ["pr", "view", ..] => {
                let mut state = self.state.borrow_mut();
                let head = state
                    .pr_head_responses
                    .pop_front()
                    .unwrap_or_else(|| state.pr_head.clone());
                Ok(json!({
                    "headRefOid": head,
                    "headRefName": "issue-1-workflow",
                    "number": 7,
                    "title": "Fix work",
                    "body": "PR body",
                    "url": format!("https://github.com/{REPO}/pull/7"),
                    "baseRefName": "main",
                    "author": {"login": "work-bot"},
                }))
            }
            ["api", ..] => {
                let mut state = self.state.borrow_mut();
                let key = state
                    .check_keys
                    .pop_front()
                    .unwrap_or_else(|| Some("test".to_owned()));
                Ok(json!({
                    "name": key,
                    "head_sha": SHA,
                    "status": "completed",
                    "conclusion": "failure",
                    "output": {"summary": "test failed: assertion mismatch"},
                }))
            }
            ["pr", "list", ..] => Ok(json!([])),
            ["issue", "view", number, ..] => {
                let repo = flag_value(words, "--repo").unwrap_or(&self.default_repo);
                let (title, body) = if self.use_cwd_worktrees {
                    (
                        format!("Task {number}"),
                        format!("Body for {repo}#{number}"),
                    )
                } else {
                    (
                        format!("Implement issue {number}"),
                        format!("Neutral task body for issue {number}"),
                    )
                };
                Ok(json!({
                    "number": number.parse::<u64>().unwrap_or(1),
                    "title": title,
                    "body": body,
                    "url": format!("https://github.com/{repo}/issues/{number}"),
                }))
            }
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected gh fixture command {words:?}"),
            }),
        }
    }

    pub(super) fn dispatch_text_command(
        &self,
        program: &str,
        words: &[&str],
    ) -> Result<String, RunError> {
        match (program, words) {
            ("git", ["-C", path, "branch", "--show-current"]) => {
                let state = self.state.borrow();
                let branch = state
                    .sessions
                    .iter()
                    .find(|session| session.checkout_path == *path)
                    .map_or_else(|| "main".to_owned(), |session| session.branch.clone());
                Ok(branch)
            }
            (
                "git",
                [
                    "-C",
                    checkout,
                    "config",
                    "--local",
                    "--get",
                    "remote.origin.url",
                ],
            ) => {
                if self.repo_by_checkout.is_empty() {
                    return Ok(format!("git@github.com:{}.git", self.default_repo));
                }
                let repo = self
                    .repo_by_checkout
                    .get(*checkout)
                    .cloned()
                    .or_else(|| {
                        self.state
                            .borrow()
                            .sessions
                            .iter()
                            .find(|session| session.checkout_path == *checkout)
                            .map(|session| session.repo.clone())
                    })
                    .ok_or_else(|| RunError::WakeupDispatch {
                        message: format!("unknown checkout {checkout}"),
                    })?;
                Ok(format!("git@github.com:{repo}.git"))
            }
            ("git", ["-C", checkout, "worktree", "list", "--porcelain", "-z"]) => {
                let path = if self.repo_by_checkout.is_empty() {
                    "/tmp/checkout"
                } else {
                    *checkout
                };
                Ok(format!(
                    "worktree {path}\0HEAD {SHA}\0branch refs/heads/main\0\0"
                ))
            }
            ("git", ["-C", _, "rev-parse", "--verify", "HEAD^{commit}"]) => {
                Ok(self.state.borrow().local_head.clone())
            }
            ("git", ["-C", _, "cat-file", "-e", _] | ["-C", _, "status", "--porcelain"]) => {
                Ok(String::new())
            }
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected multi-agent text command {program} {words:?}"),
            }),
        }
    }
}

impl HerdrSource for MultiAgentCommands {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        let state = self.state.borrow();
        let agents: Vec<_> = state
            .sessions
            .iter()
            .filter_map(|session| {
                let agent = session.agent.as_deref()?;
                let number = session
                    .branch
                    .strip_prefix("issue-")
                    .and_then(|rest| rest.strip_suffix("-workflow"))?;
                Some(json!({
                    "terminal_id": session.terminal_id,
                    "workspace_id": session.workspace_id,
                    "tab_id": format!("tab-{}", session.workspace_id),
                    "pane_id": session.pane_id,
                    "agent": agent,
                    "status": session.status,
                    "focused": false,
                    "revision": 1,
                    "state_change_seq": session.seq,
                    "completion_seq": session.completion_seq,
                    "issue_key": format!("{}#{number}", session.repo),
                    "repository": session.repo,
                }))
            })
            .collect();
        let working = agents
            .iter()
            .filter(|agent| agent.get("status") == Some(&json!("working")))
            .count();
        let idle = if self.use_cwd_worktrees {
            0
        } else {
            agents
                .iter()
                .filter(|agent| agent.get("status") == Some(&json!("idle")))
                .count()
        };
        let active_issue_sessions: Vec<_> = agents
            .iter()
            .filter(|agent| agent.get("status") == Some(&json!("working")))
            .filter_map(|agent| agent.get("issue_key").and_then(Value::as_str))
            .map(ToOwned::to_owned)
            .collect();
        serde_json::from_value(json!({
            "schema_version": 1,
            "herdr_version": "0.9.5",
            "protocol": 22,
            "counters": {
                "workspaces": state.sessions.len(),
                "tabs": state.sessions.len(),
                "panes": state.sessions.len(),
                "agents": agents.len(),
                "idle": idle,
                "working": working,
                "blocked": 0,
                "done": 0,
                "unknown": 0,
            },
            "agents": agents,
            "active_issue_sessions": active_issue_sessions,
        }))
        .map_err(HerdrError::InvalidJson)
    }
}
