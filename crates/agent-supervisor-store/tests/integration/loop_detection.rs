use std::{collections::BTreeMap, error::Error, num::NonZeroU32};

use agent_supervisor_domain::{HerdrId, NativeEventId, SafeErrorClass, SessionId, Timestamp};
use agent_supervisor_store::{
    loop_detection::{
        AttemptLoopState, DiffFingerprintSample, FailureEvidence, LoopDetectionConfig,
        LoopDetectionState, LoopWarning, LoopWarningKind,
    },
    store::{MachineState, RunMode},
};

fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

fn nz(n: u32) -> Result<NonZeroU32, Box<dyn Error>> {
    NonZeroU32::new(n).ok_or_else(|| "expected non-zero u32".into())
}

#[test]
fn config_defaults_disabled_and_validates_thresholds_and_bounds() -> Result<(), Box<dyn Error>> {
    let default = LoopDetectionConfig::default();
    assert!(!default.enabled);
    assert_eq!(default.repeated_failure_threshold, 3);
    assert_eq!(default.oscillation_cycles, 2);
    assert_eq!(default.max_history_per_attempt, 32);
    assert_eq!(default.max_tracked_attempts, 64);
    default.validate()?;

    let invalid_cases = [
        r#"{"enabled":true,"repeated_failure_threshold":1}"#,
        r#"{"enabled":true,"repeated_failure_threshold":65}"#,
        r#"{"enabled":true,"oscillation_cycles":1}"#,
        r#"{"enabled":true,"oscillation_cycles":17}"#,
        r#"{"enabled":true,"max_history_per_attempt":3}"#,
        r#"{"enabled":true,"repeated_failure_threshold":6,"max_history_per_attempt":5}"#,
        r#"{"enabled":true,"oscillation_cycles":4,"max_history_per_attempt":7}"#,
        r#"{"enabled":true,"max_history_per_attempt":257}"#,
        r#"{"enabled":true,"max_tracked_attempts":0}"#,
        r#"{"enabled":true,"max_tracked_attempts":513}"#,
    ];
    for raw in invalid_cases {
        let cfg: LoopDetectionConfig = serde_json::from_str(raw)?;
        assert!(cfg.validate().is_err(), "expected invalid config: {raw}");
    }

    assert!(
        serde_json::from_str::<LoopDetectionConfig>(r#"{"enabled":true,"unknown_field":1}"#)
            .is_err()
    );
    Ok(())
}

#[test]
fn legacy_machine_state_loads_without_loop_detection_and_skips_when_empty()
-> Result<(), Box<dyn Error>> {
    let now = ts("2026-12-23T12:00:00Z")?;
    let empty = MachineState::empty(RunMode::Live, now);
    let serialized = serde_json::to_string(&empty)?;
    assert!(
        !serialized.contains("loop_detection"),
        "empty loop_detection state should be omitted from state.json: {serialized}"
    );
    let restored: MachineState = serde_json::from_str(&serialized)?;
    assert!(restored.planning().loop_detection.is_empty());
    Ok(())
}

#[test]
fn state_enforces_eviction_and_rejects_future_timestamps() -> Result<(), Box<dyn Error>> {
    let t1 = ts("2026-12-23T10:00:00Z")?;
    let t2 = ts("2026-12-23T10:05:00Z")?;
    let t3 = ts("2026-12-23T10:10:00Z")?;

    let mut state = LoopDetectionState::empty();
    for (key, updated_at) in [("herdr:t1", &t1), ("herdr:t2", &t2), ("herdr:t3", &t3)] {
        state.attempts.insert(
            key.to_owned(),
            AttemptLoopState {
                subject_key: key.to_owned(),
                task: Some("acme-corp/service#10".to_owned()),
                session: Some(SessionId::parse("sess-1")?),
                terminal_id: Some(HerdrId::parse("term-1")?),
                workspace_id: Some(HerdrId::parse("ws-1")?),
                attempt: nz(1)?,
                updated_at: updated_at.clone(),
                last_head_oid: None,
                seen_head_oids: Vec::new(),
                last_completion_seq: None,
                last_pr_head_sha: None,
                seen_passing_ci: Vec::new(),
                diff_history: vec![DiffFingerprintSample {
                    fingerprint: "a".repeat(64),
                    first_seen: updated_at.clone(),
                    last_seen: updated_at.clone(),
                }],
                failure_window: vec![FailureEvidence {
                    event_id: NativeEventId::parse("ev-1")?,
                    error_class: SafeErrorClass::Timeout,
                    timestamp: updated_at.clone(),
                }],
                failure_counts: BTreeMap::from([(SafeErrorClass::Timeout, 1)]),
                active_warnings: vec![LoopWarning {
                    episode_id: "e".repeat(64),
                    subject_key: key.to_owned(),
                    task: Some("acme-corp/service#10".to_owned()),
                    session: Some(SessionId::parse("sess-1")?),
                    terminal_id: Some(HerdrId::parse("term-1")?),
                    workspace_id: Some(HerdrId::parse("ws-1")?),
                    attempt: nz(1)?,
                    kind: LoopWarningKind::RepeatedToolFailure,
                    error_class: Some(SafeErrorClass::Timeout),
                    count: 3,
                    threshold: 3,
                    transitions: 0,
                    alternating_fingerprints: None,
                    recent_fingerprints: Vec::new(),
                    evidence_event_ids: vec![NativeEventId::parse("ev-1")?],
                    first_seen: updated_at.clone(),
                    last_seen: updated_at.clone(),
                    confirmed_incident: None,
                }],
                episode_seq: 1,
            },
        );
    }

    state.evict_to(2);
    assert_eq!(state.attempts.len(), 2);
    assert!(!state.attempts.contains_key("herdr:t1"));
    assert!(state.attempts.contains_key("herdr:t2"));
    assert!(state.attempts.contains_key("herdr:t3"));

    state.validate(&t3)?;
    assert!(state.validate(&t2).is_err());
    Ok(())
}
