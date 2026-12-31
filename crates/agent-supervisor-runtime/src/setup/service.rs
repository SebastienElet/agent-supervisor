use std::{
    collections::BTreeSet,
    env,
    fmt::Write as _,
    fs,
    path::{Component, Path, PathBuf},
};

use agent_supervisor_config::CONFIG_FILE_NAME;

use super::{
    fs_ops::write_file_atomic,
    model::{
        DetectedEnvironment, RenderedServiceFile, ServicePlan, ServiceTarget, SetupAction,
        SetupActionKind, SetupActionStatus, SetupDefaults, SetupRequest,
    },
};

pub const LAUNCHD_LABEL: &str = "com.agent-supervisor";
pub const LAUNCHD_PLIST_FILE: &str = "com.agent-supervisor.plist";
pub const SYSTEMD_SERVICE_FILE: &str = "agent-supervisor.service";
pub const SYSTEMD_TIMER_FILE: &str = "agent-supervisor.timer";
pub const SYSTEMD_ACTIVATION_COMMAND: &str =
    "systemctl --user daemon-reload && systemctl --user enable --now agent-supervisor.timer";

const LAUNCHD_STANDARD_PATH: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"];
const SYSTEMD_STANDARD_PATH: &[&str] = &["/usr/local/bin", "/usr/bin", "/bin"];

#[must_use]
pub fn default_service_dir(target: ServiceTarget) -> Option<PathBuf> {
    match target {
        ServiceTarget::Launchd => env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(|home| PathBuf::from(home).join("Library").join("LaunchAgents")),
        ServiceTarget::Systemd => {
            if let Some(xdg_config) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
                let xdg_path = Path::new(&xdg_config);
                if xdg_path.is_absolute() {
                    return Some(xdg_path.join("systemd").join("user"));
                }
            }
            env::var_os("HOME")
                .filter(|home| !home.is_empty())
                .map(|home| {
                    PathBuf::from(home)
                        .join(".config")
                        .join("systemd")
                        .join("user")
                })
        }
    }
}

/// Escapes XML special characters for plist text elements.
#[must_use]
pub fn escape_xml(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Composes a deduplicated `PATH` string combining detected tool directories with standard
/// platform directories.
///
/// # Errors
/// Returns an error if any directory path is not valid UTF-8 or contains control characters or
/// path separators (`:`).
pub fn compose_service_path(
    tool_dirs: &[PathBuf],
    target: ServiceTarget,
) -> Result<String, String> {
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    for dir in tool_dirs {
        let rendered = path_to_clean_str(dir, "tool directory")?;
        if rendered.contains(':') {
            return Err(format!(
                "tool directory path {rendered:?} must not contain ':'"
            ));
        }
        if !rendered.is_empty() && seen.insert(rendered.to_owned()) {
            entries.push(rendered.to_owned());
        }
    }
    let defaults = match target {
        ServiceTarget::Launchd => LAUNCHD_STANDARD_PATH,
        ServiceTarget::Systemd => SYSTEMD_STANDARD_PATH,
    };
    for dir in defaults {
        if seen.insert((*dir).to_owned()) {
            entries.push((*dir).to_owned());
        }
    }
    Ok(entries.join(":"))
}

/// Renders platform service unit files and the activation command without touching disk.
///
/// # Errors
/// Returns an error if the target service directory cannot be resolved, or if paths are empty or
/// contain invalid UTF-8 or control characters.
pub fn render_service_plan(
    req: &SetupRequest,
    detected: &DetectedEnvironment,
    target: ServiceTarget,
    defaults: &SetupDefaults,
) -> Result<ServicePlan, String> {
    let resolved_binary =
        if detected.binary_path.is_relative() && detected.binary_path.components().count() > 1 {
            absolutize_path(&detected.binary_path)?
        } else {
            detected.binary_path.clone()
        };
    let binary = path_to_clean_str(&resolved_binary, "binary")?;
    if binary.is_empty() {
        return Err("binary path must not be empty".to_owned());
    }

    let config_dir = absolutize_path(&req.config_dir)?;
    let state_dir = absolutize_path(&req.state_dir)?;
    let service_dir = req
        .service_dir
        .clone()
        .or_else(|| defaults.service_dir.clone())
        .ok_or_else(|| {
            "unable to determine service unit directory; specify --service-dir PATH".to_owned()
        })?;
    let service_dir = absolutize_path(&service_dir)?;

    let args = build_program_arguments(&config_dir, &state_dir, binary, defaults)?;
    let path_env = compose_service_path(&detected.tool_dirs, target)?;

    match target {
        ServiceTarget::Launchd => {
            let plist_path = service_dir.join(LAUNCHD_PLIST_FILE);
            let logs_dir = state_dir.join("logs");
            let stdout_log = logs_dir.join("agent-supervisor.log");
            let stderr_log = logs_dir.join("agent-supervisor.err.log");
            let stdout_path = path_to_clean_str(&stdout_log, "launchd stdout log")?;
            let stderr_path = path_to_clean_str(&stderr_log, "launchd stderr log")?;
            let content = render_launchd_plist(&args, &path_env, stdout_path, stderr_path);
            let activation_command = format!(
                "launchctl bootstrap gui/$(id -u) {}",
                shell_quote_path(&plist_path)
            );
            Ok(ServicePlan {
                target,
                files: vec![RenderedServiceFile {
                    path: plist_path,
                    content,
                }],
                activation_command,
            })
        }
        ServiceTarget::Systemd => {
            let service_path = service_dir.join(SYSTEMD_SERVICE_FILE);
            let timer_path = service_dir.join(SYSTEMD_TIMER_FILE);
            let service_content = render_systemd_service(&args, &path_env);
            let timer_content = render_systemd_timer();
            Ok(ServicePlan {
                target,
                files: vec![
                    RenderedServiceFile {
                        path: service_path,
                        content: service_content,
                    },
                    RenderedServiceFile {
                        path: timer_path,
                        content: timer_content,
                    },
                ],
                activation_command: SYSTEMD_ACTIVATION_COMMAND.to_owned(),
            })
        }
    }
}

/// Applies a [`ServicePlan`] to disk using atomic writes, respecting `force` and `dry_run`.
///
/// # Errors
/// Returns an error if creating directories or writing unit files fails.
pub fn apply_service_plan(
    plan: &ServicePlan,
    state_dir: &Path,
    force: bool,
    dry_run: bool,
) -> Result<Vec<SetupAction>, String> {
    let mut actions = Vec::new();
    if dry_run {
        for file in &plan.files {
            let exists = fs::symlink_metadata(&file.path).is_ok();
            let status = if exists && !force {
                SetupActionStatus::WouldPreserve
            } else {
                SetupActionStatus::WouldWrite
            };
            actions.push(SetupAction {
                kind: SetupActionKind::WriteServiceUnit,
                path: file.path.clone(),
                status,
                detail: None,
            });
        }
        return Ok(actions);
    }

    if plan.target == ServiceTarget::Launchd {
        let logs_dir = state_dir.join("logs");
        fs::create_dir_all(&logs_dir).map_err(|error| {
            format!(
                "failed to create launchd log directory {}: {error}",
                logs_dir.display()
            )
        })?;
    }

    for file in &plan.files {
        let exists = fs::symlink_metadata(&file.path).is_ok();
        if exists && !force {
            actions.push(SetupAction {
                kind: SetupActionKind::WriteServiceUnit,
                path: file.path.clone(),
                status: SetupActionStatus::Preserved,
                detail: None,
            });
            continue;
        }
        write_file_atomic(&file.path, file.content.as_bytes())?;
        actions.push(SetupAction {
            kind: SetupActionKind::WriteServiceUnit,
            path: file.path.clone(),
            status: SetupActionStatus::Written,
            detail: None,
        });
    }
    Ok(actions)
}

fn build_program_arguments(
    config_dir: &Path,
    state_dir: &Path,
    binary: &str,
    defaults: &SetupDefaults,
) -> Result<Vec<String>, String> {
    let mut args = vec![binary.to_owned(), "run".to_owned()];
    let default_config = defaults.config_dir.as_deref().map(normalize_lexical_path);
    let include_config = default_config
        .as_deref()
        .is_none_or(|default_dir| default_dir != config_dir);
    if include_config {
        let config_file = config_dir.join(CONFIG_FILE_NAME);
        let rendered = path_to_clean_str(&config_file, "config file")?;
        args.push("--config".to_owned());
        args.push(rendered.to_owned());
    }

    let default_state = defaults.state_dir.as_deref().map(normalize_lexical_path);
    let include_state = default_state
        .as_deref()
        .is_none_or(|default_dir| default_dir != state_dir);
    if include_state {
        let rendered = path_to_clean_str(state_dir, "state directory")?;
        args.push("--state-dir".to_owned());
        args.push(rendered.to_owned());
    }
    Ok(args)
}

fn absolutize_path(path: &Path) -> Result<PathBuf, String> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        let cwd = env::current_dir()
            .map_err(|error| format!("failed to resolve current directory: {error}"))?;
        cwd.join(path)
    };
    Ok(normalize_lexical_path(&joined))
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                out.push(component.as_os_str());
            }
        }
    }
    out
}

fn render_launchd_plist(
    args: &[String],
    path_env: &str,
    stdout_path: &str,
    stderr_path: &str,
) -> String {
    let mut out = String::new();
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str(
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
    );
    out.push_str("<plist version=\"1.0\">\n<dict>\n");
    let _ = writeln!(
        out,
        "    <key>Label</key>\n    <string>{}</string>",
        escape_xml(LAUNCHD_LABEL)
    );
    out.push_str("    <key>ProgramArguments</key>\n    <array>\n");
    for arg in args {
        let _ = writeln!(out, "        <string>{}</string>", escape_xml(arg));
    }
    out.push_str("    </array>\n");
    out.push_str("    <key>EnvironmentVariables</key>\n    <dict>\n");
    let _ = writeln!(
        out,
        "        <key>PATH</key>\n        <string>{}</string>",
        escape_xml(path_env)
    );
    out.push_str("    </dict>\n");
    out.push_str("    <key>StartInterval</key>\n    <integer>120</integer>\n");
    out.push_str("    <key>RunAtLoad</key>\n    <true/>\n");
    let _ = writeln!(
        out,
        "    <key>StandardOutPath</key>\n    <string>{}</string>",
        escape_xml(stdout_path)
    );
    let _ = writeln!(
        out,
        "    <key>StandardErrorPath</key>\n    <string>{}</string>",
        escape_xml(stderr_path)
    );
    out.push_str("</dict>\n</plist>\n");
    out
}

fn render_systemd_service(args: &[String], path_env: &str) -> String {
    let env_assignment = format_systemd_env_assignment("PATH", path_env);
    let exec_start = args
        .iter()
        .map(|arg| format_systemd_exec_arg(arg))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "[Unit]\nDescription=Agent Supervisor pass\n\n[Service]\nType=oneshot\nEnvironment={env_assignment}\nExecStart={exec_start}\n"
    )
}

fn render_systemd_timer() -> String {
    "[Unit]\nDescription=Run Agent Supervisor every 2 minutes\n\n[Timer]\nOnBootSec=1min\nOnUnitActiveSec=2min\nPersistent=false\n\n[Install]\nWantedBy=timers.target\n".to_owned()
}

fn format_systemd_env_assignment(key: &str, value: &str) -> String {
    let escaped_specifiers = value.replace('%', "%%");
    let needs_quotes = escaped_specifiers
        .chars()
        .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '\\'));
    if !needs_quotes {
        return format!("{key}={escaped_specifiers}");
    }
    let escaped = escaped_specifiers
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!("\"{key}={escaped}\"")
}

fn format_systemd_exec_arg(arg: &str) -> String {
    let escaped_specifiers = arg.replace('%', "%%");
    let needs_quotes = escaped_specifiers.is_empty()
        || escaped_specifiers
            .chars()
            .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '\\' | ';' | '$'));
    if !needs_quotes {
        return escaped_specifiers;
    }
    let escaped = escaped_specifiers
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn shell_quote_path(path: &Path) -> String {
    let rendered = path.display().to_string();
    let is_simple = !rendered.is_empty()
        && rendered.chars().all(|ch| {
            ch.is_ascii_alphanumeric() || matches!(ch, '/' | '.' | '-' | '_' | '+' | '@')
        });
    if is_simple {
        return rendered;
    }
    let escaped = rendered.replace('\'', "'\\''");
    format!("'{escaped}'")
}

fn path_to_clean_str<'a>(path: &'a Path, label: &str) -> Result<&'a str, String> {
    let rendered = path
        .to_str()
        .ok_or_else(|| format!("{label} path {} is not valid UTF-8", path.display()))?;
    if rendered.chars().any(|ch| matches!(ch, '\n' | '\r' | '\0')) {
        return Err(format!(
            "{label} path {rendered:?} contains unsupported control characters"
        ));
    }
    Ok(rendered)
}
