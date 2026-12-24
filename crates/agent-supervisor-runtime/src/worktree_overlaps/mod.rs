mod cache;
mod compare;
mod diff;
mod git;
mod parse;

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

pub use agent_supervisor_config::WorktreeOverlapConfig;
use agent_supervisor_domain::Timestamp;
use agent_supervisor_process::herdr::ActiveWorktree;
use serde::{Deserialize, Serialize};

pub use cache::{WORKTREE_OVERLAP_CACHE_FILE_NAME, WorktreeSummaryCache};
pub use compare::BaseHunk;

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
