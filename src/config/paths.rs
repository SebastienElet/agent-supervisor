use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use super::{ConfigError, SourceContexts, fail};

pub(super) struct TrustedDirectory {
    root: PathBuf,
    worktrees: Vec<PathBuf>,
}

impl TrustedDirectory {
    pub fn open(path: &Path) -> Result<Self, ConfigError> {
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
        Ok(Self {
            root,
            worktrees: Vec::new(),
        })
    }

    pub fn exclude_worktrees(&mut self, contexts: &SourceContexts) -> Result<(), ConfigError> {
        for scope in contexts
            .values()
            .flat_map(std::collections::BTreeMap::values)
        {
            for worktree in &scope.worktrees {
                if !worktree.is_absolute() {
                    return fail("sources.json: worktrees must be absolute paths");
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
