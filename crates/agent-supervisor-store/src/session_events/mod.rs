mod claude_hook;
mod spool;

pub use claude_hook::{
    ClaudeHookContext, HookParseOutcome, MAX_HOOK_INPUT_BYTES, parse_claude_hook_bytes,
    parse_local_record_bytes,
};
pub use spool::{
    MAX_SPOOL_FILES_PER_PASS, SESSION_EVENTS_DIR_NAME, SpoolContent, SpoolEntry, SpoolWriteOutcome,
    acknowledge_spool, read_spool, write_record,
};

use std::{collections::BTreeMap, num::NonZeroU32};

use serde::{Deserialize, Serialize};

use agent_supervisor_domain::{
    AgentStatus, HerdrId, NativeEventId, ReportedTokenUsage, SafeErrorClass, SessionEventKind,
    SessionEventSource, SessionId, Timestamp, elapsed_seconds,
};

use crate::store::StoreError;

pub const DEFAULT_MAX_RETAINED_EVENTS: usize = 256;
pub const MAX_ALLOWED_RETAINED_EVENTS: usize = 4096;
pub const DEFAULT_MAX_SEEN_IDS: usize = 1024;
pub const MAX_ALLOWED_SEEN_IDS: usize = 16_384;
pub const DEFAULT_MAX_SESSIONS: usize = 64;
pub const MAX_ALLOWED_SESSIONS: usize = 512;
pub const DEFAULT_MAX_AGE_SECS: u64 = 7 * 24 * 60 * 60;
pub const MAX_ALLOWED_AGE_SECS: u64 = 30 * 24 * 60 * 60;

const fn default_enabled() -> bool {
    true
}

const fn default_max_retained_events() -> usize {
    DEFAULT_MAX_RETAINED_EVENTS
}

const fn default_max_seen_ids() -> usize {
    DEFAULT_MAX_SEEN_IDS
}

const fn default_max_sessions() -> usize {
    DEFAULT_MAX_SESSIONS
}

const fn default_max_age_secs() -> u64 {
    DEFAULT_MAX_AGE_SECS
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionEventConfig {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_max_retained_events")]
    pub max_retained_events: usize,
    #[serde(default = "default_max_seen_ids")]
    pub max_seen_ids: usize,
    #[serde(default = "default_max_sessions")]
    pub max_sessions: usize,
    #[serde(default = "default_max_age_secs")]
    pub max_age_secs: u64,
}

impl Default for SessionEventConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_retained_events: DEFAULT_MAX_RETAINED_EVENTS,
            max_seen_ids: DEFAULT_MAX_SEEN_IDS,
            max_sessions: DEFAULT_MAX_SESSIONS,
            max_age_secs: DEFAULT_MAX_AGE_SECS,
        }
    }
}

impl SessionEventConfig {
    /// Validates bounded retention limits for native session events.
    ///
    /// # Errors
    /// Returns [`StoreError::InvalidField`] if any retention limit is zero, exceeds its ceiling,
    /// or `max_seen_ids < max_retained_events`.
    pub const fn validate(self) -> Result<(), StoreError> {
        if self.max_retained_events == 0 || self.max_retained_events > MAX_ALLOWED_RETAINED_EVENTS {
            return Err(StoreError::InvalidField {
                field: "session_events.max_retained_events",
                reason: "must be between 1 and 4096",
            });
        }
        if self.max_seen_ids == 0 || self.max_seen_ids > MAX_ALLOWED_SEEN_IDS {
            return Err(StoreError::InvalidField {
                field: "session_events.max_seen_ids",
                reason: "must be between 1 and 16384",
            });
        }
        if self.max_seen_ids < self.max_retained_events {
            return Err(StoreError::InvalidField {
                field: "session_events.max_seen_ids",
                reason: "must be >= max_retained_events",
            });
        }
        if self.max_sessions == 0 || self.max_sessions > MAX_ALLOWED_SESSIONS {
            return Err(StoreError::InvalidField {
                field: "session_events.max_sessions",
                reason: "must be between 1 and 512",
            });
        }
        if self.max_age_secs == 0 || self.max_age_secs > MAX_ALLOWED_AGE_SECS {
            return Err(StoreError::InvalidField {
                field: "session_events.max_age_secs",
                reason: "must be between 1 and 2592000 seconds",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconciliationStatus {
    Corroborated,
    Observed,
    AwaitingAuthoritativeConfirmation,
    SupersededByAuthoritative,
    UnmatchedSession,
}

impl ReconciliationStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Corroborated => "corroborated",
            Self::Observed => "observed",
            Self::AwaitingAuthoritativeConfirmation => "awaiting_authoritative_confirmation",
            Self::SupersededByAuthoritative => "superseded_by_authoritative",
            Self::UnmatchedSession => "unmatched_session",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionEventCounters {
    pub accepted: u64,
    pub duplicate: u64,
    pub late: u64,
    pub stale_attempt: u64,
    pub malformed: u64,
    pub evicted: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredSessionEvent {
    pub event_id: NativeEventId,
    pub source: SessionEventSource,
    pub session: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<HerdrId>,
    pub attempt: NonZeroU32,
    pub timestamp: Timestamp,
    pub ingested_at: Timestamp,
    pub kind: SessionEventKind,
    pub error_class: SafeErrorClass,
    pub reconciliation: ReconciliationStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub herdr_status: Option<AgentStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<ReportedTokenUsage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionObservation {
    pub session: SessionId,
    pub source: SessionEventSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<HerdrId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_pool: Option<String>,
    pub current_attempt: NonZeroU32,
    pub last_event_id: NativeEventId,
    pub last_kind: SessionEventKind,
    pub last_error_class: SafeErrorClass,
    pub last_event_at: Timestamp,
    pub last_ingested_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub herdr_status: Option<AgentStatus>,
    pub reconciliation: ReconciliationStatus,
    pub stop_observed: bool,
    pub permission_wait_observed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authoritative_pr_present: Option<bool>,
    pub starts: u32,
    pub permission_waits: u32,
    pub tool_failures: u32,
    pub api_errors: u32,
    pub stops: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_token_usage: Option<ReportedTokenUsage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionEventState {
    pub seen_ids: BTreeMap<NativeEventId, Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_watermark: Option<Timestamp>,
    pub sessions: BTreeMap<SessionId, SessionObservation>,
    pub recent_events: Vec<StoredSessionEvent>,
    pub counters: SessionEventCounters,
}

impl SessionEventState {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            seen_ids: BTreeMap::new(),
            retention_watermark: None,
            sessions: BTreeMap::new(),
            recent_events: Vec::new(),
            counters: SessionEventCounters {
                accepted: 0,
                duplicate: 0,
                late: 0,
                stale_attempt: 0,
                malformed: 0,
                evicted: 0,
            },
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.seen_ids.is_empty()
            && self.retention_watermark.is_none()
            && self.sessions.is_empty()
            && self.recent_events.is_empty()
            && self.counters == SessionEventCounters::default()
    }

    /// Validates persisted session event invariants against machine state bounds.
    ///
    /// # Errors
    /// Returns [`StoreError::InvalidCombination`] if persisted entries violate schema invariants.
    pub fn validate(&self, updated_at: &Timestamp) -> Result<(), StoreError> {
        if self.recent_events.len() > MAX_ALLOWED_RETAINED_EVENTS
            || self.seen_ids.len() > MAX_ALLOWED_SEEN_IDS
            || self.sessions.len() > MAX_ALLOWED_SESSIONS
        {
            return Err(StoreError::InvalidCombination {
                reason: "persisted session event retention exceeds maximum bounds",
            });
        }
        for (key, observation) in &self.sessions {
            if key != &observation.session {
                return Err(StoreError::InvalidCombination {
                    reason: "session observation map key must match observation.session",
                });
            }
            if &observation.last_ingested_at > updated_at {
                return Err(StoreError::InvalidCombination {
                    reason: "session observation ingested_at cannot exceed machine state timestamp",
                });
            }
        }
        for event in &self.recent_events {
            if &event.ingested_at > updated_at {
                return Err(StoreError::InvalidCombination {
                    reason: "session event ingested_at cannot exceed machine state timestamp",
                });
            }
        }
        Ok(())
    }

    /// Applies age and count bounds, advancing `retention_watermark` whenever seen IDs are evicted
    /// so evicted events are treated as late on replay and cannot repeat actions.
    pub fn enforce_retention(&mut self, now: &Timestamp, config: SessionEventConfig) -> usize {
        let mut evicted: usize = 0;

        let expired_seen: Vec<(NativeEventId, Timestamp)> = self
            .seen_ids
            .iter()
            .filter(|(_, ts)| is_expired(ts, now, config.max_age_secs))
            .map(|(id, ts)| (id.clone(), ts.clone()))
            .collect();
        for (id, ts) in expired_seen {
            self.seen_ids.remove(&id);
            advance_watermark(&mut self.retention_watermark, ts);
            evicted = evicted.saturating_add(1);
        }

        if self.seen_ids.len() > config.max_seen_ids {
            let overflow = self.seen_ids.len() - config.max_seen_ids;
            let mut ordered: Vec<(Timestamp, NativeEventId)> = self
                .seen_ids
                .iter()
                .map(|(id, ts)| (ts.clone(), id.clone()))
                .collect();
            ordered.sort();
            for (ts, id) in ordered.into_iter().take(overflow) {
                self.seen_ids.remove(&id);
                advance_watermark(&mut self.retention_watermark, ts);
                evicted = evicted.saturating_add(1);
            }
        }

        let before_recent = self.recent_events.len();
        self.recent_events
            .retain(|event| !is_expired(&event.timestamp, now, config.max_age_secs));
        evicted = evicted.saturating_add(before_recent.saturating_sub(self.recent_events.len()));

        if self.recent_events.len() > config.max_retained_events {
            let drop_count = self.recent_events.len() - config.max_retained_events;
            self.recent_events.drain(0..drop_count);
            evicted = evicted.saturating_add(drop_count);
        }

        let expired_sessions: Vec<SessionId> = self
            .sessions
            .iter()
            .filter(|(_, obs)| is_expired(&obs.last_event_at, now, config.max_age_secs))
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired_sessions {
            self.sessions.remove(&id);
            evicted = evicted.saturating_add(1);
        }

        if self.sessions.len() > config.max_sessions {
            let overflow = self.sessions.len() - config.max_sessions;
            let mut ordered: Vec<(Timestamp, SessionId)> = self
                .sessions
                .iter()
                .map(|(id, obs)| (obs.last_event_at.clone(), id.clone()))
                .collect();
            ordered.sort();
            for (_, id) in ordered.into_iter().take(overflow) {
                self.sessions.remove(&id);
                evicted = evicted.saturating_add(1);
            }
        }

        self.counters.evicted = self
            .counters
            .evicted
            .saturating_add(u64::try_from(evicted).unwrap_or(u64::MAX));
        evicted
    }
}

fn is_expired(ts: &Timestamp, now: &Timestamp, max_age_secs: u64) -> bool {
    elapsed_seconds(ts, now).is_some_and(|age| age > max_age_secs)
}

fn advance_watermark(watermark: &mut Option<Timestamp>, candidate: Timestamp) {
    match watermark {
        Some(current) if *current >= candidate => {}
        _ => *watermark = Some(candidate),
    }
}
