use super::*;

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
    let before: BTreeMap<_, _> = fs::read_dir(&h.root)?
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
    let now = Timestamp::parse("2026-12-15T14:02:00Z")?;
    let first = agent_supervisor_runtime::run::preview_pass(
        &h.store,
        now.clone(),
        &EmptyHerdr,
        &[&source],
        &Quota,
        &h.policies,
    )?;
    let second = agent_supervisor_runtime::run::preview_pass(
        &h.store,
        now,
        &EmptyHerdr,
        &[&source],
        &Quota,
        &h.policies,
    )?;
    assert_eq!(first, second);
    let planned = first.plan.ok_or("plan")?;
    assert_eq!(planned.selected().count(), 1);
    assert_eq!(
        planned.items.first().ok_or("item")?.candidate.priority,
        agent_supervisor_planning::Priority::P0
    );
    for entry in fs::read_dir(&h.root)? {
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
    fs::remove_dir(&h.root)?;
    let report = agent_supervisor_runtime::run::preview_pass(
        &h.store,
        Timestamp::parse("2026-12-15T14:00:00Z")?,
        &EmptyHerdr,
        &[&Source::new()],
        &Quota,
        &h.policies,
    )?;
    assert_eq!(report.plan.ok_or("plan")?.selected().count(), 1);
    assert!(!h.root.exists());
    Ok(())
}

#[test]
fn task_census_includes_healthy_planned_work_once_across_restart() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    for minute in 0..3 {
        let store = StateStore::new(&h.root, RunMode::Live);
        run_pass_with_planning(
            &store,
            Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z"))?,
            &EmptyHerdr,
            &[&source],
            &Quota,
            &agent_supervisor_runtime::run::DisabledWakeupDispatcher,
            &h.policies,
        )?;
        let state = store.load_state()?.ok_or("state")?;
        let metrics = state.planning().incidents.metrics();
        assert_eq!(metrics.occurrences, 0);
        let version = metrics
            .by_version
            .get(env!("CARGO_PKG_VERSION"))
            .ok_or("version")?;
        assert_eq!(version.tasks, 1);
        assert_eq!(version.incidents_per_100_tasks, Some(0.0));
    }
    Ok(())
}
