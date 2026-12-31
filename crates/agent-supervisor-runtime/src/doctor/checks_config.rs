use std::path::{Path, PathBuf};

use agent_supervisor_config::{CONFIG_FILE_NAME, WorkflowConfig, WorkflowForge};

use super::{
    model::{CheckCategory, DoctorCheck, DoctorOptions},
    probes::DoctorProbe,
};

pub(super) struct LoadedConfigContext {
    pub config: WorkflowConfig,
    pub config_dir: PathBuf,
    pub github_repos: usize,
    pub bitbucket_repos: usize,
    pub bitbucket_discover: bool,
    pub linear_enabled: bool,
    pub has_any_source: bool,
}

impl LoadedConfigContext {
    fn from_config(config: WorkflowConfig) -> Self {
        let doc = config.document();
        let mut github_repos = 0usize;
        let mut bitbucket_repos = 0usize;
        for context in doc.contexts.values() {
            for repo in context.repositories.values() {
                if repo.collect {
                    match repo.forge {
                        WorkflowForge::Github => github_repos = github_repos.saturating_add(1),
                        WorkflowForge::Bitbucket => {
                            bitbucket_repos = bitbucket_repos.saturating_add(1);
                        }
                    }
                }
            }
        }
        let bitbucket_discover = doc.bitbucket.as_ref().is_some_and(|cfg| cfg.discover);
        let linear_enabled = doc
            .linear
            .as_ref()
            .is_some_and(|cfg| cfg.team.is_some() || cfg.discover);
        let has_any_source =
            github_repos > 0 || bitbucket_repos > 0 || bitbucket_discover || linear_enabled;
        let config_dir = config.config_dir().to_path_buf();
        Self {
            config,
            config_dir,
            github_repos,
            bitbucket_repos,
            bitbucket_discover,
            linear_enabled,
            has_any_source,
        }
    }

    pub(super) fn uses_github(&self) -> bool {
        self.config.document().contexts.values().any(|ctx| {
            ctx.repositories
                .values()
                .any(|repo| repo.forge == WorkflowForge::Github)
        }) || self.linear_enabled
    }

    pub(super) fn uses_bitbucket(&self) -> bool {
        self.bitbucket_discover
            || self.config.document().contexts.values().any(|ctx| {
                ctx.repositories
                    .values()
                    .any(|repo| repo.forge == WorkflowForge::Bitbucket)
            })
    }
}

pub(super) fn check_configuration(
    probe: &dyn DoctorProbe,
    options: &DoctorOptions,
) -> (Vec<DoctorCheck>, Option<LoadedConfigContext>) {
    let mut checks = Vec::new();
    let Some((config_dir, config_file, explicit_file)) =
        resolve_config_paths(probe, options, &mut checks)
    else {
        return (checks, None);
    };

    let trust_ok = check_trust_boundary(probe, &config_dir, &mut checks);

    if !probe.path_exists(&config_file) {
        checks.push(DoctorCheck::fail(
            "config.file",
            CheckCategory::Config,
            "Configuration file",
            format!("{} not found", config_file.display()),
            "Run 'agent-supervisor setup'",
        ));
        checks.push(DoctorCheck::skip(
            "config.sources",
            CheckCategory::Config,
            "Configured sources",
            "Skipped because config.toml is missing",
        ));
        return (checks, None);
    }

    if !trust_ok {
        checks.push(DoctorCheck::skip(
            "config.file",
            CheckCategory::Config,
            "Configuration file",
            "Skipped because configuration directory failed trust boundary check",
        ));
        checks.push(DoctorCheck::skip(
            "config.sources",
            CheckCategory::Config,
            "Configured sources",
            "Skipped because configuration could not be loaded",
        ));
        return (checks, None);
    }

    let load_result = if explicit_file {
        probe.load_config_file(&config_file)
    } else {
        probe.load_config_dir(&config_dir)
    };

    let loaded = match load_result {
        Ok(config) => {
            checks.push(DoctorCheck::pass(
                "config.file",
                CheckCategory::Config,
                "Configuration file",
                format!("Valid configuration at {}", config_file.display()),
            ));
            LoadedConfigContext::from_config(config)
        }
        Err(error) => {
            checks.push(DoctorCheck::fail(
                "config.file",
                CheckCategory::Config,
                "Configuration file",
                error,
                "Fix config.toml and verify with 'agent-supervisor validate'",
            ));
            checks.push(DoctorCheck::skip(
                "config.sources",
                CheckCategory::Config,
                "Configured sources",
                "Skipped because configuration failed validation",
            ));
            return (checks, None);
        }
    };

    checks.push(check_configured_sources(&loaded));
    (checks, Some(loaded))
}

fn resolve_config_paths(
    probe: &dyn DoctorProbe,
    options: &DoctorOptions,
    checks: &mut Vec<DoctorCheck>,
) -> Option<(PathBuf, PathBuf, bool)> {
    match (&options.config_dir, &options.config_file) {
        (Some(_), Some(_)) => {
            checks.push(DoctorCheck::fail(
                "config.options",
                CheckCategory::Config,
                "Configuration options",
                "--config-dir and --config are mutually exclusive",
                "Pass either --config-dir PATH or --config PATH, not both",
            ));
            None
        }
        (None, Some(file)) => {
            let parent = file
                .parent()
                .filter(|dir| !dir.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf();
            Some((parent, file.clone(), true))
        }
        (Some(dir), None) => Some((dir.clone(), dir.join(CONFIG_FILE_NAME), false)),
        (None, None) => {
            let Some(home) = probe.env_var_os("HOME").filter(|val| !val.is_empty()) else {
                checks.push(DoctorCheck::fail(
                    "config.trust_boundary",
                    CheckCategory::Config,
                    "Configuration directory",
                    "Cannot resolve default ~/.config/agent-supervisor because HOME is unset",
                    "Set HOME or pass --config-dir PATH / --config PATH",
                ));
                checks.push(DoctorCheck::skip(
                    "config.file",
                    CheckCategory::Config,
                    "Configuration file",
                    "Skipped because configuration directory could not be resolved",
                ));
                checks.push(DoctorCheck::skip(
                    "config.sources",
                    CheckCategory::Config,
                    "Configured sources",
                    "Skipped because configuration could not be loaded",
                ));
                return None;
            };
            let dir = PathBuf::from(home).join(".config/agent-supervisor");
            let file = dir.join(CONFIG_FILE_NAME);
            Some((dir, file, false))
        }
    }
}

fn check_configured_sources(loaded: &LoadedConfigContext) -> DoctorCheck {
    if !loaded.has_any_source {
        return DoctorCheck::warn(
            "config.sources",
            CheckCategory::Config,
            "Configured sources",
            "No active GitHub, Bitbucket, or Linear sources configured in config.toml",
            "Run 'agent-supervisor setup' or add a repository/Linear source to config.toml",
        );
    }
    let mut parts = Vec::new();
    if loaded.github_repos > 0 {
        parts.push(format!("{} GitHub repo(s)", loaded.github_repos));
    }
    if loaded.bitbucket_repos > 0 || loaded.bitbucket_discover {
        let suffix = if loaded.bitbucket_discover {
            " + discover"
        } else {
            ""
        };
        parts.push(format!(
            "{} Bitbucket repo(s){suffix}",
            loaded.bitbucket_repos
        ));
    }
    if loaded.linear_enabled {
        parts.push("Linear enabled".to_owned());
    }
    DoctorCheck::pass(
        "config.sources",
        CheckCategory::Config,
        "Configured sources",
        parts.join(", "),
    )
}

fn check_trust_boundary(
    probe: &dyn DoctorProbe,
    config_dir: &Path,
    checks: &mut Vec<DoctorCheck>,
) -> bool {
    if !probe.path_exists(config_dir) {
        checks.push(DoctorCheck::fail(
            "config.trust_boundary",
            CheckCategory::Config,
            "Configuration directory",
            format!("Directory {} does not exist", config_dir.display()),
            "Run 'agent-supervisor setup'",
        ));
        return false;
    }
    if !probe.is_dir(config_dir) {
        checks.push(DoctorCheck::fail(
            "config.trust_boundary",
            CheckCategory::Config,
            "Configuration directory",
            format!("{} is not a directory", config_dir.display()),
            "Point --config-dir to a directory outside any Git repository",
        ));
        return false;
    }
    if probe.has_git_ancestor(config_dir) {
        checks.push(DoctorCheck::fail(
            "config.trust_boundary",
            CheckCategory::Config,
            "Configuration directory",
            format!(
                "{} lies inside a Git worktree (violates trust boundary)",
                config_dir.display()
            ),
            "Move configuration to a directory without a .git ancestor (e.g. ~/.config/agent-supervisor)",
        ));
        return false;
    }
    checks.push(DoctorCheck::pass(
        "config.trust_boundary",
        CheckCategory::Config,
        "Configuration directory",
        format!(
            "Trusted directory {} (outside Git worktrees)",
            config_dir.display()
        ),
    ));
    true
}
