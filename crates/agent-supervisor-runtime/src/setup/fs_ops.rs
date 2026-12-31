use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const MAX_TEMP_FILE_ATTEMPTS: usize = 64;
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(super) fn validate_creatable_dir(dir: &Path, label: &str) -> Result<(), String> {
    if dir.as_os_str().is_empty() {
        return Err(format!("{label} path must not be empty"));
    }
    if fs::symlink_metadata(dir).is_ok() {
        if !dir.is_dir() {
            return Err(format!(
                "{label} {} exists and is not a directory",
                dir.display()
            ));
        }
        return Ok(());
    }
    if let Some(ancestor) = dir
        .ancestors()
        .find(|candidate| fs::symlink_metadata(candidate).is_ok())
        && !ancestor.is_dir()
    {
        return Err(format!(
            "{label} ancestor {} exists and is not a directory",
            ancestor.display()
        ));
    }
    Ok(())
}

pub(super) fn create_dir_all_secure(dir: &Path, label: &str) -> Result<(), String> {
    validate_creatable_dir(dir, label)?;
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
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        match builder.create(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {}
            Err(error) => {
                return Err(format!(
                    "failed to create {label} {}: {error}",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn write_file_atomic(target: &Path, payload: &[u8]) -> Result<(), String> {
    let parent = target.parent().ok_or_else(|| {
        format!(
            "service unit path {} has no parent directory",
            target.display()
        )
    })?;
    fs::create_dir_all(parent).map_err(|error| {
        format!(
            "failed to create service directory {}: {error}",
            parent.display()
        )
    })?;

    let (temp_path, mut file) = create_unique_temp_file(parent)?;
    if let Err(error) = file.write_all(payload) {
        drop(file);
        let _ = fs::remove_file(&temp_path);
        return Err(format!(
            "failed to write temporary service file {}: {error}",
            temp_path.display()
        ));
    }
    if let Err(error) = file.sync_all() {
        drop(file);
        let _ = fs::remove_file(&temp_path);
        return Err(format!(
            "failed to sync temporary service file {}: {error}",
            temp_path.display()
        ));
    }
    drop(file);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Err(error) = fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o644)) {
            let _ = fs::remove_file(&temp_path);
            return Err(format!(
                "failed to set permissions on {}: {error}",
                temp_path.display()
            ));
        }
    }

    if let Err(error) = fs::rename(&temp_path, target) {
        let _ = fs::remove_file(&temp_path);
        return Err(format!(
            "failed to write service unit {}: {error}",
            target.display()
        ));
    }

    #[cfg(unix)]
    {
        let dir = File::open(parent).map_err(|error| {
            format!(
                "failed to open service directory {} for sync: {error}",
                parent.display()
            )
        })?;
        dir.sync_all().map_err(|error| {
            format!(
                "failed to sync service directory {}: {error}",
                parent.display()
            )
        })?;
    }
    Ok(())
}

fn create_unique_temp_file(dir: &Path) -> Result<(PathBuf, File), String> {
    let pid = std::process::id();
    for _ in 0..MAX_TEMP_FILE_ATTEMPTS {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".agent-supervisor-unit.tmp.{pid}.{seq}"));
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
            Err(error) => {
                return Err(format!(
                    "failed to create temporary service file {}: {error}",
                    candidate.display()
                ));
            }
        }
    }
    Err(format!(
        "exhausted unique temporary service filenames in {}",
        dir.display()
    ))
}
