use std::{
    env,
    ffi::OsString,
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use agent_supervisor_config::{WorkflowConfig, resolve_secret_file_path};
use agent_supervisor_process::{
    command::execute_command,
    git::{GitRepositoryPort, SystemGitAdapter},
    herdr::HerdrSnapshotReader,
    route::{CodexbarRunner, Provider, SystemCodexbarRunner, route_with_runner},
};
use agent_supervisor_store::store::{RunMode, SqlitePragmas, StateStore};
use agent_supervisor_webhook::read_secret_file;
use serde_json::Value;

use super::{
    CodexbarHealth, DoctorProbe, GitCheckoutInfo, HerdrHealth, ProbeCommandOutput,
    has_git_ancestor, parse_remote_forge_repo, resolve_executable_in_path,
};
use crate::doctor::DEFAULT_DOCTOR_TIMEOUT;

static PROBE_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy)]
pub struct SystemProbe {
    timeout: Duration,
}

impl Default for SystemProbe {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_DOCTOR_TIMEOUT,
        }
    }
}

impl SystemProbe {
    #[must_use]
    pub const fn new(timeout: Duration) -> Self {
        let timeout = if timeout.is_zero() {
            DEFAULT_DOCTOR_TIMEOUT
        } else {
            timeout
        };
        Self { timeout }
    }
}

impl DoctorProbe for SystemProbe {
    fn timeout(&self) -> Duration {
        self.timeout
    }

    fn env_var_os(&self, key: &str) -> Option<OsString> {
        env::var_os(key)
    }

    fn resolve_executable(&self, name: &str) -> Option<PathBuf> {
        resolve_executable_in_path(name, env::var_os("PATH").as_deref())
    }

    fn path_exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn has_git_ancestor(&self, path: &Path) -> bool {
        has_git_ancestor(path)
    }

    fn read_to_string(&self, path: &Path) -> Result<String, String> {
        fs::read_to_string(path).map_err(|err| format!("cannot read {}: {err}", path.display()))
    }

    fn list_dir(&self, path: &Path) -> Result<Vec<PathBuf>, String> {
        let entries =
            fs::read_dir(path).map_err(|err| format!("cannot list {}: {err}", path.display()))?;
        let mut paths = Vec::new();
        for entry in entries {
            let entry =
                entry.map_err(|err| format!("cannot read entry in {}: {err}", path.display()))?;
            paths.push(entry.path());
        }
        paths.sort();
        Ok(paths)
    }

    fn run_command(
        &self,
        program: &Path,
        args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> Result<ProbeCommandOutput, String> {
        let mut command = Command::new(program);
        command.args(args);
        for &(key, value) in extra_env {
            command.env(key, value);
        }
        let output = execute_command(&mut command, self.timeout).map_err(|err| err.to_string())?;
        Ok(ProbeCommandOutput {
            exit_code: output.exit_code,
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }

    fn load_config_dir(&self, dir: &Path) -> Result<WorkflowConfig, String> {
        WorkflowConfig::load_dir_for_run(dir).map_err(|err| err.to_string())
    }

    fn load_config_file(&self, path: &Path) -> Result<WorkflowConfig, String> {
        WorkflowConfig::load_file(path).map_err(|err| err.to_string())
    }

    fn validate_secret_file(
        &self,
        secret_file: &Path,
        config_dir: &Path,
        worktrees: &[PathBuf],
    ) -> Result<(), String> {
        let resolved = resolve_secret_file_path(secret_file, config_dir, worktrees)
            .map_err(|err| err.to_string())?;
        let _secret = read_secret_file(&resolved).map_err(|err| err.to_string())?;
        Ok(())
    }

    fn check_state_dir(&self, state_root: &Path) -> Result<String, String> {
        verify_state_dir_writable_and_lockable(state_root)
    }

    fn inspect_sqlite(&self, state_root: &Path) -> Result<Option<SqlitePragmas>, String> {
        StateStore::new(state_root, RunMode::Live)
            .inspect_sqlite_pragmas()
            .map_err(|err| err.to_string())
    }

    fn probe_herdr_snapshot(&self, program: &Path) -> Result<HerdrHealth, String> {
        let reader = HerdrSnapshotReader::with_program(program)
            .with_timeout(self.timeout)
            .map_err(|err| err.to_string())?;
        let (snapshot, _) = reader
            .read_snapshot_with_worktrees()
            .map_err(|err| err.to_string())?;
        Ok(HerdrHealth {
            version: snapshot.herdr_version().as_str().to_owned(),
            protocol: snapshot.protocol().get(),
            workspaces: snapshot.counters().workspaces,
            agents: snapshot.counters().agents,
        })
    }

    fn probe_codexbar(
        &self,
        program: &Path,
        providers: &[Provider],
    ) -> Result<CodexbarHealth, String> {
        let runner = SystemCodexbarRunner::with_program(program).with_timeout(self.timeout);
        if providers.is_empty() {
            let decision = route_with_runner(&runner);
            let eligible = (decision.agent != agent_supervisor_domain::Agent::None)
                .then(|| decision.agent.as_str().to_owned());
            let detail = eligible.as_ref().map_or_else(
                || "codexbar reachable (no candidate currently eligible)".to_owned(),
                |agent| format!("codexbar reachable (eligible route: {agent})"),
            );
            return Ok(CodexbarHealth {
                detail,
                eligible_agent: eligible,
            });
        }
        let mut ok_providers = Vec::new();
        for &provider in providers {
            let output = runner
                .run_usage(provider)
                .map_err(|err| format!("codexbar usage for {provider} failed: {err}"))?;
            if output.exit_code != Some(0) {
                return Err(format!(
                    "codexbar usage for {provider} exited with {:?}",
                    output.exit_code
                ));
            }
            serde_json::from_str::<Value>(&output.stdout).map_err(|err| {
                format!("codexbar usage for {provider} returned invalid JSON: {err}")
            })?;
            ok_providers.push(provider.as_str());
        }
        Ok(CodexbarHealth {
            detail: format!("codexbar reachable ({})", ok_providers.join(", ")),
            eligible_agent: None,
        })
    }

    fn inspect_git_checkout(&self, path: &Path) -> Result<GitCheckoutInfo, String> {
        let top = self.run_command(
            Path::new("git"),
            &[
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "-C",
                &path.to_string_lossy(),
                "rev-parse",
                "--show-toplevel",
            ],
            &[("GIT_TERMINAL_PROMPT", "0")],
        )?;
        if top.exit_code != Some(0) {
            return Err(format!("{} is not a git repository", path.display()));
        }
        let root_str = top.stdout.trim();
        if root_str.is_empty() {
            return Err(format!(
                "git rev-parse returned empty root for {}",
                path.display()
            ));
        }
        let root = PathBuf::from(root_str);
        let git = SystemGitAdapter {
            timeout: self.timeout,
        };
        let origin_url = git.origin_url(&root).ok().map(|url| url.trim().to_owned());
        let (forge, repository) = origin_url
            .as_deref()
            .and_then(parse_remote_forge_repo)
            .map_or((None, None), |(forge, repo)| (Some(forge), Some(repo)));
        Ok(GitCheckoutInfo {
            root,
            origin_url,
            forge,
            repository,
        })
    }
}

fn verify_state_dir_writable_and_lockable(state_root: &Path) -> Result<String, String> {
    let (probe_dir, exists) = if state_root.exists() {
        if !state_root.is_dir() {
            return Err(format!(
                "{} exists but is not a directory",
                state_root.display()
            ));
        }
        (state_root.to_path_buf(), true)
    } else {
        let ancestor = state_root
            .ancestors()
            .find(|candidate| candidate.exists())
            .ok_or_else(|| {
                format!(
                    "no existing ancestor directory for {}",
                    state_root.display()
                )
            })?;
        if !ancestor.is_dir() {
            return Err(format!(
                "ancestor {} of {} is not a directory",
                ancestor.display(),
                state_root.display()
            ));
        }
        (ancestor.to_path_buf(), false)
    };

    let seq = PROBE_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe_path = probe_dir.join(format!(
        ".agent-supervisor-doctor-probe-{}-{seq}.lock",
        std::process::id()
    ));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&probe_path)
        .map_err(|err| format!("{} is not writable: {err}", probe_dir.display()))?;

    let lock_result = file.try_lock();
    let unlock_result = if lock_result.is_ok() {
        Some(file.unlock())
    } else {
        None
    };
    drop(file);
    let _ = fs::remove_file(&probe_path);

    if let Err(err) = lock_result {
        return Err(format!(
            "file locking failed in {}: {err}",
            probe_dir.display()
        ));
    }
    if let Some(Err(err)) = unlock_result {
        return Err(format!(
            "file unlocking failed in {}: {err}",
            probe_dir.display()
        ));
    }

    if exists {
        Ok(format!(
            "{} is writable and supports file locks",
            state_root.display()
        ))
    } else {
        Ok(format!(
            "{} does not exist yet (creatable in writable ancestor {} with file locks)",
            state_root.display(),
            probe_dir.display()
        ))
    }
}
