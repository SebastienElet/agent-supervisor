use std::{cell::Cell, collections::BTreeMap, error::Error, fs};

use agent_supervisor_planning::Priority;
use agent_supervisor_runtime::run::{WakeupOutcome, preview_pass};
use serde_json::json;

use crate::runtime_support::{codexbar::StubCodexbar, herdr::StaticHerdr, ts};

use super::{Dispatcher, Harness, Source};

#[test]
fn preview_simulates_reconciliation_and_leaves_every_live_file_unchanged()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Skipped),
    };
    h.pass(0, &source, &dispatcher)?;
    source.edit(
        "labels",
        json!({"nodes":[{"name":"P0"}],"pageInfo":{"hasNextPage":false}}),
    )?;
    let before: BTreeMap<_, _> = fs::read_dir(h.root.path())?
        .map(|entry| {
            let entry = entry?;
            Ok((
                entry.file_name(),
                if entry.file_type()?.is_file() {
                    Some(fs::read(entry.path())?)
                } else {
                    None
                },
            ))
        })
        .collect::<Result<_, std::io::Error>>()?;
    let now = ts("2026-12-15T14:02:00Z")?;
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let first = preview_pass(
        &h.store,
        now.clone(),
        &herdr,
        &[&source],
        &codexbar,
        &h.policies,
    )?;
    let second = preview_pass(&h.store, now, &herdr, &[&source], &codexbar, &h.policies)?;
    assert_eq!(first, second);
    let planned = first.plan.ok_or("plan")?;
    assert_eq!(planned.selected().count(), 1);
    assert_eq!(
        planned.items.first().ok_or("item")?.candidate.priority,
        Priority::P0
    );
    for entry in fs::read_dir(h.root.path())? {
        let entry = entry?;
        let previous = before
            .get(&entry.file_name())
            .ok_or("preview created a file")?;
        if let Some(bytes) = previous {
            assert_eq!(fs::read(entry.path())?, *bytes);
        }
    }
    assert_eq!(dispatcher.calls.get(), 0);
    let live = h.pass(2, &source, &dispatcher)?.plan.ok_or("live plan")?;
    assert_eq!(planned.items, live.items);
    Ok(())
}

#[test]
fn preview_of_a_new_installation_creates_no_state_or_lock() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    fs::remove_dir(h.root.path())?;
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let report = preview_pass(
        &h.store,
        ts("2026-12-15T14:00:00Z")?,
        &herdr,
        &[&Source::new()],
        &codexbar,
        &h.policies,
    )?;
    assert_eq!(report.plan.ok_or("plan")?.selected().count(), 1);
    assert!(!h.root.path().exists());
    Ok(())
}
