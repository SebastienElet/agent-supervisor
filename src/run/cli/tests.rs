use super::summary::format_human_summary;
use agent_supervisor_config::{Harness, Profile, ResolvedProfile};
use agent_supervisor_domain::Timestamp;
use agent_supervisor_planning::{
    Candidate, CandidateKind, CapacityCounters, Counter, Priority, Readiness, Reason,
    SkippedProfile, StepTrigger,
};
use agent_supervisor_process::herdr::SnapshotCounters;
use agent_supervisor_runtime::{
    plan::{Plan, PlannedItem},
    run::{RunStatus, locked_busy_report},
    self_update::{SelfUpdateReport, SelfUpdateStatus},
};
use agent_supervisor_store::store::RunMode;

fn sample_candidate(at: Timestamp) -> Candidate {
    Candidate {
        id: "cand-1".to_owned(),
        work_id: "acme-corp/service#1".to_owned(),
        repository: None,
        human_request: None,
        trigger: StepTrigger::default(),
        readiness: Readiness::default(),
        step_score: None,
        kind: CandidateKind::Issue,
        issue: true,
        resume_authorized: false,
        priority: Priority::default(),
        queued_at: at,
        author: None,
        assignees: Vec::new(),
        labels: Vec::new(),
        open: true,
        linked_pr: false,
        active_session: false,
        metadata_complete: true,
        dependencies: Vec::new(),
        available: true,
    }
}

#[test]
fn human_summary_reports_fallback_selection_and_exhausted_list()
-> Result<(), Box<dyn std::error::Error>> {
    let at = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let candidate = sample_candidate(at.clone());
    let mut report = locked_busy_report(RunMode::Live, at, "state.json".to_owned());
    report.status = RunStatus::Evaluated;
    report.plan = Some(Plan {
        items: vec![
            PlannedItem {
                candidate: candidate.clone(),
                reason: Reason::Selected,
                handled_guard: None,
                explanation: "READY (agent codex; skipped agy: QUOTA_EXCEEDED)".to_owned(),
                next_retry_at: None,
                provider_pool: Some("codex".to_owned()),
                profile: Some(ResolvedProfile {
                    name: "codex".to_owned(),
                    origin: "global.workflow".to_owned(),
                    definition: Profile {
                        harness: Harness::Codex,
                        model: Some("gpt-5".to_owned()),
                        provider_pool: "codex".to_owned(),
                        settings: None,
                    },
                }),
                skipped_profiles: vec![SkippedProfile {
                    name: "agy".to_owned(),
                    provider_pool: "antigravity".to_owned(),
                    reason: Reason::QuotaExceeded,
                    detail: Some("window `session` is at 95%".to_owned()),
                    next_retry_at: None,
                }],
            },
            PlannedItem {
                candidate,
                reason: Reason::QuotaExceeded,
                handled_guard: None,
                explanation: "WAIT QUOTA_EXCEEDED (no agent available)".to_owned(),
                next_retry_at: None,
                provider_pool: None,
                profile: None,
                skipped_profiles: vec![
                    SkippedProfile {
                        name: "agy".to_owned(),
                        provider_pool: "antigravity".to_owned(),
                        reason: Reason::QuotaExceeded,
                        detail: None,
                        next_retry_at: None,
                    },
                    SkippedProfile {
                        name: "codex".to_owned(),
                        provider_pool: "codex".to_owned(),
                        reason: Reason::QuotaExceeded,
                        detail: None,
                        next_retry_at: None,
                    },
                ],
            },
        ],
        capacity: CapacityCounters {
            active: Counter { used: 1, limit: 3 },
            manual: 4,
            ..CapacityCounters::default()
        },
        new_starts_per_pass: agent_supervisor_runtime::plan::ResolvedCap::default(),
        input: None,
    });
    report.herdr = Some(SnapshotCounters {
        workspaces: 5,
        tabs: 5,
        panes: 5,
        agents: 5,
        idle: 0,
        working: 5,
        blocked: 0,
        done: 0,
        unknown: 0,
    });
    let summary = format_human_summary(&report);
    assert!(summary.contains("herdr_agents=5 supervisor_agents=1 manual_agents=4"));
    assert!(summary.contains("new_starts_per_pass=1 (default)"));
    assert!(summary.contains("profile codex (codex / gpt-5 / codex)"));
    assert!(summary.contains("skipped agy (antigravity): QUOTA_EXCEEDED"));
    assert!(summary.contains("no agent available · QUOTA_EXCEEDED"));

    let native_model_profile = ResolvedProfile {
        name: "codex".to_owned(),
        origin: "global.workflow".to_owned(),
        definition: Profile {
            harness: Harness::Codex,
            model: None,
            provider_pool: "codex".to_owned(),
            settings: None,
        },
    };
    assert_eq!(
        native_model_profile.to_string(),
        "profile codex (codex / codex) <- global.workflow"
    );
    Ok(())
}

#[test]
fn human_summary_reports_self_update_outcomes() -> Result<(), Box<dyn std::error::Error>> {
    let at = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let mut report = locked_busy_report(RunMode::Live, at, "state.json".to_owned());
    report.status = RunStatus::Evaluated;

    report.self_update = Some(SelfUpdateReport {
        status: SelfUpdateStatus::Updated,
        checkout: Some("/opt/agent-supervisor".to_owned()),
        branch: Some("main".to_owned()),
        from_commit: Some("1111111aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()),
        to_commit: Some("2222222bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned()),
        binary_path: Some("/opt/agent-supervisor/target/release/agent-supervisor".to_owned()),
        reason: None,
        detail: Some("rebuilt release binary".to_owned()),
    });
    let updated = format_human_summary(&report);
    assert!(
        updated.contains("self_update: updated 1111111..2222222 (next pass runs rebuilt binary)")
    );

    report.self_update = Some(SelfUpdateReport {
        status: SelfUpdateStatus::Skipped,
        checkout: Some("/opt/agent-supervisor".to_owned()),
        branch: Some("feature/x".to_owned()),
        from_commit: None,
        to_commit: None,
        binary_path: None,
        reason: Some("not_on_main".to_owned()),
        detail: Some("checkout is on branch `feature/x`; expected `main`".to_owned()),
    });
    let skipped = format_human_summary(&report);
    assert!(skipped.contains("self_update: skipped (not_on_main)"));
    assert!(skipped.contains("keeping current binary"));

    report.self_update = Some(SelfUpdateReport {
        status: SelfUpdateStatus::Failed,
        checkout: Some("/opt/agent-supervisor".to_owned()),
        branch: Some("main".to_owned()),
        from_commit: None,
        to_commit: None,
        binary_path: None,
        reason: Some("rebuild_failed".to_owned()),
        detail: Some("error: broken build".to_owned()),
    });
    let failed = format_human_summary(&report);
    assert!(failed.contains(
        "self_update: failed (rebuild_failed): error: broken build; keeping current binary"
    ));
    Ok(())
}

#[test]
fn human_summary_reports_effective_new_starts_per_pass_and_origin()
-> Result<(), Box<dyn std::error::Error>> {
    let at = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let mut report = locked_busy_report(RunMode::Live, at, "state.json".to_owned());
    report.status = RunStatus::Evaluated;
    report.plan = Some(Plan {
        items: Vec::new(),
        capacity: CapacityCounters::default(),
        new_starts_per_pass: agent_supervisor_runtime::plan::ResolvedCap {
            value: 3,
            origin: "work / Github / acme-corp/service".to_owned(),
        },
        input: None,
    });
    let summary = format_human_summary(&report);
    assert!(
        summary.contains("new_starts_per_pass=3 (work / Github / acme-corp/service)"),
        "{summary}"
    );
    Ok(())
}

#[test]
fn human_summary_reports_blocked_webhooks() -> Result<(), Box<dyn std::error::Error>> {
    let at = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let mut report = locked_busy_report(RunMode::Live, at, "state.json".to_owned());
    report.status = RunStatus::Evaluated;
    report
        .blocked_webhooks
        .push(agent_supervisor_runtime::run::BlockedWebhookDelivery {
            decision_id: agent_supervisor_store::store::DecisionId::parse("dec-blocked-1")?,
            reason: "Webhook delivery blocked: cannot reliably establish origin context".to_owned(),
        });
    let summary = format_human_summary(&report);
    assert!(
        summary.contains(
            "webhook_blocked: decision=dec-blocked-1 reason=Webhook delivery blocked: cannot reliably establish origin context"
        ),
        "{summary}"
    );
    Ok(())
}
