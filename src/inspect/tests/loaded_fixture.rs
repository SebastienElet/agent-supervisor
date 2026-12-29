use std::error::Error;

use agent_supervisor_domain::{EventId, NonEmptyText, PullRequestNumber, RepositoryId, Timestamp};
use agent_supervisor_planning::{Priority, Readiness, RepositoryPolicy, RepositoryRule};
use agent_supervisor_runtime::{
    observations::Observations,
    plan::{Plan, PlanPolicy, plan},
};
use agent_supervisor_store::{
    cleanup::{CleanupEvent, CleanupRecord},
    planning::PlanState,
    store::{DecisionId, DecisionKind, DecisionRecord, MachineState, RunMode, StateStore},
};

use super::support::{empty_plan_snapshot, issue_candidate, save_state_bundle};

fn build_realistic_state(
    active_hash: &str,
    now: &Timestamp,
) -> Result<MachineState, Box<dyn Error>> {
    let mut state = MachineState::empty(RunMode::Live, now.clone());
    let active_id = DecisionId::parse(active_hash)?;
    let blocked_kind = DecisionKind::parse("declared_blocked")?;
    let active_event: EventId = "herdr:status=blocked:seq=5:terminal=term_live_1".parse()?;
    let active_blocked = DecisionRecord::new_pending(
        active_id.clone(),
        blocked_kind.clone(),
        vec![active_event],
        NonEmptyText::parse(
            "Agent has made no progress since 2026-12-23T12:28:00Z (threshold 10800s)",
        )?,
        Timestamp::parse("2026-12-23T15:10:00Z")?,
    )?;
    state.insert_pending_decision(active_blocked)?;
    state.mark_decision_sent(&active_id, Timestamp::parse("2026-12-23T15:15:00Z")?)?;

    let closed_summary = NonEmptyText::parse("Agent has made no progress (closed)")?;
    let resumed_reason = NonEmptyText::parse("Agent resumed")?;
    for idx in 0..50usize {
        let parsed_id = DecisionId::parse(format!(
            "dec_{idx:02}_abcdef0123456789abcdef0123456789abcdef01"
        ))?;
        let minute = idx % 60;
        let created = Timestamp::parse(format!("2026-12-23T13:{minute:02}:00Z"))?;
        let closed = Timestamp::parse(format!("2026-12-23T14:{minute:02}:00Z"))?;
        let event: EventId =
            format!("herdr:status=blocked:seq={idx}:terminal=term_old_{idx}").parse()?;
        let rec = DecisionRecord::new_pending(
            parsed_id.clone(),
            blocked_kind.clone(),
            vec![event],
            closed_summary.clone(),
            created,
        )?;
        state.insert_pending_decision(rec)?;
        if idx % 2 == 0 {
            state.mark_decision_obsolete(&parsed_id, closed, resumed_reason.clone())?;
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

    state.cleanups_mut().push(CleanupRecord {
        repository: long_repo,
        number: PullRequestNumber::new(420)?,
        target: None,
        complete: false,
        events: vec![
            CleanupEvent {
                at: Timestamp::parse("2026-12-23T15:05:00Z")?,
                outcome: "deferred_open_pr".to_owned(),
            },
            CleanupEvent {
                at: Timestamp::parse("2026-12-23T15:35:00Z")?,
                outcome: "deferred_unpushed".to_owned(),
            },
        ],
    });
    Ok(state)
}

fn build_realistic_plan(now: &Timestamp) -> Result<Plan, Box<dyn Error>> {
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
    let queued_at = Timestamp::parse("2026-12-23T15:00:00Z")?;
    let candidates = vec![
        issue_candidate(
            "organization-owner/very-long-service-repository",
            888,
            Priority::P1,
            Readiness::Ready,
            "operator",
            queued_at.clone(),
        )?,
        issue_candidate(
            "organization-owner/another-extremely-long-repository-name",
            999,
            Priority::P2,
            Readiness::Blocked,
            "operator",
            queued_at,
        )?,
    ];
    Ok(plan(
        &empty_plan_snapshot(candidates, Some(12.0)),
        &policy,
        &PlanState::default(),
        now,
    )?)
}

pub(super) fn seed_realistic_loaded_state(store: &StateStore) -> Result<(), Box<dyn Error>> {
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

    save_state_bundle(store, &state, &observations, Some(&blocked_json))
}
