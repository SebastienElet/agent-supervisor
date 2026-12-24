use std::{
    fs::{self, File},
    io::Read,
    path::Path,
};

use super::{WebhookError, WebhookSecret};

const MAX_SECRET_FILE_READ_BYTES: u64 = 4099;

/// Reads a webhook secret from an owner-only regular file (`0600` or `0400`).
///
/// Rejects symlinks, non-regular files, files replaced between `lstat` and `open`,
/// non-owner-only permissions, invalid UTF-8, empty content, oversized secrets, and
/// embedded control characters. Diagnostics never include secret contents.
///
/// # Errors
/// Returns [`WebhookError::SecretFile`] or [`WebhookError::InvalidConfig`] on refusal.
pub fn read_secret_file(path: &Path) -> Result<WebhookSecret, WebhookError> {
    let lstat_meta = fs::symlink_metadata(path).map_err(|error| WebhookError::SecretFile {
        message: format!(
            "cannot inspect webhook secret_file {}: {error}",
            path.display()
        ),
    })?;
    if lstat_meta.file_type().is_symlink() {
        return Err(WebhookError::SecretFile {
            message: format!(
                "webhook secret_file {} must be a regular file, not a symlink",
                path.display()
            ),
        });
    }
    if !lstat_meta.file_type().is_file() {
        return Err(WebhookError::SecretFile {
            message: format!(
                "webhook secret_file {} must be a regular file",
                path.display()
            ),
        });
    }

    #[cfg(unix)]
    let file = open_verified_unix(path, &lstat_meta)?;

    #[cfg(not(unix))]
    {
        return Err(WebhookError::SecretFile {
            message: format!(
                "webhook secret_file {} permission enforcement requires Unix; use secret_env instead",
                path.display()
            ),
        });
    }

    #[cfg(unix)]
    read_secret_from_handle(path, file)
}

#[cfg(unix)]
fn open_verified_unix(path: &Path, lstat_meta: &fs::Metadata) -> Result<File, WebhookError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let lstat_mode = lstat_meta.permissions().mode() & 0o7777;
    if !is_owner_only_mode(lstat_mode) {
        return Err(WebhookError::SecretFile {
            message: format!(
                "webhook secret_file {} has permissions {lstat_mode:04o}; expected owner-only 0600 (or 0400)",
                path.display()
            ),
        });
    }

    let file = File::open(path).map_err(|error| WebhookError::SecretFile {
        message: format!(
            "cannot open webhook secret_file {}: {error}",
            path.display()
        ),
    })?;
    let fd_meta = file.metadata().map_err(|error| WebhookError::SecretFile {
        message: format!(
            "cannot inspect open webhook secret_file {}: {error}",
            path.display()
        ),
    })?;
    if !fd_meta.is_file() {
        return Err(WebhookError::SecretFile {
            message: format!(
                "webhook secret_file {} must be a regular file",
                path.display()
            ),
        });
    }
    if fd_meta.dev() != lstat_meta.dev() || fd_meta.ino() != lstat_meta.ino() {
        return Err(WebhookError::SecretFile {
            message: format!(
                "webhook secret_file {} changed during validation",
                path.display()
            ),
        });
    }
    let fd_mode = fd_meta.permissions().mode() & 0o7777;
    if !is_owner_only_mode(fd_mode) {
        return Err(WebhookError::SecretFile {
            message: format!(
                "webhook secret_file {} has permissions {fd_mode:04o}; expected owner-only 0600 (or 0400)",
                path.display()
            ),
        });
    }
    Ok(file)
}

#[cfg(unix)]
const fn is_owner_only_mode(mode: u32) -> bool {
    matches!(mode, 0o600 | 0o400)
}

#[cfg(unix)]
struct ZeroingBytes(Vec<u8>);

#[cfg(unix)]
impl Drop for ZeroingBytes {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

#[cfg(unix)]
fn read_secret_from_handle(path: &Path, file: File) -> Result<WebhookSecret, WebhookError> {
    let mut buf = ZeroingBytes(Vec::new());
    file.take(MAX_SECRET_FILE_READ_BYTES)
        .read_to_end(&mut buf.0)
        .map_err(|error| WebhookError::SecretFile {
            message: format!(
                "cannot read webhook secret_file {}: {error}",
                path.display()
            ),
        })?;
    let raw = std::str::from_utf8(&buf.0).map_err(|_| WebhookError::SecretFile {
        message: format!(
            "webhook secret_file {} must contain valid UTF-8",
            path.display()
        ),
    })?;
    let without_lf = raw.strip_suffix('\n').unwrap_or(raw);
    let trimmed = without_lf.strip_suffix('\r').unwrap_or(without_lf);
    WebhookSecret::parse(trimmed).map_err(|error| WebhookError::SecretFile {
        message: format!("webhook secret_file {}: {error}", path.display()),
    })
}
