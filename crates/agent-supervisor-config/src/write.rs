use std::{
    env, fmt,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use super::{CONFIG_FILE_NAME, ConfigDocument, ConfigError, WorkflowConfig};

const MAX_TEMP_FILE_ATTEMPTS: usize = 64;
const TEMP_FILE_PREFIX: &str = ".config.toml.tmp.";
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteConfigOutcome {
    Written(PathBuf),
    Preserved(PathBuf),
}

impl WriteConfigOutcome {
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::Written(path) | Self::Preserved(path) => path,
        }
    }

    #[must_use]
    pub const fn is_written(&self) -> bool {
        matches!(self, Self::Written(_))
    }
}

#[derive(Debug)]
pub enum ConfigWriteError {
    Serialize(String),
    UntrustedDirectory(String),
    Io {
        operation: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    Validation(ConfigError),
}

impl fmt::Display for ConfigWriteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Serialize(message) => {
                write!(formatter, "failed to render config.toml: {message}")
            }
            Self::UntrustedDirectory(message) => formatter.write_str(message),
            Self::Io {
                operation,
                path,
                source,
            } => write!(
                formatter,
                "failed to {operation} {}: {source}",
                path.display()
            ),
            Self::Validation(error) => {
                write!(
                    formatter,
                    "generated config.toml failed validation: {error}"
                )
            }
        }
    }
}

impl std::error::Error for ConfigWriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Serialize(_) | Self::UntrustedDirectory(_) => None,
            Self::Io { source, .. } => Some(source),
            Self::Validation(error) => Some(error),
        }
    }
}

/// Renders a [`ConfigDocument`] to formatted TOML.
///
/// # Errors
/// Returns [`ConfigWriteError::Serialize`] if `doc` cannot be serialized to TOML.
pub fn render_config_toml(doc: &ConfigDocument) -> Result<String, ConfigWriteError> {
    let mut rendered = toml::to_string_pretty(doc)
        .map_err(|error| ConfigWriteError::Serialize(error.to_string()))?;
    if !rendered.is_empty() && !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    Ok(rendered)
}

/// Verifies that `config_dir` (or its nearest existing ancestor) is outside any Git worktree
/// and is not blocked by an existing non-directory path.
///
/// # Errors
/// Returns [`ConfigWriteError::UntrustedDirectory`] if `config_dir` is empty, not a directory,
/// or inside a `.git` worktree, or [`ConfigWriteError::Io`] if path inspection fails.
pub fn validate_writable_config_dir(config_dir: &Path) -> Result<(), ConfigWriteError> {
    if config_dir.as_os_str().is_empty() {
        return Err(ConfigWriteError::UntrustedDirectory(
            "config directory path must not be empty".to_owned(),
        ));
    }
    let resolved = resolve_against_cwd(config_dir)?;
    reject_git_worktree_path(&resolved)
}

/// Writes `doc` atomically as `config.toml` inside `config_dir` and validates the resulting
/// configuration with [`WorkflowConfig::load`].
///
/// Refuses directories inside a `.git` worktree, preserves an existing `config.toml` when
/// `overwrite` is `false`, creates missing directories with `0o700` on Unix, and writes
/// `config.toml` with mode `0o644` via atomic temp-file rename.
///
/// # Errors
/// Returns [`ConfigWriteError`] if serialization fails, `config_dir` is inside a Git worktree,
/// filesystem operations fail, or the written configuration fails [`WorkflowConfig::load`].
pub fn write_config_toml(
    config_dir: &Path,
    doc: &ConfigDocument,
    overwrite: bool,
) -> Result<WriteConfigOutcome, ConfigWriteError> {
    let rendered = render_config_toml(doc)?;
    validate_writable_config_dir(config_dir)?;

    let target_path = config_dir.join(CONFIG_FILE_NAME);
    if !overwrite && fs::symlink_metadata(&target_path).is_ok() {
        return Ok(WriteConfigOutcome::Preserved(target_path));
    }

    create_dir_all_secure(config_dir)?;
    let canonical_dir = fs::canonicalize(config_dir).map_err(|source| ConfigWriteError::Io {
        operation: "canonicalize config directory",
        path: config_dir.to_path_buf(),
        source,
    })?;
    if !canonical_dir.is_dir() {
        return Err(ConfigWriteError::UntrustedDirectory(format!(
            "config directory is not a directory: {}",
            canonical_dir.display()
        )));
    }
    if has_git_ancestor(&canonical_dir) {
        return Err(ConfigWriteError::UntrustedDirectory(format!(
            "trusted configuration must be outside worktrees: {}",
            canonical_dir.display()
        )));
    }

    let temp_path = write_temp_config(&canonical_dir, rendered.as_bytes())?;
    if let Err(error) = WorkflowConfig::load_file(&temp_path) {
        let _ = fs::remove_file(&temp_path);
        return Err(ConfigWriteError::Validation(error));
    }

    let canonical_target = canonical_dir.join(CONFIG_FILE_NAME);
    if let Err(source) = fs::rename(&temp_path, &canonical_target) {
        let _ = fs::remove_file(&temp_path);
        return Err(ConfigWriteError::Io {
            operation: "rename config.toml into place",
            path: target_path,
            source,
        });
    }
    sync_directory(&canonical_dir)?;

    WorkflowConfig::load(config_dir).map_err(ConfigWriteError::Validation)?;
    Ok(WriteConfigOutcome::Written(target_path))
}

fn resolve_against_cwd(path: &Path) -> Result<PathBuf, ConfigWriteError> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let cwd = env::current_dir().map_err(|source| ConfigWriteError::Io {
        operation: "resolve current working directory",
        path: path.to_path_buf(),
        source,
    })?;
    Ok(cwd.join(path))
}

fn reject_git_worktree_path(path: &Path) -> Result<(), ConfigWriteError> {
    if has_git_ancestor(path) {
        return Err(ConfigWriteError::UntrustedDirectory(format!(
            "trusted configuration must be outside worktrees: {}",
            path.display()
        )));
    }
    if fs::symlink_metadata(path).is_ok() {
        let canonical = fs::canonicalize(path).map_err(|source| ConfigWriteError::Io {
            operation: "canonicalize config directory",
            path: path.to_path_buf(),
            source,
        })?;
        if !canonical.is_dir() {
            return Err(ConfigWriteError::UntrustedDirectory(format!(
                "config directory is not a directory: {}",
                canonical.display()
            )));
        }
        if has_git_ancestor(&canonical) {
            return Err(ConfigWriteError::UntrustedDirectory(format!(
                "trusted configuration must be outside worktrees: {}",
                canonical.display()
            )));
        }
        return Ok(());
    }

    if let Some(existing_ancestor) = path
        .ancestors()
        .find(|ancestor| fs::symlink_metadata(ancestor).is_ok())
    {
        let canonical =
            fs::canonicalize(existing_ancestor).map_err(|source| ConfigWriteError::Io {
                operation: "canonicalize ancestor directory",
                path: existing_ancestor.to_path_buf(),
                source,
            })?;
        if !canonical.is_dir() {
            return Err(ConfigWriteError::UntrustedDirectory(format!(
                "config directory ancestor is not a directory: {}",
                canonical.display()
            )));
        }
        if has_git_ancestor(&canonical) {
            return Err(ConfigWriteError::UntrustedDirectory(format!(
                "trusted configuration must be outside worktrees: {}",
                canonical.display()
            )));
        }
    }
    Ok(())
}

fn has_git_ancestor(path: &Path) -> bool {
    path.ancestors().any(|parent| parent.join(".git").exists())
}

fn create_dir_all_secure(dir: &Path) -> Result<(), ConfigWriteError> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut missing = Vec::new();
    let mut current = dir;
    while !current.exists() {
        missing.push(current.to_path_buf());
        let Some(parent) = current.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        current = parent;
    }
    for path in missing.into_iter().rev() {
        create_single_dir_secure(&path)?;
    }
    Ok(())
}

fn create_single_dir_secure(path: &Path) -> Result<(), ConfigWriteError> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        Err(source) => Err(ConfigWriteError::Io {
            operation: "create config directory",
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn write_temp_config(dir: &Path, payload: &[u8]) -> Result<PathBuf, ConfigWriteError> {
    let (temp_path, mut file) = create_unique_temp_file(dir)?;
    if let Err(source) = file.write_all(payload) {
        drop(file);
        let _ = fs::remove_file(&temp_path);
        return Err(ConfigWriteError::Io {
            operation: "write temporary config file",
            path: temp_path,
            source,
        });
    }
    if let Err(source) = file.sync_all() {
        drop(file);
        let _ = fs::remove_file(&temp_path);
        return Err(ConfigWriteError::Io {
            operation: "sync temporary config file",
            path: temp_path,
            source,
        });
    }
    drop(file);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Err(source) = fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o644)) {
            let _ = fs::remove_file(&temp_path);
            return Err(ConfigWriteError::Io {
                operation: "set permissions on temporary config file",
                path: temp_path,
                source,
            });
        }
    }

    Ok(temp_path)
}

fn create_unique_temp_file(dir: &Path) -> Result<(PathBuf, File), ConfigWriteError> {
    let pid = std::process::id();
    for _ in 0..MAX_TEMP_FILE_ATTEMPTS {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!("{TEMP_FILE_PREFIX}{pid}.{seq}"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o644);
        }
        match options.open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(ConfigWriteError::Io {
                    operation: "create temporary config file",
                    path: candidate,
                    source,
                });
            }
        }
    }
    Err(ConfigWriteError::Io {
        operation: "allocate unique temporary config file",
        path: dir.to_path_buf(),
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted unique temporary filename attempts",
        ),
    })
}

fn sync_directory(dir: &Path) -> Result<(), ConfigWriteError> {
    #[cfg(unix)]
    {
        let handle = File::open(dir).map_err(|source| ConfigWriteError::Io {
            operation: "open config directory for sync",
            path: dir.to_path_buf(),
            source,
        })?;
        handle.sync_all().map_err(|source| ConfigWriteError::Io {
            operation: "sync config directory",
            path: dir.to_path_buf(),
            source,
        })?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}
