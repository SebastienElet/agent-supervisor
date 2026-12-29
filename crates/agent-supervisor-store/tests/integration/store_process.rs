use std::{
    env,
    error::Error,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_store::store::RunMode;

pub(crate) const HELPER_ROLE_ENV: &str = "AGENT_SUPERVISOR_STORE_TEST_ROLE";
pub(crate) const HELPER_ROOT_ENV: &str = "AGENT_SUPERVISOR_STORE_TEST_ROOT";
pub(crate) const HELPER_MODE_ENV: &str = "AGENT_SUPERVISOR_STORE_TEST_MODE";

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    pub(crate) fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = env::temp_dir().join(format!("agent-supervisor-store-{label}-{pid}-{seq}"));
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(crate) struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    pub(crate) const fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    pub(crate) fn as_mut(&mut self) -> Result<&mut Child, Box<dyn Error>> {
        self.child
            .as_mut()
            .ok_or_else(|| "child already consumed".into())
    }

    pub(crate) fn take(&mut self) -> Result<Child, Box<dyn Error>> {
        self.child
            .take()
            .ok_or_else(|| "child already consumed".into())
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub(crate) fn parse_mode_env() -> Result<RunMode, Box<dyn Error>> {
    match env::var(HELPER_MODE_ENV)?.as_str() {
        "live" => Ok(RunMode::Live),
        "dry_run" => Ok(RunMode::DryRun),
        other => Err(format!("unexpected helper mode `{other}`").into()),
    }
}

pub(crate) fn emit_marker(marker: &str) -> Result<(), Box<dyn Error>> {
    let mut out = io::stdout().lock();
    writeln!(out, "MARKER:{marker}")?;
    out.flush()?;
    Ok(())
}

pub(crate) fn spawn_helper(
    test_fn_name: &str,
    role: &str,
    root: &Path,
    mode: RunMode,
) -> Result<ChildGuard, Box<dyn Error>> {
    let exe = env::current_exe()?;
    let child = Command::new(exe)
        .arg("--exact")
        .arg(test_fn_name)
        .arg("--nocapture")
        .env(HELPER_ROLE_ENV, role)
        .env(HELPER_ROOT_ENV, root)
        .env(HELPER_MODE_ENV, mode.as_str())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    Ok(ChildGuard::new(child))
}

pub(crate) fn wait_for_marker(
    reader: &mut BufReader<impl Read>,
    prefix: &str,
) -> Result<String, Box<dyn Error>> {
    let mut line = String::new();
    let expected = format!("MARKER:{prefix}");
    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            return Err(format!("child exited before emitting `{expected}`").into());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some(rest) = trimmed.strip_prefix(&expected) {
            return Ok(rest.to_owned());
        }
    }
}
