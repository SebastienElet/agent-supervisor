use std::{error::Error, fs, path::PathBuf};

use agent_supervisor_domain::{RepositoryId, Timestamp};
use agent_supervisor_planning::{
    Candidate, CandidateKind, Priority, Readiness, RepositoryPolicy, RepositoryRule, StepTrigger,
};
use agent_supervisor_runtime::{
    observations::Observations,
    plan::{PlanPolicy, PlanSnapshot, plan},
};
use agent_supervisor_store::{
    planning::PlanState,
    store::{MachineState, RunLockAcquisition, RunMode, StateStore},
};

use super::{
    Snapshot, status_digest,
    timeline::ActivityFilter,
    tui::{RenderState, View, render_to_string},
};

fn temp_dir(name: &str) -> Result<PathBuf, Box<dyn Error>> {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "supervisor-tui-loaded-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::create_dir_all(&root)?;
    Ok(root)
}

fn build_realistic_state(
    active_hash: &str,
    now: &Timestamp,
) -> Result<MachineState, Box<dyn Error>> {
    use agent_supervisor_domain::{EventId, NonEmptyText, PullRequestNumber};
    use agent_supervisor_store::{
        cleanup::{CleanupEvent, CleanupRecord},
        store::{DecisionId, DecisionKind, DecisionRecord},
    };

    let mut state = MachineState::empty(RunMode::Live, now.clone());
    let active_event: EventId = "herdr:status=blocked:seq=5:terminal=term_live_1".parse()?;
    let active_blocked = DecisionRecord::new_pending(
        DecisionId::parse(active_hash)?,
        DecisionKind::parse("declared_blocked")?,
        vec![active_event],
        NonEmptyText::parse(
            "Agent has made no progress since 2026-12-23T12:28:00Z (threshold 10800s)",
        )?,
        Timestamp::parse("2026-12-23T15:10:00Z")?,
    )?;
    state.insert_pending_decision(active_blocked)?;
    state.mark_decision_sent(
        &DecisionId::parse(active_hash)?,
        Timestamp::parse("2026-12-23T15:15:00Z")?,
    )?;

    for idx in 0..50usize {
        let dec_id = format!("dec_{idx:02}_abcdef0123456789abcdef0123456789abcdef01");
        let minute = idx % 60;
        let created = Timestamp::parse(format!("2026-12-23T13:{minute:02}:00Z"))?;
        let closed = Timestamp::parse(format!("2026-12-23T14:{minute:02}:00Z"))?;
        let event: EventId =
            format!("herdr:status=blocked:seq={idx}:terminal=term_old_{idx}").parse()?;
        let rec = DecisionRecord::new_pending(
            DecisionId::parse(&dec_id)?,
            DecisionKind::parse("declared_blocked")?,
            vec![event],
            NonEmptyText::parse("Agent has made no progress (closed)")?,
            created,
        )?;
        state.insert_pending_decision(rec)?;
        let parsed_id = DecisionId::parse(&dec_id)?;
        if idx % 2 == 0 {
            state.mark_decision_obsolete(
                &parsed_id,
                closed,
                NonEmptyText::parse("Agent resumed")?,
            )?;
        } else {
            state.mark_decision_sent(
                &parsed_id,
                Timestamp::parse(format!("2026-12-23T13:{minute:02}:30Z"))?,
            )?;
            state.mark_decision_handled(&parsed_id, closed, None, None)?;
        }
    }

    let long_repo = RepositoryId::parse("organization-owner/very-long-service-repository")?;
    for idx in 0..20usize {
        let at = Timestamp::parse(format!("2026-12-23T14:{:02}:00Z", idx % 60))?;
        state.cleanups_mut().push(CleanupRecord {
            repository: long_repo.clone(),
            number: PullRequestNumber::new(200 + idx as u64)?,
            target: None,
            complete: true,
            events: vec![CleanupEvent {
                at,
                outcome: "removed".to_owned(),
            }],
        });
    }

    state.planning_mut().session_events = serde_json::from_str(
        r#"{
        "sessions": {
            "sess-live": {"session":"sess-live","source":"claude_code","terminal_id":"term_live_1","work_id":"organization-owner/very-long-service-repository#420","current_attempt":1,"last_event_id":"evt-2","last_kind":"permission_wait","last_error_class":"none","last_event_at":"2026-12-23T15:35:00Z","last_ingested_at":"2026-12-23T15:40:00Z","reconciliation":"corroborated","stop_observed":false,"permission_wait_observed":true,"starts":1,"permission_waits":1,"tool_failures":1,"api_errors":0,"stops":0}
        },
        "recent_events": [
            {"event_id":"evt-1","source":"claude_code","session":"sess-live","terminal_id":"term_live_1","attempt":1,"timestamp":"2026-12-23T15:05:00Z","ingested_at":"2026-12-23T15:40:00Z","kind":"tool_failure","error_class":"timeout","reconciliation":"corroborated"},
            {"event_id":"evt-2","source":"claude_code","session":"sess-live","terminal_id":"term_live_1","attempt":1,"timestamp":"2026-12-23T15:35:00Z","ingested_at":"2026-12-23T15:40:00Z","kind":"permission_wait","error_class":"none","reconciliation":"observed"}
        ]
    }"#,
    )?;
    Ok(state)
}

fn build_realistic_plan(
    now: &Timestamp,
) -> Result<agent_supervisor_runtime::plan::Plan, Box<dyn Error>> {
    let mut policy = PlanPolicy::default();
    for repo in [
        "organization-owner/very-long-service-repository",
        "organization-owner/another-extremely-long-repository-name",
    ] {
        policy.repositories.insert(
            RepositoryId::parse(repo)?,
            RepositoryRule {
                policy: RepositoryPolicy::Trusted,
                user: Some("operator".into()),
                active_cap: None,
            },
        );
    }
    let make_candidate = |repo: &str,
                          num: u64,
                          priority: Priority,
                          readiness: Readiness|
     -> Result<Candidate, Box<dyn Error>> {
        let work_id = format!("{repo}#{num}");
        Ok(Candidate {
            id: format!("issue:{work_id}"),
            work_id,
            repository: Some(RepositoryId::parse(repo)?),
            human_request: None,
            trigger: StepTrigger::Automatic,
            readiness,
            step_score: None,
            kind: CandidateKind::Issue,
            issue: true,
            resume_authorized: false,
            priority,
            queued_at: Timestamp::parse("2026-12-23T15:00:00Z")?,
            author: Some("operator".into()),
            assignees: vec![],
            labels: vec![],
            open: true,
            linked_pr: false,
            active_session: false,
            metadata_complete: true,
            dependencies: vec![],
            available: true,
        })
    };
    let candidates = vec![
        make_candidate(
            "organization-owner/very-long-service-repository",
            888,
            Priority::P1,
            Readiness::Ready,
        )?,
        make_candidate(
            "organization-owner/another-extremely-long-repository-name",
            999,
            Priority::P2,
            Readiness::Blocked,
        )?,
    ];
    Ok(plan(
        &PlanSnapshot {
            candidates,
            workload: vec![],
            quota_used_percent: Some(12.0),
            default_provider_pool: None,
            profile_routes: std::collections::BTreeMap::new(),
            unresolved_workflow_events: std::collections::BTreeMap::new(),
            non_launching_steps: std::collections::BTreeMap::new(),
        },
        &policy,
        &PlanState::default(),
        now,
    )?)
}

fn seed_realistic_loaded_state(store: &StateStore) -> Result<(), Box<dyn Error>> {
    let now = Timestamp::parse("2026-12-23T15:40:00Z")?;
    let active_hash = "dec_a1b2c3d4e5f60718293a4b5c6d7e8f90112233445566";
    let state = build_realistic_state(active_hash, &now)?;
    let planned = build_realistic_plan(&now)?;

    let mut observations: Observations = serde_json::from_str(&format!(
        r#"{{
        "passes": [
            {{
                "at":"2026-12-23T15:15:00Z",
                "outcome":"evaluated",
                "errors":[],
                "failed_wakeup":false,
                "counters": {{"events_detected":1,"decisions_needed":1,"decisions_created":1,"decisions_obsoleted":0,"decisions_deferred":0,"wakeups":1}},
                "deferred_by":null,
                "sent_decisions":["{active_hash}"],
                "recommended_agent":"codex",
                "webhook_delivery":{{"status_code":202,"delivery_id":"deliv-live-1"}}
            }},
            {{
                "at":"2026-12-23T15:39:00Z",
                "outcome":"evaluated",
                "errors":[],
                "failed_wakeup":false,
                "counters":null,
                "deferred_by":null
            }}
        ],
        "state_updated_at":"2026-12-23T15:40:00Z",
        "queue":[],
        "sources":{{}},
        "agents":[
            {{
                "terminal_id":"term_live_1",
                "workspace_id":"w1",
                "tab_id":"w1:t1",
                "pane_id":"w1:p1",
                "agent":"codex",
                "status":"blocked",
                "focused":false,
                "revision":1,
                "state_change_seq":5,
                "completion_seq":null,
                "issue_key":"organization-owner/very-long-service-repository#420"
            }}
        ],
        "blocked_threshold_secs":10800
    }}"#
    ))?;
    observations.plan = Some(planned);

    let blocked_json = format!(
        r#"{{
        "schema_version": 1,
        "mode": "live",
        "updated_at": "2026-12-23T15:40:00Z",
        "works": {{
            "herdr:term_live_1": {{
                "progress": {{"herdr": {{"status": "blocked", "state_change_seq": 5, "completion_seq": null}}, "pr": null}},
                "last_progress_at": "2026-12-23T12:28:00Z",
                "declared_decision_id": "{active_hash}"
            }}
        }}
    }}"#
    );

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    lock.save_state(&state)?;
    lock.save_observations(&observations)?;
    fs::write(store.paths().blocked_file(), blocked_json)?;
    lock.release()?;
    Ok(())
}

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
    let root = temp_dir("realistic-loaded")?;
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
