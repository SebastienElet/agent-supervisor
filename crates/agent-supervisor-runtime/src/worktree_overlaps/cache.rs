use std::{collections::BTreeMap, fmt::Write as _, fs};

use agent_supervisor_domain::Timestamp;
use agent_supervisor_store::{sha256, store::StatePaths};
use serde::{Deserialize, Serialize};

use super::BaseHunk;

pub const WORKTREE_OVERLAP_CACHE_FILE_NAME: &str = "worktree-overlap-cache.json";
const CACHE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct WorktreeFingerprint {
    pub(super) base_ref: String,
    pub(super) upstream_tip: String,
    pub(super) head_oid: String,
    pub(super) merge_base_oid: String,
    pub(super) working_state_digest: String,
    pub(super) max_paths_per_worktree: usize,
    pub(super) max_hunks_per_file: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PathSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) base_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) current_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) base_blob: Option<String>,
    #[serde(default)]
    pub(super) binary: bool,
    #[serde(default)]
    pub(super) untracked: bool,
    #[serde(default)]
    pub(super) renamed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) hunks: Vec<BaseHunk>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct WorktreeSummary {
    pub(super) paths: Vec<PathSummary>,
    #[serde(default)]
    pub(super) truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CachedWorktreeEntry {
    pub(super) fingerprint: WorktreeFingerprint,
    pub(super) summary: WorktreeSummary,
    pub(super) last_used_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorktreeSummaryCache {
    schema_version: u32,
    entries: BTreeMap<String, CachedWorktreeEntry>,
}

impl Default for WorktreeSummaryCache {
    fn default() -> Self {
        Self {
            schema_version: CACHE_SCHEMA_VERSION,
            entries: BTreeMap::new(),
        }
    }
}

impl WorktreeSummaryCache {
    #[must_use]
    pub fn load(paths: &StatePaths) -> Self {
        let path = paths.state_dir().join(WORKTREE_OVERLAP_CACHE_FILE_NAME);
        let Ok(bytes) = fs::read(path) else {
            return Self::default();
        };
        serde_json::from_slice::<Self>(&bytes)
            .ok()
            .filter(|cache| cache.schema_version == CACHE_SCHEMA_VERSION)
            .unwrap_or_default()
    }

    #[must_use]
    pub fn entries_len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn lookup(
        &mut self,
        key: &str,
        fingerprint: &WorktreeFingerprint,
        now: &Timestamp,
    ) -> Option<WorktreeSummary> {
        let entry = self.entries.get_mut(key)?;
        if &entry.fingerprint != fingerprint {
            return None;
        }
        entry.last_used_at = now.clone();
        Some(entry.summary.clone())
    }

    pub(super) fn insert(
        &mut self,
        key: String,
        fingerprint: WorktreeFingerprint,
        summary: WorktreeSummary,
        now: Timestamp,
    ) {
        self.entries.insert(
            key,
            CachedWorktreeEntry {
                fingerprint,
                summary,
                last_used_at: now,
            },
        );
    }

    pub(super) fn evict_to(&mut self, max_entries: usize) {
        if self.entries.len() <= max_entries {
            return;
        }
        let mut order: Vec<(Timestamp, String)> = self
            .entries
            .iter()
            .map(|(key, entry)| (entry.last_used_at.clone(), key.clone()))
            .collect();
        order.sort();
        let to_remove = self.entries.len().saturating_sub(max_entries);
        for (_, key) in order.into_iter().take(to_remove) {
            self.entries.remove(&key);
        }
    }
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = sha256(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}
