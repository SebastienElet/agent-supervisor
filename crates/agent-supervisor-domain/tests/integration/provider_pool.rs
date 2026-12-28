use agent_supervisor_domain::{
    CircuitStatus, ProviderCircuit, ProviderPoolPolicy, ProviderPoolQuota, SafeErrorClass,
    SessionEventKind, Timestamp, is_provider_infrastructure_failure, validate_pool_policy,
};

#[test]
fn provider_pool_policy_validation_enforces_positive_bounds_and_measured_quotas() {
    assert!(
        validate_pool_policy(
            "local",
            &ProviderPoolPolicy {
                active_agents: Some(1),
                failure_threshold: Some(3),
                cooldown_secs: Some(300),
                quota: ProviderPoolQuota::None,
            },
            Some(3),
        )
        .is_ok()
    );
    assert!(
        validate_pool_policy(
            "codex",
            &ProviderPoolPolicy {
                active_agents: Some(2),
                failure_threshold: Some(2),
                cooldown_secs: Some(120),
                quota: ProviderPoolQuota::Measured,
            },
            Some(3),
        )
        .is_ok()
    );
    for (pool, policy, hard) in [
        ("bad/pool", ProviderPoolPolicy::default(), Some(3)),
        (
            "local",
            ProviderPoolPolicy {
                active_agents: Some(0),
                ..ProviderPoolPolicy::default()
            },
            Some(3),
        ),
        (
            "local",
            ProviderPoolPolicy {
                active_agents: Some(4),
                ..ProviderPoolPolicy::default()
            },
            Some(3),
        ),
        (
            "local",
            ProviderPoolPolicy {
                failure_threshold: Some(3),
                cooldown_secs: None,
                ..ProviderPoolPolicy::default()
            },
            Some(3),
        ),
        (
            "local",
            ProviderPoolPolicy {
                failure_threshold: Some(0),
                cooldown_secs: Some(60),
                ..ProviderPoolPolicy::default()
            },
            Some(3),
        ),
        (
            "codex",
            ProviderPoolPolicy {
                quota: ProviderPoolQuota::None,
                ..ProviderPoolPolicy::default()
            },
            Some(3),
        ),
        (
            "antigravity",
            ProviderPoolPolicy {
                quota: ProviderPoolQuota::None,
                ..ProviderPoolPolicy::default()
            },
            Some(3),
        ),
        (
            "cursor",
            ProviderPoolPolicy {
                quota: ProviderPoolQuota::None,
                ..ProviderPoolPolicy::default()
            },
            Some(3),
        ),
    ] {
        assert!(
            validate_pool_policy(pool, &policy, hard).is_err(),
            "expected invalid policy for {pool}: {policy:?}"
        );
    }
}

#[test]
fn only_provider_api_infrastructure_failures_qualify() {
    for class in [
        SafeErrorClass::ProviderOutage,
        SafeErrorClass::NetworkError,
        SafeErrorClass::Timeout,
    ] {
        assert!(is_provider_infrastructure_failure(
            SessionEventKind::ApiError,
            class
        ));
        assert!(!is_provider_infrastructure_failure(
            SessionEventKind::ToolFailure,
            class
        ));
    }
    for (kind, class) in [
        (SessionEventKind::Start, SafeErrorClass::None),
        (SessionEventKind::PermissionWait, SafeErrorClass::None),
        (SessionEventKind::Stop, SafeErrorClass::None),
        (SessionEventKind::ApiError, SafeErrorClass::RateLimit),
        (SessionEventKind::ApiError, SafeErrorClass::InvalidRequest),
        (SessionEventKind::ApiError, SafeErrorClass::ContextLimit),
        (SessionEventKind::ApiError, SafeErrorClass::Unknown),
        (
            SessionEventKind::ToolFailure,
            SafeErrorClass::ToolExecutionFailed,
        ),
        (
            SessionEventKind::ToolFailure,
            SafeErrorClass::PermissionDenied,
        ),
    ] {
        assert!(
            !is_provider_infrastructure_failure(kind, class),
            "unexpected infra match for {kind}/{class}"
        );
    }
}

#[test]
fn circuit_transitions_through_open_cooldown_probe_reopen_and_recovery()
-> Result<(), Box<dyn std::error::Error>> {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let t_during = Timestamp::parse("2026-12-15T14:04:59Z")?;
    let t_ready = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let t_reopen_ready = Timestamp::parse("2026-12-15T14:10:00Z")?;

    let mut circuit = ProviderCircuit::default();
    circuit.record_infrastructure_failure(&t0, SafeErrorClass::ProviderOutage, 2, 300)?;
    assert_eq!(circuit.status, CircuitStatus::Closed);
    assert_eq!(circuit.consecutive_failures, 1);

    circuit.record_infrastructure_failure(&t0, SafeErrorClass::Timeout, 2, 300)?;
    assert_eq!(circuit.status, CircuitStatus::Open);
    assert_eq!(circuit.cooldown_until.as_ref(), Some(&t_ready));
    assert!(circuit.is_in_cooldown(&t_during));
    assert!(!circuit.is_probe_ready(&t_during));
    assert!(circuit.begin_probe("acme/api#1".into(), &t_during).is_err());

    assert!(circuit.is_probe_ready(&t_ready));
    circuit.begin_probe("acme/api#1".into(), &t_ready)?;
    assert_eq!(circuit.status, CircuitStatus::HalfOpen);
    assert_eq!(circuit.probe_work_id.as_deref(), Some("acme/api#1"));
    circuit.validate("local", &t_ready)?;

    circuit.record_infrastructure_failure(&t_ready, SafeErrorClass::NetworkError, 2, 300)?;
    assert_eq!(circuit.status, CircuitStatus::Open);
    assert_eq!(circuit.cooldown_until.as_ref(), Some(&t_reopen_ready));
    assert!(circuit.probe_work_id.is_none());

    circuit.begin_probe("acme/api#2".into(), &t_reopen_ready)?;
    assert_eq!(circuit.status, CircuitStatus::HalfOpen);
    circuit.record_success();
    assert!(circuit.is_clean());
    circuit.validate("local", &t_reopen_ready)?;
    Ok(())
}
