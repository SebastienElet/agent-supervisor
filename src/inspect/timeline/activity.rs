use super::super::format::clock_time;
use super::{ActivityFilter, ActivityLine, TimelineEntry, TimelineSeverity};

const BURST_COLLAPSE_THRESHOLD: usize = 3;

fn format_clock_range(start: Option<&str>, end: Option<&str>) -> String {
    match (start, end) {
        (Some(s), Some(e)) if s != e => format!("{}..{}", clock_time(s), clock_time(e)),
        (Some(s), _) => clock_time(s),
        _ => "--:--:--".to_owned(),
    }
}

fn flush_quiet_passes(
    lines: &mut Vec<ActivityLine>,
    start: &mut Option<String>,
    end: &mut Option<String>,
    count: &mut usize,
) {
    if *count == 0 {
        return;
    }
    let clock = format_clock_range(start.as_deref(), end.as_deref());
    *start = None;
    *end = None;
    let plural = if *count == 1 { "pass" } else { "passes" };
    lines.push(ActivityLine {
        clock,
        tag: "PASS",
        summary: format!("{count} quiet {plural} (no changes)"),
        severity: TimelineSeverity::Quiet,
    });
    *count = 0;
}

fn flush_closed_burst(lines: &mut Vec<ActivityLine>, buf: &mut Vec<&TimelineEntry>) {
    if buf.is_empty() {
        return;
    }
    if buf.len() >= BURST_COLLAPSE_THRESHOLD {
        let newest = buf.first().map(|e| e.at.as_str());
        let oldest = buf.last().map(|e| e.at.as_str());
        let clock = format_clock_range(oldest, newest);
        let obsolete = buf
            .iter()
            .filter(|e| e.burst_kind == Some("obsolete"))
            .count();
        let ack = buf
            .iter()
            .filter(|e| e.burst_kind == Some("acknowledged"))
            .count();
        let total = buf.len();
        let summary = match (ack, obsolete) {
            (0, n) => format!("{n} decisions marked obsolete"),
            (n, 0) => format!("{n} decisions acknowledged"),
            (a, o) => format!("{total} decisions closed ({a} acknowledged · {o} obsolete)"),
        };
        lines.push(ActivityLine {
            clock,
            tag: "DECISION",
            summary,
            severity: TimelineSeverity::Quiet,
        });
    } else {
        for entry in buf.iter() {
            lines.push(ActivityLine {
                clock: clock_time(&entry.at),
                tag: entry.tag,
                summary: entry.summary.clone(),
                severity: entry.severity,
            });
        }
    }
    buf.clear();
}

pub(in crate::inspect) fn global_activity(
    entries: &[TimelineEntry],
    filter: ActivityFilter,
    query: &str,
) -> Vec<ActivityLine> {
    let query_lower = query.trim().to_ascii_lowercase();
    let collapse = filter == ActivityFilter::All && query_lower.is_empty();
    let mut lines = Vec::new();
    let mut quiet_start: Option<String> = None;
    let mut quiet_end: Option<String> = None;
    let mut quiet_count: usize = 0;
    let mut burst_buf: Vec<&TimelineEntry> = Vec::new();

    for entry in entries.iter().rev() {
        if entry.quiet_pass && collapse {
            flush_closed_burst(&mut lines, &mut burst_buf);
            if quiet_end.is_none() {
                quiet_end = Some(entry.at.clone());
            }
            quiet_start = Some(entry.at.clone());
            quiet_count = quiet_count.saturating_add(1);
            continue;
        }
        if entry.quiet_pass || !filter.matches(entry) {
            continue;
        }
        if !query_lower.is_empty() && !entry_matches_query(entry, &query_lower) {
            continue;
        }
        flush_quiet_passes(
            &mut lines,
            &mut quiet_start,
            &mut quiet_end,
            &mut quiet_count,
        );
        if collapse && entry.burst_kind.is_some() {
            burst_buf.push(entry);
            continue;
        }
        flush_closed_burst(&mut lines, &mut burst_buf);
        lines.push(ActivityLine {
            clock: clock_time(&entry.at),
            tag: entry.tag,
            summary: entry.summary.clone(),
            severity: entry.severity,
        });
    }
    flush_quiet_passes(
        &mut lines,
        &mut quiet_start,
        &mut quiet_end,
        &mut quiet_count,
    );
    flush_closed_burst(&mut lines, &mut burst_buf);
    lines
}

fn entry_matches_query(entry: &TimelineEntry, query_lower: &str) -> bool {
    entry.summary.to_ascii_lowercase().contains(query_lower)
        || entry.tag.to_ascii_lowercase().contains(query_lower)
        || entry
            .repository
            .as_deref()
            .is_some_and(|r| r.to_ascii_lowercase().contains(query_lower))
        || entry
            .work_ids
            .iter()
            .any(|w| w.to_ascii_lowercase().contains(query_lower))
}
