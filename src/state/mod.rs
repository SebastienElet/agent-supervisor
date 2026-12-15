mod adapter;
mod entities;
mod error;
mod event_id;
mod primitives;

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
pub use primitives::{
    ActorId, AdapterId, CommitSha, CoordinatorId, ErrorCode, ExternalId, Forge, NonEmptyText,
    PullRequestKey, PullRequestNumber, RepositoryId, TicketKey, TicketState, Timestamp, Tracker,
};
