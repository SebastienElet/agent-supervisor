use std::collections::BTreeMap;

use agent_supervisor_domain::{
    CircuitStatus, ProviderCircuit, ProviderPoolPolicy, ProviderPoolQuota, SafeErrorClass,
};
use agent_supervisor_planning::{ProfileOption, ProfileRoute, Reason, plan};

use super::support::{
    PolicyFixture, StateFixture, TestResult, base_snapshot, local_pool_policy, repo,
    single_profile_route, test_candidate, ts, wide_caps,
};

#[test]
fn shared_provider_cap_blocks_same_pool_and_keeps_other_providers_eligible() -> TestResult {
    let now = ts("2026-12-15T14:00:00Z")?;
    let qwen = test_candidate("cand-a", "acme/api#1", &repo("acme/api")?, &now);
    let oss = test_candidate("cand-b", "acme/web#2", &repo("acme/web")?, &now);
    let codex = test_candidate("cand-c", "acme/cli#3", &repo("acme/cli")?, &now);
    let policy_fixture = PolicyFixture::trusted(&["acme/api", "acme/web", "acme/cli"])?
        .with_caps(wide_caps())
        .with_pools(BTreeMap::from([
            ("local".to_owned(), local_pool_policy(1, 2)),
            (
                "codex".to_owned(),
                ProviderPoolPolicy {
                    active_agents: Some(2),
                    ..ProviderPoolPolicy::default()
                },
            ),
        ]));
    let state_fixture = StateFixture::default();
    let policy = policy_fixture.as_policy();
    let state = state_fixture.as_state();

    let mut snapshot = base_snapshot(vec![qwen, oss, codex.clone()]);
    snapshot.default_provider_pool = Some("codex".to_owned());
    snapshot.profile_routes = BTreeMap::from([
        ("cand-a".into(), single_profile_route("qwen", "local", None)),
        ("cand-b".into(), single_profile_route("oss", "local", None)),
        (
            "cand-c".into(),
            single_profile_route("codex", "codex", Some(20.0)),
        ),
    ]);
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
    let mut quota_exceeded = base_snapshot(vec![codex]);
    quota_exceeded.quota_used_percent = Some(90.0);
    quota_exceeded.default_provider_pool = Some("codex".to_owned());
    quota_exceeded.profile_routes = BTreeMap::from([(
        "cand-c".into(),
        single_profile_route("codex", "codex", Some(90.0)),
    )]);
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
fn provider_circuit_blocks_during_cooldown_and_allows_single_probe() -> TestResult {
    let t0 = ts("2026-12-15T14:00:00Z")?;
    let t_during = ts("2026-12-15T14:02:00Z")?;
    let t_ready = ts("2026-12-15T14:05:00Z")?;
    let cand_a = test_candidate("cand-a", "acme/api#1", &repo("acme/api")?, &t0);
    let cand_b = test_candidate("cand-b", "acme/web#2", &repo("acme/web")?, &t0);
    let policy_fixture = PolicyFixture::trusted(&["acme/api", "acme/web"])?
        .with_caps(wide_caps())
        .with_pools(BTreeMap::from([(
            "local".to_owned(),
            local_pool_policy(2, 2),
        )]));
    let policy = policy_fixture.as_policy();

    let mut circuit = ProviderCircuit::default();
    circuit.record_infrastructure_failure(&t0, SafeErrorClass::ProviderOutage, 2, 300)?;
    circuit.record_infrastructure_failure(&t0, SafeErrorClass::ProviderOutage, 2, 300)?;
    let mut state_fixture = StateFixture::default();
    state_fixture
        .provider_circuits
        .insert("local".to_owned(), circuit.clone());

    let mut snapshot = base_snapshot(vec![cand_a, cand_b]);
    snapshot.profile_routes = BTreeMap::from([
        ("cand-a".into(), single_profile_route("qwen", "local", None)),
        ("cand-b".into(), single_profile_route("oss", "local", None)),
    ]);

    let during = plan(&snapshot, &policy, &state_fixture.as_state(), &t_during)?;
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

    let probe = plan(&snapshot, &policy, &state_fixture.as_state(), &t_ready)?;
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
    state_fixture
        .provider_circuits
        .insert("local".to_owned(), circuit);
    let half_open = plan(&snapshot, &policy, &state_fixture.as_state(), &t_ready)?;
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
fn ordered_fallback_skips_tripped_pool_with_next_retry_and_selects_healthy_provider() -> TestResult
{
    let t0 = ts("2026-12-15T14:00:00Z")?;
    let t_during = ts("2026-12-15T14:02:00Z")?;
    let t_ready = ts("2026-12-15T14:05:00Z")?;
    let cand_a = test_candidate("cand-a", "acme/api#1", &repo("acme/api")?, &t0);
    let policy_fixture = PolicyFixture::trusted(&["acme/api"])?.with_pools(BTreeMap::from([(
        "local".to_owned(),
        ProviderPoolPolicy {
            active_agents: Some(1),
            failure_threshold: Some(1),
            cooldown_secs: Some(300),
            quota: ProviderPoolQuota::None,
        },
    )]));
    let mut circuit = ProviderCircuit::default();
    circuit.record_infrastructure_failure(&t0, SafeErrorClass::ProviderOutage, 1, 300)?;
    let mut state_fixture = StateFixture::default();
    state_fixture
        .provider_circuits
        .insert("local".to_owned(), circuit);

    let mut snapshot = base_snapshot(vec![cand_a]);
    snapshot.profile_routes = BTreeMap::from([(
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
    )]);

    let fallback = plan(
        &snapshot,
        &policy_fixture.as_policy(),
        &state_fixture.as_state(),
        &t_during,
    )?;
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
