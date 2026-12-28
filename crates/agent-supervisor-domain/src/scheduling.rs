use serde::{Deserialize, Serialize};

use crate::Timestamp;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyResolution {
    Open,
    Completed,
    NotPlanned,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dependency {
    pub key: String,
    pub resolution: DependencyResolution,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forge_lookup: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForgePullRequestEvidence {
    Open,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SchedulingMetadata {
    pub author: Option<String>,
    pub assignees: Vec<String>,
    pub labels: Vec<String>,
    pub created_at: Option<Timestamp>,
    pub priority: Priority,
    pub dependencies: Vec<Dependency>,
    pub linked_pull_requests: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_pull_requests: Vec<crate::PullRequestKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge_pull_request: Option<ForgePullRequestEvidence>,
    #[serde(
        rename = "structured",
        skip_serializing,
        deserialize_with = "ignore_legacy_structure"
    )]
    #[doc(hidden)]
    pub legacy_structure: (),
    pub complete: bool,
}

fn ignore_legacy_structure<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<(), D::Error> {
    serde::de::IgnoredAny::deserialize(deserializer).map(|_| ())
}

#[must_use]
pub fn mentions_ticket_key(text: &str, key: &str) -> bool {
    let text = text.to_ascii_uppercase();
    let key = key.to_ascii_uppercase();
    text.match_indices(&key).any(|(start, token)| {
        let preceding = start
            .checked_sub(1)
            .and_then(|index| text.as_bytes().get(index));
        let following = text.as_bytes().get(start + token.len());
        preceding.is_none_or(|byte| !byte.is_ascii_alphanumeric() && !matches!(byte, b'-' | b'_'))
            && following.is_none_or(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_')
    })
}

#[must_use]
pub fn branch_matches_github_issue(branch: &str, key: &str) -> bool {
    key.rsplit_once('#').is_some_and(|(_, number)| {
        branch.starts_with(&format!("issue-{number}-"))
            || branch == format!("issue/{number}")
            || branch.starts_with(&format!("issue/{number}/"))
    })
}

#[must_use]
pub fn pr_matches_github_issue(pr: &crate::PullRequest, key: &str) -> bool {
    key.rsplit_once('#').is_some_and(|(_, number)| {
        let hash = format!("#{number}");
        mentions_ticket_key(pr.title().as_str(), &hash)
    }) || pr
        .source_branch()
        .is_some_and(|branch| branch_matches_github_issue(branch.as_str(), key))
}
