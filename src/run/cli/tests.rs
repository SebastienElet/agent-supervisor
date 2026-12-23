use super::format_human_summary;
use crate::{
    config::{Harness, Profile, ResolvedProfile},
    plan::{Candidate, CandidateKind, Plan, PlannedItem, Reason, SkippedProfile},
    run::pass::locked_busy_report,
    state::Timestamp,
    store::RunMode,
};

#[test]
fn human_summary_reports_fallback_selection_and_exhausted_list()
-> Result<(), Box<dyn std::error::Error>> {
    let at = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let candidate = Candidate {
        id: "cand-1".to_owned(),
        work_id: "acme-corp/service#1".to_owned(),
        repository: None,
        human_request: None,
        trigger: crate::plan::StepTrigger::default(),
        readiness: crate::plan::Readiness::default(),
        step_score: None,
        kind: CandidateKind::Issue,
        issue: true,
        resume_authorized: false,
        priority: crate::plan::Priority::default(),
        queued_at: at.clone(),
        author: None,
        assignees: Vec::new(),
        labels: Vec::new(),
        open: true,
        linked_pr: false,
        active_session: false,
        metadata_complete: true,
        dependencies: Vec::new(),
        available: true,
    };
    let mut report = locked_busy_report(RunMode::Live, at, "state.json".to_owned());
    report.status = crate::run::RunStatus::Evaluated;
    report.plan = Some(Plan {
        items: vec![
            PlannedItem {
                candidate: candidate.clone(),
                reason: Reason::Selected,
                explanation: "READY (agent codex; skipped agy: QUOTA_EXCEEDED)".to_owned(),
                profile: Some(ResolvedProfile {
                    name: "codex".to_owned(),
                    origin: "global.workflow".to_owned(),
                    definition: Profile {
                        harness: Harness::Codex,
                        model: "gpt-5".to_owned(),
                        provider_pool: "codex".to_owned(),
                        settings: None,
                    },
                }),
                skipped_profiles: vec![SkippedProfile {
                    name: "agy".to_owned(),
                    provider_pool: "antigravity".to_owned(),
                    reason: Reason::QuotaExceeded,
                    detail: Some("window `session` is at 95%".to_owned()),
                }],
            },
            PlannedItem {
                candidate,
                reason: Reason::QuotaExceeded,
                explanation: "WAIT QUOTA_EXCEEDED (no agent available)".to_owned(),
                profile: None,
                skipped_profiles: vec![
                    SkippedProfile {
                        name: "agy".to_owned(),
                        provider_pool: "antigravity".to_owned(),
                        reason: Reason::QuotaExceeded,
                        detail: None,
                    },
                    SkippedProfile {
                        name: "codex".to_owned(),
                        provider_pool: "codex".to_owned(),
                        reason: Reason::QuotaExceeded,
                        detail: None,
                    },
                ],
            },
        ],
        capacity: crate::plan::CapacityCounters {
            active: crate::plan::Counter { used: 1, limit: 3 },
            manual: 4,
            ..crate::plan::CapacityCounters::default()
        },
        input: None,
    });
    report.herdr = Some(crate::herdr::SnapshotCounters {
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
    assert!(summary.contains("profile codex (codex / gpt-5 / codex)"));
    assert!(summary.contains("skipped agy (antigravity): QUOTA_EXCEEDED"));
    assert!(summary.contains("no agent available · QUOTA_EXCEEDED"));
    Ok(())
}
