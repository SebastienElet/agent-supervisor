use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use agent_supervisor_process::command::{CommandOutput, RunnerError, execute_command};

pub(super) struct Commands {
    pub timeout: Duration,
}

impl Commands {
    pub fn execute(&self, command: &mut Command) -> Result<CommandOutput, String> {
        execute_command(command, self.timeout).map_err(|error| {
            match error {
                RunnerError::TimedOut { .. } => "command_timeout",
                RunnerError::OutputTooLarge { .. } => "command_output_too_large",
                RunnerError::InvalidUtf8 => "command_invalid_utf8",
                RunnerError::SpawnFailed(_) | RunnerError::Io(_) => "command_unavailable",
            }
            .to_owned()
        })
    }

    pub fn checked(&self, command: &mut Command) -> Result<String, String> {
        let output = self.execute(command)?;
        if output.exit_code != Some(0) || !output.stderr.is_empty() {
            return Err("command_failed".to_owned());
        }
        Ok(output.stdout)
    }

    pub fn git(&self, root: &Path, args: &[&str]) -> Result<CommandOutput, String> {
        let mut command = Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_")
                && key != "GIT_CONFIG_GLOBAL"
                && key != "GIT_CONFIG_NOSYSTEM"
            {
                command.env_remove(key);
            }
        }
        command
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["--no-optional-locks", "-c", "core.fsmonitor=false", "-C"])
            .arg(root)
            .args(args);
        self.execute(&mut command)
    }

    pub fn read(&self, root: &Path, args: &[&str]) -> Result<String, String> {
        let result = self.git(root, args)?;
        if result.exit_code != Some(0) || !result.stderr.is_empty() {
            return Err("git_inspection_failed".to_owned());
        }
        Ok(result.stdout)
    }

    pub fn write(&self, root: &Path, args: &[&str]) -> Result<(), String> {
        if self.git(root, args)?.exit_code != Some(0) {
            return Err("git_mutation_failed".to_owned());
        }
        Ok(())
    }

    pub fn ancestor(&self, root: &Path, commit: &str, main: &str) -> Result<bool, String> {
        let result = self.git(root, &["merge-base", "--is-ancestor", commit, main])?;
        match result.exit_code {
            Some(0) => Ok(true),
            Some(1) if result.stderr.is_empty() => Ok(false),
            _ => Err("git_ancestry_failed".to_owned()),
        }
    }

    pub fn branch_tip(&self, root: &Path, branch: &str) -> Result<Option<String>, String> {
        let reference = format!("refs/heads/{branch}");
        let output = self.read(
            root,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                &reference,
            ],
        )?;
        Ok(output.lines().find_map(|line| {
            line.strip_prefix(&format!("{reference} "))
                .map(str::to_owned)
        }))
    }

    pub fn safe_to_delete(&self, root: &Path, tip: &str, main: &str) -> Result<bool, String> {
        if self.ancestor(root, tip, main)? {
            return Ok(true);
        }
        let base = self.read(root, &["merge-base", main, tip])?;
        let base = base.trim();
        let changed = self.read(
            root,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--name-only",
                "-z",
                base,
                tip,
                "--",
            ],
        )?;
        for path in changed.split('\0').filter(|path| !path.is_empty()) {
            let result = self.git(
                root,
                &[
                    "--literal-pathspecs",
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--quiet",
                    tip,
                    main,
                    "--",
                    path,
                ],
            )?;
            match result.exit_code {
                Some(0) => {}
                Some(1) if result.stderr.is_empty() => return Ok(false),
                _ => return Err("git_diff_failed".to_owned()),
            }
        }
        Ok(true)
    }

    pub fn worktrees(&self, root: &Path) -> Result<Vec<Worktree>, String> {
        let raw = self.read(root, &["worktree", "list", "--porcelain", "-z"])?;
        let mut worktrees = Vec::new();
        for entry in raw.split("\0\0").filter(|entry| !entry.is_empty()) {
            let mut fields = entry.split('\0');
            let path = fields
                .next()
                .and_then(|field| field.strip_prefix("worktree "))
                .ok_or("invalid_worktree_list")?;
            let mut worktree = Worktree {
                path: PathBuf::from(path),
                branch: None,
                locked: false,
            };
            for field in fields {
                if let Some(branch) = field.strip_prefix("branch refs/heads/") {
                    worktree.branch = Some(branch.to_owned());
                }
                if field == "locked" || field.starts_with("locked ") {
                    worktree.locked = true;
                }
            }
            worktrees.push(worktree);
        }
        if worktrees.is_empty() {
            return Err("invalid_worktree_list".to_owned());
        }
        Ok(worktrees)
    }
}

pub(super) struct Worktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub locked: bool,
}

pub(super) fn github_repository(remote: &str) -> Option<&str> {
    let remote = remote.trim();
    let repository = remote
        .strip_prefix("git@github.com:")
        .or_else(|| remote.strip_prefix("https://github.com/"))
        .or_else(|| remote.strip_prefix("ssh://git@github.com/"))?;
    Some(repository.strip_suffix(".git").unwrap_or(repository))
}
