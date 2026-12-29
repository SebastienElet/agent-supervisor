use agent_supervisor_domain::{CircuitStatus, ProviderCircuit, ProviderPoolPolicy, Timestamp};

use super::{
    Candidate, PlanPolicy, PlanSnapshot, PlanState, ProfileRoute, Reason, SkippedProfile,
    capacity::Capacity,
};

const MAX_QUOTA_USED_EXCLUSIVE: f64 = 85.0;

#[derive(Debug, Clone)]
pub(crate) struct ProviderEvaluation<P> {
    pub(crate) profile: Option<P>,
    pub(crate) selected_name: Option<String>,
    pub(crate) provider_pool: Option<String>,
    pub(crate) skipped: Vec<SkippedProfile>,
    pub(crate) blocking_reason: Option<Reason>,
    pub(crate) blocking_pool: Option<String>,
    pub(crate) next_retry_at: Option<Timestamp>,
    pub(crate) is_recovery_probe: bool,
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

struct PoolGateContext<'a> {
    candidate: &'a Candidate,
    policy: &'a PlanPolicy<'a>,
    state: &'a PlanState<'a>,
    now: &'a Timestamp,
    capacity: &'a Capacity,
}

pub(crate) fn evaluate_candidate_provider<P: Clone>(
    candidate: &Candidate,
    snapshot: &PlanSnapshot<P>,
    policy: &PlanPolicy<'_>,
    state: &PlanState<'_>,
    now: &Timestamp,
    capacity: &Capacity,
) -> ProviderEvaluation<P> {
    let ctx = PoolGateContext {
        candidate,
        policy,
        state,
        now,
        capacity,
    };
    if let Some(route) = snapshot.profile_routes.get(&candidate.id) {
        if !route.options.is_empty() {
            return ctx.evaluate_route_options(route);
        }
        return ctx.evaluate_single_pool(
            ProviderEvaluation {
                profile: route.profile.clone(),
                selected_name: route.selected_name.clone(),
                skipped: route.skipped.clone(),
                ..ProviderEvaluation::default()
            },
            route.provider_pool.as_deref(),
            route.quota_used_percent,
            None,
        );
    }
    ctx.evaluate_single_pool(
        ProviderEvaluation::default(),
        snapshot.default_provider_pool.as_deref(),
        snapshot.quota_used_percent,
        None,
    )
}

impl PoolGateContext<'_> {
    fn evaluate_route_options<P: Clone>(&self, route: &ProfileRoute<P>) -> ProviderEvaluation<P> {
        if !route.ordered_fallback
            && let [option] = route.options.as_slice()
        {
            return self.evaluate_single_pool(
                ProviderEvaluation {
                    profile: Some(option.profile.clone()),
                    ..ProviderEvaluation::default()
                },
                Some(&option.provider_pool),
                option.quota_used_percent,
                option.quota_detail.as_deref(),
            );
        }

        let mut skipped = Vec::new();
        for option in &route.options {
            let outcome = self.evaluate_pool_gate(
                &option.provider_pool,
                option.quota_used_percent,
                option.quota_detail.as_deref(),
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

    fn evaluate_single_pool<P>(
        &self,
        base: ProviderEvaluation<P>,
        pool: Option<&str>,
        quota_used_percent: Option<f64>,
        quota_detail: Option<&str>,
    ) -> ProviderEvaluation<P> {
        let Some(pool) = pool else {
            return ProviderEvaluation {
                blocking_reason: quota_block(quota_used_percent, None, quota_detail)
                    .map(|b| b.reason),
                ..base
            };
        };
        let outcome = self.evaluate_pool_gate(pool, quota_used_percent, quota_detail);
        ProviderEvaluation {
            provider_pool: Some(pool.to_owned()),
            blocking_reason: outcome.blocking.as_ref().map(|block| block.reason),
            blocking_pool: outcome.blocking.as_ref().map(|_| pool.to_owned()),
            next_retry_at: outcome.blocking.and_then(|block| block.next_retry_at),
            is_recovery_probe: outcome.is_recovery_probe,
            ..base
        }
    }

    fn evaluate_pool_gate(
        &self,
        pool: &str,
        quota_used_percent: Option<f64>,
        quota_detail: Option<&str>,
    ) -> PoolGateOutcome {
        let pool_policy = self.policy.provider_pools.get(pool);
        if pool_policy.is_none_or(ProviderPoolPolicy::requires_measured_quota)
            && let Some(block) = quota_block(quota_used_percent, Some(pool), quota_detail)
        {
            return PoolGateOutcome {
                blocking: Some(block),
                is_recovery_probe: false,
            };
        }

        let mut is_recovery_probe = false;
        if let Some(circuit) = self.state.provider_circuits.get(pool) {
            match evaluate_circuit(pool, circuit, self.candidate, self.now, self.capacity) {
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
            let owns_pool_slot = !self.candidate.is_ticket_start()
                && self
                    .capacity
                    .work_pools
                    .get(&self.candidate.work_id)
                    .map(String::as_str)
                    == Some(pool);
            let used = self
                .capacity
                .per_pool
                .get(pool)
                .copied()
                .unwrap_or_default();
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
