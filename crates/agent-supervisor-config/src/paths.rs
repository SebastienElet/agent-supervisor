use std::{
    collections::BTreeMap,
    fs,
    path::{Component, Path, PathBuf},
};

use super::{ConfigError, ContextDefinition, fail};

pub const CONFIG_FILE_NAME: &str = "config.toml";
pub const LEGACY_CONFIG_FILES: &[&str] = &["sources.toml", "workflows.toml", "sources.json"];

pub struct TrustedDirectory {
    root: PathBuf,
    worktrees: Vec<PathBuf>,
}

/// Returns the legacy configuration filenames currently present in `dir`.
#[must_use]
pub fn detect_legacy_files(dir: &Path) -> Vec<&'static str> {
    LEGACY_CONFIG_FILES
        .iter()
        .copied()
        .filter(|name| fs::symlink_metadata(dir.join(name)).is_ok())
        .collect()
}

/// Returns `true` if `path` explicitly names a legacy config file (`sources.toml`,
/// `workflows.toml`, `sources.json`, or any `.json` file).
#[must_use]
pub fn is_legacy_config_path(path: &Path) -> bool {
    if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
    {
        return true;
    }
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| matches!(name, "sources.toml" | "workflows.toml" | "sources.json"))
}

/// Formats a consistent migration hint when legacy config files exist without `config.toml`.
#[must_use]
pub fn legacy_migration_hint(dir: &Path, legacy_files: &[&str]) -> String {
    format!(
        "legacy configuration ({}) found in {} without {CONFIG_FILE_NAME}; run `agent-supervisor migrate --config-dir {}` to convert to {CONFIG_FILE_NAME}",
        legacy_files.join(", "),
        dir.display(),
        dir.display(),
    )
}

/// Canonicalizes and verifies that `path` is a directory outside any Git worktree.
///
/// # Errors
/// Returns a [`ConfigError`] if `path` cannot be canonicalized, is not a directory, or lies
/// inside a Git worktree.
pub fn validate_trusted_dir(path: &Path) -> Result<PathBuf, ConfigError> {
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
    pub fn open(path: &Path) -> Result<Self, ConfigError> {
        let root = validate_trusted_dir(path)?;
        Ok(Self {
            root,
            worktrees: Vec::new(),
        })
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn worktrees(&self) -> &[PathBuf] {
        &self.worktrees
    }

    #[must_use]
    pub fn exists_in_root(&self, name: &str) -> bool {
        fs::symlink_metadata(self.root.join(name)).is_ok()
    }

    pub fn exclude_worktrees(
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

    pub fn canonical_external_file(&self, path: &Path) -> Result<PathBuf, ConfigError> {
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

    pub fn read(&self, name: &str) -> Result<String, ConfigError> {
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
