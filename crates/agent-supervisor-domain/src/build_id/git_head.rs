use std::{
    fs,
    path::{Path, PathBuf},
};

use super::validate::is_valid_build_id;

const MAX_SYMREF_DEPTH: usize = 4;
const SHORT_SHA_LEN: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResolvedBuildId {
    pub(super) build_id: Option<String>,
    pub(super) invalid_env: bool,
    pub(super) watched_paths: Vec<PathBuf>,
}

#[must_use]
pub(super) fn resolve_build_id(env_override: Option<&str>, start_dir: &Path) -> ResolvedBuildId {
    if let Some(raw) = env_override {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return ResolvedBuildId {
                build_id: None,
                invalid_env: false,
                watched_paths: Vec::new(),
            };
        }
        return if is_valid_build_id(trimmed) {
            ResolvedBuildId {
                build_id: Some(trimmed.to_owned()),
                invalid_env: false,
                watched_paths: Vec::new(),
            }
        } else {
            ResolvedBuildId {
                build_id: None,
                invalid_env: true,
                watched_paths: Vec::new(),
            }
        };
    }

    let mut watched_paths = Vec::new();
    let build_id = resolve_git_commit(start_dir, &mut watched_paths);
    ResolvedBuildId {
        build_id,
        invalid_env: false,
        watched_paths,
    }
}

fn resolve_git_commit(start_dir: &Path, watched_paths: &mut Vec<PathBuf>) -> Option<String> {
    let dot_git = start_dir
        .ancestors()
        .map(|dir| dir.join(".git"))
        .find(|candidate| candidate.exists())?;
    let (git_dir, common_dir) = resolve_git_dirs(&dot_git, watched_paths)?;
    let head_path = git_dir.join("HEAD");
    let mut current = fs::read_to_string(&head_path).ok()?.trim().to_owned();
    push_watched(watched_paths, head_path);

    for _ in 0..MAX_SYMREF_DEPTH {
        let Some(ref_name) = current.strip_prefix("ref:") else {
            return short_commit_sha(&current);
        };
        let ref_name = ref_name.trim();
        if !is_safe_ref_name(ref_name) {
            return None;
        }
        let local_ref = git_dir.join(ref_name);
        if let Ok(content) = fs::read_to_string(&local_ref) {
            push_watched(watched_paths, local_ref);
            content.trim().clone_into(&mut current);
            continue;
        }
        let shared_ref = common_dir.join(ref_name);
        if shared_ref != local_ref
            && let Ok(content) = fs::read_to_string(&shared_ref)
        {
            push_watched(watched_paths, shared_ref);
            content.trim().clone_into(&mut current);
            continue;
        }
        let packed_path = common_dir.join("packed-refs");
        let packed = fs::read_to_string(&packed_path).ok()?;
        push_watched(watched_paths, packed_path);
        if let Some(parent) = shared_ref.parent()
            && parent.is_dir()
        {
            push_watched(watched_paths, parent.to_path_buf());
        }
        return find_packed_ref(&packed, ref_name).and_then(|sha| short_commit_sha(&sha));
    }
    None
}

fn resolve_git_dirs(
    dot_git: &Path,
    watched_paths: &mut Vec<PathBuf>,
) -> Option<(PathBuf, PathBuf)> {
    if dot_git.is_dir() {
        return Some((dot_git.to_path_buf(), dot_git.to_path_buf()));
    }
    let pointer = fs::read_to_string(dot_git).ok()?;
    push_watched(watched_paths, dot_git.to_path_buf());
    let raw_gitdir = pointer.trim().strip_prefix("gitdir:")?.trim();
    if raw_gitdir.is_empty() {
        return None;
    }
    let git_dir = resolve_relative(dot_git.parent()?, Path::new(raw_gitdir));
    let commondir_path = git_dir.join("commondir");
    let common_dir = fs::read_to_string(&commondir_path).ok().map_or_else(
        || git_dir.clone(),
        |raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                git_dir.clone()
            } else {
                push_watched(watched_paths, commondir_path);
                resolve_relative(&git_dir, Path::new(trimmed))
            }
        },
    );
    Some((git_dir, common_dir))
}

fn resolve_relative(base: &Path, target: &Path) -> PathBuf {
    if target.is_absolute() {
        target.to_path_buf()
    } else {
        base.join(target)
    }
}

fn is_safe_ref_name(ref_name: &str) -> bool {
    !ref_name.is_empty()
        && !ref_name.starts_with('/')
        && !ref_name.contains('\\')
        && !ref_name.contains("..")
}

fn find_packed_ref(packed: &str, ref_name: &str) -> Option<String> {
    for line in packed.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('^') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let sha = parts.next()?;
        let name = parts.next()?;
        if name == ref_name && parts.next().is_none() {
            return Some(sha.to_owned());
        }
    }
    None
}

fn short_commit_sha(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if (trimmed.len() == 40 || trimmed.len() == 64)
        && trimmed.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        trimmed.get(..SHORT_SHA_LEN).map(str::to_ascii_lowercase)
    } else {
        None
    }
}

fn push_watched(watched_paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !watched_paths.contains(&path) {
        watched_paths.push(path);
    }
}
