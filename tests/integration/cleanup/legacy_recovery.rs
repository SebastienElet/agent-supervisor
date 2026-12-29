use agent_supervisor_domain::Forge;
use agent_supervisor_process::herdr::AgentStatus;
use agent_supervisor_store::{cleanup::SessionCleanup, store::RunMode};

use super::{
    fixture::Fixture,
    ports::{ACTOR, LEGACY_LABEL, LEGACY_NAME, TestResult},
};

#[test]
fn matching_legacy_agent_and_label_close_with_persisted_binding() -> TestResult {
    for label in [LEGACY_LABEL, "#1"] {
        let mut fixture =
            Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        fixture.github_pr("OPEN", false, ACTOR)?;
        fixture.make_legacy(LEGACY_NAME, label)?;
        fixture.pass_done()?;
        assert_eq!(fixture.outcomes()?, ["closed:pull_request_ready"]);
        let state = fixture.store.load_state()?.ok_or("state")?;
        let record = state
            .planning()
            .session_cleanups
            .get("terminal-1")
            .ok_or("record")?;
        assert!(record.closed && record.launch.is_some());
    }
    Ok(())
}

#[test]
fn legacy_name_label_and_terminal_claim_must_match() -> TestResult {
    for (name, label, duplicate, expected) in [
        (
            "renamed-bot",
            LEGACY_LABEL,
            false,
            "legacy_agent_name_mismatch",
        ),
        (
            LEGACY_NAME,
            "another-work-item",
            false,
            "legacy_workspace_label_mismatch",
        ),
        (LEGACY_NAME, "#2", false, "legacy_workspace_label_mismatch"),
        (
            LEGACY_NAME,
            "other#1",
            false,
            "legacy_workspace_label_mismatch",
        ),
        (
            LEGACY_NAME,
            LEGACY_LABEL,
            true,
            "legacy_terminal_claim_ambiguous",
        ),
    ] {
        let mut fixture =
            Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        fixture.github_pr("OPEN", false, ACTOR)?;
        fixture.make_legacy(name, label)?;
        if duplicate {
            let mut other = fixture
                .state
                .planning()
                .executions
                .get(&fixture.work)
                .ok_or("execution")?
                .clone();
            other.verified = false;
            other.completion = None;
            fixture
                .state
                .planning_mut()
                .executions
                .insert("other-work".to_owned(), other);
        }
        fixture.pass_done()?;
        fixture.pass_done()?;
        assert_eq!(fixture.outcomes()?, [format!("skipped:{expected}")]);
        assert!(fixture.herdr.closed.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn working_legacy_agent_keeps_workspace_even_with_a_published_pr() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("OPEN", false, ACTOR)?;
    fixture.make_legacy(LEGACY_NAME, LEGACY_LABEL)?;
    fixture
        .herdr
        .workspaces
        .get_mut()
        .first_mut()
        .ok_or("workspace")?
        .agent_status = AgentStatus::Working;
    fixture.pass_done()?;
    assert_eq!(fixture.outcomes()?, ["skipped:agent_working"]);
    assert!(fixture.herdr.closed.borrow().is_empty());
    Ok(())
}

#[test]
fn known_reuse_cannot_turn_into_legacy_ownership() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("OPEN", false, ACTOR)?;
    fixture.make_legacy(LEGACY_NAME, LEGACY_LABEL)?;
    let mut record = SessionCleanup::new(fixture.work.clone(), None);
    record.legacy_recovery_blocked = true;
    fixture
        .state
        .planning_mut()
        .session_cleanups
        .insert("terminal-1".to_owned(), record);
    fixture.pass_done()?;
    assert_eq!(
        fixture.outcomes()?,
        ["skipped:workspace_ownership_unverified"]
    );
    assert!(fixture.herdr.closed.borrow().is_empty());
    Ok(())
}

#[test]
fn renaming_a_previously_recovered_agent_keeps_workspace() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture.make_legacy(LEGACY_NAME, LEGACY_LABEL)?;
    fixture.pass_done()?;
    fixture.state = fixture.store.load_state()?.ok_or("state")?;
    assert!(
        fixture
            .state
            .planning()
            .session_cleanups
            .get("terminal-1")
            .is_some_and(|record| record.launch.is_some())
    );
    fixture
        .herdr
        .workspaces
        .get_mut()
        .first_mut()
        .ok_or("workspace")?
        .agent_name = Some("renamed".to_owned());
    fixture.github_pr("OPEN", false, ACTOR)?;
    fixture.pass_done()?;
    assert_eq!(
        fixture.outcomes()?,
        [
            "skipped:work_not_published_or_completed",
            "skipped:legacy_agent_name_mismatch"
        ]
    );
    assert!(fixture.herdr.closed.borrow().is_empty());
    Ok(())
}
