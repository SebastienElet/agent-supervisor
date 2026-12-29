use super::{Candidate, CandidateKind, Priority};
use agent_supervisor_domain::{ExternalId, Forge};
use serde::{Deserialize, Serialize};
use std::cmp::{Ordering, Reverse};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeRequest {
    pub forge: Forge,
    pub id: ExternalId,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StepTrigger {
    #[default]
    Automatic,
    IssueStart,
    PostMergeValidation,
    ReviewRequested {
        request: ForgeRequest,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Readiness {
    #[default]
    Ready,
    WaitingForCi,
    Blocked,
    DispatchBlocked,
    ReviewYielded,
    ReviewersIncomplete,
    ReviewOverlap,
    ReviewVerdictHuman,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StepScores {
    pub review: i64,
    pub ci_fix: i64,
    pub resume: i64,
    pub linear_ticket: i64,
    pub github_ticket: i64,
}

impl Default for StepScores {
    fn default() -> Self {
        Self {
            review: 100,
            ci_fix: 90,
            resume: 80,
            linear_ticket: 70,
            github_ticket: 60,
        }
    }
}

impl Candidate {
    #[must_use]
    pub const fn is_ticket_start(&self) -> bool {
        matches!(self.kind, CandidateKind::Issue | CandidateKind::LinearIssue)
    }

    const fn score(&self, scores: &StepScores) -> i64 {
        if let Some(score) = self.step_score {
            return score;
        }
        match self.kind {
            CandidateKind::Review => scores.review,
            CandidateKind::CiFix => scores.ci_fix,
            CandidateKind::Resume => scores.resume,
            CandidateKind::LinearIssue => scores.linear_ticket,
            CandidateKind::Issue => scores.github_ticket,
            CandidateKind::Cleanup => i64::MIN,
        }
    }
}

pub(crate) fn compare(a: &Candidate, b: &Candidate, scores: &StepScores) -> Ordering {
    let key = |candidate: &Candidate| {
        (
            candidate.human_request.is_none(),
            candidate.priority != Priority::P0,
            Reverse(candidate.score(scores)),
            candidate.priority,
        )
    };
    key(a)
        .cmp(&key(b))
        .then_with(|| a.queued_at.cmp(&b.queued_at))
        .then_with(|| a.id.cmp(&b.id))
}
