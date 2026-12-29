use std::{error::Error, fs};

use agent_supervisor_domain::{PullRequestNumber, RepositoryId, Timestamp};
use agent_supervisor_planning::{Priority, Readiness, RepositoryPolicy, RepositoryRule};
use agent_supervisor_runtime::{
    observations::Observations,
    plan::{PlanPolicy, plan},
};
use agent_supervisor_store::{
    cleanup::{CleanupEvent, CleanupRecord},
    planning::PlanState,
    store::{MachineState, RunMode, StateStore},
};

use super::super::{
    Snapshot, status_digest,
    timeline::ActivityFilter,
    tui::{RenderState, View, render_to_string},
};
use super::support::{empty_plan_snapshot, issue_candidate, save_state_and_observations, temp_dir};

fn seed_correlated_state(store: &StateStore) -> Result<(), Box<dyn Error>> {
    let now = Timestamp::parse("2026-12-23T10:15:00Z")?;
    let mut state = MachineState::empty(RunMode::Live, now.clone());
    state.cleanups_mut().push(CleanupRecord {
        repository: RepositoryId::parse("acme-corp/service")?,
        number: PullRequestNumber::new(10)?,
        target: None,
        complete: false,
        events: vec![CleanupEvent {
            at: Timestamp::parse("2026-12-23T10:12:00Z")?,
            outcome: "deferred_unpushed".to_owned(),
        }],
    });
    state.cleanups_mut().push(CleanupRecord {
        repository: RepositoryId::parse("acme-corp/other")?,
        number: PullRequestNumber::new(99)?,
        target: None,
        complete: false,
        events: vec![CleanupEvent {
            at: Timestamp::parse("2026-12-23T10:13:00Z")?,
            outcome: "cleanup_skipped_other".to_owned(),
        }],
    });

    let mut policy = PlanPolicy::default();
    policy.repositories.insert(
        RepositoryId::parse("acme-corp/service")?,
        RepositoryRule {
            policy: RepositoryPolicy::Trusted,
            user: Some("work-bot".into()),
            active_cap: None,
        },
    );
    let candidate = issue_candidate(
        "acme-corp/service",
        10,
        Priority::P1,
        Readiness::Ready,
        "work-bot",
        Timestamp::parse("2026-12-23T10:00:00Z")?,
    )?;
    let planned = plan(
        &empty_plan_snapshot(vec![candidate], Some(15.0)),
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

    save_state_and_observations(store, &state, &observations)
}

#[test]
fn correlated_timeline_isolates_item_events_and_collapses_quiet_passes()
-> Result<(), Box<dyn Error>> {
    let root = temp_dir("tui-test-correlated")?;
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
    assert!(queue_frame.contains("deferred_unpushed"), "{queue_frame}");
    assert!(!queue_frame.contains("OVERLAP"), "{queue_frame}");
    assert!(!queue_frame.contains("HOOK"), "{queue_frame}");
    assert!(
        !queue_frame.contains("cleanup_skipped_other"),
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
        activity_all.contains("cleanup_skipped_other"),
        "{activity_all}"
    );
    assert!(!activity_all.contains("HOOK"), "{activity_all}");

    let digest = status_digest::render(&snapshot);
    for token in ["AGENT SUPERVISOR [LIVE]", "PRIO", "NEXT / BLOCKER"] {
        assert!(digest.contains(token), "missing {token}:\n{digest}");
    }
    assert!(!digest.contains("Overlaps"), "{digest}");
    assert!(!digest.contains("Session"), "{digest}");
    assert!(!digest.contains(" · hooks "), "{digest}");

    fs::remove_dir_all(root)?;
    Ok(())
}
