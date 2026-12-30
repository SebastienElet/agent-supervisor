use std::{cell::RefCell, path::PathBuf};

use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot};
use agent_supervisor_runtime::run::{HerdrSource, RunError};
use serde_json::{Value, json};

use crate::dispatch::dispatch_support::REPO;

#[derive(Clone)]
pub(in super::super) struct SimWorkspace {
    pub workspace_id: String,
    pub terminal_id: String,
    pub pane_id: String,
    pub checkout_path: PathBuf,
    pub agent: Option<String>,
    pub status: String,
    pub seq: u64,
    pub completion_seq: Option<u64>,
    pub issue_key: Option<String>,
}

pub(in super::super) struct RealGitHerdrState {
    pub workspaces: Vec<SimWorkspace>,
    pub next_id: usize,
    pub worktrees_dir: PathBuf,
    pub pr_number: u64,
    pub pr_branch: String,
    pub pr_head: String,
    pub pr_author: String,
    pub check_head: String,
    pub forced_open_path_for_branch: Option<(String, PathBuf)>,
    pub create_collision_for_branch: Option<(String, String)>,
    pub start_error_for_branch: Option<(String, String)>,
    pub prompt_error_for_branch: Option<(String, String)>,
    pub remove_error_for_branch: Option<(String, String)>,
    pub force_worktree_list_error_count: usize,
}

pub(in super::super) struct RealGitHerdr {
    pub calls: RefCell<Vec<(String, Vec<String>)>>,
    pub state: RefCell<RealGitHerdrState>,
}

impl RealGitHerdr {
    pub(in super::super) fn new(worktrees_dir: PathBuf, pr_branch: &str, pr_head: &str) -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            state: RefCell::new(RealGitHerdrState {
                workspaces: Vec::new(),
                next_id: 1,
                worktrees_dir,
                pr_number: 7,
                pr_branch: pr_branch.to_owned(),
                pr_head: pr_head.to_owned(),
                pr_author: "work-bot".to_owned(),
                check_head: pr_head.to_owned(),
                forced_open_path_for_branch: None,
                create_collision_for_branch: None,
                start_error_for_branch: None,
                prompt_error_for_branch: None,
                remove_error_for_branch: None,
                force_worktree_list_error_count: 0,
            }),
        }
    }

    pub(in super::super) fn count_calls(&self, program: &str, prefix: &[&str]) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|(p, args)| {
                p == program
                    && args.len() >= prefix.len()
                    && args
                        .iter()
                        .zip(prefix.iter())
                        .all(|(arg, expected)| arg == expected)
            })
            .count()
    }

    pub(in super::super) fn call_index(
        &self,
        program: &str,
        predicate: impl Fn(&[String]) -> bool,
    ) -> Option<usize> {
        self.calls
            .borrow()
            .iter()
            .position(|(p, args)| p == program && predicate(args))
    }

    pub(in super::super) fn workspace_entry(
        workspace_id: &str,
        checkout_path: PathBuf,
        agent: Option<&str>,
        status: &str,
    ) -> SimWorkspace {
        SimWorkspace {
            workspace_id: workspace_id.to_owned(),
            terminal_id: format!("term-{workspace_id}"),
            pane_id: format!("pane-{workspace_id}"),
            checkout_path,
            agent: agent.map(str::to_owned),
            status: status.to_owned(),
            seq: 1,
            completion_seq: None,
            issue_key: None,
        }
    }

    pub(super) fn alloc_workspace(&self, checkout_path: PathBuf) -> SimWorkspace {
        let mut st = self.state.borrow_mut();
        let id = st.next_id;
        st.next_id += 1;
        let ws = SimWorkspace {
            workspace_id: format!("w{id}"),
            terminal_id: format!("term-{id}"),
            pane_id: format!("pane-{id}"),
            checkout_path,
            agent: None,
            status: "idle".to_owned(),
            seq: 1,
            completion_seq: None,
            issue_key: None,
        };
        st.workspaces.push(ws.clone());
        ws
    }

    pub(super) fn snapshot_json(&self) -> Value {
        let st = self.state.borrow();
        let workspaces: Vec<Value> = st
            .workspaces
            .iter()
            .map(|ws| {
                json!({
                    "workspace_id": ws.workspace_id,
                    "worktree": {"checkout_path": ws.checkout_path.to_string_lossy()}
                })
            })
            .collect();
        let panes: Vec<Value> = st
            .workspaces
            .iter()
            .map(|ws| {
                json!({
                    "workspace_id": ws.workspace_id,
                    "terminal_id": ws.terminal_id,
                    "pane_id": ws.pane_id
                })
            })
            .collect();
        let agents: Vec<Value> = st
            .workspaces
            .iter()
            .map(|ws| {
                json!({
                    "terminal_id": ws.terminal_id,
                    "pane_id": ws.pane_id,
                    "agent": ws.agent,
                    "agent_status": ws.status,
                    "state_change_seq": ws.seq,
                    "completion_seq": ws.completion_seq
                })
            })
            .collect();
        json!({
            "result": {
                "snapshot": {
                    "workspaces": workspaces,
                    "panes": panes,
                    "agents": agents
                }
            }
        })
    }

    pub(super) fn run_gh(&self, words: &[&str]) -> Result<Value, RunError> {
        match words {
            [
                "api",
                "--hostname",
                "github.com",
                path,
                "--paginate",
                "--slurp",
            ] if path.contains("/reviews?") || path.contains("/comments?") => Ok(json!([[]])),
            ["api", _] => {
                let st = self.state.borrow();
                Ok(json!({
                    "name": "test",
                    "head_sha": st.check_head,
                    "status": "completed",
                    "conclusion": "failure",
                    "details_url": Value::Null,
                    "output": {"summary": "test failed: assertion mismatch"}
                }))
            }
            ["pr", "list", ..] => Ok(json!([])),
            ["pr", "view", ..] => {
                let st = self.state.borrow();
                Ok(json!({
                    "headRefOid": st.pr_head,
                    "headRefName": st.pr_branch,
                    "number": st.pr_number,
                    "title": "PR title",
                    "body": "PR body",
                    "url": format!("https://github.com/{REPO}/pull/{}", st.pr_number),
                    "baseRefName": "main",
                    "author": {"login": st.pr_author}
                }))
            }
            ["issue", "view", number, ..] => {
                let num: u64 = number.parse().unwrap_or(1);
                Ok(json!({
                    "number": num,
                    "title": format!("Issue #{num}"),
                    "body": format!("Body for #{num}"),
                    "url": format!("https://github.com/{REPO}/issues/{num}")
                }))
            }
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected gh command {words:?}"),
            }),
        }
    }
}

impl HerdrSource for RealGitHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        let st = self.state.borrow();
        let mut agents = Vec::new();
        let mut active_issue_sessions = Vec::new();
        let mut idle = 0usize;
        let mut working = 0usize;
        let mut done = 0usize;
        for ws in &st.workspaces {
            let Some(agent) = ws.agent.as_deref() else {
                continue;
            };
            match ws.status.as_str() {
                "working" => {
                    working += 1;
                    if let Some(key) = &ws.issue_key {
                        active_issue_sessions.push(key.clone());
                    }
                }
                "done" => done += 1,
                _ => idle += 1,
            }
            agents.push(json!({
                "terminal_id": ws.terminal_id,
                "workspace_id": ws.workspace_id,
                "tab_id": format!("tab-{}", ws.workspace_id),
                "pane_id": ws.pane_id,
                "agent": agent,
                "status": ws.status,
                "focused": false,
                "revision": 1,
                "state_change_seq": ws.seq,
                "completion_seq": ws.completion_seq,
                "issue_key": ws.issue_key,
                "repository": REPO,
            }));
        }
        serde_json::from_value(json!({
            "schema_version": 1,
            "herdr_version": "0.9.5",
            "protocol": 22,
            "counters": {
                "workspaces": st.workspaces.len(),
                "tabs": st.workspaces.len(),
                "panes": st.workspaces.len(),
                "agents": agents.len(),
                "idle": idle,
                "working": working,
                "blocked": 0,
                "done": done,
                "unknown": 0
            },
            "agents": agents,
            "active_issue_sessions": active_issue_sessions
        }))
        .map_err(HerdrError::InvalidJson)
    }
}
