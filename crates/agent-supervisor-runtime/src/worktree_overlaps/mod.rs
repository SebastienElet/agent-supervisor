mod cache;
mod compare;
mod diff;
mod git;
mod parse;

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use agent_supervisor_domain::Timestamp;
use agent_supervisor_process::herdr::ActiveWorktree;
use serde::{Deserialize, Serialize};

pub use cache::{WORKTREE_OVERLAP_CACHE_FILE_NAME, WorktreeSummaryCache};
pub use compare::BaseHunk;

const DEFAULT_PROXIMITY_LINES: u32 = 3;
const DEFAULT_MAX_CACHED_WORKTREES: usize = 64;
const DEFAULT_MAX_PATHS_PER_WORKTREE: usize = 256;
const DEFAULT_MAX_HUNKS_PER_FILE: usize = 64;
const DEFAULT_MAX_PAIRS: usize = 64;

fn default_base_refs() -> Vec<String> {
    vec![
        "origin/main".to_owned(),
        "main".to_owned(),
        "origin/master".to_owned(),
        "master".to_owned(),
    ]
}

const fn default_proximity_lines() -> u32 {
    DEFAULT_PROXIMITY_LINES
}

const fn default_max_cached_worktrees() -> usize {
    DEFAULT_MAX_CACHED_WORKTREES
}

const fn default_max_paths_per_worktree() -> usize {
    DEFAULT_MAX_PATHS_PER_WORKTREE
}

const fn default_max_hunks_per_file() -> usize {
    DEFAULT_MAX_HUNKS_PER_FILE
}

const fn default_max_pairs() -> usize {
    DEFAULT_MAX_PAIRS
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorktreeOverlapConfig {
    pub enabled: bool,
    #[serde(default = "default_base_refs")]
    pub base_refs: Vec<String>,
    #[serde(default = "default_proximity_lines")]
    pub proximity_lines: u32,
    #[serde(default = "default_max_cached_worktrees")]
    pub max_cached_worktrees: usize,
    #[serde(default = "default_max_paths_per_worktree")]
    pub max_paths_per_worktree: usize,
    #[serde(default = "default_max_hunks_per_file")]
    pub max_hunks_per_file: usize,
    #[serde(default = "default_max_pairs")]
    pub max_pairs: usize,
}

impl Default for WorktreeOverlapConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_refs: default_base_refs(),
            proximity_lines: DEFAULT_PROXIMITY_LINES,
            max_cached_worktrees: DEFAULT_MAX_CACHED_WORKTREES,
            max_paths_per_worktree: DEFAULT_MAX_PATHS_PER_WORKTREE,
            max_hunks_per_file: DEFAULT_MAX_HUNKS_PER_FILE,
            max_pairs: DEFAULT_MAX_PAIRS,
        }
    }
}

impl WorktreeOverlapConfig {
    /// Validates worktree overlap bounds and candidate base reference names.
    ///
    /// # Errors
    /// Returns a diagnostic message when any bound is zero or a base ref is malformed.
    pub fn validate(&self) -> Result<(), String> {
        if self.base_refs.is_empty() {
            return Err("worktree_overlaps.base_refs must not be empty".to_owned());
        }
        for base_ref in &self.base_refs {
            let trimmed = base_ref.trim();
            if trimmed.is_empty()
                || trimmed != base_ref
                || trimmed.starts_with('-')
                || trimmed.bytes().any(|b| b.is_ascii_control() || b == b' ')
            {
                return Err(format!(
                    "worktree_overlaps.base_refs contains invalid reference `{base_ref}`"
                ));
            }
        }
        if self.max_cached_worktrees == 0
            || self.max_paths_per_worktree == 0
            || self.max_hunks_per_file == 0
            || self.max_pairs == 0
        {
            return Err("worktree_overlaps bounds must be >= 1".to_owned());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlapSeverity {
    OverlappingHunks,
    NearbyHunks,
    SharedPaths,
}

impl OverlapSeverity {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::OverlappingHunks => "overlapping hunks",
            Self::NearbyHunks => "nearby hunks",
            Self::SharedPaths => "shared paths",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WorktreeRef {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlappingPath {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_path: Option<String>,
    pub severity: OverlapSeverity,
    #[serde(default)]
    pub binary: bool,
    #[serde(default)]
    pub untracked: bool,
    #[serde(default)]
    pub renamed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlapping_ranges: Vec<BaseHunk>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_line_gap: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairAdvisory {
    pub repository: String,
    pub base_ref: String,
    pub left: WorktreeRef,
    pub right: WorktreeRef,
    pub severity: OverlapSeverity,
    pub overlapping_hunk_paths: usize,
    pub nearby_hunk_paths: usize,
    pub shared_only_paths: usize,
    pub paths: Vec<OverlappingPath>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageGapKind {
    MissingBase,
    UnreadableWorktree,
    SummaryTruncated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageGap {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    pub kind: CoverageGapKind,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WorktreeOverlapReport {
    pub enabled: bool,
    pub inspected_worktrees: usize,
    pub cached_summaries: usize,
    pub refreshed_summaries: usize,
    pub complete_coverage: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advisories: Vec<PairAdvisory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub coverage_gaps: Vec<CoverageGap>,
}

struct InspectedWorktree {
    repo_key: String,
    repository: String,
    base_ref: String,
    reference: WorktreeRef,
    summary: cache::WorktreeSummary,
}

/// Inspects active Git worktrees in read-only mode, updating `cache` with bounded summaries and
/// returning one advisory per affected worktree pair within each repository.
#[must_use]
pub fn inspect_worktrees(
    worktrees: &[ActiveWorktree],
    config: &WorktreeOverlapConfig,
    cache: &mut WorktreeSummaryCache,
    now: &Timestamp,
    timeout: Duration,
) -> WorktreeOverlapReport {
    if !config.enabled {
        return WorktreeOverlapReport::default();
    }

    let mut report = WorktreeOverlapReport {
        enabled: true,
        inspected_worktrees: 0,
        cached_summaries: 0,
        refreshed_summaries: 0,
        complete_coverage: true,
        advisories: Vec::new(),
        coverage_gaps: Vec::new(),
    };

    let mut groups: BTreeMap<String, Vec<InspectedWorktree>> = BTreeMap::new();
    let mut seen_checkouts = BTreeSet::new();

    for worktree in worktrees {
        match git::inspect_one(worktree, config, cache, now, timeout, &mut seen_checkouts) {
            git::InspectOutcome::DuplicateCheckout => {}
            git::InspectOutcome::Inspected {
                inspected,
                cache_hit,
            } => {
                report.inspected_worktrees = report.inspected_worktrees.saturating_add(1);
                if cache_hit {
                    report.cached_summaries = report.cached_summaries.saturating_add(1);
                } else {
                    report.refreshed_summaries = report.refreshed_summaries.saturating_add(1);
                }
                if inspected.summary.truncated {
                    report.coverage_gaps.push(CoverageGap {
                        workspace_id: inspected.reference.workspace_id.clone(),
                        repository: Some(inspected.repository.clone()),
                        kind: CoverageGapKind::SummaryTruncated,
                        reason: "worktree summary exceeded configured path or hunk bounds"
                            .to_owned(),
                    });
                }
                groups
                    .entry(inspected.repo_key.clone())
                    .or_default()
                    .push(inspected);
            }
            git::InspectOutcome::Gap(gap) => {
                report.coverage_gaps.push(gap);
            }
        }
    }

    cache.evict_to(config.max_cached_worktrees);

    let mut advisories = Vec::new();
    for repo_worktrees in groups.values() {
        advisories.extend(compare::compare_group(
            repo_worktrees,
            config.proximity_lines,
        ));
    }
    advisories.sort_by(|left, right| {
        (left.severity, &left.repository, &left.left, &left.right).cmp(&(
            right.severity,
            &right.repository,
            &right.left,
            &right.right,
        ))
    });
    if advisories.len() > config.max_pairs {
        advisories.truncate(config.max_pairs);
        report.coverage_gaps.push(CoverageGap {
            workspace_id: "summary".to_owned(),
            repository: None,
            kind: CoverageGapKind::SummaryTruncated,
            reason: "affected worktree pairs exceeded configured max_pairs".to_owned(),
        });
    }

    report.coverage_gaps.sort_by(|left, right| {
        (
            &left.workspace_id,
            left.kind,
            &left.repository,
            &left.reason,
        )
            .cmp(&(
                &right.workspace_id,
                right.kind,
                &right.repository,
                &right.reason,
            ))
    });
    report.advisories = advisories;
    report.complete_coverage = report.coverage_gaps.is_empty();
    report
}
