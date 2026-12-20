mod metadata;

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    run::{RunError, WakeupGate, WakeupPolicy, evaluate_wakeup_gate},
    state::{RepositoryId, Timestamp},
};

pub use metadata::{
    Dependency, DependencyResolution, SchedulingMetadata, github_metadata, linear_metadata,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub enum Priority {
    P0,
    P1,
    #[default]
    P2,
    P3,
}

impl Priority {
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "p0" | "urgent" => Some(Self::P0),
            "p1" | "high" => Some(Self::P1),
            "p2" | "normal" | "medium" => Some(Self::P2),
            "p3" | "low" => Some(Self::P3),
            _ => None,
        }
    }

    #[must_use]
    pub fn resolve(native: Option<Self>, labels: &[String]) -> Self {
        native.unwrap_or_else(|| {
            labels
                .iter()
                .filter_map(|label| match label.trim().to_ascii_uppercase().as_str() {
                    "P0" | "URGENT" => Some(Self::P0),
                    "P1" => Some(Self::P1),
                    "P2" => Some(Self::P2),
                    "P3" => Some(Self::P3),
                    _ => None,
                })
                .min()
                .unwrap_or_default()
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepositoryPolicy {
    #[default]
    Observe,
    Assigned,
    Trusted,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RepositoryRule {
    pub policy: RepositoryPolicy,
    pub user: Option<String>,
    pub active_cap: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CapacityCaps {
    pub active_agents: usize,
    pub open_tasks: usize,
    pub active_per_repo: usize,
    pub new_starts_per_pass: usize,
}

impl Default for CapacityCaps {
    fn default() -> Self {
        Self {
            active_agents: 3,
            open_tasks: 6,
            active_per_repo: 1,
            new_starts_per_pass: 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlanPolicy {
    pub repositories: BTreeMap<RepositoryId, RepositoryRule>,
    pub caps: CapacityCaps,
    #[serde(skip)]
    pub wakeup: WakeupPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    Issue,
    CiFix,
    Resume,
    Cleanup,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "snapshot facts are independent observations"
)]
pub struct Candidate {
    pub id: String,
    pub work_id: String,
    pub repository: RepositoryId,
    pub kind: CandidateKind,
    pub issue: bool,
    pub resume_authorized: bool,
    pub priority: Priority,
    pub created_at: Timestamp,
    pub author: Option<String>,
    pub assignees: Vec<String>,
    pub labels: Vec<String>,
    pub open: bool,
    pub linked_pr: bool,
    pub active_session: bool,
    pub structured: bool,
    pub metadata_complete: bool,
    pub dependencies: Vec<Dependency>,
    pub available: bool,
}

impl Candidate {
    const fn rank(&self) -> u8 {
        if matches!(self.priority, Priority::P0) {
            return 0;
        }
        match self.kind {
            CandidateKind::CiFix => 1,
            CandidateKind::Resume => 2,
            CandidateKind::Issue => match self.priority {
                Priority::P0 => 0,
                Priority::P1 => 3,
                Priority::P2 => 4,
                Priority::P3 => 5,
            },
            CandidateKind::Cleanup => 6,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workload {
    pub work_id: String,
    pub repository: Option<RepositoryId>,
    pub active_slots: usize,
    pub manual_slots: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanSnapshot {
    pub candidates: Vec<Candidate>,
    pub workload: Vec<Workload>,
    pub quota_used_percent: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReservationDelivery {
    Starting,
    Dispatched,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reservation {
    pub delivery: ReservationDelivery,
    pub candidate_id: String,
    pub work_id: String,
    pub repository: RepositoryId,
    pub reserved_at: Timestamp,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlanState {
    pub reservations: BTreeMap<String, Reservation>,
    pub cooldowns: BTreeMap<String, Timestamp>,
    pub retry_after: BTreeMap<String, Timestamp>,
    pub paused_repositories: BTreeSet<RepositoryId>,
    pub handled_events: BTreeSet<String>,
    pub ignored_work: BTreeSet<String>,
    pub wakeups: Vec<Timestamp>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Reason {
    Selected,
    Observe,
    NotAssigned,
    AssignedElsewhere,
    NoAgent,
    NeedsDesign,
    NeedsTriage,
    Closed,
    LinkedPr,
    ActiveSession,
    DependencyOpen,
    DependencyConfirmation,
    RunningDependencyConflict,
    Degraded,
    Paused,
    Handled,
    Ignored,
    Reserved,
    Cooldown,
    Retry,
    QuotaUnknown,
    QuotaExceeded,
    OutsideWindow,
    Debounce,
    HourlyCap,
    ManualOverflow,
    ActiveCapacity,
    OpenTaskCapacity,
    RepositoryCapacity,
    PassCapacity,
}

impl Reason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Selected => "SELECTED",
            Self::Observe => "OBSERVE",
            Self::NotAssigned => "NOT_ASSIGNED",
            Self::AssignedElsewhere => "ASSIGNED_ELSEWHERE",
            Self::NoAgent => "NO_AGENT",
            Self::NeedsDesign => "NEEDS_DESIGN",
            Self::NeedsTriage => "NEEDS_TRIAGE",
            Self::Closed => "CLOSED",
            Self::LinkedPr => "LINKED_PR",
            Self::ActiveSession => "ACTIVE_SESSION",
            Self::DependencyOpen => "DEPENDENCY_OPEN",
            Self::DependencyConfirmation => "DEPENDENCY_CONFIRMATION",
            Self::RunningDependencyConflict => "RUNNING_DEPENDENCY_CONFLICT",
            Self::Degraded => "DEGRADED",
            Self::Paused => "PAUSED",
            Self::Handled => "HANDLED",
            Self::Ignored => "IGNORED",
            Self::Reserved => "RESERVED",
            Self::Cooldown => "COOLDOWN",
            Self::Retry => "RETRY",
            Self::QuotaUnknown => "QUOTA_UNKNOWN",
            Self::QuotaExceeded => "QUOTA_EXCEEDED",
            Self::OutsideWindow => "OUTSIDE_WINDOW",
            Self::Debounce => "DEBOUNCE",
            Self::HourlyCap => "HOURLY_CAP",
            Self::ManualOverflow => "MANUAL_OVERFLOW",
            Self::ActiveCapacity => "ACTIVE_CAPACITY",
            Self::OpenTaskCapacity => "OPEN_TASK_CAPACITY",
            Self::RepositoryCapacity => "REPOSITORY_CAPACITY",
            Self::PassCapacity => "PASS_CAPACITY",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedItem {
    pub candidate: Candidate,
    pub reason: Reason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub items: Vec<PlannedItem>,
}

impl Plan {
    pub fn selected(&self) -> impl Iterator<Item = &Candidate> {
        self.items
            .iter()
            .filter(|item| item.reason == Reason::Selected)
            .map(|item| &item.candidate)
    }
}

#[derive(Default)]
struct Capacity {
    active: usize,
    tasks: BTreeSet<String>,
    per_repo: BTreeMap<RepositoryId, usize>,
    per_work: BTreeMap<String, usize>,
    manual_overflow: bool,
    starts: usize,
}

impl Capacity {
    fn read(snapshot: &PlanSnapshot, policy: &PlanPolicy, state: &PlanState) -> Self {
        let mut capacity = Self::default();
        let mut work: BTreeMap<String, Workload> = BTreeMap::new();
        for item in &snapshot.workload {
            let entry = work
                .entry(item.work_id.clone())
                .or_insert_with(|| Workload {
                    work_id: item.work_id.clone(),
                    repository: item.repository.clone(),
                    active_slots: 0,
                    manual_slots: 0,
                });
            entry.active_slots = entry.active_slots.saturating_add(item.active_slots);
            entry.manual_slots = entry.manual_slots.saturating_add(item.manual_slots);
        }
        for reservation in state.reservations.values() {
            let entry = work
                .entry(reservation.work_id.clone())
                .or_insert_with(|| Workload {
                    work_id: reservation.work_id.clone(),
                    repository: Some(reservation.repository.clone()),
                    active_slots: 0,
                    manual_slots: 0,
                });
            entry.active_slots = entry.active_slots.max(usize::from(reservation.active));
        }
        let mut manual_total: usize = 0;
        let mut manual_repos: BTreeMap<RepositoryId, usize> = BTreeMap::new();
        let mut manual_tasks: usize = 0;
        for item in work.values() {
            capacity.tasks.insert(item.work_id.clone());
            capacity.active = capacity.active.saturating_add(item.active_slots);
            capacity
                .per_work
                .insert(item.work_id.clone(), item.active_slots);
            manual_total = manual_total.saturating_add(item.manual_slots);
            manual_tasks = manual_tasks.saturating_add(usize::from(item.manual_slots > 0));
            if let Some(repo) = &item.repository {
                let active = capacity.per_repo.entry(repo.clone()).or_default();
                *active = active.saturating_add(item.active_slots);
                let manual = manual_repos.entry(repo.clone()).or_default();
                *manual = manual.saturating_add(item.manual_slots);
            }
        }
        capacity.manual_overflow = manual_total > policy.caps.active_agents
            || manual_tasks > policy.caps.open_tasks
            || manual_repos
                .iter()
                .any(|(repo, count)| *count > repo_cap(policy, repo));
        capacity
    }

    fn select(&mut self, candidate: &Candidate) {
        if candidate.kind == CandidateKind::Cleanup {
            return;
        }
        if self
            .per_work
            .get(&candidate.work_id)
            .copied()
            .unwrap_or_default()
            == 0
        {
            self.active = self.active.saturating_add(1);
            *self
                .per_repo
                .entry(candidate.repository.clone())
                .or_default() += 1;
            self.per_work.insert(candidate.work_id.clone(), 1);
        }
        self.tasks.insert(candidate.work_id.clone());
        self.starts += usize::from(candidate.kind == CandidateKind::Issue);
    }
}

fn repo_cap(policy: &PlanPolicy, repo: &RepositoryId) -> usize {
    policy
        .repositories
        .get(repo)
        .and_then(|rule| rule.active_cap)
        .unwrap_or(policy.caps.active_per_repo)
}

/// Computes an ordered plan without reading or mutating external state.
///
/// # Errors
/// Returns an error for duplicate candidate identities or invalid wake-up timestamps.
pub fn plan(
    snapshot: &PlanSnapshot,
    policy: &PlanPolicy,
    state: &PlanState,
    now: &Timestamp,
) -> Result<Plan, RunError> {
    let mut ids = BTreeSet::new();
    if snapshot
        .candidates
        .iter()
        .any(|candidate| !ids.insert(&candidate.id))
    {
        return Err(RunError::InvalidConfig {
            reason: "planning candidate identities must be unique",
        });
    }
    let gate = evaluate_wakeup_gate(now, &state.wakeups, &policy.wakeup)?;
    let mut candidates: Vec<_> = snapshot.candidates.iter().collect();
    candidates.sort_by(|a, b| {
        (a.rank(), &a.created_at, &a.repository, &a.work_id, &a.id).cmp(&(
            b.rank(),
            &b.created_at,
            &b.repository,
            &b.work_id,
            &b.id,
        ))
    });
    let mut capacity = Capacity::read(snapshot, policy, state);
    let mut selected_work = BTreeSet::new();
    let mut items = Vec::new();
    for candidate in candidates {
        let reason = if selected_work.contains(&candidate.work_id)
            && candidate.kind == CandidateKind::Issue
        {
            Reason::Reserved
        } else {
            candidate_reason(candidate, snapshot, policy, state, now, &gate, &capacity)
        };
        if reason == Reason::Selected {
            capacity.select(candidate);
            selected_work.insert(candidate.work_id.clone());
        }
        items.push(PlannedItem {
            candidate: candidate.clone(),
            reason,
        });
    }
    Ok(Plan { items })
}

pub(crate) fn eligibility(candidate: &Candidate, policy: &PlanPolicy) -> Option<Reason> {
    let Some(rule) = policy.repositories.get(&candidate.repository) else {
        return Some(Reason::Observe);
    };
    if rule.policy == RepositoryPolicy::Observe {
        return Some(Reason::Observe);
    }
    if !candidate.available {
        return Some(Reason::Degraded);
    }
    if candidate
        .labels
        .iter()
        .any(|label| label.eq_ignore_ascii_case("no-agent"))
    {
        return Some(Reason::NoAgent);
    }
    if candidate
        .labels
        .iter()
        .any(|label| label.eq_ignore_ascii_case("needs-design"))
    {
        return Some(Reason::NeedsDesign);
    }
    if !candidate.open {
        return Some(Reason::Closed);
    }
    if !candidate.metadata_complete {
        return Some(Reason::NeedsTriage);
    }
    if candidate.issue {
        let Some(user) = rule.user.as_ref().filter(|user| !user.trim().is_empty()) else {
            return Some(Reason::NotAssigned);
        };
        if candidate
            .assignees
            .iter()
            .any(|assignee| !assignee.eq_ignore_ascii_case(user))
        {
            return Some(Reason::AssignedElsewhere);
        }
        let assigned = candidate
            .assignees
            .iter()
            .any(|assignee| assignee.eq_ignore_ascii_case(user));
        let authored = candidate
            .author
            .as_ref()
            .is_some_and(|author| author.eq_ignore_ascii_case(user));
        if !(assigned || rule.policy == RepositoryPolicy::Trusted && authored) {
            return Some(Reason::NotAssigned);
        }
        if candidate.kind == CandidateKind::Issue && candidate.linked_pr {
            return Some(Reason::LinkedPr);
        }
        if candidate.kind == CandidateKind::Issue && !candidate.structured {
            return Some(Reason::NeedsTriage);
        }
    }
    None
}

fn candidate_reason(
    candidate: &Candidate,
    snapshot: &PlanSnapshot,
    policy: &PlanPolicy,
    state: &PlanState,
    now: &Timestamp,
    gate: &WakeupGate,
    capacity: &Capacity,
) -> Reason {
    let unresolved = candidate
        .dependencies
        .iter()
        .any(|dep| dep.resolution != DependencyResolution::Completed);
    if candidate.active_session && unresolved {
        return Reason::RunningDependencyConflict;
    }
    if let Some(reason) = eligibility(candidate, policy) {
        return reason;
    }
    if candidate
        .dependencies
        .iter()
        .any(|dep| dep.resolution == DependencyResolution::Open)
    {
        return Reason::DependencyOpen;
    }
    if unresolved {
        return Reason::DependencyConfirmation;
    }
    if candidate.active_session {
        return Reason::ActiveSession;
    }
    if state.paused_repositories.contains(&candidate.repository) {
        return Reason::Paused;
    }
    if state.ignored_work.contains(&candidate.work_id) {
        return Reason::Ignored;
    }
    if state.handled_events.contains(&candidate.id) {
        return Reason::Handled;
    }
    if state.reservations.values().any(|reservation| {
        reservation.work_id == candidate.work_id
            && (candidate.kind == CandidateKind::Issue
                || reservation.delivery == ReservationDelivery::Starting
                    && !candidate.resume_authorized)
    }) {
        return Reason::Reserved;
    }
    if state
        .cooldowns
        .get(&candidate.work_id)
        .is_some_and(|until| until > now)
    {
        return Reason::Cooldown;
    }
    if state
        .retry_after
        .get(&candidate.work_id)
        .is_some_and(|until| until > now)
    {
        return Reason::Retry;
    }
    if candidate.kind == CandidateKind::Cleanup {
        return Reason::Selected;
    }
    if let Some(reason) = guard_reason(snapshot, gate) {
        return reason;
    }
    if capacity.manual_overflow {
        return Reason::ManualOverflow;
    }
    let owns_slot = candidate.kind != CandidateKind::Issue
        && capacity
            .per_work
            .get(&candidate.work_id)
            .copied()
            .unwrap_or_default()
            > 0;
    if !owns_slot && capacity.active >= policy.caps.active_agents {
        return Reason::ActiveCapacity;
    }
    if !owns_slot
        && capacity
            .per_repo
            .get(&candidate.repository)
            .copied()
            .unwrap_or_default()
            >= repo_cap(policy, &candidate.repository)
    {
        return Reason::RepositoryCapacity;
    }
    if !capacity.tasks.contains(&candidate.work_id)
        && capacity.tasks.len() >= policy.caps.open_tasks
    {
        return Reason::OpenTaskCapacity;
    }
    if candidate.kind == CandidateKind::Issue && capacity.starts >= policy.caps.new_starts_per_pass
    {
        return Reason::PassCapacity;
    }
    Reason::Selected
}

fn guard_reason(snapshot: &PlanSnapshot, gate: &WakeupGate) -> Option<Reason> {
    match snapshot.quota_used_percent {
        Some(used) if used.is_finite() && (0.0..85.0).contains(&used) => {}
        Some(used) if used.is_finite() && (85.0..=100.0).contains(&used) => {
            return Some(Reason::QuotaExceeded);
        }
        _ => return Some(Reason::QuotaUnknown),
    }
    if let WakeupGate::Defer(deferral) = gate {
        return Some(match deferral.reason {
            crate::run::WakeupBlockReason::OutsideWindow => Reason::OutsideWindow,
            crate::run::WakeupBlockReason::Debounce => Reason::Debounce,
            crate::run::WakeupBlockReason::HourlyCap => Reason::HourlyCap,
        });
    }
    None
}
