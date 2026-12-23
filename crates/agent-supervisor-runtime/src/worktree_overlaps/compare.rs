use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{
    InspectedWorktree, OverlapSeverity, OverlappingPath, PairAdvisory, cache::PathSummary,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BaseHunk {
    pub start: u32,
    pub count: u32,
}

impl BaseHunk {
    #[must_use]
    pub const fn end_inclusive(self) -> u32 {
        if self.count == 0 {
            self.start
        } else {
            self.start.saturating_add(self.count.saturating_sub(1))
        }
    }

    #[must_use]
    pub const fn overlaps(self, other: Self) -> bool {
        match (self.count == 0, other.count == 0) {
            (true, true) => self.start == other.start,
            (true, false) => self.start >= other.start && self.start < other.end_inclusive(),
            (false, true) => other.start >= self.start && other.start < self.end_inclusive(),
            (false, false) => {
                self.start <= other.end_inclusive() && other.start <= self.end_inclusive()
            }
        }
    }

    #[must_use]
    pub const fn overlap_range(self, other: Self) -> Option<Self> {
        if !self.overlaps(other) {
            return None;
        }
        match (self.count == 0, other.count == 0) {
            (true, _) => Some(self),
            (_, true) => Some(other),
            (false, false) => {
                let start = if self.start >= other.start {
                    self.start
                } else {
                    other.start
                };
                let left_end = self.end_inclusive();
                let right_end = other.end_inclusive();
                let end = if left_end <= right_end {
                    left_end
                } else {
                    right_end
                };
                Some(Self {
                    start,
                    count: end.saturating_sub(start).saturating_add(1),
                })
            }
        }
    }

    #[must_use]
    pub const fn gap_lines(self, other: Self) -> Option<u32> {
        if self.overlaps(other) {
            return None;
        }
        match (self.count == 0, other.count == 0) {
            (true, true) => Some(self.start.abs_diff(other.start)),
            (true, false) => {
                if self.start < other.start {
                    Some(other.start.saturating_sub(self.start).saturating_sub(1))
                } else {
                    Some(self.start.saturating_sub(other.end_inclusive()))
                }
            }
            (false, true) => {
                if other.start < self.start {
                    Some(self.start.saturating_sub(other.start).saturating_sub(1))
                } else {
                    Some(other.start.saturating_sub(self.end_inclusive()))
                }
            }
            (false, false) => {
                if self.end_inclusive() < other.start {
                    Some(
                        other
                            .start
                            .saturating_sub(self.end_inclusive())
                            .saturating_sub(1),
                    )
                } else {
                    Some(
                        self.start
                            .saturating_sub(other.end_inclusive())
                            .saturating_sub(1),
                    )
                }
            }
        }
    }
}

pub(super) fn normalize_hunks(mut hunks: Vec<BaseHunk>, max_hunks: usize) -> (Vec<BaseHunk>, bool) {
    hunks.sort();
    hunks.dedup();
    let mut merged: Vec<BaseHunk> = Vec::with_capacity(hunks.len());
    for hunk in hunks {
        if let Some(last) = merged.last_mut()
            && last.count > 0
            && hunk.count > 0
            && last.overlaps(hunk)
        {
            let new_end = last.end_inclusive().max(hunk.end_inclusive());
            last.count = new_end.saturating_sub(last.start).saturating_add(1);
            continue;
        }
        merged.push(hunk);
    }
    let truncated = merged.len() > max_hunks;
    if truncated {
        merged.truncate(max_hunks);
    }
    (merged, truncated)
}

pub(super) fn compare_group(
    worktrees: &[InspectedWorktree],
    proximity_lines: u32,
) -> Vec<PairAdvisory> {
    let mut ordered: Vec<&InspectedWorktree> = worktrees.iter().collect();
    ordered.sort_by(|left, right| left.reference.cmp(&right.reference));

    let mut advisories = Vec::new();
    for (index, left) in ordered.iter().enumerate() {
        for right in ordered.iter().skip(index.saturating_add(1)) {
            if let Some(advisory) = compare_pair(left, right, proximity_lines) {
                advisories.push(advisory);
            }
        }
    }
    advisories
}

fn compare_pair(
    left: &InspectedWorktree,
    right: &InspectedWorktree,
    proximity_lines: u32,
) -> Option<PairAdvisory> {
    let mut collisions: BTreeMap<String, OverlappingPath> = BTreeMap::new();

    for left_path in &left.summary.paths {
        for right_path in &right.summary.paths {
            let Some(collision) = compare_path_entries(left_path, right_path, proximity_lines)
            else {
                continue;
            };
            collisions
                .entry(collision.path.clone())
                .and_modify(|existing| merge_collision(existing, &collision))
                .or_insert(collision);
        }
    }

    if collisions.is_empty() {
        return None;
    }

    let mut paths: Vec<OverlappingPath> = collisions.into_values().collect();
    paths.sort_by(|a, b| (a.severity, &a.path).cmp(&(b.severity, &b.path)));

    let overlapping_hunk_paths = paths
        .iter()
        .filter(|path| path.severity == OverlapSeverity::OverlappingHunks)
        .count();
    let nearby_hunk_paths = paths
        .iter()
        .filter(|path| path.severity == OverlapSeverity::NearbyHunks)
        .count();
    let shared_only_paths = paths
        .iter()
        .filter(|path| path.severity == OverlapSeverity::SharedPaths)
        .count();

    let severity = if overlapping_hunk_paths > 0 {
        OverlapSeverity::OverlappingHunks
    } else if nearby_hunk_paths > 0 {
        OverlapSeverity::NearbyHunks
    } else {
        OverlapSeverity::SharedPaths
    };

    Some(PairAdvisory {
        repository: left.repository.clone(),
        base_ref: left.base_ref.clone(),
        left: left.reference.clone(),
        right: right.reference.clone(),
        severity,
        overlapping_hunk_paths,
        nearby_hunk_paths,
        shared_only_paths,
        paths,
    })
}

fn compare_path_entries(
    left: &PathSummary,
    right: &PathSummary,
    proximity_lines: u32,
) -> Option<OverlappingPath> {
    let same_base = left
        .base_path
        .as_deref()
        .zip(right.base_path.as_deref())
        .is_some_and(|(a, b)| a == b);
    let same_current = left
        .current_path
        .as_deref()
        .zip(right.current_path.as_deref())
        .is_some_and(|(a, b)| a == b);

    if !same_base && !same_current {
        return None;
    }

    let canonical_path = if same_base {
        left.base_path.clone()?
    } else {
        left.current_path.clone()?
    };

    let other_path = [
        left.current_path.as_deref(),
        right.current_path.as_deref(),
        left.base_path.as_deref(),
        right.base_path.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find(|candidate| *candidate != canonical_path)
    .map(ToOwned::to_owned);

    let binary = left.binary || right.binary;
    let untracked = left.untracked || right.untracked;
    let renamed = left.renamed || right.renamed;

    let compatible_base_blobs = same_base
        && !binary
        && !untracked
        && left.base_blob.is_some()
        && left.base_blob == right.base_blob;

    let mut overlapping_ranges = Vec::new();
    let mut min_line_gap: Option<u32> = None;

    if compatible_base_blobs && !left.hunks.is_empty() && !right.hunks.is_empty() {
        for a in &left.hunks {
            for b in &right.hunks {
                if let Some(range) = a.overlap_range(*b) {
                    overlapping_ranges.push(range);
                } else if let Some(gap) = a.gap_lines(*b) {
                    min_line_gap = Some(min_line_gap.map_or(gap, |best| best.min(gap)));
                }
            }
        }
        overlapping_ranges.sort();
        overlapping_ranges.dedup();
    }

    let severity = if !overlapping_ranges.is_empty() {
        OverlapSeverity::OverlappingHunks
    } else if min_line_gap.is_some_and(|gap| gap <= proximity_lines) {
        OverlapSeverity::NearbyHunks
    } else {
        OverlapSeverity::SharedPaths
    };

    Some(OverlappingPath {
        path: canonical_path,
        other_path,
        severity,
        binary,
        untracked,
        renamed,
        overlapping_ranges,
        min_line_gap: (severity == OverlapSeverity::NearbyHunks)
            .then_some(min_line_gap)
            .flatten(),
    })
}

fn merge_collision(existing: &mut OverlappingPath, incoming: &OverlappingPath) {
    if incoming.severity < existing.severity {
        existing.severity = incoming.severity;
    }
    existing.binary |= incoming.binary;
    existing.untracked |= incoming.untracked;
    existing.renamed |= incoming.renamed;
    if existing.other_path.is_none() {
        existing.other_path.clone_from(&incoming.other_path);
    }
    existing
        .overlapping_ranges
        .extend_from_slice(&incoming.overlapping_ranges);
    existing.overlapping_ranges.sort();
    existing.overlapping_ranges.dedup();
    existing.min_line_gap = match (existing.min_line_gap, incoming.min_line_gap) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
}
