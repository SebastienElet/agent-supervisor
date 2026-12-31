use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use agent_supervisor_config::{CONFIG_FILE_NAME, WorkflowConfig};
use agent_supervisor_process::route::Provider;
use agent_supervisor_store::store::SqlitePragmas;

use crate::doctor::probes::{
    CodexbarHealth, DoctorProbe, GitCheckoutInfo, HerdrHealth, ProbeCommandOutput,
};

use super::{
    DEFAULT_CONTEXT_NAME, RepositoryPolicy, ServiceTarget, SetupActionKind, SetupActionStatus,
    SetupDefaults, SetupRequest, WorkflowForge, detect_environment_with_probe,
    run_setup_with_probe,
};

static DETECT_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    root: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let seq = DETECT_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "agent-supervisor-setup-detect-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

type CmdKey = (String, Vec<String>);

struct HybridProbe {
    home: PathBuf,
    executables: BTreeMap<String, PathBuf>,
    commands: BTreeMap<CmdKey, Result<ProbeCommandOutput, String>>,
    git_checkouts: BTreeMap<PathBuf, Result<GitCheckoutInfo, String>>,
    herdr_result: Result<HerdrHealth, String>,
    codexbar_result: Result<CodexbarHealth, String>,
}

impl HybridProbe {
    fn healthy(home: &Path) -> Self {
        let mut executables = BTreeMap::new();
        executables.insert("git".to_owned(), PathBuf::from("/usr/bin/git"));
        executables.insert("herdr".to_owned(), PathBuf::from("/opt/homebrew/bin/herdr"));
        executables.insert("gh".to_owned(), PathBuf::from("/opt/homebrew/bin/gh"));
        executables.insert(
            "codexbar".to_owned(),
            PathBuf::from("/opt/homebrew/bin/codexbar"),
        );
        executables.insert(
            "claude".to_owned(),
            PathBuf::from("/Users/dev/.local/bin/claude"),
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
            home: home.to_path_buf(),
            executables,
            commands,
            git_checkouts: BTreeMap::new(),
            herdr_result: Ok(HerdrHealth {
                version: "1.2.0".to_owned(),
                protocol: 1,
                workspaces: 1,
                agents: 0,
            }),
            codexbar_result: Ok(CodexbarHealth {
                detail: "codexbar reachable".to_owned(),
                eligible_agent: Some("claude".to_owned()),
            }),
        }
    }
}

impl DoctorProbe for HybridProbe {
    fn timeout(&self) -> Duration {
        Duration::from_secs(5)
    }

    fn os_name(&self) -> &'static str {
        "macos"
    }

    fn is_unix(&self) -> bool {
        true
    }

    fn env_var_os(&self, key: &str) -> Option<OsString> {
        match key {
            "HOME" => Some(self.home.as_os_str().to_os_string()),
            "PATH" => Some(OsString::from("/opt/homebrew/bin:/usr/bin:/bin")),
            _ => None,
        }
    }

    fn resolve_executable(&self, name: &str) -> Option<PathBuf> {
        self.executables.get(name).cloned()
    }

    fn path_exists(&self, path: &Path) -> bool {
        path == Path::new("/bin/kill") || path.exists()
    }

    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn is_file(&self, path: &Path) -> bool {
        path == Path::new("/bin/kill") || path.is_file()
    }

    fn has_git_ancestor(&self, path: &Path) -> bool {
        crate::doctor::probes::has_git_ancestor(path)
    }

    fn read_to_string(&self, path: &Path) -> Result<String, String> {
        fs::read_to_string(path).map_err(|err| err.to_string())
    }

    fn list_dir(&self, path: &Path) -> Result<Vec<PathBuf>, String> {
        let entries = fs::read_dir(path).map_err(|err| err.to_string())?;
        let mut out = Vec::new();
        for entry in entries {
            out.push(entry.map_err(|err| err.to_string())?.path());
        }
        out.sort();
        Ok(out)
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
        WorkflowConfig::load(dir).map_err(|err| err.to_string())
    }

    fn load_config_file(&self, path: &Path) -> Result<WorkflowConfig, String> {
        WorkflowConfig::load_file(path).map_err(|err| err.to_string())
    }

    fn validate_secret_file(
        &self,
        _secret_file: &Path,
        _config_dir: &Path,
        _worktrees: &[PathBuf],
    ) -> Result<(), String> {
        Ok(())
    }

    fn check_state_dir(&self, state_root: &Path) -> Result<String, String> {
        Ok(format!("{} is writable", state_root.display()))
    }

    fn inspect_sqlite(&self, _state_root: &Path) -> Result<Option<SqlitePragmas>, String> {
        Ok(None)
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

#[test]
fn detect_environment_collects_auth_checkout_binary_and_deduped_tool_dirs()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("env")?;
    let mut probe = HybridProbe::healthy(&tmp.root);
    probe
        .executables
        .insert("bkt".to_owned(), PathBuf::from("/opt/homebrew/bin/bkt"));
    probe
        .executables
        .insert("linear".to_owned(), PathBuf::from("/usr/local/bin/linear"));
    probe.commands.insert(
        (
            "/opt/homebrew/bin/bkt".to_owned(),
            vec![
                "api".to_owned(),
                "/user".to_owned(),
                "--method".to_owned(),
                "GET".to_owned(),
                "--context".to_owned(),
                "work".to_owned(),
            ],
        ),
        Ok(ProbeCommandOutput {
            exit_code: Some(0),
            stdout: r#"{"username":"bbuser"}"#.to_owned(),
            stderr: String::new(),
        }),
    );
    probe.commands.insert(
        (
            "/usr/local/bin/linear".to_owned(),
            vec![
                "api".to_owned(),
                "{ viewer { id } }".to_owned(),
                "--no-input".to_owned(),
                "--workspace".to_owned(),
                "acme".to_owned(),
            ],
        ),
        Ok(ProbeCommandOutput {
            exit_code: Some(0),
            stdout: r#"{"data":{"viewer":{"id":"usr_1"}}}"#.to_owned(),
            stderr: String::new(),
        }),
    );

    let checkout_dir = tmp.root.join("repo");
    probe.git_checkouts.insert(
        checkout_dir.clone(),
        Ok(GitCheckoutInfo {
            root: checkout_dir.clone(),
            origin_url: Some("git@github.com:acme/service.git".to_owned()),
            forge: Some(WorkflowForge::Github),
            repository: Some("acme/service".to_owned()),
        }),
    );

    let mut req = SetupRequest::new(tmp.root.join("cfg"), tmp.root.join("state"));
    req.bkt_context = Some("work".to_owned());
    req.linear_workspace = Some("acme".to_owned());
    req.checkout = Some(checkout_dir.clone());

    let detected = detect_environment_with_probe(
        &probe,
        &req,
        Some(&tmp.root),
        Some(Path::new("/fallback/bin/agent-supervisor")),
    );

    assert_eq!(detected.github_user.as_deref(), Some("octocat"));
    assert!(detected.bitbucket_authenticated);
    assert!(detected.linear_authenticated);
    assert_eq!(
        detected.binary_path,
        PathBuf::from("/opt/homebrew/bin/agent-supervisor")
    );
    let cwd = detected.cwd_checkout.ok_or("missing detected checkout")?;
    assert_eq!(cwd.forge, WorkflowForge::Github);
    assert_eq!(cwd.repo, "acme/service");
    assert_eq!(cwd.root, checkout_dir);

    let unique: BTreeSet<&PathBuf> = detected.tool_dirs.iter().collect();
    assert_eq!(unique.len(), detected.tool_dirs.len());
    assert!(
        detected
            .tool_dirs
            .contains(&PathBuf::from("/opt/homebrew/bin"))
    );
    assert!(
        detected
            .tool_dirs
            .contains(&PathBuf::from("/usr/local/bin"))
    );
    assert!(
        detected
            .tool_dirs
            .contains(&PathBuf::from("/Users/dev/.local/bin"))
    );
    Ok(())
}

#[test]
fn run_setup_with_probe_validates_existing_config_and_attaches_doctor_even_when_doctor_fails()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("run")?;
    let home = tmp.root.join("home");
    let cfg_dir = tmp.root.join("cfg");
    let state_dir = tmp.root.join("state");
    let checkout_dir = tmp.root.join("checkout");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&checkout_dir)?;

    let mut probe = HybridProbe::healthy(&home);
    probe.herdr_result = Err("herdr daemon is not running".to_owned());
    probe.git_checkouts.insert(
        checkout_dir.clone(),
        Ok(GitCheckoutInfo {
            root: checkout_dir.clone(),
            origin_url: Some("git@github.com:acme/api.git".to_owned()),
            forge: Some(WorkflowForge::Github),
            repository: Some("acme/api".to_owned()),
        }),
    );

    let mut req = SetupRequest::new(cfg_dir.clone(), state_dir.clone());
    req.policy = RepositoryPolicy::Assigned;
    let defaults = SetupDefaults {
        config_dir: Some(cfg_dir.clone()),
        state_dir: Some(state_dir),
        service_dir: Some(tmp.root.join("LaunchAgents")),
    };

    let outcome = run_setup_with_probe(
        &req,
        &probe,
        ServiceTarget::Launchd,
        &defaults,
        Some(&checkout_dir),
        None,
    )?;
    assert!(!outcome.dry_run);
    assert!(
        outcome
            .actions
            .iter()
            .any(|a| a.kind == SetupActionKind::WriteConfig
                && a.status == SetupActionStatus::Written)
    );
    let report = outcome.doctor.as_ref().ok_or("missing doctor report")?;
    assert!(
        !report.ok,
        "doctor should report failing herdr prerequisite"
    );

    let loaded = WorkflowConfig::load(&cfg_dir)?;
    let repo = loaded
        .document()
        .contexts
        .get(DEFAULT_CONTEXT_NAME)
        .and_then(|ctx| ctx.repositories.get("acme/api"))
        .ok_or("missing auto-detected repo")?;
    assert_eq!(repo.user.as_deref(), Some("octocat"));
    assert_eq!(repo.policy, RepositoryPolicy::Assigned);

    fs::write(cfg_dir.join(CONFIG_FILE_NAME), "version = 999\n")?;
    let invalid_err = run_setup_with_probe(
        &req,
        &probe,
        ServiceTarget::Launchd,
        &defaults,
        Some(&checkout_dir),
        None,
    )
    .err()
    .ok_or("expected invalid existing config error")?;
    assert!(invalid_err.contains("is invalid"), "{invalid_err}");
    assert!(invalid_err.contains("--force"), "{invalid_err}");

    req.force = true;
    req.run_doctor = false;
    let overwritten = run_setup_with_probe(
        &req,
        &probe,
        ServiceTarget::Launchd,
        &defaults,
        Some(&checkout_dir),
        None,
    )?;
    assert!(overwritten.doctor.is_none());
    assert!(WorkflowConfig::load(&cfg_dir).is_ok());

    req.force = false;
    req.dry_run = true;
    req.run_doctor = true;
    let dry = run_setup_with_probe(
        &req,
        &probe,
        ServiceTarget::Launchd,
        &defaults,
        Some(&checkout_dir),
        None,
    )?;
    assert!(dry.dry_run);
    assert!(dry.doctor.is_none());
    Ok(())
}
