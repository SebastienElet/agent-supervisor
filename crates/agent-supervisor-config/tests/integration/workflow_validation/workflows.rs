use std::{error::Error, fs};

use crate::workflow_support::{BASE, Harness};

#[test]
fn omitted_variable_declarations_never_allow_template_variables() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    harness.write(
        &BASE
            .replace("variables = [\"repo\", \"ticket.id\"]", "")
            .replace("required_variables = [\"repo\"]", ""),
    )?;
    harness.rejects("not declared")?;
    Ok(())
}

#[test]
fn rejects_each_workflow_failure_in_cli_and_resolver() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    for (body, diagnostic) in [
        (
            BASE.replace("when = [\"assigned\"]", "when = [\"{{unknown}}\"]"),
            "unknown variable",
        ),
        (
            BASE.replace(
                "variables = [\"repo\", \"ticket.id\"]",
                "variables = [\"steps.missing.start.result\"]",
            ),
            "unknown variable",
        ),
        (
            BASE.replace("prompt = \"prompts/start.md\"", ""),
            "missing prompt",
        ),
        (
            BASE.replace("prompts/start.md", "prompts/missing.md"),
            "prompt",
        ),
        (
            BASE.replace("pr_opened = \"wait_ci\"", "pr_opened = \"\""),
            "without target",
        ),
        (
            BASE.replace("pr_opened = \"wait_ci\"", "pr_opened = \"missing\""),
            "unknown target",
        ),
        (BASE.replace("max_visits = 3", ""), "unbounded cycle"),
        (
            BASE.replace("max_visits = 3", "max_visits = 0"),
            "max_visits must be positive",
        ),
        (
            BASE.replace("version = 1", "version = 2"),
            "unsupported config version",
        ),
        (
            BASE.replace("skills = [\"implement\"]", "skills = [\"missing\"]"),
            "unknown skill",
        ),
        (
            BASE.replace(
                "variables = [\"repo\", \"ticket.id\"]",
                "variables = [\"unknown\"]",
            ),
            "unknown variable",
        ),
        (
            BASE.replace(
                "required_variables = [\"repo\"]",
                "required_variables = [\"ticket.title\"]",
            ),
            "not declared",
        ),
        (
            BASE.replace("priority = 60", "unknown = 60"),
            "unknown field",
        ),
        (
            BASE.replace("action = \"agent\"", "action = \"shell\""),
            "unknown variant",
        ),
        (
            BASE.replace("on = [\"ticket_ready\"]", "on = [\"\"]"),
            "empty list entry",
        ),
        (
            BASE.replace(
                "on = [\"ticket_ready\"]",
                "on = [\"ticket_ready\", \"ticket_ready\"]",
            ),
            "duplicate",
        ),
        (
            BASE.replace("active_agents = 3", "active_agents = 0"),
            "cap active_agents",
        ),
    ] {
        harness.write(&body)?;
        harness.rejects(diagnostic)?;
    }
    harness.write(BASE)?;
    for (prompt, diagnostic) in [
        ("{{unknown}}", "unknown variable"),
        ("{{ticket.title}}", "not declared"),
        ("{{repo", "unterminated variable"),
        ("repo}}", "unmatched variable delimiter"),
        ("", "missing prompt content"),
    ] {
        fs::write(harness.0.join("prompts/start.md"), prompt)?;
        harness.rejects(diagnostic)?;
    }
    Ok(())
}

#[test]
fn rejects_each_invalid_override_in_cli_and_resolver() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    for (owner, diagnostic) in [
        ("acme*", "invalid owner identity"),
        ("missing", "unknown owner reference"),
    ] {
        harness.write(&format!(
            "{BASE}\n[contexts.work.owners.\"{owner}\"]\nworkflows = [\"ticket\"]\n"
        ))?;
        harness.rejects(diagnostic)?;
    }

    for (suffix, diagnostic) in [
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".bots.\"*\"]\nworkflows = [\"ticket\"]",
            "invalid bot identity",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".bots.\"Work Bot\"]\nworkflows = [\"ticket\"]",
            "invalid bot identity",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".bots.\"work-bot\"]\nworkflows = [\"missing\"]",
            "unknown workflow reference",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".steps.missing.start]\npriority = 5",
            "unknown workflow reference",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".steps.ticket.missing]\npriority = 5",
            "unknown step reference",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nprompt = \"prompts/missing.md\"",
            "prompt",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nnext = { done = \"\" }",
            "without target",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nnext = { done = \"start\" }",
            "unbounded cycle",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".bots.\"work-bot\"]\npermissions = [\"merge\"]",
            "prohibited globally",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".caps]\nopen_tasks = 7",
            "global hard cap",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".caps]\nactive_per_repo = 2",
            "global hard cap",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".caps]\nnew_starts_per_pass = 2",
            "global hard cap",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".bots.\"work-bot\"]\nprohibited = []",
            "unknown field",
        ),
    ] {
        harness.write(&format!("{BASE}{suffix}"))?;
        harness.rejects(diagnostic)?;
    }

    for (snippet, diagnostic) in [
        (
            BASE.replace(
                "[contexts.work]\nbots = [\"work-bot\"]",
                "[contexts.work]\nbots = [\"work-bot\"]\npermissions = [\"approve\"]",
            ),
            "unknown field",
        ),
        (
            format!("{BASE}\n[contexts.work.owners.\"acme-corp\"]\npermissions = [\"publish\"]\n"),
            "unknown field",
        ),
        (
            BASE.replace(
                "[contexts.work.repositories.\"acme-corp/api\"]\nforge = \"github\"",
                "[contexts.work.repositories.\"acme-corp/api\"]\nforge = \"github\"\npermissions = [\"approve\"]",
            ),
            "unknown field",
        ),
    ] {
        harness.write(&snippet)?;
        harness.rejects(diagnostic)?;
    }
    Ok(())
}

#[test]
fn rejects_invalid_definitions_even_when_overridden_or_unused() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    harness.write(&BASE.replace("max_visits = 3", "").replace(
        "[contexts.work]\nbots = [\"work-bot\"]",
        "[contexts.work]\nbots = [\"work-bot\"]\nworkflows = []",
    ))?;
    harness.rejects("unbounded cycle")?;
    harness.write(&format!(
        "{BASE}\n[workflows.unused.steps.bad]\non=[]\npriority=0\naction='agent'"
    ))?;
    harness.rejects("missing prompt")?;
    Ok(())
}

#[test]
fn unrelated_bounds_do_not_hide_self_or_disconnected_cycles() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    for transition in ["again='human'", "done='start'"] {
        harness.write(&format!(
            "{BASE}\n[workflows.ticket.steps.human.next]\n{transition}"
        ))?;
        harness.rejects("unbounded cycle")?;
    }
    harness.write(&format!("{BASE}\n[workflows.ticket.steps.unreachable]\non=[]\naction='wait'\npriority=0\nnext={{again='unreachable'}}"))?;
    harness.rejects("unbounded cycle")?;
    Ok(())
}
