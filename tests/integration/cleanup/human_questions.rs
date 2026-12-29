use agent_supervisor_domain::{
    EventId, Forge, NonEmptyText, PullRequestKey, PullRequestNumber, RepositoryId, Timestamp,
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, HumanDecisionContext, RunMode,
};

use super::{
    fixture::Fixture,
    ports::{ACTOR, LEGACY_LABEL, LEGACY_NAME, NOW, REPO, TestResult},
};

pub(super) fn attach_pr_decision(
    fixture: &mut Fixture,
    id: &DecisionId,
    kind: &str,
    summary: &str,
    question: &NonEmptyText,
    at: &Timestamp,
) -> TestResult {
    fixture
        .state
        .insert_pending_decision(DecisionRecord::new_pending(
            id.clone(),
            DecisionKind::parse(kind)?,
            vec![EventId::PullRequestHead {
                pr: PullRequestKey::new(
                    Forge::Github,
                    RepositoryId::parse(REPO)?,
                    PullRequestNumber::new(1)?,
                ),
                head_sha: fixture.git.head.clone(),
            }],
            NonEmptyText::parse(summary)?,
            at.clone(),
        )?)?;
    fixture.state.set_decision_human_context(
        id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse(&fixture.work)?,
            question: Some(question.clone()),
        },
    )?;
    Ok(())
}

fn check_pending_human_question(legacy: bool) -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("OPEN", false, ACTOR)?;
    if legacy {
        fixture.make_legacy(LEGACY_NAME, LEGACY_LABEL)?;
    }
    let id = DecisionId::parse("operator-question")?;
    let time = Timestamp::parse(NOW)?;
    let question = NonEmptyText::parse("Which of the two supported settings should this use?")?;
    attach_pr_decision(
        &mut fixture,
        &id,
        "agent_question",
        "Question needs an answer",
        &question,
        &time,
    )?;
    fixture
        .state
        .await_decision_human(&id, time, NonEmptyText::parse("Waiting for response")?)?;
    fixture.pass_done()?;
    assert_eq!(fixture.outcomes()?, ["skipped:pending_human_decision"]);
    let state = fixture.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .find_decision(&id)
            .and_then(DecisionRecord::human_context)
            .and_then(|context| context.question.as_ref()),
        Some(&question)
    );
    assert!(fixture.herdr.closed.borrow().is_empty());
    Ok(())
}

#[test]
fn pending_human_question_keeps_workspace_and_full_question() -> TestResult {
    check_pending_human_question(false)?;
    check_pending_human_question(true)
}
