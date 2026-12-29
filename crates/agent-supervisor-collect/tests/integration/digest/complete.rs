use std::error::Error;

use agent_supervisor_collect::github::{
    DigestConfig, DigestError, GithubRepo, digest_github, is_rate_limit_skipped,
};
use agent_supervisor_domain::{
    AdapterId, AdapterResult, CiConclusion, CiStatus, ConsumptionUnit, Forge, NonEmptyText,
    ReviewDecision, SCHEMA_VERSION, ThreadStatus, Timestamp, Tracker,
};

use super::{COMPLETE_FIXTURE, RecordingTransport, two_repos};

#[test]
fn rejects_invalid_repository_selections_and_quota_thresholds() -> Result<(), Box<dyn Error>> {
    assert!(matches!(
        GithubRepo::parse("group/subgroup/repo"),
        Err(DigestError::InvalidRepository { .. })
    ));
    assert!(matches!(
        DigestConfig::new(vec![]),
        Err(DigestError::InvalidConfig { .. })
    ));
    assert!(matches!(
        DigestConfig::new(vec![
            GithubRepo::parse("acme/service")?,
            GithubRepo::parse("acme/service")?,
        ]),
        Err(DigestError::InvalidConfig { .. })
    ));
    assert!(matches!(
        DigestConfig::new(two_repos()?)?.with_min_remaining_percent(101),
        Err(DigestError::InvalidConfig { .. })
    ));

    Ok(())
}

#[test]
fn complete_recorded_response_normalizes_prs_ci_reviews_threads_issues_and_rate_limit()
-> Result<(), Box<dyn Error>> {
    let config = DigestConfig::new(two_repos()?)?;
    let transport = RecordingTransport::ok_json(COMPLETE_FIXTURE.to_owned());
    let collected_at = Timestamp::parse("2026-12-15T14:00:05Z")?;

    let result = digest_github(&config, None, collected_at.clone(), &transport)?;

    assert_eq!(transport.call_count(), 2);
    assert_eq!(result.schema_version(), SCHEMA_VERSION);
    assert_eq!(result.adapter(), AdapterId::Github);
    assert_eq!(result.collected_at(), &collected_at);
    assert!(!result.is_partial());
    assert!(!is_rate_limit_skipped(&result));

    assert_eq!(result.api_consumption().unit(), ConsumptionUnit::Points);
    assert_eq!(result.api_consumption().consumed(), 56);
    assert_eq!(result.api_consumption().remaining(), Some(4972));
    assert_eq!(
        result
            .api_consumption()
            .limit()
            .map(std::num::NonZeroU64::get),
        Some(5000)
    );
    assert_eq!(
        result.api_consumption().reset_at().map(Timestamp::as_str),
        Some("2026-12-15T15:00:00Z")
    );

    assert_complete_prs(&result)?;
    assert_complete_tickets_and_events(&result)?;

    let encoded = serde_json::to_string(&result)?;
    let round_tripped: AdapterResult = serde_json::from_str(&encoded)?;
    assert_eq!(round_tripped, result);

    Ok(())
}

fn assert_complete_prs(result: &AdapterResult) -> Result<(), Box<dyn Error>> {
    assert_eq!(result.pull_requests().len(), 3);
    let pr41 = result.pull_requests().first().ok_or("missing PR #41")?;
    assert_eq!(
        pr41.destination_branch().map(NonEmptyText::as_str),
        Some("develop")
    );
    assert_eq!(pr41.forge(), Forge::Github);
    assert_eq!(pr41.repository().as_str(), "acme/service");
    assert_eq!(pr41.number().get(), 41);
    assert_eq!(
        pr41.head_sha().as_str(),
        "1111111111111111111111111111111111111111"
    );
    assert_eq!(pr41.ci_runs().len(), 3);
    let ci_run = pr41.ci_runs().first().ok_or("missing ci run")?;
    assert_eq!(ci_run.id().as_str(), "152691931732");
    assert_eq!(ci_run.attempt().get(), 2);
    assert_eq!(ci_run.status(), CiStatus::Completed);
    assert_eq!(ci_run.conclusion(), Some(CiConclusion::Success));
    let lint_run = pr41.ci_runs().get(1).ok_or("missing lint run")?;
    assert_eq!(lint_run.status(), CiStatus::InProgress);
    assert_eq!(lint_run.conclusion(), None);
    let status_ctx = pr41.ci_runs().get(2).ok_or("missing status context")?;
    assert_eq!(status_ctx.id().as_str(), "SC_kwDO_service_ext_1");
    assert_eq!(status_ctx.attempt().get(), 1);
    assert_eq!(status_ctx.conclusion(), Some(CiConclusion::Failure));

    assert_eq!(pr41.reviews().len(), 2);
    assert_eq!(
        pr41.reviews().first().ok_or("missing review")?.decision(),
        ReviewDecision::ChangesRequested
    );
    assert_eq!(
        pr41.reviews()
            .get(1)
            .ok_or("missing pending review")?
            .decision(),
        ReviewDecision::Pending
    );
    assert_eq!(pr41.comments().len(), 1);
    assert_eq!(pr41.threads().len(), 1);
    let thread = pr41.threads().first().ok_or("missing thread")?;
    assert_eq!(thread.id().as_str(), "PRRT_kwDO_41_7");
    assert_eq!(thread.status(), ThreadStatus::Unresolved);
    assert_eq!(thread.comments().len(), 2);

    let pr42 = result.pull_requests().get(1).ok_or("missing PR #42")?;
    assert!(pr42.is_draft());
    assert_eq!(pr42.author().as_str(), "ghost");
    let boot_run = pr42.ci_runs().first().ok_or("missing bootstrap check")?;
    assert_eq!(boot_run.id().as_str(), "CR_kwDO_service_boot_1");
    assert_eq!(boot_run.attempt().get(), 1);
    assert_eq!(boot_run.conclusion(), Some(CiConclusion::Failure));
    Ok(())
}

fn assert_complete_tickets_and_events(result: &AdapterResult) -> Result<(), Box<dyn Error>> {
    assert_eq!(result.tickets().len(), 3);
    let issue101 = result.tickets().first().ok_or("missing issue #101")?;
    assert_eq!(issue101.tracker(), Tracker::GithubIssues);
    assert_eq!(issue101.id().as_str(), "I_kwDO_service_101");
    assert_eq!(issue101.key().as_str(), "acme/service#101");
    assert_eq!(issue101.state().as_str(), "open");
    assert_eq!(issue101.comments().len(), 1);

    let event_ids: Vec<String> = result
        .event_ids()
        .into_iter()
        .map(|e| e.to_string())
        .collect();
    assert!(event_ids.contains(
        &"github:acme/service#41:head=1111111111111111111111111111111111111111".to_owned()
    ));
    assert!(
        event_ids.contains(&"github:acme/service#41:ci=152691931732:attempt=2:success".to_owned())
    );
    assert!(
        event_ids
            .contains(&"github:acme/service#41:review=PRR_kwDO_41_1:changes_requested".to_owned())
    );
    assert!(event_ids.contains(&"github:acme/service#41:comment=PRRC_kwDO_41_12".to_owned()));
    assert!(event_ids.contains(
        &"github_issues:I_kwDO_service_101:state=open:updated=2026-12-15T13:40:00Z".to_owned()
    ));
    Ok(())
}
