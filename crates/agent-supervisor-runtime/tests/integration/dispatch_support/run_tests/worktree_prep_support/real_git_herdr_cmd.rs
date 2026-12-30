use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use agent_supervisor_process::command::{SystemJsonCommandRunner, TextCommandRunner};
use agent_supervisor_runtime::run::{RunError, dispatch::DispatchCommand};
use serde_json::{Value, json};

use super::{git_helpers::run_git, real_git_herdr::RealGitHerdr};
use crate::dispatch::dispatch_support::builders::flag_value;

impl RealGitHerdr {
    fn create_worktree_cmd(&self, words: &[&str]) -> Result<Value, RunError> {
        let cwd =
            Path::new(
                flag_value(words, "--cwd").ok_or_else(|| RunError::WakeupDispatch {
                    message: "missing --cwd".to_owned(),
                })?,
            );
        let branch = flag_value(words, "--branch").ok_or_else(|| RunError::WakeupDispatch {
            message: "missing --branch".to_owned(),
        })?;
        let base = flag_value(words, "--base");
        if let Some((target_branch, message)) =
            self.state.borrow().create_collision_for_branch.clone()
            && target_branch == branch
        {
            return Err(RunError::WakeupDispatch { message });
        }
        let wt_path = self.state.borrow().worktrees_dir.join(branch);
        if let Some(parent) = wt_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let wt_str = wt_path.to_string_lossy().into_owned();
        if fs::symlink_metadata(&wt_path).is_ok() {
            return Err(RunError::WakeupDispatch {
                message: format!("worktree_create_failed: fatal: '{wt_str}' already exists"),
            });
        }
        let mut git_args = vec!["worktree", "add", "-b", branch, &wt_str];
        if let Some(base_ref) = base {
            git_args.push(base_ref);
        }
        run_git(cwd, &git_args).map_err(|err| RunError::WakeupDispatch {
            message: format!("worktree_create_failed: {err}"),
        })?;
        let ws = self.alloc_workspace(wt_path);
        Ok(json!({
            "result": {
                "type": "worktree_created",
                "workspace": {"workspace_id": ws.workspace_id},
                "root_pane": {"pane_id": ws.pane_id},
                "already_open": false
            }
        }))
    }

    fn open_worktree_cmd(&self, words: &[&str]) -> Result<Value, RunError> {
        let cwd =
            Path::new(
                flag_value(words, "--cwd").ok_or_else(|| RunError::WakeupDispatch {
                    message: "missing --cwd".to_owned(),
                })?,
            );
        let path = if let Some(explicit) = flag_value(words, "--path") {
            PathBuf::from(explicit)
        } else {
            let branch = flag_value(words, "--branch").ok_or_else(|| RunError::WakeupDispatch {
                message: "missing --branch".to_owned(),
            })?;
            if let Some((target_branch, forced)) =
                self.state.borrow().forced_open_path_for_branch.clone()
                && target_branch == branch
            {
                forced
            } else {
                let listing =
                    run_git(cwd, &["worktree", "list", "--porcelain", "-z"]).map_err(|err| {
                        RunError::WakeupDispatch {
                            message: err.to_string(),
                        }
                    })?;
                let expected = format!("branch refs/heads/{branch}");
                listing
                    .split("\0\0")
                    .filter(|entry| !entry.is_empty())
                    .find_map(|entry| {
                        let mut fields = entry.split('\0');
                        let p = fields.next()?.strip_prefix("worktree ")?;
                        fields.any(|f| f == expected).then(|| PathBuf::from(p))
                    })
                    .ok_or_else(|| RunError::WakeupDispatch {
                        message: format!("no worktree found for branch {branch}"),
                    })?
            }
        };
        let ws = self.alloc_workspace(path);
        Ok(json!({
            "result": {
                "type": "worktree_opened",
                "workspace": {"workspace_id": ws.workspace_id},
                "root_pane": {"pane_id": ws.pane_id},
                "already_open": false
            }
        }))
    }
}

impl DispatchCommand for RealGitHerdr {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        match (program, words.as_slice()) {
            ("herdr", ["api", "snapshot"]) => Ok(self.snapshot_json()),
            ("herdr", ["worktree", "create", ..]) => self.create_worktree_cmd(&words),
            ("herdr", ["worktree", "open", ..]) => self.open_worktree_cmd(&words),
            ("herdr", ["workspace", "close", workspace_id]) => {
                self.state
                    .borrow_mut()
                    .workspaces
                    .retain(|ws| ws.workspace_id != *workspace_id);
                Ok(json!({"result": {"type": "ok"}}))
            }
            ("herdr", ["worktree", "remove", "--workspace", workspace_id]) => {
                let mut st = self.state.borrow_mut();
                if let Some((target_branch, message)) = st.remove_error_for_branch.clone()
                    && st.workspaces.iter().any(|ws| {
                        ws.workspace_id == *workspace_id
                            && ws.checkout_path.file_name().and_then(|name| name.to_str())
                                == Some(target_branch.as_str())
                    })
                {
                    return Err(RunError::WakeupDispatch { message });
                }
                st.workspaces.retain(|ws| ws.workspace_id != *workspace_id);
                Ok(json!({
                    "result": {
                        "type": "worktree_removed",
                        "workspace_id": workspace_id,
                        "forced": false
                    }
                }))
            }
            ("herdr", ["agent", "start", ..]) => {
                let pane_id =
                    flag_value(&words, "--pane").ok_or_else(|| RunError::WakeupDispatch {
                        message: "missing --pane".to_owned(),
                    })?;
                let kind = flag_value(&words, "--kind").unwrap_or("codex");
                let mut st = self.state.borrow_mut();
                let start_error = st.start_error_for_branch.clone();
                let ws = st
                    .workspaces
                    .iter_mut()
                    .find(|ws| ws.pane_id == pane_id)
                    .ok_or_else(|| RunError::WakeupDispatch {
                        message: format!("unknown pane {pane_id}"),
                    })?;
                if let Some((target_branch, message)) = start_error
                    && ws.checkout_path.file_name().and_then(|name| name.to_str())
                        == Some(target_branch.as_str())
                {
                    return Err(RunError::WakeupDispatch { message });
                }
                ws.agent = Some(kind.to_owned());
                Ok(json!({"result": {}}))
            }
            ("herdr", ["agent", "prompt", pane_id, ..]) => {
                let mut st = self.state.borrow_mut();
                let prompt_error = st.prompt_error_for_branch.clone();
                let ws = st
                    .workspaces
                    .iter_mut()
                    .find(|ws| ws.pane_id == *pane_id)
                    .ok_or_else(|| RunError::WakeupDispatch {
                        message: format!("unknown pane {pane_id}"),
                    })?;
                if let Some((target_branch, message)) = prompt_error
                    && ws.checkout_path.file_name().and_then(|name| name.to_str())
                        == Some(target_branch.as_str())
                {
                    return Err(RunError::WakeupDispatch { message });
                }
                ws.seq += 1;
                "working".clone_into(&mut ws.status);
                Ok(json!({"result": {}}))
            }
            ("gh", _) => self.run_gh(&words),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected command {program} {words:?}"),
            }),
        }
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        if program == "git"
            && args.get(2).map(String::as_str) == Some("worktree")
            && args.get(3).map(String::as_str) == Some("list")
        {
            let mut st = self.state.borrow_mut();
            if st.force_worktree_list_error_count > 0 {
                st.force_worktree_list_error_count -= 1;
                return Err(RunError::WakeupDispatch {
                    message: "simulated worktree list error".to_owned(),
                });
            }
        }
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
