use std::collections::{BTreeMap, BTreeSet};

use super::BaseHunk;

const ZERO_OID_PREFIX: &str = "0000000000000000000000000000000000000000";

pub(super) struct StatusSummary {
    pub(super) raw: String,
    pub(super) has_unstaged: bool,
    pub(super) dirty_paths: Vec<String>,
    pub(super) untracked_paths: Vec<String>,
}

pub(super) struct RawDiffEntry {
    pub(super) base_path: Option<String>,
    pub(super) current_path: Option<String>,
    pub(super) base_blob: Option<String>,
    pub(super) header_old: String,
    pub(super) header_new: String,
    pub(super) renamed: bool,
    pub(super) binary: bool,
}

pub(super) fn parse_status(raw: String) -> StatusSummary {
    let mut has_unstaged = false;
    let mut dirty_paths = Vec::new();
    let mut untracked_paths = Vec::new();
    let mut tokens = raw.split('\0').filter(|token| !token.is_empty());

    while let Some(entry) = tokens.next() {
        let bytes = entry.as_bytes();
        let (Some(&index_code), Some(&wt_code), Some(path)) =
            (bytes.first(), bytes.get(1), entry.get(3..))
        else {
            continue;
        };
        if index_code == b'?' && wt_code == b'?' {
            untracked_paths.push(path.to_owned());
            continue;
        }
        if wt_code != b' ' {
            has_unstaged = true;
        }
        dirty_paths.push(path.to_owned());
        if matches!(index_code, b'R' | b'C')
            && let Some(orig) = tokens.next()
        {
            dirty_paths.push(orig.to_owned());
        }
    }
    dirty_paths.sort();
    dirty_paths.dedup();
    untracked_paths.sort();
    untracked_paths.dedup();
    StatusSummary {
        raw,
        has_unstaged,
        dirty_paths,
        untracked_paths,
    }
}

pub(super) fn parse_raw_diff(raw: &str) -> Vec<RawDiffEntry> {
    let mut entries = Vec::new();
    let mut tokens = raw.split('\0');
    while let Some(meta) = tokens.next() {
        let Some(meta) = meta.strip_prefix(':') else {
            continue;
        };
        let parts: Vec<&str> = meta.split_whitespace().collect();
        let (Some(&old_oid), Some(&status)) = (parts.get(2), parts.get(4)) else {
            continue;
        };
        let status_code = status.as_bytes().first().copied().unwrap_or_default();
        let is_rename = status_code == b'R';
        let is_copy = status_code == b'C';
        let Some(first_path) = tokens.next() else {
            break;
        };
        let (header_old, header_new, base_path, current_path) = if is_rename || is_copy {
            let Some(second_path) = tokens.next() else {
                break;
            };
            (
                first_path.to_owned(),
                second_path.to_owned(),
                Some(first_path.to_owned()),
                Some(second_path.to_owned()),
            )
        } else if status_code == b'A' {
            (
                first_path.to_owned(),
                first_path.to_owned(),
                None,
                Some(first_path.to_owned()),
            )
        } else if status_code == b'D' {
            (
                first_path.to_owned(),
                first_path.to_owned(),
                Some(first_path.to_owned()),
                None,
            )
        } else {
            (
                first_path.to_owned(),
                first_path.to_owned(),
                Some(first_path.to_owned()),
                Some(first_path.to_owned()),
            )
        };
        let base_blob = (base_path.is_some() && !old_oid.starts_with(ZERO_OID_PREFIX))
            .then(|| old_oid.to_owned());
        entries.push(RawDiffEntry {
            base_path,
            current_path,
            base_blob,
            header_old,
            header_new,
            renamed: is_rename,
            binary: false,
        });
    }
    entries
}

pub(super) fn parse_binary_numstat(raw: &str) -> BTreeSet<String> {
    let mut binaries = BTreeSet::new();
    let mut tokens = raw.split('\0');
    while let Some(token) = tokens.next() {
        if token.is_empty() {
            continue;
        }
        let mut fields = token.splitn(3, '\t');
        let (Some(added), Some(deleted), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let is_binary = added == "-" && deleted == "-";
        if path.is_empty() {
            let old = tokens.next();
            let new = tokens.next();
            if is_binary {
                if let Some(old) = old {
                    binaries.insert(old.to_owned());
                }
                if let Some(new) = new {
                    binaries.insert(new.to_owned());
                }
            }
        } else if is_binary {
            binaries.insert(path.to_owned());
        }
    }
    binaries
}

pub(super) fn parse_patch_hunks(
    patch: &str,
    entries: &[RawDiffEntry],
) -> BTreeMap<usize, Vec<BaseHunk>> {
    let mut by_index: BTreeMap<usize, Vec<BaseHunk>> = BTreeMap::new();
    let mut current_index: Option<usize> = None;
    let mut next_cursor = 0usize;

    for line in patch.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            current_index = find_entry_index(entries, rest, &mut next_cursor);
            continue;
        }
        if let (Some(index), Some(hunk)) = (current_index, parse_hunk_header(line)) {
            by_index.entry(index).or_default().push(hunk);
        }
    }
    by_index
}

fn find_entry_index(
    entries: &[RawDiffEntry],
    diff_rest: &str,
    cursor: &mut usize,
) -> Option<usize> {
    let matches_entry = |entry: &RawDiffEntry| {
        let expected = format!("a/{} b/{}", entry.header_old, entry.header_new);
        diff_rest == expected
    };
    if let Some(entry) = entries.get(*cursor)
        && matches_entry(entry)
    {
        let found = *cursor;
        *cursor = found.saturating_add(1);
        return Some(found);
    }
    for (index, entry) in entries.iter().enumerate() {
        if matches_entry(entry) {
            *cursor = index.saturating_add(1);
            return Some(index);
        }
    }
    None
}

pub(super) fn parse_hunk_header(line: &str) -> Option<BaseHunk> {
    let rest = line.strip_prefix("@@ -")?;
    let old_range = rest.split_whitespace().next()?;
    if let Some((start_str, count_str)) = old_range.split_once(',') {
        Some(BaseHunk {
            start: start_str.parse().ok()?,
            count: count_str.parse().ok()?,
        })
    } else {
        Some(BaseHunk {
            start: old_range.parse().ok()?,
            count: 1,
        })
    }
}
