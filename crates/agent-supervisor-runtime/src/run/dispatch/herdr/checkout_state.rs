use std::{
    io,
    path::{Path, PathBuf},
};

use agent_supervisor_domain::{
    ErrorCode, Forge, HerdrId, NonEmptyText, PartialError, PartialErrorScope,
};
use agent_supervisor_process::git::GitDispatchPort;

use super::sanitize_reason_value;
use crate::run::{RunError, dispatch::error};

pub(super) const MISSING_CHECKOUT_CODE: &str = "herdr_checkout_missing";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkspaceCheckoutState {
    Missing,
    Existing,
    Inaccessible,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkspaceCheckoutInspection {
    Matched,
    Unmatched,
    Missing { path: String },
    Error { path: String, detail: String },
}

#[must_use]
pub(crate) fn workspace_checkout_state(path: &str) -> WorkspaceCheckoutState {
    let checkout = Path::new(path);
    if !checkout.is_absolute() {
        return WorkspaceCheckoutState::Inaccessible;
    }
    match std::fs::symlink_metadata(checkout) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => WorkspaceCheckoutState::Missing,
        Err(_) => WorkspaceCheckoutState::Inaccessible,
        Ok(_) => WorkspaceCheckoutState::Existing,
    }
}

pub(crate) fn inspect_workspace_checkout(
    git: &dyn GitDispatchPort,
    path: &str,
    forge: Forge,
    repository: &str,
    matches_branch: impl FnOnce(&str) -> bool,
) -> WorkspaceCheckoutInspection {
    let current = match git.current_branch(path) {
        Ok(branch) => branch,
        Err(detail) => return classify_checkout_error(path, detail),
    };
    if !matches_branch(&current) {
        return WorkspaceCheckoutInspection::Unmatched;
    }
    match git.repository_matches(path, forge, repository) {
        Ok(true) => WorkspaceCheckoutInspection::Matched,
        Ok(false) => WorkspaceCheckoutInspection::Unmatched,
        Err(detail) => classify_checkout_error(path, detail),
    }
}

fn classify_checkout_error(path: &str, detail: String) -> WorkspaceCheckoutInspection {
    if workspace_checkout_state(path) == WorkspaceCheckoutState::Missing {
        WorkspaceCheckoutInspection::Missing {
            path: path.to_owned(),
        }
    } else {
        WorkspaceCheckoutInspection::Error {
            path: path.to_owned(),
            detail,
        }
    }
}

pub(super) fn missing_checkout_partial_error(
    workspace_id: Option<&str>,
    path: &str,
) -> Result<PartialError, RunError> {
    let parsed_id = workspace_id.and_then(|raw| HerdrId::parse(raw).ok());
    let ws_label = parsed_id
        .as_ref()
        .map_or("unknown", HerdrId::as_str)
        .to_owned();
    let display = sanitize_reason_value(path);
    let scope = parsed_id.map_or(PartialErrorScope::Adapter, |workspace_id| {
        PartialErrorScope::HerdrWorkspace { workspace_id }
    });
    let code = ErrorCode::parse(MISSING_CHECKOUT_CODE)
        .map_err(|err| error(format!("invalid missing checkout error code: {err}")))?;
    let message = NonEmptyText::parse(format!(
        "skipped Herdr workspace '{ws_label}' whose checkout '{display}' does not exist"
    ))
    .map_err(|err| error(format!("invalid missing checkout diagnostic: {err}")))?;
    Ok(PartialError::new(scope, Some(code), message))
}

pub(super) fn is_prunable_linked_worktree(
    git_port: &dyn GitDispatchPort,
    cwd: &Path,
    path: &Path,
) -> bool {
    git_port.list_worktrees(cwd).is_ok_and(|trees| {
        trees
            .iter()
            .skip(1)
            .any(|tree| tree.prunable && !tree.locked && same_path(&tree.path, path))
    })
}

pub(super) fn same_path(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (normalize_path(left), normalize_path(right)) {
        (Some(l), Some(r)) => l == r,
        _ => false,
    }
}

fn normalize_path(path: &Path) -> Option<PathBuf> {
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        match current.canonicalize() {
            Ok(mut resolved) => {
                for component in missing.into_iter().rev() {
                    resolved.push(component);
                }
                return Some(resolved);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let name = current.file_name()?;
                missing.push(name);
                current = current.parent()?;
            }
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests;
