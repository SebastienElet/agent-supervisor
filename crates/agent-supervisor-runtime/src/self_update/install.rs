use std::{
    fs::{self, File},
    io,
    path::Path,
};

pub(super) fn replace_installed_binary(rebuilt: &Path, installed: &Path) -> io::Result<()> {
    let staging = installed.with_added_extension(format!("self-update-{}", std::process::id()));
    let staging_file = File::create_new(&staging)?;
    let result = stage_binary(rebuilt, staging_file)
        .and_then(|()| save_installed_backup(installed, &staging))
        .and_then(|()| fs::rename(&staging, installed));
    if result.is_err() {
        let _ = fs::remove_file(staging);
    }
    result
}

fn stage_binary(rebuilt: &Path, mut staging_file: File) -> io::Result<()> {
    let mut source = File::open(rebuilt)?;
    io::copy(&mut source, &mut staging_file)?;
    staging_file.set_permissions(source.metadata()?.permissions())?;
    staging_file.sync_all()
}

fn save_installed_backup(installed: &Path, staging: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(installed)?.is_file() {
        return Err(io::Error::other(
            "installed executable is not a regular file",
        ));
    }
    let staging_backup = staging.with_added_extension("backup");
    fs::hard_link(installed, &staging_backup)?;
    let result = fs::rename(
        &staging_backup,
        installed.with_added_extension("self-update-backup"),
    );
    let _ = fs::remove_file(staging_backup);
    result
}
