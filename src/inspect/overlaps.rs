use std::fmt::Write as _;

use agent_supervisor_runtime::{
    observations::Observations,
    worktree_overlaps::{
        BaseHunk, CoverageGap, CoverageGapKind, OverlapSeverity, OverlappingPath, PairAdvisory,
        WorktreeOverlapReport, WorktreeRef,
    },
};

use super::pipeline::PipelineRow;

const MAX_DETAIL_PATHS: usize = 20;

pub(super) fn rows(observations: &Observations) -> Vec<PipelineRow> {
    let Some(report) = observations
        .worktree_overlaps
        .as_ref()
        .filter(|report| report.enabled)
    else {
        return Vec::new();
    };
    let mut rows: Vec<PipelineRow> = report
        .advisories
        .iter()
        .map(|advisory| pair_row(advisory, report))
        .collect();
    if !report.complete_coverage && !report.coverage_gaps.is_empty() {
        rows.push(coverage_row(&report.coverage_gaps));
    }
    rows
}

fn pair_row(advisory: &PairAdvisory, report: &WorktreeOverlapReport) -> PipelineRow {
    let pair = format!(
        "{} <-> {}",
        format_ref(&advisory.left),
        format_ref(&advisory.right)
    );
    let coverage = if report.complete_coverage {
        "complete".to_owned()
    } else {
        format!("incomplete ({} gap(s))", report.coverage_gaps.len())
    };
    let mut detail = format!(
        "Repository    {}\nBase ref      {}\nPair          {pair}\nSeverity      {}\nSummary       {} overlapping hunks, {} nearby hunks, {} shared paths\nCoverage      {coverage}\nPolicy        Read-only advisory; no checkout, merge, rebase, automatic hold or patch sharing\nPaths",
        advisory.repository,
        advisory.base_ref,
        advisory.severity.label(),
        advisory.overlapping_hunk_paths,
        advisory.nearby_hunk_paths,
        advisory.shared_only_paths,
    );
    for path in advisory.paths.iter().take(MAX_DETAIL_PATHS) {
        let _ = write!(detail, "\n  {}", format_path(path));
    }
    let omitted = advisory.paths.len().saturating_sub(MAX_DETAIL_PATHS);
    if omitted > 0 {
        let _ = write!(detail, "\n  +{omitted} more path(s)");
    }

    let short_pair = format!(
        "Overlap {} ↔ {}",
        compact_worktree_ref(&advisory.left),
        compact_worktree_ref(&advisory.right)
    );
    PipelineRow {
        title: format!("Worktree overlap · {}", advisory.severity.label()),
        short_title: Some(short_pair),
        origin: format!("{} · {pair}", advisory.repository),
        status: match advisory.severity {
            OverlapSeverity::OverlappingHunks => "OVERLAP",
            OverlapSeverity::NearbyHunks | OverlapSeverity::SharedPaths => "ADVISORY",
        }
        .to_owned(),
        delivery: "Advisory only · no automatic hold".to_owned(),
        detail,
        work_id: advisory
            .left
            .issue_key
            .clone()
            .or_else(|| advisory.right.issue_key.clone()),
        repository: Some(advisory.repository.clone()),
        badge_hint: Some(format!("{} f.", advisory.paths.len())),
        ..PipelineRow::default()
    }
}

fn coverage_row(gaps: &[CoverageGap]) -> PipelineRow {
    let suffix = if gaps.len() == 1 { "" } else { "s" };
    let mut detail = String::from(
        "Coverage      incomplete\nPolicy        Read-only advisory; missing bases or unreadable worktrees limit overlap detection\nGaps",
    );
    for gap in gaps.iter().take(MAX_DETAIL_PATHS) {
        let kind = match gap.kind {
            CoverageGapKind::MissingBase => "missing_base",
            CoverageGapKind::UnreadableWorktree => "unreadable_worktree",
            CoverageGapKind::SummaryTruncated => "summary_truncated",
        };
        let repo = gap
            .repository
            .as_deref()
            .map_or(String::new(), |repo| format!(" ({repo})"));
        let _ = write!(
            detail,
            "\n  {}{repo} [{kind}]: {}",
            gap.workspace_id, gap.reason
        );
    }
    let omitted = gaps.len().saturating_sub(MAX_DETAIL_PATHS);
    if omitted > 0 {
        let _ = write!(detail, "\n  +{omitted} more gap(s)");
    }

    PipelineRow {
        title: "Worktree overlap · incomplete coverage".to_owned(),
        origin: format!("Git worktrees · {} coverage gap{suffix}", gaps.len()),
        status: "ADVISORY".to_owned(),
        delivery: "Partial inspection · no automatic hold".to_owned(),
        detail,
        badge_hint: Some(format!("{}g", gaps.len())),
        ..PipelineRow::default()
    }
}

fn compact_worktree_ref(reference: &WorktreeRef) -> String {
    if let Some(issue_key) = reference.issue_key.as_deref()
        && let Some((_, num)) = issue_key.rsplit_once('#')
    {
        return format!("#{num}");
    }
    reference.workspace_id.clone()
}

fn format_ref(reference: &WorktreeRef) -> String {
    reference
        .issue_key
        .as_deref()
        .or(reference.branch.as_deref())
        .map_or_else(
            || reference.workspace_id.clone(),
            |label| format!("{} ({label})", reference.workspace_id),
        )
}

fn format_path(path: &OverlappingPath) -> String {
    let mut label = path.other_path.as_deref().map_or_else(
        || path.path.clone(),
        |other| format!("{} -> {other}", path.path),
    );
    let mut tags = vec![path.severity.label().to_owned()];
    if path.renamed {
        tags.push("renamed".to_owned());
    }
    if path.binary {
        tags.push("binary".to_owned());
    }
    if path.untracked {
        tags.push("untracked".to_owned());
    }
    if !path.overlapping_ranges.is_empty() {
        let ranges = path
            .overlapping_ranges
            .iter()
            .take(4)
            .map(|hunk| format_hunk(*hunk))
            .collect::<Vec<_>>()
            .join(", ");
        tags.push(format!("base {ranges}"));
    } else if let Some(gap) = path.min_line_gap {
        tags.push(format!("gap {gap}L"));
    }
    let _ = write!(label, " [{}]", tags.join(", "));
    label
}

fn format_hunk(hunk: BaseHunk) -> String {
    if hunk.count <= 1 {
        format!("L{}", hunk.start)
    } else {
        format!("L{}-L{}", hunk.start, hunk.end_inclusive())
    }
}
