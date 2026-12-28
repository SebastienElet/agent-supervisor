use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};

use agent_supervisor_domain::{AdapterId, AdapterResult, RepositoryId};
use agent_supervisor_process::{
    command::{CommandOutput, SystemJsonCommandRunner, TextCommandRunner},
    herdr::{HerdrError, HerdrSnapshot},
};
use agent_supervisor_runtime::{
    run::{
        BlockedConfig, HerdrSource, RunError, RunPassOptions,
        dispatch::{DispatchCommand, DispatchConfig},
    },
    self_update::{SelfUpdateRunConfig, SelfUpdateRunner},
};
use agent_supervisor_store::store::{RunLockAcquisition, StateStore};
use serde_json::{Value, json};

use crate::dispatch::dispatch_support::{Harness, REPO};

pub(super) fn run_git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    let output = command
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-C"])
        .arg(dir)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

pub(super) struct BareRemoteRepo {
    pub local: PathBuf,
    pub pusher: PathBuf,
}

pub(super) fn init_bare_remote_and_clone(
    root: &Path,
    remote_url: &str,
) -> Result<BareRemoteRepo, Box<dyn std::error::Error>> {
    let bare = root.join("remote.git");
    fs::create_dir_all(&bare)?;
    run_git(&bare, &["init", "--bare", "-b", "main"])?;

    let pusher = root.join("pusher");
    fs::create_dir_all(&pusher)?;
    run_git(&pusher, &["init", "-b", "main"])?;
    run_git(&pusher, &["config", "user.name", "Test User"])?;
    run_git(&pusher, &["config", "user.email", "test@example.com"])?;
    run_git(
        &pusher,
        &["remote", "add", "origin", &bare.to_string_lossy()],
    )?;
    fs::write(pusher.join("README.md"), "base\n")?;
    run_git(&pusher, &["add", "README.md"])?;
    run_git(&pusher, &["commit", "-m", "initial"])?;
    run_git(&pusher, &["push", "-u", "origin", "main"])?;

    let local = root.join("local");
    run_git(
        root,
        &["clone", &bare.to_string_lossy(), &local.to_string_lossy()],
    )?;
    run_git(&local, &["config", "user.name", "Test User"])?;
    run_git(&local, &["config", "user.email", "test@example.com"])?;
    run_git(&local, &["remote", "set-url", "origin", remote_url])?;
    run_git(
        &local,
        &[
            "config",
            "--local",
            &format!("url.{}.insteadOf", bare.to_string_lossy()),
            remote_url,
        ],
    )?;

    Ok(BareRemoteRepo { local, pusher })
}

pub(super) fn commit_file(
    repo: &Path,
    file: &str,
    content: &str,
    message: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    fs::write(repo.join(file), content)?;
    run_git(repo, &["add", file])?;
    run_git(repo, &["commit", "-m", message])?;
    run_git(repo, &["rev-parse", "HEAD"])
}

pub(super) fn dispatch_config_with_checkout(
    h: &Harness,
    checkout: PathBuf,
) -> Result<DispatchConfig, Box<dyn std::error::Error>> {
    let mut config = h.config()?;
    config
        .repositories
        .get_mut(&RepositoryId::parse(REPO)?)
        .ok_or("repo config")?
        .checkout = checkout;
    Ok(config)
}

#[derive(Clone)]
pub(super) struct SimWorkspace {
    pub workspace_id: String,
    pub terminal_id: String,
    pub pane_id: String,
    pub checkout_path: PathBuf,
    pub agent: Option<String>,
    pub status: String,
    pub seq: u64,
    pub issue_key: Option<String>,
}

pub(super) struct RealGitHerdrState {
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
    pub force_worktree_list_error_count: usize,
}

pub(super) struct RealGitHerdr {
    pub calls: RefCell<Vec<(String, Vec<String>)>>,
    pub state: RefCell<RealGitHerdrState>,
}

impl RealGitHerdr {
    pub(super) fn new(worktrees_dir: PathBuf, pr_branch: &str, pr_head: &str) -> Self {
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
                force_worktree_list_error_count: 0,
            }),
        }
    }

    pub(super) fn count_calls(&self, program: &str, prefix: &[&str]) -> usize {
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

    pub(super) fn call_index(
        &self,
        program: &str,
        predicate: impl Fn(&[String]) -> bool,
    ) -> Option<usize> {
        self.calls
            .borrow()
            .iter()
            .position(|(p, args)| p == program && predicate(args))
    }

    fn alloc_workspace(&self, checkout_path: PathBuf) -> SimWorkspace {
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
            issue_key: None,
        };
        st.workspaces.push(ws.clone());
        ws
    }
}

impl HerdrSource for RealGitHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        let st = self.state.borrow();
        let mut agents = Vec::new();
        let mut active_issue_sessions = Vec::new();
        let mut idle = 0usize;
        let mut working = 0usize;
        for ws in &st.workspaces {
            let Some(agent) = ws.agent.as_deref() else {
                continue;
            };
            if ws.status == "working" {
                working += 1;
                if let Some(key) = &ws.issue_key {
                    active_issue_sessions.push(key.clone());
                }
            } else {
                idle += 1;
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
                "completion_seq": Value::Null,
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
                "done": 0,
                "unknown": 0
            },
            "agents": agents,
            "active_issue_sessions": active_issue_sessions
        }))
        .map_err(HerdrError::InvalidJson)
    }
}

fn arg_after<'a>(words: &[&'a str], flag: &str) -> Option<&'a str> {
    words.windows(2).find_map(|pair| match pair {
        [key, value] if *key == flag => Some(*value),
        _ => None,
    })
}

impl RealGitHerdr {
    fn snapshot_json(&self) -> Value {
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
                    "completion_seq": Value::Null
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

    fn create_worktree_cmd(&self, words: &[&str]) -> Result<Value, RunError> {
        let cwd = Path::new(
            arg_after(words, "--cwd").ok_or_else(|| RunError::WakeupDispatch {
                message: "missing --cwd".to_owned(),
            })?,
        );
        let branch = arg_after(words, "--branch").ok_or_else(|| RunError::WakeupDispatch {
            message: "missing --branch".to_owned(),
        })?;
        let base = arg_after(words, "--base");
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
        let cwd = Path::new(
            arg_after(words, "--cwd").ok_or_else(|| RunError::WakeupDispatch {
                message: "missing --cwd".to_owned(),
            })?,
        );
        let path = if let Some(explicit) = arg_after(words, "--path") {
            PathBuf::from(explicit)
        } else {
            let branch = arg_after(words, "--branch").ok_or_else(|| RunError::WakeupDispatch {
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

    fn run_gh(&self, words: &[&str]) -> Result<Value, RunError> {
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
                self.state
                    .borrow_mut()
                    .workspaces
                    .retain(|ws| ws.workspace_id != *workspace_id);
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
                    arg_after(&words, "--pane").ok_or_else(|| RunError::WakeupDispatch {
                        message: "missing --pane".to_owned(),
                    })?;
                let kind = arg_after(&words, "--kind").unwrap_or("codex");
                let mut st = self.state.borrow_mut();
                let ws = st
                    .workspaces
                    .iter_mut()
                    .find(|ws| ws.pane_id == pane_id)
                    .ok_or_else(|| RunError::WakeupDispatch {
                        message: format!("unknown pane {pane_id}"),
                    })?;
                ws.agent = Some(kind.to_owned());
                Ok(json!({"result": {}}))
            }
            ("herdr", ["agent", "prompt", pane_id, ..]) => {
                let mut st = self.state.borrow_mut();
                let ws = st
                    .workspaces
                    .iter_mut()
                    .find(|ws| ws.pane_id == *pane_id)
                    .ok_or_else(|| RunError::WakeupDispatch {
                        message: format!("unknown pane {pane_id}"),
                    })?;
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

pub(super) fn github_adapter_with_issues_and_prs(
    h: &Harness,
    issues: Value,
    prs: Value,
) -> Result<AdapterResult, Box<dyn std::error::Error>> {
    let mut adapter_value =
        serde_json::to_value(h.state.adapter(AdapterId::Github).ok_or("adapter")?)?;
    *adapter_value.get_mut("tickets").ok_or("tickets")? = issues;
    *adapter_value.get_mut("pull_requests").ok_or("prs")? = prs;
    Ok(serde_json::from_value(adapter_value)?)
}

pub(super) fn issue_json(h: &Harness, number: u64) -> Result<Value, Box<dyn std::error::Error>> {
    let adapter = h.state.adapter(AdapterId::Github).ok_or("adapter")?;
    let mut ticket = serde_json::to_value(adapter.tickets().first().ok_or("template ticket")?)?;
    *ticket.get_mut("id").ok_or("id")? = json!(format!("issue-{number}"));
    *ticket.get_mut("key").ok_or("key")? = json!(format!("{REPO}#{number}"));
    *ticket.get_mut("title").ok_or("title")? = json!(format!("Ticket #{number}"));
    Ok(ticket)
}

pub(super) struct SimUpdater {
    pub store: StateStore,
    pub observed_run_lock_busy: AtomicBool,
    pub observed_update_lock_busy: AtomicBool,
    pub build_calls: AtomicUsize,
}

impl SelfUpdateRunner for SimUpdater {
    fn git(&self, root: &Path, args: &[&str]) -> Result<CommandOutput, String> {
        let mut command = Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                command.env_remove(key);
            }
        }
        let output = command
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["-C"])
            .arg(root)
            .args(args)
            .output()
            .map_err(|err| err.to_string())?;
        Ok(CommandOutput {
            exit_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    fn build_release(&self, root: &Path) -> Result<CommandOutput, String> {
        self.build_calls.fetch_add(1, Ordering::SeqCst);
        if matches!(
            self.store.try_acquire_run_lock(),
            Ok(RunLockAcquisition::Busy)
        ) {
            self.observed_run_lock_busy.store(true, Ordering::SeqCst);
        }
        if matches!(
            agent_supervisor_runtime::self_update::try_acquire_lock(self.store.paths()),
            Ok(agent_supervisor_runtime::self_update::SelfUpdateLockAcquisition::Busy)
        ) {
            self.observed_update_lock_busy.store(true, Ordering::SeqCst);
        }
        let binary = root.join("target/release/agent-supervisor");
        if let Some(parent) = binary.parent() {
            fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        fs::write(&binary, "#!/bin/sh\necho 'agent-supervisor 2.0.0-sim'\n")
            .map_err(|err| err.to_string())?;
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }

    fn verify_binary(&self, _binary: &Path) -> Result<(), String> {
        Ok(())
    }
}

pub(super) fn setup_self_update_fixture(
    root: &Path,
) -> Result<(SelfUpdateRunConfig, String), Box<dyn std::error::Error>> {
    let remote = root.join("su-remote.git");
    fs::create_dir_all(&remote)?;
    run_git(&remote, &["init", "--bare", "-b", "main"])?;
    let checkout = root.join("su-checkout");
    fs::create_dir_all(&checkout)?;
    run_git(&checkout, &["init", "-b", "main"])?;
    run_git(&checkout, &["config", "user.name", "Test User"])?;
    run_git(&checkout, &["config", "user.email", "test@example.com"])?;
    run_git(
        &checkout,
        &["remote", "add", "origin", &remote.to_string_lossy()],
    )?;
    commit_file(&checkout, "README.md", "v1\n", "v1")?;
    run_git(&checkout, &["push", "-u", "origin", "main"])?;

    let pusher = root.join("su-pusher");
    run_git(
        root,
        &[
            "clone",
            &remote.to_string_lossy(),
            &pusher.to_string_lossy(),
        ],
    )?;
    run_git(&pusher, &["config", "user.name", "Test User"])?;
    run_git(&pusher, &["config", "user.email", "test@example.com"])?;
    let after_head = commit_file(&pusher, "README.md", "v2\n", "v2")?;
    run_git(&pusher, &["push", "origin", "main"])?;

    let installed = root.join("installed-bin");
    fs::write(&installed, "#!/bin/sh\necho 'agent-supervisor 1.0.0'\n")?;
    Ok((
        SelfUpdateRunConfig {
            checkout: Some(checkout),
            current_exe: Some(installed),
            git_timeout: Duration::from_secs(10),
            build_timeout: Duration::from_secs(10),
        },
        after_head,
    ))
}

pub(super) fn pass_options<'a>(
    planning: &'a agent_supervisor_runtime::plan::PlanPolicy,
    wakeup: &'a agent_supervisor_planning::wakeup::WakeupPolicy,
    self_update: Option<&'a SelfUpdateRunConfig>,
) -> RunPassOptions<'a> {
    RunPassOptions {
        planning,
        cleanup: None,
        self_update,
        policy: wakeup,
        blocked_config: BlockedConfig::default(),
        blocked_scope: None,
        budget_policy: None,
    }
}
