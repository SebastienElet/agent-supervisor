use std::{collections::BTreeMap, path::Path, process::Command, time::Duration};

use agent_supervisor_process::command::{CommandOutput, RunnerError, execute_command};

use super::{
    WorktreeOverlapConfig,
    cache::{PathSummary, WorktreeSummary},
    compare::normalize_hunks,
    parse::{StatusSummary, parse_binary_numstat, parse_patch_hunks, parse_raw_diff},
};

pub(super) fn summarize_worktree(
    checkout: &Path,
    merge_base: &str,
    status: &StatusSummary,
    config: &WorktreeOverlapConfig,
    timeout: Duration,
) -> Result<WorktreeSummary, &'static str> {
    let mut by_key: BTreeMap<(Option<String>, Option<String>), PathSummary> = BTreeMap::new();
    let mut truncated = false;

    let mut merge_into = |entries: Vec<PathSummary>| {
        for entry in entries {
            let key = (entry.base_path.clone(), entry.current_path.clone());
            by_key
                .entry(key)
                .and_modify(|existing| {
                    existing.binary |= entry.binary;
                    existing.untracked |= entry.untracked;
                    existing.renamed |= entry.renamed;
                    if existing.base_blob.is_none() {
                        existing.base_blob.clone_from(&entry.base_blob);
                    }
                    existing.hunks.extend_from_slice(&entry.hunks);
                })
                .or_insert(entry);
        }
    };

    merge_into(collect_diff(checkout, merge_base, false, timeout)?);
    if status.has_unstaged {
        merge_into(collect_diff(checkout, merge_base, true, timeout)?);
    }
    for rel_path in &status.untracked_paths {
        merge_into(vec![PathSummary {
            base_path: None,
            current_path: Some(rel_path.clone()),
            base_blob: None,
            binary: false,
            untracked: true,
            renamed: false,
            hunks: Vec::new(),
        }]);
    }

    let mut paths: Vec<PathSummary> = by_key.into_values().collect();
    for entry in &mut paths {
        let (hunks, hunk_truncated) =
            normalize_hunks(std::mem::take(&mut entry.hunks), config.max_hunks_per_file);
        entry.hunks = hunks;
        truncated |= hunk_truncated;
    }
    if paths.len() > config.max_paths_per_worktree {
        paths.truncate(config.max_paths_per_worktree);
        truncated = true;
    }

    Ok(WorktreeSummary { paths, truncated })
}

fn collect_diff(
    checkout: &Path,
    merge_base: &str,
    cached: bool,
    timeout: Duration,
) -> Result<Vec<PathSummary>, &'static str> {
    let mut raw_args = vec!["diff", "--no-ext-diff", "--no-textconv", "--no-color", "-M"];
    let mut numstat_args = vec!["diff", "--no-ext-diff", "--no-textconv", "--no-color", "-M"];
    let mut patch_args = vec![
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "-M",
        "-U0",
    ];
    if cached {
        raw_args.push("--cached");
        numstat_args.push("--cached");
        patch_args.push("--cached");
    }
    raw_args.extend(["--raw", "-z", merge_base, "--"]);
    numstat_args.extend(["--numstat", "-z", merge_base, "--"]);
    patch_args.extend([merge_base, "--"]);

    let raw_out = git_read(checkout, &raw_args, timeout)?;
    if raw_out.is_empty() {
        return Ok(Vec::new());
    }
    let mut entries = parse_raw_diff(&raw_out);
    if entries.is_empty() {
        return Ok(Vec::new());
    }

    let numstat_out = git_read(checkout, &numstat_args, timeout)?;
    let binary_paths = parse_binary_numstat(&numstat_out);
    for entry in &mut entries {
        if binary_paths.contains(&entry.header_new) || binary_paths.contains(&entry.header_old) {
            entry.binary = true;
        }
    }

    let patch_out = git_read(checkout, &patch_args, timeout)?;
    let hunks_by_index = parse_patch_hunks(&patch_out, &entries);

    Ok(entries
        .into_iter()
        .enumerate()
        .map(|(index, entry)| {
            let hunks = if entry.binary || entry.base_path.is_none() {
                Vec::new()
            } else {
                hunks_by_index.get(&index).cloned().unwrap_or_default()
            };
            PathSummary {
                base_path: entry.base_path,
                current_path: entry.current_path,
                base_blob: entry.base_blob,
                binary: entry.binary,
                untracked: false,
                renamed: entry.renamed,
                hunks,
            }
        })
        .collect())
}

pub(super) fn git_read(
    root: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<String, &'static str> {
    let output = git_exec(root, args, timeout)?;
    if output.exit_code != Some(0) || !output.stderr.is_empty() {
        return Err("git_command_failed");
    }
    Ok(output.stdout)
}

fn git_exec(root: &Path, args: &[&str], timeout: Duration) -> Result<CommandOutput, &'static str> {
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
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.quotepath=false",
            "-c",
            "diff.mnemonicPrefix=false",
            "-c",
            "diff.noprefix=false",
            "-c",
            "diff.renames=true",
            "-C",
        ])
        .arg(root)
        .args(args);
    execute_command(&mut command, timeout).map_err(|error| match error {
        RunnerError::TimedOut { .. } => "git_timeout",
        RunnerError::OutputTooLarge { .. } => "git_output_too_large",
        RunnerError::InvalidUtf8 => "git_invalid_utf8",
        RunnerError::SpawnFailed(_) | RunnerError::Io(_) => "git_unavailable",
    })
}
