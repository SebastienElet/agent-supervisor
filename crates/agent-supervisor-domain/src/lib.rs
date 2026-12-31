mod adapter;
mod build_id;
mod entities;
mod error;
mod event_id;
mod herdr;
pub mod lifecycle;
pub mod naming;
mod primitives;
pub mod profile;
mod provider_pool;
mod scheduling;
mod session_event;
mod sha256;
mod usage;

pub use adapter::{
    AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, POLL_INTERVAL_CODE,
    PartialError, PartialErrorScope, SCHEMA_VERSION,
};
pub use build_id::{BuildIdentity, CLI_VERSION, PACKAGE_VERSION, build_id_label, current_build};
pub use entities::{
    CiConclusion, CiRun, CiStatus, Comment, CommentThread, PullRequest, PullRequestInput,
    PullRequestState, PullRequestTask, Review, ReviewDecision, ReviewerAssignment, TaskState,
    ThreadStatus, Ticket, TicketInput,
};
pub use error::ValidationError;
pub use event_id::{EventId, EventSubject};
pub use herdr::{AgentStatus, CORE_HERDR_ID_PREFIX, HerdrId, HerdrRuntime};
pub use primitives::{
    ActorId, AdapterId, Agent, CommitSha, CoordinatorId, ErrorCode, ExternalId, Forge,
    NonEmptyText, Permission, PullRequestKey, PullRequestNumber, RepositoryId, TicketKey,
    TicketState, Timestamp, Tracker, UtcInstant, add_duration, civil_from_days, days_from_civil,
    elapsed_seconds, now_utc_timestamp, timestamp_from_unix, timestamp_from_unix_secs,
    timestamp_to_unix, validate_lowercase_token,
};
pub use provider_pool::{
    CircuitStatus, ProviderCircuit, ProviderPoolPolicy, ProviderPoolQuota, validate_pool_policy,
};
pub use scheduling::{
    Dependency, DependencyResolution, ForgePullRequestEvidence, Priority, SchedulingMetadata,
    branch_matches_github_issue, mentions_ticket_key, pr_matches_github_issue,
};
pub use session_event::{SafeErrorClass, SessionId};
pub use sha256::sha256;
pub use usage::{GrokBotUsageProbe, GrokBotUsageReading};

mod degraded;
pub use degraded::{
    BITBUCKET_BUDGET_EXHAUSTED_CODE, BITBUCKET_DISCUSSION_PARTIAL, BITBUCKET_STEPS_PARTIAL,
    DegradedScopes, GRAPHQL_ISSUES_PARTIAL_CODE, GRAPHQL_ISSUES_TRUNCATED_CODE,
    PR_HEAD_CHANGED_CODE, find_ticket, is_bitbucket_pr_detail_error, is_deferred_read_code,
    is_non_error_partial_code,
};
