use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    fs,
    io::Write as _,
    path::PathBuf,
};

use agent_supervisor_runtime::run::{RunError, dispatch::DispatchCommand};
use serde_json::{Value, json};

use super::{SHA, builders::flag_value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaudeTranscriptMode {
    Confirmed,
    PastedSkipSlash,
    UnknownCommand,
    SilentMissing,
}

pub(crate) struct Commands {
    pub pane_output: Cell<Option<&'static str>>,
    pub calls: RefCell<Vec<(String, Vec<String>)>>,
    pub detached_calls: RefCell<Vec<(String, Vec<String>)>>,
    pub exists: Cell<bool>,
    pub has_agent: Cell<bool>,
    pub reject_start: Cell<bool>,
    pub blocked_start: Cell<bool>,
    pub start_errors: RefCell<VecDeque<String>>,
    pub extra_live_agent_names: RefCell<Vec<String>>,
    pub creation: Value,
    pub create_rejection: Option<String>,
    pub worktrees: String,
    pub removal: Result<Value, &'static str>,
    pub status: RefCell<String>,
    pub agent: RefCell<String>,
    pub seq: Cell<u64>,
    pub completion: Cell<Option<u64>>,
    pub start_effective: Cell<bool>,
    pub disconnect: Cell<bool>,
    pub check_head: RefCell<String>,
    pub check_keys: RefCell<VecDeque<Option<&'static str>>>,
    pub pr_targets: RefCell<VecDeque<(Option<&'static str>, Option<&'static str>)>>,
    pub pr_list_response: RefCell<Value>,
    pub pr_head: RefCell<String>,
    pub review_lookup: RefCell<Result<Value, String>>,
    pub merge_queue_responses: RefCell<VecDeque<Result<Value, String>>>,
    pub reviewer_recheck_responses: RefCell<VecDeque<Result<Value, String>>>,
    pub withdrawal_response: RefCell<Result<Value, String>>,
    pub bkt_responses: RefCell<VecDeque<Result<Value, String>>>,
    pub pr_head_responses: RefCell<VecDeque<String>>,
    pub local_head: RefCell<Result<String, String>>,
    pub ancestor_pairs: RefCell<Vec<(String, String)>>,
    pub checkout_path: RefCell<Option<String>>,
    pub snapshot_responses: RefCell<VecDeque<Result<Value, String>>>,
    pub branch_responses: RefCell<VecDeque<String>>,
    pub origin_responses: RefCell<VecDeque<String>>,
    pub evidence: RefCell<String>,
    pub check_details_url: RefCell<Option<String>>,
    pub failed_job_logs: RefCell<Option<Result<String, String>>>,
    pub claude_transcript_dir: RefCell<Option<PathBuf>>,
    pub claude_transcript_mode: Cell<ClaudeTranscriptMode>,
    pub claude_session_id: RefCell<Option<String>>,
}

impl Default for Commands {
    fn default() -> Self {
        Self {
            pane_output: Cell::new(None),
            calls: RefCell::new(vec![]),
            detached_calls: RefCell::new(vec![]),
            exists: Cell::new(true),
            has_agent: Cell::new(true),
            reject_start: Cell::new(false),
            blocked_start: Cell::new(false),
            start_errors: RefCell::new(VecDeque::new()),
            extra_live_agent_names: RefCell::new(Vec::new()),
            create_rejection: None,
            creation: json!({"result":{"type":"worktree_created","workspace":{"workspace_id":"w1"},"root_pane":{"pane_id":"pane-1"}}}),
            worktrees: "worktree /tmp/checkout\0HEAD abc\0branch refs/heads/main\0\0".to_owned(),
            removal: Ok(
                json!({"result":{"type":"worktree_removed","workspace_id":"w1","forced":false}}),
            ),
            status: RefCell::new("idle".to_owned()),
            agent: RefCell::new("codex".to_owned()),
            seq: Cell::new(1),
            completion: Cell::new(None),
            start_effective: Cell::new(true),
            disconnect: Cell::new(false),
            check_head: RefCell::new(SHA.to_owned()),
            check_keys: RefCell::new(VecDeque::new()),
            pr_targets: RefCell::new(VecDeque::new()),
            pr_list_response: RefCell::new(json!([])),
            review_lookup: RefCell::new(Ok(json!([[]]))),
            merge_queue_responses: RefCell::new(VecDeque::new()),
            reviewer_recheck_responses: RefCell::new(VecDeque::new()),
            withdrawal_response: RefCell::new(Ok(json!({"requested_reviewers": []}))),
            bkt_responses: RefCell::new(VecDeque::new()),
            pr_head: RefCell::new(SHA.to_owned()),
            pr_head_responses: RefCell::new(VecDeque::new()),
            local_head: RefCell::new(Ok(SHA.to_owned())),
            ancestor_pairs: RefCell::new(Vec::new()),
            checkout_path: RefCell::new(Some("/tmp/acme-corp/service".to_owned())),
            snapshot_responses: RefCell::new(VecDeque::new()),
            branch_responses: RefCell::new(VecDeque::new()),
            origin_responses: RefCell::new(VecDeque::new()),
            evidence: RefCell::new("test failed: assertion mismatch".to_owned()),
            check_details_url: RefCell::new(None),
            failed_job_logs: RefCell::new(None),
            claude_transcript_dir: RefCell::new(None),
            claude_transcript_mode: Cell::new(ClaudeTranscriptMode::Confirmed),
            claude_session_id: RefCell::new(None),
        }
    }
}

impl Commands {
    pub(crate) fn prompt_count(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"))
            .count()
    }

    pub(crate) fn start_count(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|(_, args)| args.get(1).is_some_and(|arg| arg == "start"))
            .count()
    }

    pub(crate) fn last_prompt(&self) -> Option<String> {
        self.calls
            .borrow()
            .iter()
            .rev()
            .find(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"))
            .and_then(|(_, args)| args.get(3))
            .cloned()
    }

    fn herdr_snapshot(&self) -> Result<Value, RunError> {
        if let Some(next) = self.snapshot_responses.borrow_mut().pop_front() {
            return next.map_err(|message| RunError::WakeupDispatch { message });
        }
        let agent_val = if self.has_agent.get() {
            json!(*self.agent.borrow())
        } else {
            Value::Null
        };
        let session = json!({"terminal_id":"term-1","pane_id":"pane-1","agent":agent_val,"agent_status":*self.status.borrow(),"state_change_seq":self.seq.get(),"completion_seq":self.completion.get()});
        let workspace = self.checkout_path.borrow().as_deref().map_or_else(
            || json!({"workspace_id":"w1"}),
            |path| json!({"workspace_id":"w1","worktree":{"checkout_path":path}}),
        );
        let (workspaces, panes, mut agents) = if self.exists.get() {
            (
                json!([workspace]),
                json!([{"workspace_id":"w1","terminal_id":"term-1","pane_id":"pane-1"}]),
                vec![session],
            )
        } else {
            (json!([]), json!([]), vec![])
        };
        for (idx, name) in self.extra_live_agent_names.borrow().iter().enumerate() {
            agents.push(json!({
                "name": name,
                "terminal_id": format!("other-term-{idx}"),
                "pane_id": format!("other-pane-{idx}"),
                "agent": "codex",
                "agent_status": "working",
                "state_change_seq": 1,
                "completion_seq": null
            }));
        }
        Ok(json!({"result":{"snapshot":{"workspaces":workspaces,"panes":panes,"agents":agents}}}))
    }

    fn handle_agent_start(&self, words: &[&str]) -> Result<Value, RunError> {
        if let Some(message) = self.start_errors.borrow_mut().pop_front() {
            return Err(RunError::WakeupDispatch { message });
        }
        if self.reject_start.get() {
            return Err(RunError::WakeupDispatch {
                message: "start rejected".into(),
            });
        }
        self.has_agent.set(true);
        if self.blocked_start.get() {
            "blocked".clone_into(&mut self.status.borrow_mut());
        }
        if let Some(kind) = flag_value(words, "--kind") {
            kind.clone_into(&mut self.agent.borrow_mut());
        }
        if let Some(session_id) = flag_value(words, "--session-id") {
            *self.claude_session_id.borrow_mut() = Some(session_id.to_owned());
        }
        Ok(json!({"result":{}}))
    }

    fn record_claude_transcript(&self, prompt: Option<&str>) {
        let Some(config_dir) = self.claude_transcript_dir.borrow().clone() else {
            return;
        };
        let Some(session_id) = self.claude_session_id.borrow().clone() else {
            return;
        };
        let project_dir = config_dir.join("projects").join("-tmp-acme-corp-service");
        let _ = fs::create_dir_all(&project_dir);
        let transcript = project_dir.join(format!("{session_id}.jsonl"));
        let line = match self.claude_transcript_mode.get() {
            ClaudeTranscriptMode::Confirmed => {
                let text = prompt.unwrap_or_default();
                let first_token = text.split_whitespace().next().unwrap_or_default();
                if !text.contains('\n') && first_token.starts_with('/') {
                    let skill = first_token.trim_start_matches('/');
                    let args = text.strip_prefix(first_token).unwrap_or_default().trim();
                    json!({
                        "type": "user",
                        "message": {
                            "content": format!("<command-message>{skill}</command-message>\n<command-name>/{skill}</command-name>\n<command-args>{args}</command-args>")
                        }
                    })
                    .to_string()
                } else {
                    json!({
                        "type": "user",
                        "queueSkipSlashCommands": true,
                        "message": {
                            "content": format!("<pasted_content id=\"1\">{text}</pasted_content>")
                        }
                    })
                    .to_string()
                }
            }
            ClaudeTranscriptMode::PastedSkipSlash => json!({
                "type": "user",
                "queueSkipSlashCommands": true,
                "message": {
                    "content": format!("<pasted_content id=\"1\">{}</pasted_content>", prompt.unwrap_or_default())
                }
            })
            .to_string(),
            ClaudeTranscriptMode::UnknownCommand => json!({
                "type": "system",
                "subtype": "informational",
                "content": "Unknown command: /pr-fix"
            })
            .to_string(),
            ClaudeTranscriptMode::SilentMissing => return,
        };
        if let Ok(mut file) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&transcript)
        {
            let _ = writeln!(file, "{line}");
        }
    }

    fn handle_agent_prompt(&self, prompt: Option<&str>) -> Result<Value, RunError> {
        if self.start_effective.get() {
            self.seq.set(self.seq.get() + 1);
            "working".clone_into(&mut self.status.borrow_mut());
            self.record_claude_transcript(prompt);
        }
        if self.disconnect.get() {
            Err(RunError::WakeupDispatch {
                message: "fixture timeout".to_owned(),
            })
        } else {
            Ok(json!({"result":{}}))
        }
    }
}

impl DispatchCommand for Commands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        let words = args.iter().map(String::as_str).collect::<Vec<_>>();
        match (program, words.as_slice()) {
            ("herdr", ["api", "snapshot"]) => self.herdr_snapshot(),
            ("herdr", ["worktree", "create", ..]) if self.create_rejection.is_some() => {
                Err(RunError::WakeupDispatch {
                    message: self.create_rejection.clone().unwrap_or_default(),
                })
            }
            ("herdr", ["worktree", "create" | "open", ..]) => {
                self.exists.set(true);
                Ok(self.creation.clone())
            }
            ("herdr", ["worktree", "remove", "--workspace", "w1"]) => {
                let result = self
                    .removal
                    .clone()
                    .map_err(|message| RunError::WakeupDispatch {
                        message: message.into(),
                    })?;
                self.exists.set(false);
                Ok(result)
            }
            ("herdr", ["workspace", "close", "w1"]) => {
                self.exists.set(false);
                Ok(json!({"result":{"type":"ok"}}))
            }
            ("herdr", ["agent", "start", ..]) => self.handle_agent_start(&words),
            ("herdr", ["agent", "prompt", "pane-1", rest @ ..]) => {
                self.handle_agent_prompt(rest.first().copied())
            }
            ("herdr", ["agent", "send-keys", ..]) => Ok(json!({"result":{"type":"ok"}})),
            ("gh", ["api", ..]) => self.github_api_response(&words),
            ("bkt", ["api", ..]) => self
                .bkt_responses
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| {
                    Err(format!(
                        "unexpected Bitbucket API fixture command {words:?}"
                    ))
                })
                .map_err(|message| RunError::WakeupDispatch { message }),
            ("gh", ["pr", "list", ..]) => Ok(self.pr_list_response.borrow().clone()),
            ("gh", ["pr", "view", ..]) => Ok(self.pull_request(&words)),
            ("gh", ["issue", "view", ..]) => Ok(
                json!({"number":1,"title":"Implement result","body":"Neutral task body","url":"https://github.com/acme-corp/service/issues/1"}),
            ),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected fixture command {program} {words:?}"),
            }),
        }
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        let words = args.iter().map(String::as_str).collect::<Vec<_>>();
        self.dispatch_text_command(program, &words)
    }

    fn spawn_detached(&self, program: &str, args: &[String]) -> Result<(), RunError> {
        self.detached_calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        Ok(())
    }
}
