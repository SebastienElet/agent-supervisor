use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
};

use agent_supervisor_runtime::run::{RunError, dispatch::DispatchCommand};
use serde_json::{Value, json};

use super::{REPO, SHA, builders::flag_value};

pub(crate) struct MultiSession {
    pub workspace_id: String,
    pub terminal_id: String,
    pub pane_id: String,
    pub repo: String,
    pub branch: String,
    pub checkout_path: String,
    pub agent: Option<String>,
    pub status: String,
    pub seq: u64,
    pub completion_seq: Option<u64>,
}

pub(crate) struct MultiAgentState {
    pub next_id: usize,
    pub sessions: Vec<MultiSession>,
    pub fail_start_for_branch: Option<String>,
    pub prompts: Vec<(String, String)>,
    pub local_head: String,
    pub pr_head: String,
    pub pr_head_responses: VecDeque<String>,
    pub check_keys: VecDeque<Option<String>>,
}

impl Default for MultiAgentState {
    fn default() -> Self {
        Self {
            next_id: 0,
            sessions: Vec::new(),
            fail_start_for_branch: None,
            prompts: Vec::new(),
            local_head: SHA.to_owned(),
            pr_head: SHA.to_owned(),
            pr_head_responses: VecDeque::new(),
            check_keys: VecDeque::new(),
        }
    }
}

pub(crate) struct MultiAgentCommands {
    pub calls: RefCell<Vec<(String, Vec<String>)>>,
    pub state: RefCell<MultiAgentState>,
    pub repo_by_checkout: BTreeMap<String, String>,
    pub default_checkout: String,
    pub default_repo: String,
    pub use_cwd_worktrees: bool,
    pub omit_null_agents_in_snapshot: bool,
}

impl Default for MultiAgentCommands {
    fn default() -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            state: RefCell::new(MultiAgentState::default()),
            repo_by_checkout: BTreeMap::new(),
            default_checkout: "/tmp/acme-corp/service".to_owned(),
            default_repo: REPO.to_owned(),
            use_cwd_worktrees: false,
            omit_null_agents_in_snapshot: false,
        }
    }
}

impl MultiAgentCommands {
    pub(crate) fn with_idle_issue_one() -> Self {
        let commands = Self {
            omit_null_agents_in_snapshot: true,
            ..Self::default()
        };
        let mut state = commands.state.borrow_mut();
        state.sessions.push(MultiSession {
            workspace_id: "w1".to_owned(),
            terminal_id: "term-1".to_owned(),
            pane_id: "pane-1".to_owned(),
            repo: REPO.to_owned(),
            branch: "issue-1-workflow".to_owned(),
            checkout_path: "/tmp/acme-corp/service/issue-1-workflow".to_owned(),
            agent: Some("codex".to_owned()),
            status: "idle".to_owned(),
            seq: 1,
            completion_seq: None,
        });
        state.next_id = 1;
        drop(state);
        commands
    }

    pub(crate) fn with_checkouts(mappings: &[(&str, &str)], default_checkout: &str) -> Self {
        let default_repo = mappings
            .first()
            .map_or_else(|| REPO.to_owned(), |(_, repo)| (*repo).to_owned());
        Self {
            repo_by_checkout: mappings
                .iter()
                .map(|(checkout, repo)| ((*checkout).to_owned(), (*repo).to_owned()))
                .collect(),
            default_checkout: default_checkout.to_owned(),
            default_repo,
            use_cwd_worktrees: true,
            ..Self::default()
        }
    }

    pub(crate) fn prompts(&self) -> Vec<(String, String)> {
        self.state.borrow().prompts.clone()
    }

    pub(crate) fn prompt_count(&self) -> usize {
        self.count_herdr_subcmd("prompt", None)
    }

    pub(crate) fn prompts_for_pane(&self, pane_id: &str) -> usize {
        self.count_herdr_subcmd("prompt", Some(pane_id))
    }

    pub(crate) fn start_count(&self) -> usize {
        self.count_herdr_subcmd("start", None)
    }

    fn count_herdr_subcmd(&self, subcmd: &str, pane_id: Option<&str>) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|(program, args)| {
                program == "herdr"
                    && args.get(1).is_some_and(|arg| arg == subcmd)
                    && pane_id.is_none_or(|pane| args.get(2).is_some_and(|arg| arg == pane))
            })
            .count()
    }

    fn create_worktree(&self, words: &[&str]) -> Result<Value, RunError> {
        let branch = match flag_value(words, "--branch") {
            Some(branch) => branch,
            None if self.use_cwd_worktrees => "issue-1-workflow",
            None => {
                return Err(RunError::WakeupDispatch {
                    message: "missing --branch".to_owned(),
                });
            }
        };
        let cwd = flag_value(words, "--cwd").unwrap_or(self.default_checkout.as_str());
        let repo = self
            .repo_by_checkout
            .get(cwd)
            .cloned()
            .unwrap_or_else(|| self.default_repo.clone());
        let checkout_path = if self.use_cwd_worktrees {
            format!("{cwd}/.worktrees/{branch}")
        } else {
            format!("{}/{branch}", self.default_checkout)
        };
        let mut state = self.state.borrow_mut();
        state.next_id += 1;
        let id = state.next_id;
        let workspace_id = format!("w{id}");
        let pane_id = format!("pane-{id}");
        state.sessions.push(MultiSession {
            workspace_id: workspace_id.clone(),
            terminal_id: format!("term-{id}"),
            pane_id: pane_id.clone(),
            repo,
            branch: branch.to_owned(),
            checkout_path,
            agent: None,
            status: "idle".to_owned(),
            seq: 1,
            completion_seq: None,
        });
        Ok(json!({
            "result": {
                "type": "worktree_created",
                "workspace": {"workspace_id": workspace_id},
                "root_pane": {"pane_id": pane_id},
            }
        }))
    }

    fn start_agent(&self, words: &[&str]) -> Result<Value, RunError> {
        let pane = flag_value(words, "--pane")
            .or_else(|| words.get(2).copied().filter(|word| !word.starts_with('-')))
            .ok_or_else(|| RunError::WakeupDispatch {
                message: "missing --pane".to_owned(),
            })?;
        let kind = flag_value(words, "--kind").unwrap_or("codex");
        let mut state = self.state.borrow_mut();
        let fail_branch = state.fail_start_for_branch.clone();
        let Some(session) = state
            .sessions
            .iter_mut()
            .find(|session| session.pane_id == pane)
        else {
            if self.use_cwd_worktrees {
                return Ok(json!({"result": {}}));
            }
            return Err(RunError::WakeupDispatch {
                message: format!("unknown pane {pane}"),
            });
        };
        if fail_branch.as_deref() == Some(session.branch.as_str()) {
            return Err(RunError::WakeupDispatch {
                message: format!("simulated start failure for {}", session.branch),
            });
        }
        session.agent = Some(kind.to_owned());
        Ok(json!({"result": {}}))
    }

    fn prompt_agent(&self, pane_id: &str, prompt: Option<&str>) -> Result<Value, RunError> {
        let mut state = self.state.borrow_mut();
        let repo = match state
            .sessions
            .iter_mut()
            .find(|session| session.pane_id == pane_id)
        {
            Some(session) => {
                session.seq += 1;
                "working".clone_into(&mut session.status);
                session.repo.clone()
            }
            None if self.use_cwd_worktrees => String::new(),
            None => {
                return Err(RunError::WakeupDispatch {
                    message: format!("unknown pane {pane_id}"),
                });
            }
        };
        if let Some(prompt) = prompt {
            state.prompts.push((repo, prompt.to_owned()));
        }
        Ok(json!({"result": {}}))
    }
}

impl DispatchCommand for MultiAgentCommands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        let words: Vec<_> = args.iter().map(String::as_str).collect();
        match (program, words.as_slice()) {
            ("herdr", ["api", "snapshot"]) => Ok(self.snapshot_json()),
            ("herdr", ["worktree", "create" | "open", ..]) => self.create_worktree(&words),
            ("herdr", ["worktree", "remove", "--workspace", workspace_id]) => {
                self.state
                    .borrow_mut()
                    .sessions
                    .retain(|session| session.workspace_id != *workspace_id);
                Ok(json!({
                    "result": {
                        "type": "worktree_removed",
                        "workspace_id": workspace_id,
                        "forced": false,
                    }
                }))
            }
            ("herdr", ["workspace", "close", workspace_id]) => {
                self.state
                    .borrow_mut()
                    .sessions
                    .retain(|session| session.workspace_id != *workspace_id);
                Ok(json!({"result": {"type": "ok"}}))
            }
            ("herdr", ["agent", "start", ..]) => self.start_agent(&words),
            ("herdr", ["agent", "prompt", pane_id, rest @ ..]) => {
                self.prompt_agent(pane_id, rest.first().copied())
            }
            ("gh", _) => self.gh_command(&words),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected multi-agent fixture command {program} {words:?}"),
            }),
        }
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        let words: Vec<_> = args.iter().map(String::as_str).collect();
        self.dispatch_text_command(program, &words)
    }
}
