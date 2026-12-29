use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use agent_supervisor_domain::CommitSha;

use super::{SquashVerification, SystemGitAdapter};

const LS_TREE_CHUNK_SIZE: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
struct TreeEntry {
    mode: String,
    oid: String,
}

impl SystemGitAdapter {
    pub(super) fn verify_squash_merge_impl(
        &self,
        path: &Path,
        head: &CommitSha,
        merge_commit: &CommitSha,
        destination_branch: &str,
    ) -> Result<SquashVerification, String> {
        let Some(dest_tip) = self.resolve_origin_branch(path, destination_branch)? else {
            return Ok(SquashVerification::MergeCommitNotOnDestination);
        };
        if !self.commit_exists_local(path, merge_commit)? {
            return Ok(SquashVerification::MergeCommitNotOnDestination);
        }
        if !self.is_ancestor_commit(path, merge_commit, &dest_tip)? {
            return Ok(SquashVerification::MergeCommitNotOnDestination);
        }
        let Some(parent) = self.single_parent_of(path, merge_commit)? else {
            return Ok(SquashVerification::MergeHistoryAmbiguous);
        };
        let Some(base) = self.unique_merge_base(path, head, &parent)? else {
            return Ok(SquashVerification::MergeHistoryAmbiguous);
        };
        let changed_local = self.diff_tree_entries(path, &base, head)?;
        if changed_local.is_empty() {
            return Ok(SquashVerification::DifferingLocalPath);
        }
        if !self.paths_match_tree(path, merge_commit, &changed_local)? {
            return Ok(SquashVerification::DifferingLocalPath);
        }
        let touched_locally = self.touched_paths_in_range(path, &base, head)?;
        let reverted_candidates: Vec<String> = touched_locally
            .into_iter()
            .filter(|candidate| !changed_local.contains_key(candidate))
            .collect();
        if !reverted_candidates.is_empty() {
            let changed_by_squash = self.diff_tree_entries(path, &parent, merge_commit)?;
            let reverted_expected: BTreeMap<String, Option<TreeEntry>> = reverted_candidates
                .into_iter()
                .filter_map(|candidate| {
                    changed_by_squash
                        .get(&candidate)
                        .cloned()
                        .map(|expected| (candidate, expected))
                })
                .collect();
            if !reverted_expected.is_empty()
                && !self.paths_match_tree(path, head, &reverted_expected)?
            {
                return Ok(SquashVerification::DifferingLocalPath);
            }
        }
        Ok(SquashVerification::Verified)
    }

    fn resolve_origin_branch(
        &self,
        path: &Path,
        destination_branch: &str,
    ) -> Result<Option<CommitSha>, String> {
        if destination_branch.is_empty()
            || destination_branch.starts_with('-')
            || destination_branch.contains('\0')
        {
            return Ok(None);
        }
        let refname = format!("refs/remotes/origin/{destination_branch}");
        let format_check = self.git(path, &["check-ref-format", &refname])?;
        if !format_check.stderr.is_empty() {
            return Err("git_inspection_failed".to_owned());
        }
        if format_check.exit_code != Some(0) {
            return Ok(None);
        }
        let rev = format!("{refname}^{{commit}}");
        let output = self.git(path, &["rev-parse", "--verify", "--quiet", &rev])?;
        if !output.stderr.is_empty() {
            return Err("git_inspection_failed".to_owned());
        }
        if output.exit_code != Some(0) {
            return Ok(None);
        }
        let sha = CommitSha::parse(output.stdout.trim())
            .map_err(|_| "git_inspection_failed".to_owned())?;
        Ok(Some(sha))
    }

    fn commit_exists_local(&self, path: &Path, commit: &CommitSha) -> Result<bool, String> {
        let rev = format!("{commit}^{{commit}}");
        let output = self.git(path, &["rev-parse", "--verify", "--quiet", &rev])?;
        if !output.stderr.is_empty() {
            return Err("git_inspection_failed".to_owned());
        }
        Ok(output.exit_code == Some(0) && output.stdout.trim() == commit.as_str())
    }

    fn is_ancestor_commit(
        &self,
        path: &Path,
        ancestor: &CommitSha,
        descendant: &CommitSha,
    ) -> Result<bool, String> {
        let output = self.git(
            path,
            &[
                "merge-base",
                "--is-ancestor",
                ancestor.as_str(),
                descendant.as_str(),
            ],
        )?;
        if !output.stderr.is_empty() {
            return Err("git_inspection_failed".to_owned());
        }
        match output.exit_code {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err("git_inspection_failed".to_owned()),
        }
    }

    fn single_parent_of(
        &self,
        path: &Path,
        commit: &CommitSha,
    ) -> Result<Option<CommitSha>, String> {
        let raw = self.read(path, &["rev-list", "--parents", "-n", "1", commit.as_str()])?;
        let tokens: Vec<&str> = raw.split_whitespace().collect();
        let [actual, parent] = tokens.as_slice() else {
            return Ok(None);
        };
        if *actual != commit.as_str() {
            return Err("git_inspection_failed".to_owned());
        }
        CommitSha::parse(*parent)
            .map(Some)
            .map_err(|_| "git_inspection_failed".to_owned())
    }

    fn unique_merge_base(
        &self,
        path: &Path,
        first: &CommitSha,
        second: &CommitSha,
    ) -> Result<Option<CommitSha>, String> {
        let output = self.git(
            path,
            &["merge-base", "--all", first.as_str(), second.as_str()],
        )?;
        if !output.stderr.is_empty() {
            return Err("git_inspection_failed".to_owned());
        }
        match output.exit_code {
            Some(1) => Ok(None),
            Some(0) => {
                let lines: Vec<&str> = output
                    .stdout
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .collect();
                let [base] = lines.as_slice() else {
                    return Ok(None);
                };
                CommitSha::parse(*base)
                    .map(Some)
                    .map_err(|_| "git_inspection_failed".to_owned())
            }
            _ => Err("git_inspection_failed".to_owned()),
        }
    }

    fn diff_tree_entries(
        &self,
        path: &Path,
        from: &CommitSha,
        to: &CommitSha,
    ) -> Result<BTreeMap<String, Option<TreeEntry>>, String> {
        let raw = self.read(
            path,
            &[
                "diff-tree",
                "-r",
                "--no-renames",
                "--no-commit-id",
                "--no-abbrev",
                "-z",
                from.as_str(),
                to.as_str(),
            ],
        )?;
        parse_raw_diff_entries(&raw)
    }

    fn touched_paths_in_range(
        &self,
        path: &Path,
        base: &CommitSha,
        head: &CommitSha,
    ) -> Result<BTreeSet<String>, String> {
        let range = format!("{base}..{head}");
        let raw = self.read(
            path,
            &[
                "log",
                "--format=",
                "--raw",
                "--no-renames",
                "--no-abbrev",
                "-z",
                "--no-merges",
                &range,
            ],
        )?;
        let entries = parse_raw_diff_entries(&raw)?;
        Ok(entries.into_keys().collect())
    }

    fn paths_match_tree(
        &self,
        path: &Path,
        commit: &CommitSha,
        expected: &BTreeMap<String, Option<TreeEntry>>,
    ) -> Result<bool, String> {
        let present: Vec<(&str, &TreeEntry)> = expected
            .iter()
            .filter_map(|(file, entry)| entry.as_ref().map(|entry| (file.as_str(), entry)))
            .collect();
        let deleted: Vec<&str> = expected
            .iter()
            .filter_map(|(file, entry)| entry.is_none().then_some(file.as_str()))
            .collect();

        for chunk in present.chunks(LS_TREE_CHUNK_SIZE) {
            let paths: Vec<&str> = chunk.iter().map(|(file, _)| *file).collect();
            let actual = self.ls_tree_entries(path, commit, &paths)?;
            for (file, expected_entry) in chunk {
                let Some((actual_kind, actual_entry)) = actual.get(*file) else {
                    return Ok(false);
                };
                if actual_kind == "tree" || actual_entry != *expected_entry {
                    return Ok(false);
                }
            }
        }

        for chunk in deleted.chunks(LS_TREE_CHUNK_SIZE) {
            let actual = self.ls_tree_entries(path, commit, chunk)?;
            for file in chunk {
                if let Some((actual_kind, _)) = actual.get(*file)
                    && actual_kind != "tree"
                {
                    return Ok(false);
                }
            }
        }

        Ok(true)
    }

    fn ls_tree_entries(
        &self,
        path: &Path,
        commit: &CommitSha,
        paths: &[&str],
    ) -> Result<BTreeMap<String, (String, TreeEntry)>, String> {
        let mut args = Vec::with_capacity(paths.len() + 5);
        args.push("--literal-pathspecs");
        args.push("ls-tree");
        args.push("-z");
        args.push(commit.as_str());
        args.push("--");
        args.extend_from_slice(paths);
        let raw = self.read(path, &args)?;
        parse_ls_tree_entries(&raw)
    }
}

fn parse_raw_diff_entries(raw: &str) -> Result<BTreeMap<String, Option<TreeEntry>>, String> {
    let mut entries = BTreeMap::new();
    let mut fields = raw.split('\0');
    while let Some(meta) = fields.next() {
        let meta = meta.trim_start_matches('\n');
        if meta.is_empty() {
            continue;
        }
        let Some(rest) = meta.strip_prefix(':') else {
            return Err("git_inspection_failed".to_owned());
        };
        let parts: Vec<&str> = rest.split(' ').collect();
        let [_old_mode, new_mode, _old_oid, new_oid, status] = parts.as_slice() else {
            return Err("git_inspection_failed".to_owned());
        };
        if status.starts_with('R') || status.starts_with('C') {
            return Err("git_inspection_failed".to_owned());
        }
        let Some(file) = fields.next().filter(|file| !file.is_empty()) else {
            return Err("git_inspection_failed".to_owned());
        };
        let value = if *status == "D" {
            None
        } else {
            if *new_mode == "000000" {
                return Err("git_inspection_failed".to_owned());
            }
            Some(TreeEntry {
                mode: (*new_mode).to_owned(),
                oid: (*new_oid).to_owned(),
            })
        };
        entries.insert(file.to_owned(), value);
    }
    Ok(entries)
}

fn parse_ls_tree_entries(raw: &str) -> Result<BTreeMap<String, (String, TreeEntry)>, String> {
    let mut entries = BTreeMap::new();
    for record in raw.split('\0').filter(|record| !record.is_empty()) {
        let Some((meta, file)) = record.split_once('\t') else {
            return Err("git_inspection_failed".to_owned());
        };
        let parts: Vec<&str> = meta.split(' ').collect();
        let [mode, kind, oid] = parts.as_slice() else {
            return Err("git_inspection_failed".to_owned());
        };
        entries.insert(
            file.to_owned(),
            (
                (*kind).to_owned(),
                TreeEntry {
                    mode: (*mode).to_owned(),
                    oid: (*oid).to_owned(),
                },
            ),
        );
    }
    Ok(entries)
}
