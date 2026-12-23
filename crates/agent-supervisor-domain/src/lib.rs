mod adapter;
mod entities;
mod error;
mod event_id;
mod herdr;
mod primitives;
pub mod profile;
mod scheduling;

pub use adapter::{
    AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, PartialError,
    PartialErrorScope, SCHEMA_VERSION,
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
pub use scheduling::{Dependency, DependencyResolution, Priority, SchedulingMetadata};

mod degraded;
pub use degraded::{
    DegradedScopes, GRAPHQL_ISSUES_PARTIAL_CODE, GRAPHQL_ISSUES_TRUNCATED_CODE, find_ticket,
};
