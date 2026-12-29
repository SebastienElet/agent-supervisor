use agent_supervisor_config::{ResolvedProfile, StepProfileSelection};
use agent_supervisor_domain::{CircuitStatus, ProviderPoolPolicy, Timestamp};
use agent_supervisor_planning::{Candidate, Reason, SkippedProfile};
use agent_supervisor_process::route::{
    CandidateEvaluation, CandidateStatus, GuardStatus, MAX_USED_PERCENT_EXCLUSIVE, Provider,
    RouteDecision,
};
use agent_supervisor_store::store::MachineState;

use crate::plan::{PlanPolicy, ProfileOption, ProfileRoute};

const PLANNING_MAX_QUOTA_USED_EXCLUSIVE: f64 = 85.0;

fn valid_percent(value: f64) -> bool {
    value.is_finite() && (0.0..=100.0).contains(&value)
}

fn quota_within_limit(used: f64) -> bool {
    used.is_finite() && (0.0..PLANNING_MAX_QUOTA_USED_EXCLUSIVE).contains(&used)
}

fn quota_exceeded(used: f64) -> bool {
    used.is_finite() && (PLANNING_MAX_QUOTA_USED_EXCLUSIVE..=100.0).contains(&used)
}

pub(in crate::run) fn quota(route: &RouteDecision) -> Option<f64> {
    route
        .evaluations
        .iter()
        .find(|evaluation| evaluation.agent == route.agent)
        .and_then(evaluation_quota)
}

pub(in crate::run) fn resolve_profile_route(
    route: &RouteDecision,
    selection: StepProfileSelection,
    policy: &PlanPolicy,
) -> ProfileRoute {
    let profiles = match selection {
        StepProfileSelection::Single(profile) => {
            let option = profile_option(route, profile);
            return ProfileRoute {
                quota_used_percent: option.quota_used_percent,
                provider_pool: Some(option.provider_pool.clone()),
                profile: Some(option.profile.clone()),
                selected_name: None,
                skipped: Vec::new(),
                options: vec![option],
                ordered_fallback: false,
            };
        }
        StepProfileSelection::Ordered(profiles) => profiles,
    };
    let options: Vec<_> = profiles
        .into_iter()
        .map(|profile| profile_option(route, profile))
        .collect();
    let mut skipped = Vec::new();
    let mut max_exceeded: Option<f64> = None;
    let mut any_unknown = false;
    for option in &options {
        if pool_quota_allowed(&option.provider_pool, option.quota_used_percent, policy) {
            return ProfileRoute {
                selected_name: Some(option.name.clone()),
                provider_pool: Some(option.provider_pool.clone()),
                profile: Some(option.profile.clone()),
                quota_used_percent: option.quota_used_percent,
                skipped,
                options,
                ordered_fallback: true,
            };
        }
        let reason = match option.quota_used_percent {
            Some(used) if quota_exceeded(used) => {
                max_exceeded = Some(max_exceeded.map_or(used, |current| current.max(used)));
                Reason::QuotaExceeded
            }
            _ => {
                any_unknown = true;
                Reason::QuotaUnknown
            }
        };
        skipped.push(SkippedProfile {
            name: option.name.clone(),
            provider_pool: option.provider_pool.clone(),
            reason,
            detail: option.quota_detail.clone(),
            next_retry_at: None,
        });
    }
    ProfileRoute {
        profile: None,
        selected_name: None,
        provider_pool: None,
        quota_used_percent: (!any_unknown).then_some(max_exceeded).flatten(),
        skipped,
        options,
        ordered_fallback: true,
    }
}

pub(in crate::run) enum DispatchTarget {
    Skip,
    Launch(Option<ResolvedProfile>),
}

pub(in crate::run) fn select_dispatch_target(
    route: &RouteDecision,
    selection: Option<StepProfileSelection>,
    policy: &PlanPolicy,
    state: &MachineState,
    candidate: &Candidate,
    now: &Timestamp,
) -> DispatchTarget {
    if let Some(selection) = selection {
        let profiles = match selection {
            StepProfileSelection::Single(profile) => vec![profile],
            StepProfileSelection::Ordered(profiles) => profiles,
        };
        return profiles
            .into_iter()
            .map(|profile| profile_option(route, profile))
            .find(|option| {
                let pool = option.provider_pool.as_str();
                pool_quota_allowed(pool, option.quota_used_percent, policy)
                    && pool_circuit_allowed(pool, state, candidate, now)
            })
            .map_or(DispatchTarget::Skip, |option| {
                DispatchTarget::Launch(Some(option.profile))
            });
    }
    let default_pool = route.provider.map(Provider::as_str);
    let current_quota = quota(route);
    let quota_ok = default_pool.map_or_else(
        || current_quota.is_some_and(quota_within_limit),
        |pool| pool_quota_allowed(pool, current_quota, policy),
    );
    let circuit_ok =
        default_pool.is_none_or(|pool| pool_circuit_allowed(pool, state, candidate, now));
    if quota_ok && circuit_ok {
        DispatchTarget::Launch(None)
    } else {
        DispatchTarget::Skip
    }
}

pub(in crate::run) fn pool_quota_allowed(
    pool: &str,
    quota_used_percent: Option<f64>,
    policy: &PlanPolicy,
) -> bool {
    let requires_quota = policy
        .provider_pools
        .get(pool)
        .is_none_or(ProviderPoolPolicy::requires_measured_quota);
    !requires_quota || quota_used_percent.is_some_and(quota_within_limit)
}

pub(in crate::run) fn pool_circuit_allowed(
    pool: &str,
    state: &MachineState,
    candidate: &Candidate,
    now: &Timestamp,
) -> bool {
    let Some(circuit) = state.planning().provider_circuits.get(pool) else {
        return true;
    };
    match circuit.status {
        CircuitStatus::Closed => true,
        CircuitStatus::Open => circuit.is_probe_ready(now),
        CircuitStatus::HalfOpen => {
            circuit.probe_work_id.as_deref() == Some(candidate.work_id.as_str())
        }
    }
}

fn profile_option(route: &RouteDecision, profile: ResolvedProfile) -> ProfileOption {
    let evaluation = route
        .evaluations
        .iter()
        .find(|evaluation| evaluation.provider.as_str() == profile.definition.provider_pool);
    let quota_used_percent = evaluation.and_then(evaluation_quota);
    let quota_detail = match quota_used_percent {
        Some(used) if quota_exceeded(used) => evaluation
            .and_then(|entry| entry.reason.clone())
            .or_else(|| {
                Some(format!(
                    "quota usage {used}% (limit < {PLANNING_MAX_QUOTA_USED_EXCLUSIVE}%)"
                ))
            }),
        Some(used) if quota_within_limit(used) => None,
        _ => Some(evaluation.map_or_else(
            || {
                format!(
                    "no quota measurement for provider pool `{}`",
                    profile.definition.provider_pool
                )
            },
            |entry| {
                entry.reason.clone().unwrap_or_else(|| {
                    format!(
                        "quota unavailable for provider pool `{}`",
                        profile.definition.provider_pool
                    )
                })
            },
        )),
    };
    ProfileOption {
        name: profile.name.clone(),
        provider_pool: profile.definition.provider_pool.clone(),
        profile,
        quota_used_percent,
        quota_detail,
    }
}

fn evaluation_quota(evaluation: &CandidateEvaluation) -> Option<f64> {
    if evaluation.windows.is_empty()
        || !evaluation
            .windows
            .iter()
            .all(|window| valid_percent(window.used_percent))
    {
        return None;
    }
    let mut used = evaluation.windows.iter().fold(0.0_f64, |max_used, window| {
        max_used.max(window.used_percent)
    });
    match evaluation.status {
        CandidateStatus::QuotaExceeded => {
            let guard_used = evaluation
                .guard
                .iter()
                .flat_map(|guard| &guard.checks)
                .filter_map(|check| {
                    check
                        .remaining_percent
                        .filter(|remaining| valid_percent(*remaining))
                })
                .fold(used, |max_used, remaining| max_used.max(100.0 - remaining));
            return Some(guard_used.max(MAX_USED_PERCENT_EXCLUSIVE));
        }
        CandidateStatus::Unavailable => return None,
        CandidateStatus::Eligible => {}
    }
    let guard = evaluation.guard.as_ref()?;
    if guard.checks.is_empty() || guard.status != GuardStatus::Ok {
        return None;
    }
    for check in &guard.checks {
        let remaining = check
            .remaining_percent
            .filter(|remaining| valid_percent(*remaining))?;
        used = used.max(100.0 - remaining);
    }
    Some(used)
}
