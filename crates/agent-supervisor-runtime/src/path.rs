use std::{
    fs,
    path::{Component, Path, PathBuf},
};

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

pub(crate) fn normalized_paths<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Vec<PathBuf> {
    paths.into_iter().filter_map(normalize_match_path).collect()
}

pub(crate) fn matches_any_root<'a>(
    candidates: &[PathBuf],
    roots: impl IntoIterator<Item = &'a Path>,
) -> bool {
    roots
        .into_iter()
        .filter_map(normalize_match_path)
        .any(|root| {
            candidates
                .iter()
                .any(|candidate| candidate.starts_with(&root))
        })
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
