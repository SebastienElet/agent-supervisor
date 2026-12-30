use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{AdapterId, AdapterResult, Forge, PullRequestState};
use agent_supervisor_process::{git::SquashMergeEvidence, herdr::AgentSnapshot};
use agent_supervisor_store::{
    cleanup::{CloseRequest, SessionCleanup},
    store::{DecisionId, MachineState},
};

use super::{
    CleanupInputs, CleanupPorts,
    decisions::{CompletionDecisions, PublicationResolution},
    publication::forge_actor,
    workspace::PresentCheckout,
};

pub(super) fn publication(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    record: &SessionCleanup,
    agent: &AgentSnapshot,
    ignored: &BTreeSet<String>,
    checkout: PresentCheckout<'_>,
) -> Result<(CloseRequest, Vec<DecisionId>), String> {
    let launch = record
        .launch
        .as_ref()
        .filter(|launch| launch.forge == Forge::Bitbucket)
        .ok_or("unpushed_commits")?;
    let mut matching = BTreeMap::new();
    for pr in inputs
        .adapters
        .iter()
        .flat_map(AdapterResult::pull_requests)
        .chain(
            state
                .adapter_memory(AdapterId::Bitbucket)
                .into_iter()
                .flat_map(|memory| &memory.merged_pull_requests),
        )
        .filter(|pr| {
            pr.forge() == launch.forge
                && pr.state() == PullRequestState::Merged
                && pr.repository() == &launch.repository
                && pr
                    .source_branch()
                    .is_some_and(|branch| branch.as_str() == checkout.branch)
        })
    {
        matching.entry(pr.number()).or_insert(pr);
    }
    if matching.len() > 1 {
        return Err("squash_merge_ambiguous".to_owned());
    }
    let pr = matching.into_values().next().ok_or("unpushed_commits")?;
    let destination = pr
        .destination_branch()
        .ok_or("squash_destination_unverified")?;
    let key = pr.key();
    let keys = BTreeSet::from([key.to_string(), format!("pr:{key}")]);
    let decisions = CompletionDecisions::new(
        state,
        record,
        &record.work_id,
        agent.terminal_id().as_str(),
        agent.completion_seq(),
    );
    decisions.check_exclusions(&keys, ignored)?;
    let actor = forge_actor(inputs, ports.github, launch.forge)?;
    if !pr.author().as_str().eq_ignore_ascii_case(&actor) {
        return Err("pull_request_owned_by_someone_else".to_owned());
    }
    let merge_hash = inputs
        .sources
        .iter()
        .find(|source| source.adapter_id() == AdapterId::Bitbucket)
        .and_then(|source| source.cleanup_squash_commit(pr))
        .ok_or("squash_merge_unverified")?;
    ports.git.verify_squash_publication(
        checkout.path,
        checkout.head,
        SquashMergeEvidence {
            destination: destination.as_str(),
            merge_hash: &merge_hash,
            source_head: pr.head_sha(),
        },
    )?;
    let superseded = decisions.check(
        &keys,
        &PublicationResolution {
            publication_verified: true,
            work_terminal: true,
            review_verdict_published: false,
            review_event: None,
            merged_pr: Some(&key),
        },
    )?;
    Ok((
        CloseRequest {
            reason: "pull_request_merged".to_owned(),
            merged_pull_request: Some(key),
        },
        superseded,
    ))
}
