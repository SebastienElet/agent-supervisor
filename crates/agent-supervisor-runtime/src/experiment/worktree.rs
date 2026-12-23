use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use agent_supervisor_process::{
    command::{CommandOptions, execute_command_raw},
    jcode::{build_isolated_command, run_measured_command},
};

use super::ArmTestOutcome;

static WORKTREE_SEQ: AtomicU64 = AtomicU64::new(1);

const PUSH_BLOCK_PREFIXES: &[&str] = &["https://", "http://", "ssh://", "git@"];

pub struct IsolatedWorktree {
    root: PathBuf,
    checkout: PathBuf,
    isolated_home: PathBuf,
    cleaned: bool,
}

impl IsolatedWorktree {
    /// Creates an isolated temporary Git clone checked out at the exact `commit` with all remotes
    /// removed and push URLs disabled.
    ///
    /// # Errors
    /// Returns a diagnostic if directory creation, cloning, checkout, or push-guard configuration
    /// fails.
    pub fn create(
        source_repo: &Path,
        commit: &str,
        label: &str,
        timeout: Duration,
    ) -> Result<Self, String> {
        let seq = WORKTREE_SEQ.fetch_add(1, Ordering::Relaxed);
        let safe_label: String = label
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                    ch
                } else {
                    '-'
                }
            })
            .take(48)
            .collect();
        let root = std::env::temp_dir().join(format!(
            "agent-supervisor-exp-{safe_label}-{}-{seq}",
            std::process::id()
        ));
        let checkout = root.join("worktree");
        let isolated_home = root.join("home");
        fs::create_dir_all(&isolated_home)
            .map_err(|err| format!("failed to create isolated experiment directory: {err}"))?;

        let mut handle = Self {
            root,
            checkout,
            isolated_home,
            cleaned: false,
        };

        let source_str = source_repo.to_string_lossy().into_owned();
        let checkout_str = handle.checkout.to_string_lossy().into_owned();
        run_git(
            None,
            &[
                "clone",
                "--local",
                "--no-checkout",
                "--quiet",
                &source_str,
                &checkout_str,
            ],
            timeout,
        )?;
        run_git(
            Some(&handle.checkout),
            &["checkout", "--quiet", "--detach", commit],
            timeout,
        )?;
        run_git(
            Some(&handle.checkout),
            &["remote", "remove", "origin"],
            timeout,
        )?;
        for prefix in PUSH_BLOCK_PREFIXES {
            run_git(
                Some(&handle.checkout),
                &[
                    "config",
                    "--local",
                    "--add",
                    "url.disabled://.pushInsteadOf",
                    prefix,
                ],
                timeout,
            )?;
        }

        let head = run_git(Some(&handle.checkout), &["rev-parse", "HEAD"], timeout)?;
        if head != commit {
            let _ = handle.cleanup_internal();
            return Err(format!(
                "isolated worktree HEAD {head} does not match expected commit {commit}"
            ));
        }

        Ok(handle)
    }

    #[must_use]
    pub fn checkout(&self) -> &Path {
        &self.checkout
    }

    #[must_use]
    pub fn isolated_home(&self) -> &Path {
        &self.isolated_home
    }

    #[must_use]
    pub fn run_test(&self, test_command: &[String], timeout: Duration) -> ArmTestOutcome {
        let Some((program, args)) = test_command.split_first() else {
            return ArmTestOutcome {
                executed: false,
                passed: false,
                exit_code: None,
                elapsed_ms: 0,
                diagnostic: Some("missing test command".to_owned()),
            };
        };
        let mut command = build_isolated_command(
            OsStr::new(program),
            &self.checkout,
            &self.isolated_home,
            &[],
        );
        command.args(args);
        match run_measured_command(&mut command, timeout) {
            Ok(output) => {
                let passed = output.exit_code == Some(0);
                let diagnostic = (!passed).then(|| {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let trimmed = stderr.trim();
                    if trimmed.is_empty() {
                        format!("test command exited with code {:?}", output.exit_code)
                    } else {
                        trimmed.chars().take(240).collect()
                    }
                });
                ArmTestOutcome {
                    executed: true,
                    passed,
                    exit_code: output.exit_code,
                    elapsed_ms: output.resource_usage.elapsed_ms,
                    diagnostic,
                }
            }
            Err(err) => ArmTestOutcome {
                executed: true,
                passed: false,
                exit_code: None,
                elapsed_ms: 0,
                diagnostic: Some(err.to_string()),
            },
        }
    }

    /// Removes the isolated worktree root and verifies cleanup completed.
    ///
    /// # Errors
    /// Returns an error if the isolated directory could not be removed cleanly.
    pub fn cleanup(mut self) -> Result<(), String> {
        self.cleanup_internal()
    }

    fn cleanup_internal(&mut self) -> Result<(), String> {
        if self.cleaned {
            return Ok(());
        }
        self.cleaned = true;
        if self.root.exists() {
            fs::remove_dir_all(&self.root)
                .map_err(|err| format!("failed to remove isolated worktree: {err}"))?;
        }
        if self.root.exists() {
            return Err("isolated worktree directory still exists after cleanup".to_owned());
        }
        Ok(())
    }
}

impl Drop for IsolatedWorktree {
    fn drop(&mut self) {
        let _ = self.cleanup_internal();
    }
}

/// Resolves and verifies that `commit` exists as a commit object in `source_repo` using read-only
/// Git commands.
///
/// # Errors
/// Returns a diagnostic if `source_repo` is not a readable Git repository or `commit` cannot be
/// resolved to a commit SHA.
pub fn resolve_commit(
    source_repo: &Path,
    commit: &str,
    timeout: Duration,
) -> Result<String, String> {
    if commit.trim().is_empty() || commit.starts_with('-') {
        return Err("commit must be a non-empty Git commit reference".to_owned());
    }
    if !source_repo.exists() {
        return Err(format!(
            "source repository does not exist: {}",
            source_repo.display()
        ));
    }
    let spec = format!("{commit}^{{commit}}");
    run_git(
        Some(source_repo),
        &[
            "--no-optional-locks",
            "rev-parse",
            "--verify",
            "--quiet",
            &spec,
        ],
        timeout,
    )
}

fn run_git(cwd: Option<&Path>, args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut command = Command::new("git");
    command
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0");
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    if let Some(dir) = cwd {
        command.arg("-C").arg(dir);
    }
    command.args(args);

    let output = execute_command_raw(&mut command, None, CommandOptions::new(timeout))
        .map_err(|err| format!("git {args:?} failed: {err}"))?;
    if output.exit_code != Some(0) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "git {:?} exited with code {:?}: {}",
            args,
            output.exit_code,
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8(output.stdout)
        .map_err(|_| "git command produced non-UTF-8 output".to_owned())?;
    Ok(stdout.trim().to_owned())
}
