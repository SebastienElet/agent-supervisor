use std::{
    fs, io,
    path::Path,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

pub(crate) fn write_executable(path: &Path, contents: &str) -> io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let staging = path.with_added_extension(format!("stub-{}-{sequence}", std::process::id()));
    fs::create_dir(&staging)?;

    let result = (|| {
        let source = staging.join("source");
        let executable = staging.join("executable");
        fs::write(&source, contents)?;
        let output = Command::new("/usr/bin/install")
            .args(["-m", "755"])
            .arg(&source)
            .arg(&executable)
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "install test stub failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        fs::rename(executable, path)
    })();
    let cleanup = fs::remove_dir_all(staging);
    result.and(cleanup)
}
