use serde::Deserialize;

use agent_supervisor_domain::{
    Dependency, DependencyResolution, ExternalId, PullRequestKey, PullRequestState,
    SchedulingMetadata, TicketKey,
};

use super::{
    LinearError,
    discovery::{Attachment, Collection},
    parser::{Connection, WorkflowState},
    query::DiscoveryConnection,
};

#[derive(Deserialize)]
pub(super) struct Relation {
    r#type: String,
    issue: Prerequisite,
}

#[derive(Deserialize)]
struct Prerequisite {
    id: ExternalId,
    identifier: TicketKey,
    state: WorkflowState,
    attachments: Connection<Attachment>,
}

pub(super) fn apply_issue_links(
    scheduling: &mut SchedulingMetadata,
    id: &ExternalId,
    state_name: Option<&str>,
    attachments: Option<Connection<Attachment>>,
    inverse_relations: Option<Connection<Relation>>,
    discovery: Option<&mut Collection<'_>>,
) -> Result<(), LinearError> {
    let Some(discovery) = discovery else {
        if let Some(relations) = inverse_relations {
            scheduling.dependencies = inline_dependencies(relations)?;
        }
        return Ok(());
    };
    if discovery.is_strict() && state_name.is_none_or(|name| name.trim().is_empty()) {
        return Err(LinearError::new("Linear workflow state name is missing"));
    }
    if discovery.is_strict() || attachments.is_some() {
        let requests = discovery.pull_requests(id, attachments)?;
        scheduling.unresolved_pull_requests = requests
            .iter()
            .filter(|(_, status)| status.is_none())
            .map(|(key, _)| key.clone())
            .collect();
        scheduling.linked_pull_requests = requests
            .into_iter()
            .filter(|(_, status)| *status == Some(PullRequestState::Open))
            .map(|(key, _)| key.to_string())
            .collect();
    }
    if discovery.is_strict() || inverse_relations.is_some() {
        scheduling.dependencies = dependencies(discovery, id, inverse_relations)?;
    }
    Ok(())
}

fn dependencies(
    discovery: &mut Collection<'_>,
    id: &ExternalId,
    relations: Option<Connection<Relation>>,
) -> Result<Vec<Dependency>, LinearError> {
    let relations = discovery.complete(id, DiscoveryConnection::Relations, relations)?;
    resolve_dependencies(relations, |issue_id, attachments| {
        discovery.pull_requests(issue_id, Some(attachments))
    })
}

fn inline_dependencies(relations: Connection<Relation>) -> Result<Vec<Dependency>, LinearError> {
    if relations.page_info.has_next_page {
        return Err(LinearError::new(
            "Linear inverseRelations pagination is incomplete",
        ));
    }
    resolve_dependencies(relations.nodes, |_issue_id, attachments| {
        if attachments.page_info.has_next_page {
            return Err(LinearError::new(
                "Linear attachments pagination is incomplete",
            ));
        }
        Ok(attachments
            .nodes
            .iter()
            .filter_map(Attachment::pull_request_inline_status)
            .collect())
    })
}

fn resolve_dependencies(
    relations: Vec<Relation>,
    mut resolve_pull_requests: impl FnMut(
        &ExternalId,
        Connection<Attachment>,
    ) -> Result<
        Vec<(PullRequestKey, Option<PullRequestState>)>,
        LinearError,
    >,
) -> Result<Vec<Dependency>, LinearError> {
    relations
        .into_iter()
        .filter(|relation| relation.r#type.eq_ignore_ascii_case("blocks"))
        .map(|relation| {
            let issue = relation.issue;
            let mut forge_lookup = false;
            let resolution = match issue.state.r#type.as_str() {
                "completed" => DependencyResolution::Completed,
                "canceled" | "duplicate" => DependencyResolution::NotPlanned,
                "triage" | "backlog" | "unstarted" | "started" => {
                    let requests = resolve_pull_requests(&issue.id, issue.attachments)?;
                    let has_open = requests
                        .iter()
                        .any(|(_, status)| *status == Some(PullRequestState::Open));
                    let merged = requests
                        .iter()
                        .any(|(_, status)| *status == Some(PullRequestState::Merged));
                    if requests.iter().any(|(_, status)| status.is_none()) {
                        DependencyResolution::Unknown
                    } else if merged && !has_open {
                        DependencyResolution::Completed
                    } else {
                        forge_lookup = !has_open;
                        DependencyResolution::Open
                    }
                }
                _ => DependencyResolution::Unknown,
            };
            Ok(Dependency {
                key: issue.identifier.to_string(),
                resolution,
                forge_lookup,
            })
        })
        .collect()
}
