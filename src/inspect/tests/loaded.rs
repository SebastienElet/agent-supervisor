use std::{error::Error, fs};

use agent_supervisor_store::store::{RunMode, StateStore};

use super::super::{
    Snapshot, status_digest,
    timeline::ActivityFilter,
    tui::{RenderState, View, render_to_string},
};
use super::{loaded_fixture::seed_realistic_loaded_state, support::temp_dir};

fn assert_loaded_wide_frame(snapshot: &Snapshot) -> Result<(), Box<dyn Error>> {
    let wide = render_to_string(snapshot, &RenderState::default(), 120, 32)?;
    assert!(
        !wide.contains("┐┌"),
        "glued square boxes still present:\n{wide}"
    );
    assert!(
        wide.contains('╭') && wide.contains('┬') && wide.contains('╯'),
        "expected rounded joined borders:\n{wide}"
    );
    assert!(
        !wide.contains("DISABLED:"),
        "unexpected DISABLED banner on normal view:\n{wide}"
    );
    for token in ["#420", "#888", "#999"] {
        assert!(wide.contains(token), "rail/inspector lost {token}:\n{wide}");
    }
    assert!(
        !wide.contains("dec_a1b2c3d4e5f60718293a4b5c6d7e8f90112233445566"),
        "raw 48-char decision hash leaked into inspector/timeline:\n{wide}"
    );
    assert!(
        !wide.contains("herdr:status=blocked:seq=5:terminal=term_live_1"),
        "raw EventId leaked into inspector:\n{wide}"
    );
    let tl_start = wide
        .find("Correlated timeline")
        .ok_or("missing Correlated timeline")?;
    let tl_slice = &wide[tl_start..];
    let pos_1535 = tl_slice.find("15:35:00").ok_or("missing 15:35:00 hook")?;
    let pos_1515 = tl_slice
        .find("15:15:00")
        .ok_or("missing 15:15:00 webhook/decision")?;
    let pos_1505 = tl_slice
        .find("15:05:00")
        .ok_or("missing 15:05:00 older hook")?;
    assert!(
        pos_1535 < pos_1515 && pos_1515 < pos_1505,
        "correlated timeline must be newest-first (15:35 < 15:15 < 15:05):\n{wide}"
    );
    assert!(
        !tl_slice.contains("status=blocked:seq=5"),
        "raw herdr event key leaked into timeline:\n{tl_slice}"
    );
    let first_line = wide.lines().next().ok_or("header")?;
    assert!(
        first_line.contains("pass 15:40") && first_line.contains("NEXT "),
        "expected compact right-aligned pass HH:MM and NEXT MM:SS:\n{first_line}"
    );
    Ok(())
}

#[test]
fn realistic_loaded_state_filters_closed_history_preserves_issue_numbers_and_orders_timeline_newest_first()
-> Result<(), Box<dyn Error>> {
    let root = temp_dir("tui-loaded-realistic")?;
    let store = StateStore::new(&root, RunMode::Live);
    seed_realistic_loaded_state(&store)?;
    let snapshot = Snapshot::read_at(&store, Some("2026-12-23T15:40:00Z"))?;

    let attention_rows = View::Attention.rows(&snapshot);
    assert!(
        attention_rows
            .iter()
            .all(|row| row.status != "OBSOLETE" && row.status != "HANDLED"),
        "closed decisions leaked into Attention"
    );
    let cleanup_in_attention = attention_rows
        .iter()
        .filter(|row| row.status == "CLEANUP")
        .count();
    assert!(
        cleanup_in_attention <= 3,
        "expected bounded Recent cleanups (<=3), got {cleanup_in_attention}"
    );
    assert!(View::All.rows(&snapshot).len() >= 70);

    let digest = status_digest::render(&snapshot);
    assert!(digest.contains("1 blocked agent(s)"), "{digest}");
    assert!(!digest.contains("OBSOLETE"), "{digest}");
    assert!(!digest.contains("HANDLED"), "{digest}");
    assert!(!digest.contains("51 blocked"), "{digest}");
    for token in ["#420", "#888", "#999"] {
        assert!(
            digest.contains(token),
            "missing {token} in status:\n{digest}"
        );
    }

    assert_loaded_wide_frame(&snapshot)?;

    let queue_wide = render_to_string(
        &snapshot,
        &RenderState {
            view: View::Queue,
            ..RenderState::default()
        },
        120,
        30,
    )?;
    assert!(queue_wide.contains("#888"), "{queue_wide}");
    assert!(queue_wide.contains("#999"), "{queue_wide}");

    let activity = render_to_string(
        &snapshot,
        &RenderState {
            view: View::Log,
            activity_filter: ActivityFilter::All,
            ..RenderState::default()
        },
        120,
        30,
    )?;
    assert!(
        !activity.contains("dec_00_abcdef0123456789abcdef0123456789abcdef01"),
        "{activity}"
    );
    assert!(activity.contains("decisions"), "{activity}");

    let narrow = render_to_string(&snapshot, &RenderState::default(), 80, 24)?;
    let narrow_lines: Vec<&str> = narrow.lines().collect();
    assert_eq!(narrow_lines.len(), 24, "{narrow}");
    for line in &narrow_lines {
        assert!(line.chars().count() <= 80, "{line}");
    }
    assert!(narrow.contains('╭') && narrow.contains('╰'), "{narrow}");
    assert!(narrow.contains("#420"), "{narrow}");

    fs::remove_dir_all(root)?;
    Ok(())
}
