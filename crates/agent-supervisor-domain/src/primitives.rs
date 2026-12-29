#[macro_use]
mod string_newtype;
mod clock;
pub use clock::{
    add_duration, civil_from_days, days_from_civil, elapsed_seconds, now_utc_timestamp,
    now_utc_timestamp_precise, timestamp_from_unix, timestamp_from_unix_secs, timestamp_to_unix,
};
mod identifiers;
pub use identifiers::{ActorId, ExternalId, TicketKey};
mod repo_identifiers;
pub use repo_identifiers::{CommitSha, PullRequestNumber, RepositoryId};
mod text;
pub use text::{CoordinatorId, ErrorCode, NonEmptyText, TicketState, validate_lowercase_token};
mod timestamp;
pub use timestamp::{Timestamp, UtcInstant};

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use super::ValidationError;

const MAX_EXTERNAL_ID_BYTES: usize = 255;
const MAX_REPOSITORY_BYTES: usize = 255;
const MAX_ACTOR_ID_BYTES: usize = 128;
const MAX_TICKET_KEY_BYTES: usize = 255;
const MAX_TOKEN_BYTES: usize = 64;
const MAX_COORDINATOR_BYTES: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Agent {
    Codex,
    Agy,
    Grok,
    None,
}

impl Agent {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Grok => "grok",
            Self::None => "none",
        }
    }
}

impl fmt::Display for Agent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Publish,
    Approve,
    Merge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Forge {
    Github,
    Bitbucket,
    Gitlab,
}

impl Forge {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Bitbucket => "bitbucket",
            Self::Gitlab => "gitlab",
        }
    }
}

impl fmt::Display for Forge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Forge {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "github" => Ok(Self::Github),
            "bitbucket" => Ok(Self::Bitbucket),
            "gitlab" => Ok(Self::Gitlab),
            _ => Err(ValidationError::InvalidField {
                field: "forge",
                reason: "must be one of github, bitbucket, gitlab",
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tracker {
    GithubIssues,
    Linear,
    GitlabIssues,
}

impl Tracker {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GithubIssues => "github_issues",
            Self::Linear => "linear",
            Self::GitlabIssues => "gitlab_issues",
        }
    }
}

impl fmt::Display for Tracker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Tracker {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "github_issues" => Ok(Self::GithubIssues),
            "linear" => Ok(Self::Linear),
            "gitlab_issues" => Ok(Self::GitlabIssues),
            _ => Err(ValidationError::InvalidField {
                field: "tracker",
                reason: "must be one of github_issues, linear, gitlab_issues",
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterId {
    Github,
    Bitbucket,
    Gitlab,
    Linear,
}

impl AdapterId {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Bitbucket => "bitbucket",
            Self::Gitlab => "gitlab",
            Self::Linear => "linear",
        }
    }

    #[must_use]
    pub const fn supports_forge(self, forge: Forge) -> bool {
        matches!(
            (self, forge),
            (Self::Github, Forge::Github)
                | (Self::Bitbucket, Forge::Bitbucket)
                | (Self::Gitlab, Forge::Gitlab)
        )
    }

    #[must_use]
    pub const fn supports_tracker(self, tracker: Tracker) -> bool {
        matches!(
            (self, tracker),
            (Self::Github, Tracker::GithubIssues)
                | (Self::Linear, Tracker::Linear)
                | (Self::Gitlab, Tracker::GitlabIssues)
        )
    }
}

impl fmt::Display for AdapterId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PullRequestKey {
    forge: Forge,
    repository: RepositoryId,
    number: PullRequestNumber,
}

impl PullRequestKey {
    #[must_use]
    pub const fn new(forge: Forge, repository: RepositoryId, number: PullRequestNumber) -> Self {
        Self {
            forge,
            repository,
            number,
        }
    }

    #[must_use]
    pub const fn forge(&self) -> Forge {
        self.forge
    }

    #[must_use]
    pub const fn repository(&self) -> &RepositoryId {
        &self.repository
    }

    #[must_use]
    pub const fn number(&self) -> PullRequestNumber {
        self.number
    }
}

impl fmt::Display for PullRequestKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}#{}", self.forge, self.repository, self.number)
    }
}
