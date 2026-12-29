use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
};

use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot};
use agent_supervisor_runtime::run::{HerdrSource, RunError, dispatch::DispatchCommand};
use serde_json::{Value, json};

use super::{
    DispatchFixtureCommands, FULL_SHA, PIPELINE_UUID, REPO, SECOND_STEP_UUID, SECRET_LOG_BODY,
    SECRET_TOKEN, STEP_UUID,
};

pub(super) struct StepLog406Commands {
    pub base: DispatchFixtureCommands,
    pub step_log_results: RefCell<BTreeMap<String, Result<String, String>>>,
    pub fail_step_metadata: Cell<bool>,
    pub fail_pr_head: Cell<bool>,
    pub current_head: RefCell<String>,
    pub second_step_name: RefCell<String>,
}

impl Default for StepLog406Commands {
    fn default() -> Self {
        let mut logs = BTreeMap::new();
        logs.insert(
            format!(
                "/repositories/{REPO}/pipelines/%7B11111111-2222-3333-4444-555555555555%7D/steps/%7Baaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee%7D/log"
            ),
            Err(format!(
                "bkt rejected operation: Error: 406 Not Acceptable\nAuthorization: Bearer {SECRET_TOKEN}\nAccept: application/json\n{SECRET_LOG_BODY}"
            )),
        );
        Self {
            base: DispatchFixtureCommands::default(),
            step_log_results: RefCell::new(logs),
            fail_step_metadata: Cell::new(false),
            fail_pr_head: Cell::new(false),
            current_head: RefCell::new(FULL_SHA.to_owned()),
            second_step_name: RefCell::new("Cargo check".to_owned()),
        }
    }
}

impl StepLog406Commands {
    pub(super) fn log_calls(&self) -> Vec<Vec<String>> {
        self.base
            .calls
            .borrow()
            .iter()
            .filter(|(program, args)| {
                program == "bkt" && args.get(1).is_some_and(|path| path.ends_with("/log"))
            })
            .map(|(_, args)| args.clone())
            .collect()
    }

    pub(super) fn clear_calls(&self) {
        self.base.calls.borrow_mut().clear();
    }

    pub(super) fn reset_session(&self) {
        self.clear_calls();
        self.base.exists.set(false);
        self.base.has_agent.set(false);
        "idle".clone_into(&mut self.base.status.borrow_mut());
    }
}

impl HerdrSource for StepLog406Commands {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        self.base.read_snapshot()
    }
}

impl DispatchCommand for StepLog406Commands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        if let ("bkt", ["api", path, ..]) = (program, words.as_slice()) {
            self.base
                .calls
                .borrow_mut()
                .push((program.to_owned(), args.to_vec()));
            if *path == format!("/repositories/{REPO}/pullrequests/42") {
                if self.fail_pr_head.get() {
                    return Err(RunError::WakeupDispatch {
                        message: "bkt rejected operation: Error: 503 Service Unavailable"
                            .to_owned(),
                    });
                }
                return Ok(json!({
                    "id": 42,
                    "title": "Fix billing pipeline",
                    "description": "Neutral Bitbucket PR body",
                    "links": {"html": {"href": format!("https://bitbucket.org/{REPO}/pull-requests/42")}},
                    "source": {
                        "commit": {"hash": *self.current_head.borrow()},
                        "branch": {"name": *self.base.branch.borrow()}
                    },
                    "destination": {
                        "branch": {"name": "main"},
                        "repository": {"full_name": REPO}
                    },
                    "author": {"uuid": "{work-bot}"}
                }));
            }
            if *path
                == format!(
                    "/repositories/{REPO}/pipelines/%7B11111111-2222-3333-4444-555555555555%7D"
                )
            {
                return Ok(json!({
                    "uuid": PIPELINE_UUID,
                    "target": {"commit": {"hash": *self.current_head.borrow()}},
                    "state": {"name": "COMPLETED", "result": {"name": "FAILED"}}
                }));
            }
            if path.contains("/steps/") {
                if self.fail_step_metadata.get() {
                    return Err(RunError::WakeupDispatch {
                        message: "bkt rejected operation: Error: 502 Bad Gateway".to_owned(),
                    });
                }
                let step_uuid = if path.contains("bbbbbbbb") {
                    SECOND_STEP_UUID
                } else {
                    STEP_UUID
                };
                return Ok(json!({
                    "uuid": step_uuid,
                    "name": *self.second_step_name.borrow(),
                    "state": {"name": "COMPLETED", "result": {"name": "FAILED"}}
                }));
            }
            return self.base.handle_bkt_json(path);
        }
        self.base.run(program, args)
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        if let ("bkt", ["api", path, ..]) = (program, words.as_slice())
            && path.ends_with("/log")
        {
            self.base
                .calls
                .borrow_mut()
                .push((program.to_owned(), args.to_vec()));
            let has_raw_accept = args.windows(2).any(|pair| {
                matches!(pair.first().map(String::as_str), Some("--header" | "-H"))
                    && pair.get(1).map(String::as_str) == Some("Accept: */*")
            });
            if !has_raw_accept {
                return Err(RunError::WakeupDispatch {
                    message: "bkt rejected operation: Error: 406 Not Acceptable".to_owned(),
                });
            }
            return match self.step_log_results.borrow().get(*path) {
                Some(Ok(body)) => Ok(body.clone()),
                Some(Err(err)) => Err(RunError::WakeupDispatch {
                    message: err.clone(),
                }),
                None => Err(RunError::WakeupDispatch {
                    message: format!("unexpected bkt log path: {path}"),
                }),
            };
        }
        if let ("git", ["-C", _, "rev-parse", "--verify", "HEAD^{commit}"]) =
            (program, words.as_slice())
        {
            self.base
                .calls
                .borrow_mut()
                .push((program.to_owned(), args.to_vec()));
            return Ok(self.current_head.borrow().clone());
        }
        self.base.run_text(program, args)
    }
}
