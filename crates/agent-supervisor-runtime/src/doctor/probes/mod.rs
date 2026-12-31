mod system;

use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use agent_supervisor_config::{WorkflowConfig, WorkflowForge};
use agent_supervisor_process::{
    git::{bitbucket_repository, github_repository},
    route::Provider,
};
use agent_supervisor_store::store::SqlitePragmas;
use serde_json::Value;

pub use system::SystemProbe;

const LINEAR_VIEWER_QUERY: &str = "{ viewer { id } }";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeCommandOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HerdrHealth {
    pub version: String,
    pub protocol: u32,
    pub workspaces: u64,
    pub agents: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCheckoutInfo {
    pub root: PathBuf,
    pub origin_url: Option<String>,
    pub forge: Option<WorkflowForge>,
    pub repository: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexbarHealth {
    pub detail: String,
    pub eligible_agent: Option<String>,
}

pub trait DoctorProbe {
    #[must_use]
    fn timeout(&self) -> Duration;

    #[must_use]
    fn os_name(&self) -> &str {
        env::consts::OS
    }

    #[must_use]
    fn is_unix(&self) -> bool {
        cfg!(unix)
    }

    #[must_use]
    fn env_var_os(&self, key: &str) -> Option<OsString>;

    #[must_use]
    fn env_var(&self, key: &str) -> Option<String> {
        self.env_var_os(key).and_then(|val| val.into_string().ok())
    }

    #[must_use]
    fn resolve_executable(&self, name: &str) -> Option<PathBuf>;

    #[must_use]
    fn path_exists(&self, path: &Path) -> bool;

    #[must_use]
    fn is_dir(&self, path: &Path) -> bool;

    #[must_use]
    fn is_file(&self, path: &Path) -> bool;

    #[must_use]
    fn has_git_ancestor(&self, path: &Path) -> bool;

    /// # Errors
    /// Returns a diagnostic if reading the file fails.
    fn read_to_string(&self, path: &Path) -> Result<String, String>;

    /// # Errors
    /// Returns a diagnostic if listing the directory fails.
    fn list_dir(&self, path: &Path) -> Result<Vec<PathBuf>, String>;

    /// # Errors
    /// Returns a diagnostic if spawning, running, or timing out the command fails.
    fn run_command(
        &self,
        program: &Path,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> Result<ProbeCommandOutput, String>;

    /// # Errors
    /// Returns a diagnostic if loading or validating `config.toml` in `dir` fails.
    fn load_config_dir(&self, dir: &Path) -> Result<WorkflowConfig, String>;

    /// # Errors
    /// Returns a diagnostic if loading or validating the explicit config file fails.
    fn load_config_file(&self, path: &Path) -> Result<WorkflowConfig, String>;

    /// # Errors
    /// Returns a diagnostic if the secret file fails trust, permission, or content validation.
    fn validate_secret_file(
        &self,
        secret_file: &Path,
        config_dir: &Path,
        worktrees: &[PathBuf],
    ) -> Result<(), String>;

    /// # Errors
    /// Returns a diagnostic if the state root cannot be created, written to, or locked.
    fn check_state_dir(&self, state_root: &Path) -> Result<String, String>;

    /// # Errors
    /// Returns a diagnostic if opening or inspecting `state.sqlite3` fails.
    fn inspect_sqlite(&self, state_root: &Path) -> Result<Option<SqlitePragmas>, String>;

    /// # Errors
    /// Returns a diagnostic if `herdr api snapshot` fails or returns an invalid protocol/snapshot.
    fn probe_herdr_snapshot(&self, program: &Path) -> Result<HerdrHealth, String>;

    /// # Errors
    /// Returns a diagnostic if `codexbar` fails to report usage for the requested providers.
    fn probe_codexbar(
        &self,
        program: &Path,
        providers: &[Provider],
    ) -> Result<CodexbarHealth, String>;

    /// # Errors
    /// Returns a diagnostic if inspecting the Git repository or its `origin` remote fails.
    fn inspect_git_checkout(&self, path: &Path) -> Result<GitCheckoutInfo, String>;
}

#[must_use]
pub fn resolve_executable(name: &str) -> Option<PathBuf> {
    resolve_executable_in_path(name, env::var_os("PATH").as_deref())
}

#[must_use]
pub fn resolve_executable_in_path(name: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let candidate = Path::new(name);
    if candidate.components().count() > 1 {
        return is_executable_file(candidate).then(|| candidate.to_path_buf());
    }
    let path_env = path_env?;
    for dir in env::split_paths(path_env) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let full = dir.join(name);
        if is_executable_file(&full) {
            return Some(full);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[must_use]
pub fn has_git_ancestor(path: &Path) -> bool {
    let start = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    start.ancestors().any(|parent| parent.join(".git").exists())
}

#[must_use]
pub fn parse_remote_forge_repo(origin_url: &str) -> Option<(WorkflowForge, String)> {
    if let Some(repo) = github_repository(origin_url) {
        return Some((WorkflowForge::Github, repo.to_owned()));
    }
    bitbucket_repository(origin_url).map(|repo| (WorkflowForge::Bitbucket, repo.to_owned()))
}

#[must_use]
pub fn query_tool_version(probe: &dyn DoctorProbe, program: &Path) -> Option<String> {
    let output = probe.run_command(program, &["--version"], &[]).ok()?;
    if output.exit_code != Some(0) {
        return None;
    }
    first_non_empty_line(&output.stdout).or_else(|| first_non_empty_line(&output.stderr))
}

/// Checks `herdr api snapshot` health (`protocol >= 1`) using `probe`.
///
/// # Errors
/// Returns a diagnostic if Herdr fails, times out, or returns an invalid snapshot.
pub fn check_herdr_snapshot(
    probe: &dyn DoctorProbe,
    program: &Path,
) -> Result<HerdrHealth, String> {
    let health = probe.probe_herdr_snapshot(program)?;
    if health.protocol < 1 {
        return Err(format!("unsupported herdr protocol {}", health.protocol));
    }
    Ok(health)
}

/// Checks `gh` authentication via `gh api --hostname github.com user` and returns the login.
///
/// # Errors
/// Returns a diagnostic if `gh` fails or is not authenticated to `github.com`.
pub fn check_gh_auth(probe: &dyn DoctorProbe, program: &Path) -> Result<String, String> {
    let output = probe.run_command(program, &["api", "--hostname", "github.com", "user"], &[])?;
    if output.exit_code != Some(0) {
        let detail = summarize_command_error(&output);
        return Err(format!("gh authentication check failed: {detail}"));
    }
    let parsed: Value = serde_json::from_str(&output.stdout)
        .map_err(|err| format!("gh user response was not valid JSON: {err}"))?;
    let login = parsed
        .get("login")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "gh user response missing login field".to_owned())?;
    Ok(login.to_owned())
}

/// Checks `bkt` authentication via `bkt api /user --method GET [--context <ctx>]`.
///
/// # Errors
/// Returns a diagnostic if `bkt` fails or is not authenticated.
pub fn check_bkt_auth(
    probe: &dyn DoctorProbe,
    program: &Path,
    context: Option<&str>,
) -> Result<String, String> {
    let mut args = vec!["api", "/user", "--method", "GET"];
    if let Some(ctx) = context {
        args.push("--context");
        args.push(ctx);
    }
    let output = probe.run_command(program, &args, &[])?;
    if output.exit_code != Some(0) {
        let detail = summarize_command_error(&output);
        return Err(format!("bkt authentication check failed: {detail}"));
    }
    let parsed: Value = serde_json::from_str(&output.stdout)
        .map_err(|err| format!("bkt /user response was not valid JSON: {err}"))?;
    let identity = parsed
        .get("username")
        .or_else(|| parsed.get("nickname"))
        .or_else(|| parsed.get("display_name"))
        .or_else(|| parsed.get("uuid"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("authenticated");
    Ok(identity.to_owned())
}

/// Checks `linear` authentication via `linear api "{ viewer { id } }" --no-input [--workspace ...]`.
///
/// # Errors
/// Returns a diagnostic if `linear` fails, returns GraphQL errors, or is unauthenticated.
pub fn check_linear_auth(
    probe: &dyn DoctorProbe,
    program: &Path,
    workspace: Option<&str>,
) -> Result<String, String> {
    let mut args = vec!["api", LINEAR_VIEWER_QUERY, "--no-input"];
    if let Some(ws) = workspace {
        args.push("--workspace");
        args.push(ws);
    }
    let output = probe.run_command(program, &args, &[("LINEAR_IGNORE_ENV_FILE", "1")])?;
    if output.exit_code == Some(4) {
        return Err("linear CLI is not authenticated (exit 4)".to_owned());
    }
    if output.exit_code != Some(0) {
        let detail = summarize_command_error(&output);
        return Err(format!("linear authentication check failed: {detail}"));
    }
    let parsed: Value = serde_json::from_str(&output.stdout)
        .map_err(|err| format!("linear viewer response was not valid JSON: {err}"))?;
    if parsed
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|errors| !errors.is_empty())
    {
        return Err("linear API returned GraphQL errors for viewer query".to_owned());
    }
    let viewer_id = parsed
        .pointer("/data/viewer/id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "linear viewer response missing data.viewer.id".to_owned())?;
    Ok(viewer_id.to_owned())
}

/// Checks `codexbar` health using `probe`.
///
/// # Errors
/// Returns a diagnostic if `codexbar` fails to report usage.
pub fn check_codexbar(
    probe: &dyn DoctorProbe,
    program: &Path,
    providers: &[Provider],
) -> Result<CodexbarHealth, String> {
    probe.probe_codexbar(program, providers)
}

/// Inspects a local Git checkout's root directory and `origin` forge/repository.
///
/// # Errors
/// Returns a diagnostic if `path` is not a valid Git checkout.
pub fn inspect_git_checkout(
    probe: &dyn DoctorProbe,
    path: &Path,
) -> Result<GitCheckoutInfo, String> {
    probe.inspect_git_checkout(path)
}

fn first_non_empty_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(ToOwned::to_owned)
}

fn summarize_command_error(output: &ProbeCommandOutput) -> String {
    if let Some(line) = first_non_empty_line(&output.stderr) {
        return line;
    }
    if let Some(line) = first_non_empty_line(&output.stdout) {
        return line;
    }
    output.exit_code.map_or_else(
        || "terminated by signal".to_owned(),
        |code| format!("exited with status {code}"),
    )
}
