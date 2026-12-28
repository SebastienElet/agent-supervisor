use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_config::{Harness, Profile, ResolvedProfile};
use agent_supervisor_domain::{
    ProviderCircuit, ProviderPoolPolicy, ProviderPoolQuota, RepositoryId, SafeErrorClass, Timestamp,
};
use agent_supervisor_planning::{
    Candidate, CandidateKind, CapacityCaps, Priority, ProfileOption, Readiness, RepositoryPolicy,
    RepositoryRule, StepTrigger,
};
use agent_supervisor_runtime::{
    observations::Observations,
    plan::{PlanPolicy, PlanSnapshot, ProfileRoute, plan},
};
use agent_supervisor_store::store::{MachineState, RunLockAcquisition, RunMode, StateStore};
use serde_json::Value;

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> Result<PathBuf, Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!(
        "agent-supervisor-cli-pools-{label}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn candidate(
    id: &str,
    work_id: &str,
    repo: &str,
    at: &Timestamp,
) -> Result<Candidate, Box<dyn Error>> {
    Ok(Candidate {
        id: id.into(),
        work_id: work_id.into(),
        repository: Some(RepositoryId::parse(repo)?),
        human_request: None,
        trigger: StepTrigger::Automatic,
        readiness: Readiness::Ready,
        step_score: None,
        kind: CandidateKind::Issue,
        issue: true,
        resume_authorized: false,
        priority: Priority::P1,
        queued_at: at.clone(),
        author: Some("work-bot".into()),
        assignees: vec!["work-bot".into()],
        labels: Vec::new(),
        open: true,
        linked_pr: false,
        active_session: false,
        metadata_complete: true,
        dependencies: Vec::new(),
        available: true,
    })
}

fn route(name: &str, model: &str, pool: &str) -> ProfileRoute {
    let profile = ResolvedProfile {
        name: name.into(),
        origin: "global.workflow".into(),
        definition: Profile {
            harness: Harness::Claude,
            model: Some(model.into()),
            provider_pool: pool.into(),
            settings: None,
        },
    };
    ProfileRoute {
        profile: Some(profile.clone()),
        selected_name: None,
        provider_pool: Some(pool.into()),
        quota_used_percent: None,
        skipped: Vec::new(),
        options: vec![ProfileOption {
            name: name.into(),
            provider_pool: pool.into(),
            profile,
            quota_used_percent: None,
            quota_detail: None,
        }],
        ordered_fallback: false,
    }
}

fn write_outage_fixture(root: &Path) -> Result<(), Box<dyn Error>> {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let store = StateStore::new(root, RunMode::Live);
    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let mut circuit = ProviderCircuit::default();
    circuit.record_infrastructure_failure(&t0, SafeErrorClass::ProviderOutage, 2, 300)?;
    circuit.record_infrastructure_failure(&t0, SafeErrorClass::ProviderOutage, 2, 300)?;
    state
        .planning_mut()
        .provider_circuits
        .insert("local".into(), circuit);

    let mut policy = PlanPolicy {
        caps: CapacityCaps {
            active_agents: 5,
            open_tasks: 10,
            active_per_repo: 2,
            new_starts_per_pass: 5,
        },
        provider_pools: BTreeMap::from([(
            "local".into(),
            ProviderPoolPolicy {
                active_agents: Some(1),
                failure_threshold: Some(2),
                cooldown_secs: Some(300),
                quota: ProviderPoolQuota::None,
            },
        )]),
        ..PlanPolicy::default()
    };
    for repo in ["acme/qwen-repo", "acme/oss-repo"] {
        policy.repositories.insert(
            RepositoryId::parse(repo)?,
            RepositoryRule {
                policy: RepositoryPolicy::Trusted,
                user: Some("work-bot".into()),
                active_cap: None,
            },
        );
    }
    let snapshot = PlanSnapshot {
        candidates: vec![
            candidate("c1", "acme/qwen-repo#1", "acme/qwen-repo", &t0)?,
            candidate("c2", "acme/oss-repo#2", "acme/oss-repo", &t0)?,
        ],
        workload: Vec::new(),
        quota_used_percent: Some(15.0),
        default_provider_pool: None,
        profile_routes: BTreeMap::from([
            ("c1".into(), route("qwen", "qwen3-coder", "local")),
            ("c2".into(), route("oss", "gpt-oss-120b", "local")),
        ]),
        unresolved_workflow_events: BTreeMap::new(),
        non_launching_steps: BTreeMap::new(),
        review_yield_details: std::collections::BTreeMap::new(),
    };
    let planned = plan(&snapshot, &policy, state.planning(), &t0)?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    lock.save_state(&state)?;
    lock.save_observations(&Observations {
        plan: Some(planned),
        state_updated_at: Some(t0),
        ..Observations::default()
    })?;
    lock.release()?;
    Ok(())
}

#[test]
fn top_explain_and_status_expose_provider_outage_reason_next_retry_and_probe_transition()
-> Result<(), Box<dyn Error>> {
    let root = temp_dir("inspect")?;
    write_outage_fixture(&root)?;
    let bin = env!("CARGO_BIN_EXE_agent-supervisor");

    let explain = Command::new(bin)
        .args(["explain", "--at", "2026-12-15T14:02:00Z", "--state-dir"])
        .arg(&root)
        .output()?;
    assert!(
        explain.status.success(),
        "{}",
        String::from_utf8_lossy(&explain.stderr)
    );
    let explain_text = String::from_utf8(explain.stdout)?;
    assert!(explain_text.contains("PROVIDER_OUTAGE"), "{explain_text}");
    assert!(
        explain_text.contains("next retry 2026-12-15T14:05:00Z"),
        "{explain_text}"
    );
    assert!(explain_text.contains("Provider pools:"), "{explain_text}");
    assert!(
        explain_text.contains(
            "local: used=0/1 circuit=open reason=provider_outage next_retry=2026-12-15T14:05:00Z"
        ),
        "{explain_text}"
    );

    let explain_json = Command::new(bin)
        .args([
            "explain",
            "--json",
            "--at",
            "2026-12-15T14:02:00Z",
            "--state-dir",
        ])
        .arg(&root)
        .output()?;
    assert!(explain_json.status.success());
    let json: Value = serde_json::from_slice(&explain_json.stdout)?;
    assert_eq!(
        json.pointer("/plan/capacity/provider_pools/local/next_retry_at"),
        Some(&Value::String("2026-12-15T14:05:00Z".into()))
    );
    assert_eq!(
        json.pointer("/plan/items/0/next_retry_at"),
        Some(&Value::String("2026-12-15T14:05:00Z".into()))
    );

    let top_queue = Command::new(bin)
        .args([
            "top",
            "--snapshot",
            "--view",
            "queue",
            "--at",
            "2026-12-15T14:02:00Z",
            "--state-dir",
        ])
        .arg(&root)
        .output()?;
    assert!(top_queue.status.success());
    let top_text = String::from_utf8(top_queue.stdout)?;
    assert!(
        top_text
            .contains("Pool local 0/1 open reason=provider_outage next retry 2026-12-15T14:05:00Z"),
        "{top_text}"
    );
    assert!(top_text.contains("PROVIDER_OUTAGE"), "{top_text}");

    let explain_probe = Command::new(bin)
        .args(["explain", "--at", "2026-12-15T14:05:00Z", "--state-dir"])
        .arg(&root)
        .output()?;
    assert!(explain_probe.status.success());
    let probe_text = String::from_utf8(explain_probe.stdout)?;
    assert!(
        probe_text.contains("READY (recovery probe for pool local)"),
        "{probe_text}"
    );
    assert!(probe_text.contains("circuit=probe_ready"), "{probe_text}");

    let status = Command::new(bin)
        .args([
            "status",
            "--json",
            "--at",
            "2026-12-15T14:02:00Z",
            "--state-dir",
        ])
        .arg(&root)
        .output()?;
    assert!(status.status.success());
    let status_json: Value = serde_json::from_slice(&status.stdout)?;
    assert_eq!(
        status_json.pointer("/capacity/provider_pools/local/circuit"),
        Some(&Value::String("open".into()))
    );

    let _ = fs::remove_dir_all(&root);
    Ok(())
}
