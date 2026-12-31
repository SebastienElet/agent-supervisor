use std::{
    env,
    fmt::Write as _,
    io::{self, Write},
    path::{Component, Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use agent_supervisor_runtime::setup::{
    DEFAULT_CONTEXT_NAME, RepositoryPolicy, SetupActionKind, SetupActionStatus, SetupOutcome,
    SetupRequest, run_setup,
};
use agent_supervisor_store::store::default_state_root;
use clap::{Args, ValueEnum};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum SetupPolicy {
    Observe,
    Assigned,
    Trusted,
}

impl From<SetupPolicy> for RepositoryPolicy {
    fn from(value: SetupPolicy) -> Self {
        match value {
            SetupPolicy::Observe => Self::Observe,
            SetupPolicy::Assigned => Self::Assigned,
            SetupPolicy::Trusted => Self::Trusted,
        }
    }
}

#[derive(Debug, Clone, Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI setup subcommand exposes independent boolean flags"
)]
pub(crate) struct SetupArgs {
    #[arg(
        long,
        value_name = "PATH",
        help = "Trusted configuration directory (default: ~/.config/agent-supervisor)"
    )]
    pub config_dir: Option<PathBuf>,
    #[arg(
        long,
        value_name = "PATH",
        help = "Machine-state root directory (default: $XDG_STATE_HOME/agent-supervisor or ~/.local/state/agent-supervisor)"
    )]
    pub state_dir: Option<PathBuf>,
    #[arg(
        long,
        value_name = "OWNER/NAME",
        help = "GitHub repository to configure (repeatable)"
    )]
    pub repo: Vec<String>,
    #[arg(
        long,
        value_name = "WORKSPACE/REPO",
        help = "Bitbucket repository to configure (repeatable)"
    )]
    pub bitbucket_repo: Vec<String>,
    #[arg(long, help = "Enable Bitbucket workspace/repository discovery")]
    pub bitbucket_discover: bool,
    #[arg(long, value_name = "NAME", help = "Bitbucket CLI context name")]
    pub bkt_context: Option<String>,
    #[arg(long, value_name = "KEY", help = "Linear team key")]
    pub linear_team: Option<String>,
    #[arg(long, value_name = "SLUG", help = "Linear workspace slug")]
    pub linear_workspace: Option<String>,
    #[arg(long, value_name = "ID", help = "Linear assignee ID")]
    pub linear_assignee_id: Option<String>,
    #[arg(long, help = "Enable Linear team discovery")]
    pub linear_discover: bool,
    #[arg(
        long,
        value_name = "NAME",
        default_value = DEFAULT_CONTEXT_NAME,
        help = "Configuration context name"
    )]
    pub context: String,
    #[arg(
        long,
        value_enum,
        default_value_t = SetupPolicy::Observe,
        help = "Repository dispatch policy"
    )]
    pub policy: SetupPolicy,
    #[arg(
        long,
        value_name = "LOGIN",
        help = "Forge login used for assigned or trusted policies"
    )]
    pub user: Option<String>,
    #[arg(
        long,
        value_name = "PATH",
        help = "Local Git checkout path for the configured repository"
    )]
    pub checkout: Option<PathBuf>,
    #[arg(
        long,
        help = "Overwrite existing config.toml and scheduler service unit files"
    )]
    pub force: bool,
    #[arg(
        long,
        help = "Preview planned config.toml, service files, and actions without writing"
    )]
    pub dry_run: bool,
    #[arg(
        long,
        help = "Generate macOS LaunchAgent or Linux systemd user service unit files (never activated automatically)"
    )]
    pub install_service: bool,
    #[arg(
        long,
        value_name = "PATH",
        help = "Override target directory for generated scheduler service unit files"
    )]
    pub service_dir: Option<PathBuf>,
    #[arg(long, help = "Skip post-setup doctor verification")]
    pub no_doctor: bool,
    #[arg(
        long,
        value_name = "SECONDS",
        default_value_t = 15,
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Timeout per external command probe in seconds"
    )]
    pub timeout_secs: u64,
    #[arg(long, help = "Emit structured setup result as JSON")]
    pub json: bool,
}

#[must_use]
pub(crate) fn run_cli(args: &SetupArgs) -> ExitCode {
    let request = match build_request(args) {
        Ok(request) => request,
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "setup: {error}");
            return ExitCode::FAILURE;
        }
    };

    let outcome = match run_setup(&request, Duration::from_secs(args.timeout_secs)) {
        Ok(outcome) => outcome,
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "setup: {error}");
            return ExitCode::FAILURE;
        }
    };

    let write_result = if args.json {
        write_json_outcome(&outcome)
    } else {
        write_human_outcome(&outcome)
    };

    if let Err(error) = write_result {
        let _ = writeln!(io::stderr().lock(), "setup: cannot write output: {error}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

fn build_request(args: &SetupArgs) -> Result<SetupRequest, String> {
    let config_dir = resolve_config_dir(args.config_dir.as_ref())?;
    let state_dir = resolve_state_dir(args.state_dir.as_ref())?;
    let service_dir = args
        .service_dir
        .as_deref()
        .map(absolutize_path)
        .transpose()?;
    let mut request = SetupRequest::new(config_dir, state_dir);
    request.context.clone_from(&args.context);
    request.policy = args.policy.into();
    request.user.clone_from(&args.user);
    request.github_repos.clone_from(&args.repo);
    request.bitbucket_repos.clone_from(&args.bitbucket_repo);
    request.bitbucket_discover = args.bitbucket_discover;
    request.bkt_context.clone_from(&args.bkt_context);
    request.linear_team.clone_from(&args.linear_team);
    request.linear_workspace.clone_from(&args.linear_workspace);
    request
        .linear_assignee_id
        .clone_from(&args.linear_assignee_id);
    request.linear_discover = args.linear_discover;
    request.checkout.clone_from(&args.checkout);
    request.force = args.force;
    request.dry_run = args.dry_run;
    request.install_service = args.install_service;
    request.service_dir = service_dir;
    request.run_doctor = !args.no_doctor;
    Ok(request)
}

fn resolve_config_dir(explicit: Option<&PathBuf>) -> Result<PathBuf, String> {
    explicit.map_or_else(
        || {
            env::var_os("HOME")
                .filter(|home| !home.is_empty())
                .map(|home| PathBuf::from(home).join(".config").join("agent-supervisor"))
                .ok_or_else(|| "HOME is unavailable; supply --config-dir PATH".to_owned())
        },
        |path| absolutize_path(path),
    )
}

fn resolve_state_dir(explicit: Option<&PathBuf>) -> Result<PathBuf, String> {
    explicit.map_or_else(
        || {
            default_state_root().map_err(|_| {
                "HOME and XDG_STATE_HOME are unavailable; supply --state-dir PATH".to_owned()
            })
        },
        |path| absolutize_path(path),
    )
}

fn absolutize_path(path: &Path) -> Result<PathBuf, String> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        let cwd = env::current_dir()
            .map_err(|error| format!("cannot resolve current directory: {error}"))?;
        cwd.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
        }
    }
    Ok(normalized)
}

fn write_json_outcome(outcome: &SetupOutcome) -> Result<(), String> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, outcome).map_err(|err| err.to_string())?;
    writeln!(stdout).map_err(|err| err.to_string())
}

fn write_human_outcome(outcome: &SetupOutcome) -> Result<(), String> {
    let rendered = format_outcome(outcome);
    let mut stdout = io::stdout().lock();
    write!(stdout, "{rendered}").map_err(|err| err.to_string())
}

#[must_use]
pub(crate) fn format_outcome(outcome: &SetupOutcome) -> String {
    let mut out = String::new();
    if outcome.dry_run {
        let _ = writeln!(out, "Setup dry run (no files written):");
    } else {
        let _ = writeln!(out, "Setup complete:");
    }

    for action in &outcome.actions {
        let status = match action.status {
            SetupActionStatus::Planned => "planned",
            SetupActionStatus::Created => "created",
            SetupActionStatus::Written => "written",
            SetupActionStatus::Preserved => "preserved",
            SetupActionStatus::WouldWrite => "would write",
            SetupActionStatus::WouldPreserve => "would preserve",
        };
        let label = match action.kind {
            SetupActionKind::CreateDirectory => action.detail.as_deref().unwrap_or("directory"),
            SetupActionKind::WriteConfig => "config",
            SetupActionKind::WriteServiceUnit => "service unit",
        };
        let _ = writeln!(out, "  [{status}] {label}: {}", action.path.display());
    }

    for warning in &outcome.warnings {
        let _ = writeln!(out, "  [warn] {warning}");
    }

    if outcome.dry_run {
        let _ = writeln!(
            out,
            "\nPlanned config.toml ({}):\n---\n{}---",
            outcome.config_path.display(),
            outcome.config_toml
        );
        for file in &outcome.service_files {
            let _ = writeln!(
                out,
                "\nPlanned service unit ({}):\n---\n{}---",
                file.path.display(),
                file.content
            );
        }
    }

    if let Some(command) = &outcome.activation_command {
        if outcome.dry_run {
            let _ = writeln!(
                out,
                "\nService activation command (not run automatically):\n  {command}"
            );
        } else {
            let _ = writeln!(
                out,
                "\nService unit installed (not activated automatically). To activate:\n  {command}"
            );
        }
    }

    if let Some(report) = &outcome.doctor {
        let _ = writeln!(out, "\nDoctor verification:\n");
        out.push_str(&crate::doctor::format_report(report));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_supervisor_runtime::{
        doctor::{CheckCategory, DoctorCheck, DoctorReport},
        setup::{RenderedServiceFile, SetupAction},
    };
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: SetupArgs,
    }

    #[test]
    fn parses_default_and_custom_setup_flags() -> Result<(), String> {
        let default_args = Wrapper::try_parse_from(["setup"]).map_err(|err| err.to_string())?;
        assert_eq!(default_args.args.context, DEFAULT_CONTEXT_NAME);
        assert_eq!(default_args.args.policy, SetupPolicy::Observe);
        assert_eq!(default_args.args.timeout_secs, 15);
        assert!(!default_args.args.no_doctor);
        assert!(!default_args.args.dry_run);
        assert!(!default_args.args.force);
        assert!(!default_args.args.install_service);
        assert!(!default_args.args.json);

        let custom = Wrapper::try_parse_from([
            "setup",
            "--config-dir",
            "/tmp/cfg",
            "--state-dir",
            "/tmp/state",
            "--repo",
            "acme/api",
            "--repo",
            "acme/web",
            "--bitbucket-repo",
            "ws/app",
            "--bitbucket-discover",
            "--bkt-context",
            "work",
            "--linear-team",
            "ENG",
            "--linear-workspace",
            "acme",
            "--linear-assignee-id",
            "usr_1",
            "--linear-discover",
            "--context",
            "work",
            "--policy",
            "assigned",
            "--user",
            "alice",
            "--checkout",
            "/tmp/repo",
            "--force",
            "--dry-run",
            "--install-service",
            "--service-dir",
            "/tmp/services",
            "--no-doctor",
            "--timeout-secs",
            "30",
            "--json",
        ])
        .map_err(|err| err.to_string())?;

        assert_eq!(custom.args.repo, vec!["acme/api", "acme/web"]);
        assert_eq!(custom.args.bitbucket_repo, vec!["ws/app"]);
        assert!(custom.args.bitbucket_discover);
        assert_eq!(custom.args.policy, SetupPolicy::Assigned);
        assert!(custom.args.no_doctor);
        assert_eq!(custom.args.timeout_secs, 30);
        assert!(custom.args.json);
        Ok(())
    }

    #[test]
    fn rejects_zero_timeout_and_invalid_policy() {
        assert!(Wrapper::try_parse_from(["setup", "--timeout-secs", "0"]).is_err());
        assert!(Wrapper::try_parse_from(["setup", "--policy", "unknown"]).is_err());
    }

    #[test]
    fn formats_dry_run_and_embedded_doctor_output() {
        let dry_outcome = SetupOutcome {
            dry_run: true,
            config_dir: PathBuf::from("/tmp/cfg"),
            config_path: PathBuf::from("/tmp/cfg/config.toml"),
            state_dir: PathBuf::from("/tmp/state"),
            config_toml: "version = 1\n".to_owned(),
            actions: vec![SetupAction {
                kind: SetupActionKind::WriteConfig,
                path: PathBuf::from("/tmp/cfg/config.toml"),
                status: SetupActionStatus::WouldWrite,
                detail: None,
            }],
            service_files: vec![RenderedServiceFile {
                path: PathBuf::from("/tmp/services/com.agent-supervisor.plist"),
                content: "<plist/>\n".to_owned(),
            }],
            activation_command: Some(
                "launchctl bootstrap gui/$(id -u) /tmp/services/com.agent-supervisor.plist"
                    .to_owned(),
            ),
            warnings: vec!["example warning".to_owned()],
            doctor: None,
        };
        let dry_text = format_outcome(&dry_outcome);
        assert!(dry_text.contains("Setup dry run (no files written):"));
        assert!(dry_text.contains("[would write] config: /tmp/cfg/config.toml"));
        assert!(dry_text.contains("Planned config.toml (/tmp/cfg/config.toml):"));
        assert!(dry_text.contains("version = 1\n"));
        assert!(
            dry_text.contains("Planned service unit (/tmp/services/com.agent-supervisor.plist):")
        );
        assert!(dry_text.contains("launchctl bootstrap"));

        let live_outcome = SetupOutcome {
            dry_run: false,
            service_files: Vec::new(),
            warnings: Vec::new(),
            doctor: Some(DoctorReport::from_checks(vec![DoctorCheck::pass(
                "env.platform",
                CheckCategory::Environment,
                "Platform",
                "macOS",
            )])),
            ..dry_outcome
        };
        let live_text = format_outcome(&live_outcome);
        assert!(live_text.contains("Setup complete:"));
        assert!(live_text.contains("Doctor verification:"));
        assert!(live_text.contains("[OK]   Platform: macOS"));
    }
}
