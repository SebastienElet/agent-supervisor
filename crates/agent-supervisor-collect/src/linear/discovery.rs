use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{
    ExternalId, Forge, PullRequestKey, PullRequestNumber, PullRequestState, RepositoryId, Timestamp,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;

use super::{
    LinearConfig, LinearError, LinearRequest, LinearTransport,
    limits::{PassBudget, check_status},
    parser::{Connection, graphql_error},
    query::DiscoveryConnection,
};

const MAX_CONTINUATIONS: usize = 200;
const MAX_FORGE_READS: usize = 100;

#[derive(Deserialize)]
pub(super) struct Attachment {
    url: String,
    metadata: Value,
}

impl Attachment {
    pub(super) fn pull_request_inline_status(
        &self,
    ) -> Option<(PullRequestKey, Option<PullRequestState>)> {
        let key = attachment_key(&self.url)?;
        let status = self
            .metadata
            .get("status")
            .and_then(Value::as_str)
            .and_then(parse_pr_state);
        Some((key, status))
    }
}

pub(super) struct Collection<'a> {
    pub(super) budget: PassBudget,
    config: &'a LinearConfig,
    now: &'a Timestamp,
    transport: &'a dyn LinearTransport,
    statuses: BTreeMap<PullRequestKey, Option<PullRequestState>>,
    remaining_continuations: usize,
}

impl<'a> Collection<'a> {
    pub(super) fn new(
        config: &'a LinearConfig,
        now: &'a Timestamp,
        transport: &'a dyn LinearTransport,
    ) -> Result<Self, LinearError> {
        Ok(Self {
            budget: PassBudget::new(now)?,
            config,
            now,
            transport,
            statuses: BTreeMap::new(),
            remaining_continuations: MAX_CONTINUATIONS,
        })
    }

    pub(super) const fn is_strict(&self) -> bool {
        self.config.discovers()
    }

    pub(super) fn read(&mut self, request: &LinearRequest) -> Result<Option<Value>, LinearError> {
        if self.budget.rate_limited() {
            return Ok(None);
        }
        let response = self.transport.execute(request)?;
        check_status(&response)?;
        if response.status_code == 429 {
            let _ = self.budget.record(&response, self.now, true)?;
            return Ok(None);
        }
        let raw = serde_json::from_str(&response.body)?;
        let limited = graphql_error(&raw)? == Some("rate_limit_low");
        if self.budget.record(&response, self.now, limited)? {
            return Ok(None);
        }
        Ok(Some(raw))
    }

    pub(super) fn complete<T: DeserializeOwned>(
        &mut self,
        id: &ExternalId,
        field: DiscoveryConnection,
        first: Option<Connection<T>>,
    ) -> Result<Vec<T>, LinearError> {
        let invalid =
            || LinearError::new(format!("Linear {} pagination is incomplete", field.field()));
        let mut page = first.ok_or_else(invalid)?;
        let mut nodes = Vec::new();
        let mut seen = BTreeSet::new();
        loop {
            nodes.extend(page.nodes);
            if !page.page_info.has_next_page {
                return Ok(nodes);
            }
            let cursor = page
                .page_info
                .end_cursor
                .filter(|cursor| !cursor.trim().is_empty())
                .ok_or_else(invalid)?;
            if self.remaining_continuations == 0 || !seen.insert(cursor.clone()) {
                return Err(invalid());
            }
            self.remaining_continuations -= 1;
            let response = self
                .read(&self.config.continuation(field, id, &cursor))?
                .ok_or_else(invalid)?;
            if graphql_error(&response)?.is_some() {
                return Err(invalid());
            }
            let next = response
                .get("data")
                .and_then(|data| data.get("issue"))
                .and_then(|issue| issue.get(field.field()))
                .ok_or_else(invalid)?;
            page = serde_json::from_value(next.clone())?;
        }
    }

    pub(super) fn pull_requests(
        &mut self,
        id: &ExternalId,
        attachments: Option<Connection<Attachment>>,
    ) -> Result<Vec<(PullRequestKey, Option<PullRequestState>)>, LinearError> {
        let attachments = self.complete(id, DiscoveryConnection::Attachments, attachments)?;
        Ok(attachments
            .into_iter()
            .filter_map(|attachment| {
                let key = attachment_key(&attachment.url)?;
                let status = attachment
                    .metadata
                    .get("status")
                    .and_then(Value::as_str)
                    .and_then(parse_pr_state)
                    .or_else(|| self.resolve_status(&key));
                Some((key, status))
            })
            .collect())
    }

    fn resolve_status(&mut self, key: &PullRequestKey) -> Option<PullRequestState> {
        if let Some(state) = self.statuses.get(key) {
            return *state;
        }
        if self.budget.rate_limited() || self.statuses.len() >= MAX_FORGE_READS {
            return None;
        }
        let state = self.transport.pull_request_state(key);
        self.statuses.insert(key.clone(), state);
        state
    }
}

fn attachment_key(url: &str) -> Option<PullRequestKey> {
    let url = url.split(['?', '#']).next()?.trim_end_matches('/');
    let (forge, path, separator) = if let Some(path) = url.strip_prefix("https://github.com/") {
        (Forge::Github, path, "/pull/")
    } else {
        (
            Forge::Bitbucket,
            url.strip_prefix("https://bitbucket.org/")?,
            "/pull-requests/",
        )
    };
    let (repo, number) = path.split_once(separator)?;
    let (owner, slug) = repo.split_once('/')?;
    if owner.starts_with('-') || slug.contains('/') {
        return None;
    }
    let repo = RepositoryId::parse(repo).ok()?;
    let number = PullRequestNumber::new(number.parse().ok()?).ok()?;
    Some(PullRequestKey::new(forge, repo, number))
}

pub(super) fn parse_pr_state(state: &str) -> Option<PullRequestState> {
    match state.to_ascii_lowercase().as_str() {
        "open" | "draft" => Some(PullRequestState::Open),
        "closed" | "declined" | "superseded" => Some(PullRequestState::Closed),
        "merged" => Some(PullRequestState::Merged),
        _ => None,
    }
}
