use agent_supervisor_config::Permission;
use agent_supervisor_domain::{RepositoryId, Timestamp};
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::run::{RunReport, sources::RunSources};
use agent_supervisor_store::store::MachineState;

use super::*;

fn assert_two_context_policy(sources: &RunSources) -> TestResult {
    let work_id = RepositoryId::parse(WORK_REPO)?;
    let personal_id = RepositoryId::parse(PERSONAL_REPO)?;
    assert_eq!(sources.webhook_routing.active_context, None);
    assert_eq!(
        sources
            .planning
            .repositories
            .get(&work_id)
            .and_then(|rule| rule.active_cap),
        Some(2)
    );
    assert_eq!(
        sources
            .planning
            .repositories
            .get(&personal_id)
            .and_then(|rule| rule.active_cap),
        Some(1)
    );
    assert_eq!(
        sources
            .planning
            .workflow_resolutions
            .get(&work_id)
            .map(|res| res.resolved.permissions.clone()),
        Some(vec![Permission::Publish])
    );
    assert_eq!(
        sources
            .planning
            .workflow_resolutions
            .get(&personal_id)
            .map(|res| res.resolved.permissions.clone()),
        Some(Vec::new())
    );
    Ok(())
}

fn assert_two_context_pass_result(
    report: &RunReport,
    prompts: &[(String, String)],
    state: &MachineState,
) -> TestResult {
    assert_eq!(report.sent_decisions.len(), 3);
    let plan = report.plan.as_ref().ok_or("plan")?;
    let personal_second = plan
        .items
        .iter()
        .find(|item| item.candidate.work_id == format!("{PERSONAL_REPO}#11"))
        .ok_or("second personal issue")?;
    assert_eq!(personal_second.reason, Reason::RepositoryCapacity);

    assert_eq!(prompts.len(), 3);
    let work_prompts: Vec<_> = prompts
        .iter()
        .filter(|(repo, _)| repo == WORK_REPO)
        .map(|(_, prompt)| prompt.as_str())
        .collect();
    let personal_prompts: Vec<_> = prompts
        .iter()
        .filter(|(repo, _)| repo == PERSONAL_REPO)
        .map(|(_, prompt)| prompt.as_str())
        .collect();
    assert_eq!(work_prompts.len(), 2);
    assert!(
        work_prompts
            .iter()
            .all(|p| p.starts_with("WORK_BOT_PROMPT ") && p.contains(WORK_REPO))
    );
    assert_eq!(personal_prompts.len(), 1);
    let expected_personal_prefix = format!(
        "PERSONAL_BOT_PROMPT \n```text\n{PERSONAL_REPO}#10\n```\n in \n```text\n{PERSONAL_REPO}\n```\n.\n\nSupervisor execution context:\n"
    );
    let personal_prompt = personal_prompts.first().copied().ok_or("personal prompt")?;
    assert!(
        personal_prompt.starts_with(&expected_personal_prefix),
        "{personal_prompt}"
    );
    assert!(
        personal_prompt.contains("agent-supervisor events question --decision "),
        "{personal_prompt}"
    );

    assert_eq!(
        state
            .planning()
            .executions
            .get(&format!("{WORK_REPO}#1"))
            .map(|e| (e.workflow.as_str(), e.step.as_str())),
        Some(("work_flow", "start"))
    );
    assert_eq!(
        state
            .planning()
            .executions
            .get(&format!("{PERSONAL_REPO}#10"))
            .map(|e| (e.workflow.as_str(), e.step.as_str())),
        Some(("personal_flow", "start"))
    );
    Ok(())
}

#[test]
fn dispatches_two_repositories_in_two_contexts_with_own_workflows_caps_and_bots_in_one_pass()
-> TestResult {
    let (tmp, sources) =
        load_configured_sources("two-contexts-one-pass", &two_context_config(true))?;
    assert_two_context_policy(&sources)?;

    let t0 = now()?;
    let t1 = Timestamp::parse("2026-12-15T14:01:00Z")?;
    let t2 = Timestamp::parse("2026-12-15T14:02:00Z")?;
    let t3 = Timestamp::parse("2026-12-15T14:03:00Z")?;
    let (store, dispatcher, result) = run_baseline_and_dispatch(
        &tmp,
        &sources,
        &[
            (WORK_CHECKOUT, WORK_REPO),
            (PERSONAL_CHECKOUT, PERSONAL_REPO),
        ],
        t3.clone(),
        vec![
            github_ticket(WORK_REPO, 1, Some("work-bot"), &t0)?,
            github_ticket(WORK_REPO, 2, Some("work-bot"), &t1)?,
            github_ticket(PERSONAL_REPO, 10, Some("personal-bot"), &t2)?,
            github_ticket(PERSONAL_REPO, 11, Some("personal-bot"), &t3)?,
        ],
    )?;
    let report = result?;
    let state = store.load_state()?.ok_or("state")?;
    assert_two_context_pass_result(&report, &dispatcher.commands.prompts(), &state)
}

#[test]
fn per_context_bot_enforces_assigned_condition_without_cross_context_leak() -> TestResult {
    let config = two_context_config(true).replace("user = \"personal-bot\"", "user = \"work-bot\"");
    let (tmp, sources) = load_configured_sources("bot-isolation", &config)?;
    let t0 = now()?;
    let (_, dispatcher, result) = run_baseline_and_dispatch(
        &tmp,
        &sources,
        &[(PERSONAL_CHECKOUT, PERSONAL_REPO)],
        t0.clone(),
        vec![github_ticket(PERSONAL_REPO, 10, Some("work-bot"), &t0)?],
    )?;
    let report = result?;
    assert!(report.sent_decisions.is_empty());
    assert!(
        report.partial_errors.iter().any(|err| err
            .message()
            .as_str()
            .contains("unmet workflow condition \"assigned\"")),
        "{:?}",
        report.partial_errors
    );
    assert!(dispatcher.commands.prompts().is_empty());
    Ok(())
}

fn single_ticket_prompt(
    tmp: &TempRoot,
    sources: &RunSources,
    checkout: &str,
    repo: &str,
    number: u64,
    assignee: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let t0 = now()?;
    let (_, dispatcher, result) = run_baseline_and_dispatch(
        tmp,
        sources,
        &[(checkout, repo)],
        t0.clone(),
        vec![github_ticket(repo, number, Some(assignee), &t0)?],
    )?;
    assert_eq!(result?.sent_decisions.len(), 1);
    let prompts = dispatcher.commands.prompts();
    assert_eq!(prompts.len(), 1);
    let (_, prompt) = prompts.first().ok_or("prompt")?;
    Ok(prompt.clone())
}

#[test]
fn single_context_configuration_behaves_unchanged() -> TestResult {
    let config = format!(
        r#"{}
[contexts.work]
bot = "work-bot"
workflows = ["work_flow"]

[contexts.work.repositories."{WORK_REPO}"]
forge = "github"
checkout = "{WORK_CHECKOUT}"
policy = "trusted"
user = "work-bot"
[contexts.work.repositories."{WORK_REPO}".bots."work-bot"]
permissions = ["publish"]
[contexts.work.repositories."{WORK_REPO}".bots."work-bot".steps.work_flow.start]
prompt = "prompts/work-bot.md"
"#,
        workflow_definitions(true)
    );
    let (tmp, sources) = load_configured_sources("single-context-compat", &config)?;
    assert_eq!(
        sources.webhook_routing.active_context.as_deref(),
        Some("work")
    );
    let work_id = RepositoryId::parse(WORK_REPO)?;
    assert_eq!(
        sources
            .planning
            .workflow_resolutions
            .get(&work_id)
            .map(|res| res.resolved.permissions.clone()),
        Some(vec![Permission::Publish])
    );

    let prompt = single_ticket_prompt(&tmp, &sources, WORK_CHECKOUT, WORK_REPO, 1, "work-bot")?;
    assert!(prompt.contains("WORK_BOT_PROMPT"), "{prompt}");
    Ok(())
}

#[test]
fn context_without_bot_uses_generic_prompt_and_does_not_inherit_other_context_bot() -> TestResult {
    let config = format!(
        r#"{}
[contexts.work]
bot = "work-bot"
workflows = ["work_flow"]

[contexts.work.repositories."{WORK_REPO}"]
forge = "github"
checkout = "{WORK_CHECKOUT}"
policy = "trusted"
user = "work-bot"

[contexts.personal]
workflows = ["personal_flow"]

[contexts.personal.repositories."{PERSONAL_REPO}"]
forge = "github"
checkout = "{PERSONAL_CHECKOUT}"
policy = "trusted"
user = "owner"
[contexts.personal.repositories."{PERSONAL_REPO}".bots."personal-bot".steps.personal_flow.start]
prompt = "prompts/personal-bot.md"
"#,
        workflow_definitions(false)
    );
    let (tmp, sources) = load_configured_sources("context-without-bot", &config)?;
    let prompt = single_ticket_prompt(
        &tmp,
        &sources,
        PERSONAL_CHECKOUT,
        PERSONAL_REPO,
        10,
        "owner",
    )?;
    assert!(prompt.contains("PERSONAL_GENERIC"), "{prompt}");
    assert!(!prompt.contains("PERSONAL_BOT_PROMPT"), "{prompt}");
    Ok(())
}
