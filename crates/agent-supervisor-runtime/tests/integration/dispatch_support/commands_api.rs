use agent_supervisor_process::herdr::{AgentSnapshot, HerdrError, HerdrSnapshot};
use agent_supervisor_runtime::run::{HerdrSource, RunError};
use serde_json::{Value, json};

use super::{Commands, REPO, WORK};

impl Commands {
    pub(super) fn pull_request(&self, words: &[&str]) -> Value {
        let head = self
            .pr_head_responses
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| self.pr_head.borrow().clone());
        let (destination, author) = if words
            .last()
            .is_some_and(|fields| fields.contains("baseRefName"))
        {
            self.pr_targets
                .borrow_mut()
                .pop_front()
                .unwrap_or((Some("main"), Some("work-bot")))
        } else {
            (None, None)
        };
        json!({"headRefOid":head,"headRefName":"issue-1-workflow","number":7,"title":"Implement result","body":"Neutral PR body","url":"https://github.com/acme-corp/service/pull/7","baseRefName":destination,"author":{"login":author}})
    }

    fn github_merge_queue_response(&self) -> Result<Value, RunError> {
        if let Some(next) = self.merge_queue_responses.borrow_mut().pop_front() {
            return next.map_err(|message| RunError::WakeupDispatch { message });
        }
        Ok(json!({
            "data": {
                "repository": {
                    "nameWithOwner": REPO,
                    "pullRequest": {
                        "state": "OPEN",
                        "isDraft": false,
                        "headRefOid": *self.pr_head.borrow(),
                        "baseRefName": "develop",
                        "author": { "login": "contributor" },
                        "isMergeQueueEnabled": false,
                        "isInMergeQueue": false,
                        "latestOpinionatedReviews": {
                            "pageInfo": { "hasNextPage": false },
                            "nodes": []
                        }
                    }
                }
            }
        }))
    }

    pub(super) fn github_api_response(&self, words: &[&str]) -> Result<Value, RunError> {
        match words {
            [
                "api",
                "--hostname",
                "github.com",
                path,
                "--paginate",
                "--slurp",
            ] if path.contains("/reviews?") => self
                .review_lookup
                .borrow()
                .clone()
                .map_err(|message| RunError::WakeupDispatch { message }),
            [
                "api",
                "--hostname",
                "github.com",
                path,
                "--paginate",
                "--slurp",
            ] if path.contains("/comments?") => Ok(json!([[]])),
            ["api", "--hostname", "github.com", "graphql", ..]
                if words.iter().any(|arg| arg.contains("isMergeQueueEnabled")) =>
            {
                self.github_merge_queue_response()
            }
            ["api", "--hostname", "github.com", "graphql", ..] => {
                if let Some(next) = self.reviewer_recheck_responses.borrow_mut().pop_front() {
                    return next.map_err(|message| RunError::WakeupDispatch { message });
                }
                Ok(json!({
                    "data": {
                        "repository": {
                            "nameWithOwner": REPO,
                            "pullRequest": {
                                "headRefOid": *self.pr_head.borrow(),
                                "baseRefName": "develop",
                                "state": "OPEN",
                                "isDraft": false,
                                "author": { "login": "contributor" },
                                "reviewRequests": {
                                    "pageInfo": { "hasNextPage": false },
                                    "nodes": [
                                        {
                                            "requestedReviewer": {
                                                "__typename": "User",
                                                "login": "work-bot",
                                                "databaseId": 1001
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }
                }))
            }
            [
                "api",
                "--hostname",
                "github.com",
                path,
                "--method",
                "DELETE",
                "-f",
                _,
            ] if path.ends_with("/requested_reviewers") => self
                .withdrawal_response
                .borrow()
                .clone()
                .map_err(|message| RunError::WakeupDispatch { message }),
            ["api", _] => {
                let key = self
                    .check_keys
                    .borrow_mut()
                    .pop_front()
                    .unwrap_or(Some("test"));
                Ok(
                    json!({"name":key,"head_sha":*self.check_head.borrow(),"status":"completed","conclusion":"failure","details_url":*self.check_details_url.borrow(),"output":{"summary":*self.evidence.borrow()}}),
                )
            }
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected GitHub API fixture command {words:?}"),
            }),
        }
    }

    pub(super) fn dispatch_text_command(
        &self,
        program: &str,
        words: &[&str],
    ) -> Result<String, RunError> {
        match (program, words) {
            ("git", ["-C", _, "branch", "--show-current"]) => Ok(self
                .branch_responses
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| "issue-1-workflow".to_owned())),
            ("git", ["-C", _, "config", "--local", "--get", "remote.origin.url"]) => Ok(self
                .origin_responses
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| "git@github.com:acme-corp/service.git".to_owned())),
            ("git", ["-C", _, "worktree", "list", "--porcelain", "-z"]) => {
                Ok(self.worktrees.clone())
            }
            ("git", ["-C", _, "rev-parse", "--verify", "HEAD^{commit}"]) => self
                .local_head
                .borrow()
                .clone()
                .map_err(|message| RunError::WakeupDispatch { message }),
            ("git", ["-C", _, "merge-base", "--is-ancestor", ancestor, descendant]) => {
                if ancestor == descendant
                    || self
                        .ancestor_pairs
                        .borrow()
                        .iter()
                        .any(|(anc, desc)| anc == ancestor && desc == descendant)
                {
                    Ok(String::new())
                } else {
                    Err(RunError::WakeupDispatch {
                        message: "not an ancestor".to_owned(),
                    })
                }
            }
            ("git", ["-C", _, "cat-file", "-e", _] | ["-C", _, "status", "--porcelain"]) => {
                Ok(String::new())
            }
            ("gh", ["run", "view", "--repo", _, "--job", _, "--log-failed"]) => self
                .failed_job_logs
                .borrow()
                .clone()
                .unwrap_or_else(|| {
                    Err(format!(
                        "unexpected fixture text command {program} {words:?}"
                    ))
                })
                .map_err(|message| RunError::WakeupDispatch { message }),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected fixture text command {program} {words:?}"),
            }),
        }
    }
}

impl HerdrSource for Commands {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        let present = self.exists.get() && self.has_agent.get();
        let status = self.status.borrow();
        let agents = if present {
            vec![
                json!({"terminal_id":"term-1","workspace_id":"w1","tab_id":"tab-1","pane_id":"pane-1","agent":*self.agent.borrow(),"status":*status,"focused":false,"revision":1,"state_change_seq":self.seq.get(),"completion_seq":self.completion.get(),"issue_key":WORK,"repository":REPO}),
            ]
        } else {
            vec![]
        };
        let active = present && matches!(status.as_str(), "working" | "blocked" | "unknown");
        serde_json::from_value(json!({
            "schema_version":1,"herdr_version":"0.9.5","protocol":22,
            "counters":{
                "workspaces":usize::from(present),"tabs":usize::from(present),
                "panes":usize::from(present),"agents":usize::from(present),
                "idle":usize::from(present && *status == "idle"),
                "working":usize::from(present && *status == "working"),
                "blocked":usize::from(present && *status == "blocked"),
                "done":usize::from(present && *status == "done"),
                "unknown":usize::from(present && *status == "unknown")
            },
            "agents":agents,
            "active_issue_sessions":if active {vec![WORK]} else {vec![]}
        }))
        .map_err(HerdrError::InvalidJson)
    }

    fn read_recent_agent_output(&self, _: &AgentSnapshot) -> Option<String> {
        self.pane_output.get().map(str::to_owned)
    }
}
