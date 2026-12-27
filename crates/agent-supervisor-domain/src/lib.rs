mod adapter;
mod build_id;
mod entities;
mod error;
mod event_id;
mod herdr;
mod primitives;
pub mod profile;
pub mod provider_pool;
mod scheduling;
mod session_event;
mod sha256;
mod usage;

pub use adapter::{
    AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, PartialError,
    PartialErrorScope, SCHEMA_VERSION,
};
pub use build_id::{
    BuildIdentity, CLI_VERSION, PACKAGE_VERSION, UNKNOWN_BUILD_ID, build_id_label, current_build,
    current_build_id, is_valid_build_id, normalize_build_id,
};
pub use entities::{
    CiConclusion, CiRun, CiStatus, Comment, CommentThread, PullRequest, PullRequestInput,
    PullRequestState, PullRequestTask, Review, ReviewDecision, TaskState, ThreadStatus, Ticket,
    TicketInput,
};
pub use error::ValidationError;
pub use event_id::EventId;
pub use herdr::{AgentStatus, HerdrId};
pub use primitives::{
    ActorId, AdapterId, Agent, CommitSha, CoordinatorId, ErrorCode, ExternalId, Forge,
    NonEmptyText, Permission, PullRequestKey, PullRequestNumber, RepositoryId, TicketKey,
    TicketState, Timestamp, Tracker, UtcInstant, add_duration, elapsed_seconds, now_utc_timestamp,
    now_utc_timestamp_precise, timestamp_from_unix, timestamp_from_unix_secs,
};
pub use provider_pool::{
    CircuitStatus, MAX_COOLDOWN_SECS, MEASURED_PROVIDER_POOLS, ProviderCircuit, ProviderPoolPolicy,
    ProviderPoolQuota, is_measured_provider_pool, is_provider_infrastructure_failure,
    validate_pool_policy,
};
pub use scheduling::{
    Dependency, DependencyResolution, ForgePullRequestEvidence, Priority, SchedulingMetadata,
    mentions_ticket_key,
};
pub use session_event::{
    MAX_SESSION_EVENT_BYTES, NativeEventId, SESSION_EVENT_SCHEMA_VERSION, SafeErrorClass,
    SessionEventKind, SessionEventRecord, SessionEventRecordInput, SessionEventSource, SessionId,
};
pub use sha256::sha256;
pub use usage::{GrokBotUsageProbe, GrokBotUsageReading, ReportedTokenUsage};

mod degraded;
pub use degraded::{
    BITBUCKET_DISCUSSION_PARTIAL, BITBUCKET_STEPS_PARTIAL, DegradedScopes,
    GRAPHQL_ISSUES_PARTIAL_CODE, GRAPHQL_ISSUES_TRUNCATED_CODE, POLL_INTERVAL_CODE, find_ticket,
    is_bitbucket_pr_detail_error, is_poll_interval_error,
};
