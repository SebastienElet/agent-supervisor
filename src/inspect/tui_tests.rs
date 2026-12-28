use std::{error::Error, fs, path::PathBuf};

use agent_supervisor_domain::{RepositoryId, Timestamp};
use agent_supervisor_planning::{
    Candidate, CandidateKind, Priority, Readiness, RepositoryPolicy, RepositoryRule, StepTrigger,
};
use agent_supervisor_runtime::{
    observations::Observations,
    plan::{PlanPolicy, PlanSnapshot, plan},
    run::{RunError, dispatch::DispatchCommand},
};
use agent_supervisor_store::{
    planning::PlanState,
    store::{MachineState, RunLockAcquisition, RunMode, StateStore},
};
use clap::Parser;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;

use super::{
    Snapshot,
    inspector::InspectorMode,
    interaction::Interaction,
    status_digest,
    timeline::ActivityFilter,
    tui::{RenderState, TopArgs, View, render_error_to_string, render_to_string},
};

#[derive(Parser)]
struct TopCli {
    #[command(flatten)]
    args: TopArgs,
}

struct NoopCommands;
impl DispatchCommand for NoopCommands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        Err(RunError::WakeupDispatch {
            message: format!("unexpected command {program} {args:?}"),
        })
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        Err(RunError::WakeupDispatch {
            message: format!("unexpected text command {program} {args:?}"),
        })
    }
}

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/inspect")
}

fn temp_dir(name: &str) -> Result<PathBuf, Box<dyn Error>> {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "supervisor-tui-test-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::create_dir_all(&root)?;
    Ok(root)
}

const fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn wide_and_narrow_snapshots_render_cleanly_without_broken_borders() -> Result<(), Box<dyn Error>> {
    let store = StateStore::new(fixture_dir(), RunMode::Live);
    let snapshot = Snapshot::read_at(&store, Some("2026-12-01T10:12:30Z"))?;
    let state = RenderState::default();

    let wide = render_to_string(&snapshot, &state, 128, 34)?;
    let first_line = wide.lines().next().ok_or("status bar")?;
    assert!(first_line.contains("LIVE"), "{first_line}");
    assert!(first_line.contains("ACTIVE 0/3"), "{first_line}");
    assert!(first_line.contains("pass 10:12"), "{first_line}");
    assert!(first_line.contains("NEXT 01:30"), "{first_line}");
    assert!(!first_line.contains("ERR 0"), "{first_line}");
    assert!(!first_line.contains("INC 0"), "{first_line}");
    assert!(
        wide.lines()
            .any(|line| line.contains("Work │ Attention") && line.contains("Inspector │ [Detail]")),
        "expected side-by-side split rail on wide frame:\n{wide}"
    );
    assert!(wide.contains("Correlated timeline"), "{wide}");
    assert!(wide.contains("10:10:00"), "{wide}");
    assert!(!wide.contains("2026-12-01T10:10:00Z WEBHOOK"), "{wide}");

    let narrow = render_to_string(&snapshot, &state, 80, 24)?;
    let narrow_lines: Vec<&str> = narrow.lines().collect();
    assert_eq!(narrow_lines.len(), 24, "{narrow}");
    for line in &narrow_lines {
        assert!(
            line.chars().count() <= 80,
            "line exceeds 80 cols ({}): {line}",
            line.chars().count()
        );
    }
    let bar = narrow_lines.first().copied().unwrap_or_default();
    assert!(bar.contains("LIVE"), "{bar}");
    assert!(bar.contains("A:0/3"), "{bar}");
    assert!(bar.contains("N:01:30"), "{bar}");
    let rail_row = narrow_lines
        .iter()
        .position(|line| line.contains("Work │ Attention"))
        .ok_or("narrow rail header")?;
    let inspector_row = narrow_lines
        .iter()
        .position(|line| line.contains("Inspector │ [Detail]"))
        .ok_or("narrow inspector header")?;
    assert!(
        rail_row < inspector_row,
        "expected stacked layout:\n{narrow}"
    );
    Ok(())
}

fn seed_correlated_state(store: &StateStore) -> Result<(), Box<dyn Error>> {
    let now = Timestamp::parse("2026-12-23T10:15:00Z")?;
    let mut state = MachineState::empty(RunMode::Live, now.clone());
    state.planning_mut().session_events = serde_json::from_str(
        r#"{
        "sessions": {
            "sess-a": {"session":"sess-a","source":"claude_code","terminal_id":"term-a","work_id":"acme-corp/service#10","current_attempt":1,"last_event_id":"evt-a2","last_kind":"permission_wait","last_error_class":"none","last_event_at":"2026-12-23T10:12:00Z","last_ingested_at":"2026-12-23T10:15:00Z","reconciliation":"corroborated","stop_observed":false,"permission_wait_observed":true,"starts":1,"permission_waits":1,"tool_failures":1,"api_errors":0,"stops":0},
            "sess-b": {"session":"sess-b","source":"claude_code","terminal_id":"term-b","work_id":"acme-corp/other#99","current_attempt":1,"last_event_id":"evt-b1","last_kind":"api_error","last_error_class":"rate_limit","last_event_at":"2026-12-23T10:13:00Z","last_ingested_at":"2026-12-23T10:15:00Z","reconciliation":"observed","stop_observed":false,"permission_wait_observed":false,"starts":0,"permission_waits":0,"tool_failures":0,"api_errors":1,"stops":0}
        },
        "recent_events": [
            {"event_id":"evt-a1","source":"claude_code","session":"sess-a","terminal_id":"term-a","attempt":1,"timestamp":"2026-12-23T10:11:00Z","ingested_at":"2026-12-23T10:15:00Z","kind":"tool_failure","error_class":"timeout","reconciliation":"corroborated"},
            {"event_id":"evt-a2","source":"claude_code","session":"sess-a","terminal_id":"term-a","attempt":1,"timestamp":"2026-12-23T10:12:00Z","ingested_at":"2026-12-23T10:15:00Z","kind":"permission_wait","error_class":"none","reconciliation":"observed"},
            {"event_id":"evt-b1","source":"claude_code","session":"sess-b","terminal_id":"term-b","attempt":1,"timestamp":"2026-12-23T10:13:00Z","ingested_at":"2026-12-23T10:15:00Z","kind":"api_error","error_class":"rate_limit","reconciliation":"observed"}
        ]
    }"#,
    )?;

    let mut policy = PlanPolicy::default();
    policy.repositories.insert(
        RepositoryId::parse("acme-corp/service")?,
        RepositoryRule {
            policy: RepositoryPolicy::Trusted,
            user: Some("work-bot".into()),
            active_cap: None,
        },
    );
    let candidate = Candidate {
        id: "issue:acme-corp/service#10".into(),
        work_id: "acme-corp/service#10".into(),
        repository: Some(RepositoryId::parse("acme-corp/service")?),
        human_request: None,
        trigger: StepTrigger::Automatic,
        readiness: Readiness::Ready,
        step_score: None,
        kind: CandidateKind::Issue,
        issue: true,
        resume_authorized: false,
        priority: Priority::P1,
        queued_at: Timestamp::parse("2026-12-23T10:00:00Z")?,
        author: Some("work-bot".into()),
        assignees: vec![],
        labels: vec![],
        open: true,
        linked_pr: false,
        active_session: false,
        metadata_complete: true,
        dependencies: vec![],
        available: true,
    };
    let planned = plan(
        &PlanSnapshot {
            candidates: vec![candidate],
            workload: vec![],
            quota_used_percent: Some(15.0),
            default_provider_pool: None,
            profile_routes: std::collections::BTreeMap::new(),
            unresolved_workflow_events: std::collections::BTreeMap::new(),
            non_launching_steps: std::collections::BTreeMap::new(),
        },
        &policy,
        &PlanState::default(),
        &now,
    )?;

    let mut observations: Observations = serde_json::from_str(
        r#"{
        "passes": [
            {"at":"2026-12-23T10:02:00Z","outcome":"evaluated","errors":[],"failed_wakeup":false,"counters":null,"deferred_by":null},
            {"at":"2026-12-23T10:04:00Z","outcome":"evaluated","errors":[],"failed_wakeup":false,"counters":null,"deferred_by":null},
            {"at":"2026-12-23T10:06:00Z","outcome":"evaluated","errors":[],"failed_wakeup":false,"counters":null,"deferred_by":null}
        ],
        "state_updated_at": "2026-12-23T10:15:00Z",
        "queue": [],
        "sources": {},
        "worktree_overlaps": {
            "enabled":true,"inspected_worktrees":2,"cached_summaries":0,"refreshed_summaries":2,"complete_coverage":true,
            "advisories":[{"repository":"acme-corp/service","base_ref":"origin/main","left":{"workspace_id":"w1","branch":"issue-10-fix","issue_key":"acme-corp/service#10"},"right":{"workspace_id":"w2","branch":"issue-11-fix","issue_key":"acme-corp/service#11"},"severity":"overlapping_hunks","overlapping_hunk_paths":1,"nearby_hunk_paths":0,"shared_only_paths":0,"paths":[{"path":"src/lib.rs","severity":"overlapping_hunks"}]}]
        }
    }"#,
    )?;
    observations.plan = Some(planned);

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    lock.save_state(&state)?;
    lock.save_observations(&observations)?;
    lock.release()?;
    Ok(())
}

#[test]
fn correlated_timeline_isolates_item_events_and_collapses_quiet_passes()
-> Result<(), Box<dyn Error>> {
    let root = temp_dir("correlated")?;
    let store = StateStore::new(&root, RunMode::Live);
    seed_correlated_state(&store)?;
    let snapshot = Snapshot::read_at(&store, Some("2026-12-23T10:15:00Z"))?;

    let queue_frame = render_to_string(
        &snapshot,
        &RenderState {
            view: View::Queue,
            ..RenderState::default()
        },
        132,
        36,
    )?;
    assert!(
        queue_frame.contains("tool_failure:timeout"),
        "{queue_frame}"
    );
    assert!(queue_frame.contains("permission_wait"), "{queue_frame}");
    assert!(!queue_frame.contains("OVERLAP"), "{queue_frame}");
    assert!(
        !queue_frame.contains("api_error:rate_limit"),
        "unrelated event leaked:\n{queue_frame}"
    );

    let activity_all = render_to_string(
        &snapshot,
        &RenderState {
            view: View::Log,
            activity_filter: ActivityFilter::All,
            ..RenderState::default()
        },
        132,
        36,
    )?;
    assert!(
        activity_all.contains("3 quiet passes (no changes)"),
        "{activity_all}"
    );
    assert!(
        activity_all.contains("api_error:rate_limit"),
        "{activity_all}"
    );

    let activity_hooks = render_to_string(
        &snapshot,
        &RenderState {
            view: View::Log,
            activity_filter: ActivityFilter::SessionHooks,
            ..RenderState::default()
        },
        132,
        36,
    )?;
    assert!(
        activity_hooks.contains("tool_failure:timeout"),
        "{activity_hooks}"
    );
    assert!(
        activity_hooks.contains("api_error:rate_limit"),
        "{activity_hooks}"
    );
    assert!(
        !activity_hooks.contains("3 quiet passes"),
        "{activity_hooks}"
    );
    assert!(!activity_hooks.contains("OVERLAP"), "{activity_hooks}");

    let digest = status_digest::render(&snapshot);
    for token in [
        "AGENT SUPERVISOR [LIVE]",
        "PRIO",
        "NEXT / BLOCKER",
        "Session",
        "1 tool_failure",
        "1 permission_wait",
        "1 api_error",
    ] {
        assert!(digest.contains(token), "missing {token}:\n{digest}");
    }
    assert!(!digest.contains("Overlaps"), "{digest}");

    fs::remove_dir_all(root)?;
    Ok(())
}

fn render_interaction_frame(
    ui: &Interaction,
    snapshot: &Snapshot,
    width: u16,
    height: u16,
) -> Result<String, Box<dyn Error>> {
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))?;
    terminal.draw(|frame| ui.render(frame, snapshot))?;
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            if let Some(cell) = terminal.backend().buffer().cell((x, y)) {
                out.push_str(cell.symbol());
            }
        }
        out.push('\n');
    }
    Ok(out)
}

#[test]
fn interactive_rules_subtab_live_filter_and_activity_toggle_have_no_collisions()
-> Result<(), Box<dyn Error>> {
    let root = temp_dir("interaction")?;
    fs::write(
        root.join("config.toml"),
        "version = 1\n[contexts.default.repositories.\"demo-org/agent-supervisor\"]\nforge = \"github\"\n[contexts.default.repositories.\"demo-org/dotfiles\"]\nforge = \"github\"\n",
    )?;
    let store = StateStore::new(fixture_dir(), RunMode::Live);
    let snapshot = Snapshot::read_at(&store, Some("2026-12-01T10:12:30Z"))?;
    let args = TopCli::try_parse_from([
        "top",
        "--config",
        root.join("config.toml").to_str().ok_or("path")?,
    ])?
    .args;

    let mut ui = Interaction::new(View::Attention);
    ui.refresh(&snapshot);
    let send = |ui: &mut Interaction, code: KeyCode| {
        ui.key(press(code), Some(&snapshot), &store, &args, &NoopCommands)
    };

    assert!(!send(&mut ui, KeyCode::Char('?')));
    assert_eq!(ui.inspector_mode, InspectorMode::Rules);
    let rules_frame = render_interaction_frame(&ui, &snapshot, 132, 34)?;
    assert!(rules_frame.contains("Work │ Attention"), "{rules_frame}");
    assert!(rules_frame.contains("[? Rules]"), "{rules_frame}");

    assert!(!send(&mut ui, KeyCode::Char('?')));
    assert_eq!(ui.inspector_mode, InspectorMode::Detail);

    assert!(!send(&mut ui, KeyCode::Char('/')));
    assert!(ui.filter_editing);
    for c in "dotfiles".chars() {
        assert!(!send(&mut ui, KeyCode::Char(c)));
    }
    assert!(!send(&mut ui, KeyCode::Char('q')));
    assert!(!send(&mut ui, KeyCode::Backspace));
    assert!(!send(&mut ui, KeyCode::Enter));
    assert!(!ui.filter_editing);
    assert_eq!(ui.filter, "dotfiles");
    assert_eq!(ui.view.len_filtered(&snapshot, &ui.filter), 1);

    assert!(!send(&mut ui, KeyCode::Esc));
    assert!(ui.filter.is_empty());

    assert!(!send(&mut ui, KeyCode::Char('t')));
    assert_eq!(ui.view, View::Log);
    assert_eq!(ui.activity_filter, ActivityFilter::All);
    assert!(!send(&mut ui, KeyCode::Char('c')));
    assert_eq!(ui.activity_filter, ActivityFilter::Urgent);
    assert!(!send(&mut ui, KeyCode::Tab));
    assert_eq!(ui.activity_filter, ActivityFilter::SessionHooks);
    assert!(!send(&mut ui, KeyCode::Char('t')));
    assert_eq!(ui.view, View::Attention);

    assert!(!send(&mut ui, KeyCode::Char('m')));
    assert_eq!(ui.view, View::Metrics);
    assert!(!send(&mut ui, KeyCode::Char('j')));
    assert_eq!(ui.scroll, 1);
    assert!(!send(&mut ui, KeyCode::Char('k')));
    assert_eq!(ui.scroll, 0);
    assert!(!send(&mut ui, KeyCode::Esc));
    assert_eq!(ui.view, View::Attention);
    assert!(!send(&mut ui, KeyCode::Char('7')));
    assert_eq!(ui.view, View::Metrics);
    assert!(!send(&mut ui, KeyCode::Char('m')));
    assert_eq!(ui.view, View::Attention);

    assert!(send(&mut ui, KeyCode::Char('q')));
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn edge_states_render_clearly_in_top_and_status() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("edge-states")?;
    let live_store = StateStore::new(&root, RunMode::Live);
    let empty_snapshot = Snapshot::read_at(&live_store, Some("2026-12-23T10:00:00Z"))?;

    let uninit_wide = render_to_string(&empty_snapshot, &RenderState::default(), 120, 30)?;
    assert!(uninit_wide.contains("UNINIT"), "{uninit_wide}");
    assert!(
        uninit_wide.contains("State is not initialized yet."),
        "{uninit_wide}"
    );
    let uninit_narrow = render_to_string(&empty_snapshot, &RenderState::default(), 80, 24)?;
    assert!(uninit_narrow.contains("UNINIT"), "{uninit_narrow}");

    let uninit_status = status_digest::render(&empty_snapshot);
    assert!(uninit_status.contains("UNINITIALIZED"), "{uninit_status}");
    assert!(
        uninit_status.contains("No recent events recorded."),
        "{uninit_status}"
    );

    agent_supervisor_runtime::control::set_paused(live_store.paths(), true)?;
    let paused_snapshot = Snapshot::read_at(&live_store, Some("2026-12-23T10:00:00Z"))?;
    let paused_frame = render_to_string(&paused_snapshot, &RenderState::default(), 120, 30)?;
    assert!(paused_frame.contains("PAUSED"), "{paused_frame}");
    let paused_status = status_digest::render(&paused_snapshot);
    assert!(paused_status.contains("PAUSED"), "{paused_status}");

    let dry_store = StateStore::new(&root, RunMode::DryRun);
    let dry_snapshot = Snapshot::read_at(&dry_store, Some("2026-12-23T10:00:00Z"))?;
    let dry_frame = render_to_string(&dry_snapshot, &RenderState::default(), 120, 30)?;
    assert!(dry_frame.contains("DRY-RUN"), "{dry_frame}");
    let dry_narrow = render_to_string(&dry_snapshot, &RenderState::default(), 80, 24)?;
    assert!(dry_narrow.contains("DRY"), "{dry_narrow}");
    let dry_status = status_digest::render(&dry_snapshot);
    assert!(dry_status.contains("DRY-RUN"), "{dry_status}");

    let err_wide = render_error_to_string("cannot read state.json", 120, 30)?;
    assert!(
        err_wide.contains("State unavailable: cannot read state.json"),
        "{err_wide}"
    );
    let err_narrow = render_error_to_string("cannot read state.json", 80, 24)?;
    assert!(err_narrow.contains("ERROR"), "{err_narrow}");
    assert!(err_narrow.contains("State unavailable"), "{err_narrow}");

    fs::remove_dir_all(root)?;
    Ok(())
}
