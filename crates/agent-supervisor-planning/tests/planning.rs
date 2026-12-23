use agent_supervisor_domain::{
    CircuitStatus, ProviderCircuit, ProviderPoolPolicy, ProviderPoolQuota, RepositoryId,
    SafeErrorClass, Timestamp,
};
use agent_supervisor_planning::{
    Candidate, CandidateKind, CapacityCaps, PlanPolicy, PlanSnapshot, PlanState, PlanningError,
    Priority, ProfileOption, ProfileRoute, Readiness, Reason, RepositoryPolicy, RepositoryRule,
    StepScores, StepTrigger, Workload, plan, wakeup::WakeupPolicy,
};
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn blocked_priority_preserves_capacity_and_diagnostics() -> Result<(), Box<dyn std::error::Error>> {
    let now = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let repo = RepositoryId::parse("example/service")?;
    let ready = Candidate {
        id: "ready".into(),
        work_id: "ready".into(),
        repository: Some(repo.clone()),
        human_request: None,
        trigger: StepTrigger::Automatic,
        readiness: Readiness::Ready,
        step_score: None,
        kind: CandidateKind::Issue,
        issue: true,
        resume_authorized: false,
        priority: Priority::P2,
        queued_at: now.clone(),
        author: Some("user".into()),
        assignees: vec![],
        labels: vec![],
        open: true,
        linked_pr: false,
        active_session: false,
        metadata_complete: true,
        dependencies: vec![],
        available: true,
    };
    let blocked = Candidate {
        id: "blocked".into(),
        work_id: "blocked".into(),
        priority: Priority::P0,
        readiness: Readiness::Blocked,
        ..ready.clone()
    };
    let mut snapshot = PlanSnapshot::<()> {
        candidates: vec![ready.clone(), blocked],
        workload: vec![],
        quota_used_percent: Some(20.0),
        default_provider_pool: None,
        profile_routes: BTreeMap::new(),
        unresolved_workflow_events: BTreeMap::new(),
    };
    let policy = PlanPolicy {
        only_work: None,
        repositories: &BTreeMap::from([(
            repo,
            RepositoryRule {
                policy: RepositoryPolicy::Trusted,
                user: Some("user".into()),
                active_cap: None,
            },
        )]),
        caps: CapacityCaps::default(),
        provider_pools: &BTreeMap::new(),
        step_scores: StepScores::default(),
        workflow_priorities: &BTreeMap::new(),
        linear_targets: &BTreeMap::new(),
        wakeup: &WakeupPolicy::default(),
    };
    let state = PlanState {
        cooldowns: &BTreeMap::new(),
        retry_after: &BTreeMap::new(),
        provider_circuits: &BTreeMap::new(),
        paused_repositories: &BTreeSet::new(),
        handled_events: &BTreeSet::new(),
        ignored_work: &BTreeSet::new(),
        wakeups: &[],
    };

    let result = plan(&snapshot, &policy, &state, &now)?;
    assert_eq!(
        result
            .items
            .iter()
            .map(|item| (item.reason, item.explanation.as_str()))
            .collect::<Vec<_>>(),
        [(Reason::Blocked, "BLOCKED"), (Reason::Selected, "READY")]
    );
    snapshot.candidates.reverse();
    assert_eq!(result, plan(&snapshot, &policy, &state, &now)?);

    snapshot.candidates.push(ready);
    assert!(matches!(
        plan(&snapshot, &policy, &state, &now),
        Err(PlanningError::InvalidConfig {
            reason: "planning candidate identities must be unique"
        })
    ));
    Ok(())
}

fn test_candidate(id: &str, work_id: &str, repo: &RepositoryId, now: &Timestamp) -> Candidate {
    Candidate {
        id: id.into(),
        work_id: work_id.into(),
        repository: Some(repo.clone()),
        human_request: None,
        trigger: StepTrigger::Automatic,
        readiness: Readiness::Ready,
        step_score: None,
        kind: CandidateKind::Issue,
        issue: true,
        resume_authorized: false,
        priority: Priority::P2,
        queued_at: now.clone(),
        author: Some("user".into()),
        assignees: vec![],
        labels: vec![],
        open: true,
        linked_pr: false,
        active_session: false,
        metadata_complete: true,
        dependencies: vec![],
        available: true,
    }
}

#[test]
fn manual_sessions_are_reported_separately_and_never_reduce_supervisor_capacity()
-> Result<(), Box<dyn std::error::Error>> {
    let now = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let repo = RepositoryId::parse("example/service")?;
    let other_repo = RepositoryId::parse("other/repo")?;
    let mut ticket_a = test_candidate("ticket-a", "example/service#1", &repo, &now);
    ticket_a.active_session = true;
    let ticket_b = test_candidate("ticket-b", "example/service#2", &repo, &now);
    let mut workload: Vec<_> = (0..8)
        .map(|index| Workload {
            work_id: if index == 0 {
                "example/service#1".into()
            } else {
                format!("session:manual-{index}")
            },
            repository: Some(if index < 4 {
                repo.clone()
            } else {
                other_repo.clone()
            }),
            active_slots: 0,
            manual_slots: 1,
            provider_pool: None,
        })
        .collect();
    workload.push(Workload {
        work_id: "example/service#1".into(),
        repository: Some(repo.clone()),
        active_slots: 0,
        manual_slots: 0,
        provider_pool: None,
    });
    let snapshot = PlanSnapshot::<()> {
        candidates: vec![ticket_a, ticket_b],
        workload,
        quota_used_percent: Some(20.0),
        default_provider_pool: None,
        profile_routes: BTreeMap::new(),
        unresolved_workflow_events: BTreeMap::new(),
    };
    let repositories = BTreeMap::from([(
        repo.clone(),
        RepositoryRule {
            policy: RepositoryPolicy::Trusted,
            user: Some("user".into()),
            active_cap: None,
        },
    )]);
    let policy = PlanPolicy {
        only_work: None,
        repositories: &repositories,
        caps: CapacityCaps::default(),
        provider_pools: &BTreeMap::new(),
        step_scores: StepScores::default(),
        workflow_priorities: &BTreeMap::new(),
        linear_targets: &BTreeMap::new(),
        wakeup: &WakeupPolicy::default(),
    };
    let state = PlanState {
        cooldowns: &BTreeMap::new(),
        retry_after: &BTreeMap::new(),
        provider_circuits: &BTreeMap::new(),
        paused_repositories: &BTreeSet::new(),
        handled_events: &BTreeSet::new(),
        ignored_work: &BTreeSet::new(),
        wakeups: &[],
    };

    let result = plan(&snapshot, &policy, &state, &now)?;
    assert_eq!(result.capacity.active.used, 0);
    assert_eq!(result.capacity.manual, 8);
    assert_eq!(result.capacity.open.used, 1);
    assert_eq!(
        result.capacity.repositories.get(&repo).map(|c| c.used),
        Some(0)
    );
    assert!(!result.capacity.repositories.contains_key(&other_repo));
    assert_eq!(
        result
            .items
            .iter()
            .map(|item| (item.candidate.id.as_str(), item.reason))
            .collect::<Vec<_>>(),
        [
            ("ticket-a", Reason::ActiveSession),
            ("ticket-b", Reason::Selected),
        ]
    );
    Ok(())
}

fn single_profile_route(name: &str, pool: &str, quota: Option<f64>) -> ProfileRoute<String> {
    ProfileRoute {
        profile: Some(name.to_owned()),
        selected_name: None,
        provider_pool: Some(pool.to_owned()),
        quota_used_percent: quota,
        skipped: Vec::new(),
        options: vec![ProfileOption {
            name: name.to_owned(),
            provider_pool: pool.to_owned(),
            profile: name.to_owned(),
            quota_used_percent: quota,
            quota_detail: None,
        }],
        ordered_fallback: false,
    }
}

fn trusted_repos(
    names: &[&str],
) -> Result<BTreeMap<RepositoryId, RepositoryRule>, Box<dyn std::error::Error>> {
    let mut repositories = BTreeMap::new();
    for name in names {
        repositories.insert(
            RepositoryId::parse(*name)?,
            RepositoryRule {
                policy: RepositoryPolicy::Trusted,
                user: Some("user".into()),
                active_cap: None,
            },
        );
    }
    Ok(repositories)
}

const fn wide_caps() -> CapacityCaps {
    CapacityCaps {
        active_agents: 5,
        open_tasks: 10,
        active_per_repo: 2,
        new_starts_per_pass: 5,
    }
}

const fn empty_state_with<'a>(
    circuits: &'a BTreeMap<String, ProviderCircuit>,
    empty_ts: &'a BTreeMap<String, Timestamp>,
    empty_repos: &'a BTreeSet<RepositoryId>,
    empty_str: &'a BTreeSet<String>,
) -> PlanState<'a> {
    PlanState {
        cooldowns: empty_ts,
        retry_after: empty_ts,
        provider_circuits: circuits,
        paused_repositories: empty_repos,
        handled_events: empty_str,
        ignored_work: empty_str,
        wakeups: &[],
    }
}

const fn local_pool_policy(active_agents: usize, failure_threshold: u32) -> ProviderPoolPolicy {
    ProviderPoolPolicy {
        active_agents: Some(active_agents),
        failure_threshold: Some(failure_threshold),
        cooldown_secs: Some(300),
        quota: ProviderPoolQuota::None,
    }
}

fn wide_policy<'a>(
    repositories: &'a BTreeMap<RepositoryId, RepositoryRule>,
    provider_pools: &'a BTreeMap<String, ProviderPoolPolicy>,
    empty_wp: &'a BTreeMap<RepositoryId, BTreeMap<String, i64>>,
    empty_lt: &'a BTreeMap<String, Vec<RepositoryId>>,
    wakeup: &'a WakeupPolicy,
) -> PlanPolicy<'a> {
    PlanPolicy {
        only_work: None,
        repositories,
        caps: wide_caps(),
        provider_pools,
        step_scores: StepScores::default(),
        workflow_priorities: empty_wp,
        linear_targets: empty_lt,
        wakeup,
    }
}

#[test]
fn shared_provider_cap_blocks_same_pool_and_keeps_other_providers_eligible()
-> Result<(), Box<dyn std::error::Error>> {
    let now = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let repositories = trusted_repos(&["acme/api", "acme/web", "acme/cli"])?;
    let qwen = test_candidate(
        "cand-a",
        "acme/api#1",
        &RepositoryId::parse("acme/api")?,
        &now,
    );
    let oss = test_candidate(
        "cand-b",
        "acme/web#2",
        &RepositoryId::parse("acme/web")?,
        &now,
    );
    let codex = test_candidate(
        "cand-c",
        "acme/cli#3",
        &RepositoryId::parse("acme/cli")?,
        &now,
    );
    let provider_pools = BTreeMap::from([
        ("local".to_owned(), local_pool_policy(1, 2)),
        (
            "codex".to_owned(),
            ProviderPoolPolicy {
                active_agents: Some(2),
                ..ProviderPoolPolicy::default()
            },
        ),
    ]);
    let (empty_wp, empty_lt, wakeup) = (BTreeMap::new(), BTreeMap::new(), WakeupPolicy::default());
    let policy = wide_policy(
        &repositories,
        &provider_pools,
        &empty_wp,
        &empty_lt,
        &wakeup,
    );
    let (circuits, empty_ts, empty_repos, empty_str) = (
        BTreeMap::new(),
        BTreeMap::new(),
        BTreeSet::new(),
        BTreeSet::new(),
    );
    let state = empty_state_with(&circuits, &empty_ts, &empty_repos, &empty_str);
    let snapshot = PlanSnapshot {
        candidates: vec![qwen, oss, codex.clone()],
        workload: Vec::new(),
        quota_used_percent: Some(20.0),
        default_provider_pool: Some("codex".to_owned()),
        profile_routes: BTreeMap::from([
            ("cand-a".into(), single_profile_route("qwen", "local", None)),
            ("cand-b".into(), single_profile_route("oss", "local", None)),
            (
                "cand-c".into(),
                single_profile_route("codex", "codex", Some(20.0)),
            ),
        ]),
        unresolved_workflow_events: BTreeMap::new(),
    };
    let result = plan(&snapshot, &policy, &state, &now)?;
    let reasons: Vec<_> = result
        .items
        .iter()
        .map(|i| (i.candidate.id.as_str(), i.reason))
        .collect();
    assert_eq!(
        reasons,
        [
            ("cand-a", Reason::Selected),
            ("cand-b", Reason::ProviderCapacity),
            ("cand-c", Reason::Selected)
        ]
    );
    assert!(
        result.items.iter().any(|i| i.candidate.id == "cand-b"
            && i.explanation.contains("provider pool local busy (1/1)"))
    );
    let quota_exceeded = PlanSnapshot {
        candidates: vec![codex],
        quota_used_percent: Some(90.0),
        profile_routes: BTreeMap::from([(
            "cand-c".into(),
            single_profile_route("codex", "codex", Some(90.0)),
        )]),
        ..snapshot
    };
    assert_eq!(
        plan(&quota_exceeded, &policy, &state, &now)?
            .items
            .first()
            .map(|i| i.reason),
        Some(Reason::QuotaExceeded)
    );
    Ok(())
}

#[test]
fn running_session_and_reservation_for_same_work_are_counted_once()
-> Result<(), Box<dyn std::error::Error>> {
    let now = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let repo_a = RepositoryId::parse("acme/api")?;
    let repo_b = RepositoryId::parse("acme/web")?;
    let repositories = trusted_repos(&["acme/api", "acme/web"])?;
    let oss = test_candidate("cand-b", "acme/web#2", &repo_b, &now);
    let provider_pools = BTreeMap::from([(
        "local".to_owned(),
        ProviderPoolPolicy {
            active_agents: Some(2),
            failure_threshold: None,
            cooldown_secs: None,
            quota: ProviderPoolQuota::None,
        },
    )]);
    let policy = PlanPolicy {
        only_work: None,
        repositories: &repositories,
        caps: CapacityCaps::default(),
        provider_pools: &provider_pools,
        step_scores: StepScores::default(),
        workflow_priorities: &BTreeMap::new(),
        linear_targets: &BTreeMap::new(),
        wakeup: &WakeupPolicy::default(),
    };
    let state = PlanState {
        cooldowns: &BTreeMap::new(),
        retry_after: &BTreeMap::new(),
        provider_circuits: &BTreeMap::new(),
        paused_repositories: &BTreeSet::new(),
        handled_events: &BTreeSet::new(),
        ignored_work: &BTreeSet::new(),
        wakeups: &[],
    };
    let snapshot = PlanSnapshot {
        candidates: vec![oss],
        workload: vec![
            Workload {
                work_id: "acme/api#1".into(),
                repository: Some(repo_a.clone()),
                active_slots: 1,
                manual_slots: 0,
                provider_pool: Some("local".into()),
            },
            Workload {
                work_id: "acme/api#1".into(),
                repository: Some(repo_a),
                active_slots: 1,
                manual_slots: 0,
                provider_pool: Some("local".into()),
            },
        ],
        quota_used_percent: Some(20.0),
        default_provider_pool: None,
        profile_routes: BTreeMap::from([(
            "cand-b".into(),
            single_profile_route("oss", "local", None),
        )]),
        unresolved_workflow_events: BTreeMap::new(),
    };

    let result = plan(&snapshot, &policy, &state, &now)?;
    assert_eq!(result.capacity.active.used, 1);
    assert_eq!(
        result
            .capacity
            .provider_pools
            .get("local")
            .map(|pool| (pool.used, pool.limit)),
        Some((1, Some(2)))
    );
    assert_eq!(
        result.items.first().map(|item| item.reason),
        Some(Reason::Selected)
    );
    Ok(())
}

#[test]
fn provider_circuit_blocks_during_cooldown_and_allows_single_probe()
-> Result<(), Box<dyn std::error::Error>> {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let t_during = Timestamp::parse("2026-12-15T14:02:00Z")?;
    let t_ready = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let repositories = trusted_repos(&["acme/api", "acme/web"])?;
    let cand_a = test_candidate(
        "cand-a",
        "acme/api#1",
        &RepositoryId::parse("acme/api")?,
        &t0,
    );
    let cand_b = test_candidate(
        "cand-b",
        "acme/web#2",
        &RepositoryId::parse("acme/web")?,
        &t0,
    );
    let provider_pools = BTreeMap::from([("local".to_owned(), local_pool_policy(2, 2))]);
    let (empty_wp, empty_lt, wakeup) = (BTreeMap::new(), BTreeMap::new(), WakeupPolicy::default());
    let policy = wide_policy(
        &repositories,
        &provider_pools,
        &empty_wp,
        &empty_lt,
        &wakeup,
    );
    let mut circuit = ProviderCircuit::default();
    circuit.record_infrastructure_failure(&t0, SafeErrorClass::ProviderOutage, 2, 300)?;
    circuit.record_infrastructure_failure(&t0, SafeErrorClass::ProviderOutage, 2, 300)?;
    let circuits = BTreeMap::from([("local".to_owned(), circuit.clone())]);
    let (empty_ts, empty_repos, empty_str) = (BTreeMap::new(), BTreeSet::new(), BTreeSet::new());
    let state = empty_state_with(&circuits, &empty_ts, &empty_repos, &empty_str);
    let snapshot = PlanSnapshot {
        candidates: vec![cand_a, cand_b],
        workload: Vec::new(),
        quota_used_percent: Some(20.0),
        default_provider_pool: None,
        profile_routes: BTreeMap::from([
            ("cand-a".into(), single_profile_route("qwen", "local", None)),
            ("cand-b".into(), single_profile_route("oss", "local", None)),
        ]),
        unresolved_workflow_events: BTreeMap::new(),
    };
    let during = plan(&snapshot, &policy, &state, &t_during)?;
    assert!(during.items.iter().all(|item| {
        item.reason == Reason::ProviderOutage
            && item.next_retry_at.as_ref() == Some(&t_ready)
            && item.explanation.contains("next retry 2026-12-15T14:05:00Z")
    }));
    let status = during
        .capacity
        .provider_pools
        .get("local")
        .ok_or("local status")?;
    assert_eq!(
        (
            status.circuit,
            status.probe_ready,
            status.next_retry_at.as_ref()
        ),
        (CircuitStatus::Open, false, Some(&t_ready))
    );

    let probe = plan(&snapshot, &policy, &state, &t_ready)?;
    let reasons: Vec<_> = probe
        .items
        .iter()
        .map(|i| (i.candidate.id.as_str(), i.reason))
        .collect();
    assert_eq!(
        reasons,
        [
            ("cand-a", Reason::Selected),
            ("cand-b", Reason::ProviderOutage)
        ]
    );
    assert!(
        probe
            .items
            .first()
            .is_some_and(|i| i.explanation.contains("recovery probe for pool local"))
    );

    circuit.begin_probe("acme/api#1".into(), &t_ready)?;
    let half_open_circuits = BTreeMap::from([("local".to_owned(), circuit)]);
    let half_open_state =
        empty_state_with(&half_open_circuits, &empty_ts, &empty_repos, &empty_str);
    let half_open = plan(&snapshot, &policy, &half_open_state, &t_ready)?;
    assert_eq!(
        half_open
            .items
            .iter()
            .find(|i| i.candidate.id == "cand-b")
            .map(|i| i.reason),
        Some(Reason::ProviderOutage)
    );
    Ok(())
}

#[test]
fn ordered_fallback_skips_tripped_pool_with_next_retry_and_selects_healthy_provider()
-> Result<(), Box<dyn std::error::Error>> {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let t_during = Timestamp::parse("2026-12-15T14:02:00Z")?;
    let t_ready = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let repositories = trusted_repos(&["acme/api"])?;
    let cand_a = test_candidate(
        "cand-a",
        "acme/api#1",
        &RepositoryId::parse("acme/api")?,
        &t0,
    );
    let provider_pools = BTreeMap::from([(
        "local".to_owned(),
        ProviderPoolPolicy {
            active_agents: Some(1),
            failure_threshold: Some(1),
            cooldown_secs: Some(300),
            quota: ProviderPoolQuota::None,
        },
    )]);
    let policy = PlanPolicy {
        only_work: None,
        repositories: &repositories,
        caps: CapacityCaps::default(),
        provider_pools: &provider_pools,
        step_scores: StepScores::default(),
        workflow_priorities: &BTreeMap::new(),
        linear_targets: &BTreeMap::new(),
        wakeup: &WakeupPolicy::default(),
    };
    let mut circuit = ProviderCircuit::default();
    circuit.record_infrastructure_failure(&t0, SafeErrorClass::ProviderOutage, 1, 300)?;
    let circuits = BTreeMap::from([("local".to_owned(), circuit)]);
    let state = PlanState {
        cooldowns: &BTreeMap::new(),
        retry_after: &BTreeMap::new(),
        provider_circuits: &circuits,
        paused_repositories: &BTreeSet::new(),
        handled_events: &BTreeSet::new(),
        ignored_work: &BTreeSet::new(),
        wakeups: &[],
    };
    let snapshot = PlanSnapshot {
        candidates: vec![cand_a],
        workload: Vec::new(),
        quota_used_percent: Some(20.0),
        default_provider_pool: None,
        profile_routes: BTreeMap::from([(
            "cand-a".into(),
            ProfileRoute::<String> {
                profile: None,
                selected_name: None,
                provider_pool: None,
                quota_used_percent: None,
                skipped: Vec::new(),
                options: vec![
                    ProfileOption {
                        name: "qwen".into(),
                        provider_pool: "local".into(),
                        profile: "qwen".into(),
                        quota_used_percent: None,
                        quota_detail: None,
                    },
                    ProfileOption {
                        name: "codex".into(),
                        provider_pool: "codex".into(),
                        profile: "codex".into(),
                        quota_used_percent: Some(15.0),
                        quota_detail: None,
                    },
                ],
                ordered_fallback: true,
            },
        )]),
        unresolved_workflow_events: BTreeMap::new(),
    };

    let fallback = plan(&snapshot, &policy, &state, &t_during)?;
    let chosen = fallback.items.first().ok_or("fallback item")?;
    assert_eq!(chosen.reason, Reason::Selected);
    assert_eq!(chosen.profile.as_deref(), Some("codex"));
    assert_eq!(
        chosen.skipped_profiles.first().map(|s| s.reason),
        Some(Reason::ProviderOutage)
    );
    assert_eq!(
        chosen
            .skipped_profiles
            .first()
            .and_then(|s| s.next_retry_at.as_ref()),
        Some(&t_ready)
    );
    Ok(())
}
