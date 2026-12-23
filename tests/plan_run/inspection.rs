use super::*;
use std::process::Command;

fn inspect(h: &Harness, command: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(command)
        .args(["--at", "2026-12-15T14:01:00Z", "--state-dir"])
        .arg(&h.root)
        .env_clear()
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

#[test]
fn inspection_recomputes_instead_of_trusting_cached_queue_and_counts() -> Result<(), Box<dyn Error>>
{
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Skipped),
    };
    let report = h.pass(0, &source, &dispatcher)?;
    let expected = report.plan.ok_or("plan")?;
    let path = h.root.join("observations.json");
    let mut observations: Value = serde_json::from_slice(&fs::read(&path)?)?;
    *observations.pointer_mut("/plan/items").ok_or("items")? = json!([]);
    *observations
        .pointer_mut("/plan/capacity/active/used")
        .ok_or("used")? = json!(999);
    fs::write(&path, serde_json::to_vec(&observations)?)?;
    let before = fs::read(&path)?;
    let status: Value = serde_json::from_str(&inspect(&h, &["status", "--json"])?)?;
    assert_eq!(
        status.pointer("/plan/items").ok_or("status items")?,
        &serde_json::to_value(expected.items)?
    );
    assert_eq!(status.pointer("/capacity/active/used"), Some(&json!(0)));
    assert_eq!(status.pointer("/capacity/manual"), Some(&json!(0)));
    let explain: Value = serde_json::from_str(&inspect(&h, &["explain", "--json"])?)?;
    assert_eq!(
        status.pointer("/plan/items").ok_or("status items")?,
        explain.pointer("/plan/items").ok_or("explain items")?
    );
    let top = inspect(&h, &["top", "--snapshot", "--view", "queue"])?;
    for text in [
        "ACTIVE 0/3",
        "MANUAL 0",
        "OPEN 0/6",
        "WAKEUPS 0/4",
        "NEXT 01:00",
        "READY",
        "Review wait 0s",
        "PRs reviewed then merged 0",
    ] {
        assert!(top.contains(text), "missing {text}: {top}");
    }
    assert_eq!(fs::read(path)?, before);
    Ok(())
}

#[test]
fn top_snapshot_omits_exclusions_from_attention_and_its_badge() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let report = h.pass(
        0,
        &Source::new(),
        &agent_supervisor_runtime::run::DisabledWakeupDispatcher,
    )?;
    let mut input = report.plan.and_then(|plan| plan.input).ok_or("input")?;
    let original = input.snapshot.candidates.first_mut().ok_or("candidate")?;
    let mut blocked = original.clone();
    original.labels.push("no-agent".into());
    blocked.id = "managed".into();
    blocked.work_id = "acme-corp/service#2".into();
    blocked.readiness = agent_supervisor_planning::Readiness::Blocked;
    input.snapshot.candidates.push(blocked);
    let path = h.root.join("observations.json");
    let mut observations: Value = serde_json::from_slice(&fs::read(&path)?)?;
    *observations.pointer_mut("/plan/input").ok_or("input")? = serde_json::to_value(input)?;
    fs::write(path, serde_json::to_vec(&observations)?)?;

    let attention = inspect(&h, &["top", "--snapshot"])?;
    assert!(attention.contains("Attention (1)"), "{attention}");
    assert!(!attention.contains("EXCLUDED"), "{attention}");
    assert!(
        attention
            .lines()
            .any(|line| line.contains("› Issue · acme-corp/service#2") && line.contains("BLOCKED")),
        "{attention}"
    );
    let all = inspect(&h, &["top", "--snapshot", "--view", "all"])?;
    for text in [
        "Attention (1)",
        "EXCLUDED NO_AGENT",
        "acme-corp/service#2",
        "BLOCKED",
    ] {
        assert!(all.contains(text), "missing {text}: {all}");
    }
    Ok(())
}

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

fn mixed_workloads(repo: Option<&RepositoryId>) -> Vec<agent_supervisor_planning::Workload> {
    (0..5)
        .map(|index| agent_supervisor_planning::Workload {
            work_id: format!("existing-{index}"),
            repository: (index == 0).then(|| repo.cloned()).flatten(),
            active_slots: usize::from(index < 2),
            manual_slots: 0,
        })
        .chain((0..4).map(|index| agent_supervisor_planning::Workload {
            work_id: format!("manual-{index}"),
            repository: None,
            active_slots: 0,
            manual_slots: 1,
        }))
        .collect()
}

#[test]
fn queue_snapshot_renders_all_wait_reasons_and_nonzero_metrics() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_planning::{
        CandidateKind, Dependency, DependencyResolution, Priority, Readiness,
    };
    let mut h = Harness::new()?;
    for repo in ["acme-corp/web", "acme-corp/docs"] {
        h.policies.planning.repositories.insert(
            RepositoryId::parse(repo)?,
            RepositoryRule {
                policy: RepositoryPolicy::Assigned,
                user: Some("acme-user".into()),
                active_cap: None,
            },
        );
    }
    let report = h.pass(
        0,
        &Source::new(),
        &agent_supervisor_runtime::run::DisabledWakeupDispatcher,
    )?;
    let mut input = report.plan.ok_or("plan")?.input.ok_or("input")?;
    let template = input
        .snapshot
        .candidates
        .first()
        .ok_or("candidate")?
        .clone();
    let mut candidates = Vec::new();
    for (index, repo) in ["service", "web", "docs", "web", "service", "web"]
        .into_iter()
        .enumerate()
    {
        let mut candidate = template.clone();
        candidate.id = format!("candidate-{index}");
        candidate.work_id = format!("acme-corp/{repo}#{}", index + 10);
        candidate.repository = Some(RepositoryId::parse(format!("acme-corp/{repo}"))?);
        match index {
            0 => candidate.priority = Priority::P0,
            2 => candidate.dependencies.push(Dependency {
                key: "acme-corp/docs#7".into(),
                resolution: DependencyResolution::Open,
            }),
            3 => candidate.readiness = Readiness::Blocked,
            4 => {
                candidate.kind = CandidateKind::Review;
                candidate.readiness = Readiness::WaitingForCi;
                candidate.queued_at = Timestamp::parse("2026-12-15T13:00:00Z")?;
            }
            5 => candidate.metadata_complete = false,
            _ => {}
        }
        candidates.push(candidate);
    }
    input.snapshot.candidates = candidates;
    input.snapshot.workload = mixed_workloads(template.repository.as_ref());
    let path = h.root.join("observations.json");
    let mut observations: Value = serde_json::from_slice(&fs::read(&path)?)?;
    *observations.get_mut("plan").ok_or("plan")? =
        serde_json::to_value(agent_supervisor_runtime::plan::plan(
            &input.snapshot,
            &input.policy,
            &input.state,
            &input.evaluated_at,
        )?)?;
    fs::write(&path, serde_json::to_vec(&observations)?)?;
    let frame = inspect(&h, &["top", "--snapshot", "--view", "queue"])?;
    for text in [
        "ACTIVE 2/3",
        "MANUAL 4",
        "OPEN 5/6",
        "READY",
        "WAIT depends on acme-corp/docs#7",
        "WAIT repo busy (1/1)",
        "BLOCKED",
        "REVIEW",
        "NEEDS_TRIAGE",
        "Review wait 3660s",
    ] {
        assert!(frame.contains(text), "missing {text}: {frame}");
    }
    let status: Value = serde_json::from_str(&inspect(&h, &["status", "--json"])?)?;
    for (pointer, expected) in [
        ("/capacity/active/used", json!(2)),
        ("/capacity/manual", json!(4)),
        ("/capacity/open/used", json!(5)),
        ("/metrics/review_wait/0/seconds", json!(3660)),
    ] {
        assert_eq!(status.pointer(pointer), Some(&expected), "{pointer}");
    }
    Ok(())
}
