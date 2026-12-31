use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use super::{
    model::{CheckCategory, DoctorCheck},
    probes::DoctorProbe,
};

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSchedulerUnit {
    binary: Option<PathBuf>,
    path_entries: Option<Vec<PathBuf>>,
}

pub(super) fn check_scheduler(
    probe: &dyn DoctorProbe,
    required_tool_dirs: &BTreeSet<PathBuf>,
) -> Vec<DoctorCheck> {
    let home_path = probe
        .env_var_os("HOME")
        .filter(|val| !val.is_empty())
        .map(PathBuf::from);
    let os = probe.os_name();

    if os == "macos" {
        let Some(home) = home_path.as_deref() else {
            return vec![DoctorCheck::skip(
                "scheduler.service",
                CheckCategory::Scheduler,
                "Scheduler service",
                "Skipped (HOME is unset)",
            )];
        };
        return check_launch_agents(probe, home, required_tool_dirs);
    }
    if os == "linux" {
        return check_systemd_user(probe, home_path.as_deref(), required_tool_dirs);
    }

    vec![DoctorCheck::skip(
        "scheduler.service",
        CheckCategory::Scheduler,
        "Scheduler service",
        format!("No scheduler check defined for platform `{os}`"),
    )]
}

fn check_launch_agents(
    probe: &dyn DoctorProbe,
    home: &Path,
    required_tool_dirs: &BTreeSet<PathBuf>,
) -> Vec<DoctorCheck> {
    let agents_dir = home.join("Library/LaunchAgents");
    let Ok(entries) = probe.list_dir(&agents_dir) else {
        return vec![DoctorCheck::skip(
            "scheduler.launchd",
            CheckCategory::Scheduler,
            "LaunchAgent",
            "No LaunchAgent plist installed",
        )];
    };

    let plists: Vec<PathBuf> = entries
        .into_iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.contains("agent-supervisor")
                        && Path::new(name)
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("plist"))
                })
        })
        .collect();

    if plists.is_empty() {
        return vec![DoctorCheck::skip(
            "scheduler.launchd",
            CheckCategory::Scheduler,
            "LaunchAgent",
            "No LaunchAgent plist matching *agent-supervisor*.plist found",
        )];
    }

    let mut checks = Vec::new();
    for plist_path in plists {
        let name = plist_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("launchd.plist");
        let id = format!("scheduler.launchd.{name}");
        let label = format!("LaunchAgent ({name})");
        match probe.read_to_string(&plist_path) {
            Ok(content) => {
                let parsed = parse_launchd_plist(&content);
                checks.push(evaluate_unit(
                    probe,
                    &id,
                    &label,
                    &plist_path,
                    &parsed,
                    required_tool_dirs,
                ));
            }
            Err(error) => checks.push(DoctorCheck::warn(
                id,
                CheckCategory::Scheduler,
                label,
                error,
                format!("Verify read permissions on {}", plist_path.display()),
            )),
        }
    }
    checks
}

fn check_systemd_user(
    probe: &dyn DoctorProbe,
    home: Option<&Path>,
    required_tool_dirs: &BTreeSet<PathBuf>,
) -> Vec<DoctorCheck> {
    let Some(unit_path) = resolve_systemd_unit_path(probe, home) else {
        return vec![DoctorCheck::skip(
            "scheduler.service",
            CheckCategory::Scheduler,
            "Scheduler service",
            "Skipped (HOME and XDG_CONFIG_HOME are unset)",
        )];
    };
    if !probe.is_file(&unit_path) {
        return vec![DoctorCheck::skip(
            "scheduler.systemd",
            CheckCategory::Scheduler,
            "systemd user unit",
            format!("No systemd user unit found at {}", unit_path.display()),
        )];
    }

    match probe.read_to_string(&unit_path) {
        Ok(content) => {
            let parsed = parse_systemd_unit(&content, home);
            vec![evaluate_unit(
                probe,
                "scheduler.systemd",
                "systemd user unit",
                &unit_path,
                &parsed,
                required_tool_dirs,
            )]
        }
        Err(error) => vec![DoctorCheck::warn(
            "scheduler.systemd",
            CheckCategory::Scheduler,
            "systemd user unit",
            error,
            format!("Verify read permissions on {}", unit_path.display()),
        )],
    }
}

fn resolve_systemd_unit_path(probe: &dyn DoctorProbe, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(xdg) = probe
        .env_var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
    {
        let xdg_path = PathBuf::from(xdg);
        if xdg_path.is_absolute() {
            return Some(xdg_path.join("systemd/user/agent-supervisor.service"));
        }
    }
    home.map(|dir| dir.join(".config/systemd/user/agent-supervisor.service"))
}

fn evaluate_unit(
    probe: &dyn DoctorProbe,
    id: &str,
    label: &str,
    unit_path: &Path,
    unit: &ParsedSchedulerUnit,
    required_tool_dirs: &BTreeSet<PathBuf>,
) -> DoctorCheck {
    let mut issues = Vec::new();
    let mut hints = Vec::new();

    if let Some(binary) = &unit.binary {
        if !probe.path_exists(binary) {
            issues.push(format!("configured binary {} not found", binary.display()));
            hints.push(format!(
                "Update {} to point to the installed agent-supervisor binary",
                unit_path.display()
            ));
        }
    } else {
        issues.push("could not determine executable path in service unit".to_owned());
        hints.push(format!(
            "Check ProgramArguments/ExecStart in {}",
            unit_path.display()
        ));
    }

    match &unit.path_entries {
        Some(configured_dirs) => {
            let missing_dirs: Vec<String> = required_tool_dirs
                .iter()
                .filter(|req| !path_list_contains(configured_dirs, req))
                .map(|dir| dir.display().to_string())
                .collect();
            if !missing_dirs.is_empty() {
                issues.push(format!(
                    "service PATH omits required tool dir(s): {}",
                    missing_dirs.join(", ")
                ));
                hints.push(format!(
                    "Add {} to PATH in {}",
                    missing_dirs.join(":"),
                    unit_path.display()
                ));
            }
        }
        None => {
            if !required_tool_dirs.is_empty() {
                issues.push("service unit does not configure PATH".to_owned());
                hints.push(format!(
                    "Set PATH in {} to include all required tool directories",
                    unit_path.display()
                ));
            }
        }
    }

    if issues.is_empty() {
        DoctorCheck::pass(
            id,
            CheckCategory::Scheduler,
            label,
            format!(
                "{} binary and PATH cover detected required tools",
                unit_path.display()
            ),
        )
    } else {
        DoctorCheck::warn(
            id,
            CheckCategory::Scheduler,
            label,
            issues.join("; "),
            hints.join("; "),
        )
    }
}

fn path_list_contains(configured: &[PathBuf], target: &Path) -> bool {
    let normalized_target = target
        .canonicalize()
        .unwrap_or_else(|_| target.to_path_buf());
    configured.iter().any(|dir| {
        if dir == target {
            return true;
        }
        dir.canonicalize()
            .is_ok_and(|canonical| canonical == normalized_target)
    })
}

fn parse_launchd_plist(content: &str) -> ParsedSchedulerUnit {
    let binary = extract_plist_key_section(content, "ProgramArguments")
        .and_then(|after_key| extract_first_xml_tag_value(after_key, "string"))
        .map(unescape_xml)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let path_entries = extract_plist_key_section(content, "EnvironmentVariables")
        .and_then(|env_section| extract_plist_key_section(env_section, "PATH"))
        .and_then(|after_path_key| extract_first_xml_tag_value(after_path_key, "string"))
        .map(unescape_xml)
        .map(|raw| std::env::split_paths(&raw).collect());
    ParsedSchedulerUnit {
        binary,
        path_entries,
    }
}

fn unescape_xml(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(amp) = rest.find('&') {
        if let Some(prefix) = rest.get(..amp) {
            out.push_str(prefix);
        }
        let Some(after_amp) = rest.get(amp..) else {
            break;
        };
        if let Some(tail) = after_amp.strip_prefix("&amp;") {
            out.push('&');
            rest = tail;
        } else if let Some(tail) = after_amp.strip_prefix("&lt;") {
            out.push('<');
            rest = tail;
        } else if let Some(tail) = after_amp.strip_prefix("&gt;") {
            out.push('>');
            rest = tail;
        } else if let Some(tail) = after_amp.strip_prefix("&quot;") {
            out.push('"');
            rest = tail;
        } else if let Some(tail) = after_amp.strip_prefix("&apos;") {
            out.push('\'');
            rest = tail;
        } else {
            out.push('&');
            rest = after_amp.get(1..).unwrap_or("");
        }
    }
    out.push_str(rest);
    out
}

fn extract_plist_key_section<'a>(content: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("<key>{key}</key>");
    let pos = content.find(&needle)?;
    content.get(pos.saturating_add(needle.len())..)
}

fn extract_first_xml_tag_value<'a>(section: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = section.find(&open)?.saturating_add(open.len());
    let rest = section.get(start..)?;
    let end = rest.find(&close)?;
    let value = rest.get(..end)?.trim();
    (!value.is_empty()).then_some(value)
}

fn parse_systemd_unit(content: &str, home: Option<&Path>) -> ParsedSchedulerUnit {
    let home_str = home.map(|dir| dir.to_string_lossy().into_owned());
    let mut binary = None;
    let mut path_entries = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("ExecStart=") {
            let trimmed = rest.trim().trim_start_matches(['-', '@', '+', '!', ':']);
            let tokens = parse_systemd_tokens(trimmed, home_str.as_deref());
            if let Some(bin) = tokens.into_iter().next().filter(|token| !token.is_empty()) {
                binary = Some(PathBuf::from(bin));
            }
        } else if let Some(rest) = line.strip_prefix("Environment=") {
            for token in parse_systemd_tokens(rest.trim(), home_str.as_deref()) {
                if let Some(path_val) = token.strip_prefix("PATH=") {
                    path_entries = Some(std::env::split_paths(path_val).collect());
                }
            }
        }
    }

    ParsedSchedulerUnit {
        binary,
        path_entries,
    }
}

fn parse_systemd_tokens(input: &str, home: Option<&str>) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars();

    while let Some(ch) = chars.next() {
        match quote {
            Some(delim) => {
                if ch == delim {
                    quote = None;
                } else if ch == '\\' && delim == '"' {
                    if let Some(escaped) = chars.next() {
                        current.push(escaped);
                    }
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch.is_whitespace() {
                    if in_token {
                        tokens.push(expand_systemd_specifiers(&current, home));
                        current.clear();
                        in_token = false;
                    }
                } else if ch == '"' || ch == '\'' {
                    in_token = true;
                    quote = Some(ch);
                } else if ch == '\\' {
                    in_token = true;
                    if let Some(escaped) = chars.next() {
                        current.push(escaped);
                    }
                } else {
                    in_token = true;
                    current.push(ch);
                }
            }
        }
    }
    if in_token {
        tokens.push(expand_systemd_specifiers(&current, home));
    }
    tokens
}

fn expand_systemd_specifiers(value: &str, home: Option<&str>) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '%' {
            match chars.peek().copied() {
                Some('%') => {
                    chars.next();
                    out.push('%');
                }
                Some('h') => {
                    chars.next();
                    if let Some(home_dir) = home {
                        out.push_str(home_dir);
                    } else {
                        out.push_str("%h");
                    }
                }
                _ => out.push('%'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}
