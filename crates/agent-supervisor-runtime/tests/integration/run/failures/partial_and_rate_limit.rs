use std::{
    error::Error,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use agent_supervisor_collect::github::{
    DigestConfig, DigestError, GRAPHQL_PARTIAL_CODE, GithubRepo, GraphqlRequest, GraphqlTransport,
    RawGraphqlResponse,
};
use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, CiConclusion, ErrorCode, Forge, NonEmptyText,
    PartialError, PartialErrorScope, PullRequest, PullRequestNumber, RepositoryId, SCHEMA_VERSION,
};
use agent_supervisor_runtime::run::GithubAdapterSource;
use agent_supervisor_store::store::RunMode;

use crate::{
    runtime_support::{
        adapter::RecordingDispatcher, codexbar::StubCodexbar, herdr::StaticHerdr,
        temp_root::TempRoot, ts,
    },
    scheduling::run_pass,
};

use super::super::{
    GITHUB_COMPLETE_FIXTURE, adapter_result, ci_done, ci_running, comment, consumption, pr_open,
    run_with_result,
};

struct CountingTransport {
    calls: Arc<AtomicUsize>,
    body: String,
}

impl CountingTransport {
    const fn new(calls: Arc<AtomicUsize>, body: String) -> Self {
        Self { calls, body }
    }
}

impl GraphqlTransport for CountingTransport {
    fn execute(&self, _request: &GraphqlRequest) -> Result<RawGraphqlResponse, DigestError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(RawGraphqlResponse {
            status_code: 200,
            body: self.body.clone(),
        })
    }
}

fn partial_pr1_snapshot(pr2: PullRequest) -> Result<AdapterResult, Box<dyn Error>> {
    let partial_err_pr1 = PartialError::new(
        PartialErrorScope::PullRequest {
            forge: Forge::Github,
            repository: RepositoryId::parse("acme/service")?,
            number: PullRequestNumber::new(1)?,
        },
        Some(ErrorCode::parse(GRAPHQL_PARTIAL_CODE)?),
        NonEmptyText::parse("Transient GraphQL error on PR #1")?,
    );
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: ts("2026-12-15T14:04:00Z")?,
        api_consumption: consumption(500, "2026-12-15T15:00:00Z")?,
        pull_requests: vec![pr2],
        tickets: Vec::new(),
        partial_errors: vec![partial_err_pr1],
    })?)
}

#[test]
fn partial_errors_and_rate_limit_skip_preserve_state_and_defer_without_obsoleting()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("run", "partial-and-rate-limit")?;
    let store = tmp.store(RunMode::Live);
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();

    let pr1_t0 = pr_open(1, 'a', "2026-12-15T14:00:00Z")?
        .ci(ci_running("ci-1", "ci", 1, "2026-12-15T14:00:00Z")?)
        .build()?;
    let pr2_t0 = pr_open(2, 'b', "2026-12-15T14:00:00Z")?.build()?;
    let _ = run_with_result(
        &store,
        "2026-12-15T14:00:00Z",
        adapter_result(
            "2026-12-15T14:00:00Z",
            vec![pr1_t0, pr2_t0],
            Vec::new(),
            Vec::new(),
        )?,
        &codexbar,
        &dispatcher,
    )?;

    let pr1_t1 = pr_open(1, 'a', "2026-12-15T14:02:00Z")?
        .ci(ci_done(
            "ci-1",
            "ci",
            1,
            CiConclusion::Failure,
            "2026-12-15T14:02:00Z",
        )?)
        .build()?;
    let pr2_t1 = pr_open(2, 'b', "2026-12-15T14:02:00Z")?
        .comment(comment("c-pr2", "alice", "2026-12-15T14:01:30Z")?)
        .build()?;
    let pass2 = run_with_result(
        &store,
        "2026-12-15T14:02:00Z",
        adapter_result(
            "2026-12-15T14:02:00Z",
            vec![pr1_t1, pr2_t1.clone()],
            Vec::new(),
            Vec::new(),
        )?,
        &StubCodexbar::all_unavailable(),
        &dispatcher,
    )?;
    assert_eq!(pass2.counters.decisions_created, 2);

    let pass3 = run_with_result(
        &store,
        "2026-12-15T14:04:00Z",
        partial_pr1_snapshot(pr2_t1)?,
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(pass3.counters.decisions_obsoleted, 0);
    assert_eq!(pass3.counters.decisions_deferred, 1);
    assert_eq!(pass3.counters.decisions_needed, 1);
    assert_eq!(pass3.counters.wakeups, 1);
    assert_eq!(
        store.load_state()?.and_then(|s| s
            .adapter_memory(AdapterId::Github)
            .map(|a| a.pull_requests().count())),
        Some(2)
    );

    let digest_config = DigestConfig::new(vec![GithubRepo::parse("acme/service")?])?;
    let gh_calls = Arc::new(AtomicUsize::new(0));
    let gh_source = GithubAdapterSource::new(
        digest_config,
        CountingTransport::new(Arc::clone(&gh_calls), GITHUB_COMPLETE_FIXTURE.to_owned()),
    );
    let pass4 = run_pass(
        &store,
        ts("2026-12-15T14:06:00Z")?,
        &herdr,
        &gh_source,
        &codexbar,
        &dispatcher,
    )?;
    assert!(pass4.rate_limit_skipped);
    assert_eq!(gh_calls.load(Ordering::SeqCst), 0);
    assert_eq!(pass4.counters.decisions_obsoleted, 0);
    assert_eq!(pass4.counters.decisions_deferred, 1);
    assert_eq!(pass4.counters.wakeups, 0);
    Ok(())
}
