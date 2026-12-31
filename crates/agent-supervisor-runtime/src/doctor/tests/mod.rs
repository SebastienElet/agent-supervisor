mod checks;
mod probes;
mod scheduler;

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use agent_supervisor_config::WorkflowConfig;
use agent_supervisor_process::route::Provider;
use agent_supervisor_store::store::SqlitePragmas;

use super::probes::{
    CodexbarHealth, DoctorProbe, GitCheckoutInfo, HerdrHealth, ProbeCommandOutput,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(super) struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    pub(super) fn new(prefix: &str) -> Result<Self, String> {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "supervisor-doctor-unit-{prefix}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&root).map_err(|err| err.to_string())?;
        Ok(Self { root })
    }

    pub(super) fn path(&self) -> &Path {
        &self.root
    }

    pub(super) fn write_config(&self, toml: &str) -> Result<PathBuf, String> {
        let dir = self.root.join("config");
        fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
        fs::write(dir.join("config.toml"), toml).map_err(|err| err.to_string())?;
        Ok(dir)
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

type CommandKey = (String, Vec<String>);

pub(super) struct FakeProbe {
    pub os_name: String,
    pub is_unix: bool,
    pub env: BTreeMap<String, OsString>,
    pub executables: BTreeMap<String, PathBuf>,
    pub dirs: BTreeSet<PathBuf>,
    pub files: BTreeMap<PathBuf, String>,
    pub dir_entries: BTreeMap<PathBuf, Vec<PathBuf>>,
    pub git_ancestors: BTreeSet<PathBuf>,
    pub commands: BTreeMap<CommandKey, Result<ProbeCommandOutput, String>>,
    pub config_dir_results: BTreeMap<PathBuf, Result<PathBuf, String>>,
    pub config_file_results: BTreeMap<PathBuf, Result<PathBuf, String>>,
    pub secret_file_results: BTreeMap<PathBuf, Result<(), String>>,
    pub state_dir_result: Result<String, String>,
    pub sqlite_result: Result<Option<SqlitePragmas>, String>,
    pub herdr_result: Result<HerdrHealth, String>,
    pub codexbar_result: Result<CodexbarHealth, String>,
    pub git_checkouts: BTreeMap<PathBuf, Result<GitCheckoutInfo, String>>,
}

impl Default for FakeProbe {
    fn default() -> Self {
        let mut env = BTreeMap::new();
        env.insert("HOME".to_owned(), OsString::from("/Users/test"));
        env.insert(
            "PATH".to_owned(),
            OsString::from("/opt/homebrew/bin:/usr/bin:/bin"),
        );

        let mut dirs = BTreeSet::new();
        dirs.insert(PathBuf::from("/Users/test"));

        let mut files = BTreeMap::new();
        files.insert(PathBuf::from("/bin/kill"), String::new());

        let mut executables = BTreeMap::new();
        executables.insert("git".to_owned(), PathBuf::from("/usr/bin/git"));
        executables.insert("herdr".to_owned(), PathBuf::from("/opt/homebrew/bin/herdr"));
        executables.insert(
            "codexbar".to_owned(),
            PathBuf::from("/opt/homebrew/bin/codexbar"),
        );
        executables.insert("gh".to_owned(), PathBuf::from("/opt/homebrew/bin/gh"));
        executables.insert(
            "claude".to_owned(),
            PathBuf::from("/opt/homebrew/bin/claude"),
        );
        executables.insert(
            "agent-supervisor".to_owned(),
            PathBuf::from("/opt/homebrew/bin/agent-supervisor"),
        );

        let mut commands = BTreeMap::new();
        commands.insert(
            ("/usr/bin/git".to_owned(), vec!["--version".to_owned()]),
            Ok(ProbeCommandOutput {
                exit_code: Some(0),
                stdout: "git version 2.47.0\n".to_owned(),
                stderr: String::new(),
            }),
        );
        commands.insert(
            (
                "/opt/homebrew/bin/gh".to_owned(),
                vec![
                    "api".to_owned(),
                    "--hostname".to_owned(),
                    "github.com".to_owned(),
                    "user".to_owned(),
                ],
            ),
            Ok(ProbeCommandOutput {
                exit_code: Some(0),
                stdout: r#"{"login":"octocat"}"#.to_owned(),
                stderr: String::new(),
            }),
        );

        Self {
            os_name: "macos".to_owned(),
            is_unix: true,
            env,
            executables,
            dirs,
            files,
            dir_entries: BTreeMap::new(),
            git_ancestors: BTreeSet::new(),
            commands,
            config_dir_results: BTreeMap::new(),
            config_file_results: BTreeMap::new(),
            secret_file_results: BTreeMap::new(),
            state_dir_result: Ok("/Users/test/.local/state/agent-supervisor is writable".to_owned()),
            sqlite_result: Ok(None),
            herdr_result: Ok(HerdrHealth {
                version: "1.2.0".to_owned(),
                protocol: 1,
                workspaces: 1,
                agents: 0,
            }),
            codexbar_result: Ok(CodexbarHealth {
                detail: "codexbar reachable".to_owned(),
                eligible_agent: Some("codex".to_owned()),
            }),
            git_checkouts: BTreeMap::new(),
        }
    }
}

impl FakeProbe {
    pub(super) fn register_real_config_dir(&mut self, dir: &Path) {
        self.dirs.insert(dir.to_path_buf());
        self.files.insert(dir.join("config.toml"), String::new());
        self.config_dir_results
            .insert(dir.to_path_buf(), Ok(dir.to_path_buf()));
    }
}

impl DoctorProbe for FakeProbe {
    fn timeout(&self) -> Duration {
        Duration::from_secs(5)
    }

    fn os_name(&self) -> &str {
        &self.os_name
    }

    fn is_unix(&self) -> bool {
        self.is_unix
    }

    fn env_var_os(&self, key: &str) -> Option<OsString> {
        self.env.get(key).cloned()
    }

    fn resolve_executable(&self, name: &str) -> Option<PathBuf> {
        self.executables.get(name).cloned()
    }

    fn path_exists(&self, path: &Path) -> bool {
        self.dirs.contains(path) || self.files.contains_key(path)
    }

    fn is_dir(&self, path: &Path) -> bool {
        self.dirs.contains(path)
    }

    fn is_file(&self, path: &Path) -> bool {
        self.files.contains_key(path)
    }

    fn has_git_ancestor(&self, path: &Path) -> bool {
        self.git_ancestors.contains(path)
    }

    fn read_to_string(&self, path: &Path) -> Result<String, String> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| format!("cannot read {}", path.display()))
    }

    fn list_dir(&self, path: &Path) -> Result<Vec<PathBuf>, String> {
        self.dir_entries
            .get(path)
            .cloned()
            .ok_or_else(|| format!("cannot list {}", path.display()))
    }

    fn run_command(
        &self,
        program: &Path,
        args: &[&str],
        _env: &[(&str, &str)],
    ) -> Result<ProbeCommandOutput, String> {
        let key = (
            program.to_string_lossy().into_owned(),
            args.iter().map(|arg| (*arg).to_owned()).collect(),
        );
        self.commands.get(&key).cloned().unwrap_or_else(|| {
            Err(format!(
                "unexpected command: {} {:?}",
                program.display(),
                args
            ))
        })
    }

    fn load_config_dir(&self, dir: &Path) -> Result<WorkflowConfig, String> {
        match self.config_dir_results.get(dir) {
            Some(Ok(real_dir)) => {
                WorkflowConfig::load_dir_for_run(real_dir).map_err(|err| err.to_string())
            }
            Some(Err(err)) => Err(err.clone()),
            None => WorkflowConfig::load(dir).map_err(|err| err.to_string()),
        }
    }

    fn load_config_file(&self, path: &Path) -> Result<WorkflowConfig, String> {
        match self.config_file_results.get(path) {
            Some(Ok(real_path)) => {
                WorkflowConfig::load_file(real_path).map_err(|err| err.to_string())
            }
            Some(Err(err)) => Err(err.clone()),
            None => WorkflowConfig::load_file(path).map_err(|err| err.to_string()),
        }
    }

    fn validate_secret_file(
        &self,
        secret_file: &Path,
        _config_dir: &Path,
        _worktrees: &[PathBuf],
    ) -> Result<(), String> {
        self.secret_file_results
            .get(secret_file)
            .cloned()
            .unwrap_or(Ok(()))
    }

    fn check_state_dir(&self, _state_root: &Path) -> Result<String, String> {
        self.state_dir_result.clone()
    }

    fn inspect_sqlite(&self, _state_root: &Path) -> Result<Option<SqlitePragmas>, String> {
        self.sqlite_result.clone()
    }

    fn probe_herdr_snapshot(&self, _program: &Path) -> Result<HerdrHealth, String> {
        self.herdr_result.clone()
    }

    fn probe_codexbar(
        &self,
        _program: &Path,
        _providers: &[Provider],
    ) -> Result<CodexbarHealth, String> {
        self.codexbar_result.clone()
    }

    fn inspect_git_checkout(&self, path: &Path) -> Result<GitCheckoutInfo, String> {
        self.git_checkouts
            .get(path)
            .cloned()
            .unwrap_or_else(|| Err(format!("not a git repo: {}", path.display())))
    }
}
