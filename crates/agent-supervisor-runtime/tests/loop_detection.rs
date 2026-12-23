use std::{
    error::Error,
    fs,
    num::NonZeroU32,
    path::Path,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use agent_supervisor_domain::{
    AgentStatus, HerdrId, NativeEventId, RepositoryId, SafeErrorClass, SessionEventKind,
    SessionEventSource, SessionId, Timestamp,
};
use agent_supervisor_runtime::loop_detection::{
    ConfirmedIncidentLink, LoopDetectionConfig, LoopDetectionState, LoopWarningKind,
    SubjectSignals, WorktreeDiffSnapshot, apply_pass, read_worktree_diff_snapshot,
};
use agent_supervisor_store::{
    incidents::{FixAssessment, FixLead, FixScope, Publication, ValidatedFix},
    session_events::{ReconciliationStatus, StoredSessionEvent},
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

fn nz(n: u32) -> Result<NonZeroU32, Box<dyn Error>> {
    NonZeroU32::new(n).ok_or_else(|| "expected non-zero u32".into())
}

fn tool_event(
    id: &str,
    session: &str,
    attempt: u32,
    timestamp: &str,
    kind: SessionEventKind,
    error_class: SafeErrorClass,
) -> Result<StoredSessionEvent, Box<dyn Error>> {
    let at = ts(timestamp)?;
    Ok(StoredSessionEvent {
        event_id: NativeEventId::parse(id)?,
        source: SessionEventSource::ClaudeCode,
        session: SessionId::parse(session)?,
        terminal_id: Some(HerdrId::parse("term-1")?),
        attempt: nz(attempt)?,
        timestamp: at.clone(),
        ingested_at: at,
        kind,
        error_class,
        reconciliation: ReconciliationStatus::Observed,
        herdr_status: Some(AgentStatus::Working),
        token_usage: None,
    })
}

fn base_signals(attempt: u32) -> Result<SubjectSignals, Box<dyn Error>> {
    Ok(SubjectSignals {
        subject_key: "herdr:term-1".to_owned(),
        task: Some("acme-corp/service#42".to_owned()),
        session: Some(SessionId::parse("sess-1")?),
        terminal_id: Some(HerdrId::parse("term-1")?),
        workspace_id: Some(HerdrId::parse("ws-1")?),
        attempt: Some(nz(attempt)?),
        herdr_status: Some(AgentStatus::Working),
        completion_seq: None,
        pr_head_sha: None,
        passing_ci_keys: Vec::new(),
        in_normal_wait: false,
        worktree_diff: None,
        new_events: Vec::new(),
        confirmed_incident: None,
    })
}

fn enabled_config() -> LoopDetectionConfig {
    LoopDetectionConfig {
        enabled: true,
        ..LoopDetectionConfig::default()
    }
}

#[test]
fn repeated_tool_failures_emit_one_warning_per_episode_and_respect_threshold()
-> Result<(), Box<dyn Error>> {
    let mut state = LoopDetectionState::empty();
    let cfg = LoopDetectionConfig {
        enabled: true,
        repeated_failure_threshold: 3,
        ..LoopDetectionConfig::default()
    };

    let mut s1 = base_signals(1)?;
    s1.new_events = vec![
        tool_event(
            "ev-1",
            "sess-1",
            1,
            "2026-12-23T10:00:00Z",
            SessionEventKind::ToolFailure,
            SafeErrorClass::Timeout,
        )?,
        tool_event(
            "ev-2",
            "sess-1",
            1,
            "2026-12-23T10:01:00Z",
            SessionEventKind::ToolFailure,
            SafeErrorClass::Timeout,
        )?,
    ];
    let r1 = apply_pass(&mut state, &[s1], cfg, &ts("2026-12-23T10:01:00Z")?);
    assert!(r1.active_warnings.is_empty());
    assert_eq!(r1.counters.episodes_emitted, 0);

    let mut s2 = base_signals(1)?;
    s2.new_events = vec![tool_event(
        "ev-3",
        "sess-1",
        1,
        "2026-12-23T10:02:00Z",
        SessionEventKind::ToolFailure,
        SafeErrorClass::Timeout,
    )?];
    let r2 = apply_pass(&mut state, &[s2], cfg, &ts("2026-12-23T10:02:00Z")?);
    assert_eq!(r2.active_warnings.len(), 1);
    assert_eq!(r2.counters.episodes_emitted, 1);
    let w1 = r2.active_warnings.first().ok_or("missing warning")?;
    assert_eq!(w1.kind, LoopWarningKind::RepeatedToolFailure);
    assert_eq!(w1.error_class, Some(SafeErrorClass::Timeout));
    assert_eq!(w1.count, 3);
    assert_eq!(w1.threshold, 3);
    assert_eq!(w1.evidence_event_ids.len(), 3);
    let ep_id = w1.episode_id.clone();

    let mut s3 = base_signals(1)?;
    s3.new_events = vec![tool_event(
        "ev-4",
        "sess-1",
        1,
        "2026-12-23T10:03:00Z",
        SessionEventKind::ToolFailure,
        SafeErrorClass::Timeout,
    )?];
    let r3 = apply_pass(&mut state, &[s3], cfg, &ts("2026-12-23T10:03:00Z")?);
    assert_eq!(r3.active_warnings.len(), 1);
    assert_eq!(r3.counters.episodes_emitted, 1);
    let w2 = r3.active_warnings.first().ok_or("missing warning")?;
    assert_eq!(w2.episode_id, ep_id);
    assert_eq!(w2.count, 4);
    Ok(())
}

#[test]
fn oscillating_diffs_detect_abab_at_configurable_cycles_and_ignore_monotonic_or_static()
-> Result<(), Box<dyn Error>> {
    let mut state = LoopDetectionState::empty();
    let cfg = LoopDetectionConfig {
        enabled: true,
        oscillation_cycles: 2,
        ..LoopDetectionConfig::default()
    };
    let head = "1111111111111111111111111111111111111111".to_owned();
    let fp_a = "a".repeat(64);
    let fp_b = "b".repeat(64);
    let fp_c = "c".repeat(64);

    let sequence = [
        ("2026-12-23T10:00:00Z", &fp_a, 0usize, 0u64),
        ("2026-12-23T10:01:00Z", &fp_a, 0, 0),
        ("2026-12-23T10:02:00Z", &fp_b, 0, 0),
        ("2026-12-23T10:03:00Z", &fp_a, 0, 0),
        ("2026-12-23T10:04:00Z", &fp_b, 1, 1),
        ("2026-12-23T10:05:00Z", &fp_a, 1, 1),
        ("2026-12-23T10:06:00Z", &fp_b, 1, 1),
    ];

    let mut episode_id = String::new();
    for (at, fp, expected_active, expected_episodes) in sequence {
        let mut sig = base_signals(1)?;
        sig.worktree_diff = Some(WorktreeDiffSnapshot {
            head_oid: head.clone(),
            diff_fingerprint: fp.clone(),
        });
        let report = apply_pass(&mut state, &[sig], cfg, &ts(at)?);
        assert_eq!(report.active_warnings.len(), expected_active, "at {at}");
        assert_eq!(
            report.counters.episodes_emitted, expected_episodes,
            "at {at}"
        );
        if let Some(w) = report.active_warnings.first() {
            assert_eq!(w.kind, LoopWarningKind::OscillatingDiff);
            if episode_id.is_empty() {
                episode_id = w.episode_id.clone();
            } else {
                assert_eq!(w.episode_id, episode_id);
            }
        }
    }

    let last = state
        .attempts
        .get("herdr:term-1")
        .and_then(|a| a.active_warnings.first())
        .ok_or("expected active oscillating warning")?;
    assert_eq!(last.count, 3);
    assert_eq!(last.alternating_fingerprints, Some([fp_a, fp_b]));

    let mut progress_sig = base_signals(1)?;
    progress_sig.worktree_diff = Some(WorktreeDiffSnapshot {
        head_oid: head,
        diff_fingerprint: fp_c,
    });
    let cleared = apply_pass(
        &mut state,
        &[progress_sig],
        cfg,
        &ts("2026-12-23T10:07:00Z")?,
    );
    assert!(cleared.active_warnings.is_empty());
    assert!(cleared.counters.resets_on_progress >= 1);
    Ok(())
}

#[test]
fn provider_outages_and_normal_waits_stay_quiet() -> Result<(), Box<dyn Error>> {
    let mut state = LoopDetectionState::empty();
    let cfg = LoopDetectionConfig {
        enabled: true,
        repeated_failure_threshold: 2,
        ..LoopDetectionConfig::default()
    };

    let mut quiet = base_signals(1)?;
    quiet.new_events = vec![
        tool_event(
            "api-1",
            "sess-1",
            1,
            "2026-12-23T10:00:00Z",
            SessionEventKind::ApiError,
            SafeErrorClass::ProviderOutage,
        )?,
        tool_event(
            "api-2",
            "sess-1",
            1,
            "2026-12-23T10:01:00Z",
            SessionEventKind::ApiError,
            SafeErrorClass::RateLimit,
        )?,
        tool_event(
            "tf-outage-1",
            "sess-1",
            1,
            "2026-12-23T10:02:00Z",
            SessionEventKind::ToolFailure,
            SafeErrorClass::ProviderOutage,
        )?,
        tool_event(
            "tf-outage-2",
            "sess-1",
            1,
            "2026-12-23T10:03:00Z",
            SessionEventKind::ToolFailure,
            SafeErrorClass::RateLimit,
        )?,
        tool_event(
            "wait-1",
            "sess-1",
            1,
            "2026-12-23T10:04:00Z",
            SessionEventKind::PermissionWait,
            SafeErrorClass::None,
        )?,
    ];
    let r_quiet = apply_pass(&mut state, &[quiet], cfg, &ts("2026-12-23T10:04:00Z")?);
    assert!(r_quiet.active_warnings.is_empty());
    assert_eq!(r_quiet.counters.suppressed_provider_outages, 4);
    assert_eq!(r_quiet.counters.suppressed_normal_waits, 1);

    let mut wait_sig = base_signals(1)?;
    wait_sig.in_normal_wait = true;
    wait_sig.new_events = vec![
        tool_event(
            "tf-w1",
            "sess-1",
            1,
            "2026-12-23T10:05:00Z",
            SessionEventKind::ToolFailure,
            SafeErrorClass::ToolExecutionFailed,
        )?,
        tool_event(
            "tf-w2",
            "sess-1",
            1,
            "2026-12-23T10:06:00Z",
            SessionEventKind::ToolFailure,
            SafeErrorClass::ToolExecutionFailed,
        )?,
    ];
    let r_wait = apply_pass(&mut state, &[wait_sig], cfg, &ts("2026-12-23T10:06:00Z")?);
    assert!(r_wait.active_warnings.is_empty());
    assert!(r_wait.counters.suppressed_normal_waits >= 3);
    Ok(())
}

#[test]
fn new_attempt_and_completion_progress_reset_windows() -> Result<(), Box<dyn Error>> {
    let mut state = LoopDetectionState::empty();
    let cfg = LoopDetectionConfig {
        enabled: true,
        repeated_failure_threshold: 2,
        ..LoopDetectionConfig::default()
    };

    let mut trigger = base_signals(1)?;
    trigger.new_events = vec![
        tool_event(
            "tf-1",
            "sess-1",
            1,
            "2026-12-23T10:07:00Z",
            SessionEventKind::ToolFailure,
            SafeErrorClass::ToolExecutionFailed,
        )?,
        tool_event(
            "tf-2",
            "sess-1",
            1,
            "2026-12-23T10:08:00Z",
            SessionEventKind::ToolFailure,
            SafeErrorClass::ToolExecutionFailed,
        )?,
    ];
    let r_warn = apply_pass(&mut state, &[trigger], cfg, &ts("2026-12-23T10:08:00Z")?);
    assert_eq!(r_warn.active_warnings.len(), 1);

    let new_attempt = base_signals(2)?;
    let r_reset = apply_pass(
        &mut state,
        &[new_attempt],
        cfg,
        &ts("2026-12-23T10:09:00Z")?,
    );
    assert!(r_reset.active_warnings.is_empty());
    assert_eq!(r_reset.counters.resets_on_new_attempt, 1);

    let mut trigger2 = base_signals(2)?;
    trigger2.new_events = vec![
        tool_event(
            "tf-3",
            "sess-1",
            2,
            "2026-12-23T10:10:00Z",
            SessionEventKind::ToolFailure,
            SafeErrorClass::ToolExecutionFailed,
        )?,
        tool_event(
            "tf-4",
            "sess-1",
            2,
            "2026-12-23T10:11:00Z",
            SessionEventKind::ToolFailure,
            SafeErrorClass::ToolExecutionFailed,
        )?,
    ];
    let r_warn2 = apply_pass(&mut state, &[trigger2], cfg, &ts("2026-12-23T10:11:00Z")?);
    assert_eq!(r_warn2.active_warnings.len(), 1);
    assert_eq!(r_warn2.counters.episodes_emitted, 2);

    let mut completed = base_signals(2)?;
    completed.completion_seq = Some(5);
    let r_prog = apply_pass(&mut state, &[completed], cfg, &ts("2026-12-23T10:12:00Z")?);
    assert!(r_prog.active_warnings.is_empty());
    assert_eq!(r_prog.counters.resets_on_progress, 1);
    Ok(())
}

#[test]
fn links_confirmed_incident_identity_and_fix_memory_without_duplication()
-> Result<(), Box<dyn Error>> {
    let mut state = LoopDetectionState::empty();
    let cfg = LoopDetectionConfig {
        enabled: true,
        repeated_failure_threshold: 2,
        ..LoopDetectionConfig::default()
    };

    let fix = ValidatedFix {
        fingerprint: "f".repeat(64),
        step: "implement".to_owned(),
        component: "agent".to_owned(),
        source: Some(RepositoryId::parse("acme-corp/service")?),
        repository: RepositoryId::parse("acme-corp/harness")?,
        pull_request: 19,
        merged_at: ts("2026-12-20T10:00:00Z")?,
        merge_commit: "1".repeat(40),
        regression_test: "repro_loop_fix".to_owned(),
        scope: FixScope::Harness,
        fixed_version: "0.4.0".to_owned(),
    };
    let link = ConfirmedIncidentLink {
        incident_id: "9".repeat(64),
        fingerprint: "f".repeat(64),
        publication: Publication::Arbitration,
        history: vec![FixLead {
            fix,
            assessment: FixAssessment::PossibleRecurrence,
        }],
    };

    let mut sig = base_signals(1)?;
    sig.confirmed_incident = Some(link.clone());
    sig.new_events = vec![
        tool_event(
            "ev-a",
            "sess-1",
            1,
            "2026-12-23T10:00:00Z",
            SessionEventKind::ToolFailure,
            SafeErrorClass::PermissionDenied,
        )?,
        tool_event(
            "ev-b",
            "sess-1",
            1,
            "2026-12-23T10:01:00Z",
            SessionEventKind::ToolFailure,
            SafeErrorClass::PermissionDenied,
        )?,
    ];
    let report = apply_pass(&mut state, &[sig], cfg, &ts("2026-12-23T10:01:00Z")?);
    assert_eq!(report.active_warnings.len(), 1);
    let warning = report.active_warnings.first().ok_or("missing warning")?;
    assert_eq!(warning.confirmed_incident.as_ref(), Some(&link));
    Ok(())
}

#[test]
fn git_diff_fingerprinter_is_deterministic_redacted_and_detects_commits()
-> Result<(), Box<dyn Error>> {
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root =
        std::env::temp_dir().join(format!("supervisor-loop-git-{}-{seq}", std::process::id()));
    if root.exists() {
        fs::remove_dir_all(&root)?;
    }
    fs::create_dir_all(&root)?;
    init_repo(&root)?;

    let secret_file = root.join("SECRET_FILENAME_TOKEN.txt");
    let secret_a = "SECRET_CONTENT_ALPHA_999";
    let secret_b = "SECRET_CONTENT_BETA_888";

    fs::write(&secret_file, secret_a)?;
    let first_alpha = read_worktree_diff_snapshot(&root, Duration::from_secs(5))
        .map_err(|reason| format!("git snapshot failed: {reason}"))?;
    assert_eq!(first_alpha.diff_fingerprint.len(), 64);
    assert!(!first_alpha.diff_fingerprint.contains("SECRET"));

    fs::write(&secret_file, secret_b)?;
    let beta_snapshot = read_worktree_diff_snapshot(&root, Duration::from_secs(5))
        .map_err(|reason| format!("git snapshot failed: {reason}"))?;
    assert_ne!(first_alpha.diff_fingerprint, beta_snapshot.diff_fingerprint);
    assert_eq!(first_alpha.head_oid, beta_snapshot.head_oid);

    fs::write(&secret_file, secret_a)?;
    let second_alpha = read_worktree_diff_snapshot(&root, Duration::from_secs(5))
        .map_err(|reason| format!("git snapshot failed: {reason}"))?;
    assert_eq!(first_alpha.diff_fingerprint, second_alpha.diff_fingerprint);

    run_git(&root, &["add", "."])?;
    run_git(&root, &["commit", "-m", "progress commit"])?;
    let snap_committed = read_worktree_diff_snapshot(&root, Duration::from_secs(5))
        .map_err(|reason| format!("git snapshot failed: {reason}"))?;
    assert_ne!(snap_committed.head_oid, first_alpha.head_oid);

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

fn init_repo(root: &Path) -> Result<(), Box<dyn Error>> {
    run_git(root, &["init", "-b", "main"])?;
    run_git(root, &["config", "user.name", "Test Bot"])?;
    run_git(root, &["config", "user.email", "test@example.com"])?;
    fs::write(root.join("README.md"), "base\n")?;
    run_git(root, &["add", "README.md"])?;
    run_git(root, &["commit", "-m", "initial"])?;
    Ok(())
}

fn run_git(root: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
    let status = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(root)
        .args(args)
        .status()?;
    if !status.success() {
        return Err(format!("git {args:?} failed").into());
    }
    Ok(())
}

#[test]
fn disabled_config_produces_empty_report_without_mutating_state() -> Result<(), Box<dyn Error>> {
    let mut state = LoopDetectionState::empty();
    let sig = base_signals(1)?;
    let report = apply_pass(
        &mut state,
        &[sig],
        LoopDetectionConfig::default(),
        &ts("2026-12-23T10:00:00Z")?,
    );
    assert!(!report.enabled);
    assert!(report.active_warnings.is_empty());
    assert!(state.is_empty());
    let _ = enabled_config();
    Ok(())
}

#[test]
fn configurable_three_cycle_oscillation_threshold_waits_for_six_alternations()
-> Result<(), Box<dyn Error>> {
    let mut state = LoopDetectionState::empty();
    let cfg = LoopDetectionConfig {
        enabled: true,
        oscillation_cycles: 3,
        ..LoopDetectionConfig::default()
    };
    let head = "2222222222222222222222222222222222222222".to_owned();
    let fp_a = "1".repeat(64);
    let fp_b = "2".repeat(64);
    for (idx, fp) in [&fp_a, &fp_b, &fp_a, &fp_b, &fp_a, &fp_b]
        .into_iter()
        .enumerate()
    {
        let mut sig = base_signals(1)?;
        sig.worktree_diff = Some(WorktreeDiffSnapshot {
            head_oid: head.clone(),
            diff_fingerprint: fp.clone(),
        });
        let report = apply_pass(
            &mut state,
            &[sig],
            cfg,
            &ts(&format!("2026-12-23T10:0{idx}:00Z"))?,
        );
        if idx < 5 {
            assert!(report.active_warnings.is_empty(), "quiet before 3rd cycle");
        } else {
            assert_eq!(report.active_warnings.len(), 1);
            let warning = report.active_warnings.first().ok_or("missing warning")?;
            assert_eq!(warning.count, 3);
            assert_eq!(warning.threshold, 3);
        }
    }
    Ok(())
}
