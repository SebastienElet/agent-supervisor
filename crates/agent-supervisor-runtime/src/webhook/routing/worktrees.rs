use std::{
    collections::BTreeSet,
    fs,
    path::{Component, Path, PathBuf},
};

use agent_supervisor_process::herdr::ActiveWorktree;

use super::WebhookRoutingConfig;

pub(super) fn matching_worktree_contexts(
    routing: &WebhookRoutingConfig,
    worktree: &ActiveWorktree,
) -> BTreeSet<String> {
    let candidates: Vec<PathBuf> = [
        Some(worktree.checkout_path.as_path()),
        worktree.repo_root.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter_map(normalize_match_path)
    .collect();
    if candidates.is_empty() {
        return BTreeSet::new();
    }
    let mut matched = BTreeSet::new();
    for (context, paths) in &routing.context_worktrees {
        let configured: Vec<PathBuf> = paths
            .iter()
            .filter_map(|path| normalize_match_path(path))
            .collect();
        if candidates
            .iter()
            .any(|candidate| configured.iter().any(|root| candidate.starts_with(root)))
        {
            matched.insert(context.clone());
        }
    }
    for (context, forges) in &routing.contexts {
        let configured: Vec<PathBuf> = forges
            .values()
            .flat_map(|scope| scope.worktrees.iter())
            .filter_map(|path| normalize_match_path(path))
            .collect();
        if candidates
            .iter()
            .any(|candidate| configured.iter().any(|root| candidate.starts_with(root)))
        {
            matched.insert(context.clone());
        }
    }
    matched
}

fn normalize_match_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    if let Ok(canonical) = fs::canonicalize(path) {
        return has_normal_component(&canonical).then_some(canonical);
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return None;
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        if !matches!(component, Component::CurDir) {
            clean.push(component.as_os_str());
        }
    }
    let resolved = canonicalize_existing_ancestor(&clean);
    has_normal_component(&resolved).then_some(resolved)
}

fn canonicalize_existing_ancestor(path: &Path) -> PathBuf {
    let mut suffix = Vec::new();
    let mut current = path;
    while let Some(parent) = current.parent() {
        if let Some(name) = current.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(canonical_parent) = fs::canonicalize(parent) {
            let mut resolved = canonical_parent;
            for part in suffix.into_iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        current = parent;
    }
    path.to_path_buf()
}

fn has_normal_component(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::Normal(_)))
}
