use std::{collections::BTreeSet, path::PathBuf};

use agent_supervisor_process::herdr::ActiveWorktree;

use super::WebhookRoutingConfig;
use crate::path::{matches_any_root, normalized_paths};

pub(super) fn matching_worktree_contexts(
    routing: &WebhookRoutingConfig,
    worktree: &ActiveWorktree,
) -> BTreeSet<String> {
    let candidates = normalized_paths(
        [
            Some(worktree.checkout_path.as_path()),
            worktree.repo_root.as_deref(),
        ]
        .into_iter()
        .flatten(),
    );
    if candidates.is_empty() {
        return BTreeSet::new();
    }
    let mut matched = BTreeSet::new();
    for (context, paths) in &routing.context_worktrees {
        if matches_any_root(&candidates, paths.iter().map(PathBuf::as_path)) {
            matched.insert(context.clone());
        }
    }
    for (context, forges) in &routing.contexts {
        if matches_any_root(
            &candidates,
            forges
                .values()
                .flat_map(|scope| scope.worktrees.iter().map(PathBuf::as_path)),
        ) {
            matched.insert(context.clone());
        }
    }
    matched
}
