use agent_supervisor_runtime::{
    run::{HerdrSource, WakeupDispatcher},
    webhook::WebhookRouteTarget,
};
use agent_supervisor_store::store::{DecisionStatus, MachineState, RunLockAcquisition};

use super::*;

#[test]
fn multi_context_recovery_silences_green_ci_per_repository_context() -> TestResult {
    let (tmp, sources) =
        load_configured_sources("multi-context-recovery", &two_context_config(true))?;
    let store = StateStore::new(tmp.path().join("state"), RunMode::Live);
    let t0 = now()?;
    let mut state = MachineState::empty(RunMode::Live, t0.clone());

    let work_decision = make_ci_passed_decision("green-work", WORK_REPO, 1, &t0)?;
    let personal_decision = make_ci_passed_decision("green-personal", PERSONAL_REPO, 2, &t0)?;
    let unobserved_decision = make_ci_passed_decision("green-other", "other/unmanaged", 3, &t0)?;
    let work_id = work_decision.id().clone();
    let personal_id = personal_decision.id().clone();
    let other_id = unobserved_decision.id().clone();
    state.insert_pending_decision(work_decision)?;
    state.insert_pending_decision(personal_decision)?;
    state.insert_pending_decision(unobserved_decision)?;

    let dispatcher = dispatcher_with(
        sources.dispatch.ok_or("dispatch config")?,
        multi_repo_commands(&[
            (WORK_CHECKOUT, WORK_REPO),
            (PERSONAL_CHECKOUT, PERSONAL_REPO),
        ]),
    );
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy lock".into());
    };
    dispatcher.recover(&lock, &mut state, &t0)?;

    assert_eq!(
        state.find_decision(&work_id).ok_or("work")?.status(),
        DecisionStatus::Obsolete
    );
    assert_eq!(
        state
            .find_decision(&personal_id)
            .ok_or("personal")?
            .status(),
        DecisionStatus::Pending
    );
    assert_eq!(
        state.find_decision(&other_id).ok_or("other")?.status(),
        DecisionStatus::Pending
    );
    Ok(())
}

#[test]
fn mixed_dispatched_and_webhook_only_contexts_route_each_context_to_its_own_webhook() -> TestResult
{
    let config = format!(
        r#"{}
[webhooks.work_bot]
url_env = "WORK_WEBHOOK_URL"
secret_env = "WORK_WEBHOOK_SECRET"

[webhooks.personal_bot]
url_env = "PERSONAL_WEBHOOK_URL"
secret_env = "PERSONAL_WEBHOOK_SECRET"

[contexts.work]
webhook = "work_bot"
bot = "work-bot"
workflows = ["work_flow"]

[contexts.work.repositories."{WORK_REPO}"]
forge = "github"
checkout = "{WORK_CHECKOUT}"
policy = "trusted"
user = "work-bot"

[contexts.personal]
webhook = "personal_bot"

[contexts.personal.repositories."{PERSONAL_REPO}"]
forge = "github"
"#,
        workflow_definitions(true)
    );
    let (_tmp, sources) = load_configured_sources("mixed-webhook-routing", &config)?;
    assert_eq!(sources.webhook_routing.active_context, None);
    let t0 = now()?;
    let state = MachineState::empty(RunMode::Live, t0.clone());
    let herdr = multi_repo_commands(&[]).read_snapshot()?;
    let work_decision = make_ci_passed_decision("d-work", WORK_REPO, 1, &t0)?;
    let personal_decision = make_ci_passed_decision("d-personal", PERSONAL_REPO, 2, &t0)?;

    assert_eq!(
        sources
            .webhook_routing
            .resolve_decision_target(&work_decision, &state, &herdr)?,
        WebhookRouteTarget::Named {
            context: "work".to_owned(),
            destination: "work_bot".to_owned(),
        }
    );
    assert_eq!(
        sources
            .webhook_routing
            .resolve_decision_target(&personal_decision, &state, &herdr)?,
        WebhookRouteTarget::Named {
            context: "personal".to_owned(),
            destination: "personal_bot".to_owned(),
        }
    );
    Ok(())
}
