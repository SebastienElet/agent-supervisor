#![cfg(unix)]

use std::{
    error::Error,
    fs,
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use super::{CommandOptions, ProcessError, RunnerError, StreamPolicy, execute_command_raw};

type TestResult = Result<(), Box<dyn Error>>;

static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let sequence = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-process-{label}-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct ProcessCleanupGuard {
    pid: Option<u32>,
}

impl ProcessCleanupGuard {
    const fn new() -> Self {
        Self { pid: None }
    }

    const fn track(&mut self, pid: u32) {
        self.pid = Some(pid);
    }
}

impl Drop for ProcessCleanupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid
            && pid > 1
        {
            let _ = Command::new("/bin/kill")
                .args(["-KILL", "--", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn process_is_alive(pid: u32) -> bool {
    Command::new("/bin/kill")
        .args(["-0", "--", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn parse_shell_and_grandchild_pids(path: &PathBuf) -> Result<(u32, u32), Box<dyn Error>> {
    let raw = fs::read_to_string(path)?;
    let mut parts = raw.split_whitespace();
    let shell_pid: u32 = parts
        .next()
        .ok_or("missing shell pid in witness file")?
        .parse()?;
    let grandchild_pid: u32 = parts
        .next()
        .ok_or("missing grandchild pid in witness file")?
        .parse()?;
    Ok((shell_pid, grandchild_pid))
}

#[test]
fn timeout_kills_grandchild_process_spawned_via_shell() -> TestResult {
    let dir = TempDirGuard::new("timeout-grandchild")?;
    let tmp_file = dir.path.join("pids.tmp");
    let ready_file = dir.path.join("pids.ready");

    let mut command = Command::new("/bin/sh");
    command
        .args([
            "-c",
            "sleep 60 & child=$!; printf '%s %s\\n' \"$$\" \"$child\" > \"$PIDS_TMP\"; mv \"$PIDS_TMP\" \"$PIDS_READY\"; wait \"$child\"",
        ])
        .env("PIDS_TMP", &tmp_file)
        .env("PIDS_READY", &ready_file);

    let result = execute_command_raw(
        &mut command,
        None,
        CommandOptions::new(Duration::from_millis(350)),
    );
    assert!(matches!(result, Err(ProcessError::TimedOut { .. })));

    let (shell_pid, grandchild_pid) = parse_shell_and_grandchild_pids(&ready_file)?;
    let mut cleanup = ProcessCleanupGuard::new();
    cleanup.track(grandchild_pid);

    assert_ne!(shell_pid, grandchild_pid);
    assert!(
        !process_is_alive(grandchild_pid),
        "grandchild process {grandchild_pid} survived parent timeout"
    );
    Ok(())
}

#[test]
fn timeout_escalates_to_sigkill_for_term_resistant_grandchild() -> TestResult {
    let dir = TempDirGuard::new("term-resistant-grandchild")?;
    let tmp_file = dir.path.join("pids.tmp");
    let ready_file = dir.path.join("pids.ready");

    let mut command = Command::new("/bin/sh");
    command
        .args([
            "-c",
            "trap '' TERM; (trap '' TERM; exec sleep 60) & child=$!; printf '%s %s\\n' \"$$\" \"$child\" > \"$PIDS_TMP\"; mv \"$PIDS_TMP\" \"$PIDS_READY\"; wait \"$child\"",
        ])
        .env("PIDS_TMP", &tmp_file)
        .env("PIDS_READY", &ready_file);

    let started = Instant::now();
    let result = execute_command_raw(
        &mut command,
        None,
        CommandOptions::new(Duration::from_millis(350)),
    );
    let elapsed = started.elapsed();
    assert!(matches!(result, Err(ProcessError::TimedOut { .. })));
    assert!(
        elapsed < Duration::from_secs(2),
        "SIGKILL escalation took too long: {elapsed:?}"
    );

    let (shell_pid, grandchild_pid) = parse_shell_and_grandchild_pids(&ready_file)?;
    let mut cleanup = ProcessCleanupGuard::new();
    cleanup.track(grandchild_pid);

    assert_ne!(shell_pid, grandchild_pid);
    assert!(
        !process_is_alive(grandchild_pid),
        "SIGTERM-resistant grandchild {grandchild_pid} survived timeout"
    );
    Ok(())
}

#[test]
fn timeout_escalates_when_parent_exits_on_sigterm_but_grandchild_ignores_it() -> TestResult {
    let dir = TempDirGuard::new("term-resistant-grandchild-only")?;
    let tmp_file = dir.path.join("pids.tmp");
    let ready_file = dir.path.join("pids.ready");

    let mut command = Command::new("/bin/sh");
    command
        .args([
            "-c",
            "(trap '' TERM; exec sleep 60) & child=$!; printf '%s %s\\n' \"$$\" \"$child\" > \"$PIDS_TMP\"; mv \"$PIDS_TMP\" \"$PIDS_READY\"; wait \"$child\"",
        ])
        .env("PIDS_TMP", &tmp_file)
        .env("PIDS_READY", &ready_file);

    let result = execute_command_raw(
        &mut command,
        None,
        CommandOptions::new(Duration::from_millis(350)),
    );
    assert!(matches!(result, Err(ProcessError::TimedOut { .. })));

    let (shell_pid, grandchild_pid) = parse_shell_and_grandchild_pids(&ready_file)?;
    let mut cleanup = ProcessCleanupGuard::new();
    cleanup.track(grandchild_pid);

    assert_ne!(shell_pid, grandchild_pid);
    assert!(
        !process_is_alive(grandchild_pid),
        "SIGTERM-resistant grandchild {grandchild_pid} survived after parent exited on SIGTERM"
    );
    Ok(())
}

#[test]
fn stream_timeout_after_shell_exit_kills_pipe_holding_grandchild() -> TestResult {
    let dir = TempDirGuard::new("pipe-holding-grandchild")?;
    let tmp_file = dir.path.join("pids.tmp");
    let ready_file = dir.path.join("pids.ready");

    let mut command = Command::new("/bin/sh");
    command
        .args([
            "-c",
            "sleep 60 & child=$!; printf '%s %s\\n' \"$$\" \"$child\" > \"$PIDS_TMP\"; mv \"$PIDS_TMP\" \"$PIDS_READY\"",
        ])
        .env("PIDS_TMP", &tmp_file)
        .env("PIDS_READY", &ready_file);

    let result = execute_command_raw(
        &mut command,
        None,
        CommandOptions::new(Duration::from_millis(350)),
    );
    assert!(matches!(result, Err(ProcessError::TimedOut { .. })));

    let (shell_pid, grandchild_pid) = parse_shell_and_grandchild_pids(&ready_file)?;
    let mut cleanup = ProcessCleanupGuard::new();
    cleanup.track(grandchild_pid);

    assert_ne!(shell_pid, grandchild_pid);
    assert!(
        !process_is_alive(grandchild_pid),
        "pipe-holding grandchild {grandchild_pid} survived stream read timeout"
    );
    Ok(())
}

#[test]
fn output_limit_cancellation_kills_grandchild_process() -> TestResult {
    let dir = TempDirGuard::new("output-limit-grandchild")?;
    let tmp_file = dir.path.join("pids.tmp");
    let ready_file = dir.path.join("pids.ready");

    let mut command = Command::new("/bin/sh");
    command
        .args([
            "-c",
            "sleep 60 & child=$!; printf '%s %s\\n' \"$$\" \"$child\" > \"$PIDS_TMP\"; mv \"$PIDS_TMP\" \"$PIDS_READY\"; printf '0123456789'; wait \"$child\"",
        ])
        .env("PIDS_TMP", &tmp_file)
        .env("PIDS_READY", &ready_file);

    let result = execute_command_raw(
        &mut command,
        None,
        CommandOptions::new(Duration::from_secs(2))
            .with_stdout(StreamPolicy::Reject { max_bytes: 4 }),
    );
    assert!(matches!(
        result,
        Err(ProcessError::OutputTooLarge { limit_bytes: 4 })
    ));

    let (shell_pid, grandchild_pid) = parse_shell_and_grandchild_pids(&ready_file)?;
    let mut cleanup = ProcessCleanupGuard::new();
    cleanup.track(grandchild_pid);

    assert_ne!(shell_pid, grandchild_pid);
    assert!(
        !process_is_alive(grandchild_pid),
        "grandchild {grandchild_pid} survived OutputTooLarge cancellation"
    );
    Ok(())
}

#[test]
fn runner_error_as_code_maps_all_variants() {
    assert_eq!(
        RunnerError::TimedOut { timeout_ms: 10 }.as_code(),
        "command_timeout"
    );
    assert_eq!(
        RunnerError::OutputTooLarge { limit_bytes: 16 }.as_code(),
        "command_output_too_large"
    );
    assert_eq!(RunnerError::InvalidUtf8.as_code(), "command_invalid_utf8");
    assert_eq!(
        RunnerError::SpawnFailed("missing".to_owned()).as_code(),
        "command_unavailable"
    );
    assert_eq!(
        RunnerError::Io("broken".to_owned()).as_code(),
        "command_unavailable"
    );
}

#[test]
fn worktree_and_checkout_commands_use_long_timeout_while_short_reads_keep_short_timeout()
-> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = TempDirGuard::new("worktree-timeout")?;
    let slow_script = dir.path.join("slow-cmd");
    fs::write(
        &slow_script,
        "#!/bin/sh\nsleep 0.25\nprintf '{\"ok\":true}\\n'\n",
    )?;
    fs::set_permissions(&slow_script, fs::Permissions::from_mode(0o755))?;

    let runner = super::SystemJsonCommandRunner {
        timeout: Duration::from_millis(100),
    };
    let s = |items: &[&str]| items.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();

    let long_cases = [
        ("git", s(&["-C", "/repo", "worktree", "add", "/wt", "HEAD"])),
        (
            "git",
            s(&["-C", "/repo", "worktree", "remove", "--force", "/wt"]),
        ),
        ("git", s(&["-C", "/repo", "checkout", "main"])),
        ("git", s(&["-C", "/repo", "switch", "main"])),
        ("git", s(&["clone", "/origin", "/dest"])),
        (
            "git",
            s(&["-C", "/repo", "merge", "--ff-only", "FETCH_HEAD"]),
        ),
        (
            "herdr",
            s(&["worktree", "create", "--cwd", "/repo", "--branch", "b"]),
        ),
        (
            "herdr",
            s(&["worktree", "open", "--cwd", "/repo", "--branch", "b"]),
        ),
        ("herdr", s(&["worktree", "remove", "--workspace", "w1"])),
    ];
    for (program, args) in &long_cases {
        assert!(
            runner.effective_timeout(program, args) >= Duration::from_secs(600),
            "expected long timeout for {program} {args:?}"
        );
    }

    let short_cases = [
        (
            "git",
            s(&["-C", "/repo", "worktree", "list", "--porcelain", "-z"]),
        ),
        ("git", s(&["-C", "/repo", "worktree", "prune"])),
        ("git", s(&["-C", "/repo", "status", "--porcelain"])),
        (
            "git",
            s(&["-C", "/repo", "merge-base", "--is-ancestor", "a", "b"]),
        ),
        ("herdr", s(&["api", "snapshot"])),
        ("herdr", s(&["workspace", "close", "w1"])),
        (
            "herdr",
            s(&[
                "agent", "start", "issue-1", "--kind", "codex", "--pane", "p1",
            ]),
        ),
    ];
    for (program, args) in &short_cases {
        assert_eq!(
            runner.effective_timeout(program, args),
            Duration::from_millis(100),
            "expected short timeout for {program} {args:?}"
        );
    }

    let herdr_create = s(&["worktree", "create", "--cwd", "/repo", "--branch", "b"]);
    let created = runner
        .execute_program(&slow_script, "herdr", &herdr_create)
        .map_err(std::io::Error::other)?;
    assert_eq!(created.stdout.trim(), "{\"ok\":true}");

    let git_remove = s(&["-C", "/repo", "worktree", "remove", "--force", "/wt"]);
    let removed = runner
        .execute_program(&slow_script, "git", &git_remove)
        .map_err(std::io::Error::other)?;
    assert_eq!(removed.stdout.trim(), "{\"ok\":true}");

    let snapshot_err = runner
        .execute_program(&slow_script, "herdr", &s(&["api", "snapshot"]))
        .err()
        .ok_or("expected short timeout on herdr api snapshot")?;
    assert!(
        snapshot_err.contains("TimedOut { timeout_ms: 100 }"),
        "unexpected timeout error: {snapshot_err}"
    );

    let list_err = runner
        .execute_program(
            &slow_script,
            "git",
            &s(&["-C", "/repo", "worktree", "list", "--porcelain", "-z"]),
        )
        .err()
        .ok_or("expected short timeout on git worktree list")?;
    assert!(
        list_err.contains("TimedOut { timeout_ms: 100 }"),
        "unexpected timeout error: {list_err}"
    );
    Ok(())
}
