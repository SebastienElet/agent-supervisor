use std::error::Error;

use agent_supervisor_domain::{
    Forge, HerdrId, NonEmptyText, PartialError, PartialErrorScope, PullRequest, PullRequestNumber,
    RepositoryId, Ticket,
};
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::run::DisabledWakeupDispatcher;
use agent_supervisor_store::{
    cleanup::{CloseRequest, SessionCleanup, WorkspaceLaunch},
    store::{MachineState, RunLockAcquisition, RunMode, StateStore},
};

use crate::runtime_support::{codexbar::StubCodexbar, temp_root::TempRoot, ts};

use super::super::{adapter_result, pr_open, run_with_result, ticket};

#[test]
fn ready_cleanup_releases_open_ticket_after_publication_stops_covering_it()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("run", "ready-cleanup-publication")?;
    let store = tmp.store(RunMode::Live);
    let at = "2026-12-15T14:00:00Z";
    let ticket = ticket("11", "open", at)?;
    let dispatcher = DisabledWakeupDispatcher;
    let quota = StubCodexbar::all_unavailable();
    seed_ready_cleanup(&store, &ticket, at)?;

    let repository = RepositoryId::parse("acme/service")?;
    for (at, publication, scope, expected_reason) in [
        (
            "2026-12-15T14:02:00Z",
            Some("open"),
            None,
            Some(Reason::LinkedPr),
        ),
        (
            "2026-12-15T14:04:00Z",
            Some("merged"),
            None,
            Some(Reason::Handled),
        ),
        (
            "2026-12-15T14:06:00Z",
            None,
            Some(PartialErrorScope::GithubPullRequests {
                repository: repository.clone(),
            }),
            Some(Reason::Degraded),
        ),
        (
            "2026-12-15T14:08:00Z",
            None,
            Some(PartialErrorScope::PullRequest {
                forge: Forge::Github,
                repository,
                number: PullRequestNumber::new(42)?,
            }),
            Some(Reason::Degraded),
        ),
        ("2026-12-15T14:10:00Z", None, None, None),
    ] {
        let prs = publication
            .map(|publication| -> Result<_, Box<dyn Error>> {
                let mut pr = serde_json::to_value(pr_open(42, 'a', at)?.build()?)?;
                let fields = pr.as_object_mut().ok_or("pull request fields")?;
                fields.insert(
                    "source_branch".to_owned(),
                    serde_json::json!("publication-branch"),
                );
                fields.insert("state".to_owned(), serde_json::json!(publication));
                Ok(serde_json::from_value::<PullRequest>(pr)?)
            })
            .transpose()?
            .into_iter()
            .collect();
        let error_message = NonEmptyText::parse("Could not read pull requests")?;
        let errors = scope
            .into_iter()
            .map(|scope| PartialError::new(scope, None, error_message.clone()))
            .collect();
        let report = run_with_result(
            &store,
            at,
            adapter_result(at, prs, vec![ticket.clone()], errors)?,
            &quota,
            &dispatcher,
        )?;
        assert_eq!(
            report.created_decisions.len(),
            usize::from(expected_reason.is_none()),
            "{publication:?}"
        );
        let plan = report.plan.ok_or("plan")?;
        let item = plan
            .items
            .iter()
            .find(|item| item.candidate.is_ticket_start())
            .ok_or("ticket start")?;
        if let Some(reason) = expected_reason {
            assert_eq!(item.reason, reason);
        } else {
            assert_ne!(item.reason, Reason::Handled);
        }
    }
    Ok(())
}

fn seed_ready_cleanup(store: &StateStore, ticket: &Ticket, at: &str) -> Result<(), Box<dyn Error>> {
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock".into());
    };
    let mut machine = MachineState::empty(RunMode::Live, ts(at)?);
    machine.upsert_adapter(adapter_result(
        at,
        Vec::new(),
        vec![ticket.clone()],
        Vec::new(),
    )?);
    let mut cleanup = SessionCleanup::new(
        ticket.key().to_string(),
        Some(WorkspaceLaunch {
            workspace: HerdrId::parse("closed-workspace")?,
            root_pane: HerdrId::parse("closed-pane")?,
            checkout: store.paths().root().join("checkout"),
            legacy_agent_name: None,
            repository: RepositoryId::parse("acme/service")?,
            forge: Forge::Github,
            branch: "publication-branch".to_owned(),
        }),
    );
    cleanup.request = Some(CloseRequest {
        reason: "pull_request_ready".to_owned(),
        merged_pull_request: None,
    });
    cleanup.closed = true;
    machine
        .planning_mut()
        .session_cleanups
        .insert("closed-terminal".to_owned(), cleanup);
    lock.save_state(&machine)?;
    lock.release()?;
    Ok(())
}
