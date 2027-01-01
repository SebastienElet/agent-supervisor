use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use serde_json::Value;

use super::super::AgentStartRequest;

/// Builds the real interactive CLI argv vector for a supervised Herdr Core agent launch.
///
/// # Errors
/// Returns a diagnostic if the harness is unsupported or any argument is invalid.
pub fn build_core_agent_argv(request: &AgentStartRequest<'_>) -> Result<Vec<String>, String> {
    let mut argv = match request.kind {
        "claude" => vec!["claude".to_owned()],
        // hc --skill requires --no-daemon for Codex so its commands stay inside hc.
        "codex" => vec!["codex".to_owned(), "--no-daemon".to_owned()],
        "agy" => vec!["agy".to_owned()],
        "cursor" => vec!["cursor-agent".to_owned()],
        other => return Err(format!("unsupported Herdr Core agent harness '{other}'")),
    };
    if let Some(model) = request.model {
        let trimmed = model.trim();
        if trimmed.is_empty() {
            return Err("agent model must not be empty".to_owned());
        }
        argv.push("--model".to_owned());
        argv.push(trimmed.to_owned());
    }
    if let Some(settings) = request.settings {
        argv.push("--settings".to_owned());
        argv.push(settings.to_string_lossy().into_owned());
    } else if request.kind == "claude" {
        // Claude Code skips OSC 7501 probing when user settings set CLAUDE_CODE_DISABLE_TERMINAL_TITLE unless --settings is passed.
        argv.push("--settings".to_owned());
        argv.push("{}".to_owned());
    }
    if let Some(session_id) = request.session_id {
        argv.push("--session-id".to_owned());
        argv.push(session_id.to_owned());
    }
    if let Some(prompt_file) = request.append_system_prompt_file {
        argv.push("--append-system-prompt-file".to_owned());
        argv.push(prompt_file.to_string_lossy().into_owned());
    }
    Ok(argv)
}

/// Resolves the Herdr App worktree checkout path (`<worktrees_root>/<repo>/<branch-slug>`).
///
/// # Errors
/// Returns a diagnostic if the worktrees directory, repository directory name, or branch is invalid.
pub fn resolve_worktree_checkout_path(
    explicit_root: Option<&Path>,
    repo_root: &Path,
    branch: &str,
) -> Result<PathBuf, String> {
    let root = match explicit_root {
        Some(path) => path.to_path_buf(),
        None => default_herdr_worktrees_dir()?,
    };
    if !root.is_absolute()
        || root
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(format!(
            "worktrees root must be an absolute path without '..': {}",
            root.display()
        ));
    }
    let repo_dir = repo_root
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .filter(|name| !name.is_empty() && *name != "." && *name != "..")
        .ok_or_else(|| format!("invalid repository checkout path: {}", repo_root.display()))?;
    let branch_slug = branch.replace('/', "-");
    if branch_slug.is_empty()
        || branch_slug == "."
        || branch_slug == ".."
        || branch_slug.contains("..")
        || branch_slug.contains('\\')
        || branch_slug
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(format!("invalid worktree branch name '{branch}'"));
    }
    Ok(root.join(repo_dir).join(branch_slug))
}

fn default_herdr_worktrees_dir() -> Result<PathBuf, String> {
    if let Some(configured) = configured_app_worktrees_dir() {
        return Ok(configured);
    }
    let home = std::env::var_os("HOME")
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is unavailable to resolve Herdr worktrees directory".to_owned())?;
    Ok(home.join(".herdr").join("worktrees"))
}

fn configured_app_worktrees_dir() -> Option<PathBuf> {
    let app_home = std::env::var_os("HERDR_APP_HOME")
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|val| !val.is_empty())
                .map(|home| PathBuf::from(home).join(".config").join("herdr-app"))
        })?;
    let raw = fs::read_to_string(app_home.join("settings.json")).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let dir = parsed
        .pointer("/worktrees/directory")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    if let Some(rest) = dir.strip_prefix("~/") {
        let home = std::env::var_os("HOME").filter(|val| !val.is_empty())?;
        return Some(PathBuf::from(home).join(rest));
    }
    if dir == "~" {
        return std::env::var_os("HOME")
            .filter(|val| !val.is_empty())
            .map(PathBuf::from);
    }
    let path = PathBuf::from(dir);
    path.is_absolute().then_some(path)
}
