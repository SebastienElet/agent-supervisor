use std::cell::{Cell, RefCell};

use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot};
use agent_supervisor_runtime::run::{HerdrSource, RunError, dispatch::DispatchCommand};
use serde_json::{Value, json};

use super::{FULL_SHA, PIPELINE_UUID, REPO, SHORT_SHA, STEP_UUID};

pub(super) struct DispatchFixtureCommands {
    pub calls: RefCell<Vec<(String, Vec<String>)>>,
    pub origin: RefCell<String>,
    pub branch: RefCell<String>,
    pub exists: Cell<bool>,
    pub has_agent: Cell<bool>,
    pub status: RefCell<String>,
    pub seq: Cell<u64>,
    pub completion: Cell<Option<u64>>,
    pub pr_head: RefCell<String>,
    pub status_state: RefCell<String>,
    pub status_description: RefCell<String>,
    pub step_log: RefCell<String>,
    pub linear_error: Cell<bool>,
}

impl Default for DispatchFixtureCommands {
    fn default() -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            origin: RefCell::new("git@bitbucket.org:acme-corp/service.git".to_owned()),
            branch: RefCell::new("ACME-42-workflow".to_owned()),
            exists: Cell::new(false),
            has_agent: Cell::new(false),
            status: RefCell::new("idle".to_owned()),
            seq: Cell::new(1),
            completion: Cell::new(None),
            pr_head: RefCell::new(SHORT_SHA.to_owned()),
            status_state: RefCell::new("FAILED".to_owned()),
            status_description: RefCell::new("test failed: assertion mismatch".to_owned()),
            step_log: RefCell::new("error[E0308]: mismatched types\n".to_owned()),
            linear_error: Cell::new(false),
        }
    }
}

impl DispatchFixtureCommands {
    pub(super) fn last_prompt(&self) -> Option<String> {
        self.calls
            .borrow()
            .iter()
            .rev()
            .find_map(|(program, args)| {
                (program == "herdr" && args.get(1).is_some_and(|sub| sub == "prompt"))
                    .then(|| args.get(3).cloned())
                    .flatten()
            })
    }

    pub(super) fn handle_bkt_json(&self, path: &str) -> Result<Value, RunError> {
        match path {
            "/repositories/acme-corp/service/pullrequests/42/comments?pagelen=100"
            | "/repositories/acme-corp/service/commit/a1b2c3d4e5f60123456789abcdef0123456789ab/comments?pagelen=100" => {
                Ok(json!({"values": []}))
            }
            "/repositories/acme-corp/service/pullrequests/42" => Ok(json!({
                "id": 42,
                "title": "Fix billing pipeline",
                "description": "Neutral Bitbucket PR body",
                "links": {"html": {"href": "https://bitbucket.org/acme-corp/service/pull-requests/42"}},
                "source": {
                    "commit": {"hash": *self.pr_head.borrow()},
                    "branch": {"name": *self.branch.borrow()}
                },
                "destination": {
                    "branch": {"name": "main"},
                    "repository": {"full_name": "acme-corp/service"}
                },
                "author": {"uuid": "{work-bot}"}
            })),
            "/repositories/acme-corp/service/commit/a1b2c3d4e5f6" => Ok(json!({
                "hash": FULL_SHA
            })),
            "/repositories/acme-corp/service/commit/a1b2c3d4e5f60123456789abcdef0123456789ab/statuses?pagelen=100" => {
                Ok(json!({
                    "values": [{
                        "key": "tests:unit",
                        "state": *self.status_state.borrow(),
                        "name": "Unit tests",
                        "description": *self.status_description.borrow()
                    }]
                }))
            }
            "/repositories/acme-corp/service/pipelines/%7B11111111-2222-3333-4444-555555555555%7D" => {
                Ok(json!({
                    "uuid": PIPELINE_UUID,
                    "target": {"commit": {"hash": FULL_SHA}},
                    "state": {"name": "COMPLETED", "result": {"name": "FAILED"}}
                }))
            }
            "/repositories/acme-corp/service/pipelines/%7B11111111-2222-3333-4444-555555555555%7D/steps/%7Baaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee%7D" => {
                Ok(json!({
                    "uuid": STEP_UUID,
                    "name": "Cargo check",
                    "state": {"name": "COMPLETED", "result": {"name": "FAILED"}}
                }))
            }
            other => Err(RunError::WakeupDispatch {
                message: format!("unexpected bkt api path: {other}"),
            }),
        }
    }
}

impl HerdrSource for DispatchFixtureCommands {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        let present = self.exists.get() && self.has_agent.get();
        let status = self.status.borrow();
        let count = |expected: &str| usize::from(present && *status == expected);
        let agents = if present {
            vec![json!({
                "terminal_id": "term-1", "workspace_id": "w1", "tab_id": "tab-1",
                "pane_id": "pane-1", "agent": "codex", "status": *status,
                "focused": false, "revision": 1, "state_change_seq": self.seq.get(),
                "completion_seq": self.completion.get(), "issue_key": Value::Null,
                "repository": REPO
            })]
        } else {
            Vec::new()
        };
        serde_json::from_value(json!({
            "schema_version": 1, "herdr_version": "0.9.5", "protocol": 22,
            "counters": {
                "workspaces": usize::from(present), "tabs": usize::from(present),
                "panes": usize::from(present), "agents": usize::from(present),
                "idle": count("idle"), "working": count("working"),
                "blocked": count("blocked"), "done": count("done"), "unknown": count("unknown")
            },
            "agents": agents,
            "active_issue_sessions": []
        }))
        .map_err(HerdrError::InvalidJson)
    }
}

impl DispatchCommand for DispatchFixtureCommands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        match (program, words.as_slice()) {
            ("herdr", ["api", "snapshot"]) => {
                let present = self.exists.get();
                let session = json!({
                    "terminal_id": "term-1", "pane_id": "pane-1",
                    "agent": if self.has_agent.get() { json!("codex") } else { Value::Null },
                    "agent_status": *self.status.borrow(),
                    "state_change_seq": self.seq.get(), "completion_seq": self.completion.get(),
                });
                let snapshot = if present {
                    json!({
                        "workspaces": [{"workspace_id": "w1", "worktree": {"checkout_path": "/tmp/acme-corp/service"}}],
                        "panes": [{"workspace_id": "w1", "terminal_id": "term-1", "pane_id": "pane-1"}],
                        "agents": [session]
                    })
                } else {
                    json!({"workspaces": [], "panes": [], "agents": []})
                };
                Ok(json!({"result": {"snapshot": snapshot}}))
            }
            ("herdr", ["worktree", "create" | "open", ..]) => {
                self.exists.set(true);
                Ok(json!({
                    "result": {
                        "type": "worktree_created",
                        "workspace": {"workspace_id": "w1"},
                        "root_pane": {"pane_id": "pane-1"}
                    }
                }))
            }
            ("herdr", ["agent", "start", ..]) => {
                self.has_agent.set(true);
                Ok(json!({"result": {}}))
            }
            ("herdr", ["agent", "prompt", "pane-1", ..]) => {
                self.seq.set(self.seq.get() + 1);
                "working".clone_into(&mut self.status.borrow_mut());
                Ok(json!({"result": {}}))
            }
            ("bkt", ["api", path, ..]) => self.handle_bkt_json(path),
            ("gh", ["pr", "list", ..]) => Ok(json!([])),
            ("linear", ["api", ..]) => {
                if self.linear_error.get() {
                    return Ok(json!({"errors": [{"message": "forbidden"}]}));
                }
                Ok(json!({
                    "data": {
                        "issue": {
                            "identifier": "ACME-42",
                            "title": "Ship Bitbucket and Linear dispatch",
                            "description": "Implement direct workflow dispatch for ACME-42",
                            "url": "https://linear.app/acme/issue/ACME-42"
                        }
                    }
                }))
            }
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected fixture command {program} {words:?}"),
            }),
        }
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        match (program, words.as_slice()) {
            ("git", ["-C", _, "branch", "--show-current"]) => Ok(self.branch.borrow().clone()),
            ("git", ["-C", _, "config", "--local", "--get", "remote.origin.url"]) => {
                Ok(self.origin.borrow().clone())
            }
            ("git", ["-C", _, "worktree", "list", "--porcelain", "-z"]) => Ok(
                "worktree /tmp/acme-corp/service\0HEAD abc\0branch refs/heads/main\0\0".to_owned(),
            ),
            ("git", ["-C", _, "rev-parse", "--verify", "HEAD^{commit}"]) => Ok(FULL_SHA.to_owned()),
            ("git", ["-C", _, "cat-file", "-e", _] | ["-C", _, "status", "--porcelain"]) => {
                Ok(String::new())
            }
            ("bkt", ["api", path, ..])
                if *path
                    == "/repositories/acme-corp/service/pipelines/%7B11111111-2222-3333-4444-555555555555%7D/steps/%7Baaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee%7D/log" =>
            {
                Ok(self.step_log.borrow().clone())
            }
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected text command {program} {words:?}"),
            }),
        }
    }
}
