use std::{
    collections::BTreeMap,
    fs,
    path::{Component, Path, PathBuf},
};

use super::{ConfigError, ContextDefinition, fail};

pub const CONFIG_FILE_NAME: &str = "config.toml";

pub(crate) struct TrustedDirectory {
    root: PathBuf,
    worktrees: Vec<PathBuf>,
}

/// Canonicalizes and verifies that `path` is a directory outside any Git worktree.
///
/// # Errors
/// Returns a [`ConfigError`] if `path` cannot be canonicalized, is not a directory, or lies
/// inside a Git worktree.
fn validate_trusted_dir(path: &Path) -> Result<PathBuf, ConfigError> {
    let root = path.canonicalize().map_err(|error| {
        ConfigError(format!(
            "cannot read config directory {}: {error}",
            path.display()
        ))
    })?;
    if !root.is_dir() {
        return fail(format!(
            "config directory is not a directory: {}",
            root.display()
        ));
    }
    reject_git_worktree(&root)?;
    Ok(root)
}

/// Resolves a configured `secret_file` path without following a leaf symlink.
///
/// Relative paths are anchored inside `config_dir` and cannot traverse `..` or escape through a
/// symlinked parent directory. Both relative and absolute paths must reside outside Git worktrees
/// and declared analyzed worktrees.
///
/// # Errors
/// Returns a [`ConfigError`] for empty/traversal paths, unreadable parents, escapes, or worktree
/// locations.
pub fn resolve_secret_file_path(
    secret_file: &Path,
    config_dir: &Path,
    worktrees: &[PathBuf],
) -> Result<PathBuf, ConfigError> {
    if secret_file.as_os_str().is_empty()
        || secret_file
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return fail(format!(
            "invalid webhook secret_file path {:?}; parent traversal is forbidden",
            secret_file.display()
        ));
    }
    let Some(file_name) = secret_file.file_name() else {
        return fail(format!(
            "invalid webhook secret_file path {:?}; expected a file path",
            secret_file.display()
        ));
    };

    if secret_file.is_absolute() {
        reject_git_worktree(secret_file)?;
        if worktrees
            .iter()
            .any(|worktree| secret_file.starts_with(worktree))
        {
            return fail(format!(
                "webhook secret_file {} is inside analyzed worktree",
                secret_file.display()
            ));
        }
        let parent = secret_file.parent().ok_or_else(|| {
            ConfigError(format!(
                "invalid webhook secret_file path {:?}",
                secret_file.display()
            ))
        })?;
        let canonical_parent = parent.canonicalize().map_err(|error| {
            ConfigError(format!(
                "cannot resolve webhook secret_file directory {}: {error}",
                parent.display()
            ))
        })?;
        reject_git_worktree(&canonical_parent)?;
        if worktrees
            .iter()
            .any(|worktree| canonical_parent.starts_with(worktree))
        {
            return fail(format!(
                "webhook secret_file {} is inside analyzed worktree",
                secret_file.display()
            ));
        }
        return Ok(canonical_parent.join(file_name));
    }

    let canonical_root = validate_trusted_dir(config_dir)?;
    let joined = canonical_root.join(secret_file);
    let parent = joined.parent().unwrap_or(&canonical_root);
    let canonical_parent = parent.canonicalize().map_err(|error| {
        ConfigError(format!(
            "cannot resolve webhook secret_file {:?}: {error}",
            secret_file.display()
        ))
    })?;
    if !canonical_parent.starts_with(&canonical_root) {
        return fail(format!(
            "webhook secret_file {:?} escapes trusted config directory",
            secret_file.display()
        ));
    }
    reject_git_worktree(&canonical_parent)?;
    if worktrees
        .iter()
        .any(|worktree| canonical_parent.starts_with(worktree))
    {
        return fail(format!(
            "webhook secret_file {:?} is inside analyzed worktree",
            secret_file.display()
        ));
    }
    Ok(canonical_parent.join(file_name))
}

impl TrustedDirectory {
    pub(crate) fn open(path: &Path) -> Result<Self, ConfigError> {
        let root = validate_trusted_dir(path)?;
        Ok(Self {
            root,
            worktrees: Vec::new(),
        })
    }

    #[must_use]
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub(crate) fn worktrees(&self) -> &[PathBuf] {
        &self.worktrees
    }

    #[must_use]
    pub(crate) fn exists_in_root(&self, name: &str) -> bool {
        fs::symlink_metadata(self.root.join(name)).is_ok()
    }

    pub(crate) fn exclude_worktrees(
        &mut self,
        contexts: &BTreeMap<String, ContextDefinition>,
    ) -> Result<(), ConfigError> {
        for context in contexts.values() {
            for worktree in &context.worktrees {
                if !worktree.is_absolute() {
                    return fail("config.toml: worktrees must be absolute paths");
                }
                let worktree = worktree.canonicalize().map_err(|error| {
                    ConfigError(format!(
                        "cannot read worktree {}: {error}",
                        worktree.display()
                    ))
                })?;
                if self.root.starts_with(&worktree) {
                    return fail("trusted config directory must be outside analyzed worktrees");
                }
                self.worktrees.push(worktree);
            }
        }
        Ok(())
    }

    pub(crate) fn canonical_external_file(&self, path: &Path) -> Result<PathBuf, ConfigError> {
        if !path.is_absolute() {
            return fail("profile settings path must be absolute");
        }
        reject_git_worktree(path)?;
        let canonical = path.canonicalize().map_err(|error| {
            ConfigError(format!("cannot resolve profile settings path: {error}"))
        })?;
        if !canonical.is_file()
            || self
                .worktrees
                .iter()
                .any(|worktree| canonical.starts_with(worktree))
        {
            return fail("profile settings must be a file outside analyzed worktrees");
        }
        reject_git_worktree(&canonical)?;
        Ok(canonical)
    }

    pub(crate) fn read(&self, name: &str) -> Result<String, ConfigError> {
        let relative = Path::new(name);
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
        {
            return fail(format!("invalid trusted relative path {name:?}"));
        }
        let path = self
            .root
            .join(relative)
            .canonicalize()
            .map_err(|error| ConfigError(format!("cannot read {name:?}: {error}")))?;
        if !path.starts_with(&self.root) {
            return fail(format!("path {name:?} escapes trusted config directory"));
        }
        if self
            .worktrees
            .iter()
            .any(|worktree| path.starts_with(worktree))
        {
            return fail(format!("path {name:?} is inside analyzed worktree"));
        }
        reject_git_worktree(&path)?;
        fs::read_to_string(&path)
            .map_err(|error| ConfigError(format!("cannot read {name:?}: {error}")))
    }

    pub(crate) fn read_markdown_file(&self, name: &str) -> Result<String, ConfigError> {
        let candidate = Path::new(name);
        if candidate.as_os_str().is_empty() {
            return fail(format!("invalid trusted prompt file path {name:?}"));
        }
        if !has_markdown_extension(candidate) {
            return fail(format!(
                "prompt file {name:?} must reference a Markdown .md file"
            ));
        }
        let canonical = if candidate.is_absolute() {
            if candidate
                .components()
                .any(|part| matches!(part, Component::ParentDir))
            {
                return fail(format!(
                    "invalid trusted prompt file path {name:?}; parent traversal is forbidden"
                ));
            }
            reject_git_worktree(candidate)?;
            if self
                .worktrees
                .iter()
                .any(|worktree| candidate.starts_with(worktree))
            {
                return fail(format!("path {name:?} is inside analyzed worktree"));
            }
            candidate
                .canonicalize()
                .map_err(|error| ConfigError(format!("cannot read {name:?}: {error}")))?
        } else {
            if candidate
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
            {
                return fail(format!("invalid trusted relative path {name:?}"));
            }
            let resolved = self
                .root
                .join(candidate)
                .canonicalize()
                .map_err(|error| ConfigError(format!("cannot read {name:?}: {error}")))?;
            if !resolved.starts_with(&self.root) {
                return fail(format!("path {name:?} escapes trusted config directory"));
            }
            resolved
        };
        if !canonical.is_file() {
            return fail(format!("cannot read {name:?}: path is not a regular file"));
        }
        if !has_markdown_extension(&canonical) {
            return fail(format!(
                "prompt file {name:?} must resolve to a Markdown .md file"
            ));
        }
        if self
            .worktrees
            .iter()
            .any(|worktree| canonical.starts_with(worktree))
        {
            return fail(format!("path {name:?} is inside analyzed worktree"));
        }
        reject_git_worktree(&canonical)?;
        fs::read_to_string(&canonical)
            .map_err(|error| ConfigError(format!("cannot read {name:?}: {error}")))
    }
}

fn has_markdown_extension(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
}

fn reject_git_worktree(path: &Path) -> Result<(), ConfigError> {
    if path.ancestors().any(|parent| parent.join(".git").exists()) {
        return fail(format!(
            "trusted configuration must be outside worktrees: {}",
            path.display()
        ));
    }
    Ok(())
}
