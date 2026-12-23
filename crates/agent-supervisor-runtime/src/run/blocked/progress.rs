use super::fmt;
use agent_supervisor_domain::{
    CiConclusion, CiStatus, CommitSha, EventId, ExternalId, Forge, PullRequest, PullRequestKey,
    PullRequestNumber, RepositoryId, ReviewDecision, Timestamp, ValidationError,
};
use agent_supervisor_process::herdr::{AgentSnapshot, AgentStatus, HerdrId};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum WorkKey {
    PullRequest(PullRequestKey),
    HerdrAgent(HerdrId),
}

impl fmt::Display for WorkKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PullRequest(pr) => write!(f, "pr:{pr}"),
            Self::HerdrAgent(terminal_id) => write!(f, "herdr:{terminal_id}"),
        }
    }
}

impl FromStr for WorkKey {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Some(rest) = s.strip_prefix("pr:") {
            let (forge_raw, repo_and_num) =
                rest.split_once(':').ok_or(ValidationError::InvalidField {
                    field: "work_key",
                    reason: "pull request work key requires `pr:<forge>:<repo>#<number>`",
                })?;
            let (repo_raw, num_raw) =
                repo_and_num
                    .split_once('#')
                    .ok_or(ValidationError::InvalidField {
                        field: "work_key",
                        reason: "pull request work key requires `#<number>`",
                    })?;
            if num_raw.is_empty()
                || num_raw.starts_with('0')
                || !num_raw.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(ValidationError::InvalidField {
                    field: "work_key",
                    reason: "pull request number must be a canonical positive integer",
                });
            }
            let num: u64 = num_raw.parse().map_err(|_| ValidationError::InvalidField {
                field: "work_key",
                reason: "pull request number overflows u64",
            })?;
            let key = PullRequestKey::new(
                forge_raw.parse::<Forge>()?,
                RepositoryId::parse(repo_raw)?,
                PullRequestNumber::new(num)?,
            );
            return Ok(Self::PullRequest(key));
        }
        if let Some(terminal_raw) = s.strip_prefix("herdr:") {
            return Ok(Self::HerdrAgent(HerdrId::parse(terminal_raw)?));
        }
        Err(ValidationError::InvalidField {
            field: "work_key",
            reason: "work key must start with `pr:` or `herdr:`",
        })
    }
}

impl TryFrom<String> for WorkKey {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<WorkKey> for String {
    fn from(value: WorkKey) -> Self {
        value.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HerdrProgress {
    pub status: AgentStatus,
    pub state_change_seq: u64,
    pub completion_seq: Option<u64>,
}

impl HerdrProgress {
    #[must_use]
    pub const fn from_agent(agent: &AgentSnapshot) -> Self {
        Self {
            status: agent.status(),
            state_change_seq: agent.state_change_seq(),
            completion_seq: agent.completion_seq(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CiProgress {
    pub id: ExternalId,
    pub attempt: NonZeroU32,
    pub status: CiStatus,
    pub conclusion: Option<CiConclusion>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewProgress {
    pub id: ExternalId,
    pub decision: ReviewDecision,
    pub submitted_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrProgress {
    pub head_sha: CommitSha,
    pub ci: Vec<CiProgress>,
    pub reviews: Vec<ReviewProgress>,
}

impl PrProgress {
    #[must_use]
    pub fn from_pull_request(pr: &PullRequest) -> Self {
        let mut ci: Vec<CiProgress> = pr
            .ci_runs()
            .iter()
            .map(|run| CiProgress {
                id: run.id().clone(),
                attempt: run.attempt(),
                status: run.status(),
                conclusion: run.conclusion(),
            })
            .collect();
        ci.sort();

        let mut reviews: Vec<ReviewProgress> = pr
            .reviews()
            .iter()
            .map(|rev| ReviewProgress {
                id: rev.id().clone(),
                decision: rev.decision(),
                submitted_at: rev.submitted_at().cloned(),
            })
            .collect();
        reviews.sort();

        Self {
            head_sha: pr.head_sha().clone(),
            ci,
            reviews,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgressSnapshot {
    pub herdr: Option<HerdrProgress>,
    pub pr: Option<PrProgress>,
}

impl ProgressSnapshot {
    pub(super) fn reported_blocked(&self) -> bool {
        self.herdr
            .as_ref()
            .is_some_and(|agent| agent.status == AgentStatus::Blocked)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkObservation {
    pub key: WorkKey,
    pub progress: ProgressSnapshot,
    pub anchor_events: Vec<EventId>,
}

impl WorkObservation {
    #[must_use]
    pub fn from_pull_request(pr: &PullRequest) -> Self {
        Self {
            key: WorkKey::PullRequest(pr.key()),
            progress: ProgressSnapshot {
                herdr: None,
                pr: Some(PrProgress::from_pull_request(pr)),
            },
            anchor_events: vec![pr.head_event_id()],
        }
    }

    #[must_use]
    pub fn from_herdr_agent(agent: &AgentSnapshot) -> Self {
        Self {
            key: WorkKey::HerdrAgent(agent.terminal_id().clone()),
            progress: ProgressSnapshot {
                herdr: Some(HerdrProgress::from_agent(agent)),
                pr: None,
            },
            anchor_events: vec![EventId::Herdr {
                terminal_id: agent.terminal_id().clone(),
                status: agent.status(),
                state_change_seq: agent.state_change_seq(),
            }],
        }
    }

    #[must_use]
    pub fn from_pull_request_and_agent(pr: &PullRequest, agent: &AgentSnapshot) -> Self {
        let mut anchor_events = vec![
            pr.head_event_id(),
            EventId::Herdr {
                terminal_id: agent.terminal_id().clone(),
                status: agent.status(),
                state_change_seq: agent.state_change_seq(),
            },
        ];
        anchor_events.sort();
        anchor_events.dedup();
        Self {
            key: WorkKey::PullRequest(pr.key()),
            progress: ProgressSnapshot {
                herdr: Some(HerdrProgress::from_agent(agent)),
                pr: Some(PrProgress::from_pull_request(pr)),
            },
            anchor_events,
        }
    }
}
