use agent_supervisor_domain::{CircuitStatus, ProviderCircuit, ProviderPoolPolicy, Timestamp};

use super::{
    Candidate, PlanPolicy, PlanSnapshot, PlanState, ProfileRoute, Reason, SkippedProfile,
    capacity::Capacity,
};

const MAX_QUOTA_USED_EXCLUSIVE: f64 = 85.0;

#[derive(Debug, Clone)]
pub struct ProviderEvaluation<P> {
    pub profile: Option<P>,
    pub selected_name: Option<String>,
    pub provider_pool: Option<String>,
    pub skipped: Vec<SkippedProfile>,
    pub blocking_reason: Option<Reason>,
    pub blocking_pool: Option<String>,
    pub next_retry_at: Option<Timestamp>,
    pub is_recovery_probe: bool,
}

impl<P> Default for ProviderEvaluation<P> {
    fn default() -> Self {
        Self {
            profile: None,
            selected_name: None,
            provider_pool: None,
            skipped: Vec::new(),
            blocking_reason: None,
            blocking_pool: None,
            next_retry_at: None,
            is_recovery_probe: false,
        }
    }
}

struct PoolGateOutcome {
    blocking: Option<PoolBlock>,
    is_recovery_probe: bool,
}

struct PoolBlock {
    reason: Reason,
    detail: Option<String>,
    next_retry_at: Option<Timestamp>,
}

pub fn evaluate_candidate_provider<P: Clone>(
    candidate: &Candidate,
    snapshot: &PlanSnapshot<P>,
    policy: &PlanPolicy<'_>,
    state: &PlanState<'_>,
    now: &Timestamp,
    capacity: &Capacity,
) -> ProviderEvaluation<P> {
    if let Some(route) = snapshot.profile_routes.get(&candidate.id) {
        if !route.options.is_empty() {
            return evaluate_route_options(candidate, route, policy, state, now, capacity);
        }
        return evaluate_legacy_route(candidate, route, policy, state, now, capacity);
    }
    evaluate_default_route(candidate, snapshot, policy, state, now, capacity)
}

fn evaluate_route_options<P: Clone>(
    candidate: &Candidate,
    route: &ProfileRoute<P>,
    policy: &PlanPolicy<'_>,
    state: &PlanState<'_>,
    now: &Timestamp,
    capacity: &Capacity,
) -> ProviderEvaluation<P> {
    if !route.ordered_fallback
        && let [option] = route.options.as_slice()
    {
        let outcome = evaluate_pool_gate(
            &option.provider_pool,
            option.quota_used_percent,
            option.quota_detail.as_deref(),
            candidate,
            policy,
            state,
            now,
            capacity,
        );
        return match outcome.blocking {
            None => ProviderEvaluation {
                profile: Some(option.profile.clone()),
                selected_name: None,
                provider_pool: Some(option.provider_pool.clone()),
                skipped: Vec::new(),
                blocking_reason: None,
                blocking_pool: None,
                next_retry_at: None,
                is_recovery_probe: outcome.is_recovery_probe,
            },
            Some(block) => ProviderEvaluation {
                profile: Some(option.profile.clone()),
                selected_name: None,
                provider_pool: Some(option.provider_pool.clone()),
                skipped: Vec::new(),
                blocking_reason: Some(block.reason),
                blocking_pool: Some(option.provider_pool.clone()),
                next_retry_at: block.next_retry_at,
                is_recovery_probe: false,
            },
        };
    }

    let mut skipped = Vec::new();
    for option in &route.options {
        let outcome = evaluate_pool_gate(
            &option.provider_pool,
            option.quota_used_percent,
            option.quota_detail.as_deref(),
            candidate,
            policy,
            state,
            now,
            capacity,
        );
        match outcome.blocking {
            None => {
                return ProviderEvaluation {
                    profile: Some(option.profile.clone()),
                    selected_name: Some(option.name.clone()),
                    provider_pool: Some(option.provider_pool.clone()),
                    skipped,
                    blocking_reason: None,
                    blocking_pool: None,
                    next_retry_at: None,
                    is_recovery_probe: outcome.is_recovery_probe,
                };
            }
            Some(block) => {
                skipped.push(SkippedProfile {
                    name: option.name.clone(),
                    provider_pool: option.provider_pool.clone(),
                    reason: block.reason,
                    detail: block.detail,
                    next_retry_at: block.next_retry_at,
                });
            }
        }
    }

    let (blocking_reason, blocking_pool, next_retry_at) = aggregate_skipped_block(&skipped);
    ProviderEvaluation {
        profile: None,
        selected_name: None,
        provider_pool: blocking_pool.clone(),
        skipped,
        blocking_reason: Some(blocking_reason),
        blocking_pool,
        next_retry_at,
        is_recovery_probe: false,
    }
}

fn evaluate_legacy_route<P: Clone>(
    candidate: &Candidate,
    route: &ProfileRoute<P>,
    policy: &PlanPolicy<'_>,
    state: &PlanState<'_>,
    now: &Timestamp,
    capacity: &Capacity,
) -> ProviderEvaluation<P> {
    if let Some(pool) = route.provider_pool.as_deref() {
        let outcome = evaluate_pool_gate(
            pool,
            route.quota_used_percent,
            None,
            candidate,
            policy,
            state,
            now,
            capacity,
        );
        return ProviderEvaluation {
            profile: route.profile.clone(),
            selected_name: route.selected_name.clone(),
            provider_pool: Some(pool.to_owned()),
            skipped: route.skipped.clone(),
            blocking_reason: outcome.blocking.as_ref().map(|block| block.reason),
            blocking_pool: outcome.blocking.as_ref().map(|_| pool.to_owned()),
            next_retry_at: outcome.blocking.and_then(|block| block.next_retry_at),
            is_recovery_probe: outcome.is_recovery_probe,
        };
    }
    let blocking_reason = quota_block(route.quota_used_percent, None, None).map(|b| b.reason);
    ProviderEvaluation {
        profile: route.profile.clone(),
        selected_name: route.selected_name.clone(),
        provider_pool: None,
        skipped: route.skipped.clone(),
        blocking_reason,
        blocking_pool: None,
        next_retry_at: None,
        is_recovery_probe: false,
    }
}

fn evaluate_default_route<P>(
    candidate: &Candidate,
    snapshot: &PlanSnapshot<P>,
    policy: &PlanPolicy<'_>,
    state: &PlanState<'_>,
    now: &Timestamp,
    capacity: &Capacity,
) -> ProviderEvaluation<P> {
    if let Some(pool) = snapshot.default_provider_pool.as_deref() {
        let outcome = evaluate_pool_gate(
            pool,
            snapshot.quota_used_percent,
            None,
            candidate,
            policy,
            state,
            now,
            capacity,
        );
        return ProviderEvaluation {
            profile: None,
            selected_name: None,
            provider_pool: Some(pool.to_owned()),
            skipped: Vec::new(),
            blocking_reason: outcome.blocking.as_ref().map(|block| block.reason),
            blocking_pool: outcome.blocking.as_ref().map(|_| pool.to_owned()),
            next_retry_at: outcome.blocking.and_then(|block| block.next_retry_at),
            is_recovery_probe: outcome.is_recovery_probe,
        };
    }
    let blocking_reason = quota_block(snapshot.quota_used_percent, None, None).map(|b| b.reason);
    ProviderEvaluation {
        blocking_reason,
        ..ProviderEvaluation::default()
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "pool gate evaluates quota, circuit and shared capacity from pure plan inputs"
)]
fn evaluate_pool_gate(
    pool: &str,
    quota_used_percent: Option<f64>,
    quota_detail: Option<&str>,
    candidate: &Candidate,
    policy: &PlanPolicy<'_>,
    state: &PlanState<'_>,
    now: &Timestamp,
    capacity: &Capacity,
) -> PoolGateOutcome {
    let pool_policy = policy.provider_pools.get(pool);
    if pool_policy.is_none_or(ProviderPoolPolicy::requires_measured_quota)
        && let Some(block) = quota_block(quota_used_percent, Some(pool), quota_detail)
    {
        return PoolGateOutcome {
            blocking: Some(block),
            is_recovery_probe: false,
        };
    }

    let mut is_recovery_probe = false;
    if let Some(circuit) = state.provider_circuits.get(pool) {
        match evaluate_circuit(pool, circuit, candidate, now, capacity) {
            CircuitGate::Allow { probe } => is_recovery_probe = probe,
            CircuitGate::Block(block) => {
                return PoolGateOutcome {
                    blocking: Some(block),
                    is_recovery_probe: false,
                };
            }
        }
    }

    if let Some(cap) = pool_policy.and_then(|entry| entry.active_agents) {
        let owns_pool_slot = !candidate.is_ticket_start()
            && capacity
                .work_pools
                .get(&candidate.work_id)
                .map(String::as_str)
                == Some(pool);
        let used = capacity.per_pool.get(pool).copied().unwrap_or_default();
        if !owns_pool_slot && used >= cap {
            return PoolGateOutcome {
                blocking: Some(PoolBlock {
                    reason: Reason::ProviderCapacity,
                    detail: Some(format!("provider pool {pool} busy ({used}/{cap})")),
                    next_retry_at: None,
                }),
                is_recovery_probe: false,
            };
        }
    }

    PoolGateOutcome {
        blocking: None,
        is_recovery_probe,
    }
}

enum CircuitGate {
    Allow { probe: bool },
    Block(PoolBlock),
}

fn evaluate_circuit(
    pool: &str,
    circuit: &ProviderCircuit,
    candidate: &Candidate,
    now: &Timestamp,
    capacity: &Capacity,
) -> CircuitGate {
    match circuit.status {
        CircuitStatus::Closed => CircuitGate::Allow { probe: false },
        CircuitStatus::Open => {
            if circuit.is_in_cooldown(now) {
                let cause = circuit
                    .last_failure_class
                    .map_or("provider_outage", |class| class.as_str());
                let detail = circuit.cooldown_until.as_ref().map_or_else(
                    || format!("pool {pool}: {cause}"),
                    |until| format!("pool {pool}: {cause}; next retry {until}"),
                );
                CircuitGate::Block(PoolBlock {
                    reason: Reason::ProviderOutage,
                    detail: Some(detail),
                    next_retry_at: circuit.cooldown_until.clone(),
                })
            } else if capacity.probe_selected.contains(pool) {
                CircuitGate::Block(PoolBlock {
                    reason: Reason::ProviderOutage,
                    detail: Some(format!("pool {pool}: recovery probe already selected")),
                    next_retry_at: None,
                })
            } else {
                CircuitGate::Allow { probe: true }
            }
        }
        CircuitStatus::HalfOpen => {
            if circuit.probe_work_id.as_deref() == Some(candidate.work_id.as_str()) {
                CircuitGate::Allow { probe: true }
            } else {
                let detail = circuit.probe_work_id.as_deref().map_or_else(
                    || format!("pool {pool}: recovery probe in flight"),
                    |work| format!("pool {pool}: recovery probe in flight for {work}"),
                );
                CircuitGate::Block(PoolBlock {
                    reason: Reason::ProviderOutage,
                    detail: Some(detail),
                    next_retry_at: None,
                })
            }
        }
    }
}

fn quota_block(
    quota_used_percent: Option<f64>,
    pool: Option<&str>,
    quota_detail: Option<&str>,
) -> Option<PoolBlock> {
    match quota_used_percent {
        Some(used) if used.is_finite() && (0.0..MAX_QUOTA_USED_EXCLUSIVE).contains(&used) => None,
        Some(used) if used.is_finite() && (MAX_QUOTA_USED_EXCLUSIVE..=100.0).contains(&used) => {
            Some(PoolBlock {
                reason: Reason::QuotaExceeded,
                detail: Some(quota_detail.map_or_else(
                    || format!("quota usage {used}% (limit < {MAX_QUOTA_USED_EXCLUSIVE}%)"),
                    ToOwned::to_owned,
                )),
                next_retry_at: None,
            })
        }
        _ => Some(PoolBlock {
            reason: Reason::QuotaUnknown,
            detail: Some(quota_detail.map_or_else(
                || {
                    pool.map_or_else(
                        || "quota unavailable".to_owned(),
                        |pool| format!("no quota measurement for provider pool `{pool}`"),
                    )
                },
                ToOwned::to_owned,
            )),
            next_retry_at: None,
        }),
    }
}

fn aggregate_skipped_block(
    skipped: &[SkippedProfile],
) -> (Reason, Option<String>, Option<Timestamp>) {
    if skipped
        .iter()
        .all(|entry| matches!(entry.reason, Reason::QuotaExceeded | Reason::QuotaUnknown))
    {
        let reason = if skipped
            .iter()
            .any(|entry| entry.reason == Reason::QuotaUnknown)
        {
            Reason::QuotaUnknown
        } else {
            Reason::QuotaExceeded
        };
        let pool = skipped.first().map(|entry| entry.provider_pool.clone());
        return (reason, pool, None);
    }
    let next_retry_at = skipped
        .iter()
        .filter_map(|entry| entry.next_retry_at.clone())
        .min();
    if let Some(first) = skipped.first() {
        (
            first.reason,
            Some(first.provider_pool.clone()),
            first.next_retry_at.clone().or(next_retry_at),
        )
    } else {
        (Reason::QuotaUnknown, None, next_retry_at)
    }
}
