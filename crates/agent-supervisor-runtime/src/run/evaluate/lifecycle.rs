use super::{DegradedScopes, find_pr};
use agent_supervisor_domain::{AdapterId, AdapterResult, EventId, PullRequestState};
use agent_supervisor_store::store::DecisionRecord;
use std::collections::BTreeMap;

pub(in crate::run) fn closed_pr_reason(
    decision: &DecisionRecord,
    refreshed_adapter: AdapterId,
    degraded: &DegradedScopes,
    adapters: &BTreeMap<AdapterId, AdapterResult>,
) -> Option<String> {
    decision.event_ids().iter().find_map(|event| {
        let pr = match event {
            EventId::PullRequestHead { pr, .. }
            | EventId::CiRun { pr, .. }
            | EventId::Review { pr, .. }
            | EventId::Comment { pr, .. }
            | EventId::Task { pr, .. } => pr,
            EventId::Ticket { .. } | EventId::TicketComment { .. } | EventId::Herdr { .. } => {
                return None;
            }
        };
        if !refreshed_adapter.supports_forge(pr.forge()) || degraded.covers_pr(pr) {
            return None;
        }
        find_pr(adapters, pr)
            .is_none_or(|current| current.state() != PullRequestState::Open)
            .then(|| format!("pull request {pr} is no longer open"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::{ReevaluationOutcome, evaluate_pending_decision};
    use agent_supervisor_collect::github::{
        GithubRepo, RawGraphqlResponse, parse_graphql_response,
    };
    use agent_supervisor_domain::{NonEmptyText, Timestamp};
    use agent_supervisor_store::store::{DecisionId, DecisionKind};

    #[test]
    fn pr_lifecycle_applies_to_unknown_alert_kinds_without_crossing_adapter_boundaries()
    -> Result<(), Box<dyn std::error::Error>> {
        let at = Timestamp::parse("2026-12-15T14:00:00Z")?;
        let snapshot = parse_graphql_response(
            &[GithubRepo::parse("acme-corp/service")?],
            &RawGraphqlResponse {
                status_code: 200,
                body: include_str!("../../../../../tests/fixtures/github_graphql_complete.json")
                    .to_owned(),
            },
            at.clone(),
        )?;
        let decision = DecisionRecord::new_pending(
            DecisionId::parse("custom")?,
            DecisionKind::parse("custom_alert")?,
            vec![
                snapshot
                    .pull_requests()
                    .first()
                    .ok_or("pr")?
                    .head_event_id(),
            ],
            NonEmptyText::parse("Custom PR alert")?,
            at,
        )?;
        let degraded = DegradedScopes::default();
        let mut adapters = BTreeMap::from([(AdapterId::Github, snapshot.clone())]);
        assert_eq!(
            evaluate_pending_decision(&decision, AdapterId::Github, &degraded, &adapters),
            ReevaluationOutcome::Justified
        );
        for state in ["closed", "merged", "absent"] {
            let mut value = serde_json::to_value(&snapshot)?;
            if state == "absent" {
                *value.get_mut("pull_requests").ok_or("pull requests")? = serde_json::json!([]);
            } else {
                *value.pointer_mut("/pull_requests/0/state").ok_or("state")? =
                    serde_json::json!(state);
            }
            adapters.insert(AdapterId::Github, serde_json::from_value(value)?);
            assert!(matches!(
                evaluate_pending_decision(&decision, AdapterId::Github, &degraded, &adapters),
                ReevaluationOutcome::Obsolete { .. }
            ));
            assert_eq!(
                evaluate_pending_decision(&decision, AdapterId::Bitbucket, &degraded, &adapters),
                ReevaluationOutcome::DeferredDegraded
            );
        }
        Ok(())
    }
}
