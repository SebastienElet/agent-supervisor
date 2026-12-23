use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use agent_supervisor_domain::{
    CommitSha, NonEmptyText, PullRequest, PullRequestNumber, PullRequestState, RepositoryId,
};

use crate::store::DecisionId;

use super::{ClaimError, ClaimNumber};

const MARKER_PREFIX: &str = "agent-supervisor:decision=";
const CLAIM_INFIX: &str = ";claim=";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionMarker {
    decision_id: DecisionId,
    claim_number: ClaimNumber,
}

impl ActionMarker {
    #[must_use]
    pub const fn new(decision_id: DecisionId, claim_number: ClaimNumber) -> Self {
        Self {
            decision_id,
            claim_number,
        }
    }

    #[must_use]
    pub const fn decision_id(&self) -> &DecisionId {
        &self.decision_id
    }

    #[must_use]
    pub const fn claim_number(&self) -> ClaimNumber {
        self.claim_number
    }

    #[must_use]
    pub fn render_token(&self) -> String {
        format!(
            "{MARKER_PREFIX}{}{CLAIM_INFIX}{}",
            self.decision_id, self.claim_number
        )
    }

    #[must_use]
    pub fn render_comment_tag(&self) -> String {
        format!("<!-- {} -->", self.render_token())
    }

    #[must_use]
    pub fn append_to_comment(&self, body: &str) -> String {
        let tag = self.render_comment_tag();
        if Self::find_in_text(body).contains(self) {
            return body.to_owned();
        }
        let trimmed = body.trim_end();
        if trimmed.is_empty() {
            tag
        } else {
            format!("{trimmed}\n\n{tag}")
        }
    }

    /// Parses a standalone canonical marker token (`agent-supervisor:decision=<id>;claim=<n>`).
    ///
    /// # Errors
    /// Returns [`ClaimError::InvalidField`] if the token does not match the exact marker format.
    pub fn parse_token(raw: &str) -> Result<Self, ClaimError> {
        let rest = raw
            .strip_prefix(MARKER_PREFIX)
            .ok_or(ClaimError::InvalidField {
                field: "action_marker",
                reason: "must start with `agent-supervisor:decision=`",
            })?;
        let (decision_raw, claim_raw) =
            rest.split_once(CLAIM_INFIX)
                .ok_or(ClaimError::InvalidField {
                    field: "action_marker",
                    reason: "must contain `;claim=`",
                })?;
        let decision_id =
            DecisionId::parse(decision_raw).map_err(|_| ClaimError::InvalidField {
                field: "action_marker",
                reason: "contains invalid decision_id",
            })?;
        if claim_raw.is_empty() || !claim_raw.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ClaimError::InvalidField {
                field: "action_marker",
                reason: "claim number must be a base-10 positive integer",
            });
        }
        let claim_val = claim_raw
            .parse::<u64>()
            .map_err(|_| ClaimError::InvalidField {
                field: "action_marker",
                reason: "claim number overflows u64",
            })?;
        let claim_number = ClaimNumber::new(claim_val)?;
        Ok(Self {
            decision_id,
            claim_number,
        })
    }

    /// Extracts every valid canonical [`ActionMarker`] embedded in `text` (bare or inside an HTML
    /// comment tag).
    #[must_use]
    pub fn find_in_text(text: &str) -> Vec<Self> {
        let mut found = Vec::new();
        let mut search_from: usize = 0;

        while let Some(slice) = text.get(search_from..) {
            let Some(rel_idx) = slice.find(MARKER_PREFIX) else {
                break;
            };
            let start = search_from + rel_idx;
            let after_prefix = start + MARKER_PREFIX.len();
            search_from = after_prefix;

            let preceding_ok = text
                .get(..start)
                .and_then(|prefix| prefix.bytes().next_back())
                .is_none_or(|b| !is_identifier_byte(b));
            if !preceding_ok {
                continue;
            }

            let Some(tail) = text.get(after_prefix..) else {
                break;
            };
            let Some(claim_pos) = tail.find(CLAIM_INFIX) else {
                continue;
            };
            let Some(decision_raw) = tail.get(..claim_pos) else {
                continue;
            };
            let Some(after_claim) = tail.get(claim_pos + CLAIM_INFIX.len()..) else {
                continue;
            };

            let digit_len = after_claim.bytes().take_while(u8::is_ascii_digit).count();
            if digit_len == 0 {
                continue;
            }
            let trailing_ok = after_claim
                .as_bytes()
                .get(digit_len)
                .is_none_or(|&b| !is_identifier_byte(b));
            if !trailing_ok {
                continue;
            }
            let Some(claim_raw) = after_claim.get(..digit_len) else {
                continue;
            };
            let candidate = format!("{MARKER_PREFIX}{decision_raw}{CLAIM_INFIX}{claim_raw}");
            if let Ok(marker) = Self::parse_token(&candidate) {
                found.push(marker);
            }
        }

        found
    }

    #[must_use]
    pub fn matches_decision(&self, decision_id: &DecisionId) -> bool {
        &self.decision_id == decision_id
    }
}

const fn is_identifier_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

impl FromStr for ActionMarker {
    type Err = ClaimError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_token(s)
    }
}

impl fmt::Display for ActionMarker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render_token())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    #[must_use]
    pub const fn gh_flag(self) -> &'static str {
        match self {
            Self::Merge => "--merge",
            Self::Squash => "--squash",
            Self::Rebase => "--rebase",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkedPullRequestMerge {
    repository: RepositoryId,
    pull_request: PullRequestNumber,
    head_sha: CommitSha,
    method: Option<MergeMethod>,
    body: String,
    marker: ActionMarker,
}

impl MarkedPullRequestMerge {
    #[must_use]
    pub fn new(
        repository: RepositoryId,
        pull_request: PullRequestNumber,
        head_sha: CommitSha,
        method: Option<MergeMethod>,
        body: Option<&str>,
        marker: ActionMarker,
    ) -> Self {
        let marked_body = marker.append_to_comment(body.unwrap_or(""));
        Self {
            repository,
            pull_request,
            head_sha,
            method,
            body: marked_body,
            marker,
        }
    }

    #[must_use]
    pub const fn repository(&self) -> &RepositoryId {
        &self.repository
    }

    #[must_use]
    pub const fn pull_request(&self) -> PullRequestNumber {
        self.pull_request
    }

    #[must_use]
    pub const fn head_sha(&self) -> &CommitSha {
        &self.head_sha
    }

    #[must_use]
    pub const fn method(&self) -> Option<MergeMethod> {
        self.method
    }

    #[must_use]
    pub fn body(&self) -> &str {
        &self.body
    }

    #[must_use]
    pub const fn marker(&self) -> &ActionMarker {
        &self.marker
    }

    /// Builds the exact `gh` CLI argument list enforcing `--match-head-commit` and carrying the
    /// decision/claim marker in `--body`.
    #[must_use]
    pub fn gh_args(&self) -> Vec<String> {
        let mut args = vec![
            "pr".to_owned(),
            "merge".to_owned(),
            self.pull_request.to_string(),
            "--repo".to_owned(),
            self.repository.to_string(),
            "--match-head-commit".to_owned(),
            self.head_sha.to_string(),
        ];
        if let Some(method) = self.method {
            args.push(method.gh_flag().to_owned());
        }
        args.push("--body".to_owned());
        args.push(self.body.clone());
        args
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionTrace {
    MarkedWorkspace {
        workspace_id: NonEmptyText,
        marker: ActionMarker,
    },
    MarkedComment {
        location: NonEmptyText,
        comment_id: NonEmptyText,
        marker: ActionMarker,
    },
    MergedPullRequest {
        repository: RepositoryId,
        pull_request: PullRequestNumber,
        head_sha: Option<CommitSha>,
        marker: Option<ActionMarker>,
    },
}

impl ActionTrace {
    #[must_use]
    pub const fn marker(&self) -> Option<&ActionMarker> {
        match self {
            Self::MarkedWorkspace { marker, .. } | Self::MarkedComment { marker, .. } => {
                Some(marker)
            }
            Self::MergedPullRequest { marker, .. } => marker.as_ref(),
        }
    }

    #[must_use]
    pub fn detect_workspace(
        workspace_id: NonEmptyText,
        label_or_metadata: &str,
        decision_id: &DecisionId,
    ) -> Option<Self> {
        ActionMarker::find_in_text(label_or_metadata)
            .into_iter()
            .find(|marker| marker.matches_decision(decision_id))
            .map(|marker| Self::MarkedWorkspace {
                workspace_id,
                marker,
            })
    }

    #[must_use]
    pub fn detect_comment(
        location: NonEmptyText,
        comment_id: NonEmptyText,
        body: &str,
        decision_id: &DecisionId,
    ) -> Option<Self> {
        ActionMarker::find_in_text(body)
            .into_iter()
            .find(|marker| marker.matches_decision(decision_id))
            .map(|marker| Self::MarkedComment {
                location,
                comment_id,
                marker,
            })
    }

    #[must_use]
    pub fn detect_merged_pr(
        pr: &PullRequest,
        expected_head_sha: Option<&CommitSha>,
        marker: Option<ActionMarker>,
    ) -> Option<Self> {
        if pr.state() != PullRequestState::Merged {
            return None;
        }
        if let Some(expected) = expected_head_sha
            && pr.head_sha() != expected
        {
            return None;
        }
        Some(Self::MergedPullRequest {
            repository: pr.repository().clone(),
            pull_request: pr.number(),
            head_sha: Some(pr.head_sha().clone()),
            marker,
        })
    }

    /// Formats a single-line human-readable audit note suitable for `HandledRecord::summary`.
    ///
    /// # Errors
    /// Returns [`ClaimError::InvalidField`] if the formatted note fails [`NonEmptyText`] validation.
    pub fn summary_note(&self) -> Result<NonEmptyText, ClaimError> {
        let raw = match self {
            Self::MarkedWorkspace {
                workspace_id,
                marker,
            } => format!(
                "recovered from marked workspace `{workspace_id}` (claim #{})",
                marker.claim_number()
            ),
            Self::MarkedComment {
                location,
                comment_id,
                marker,
            } => format!(
                "recovered from marked comment `{comment_id}` on `{location}` (claim #{})",
                marker.claim_number()
            ),
            Self::MergedPullRequest {
                repository,
                pull_request,
                marker,
                ..
            } => marker.as_ref().map_or_else(
                || format!("recovered from merged PR `{repository}#{pull_request}`"),
                |m| {
                    format!(
                        "recovered from merged PR `{repository}#{pull_request}` (claim #{})",
                        m.claim_number()
                    )
                },
            ),
        };
        NonEmptyText::parse(raw).map_err(|_| ClaimError::InvalidField {
            field: "trace_summary",
            reason: "generated trace summary is not valid single-line text",
        })
    }
}
