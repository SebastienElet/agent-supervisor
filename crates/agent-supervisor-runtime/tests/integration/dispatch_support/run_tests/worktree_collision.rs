#[path = "worktree_collision/collision_cases.rs"]
mod collision_cases;
#[path = "worktree_collision/reevaluation.rs"]
mod reevaluation;
#[path = "worktree_collision/review_and_updater.rs"]
mod review_and_updater;

use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    time::Duration,
};

use agent_supervisor_process::command::{SystemJsonCommandRunner, TextCommandRunner};
use agent_supervisor_runtime::run::dispatch::DispatchCommand;
use serde_json::{Value, json};

use super::{
    dispatch_support::{
        SHA, WORK,
        builders::flag_value,
        harness::{dispatcher_with, run_pass_at},
        minute_ts,
    },
    worktree_prep_support::{
        SimUpdater, dispatch_config_with_checkout, init_repo, pass_options, run_git,
        setup_self_update_fixture,
    },
    *,
};

struct RealGitHerdrCommands {
    calls: RefCell<Vec<(String, Vec<String>)>>,
    create_error: String,
    opened_path: RefCell<Option<PathBuf>>,
    has_agent: Cell<bool>,
    seq: Cell<u64>,
    status: RefCell<String>,
    agent: RefCell<String>,
}

impl RealGitHerdrCommands {
    fn new(create_error: String) -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            create_error,
            opened_path: RefCell::new(None),
            has_agent: Cell::new(false),
            seq: Cell::new(1),
            status: RefCell::new("idle".to_owned()),
            agent: RefCell::new("codex".to_owned()),
        }
    }

    fn herdr_worktree_open_calls(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|(program, args)| {
                program == "herdr"
                    && args.first().map(String::as_str) == Some("worktree")
                    && args.get(1).map(String::as_str) == Some("open")
            })
            .count()
    }
}

impl DispatchCommand for RealGitHerdrCommands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        match (program, words.as_slice()) {
            ("herdr", ["api", "snapshot"]) => {
                let Some(path) = self.opened_path.borrow().clone() else {
                    return Ok(json!({
                        "result": {"snapshot": {"workspaces": [], "panes": [], "agents": []}}
                    }));
                };
                let agent_value = if self.has_agent.get() {
                    json!(*self.agent.borrow())
                } else {
                    Value::Null
                };
                Ok(json!({
                    "result": {
                        "snapshot": {
                            "workspaces": [{
                                "workspace_id": "w1",
                                "worktree": {"checkout_path": path.to_string_lossy()}
                            }],
                            "panes": [{
                                "workspace_id": "w1",
                                "terminal_id": "term-1",
                                "pane_id": "pane-1"
                            }],
                            "agents": [{
                                "terminal_id": "term-1",
                                "pane_id": "pane-1",
                                "agent": agent_value,
                                "agent_status": *self.status.borrow(),
                                "state_change_seq": self.seq.get(),
                                "completion_seq": Value::Null
                            }]
                        }
                    }
                }))
            }
            ("herdr", ["worktree", "create", ..]) => Err(RunError::WakeupDispatch {
                message: self.create_error.clone(),
            }),
            ("herdr", ["worktree", "open", ..]) => {
                let path = flag_value(&words, "--path")
                    .map(PathBuf::from)
                    .ok_or_else(|| RunError::WakeupDispatch {
                        message: "expected --path on worktree open".to_owned(),
                    })?;
                *self.opened_path.borrow_mut() = Some(path);
                Ok(json!({
                    "result": {
                        "type": "worktree_opened",
                        "workspace": {"workspace_id": "w1"},
                        "root_pane": {"pane_id": "pane-1"},
                        "already_open": false
                    }
                }))
            }
            ("herdr", ["agent", "start", ..]) => {
                self.has_agent.set(true);
                if let Some(kind) = flag_value(&words, "--kind") {
                    kind.clone_into(&mut self.agent.borrow_mut());
                }
                Ok(json!({"result": {}}))
            }
            ("herdr", ["agent", "prompt", "pane-1", ..]) => {
                self.seq.set(self.seq.get() + 1);
                "working".clone_into(&mut self.status.borrow_mut());
                Ok(json!({"result": {}}))
            }
            ("gh", ["issue", "view", ..]) => Ok(json!({
                "number": 1,
                "title": "Implement result",
                "body": "Neutral task body",
                "url": "https://github.com/acme-corp/service/issues/1"
            })),
            ("gh", ["pr", "list", ..]) => Ok(json!([])),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected command {program} {words:?}"),
            }),
        }
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        if program == "git" {
            return SystemJsonCommandRunner {
                timeout: Duration::from_secs(10),
            }
            .run_text(program, args)
            .map_err(|message| RunError::WakeupDispatch { message });
        }
        Err(RunError::WakeupDispatch {
            message: format!("unexpected text command {program} {args:?}"),
        })
    }
}
