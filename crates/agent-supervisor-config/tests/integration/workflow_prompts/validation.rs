use std::{collections::BTreeMap, error::Error, fs};

use agent_supervisor_config::{PromptRequest, render_prompt};

use crate::workflow_support::{BASE, Harness};

use super::{assert_render_error, request};

#[test]
fn rejects_missing_empty_and_whitespace_required_values_even_if_unused()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    fs::write(harness.0.join("prompts/start.md"), "Implement the task.")?;
    for field in [
        "ticket.id",
        "ticket.title",
        "ticket.description",
        "ticket.acceptance",
        "ticket.links",
        "pr.id",
        "pr.title",
        "pr.description",
        "pr.url",
        "pr.head",
        "pr.base",
        "pr.author",
        "steps.ticket.wait_ci.result",
    ] {
        harness.write(
            &BASE
                .replace(
                    "variables = [\"repo\", \"ticket.id\"]",
                    &format!("variables = [\"{field}\"]"),
                )
                .replace(
                    "required_variables = [\"repo\"]",
                    &format!("required_variables = [\"{field}\"]"),
                ),
        )?;
        for value in [None, Some(""), Some(" \n\t")] {
            let values = value
                .map(|value| (field.to_owned(), value.to_owned()))
                .into_iter()
                .collect();
            let error = render_prompt(
                &harness.0,
                request("acme-corp/api", "ticket", "start"),
                &values,
            )
            .err()
            .ok_or("missing field was accepted")?
            .to_string();
            assert!(
                error.contains(&format!("missing required variable {field:?}")),
                "{error}"
            );
            assert!(error.contains("workflow ticket step start"), "{error}");
        }
    }
    Ok(())
}

#[test]
fn rejects_unknown_undeclared_and_spoofed_input_values() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let selection = request("acme-corp/api", "ticket", "start");
    for (field, value, diagnostic) in [
        ("permissions", "merge", "unknown variable"),
        ("steps.missing.start.result", "done", "unknown variable"),
        ("steps.ticket.missing.result", "done", "unknown variable"),
        ("ticket.title", "Add search", "not declared"),
        ("repo", "acme-corp/web", "cannot be overridden"),
    ] {
        assert_render_error(
            &harness,
            selection,
            &BTreeMap::from([(field.to_owned(), value.to_owned())]),
            diagnostic,
        )?;
    }
    harness.write(&BASE.replace(
        "required_variables = [\"repo\"]",
        "required_variables = [\"unknown\"]",
    ))?;
    harness.rejects("unknown variable")?;
    Ok(())
}

#[test]
fn rejects_unselected_workflows_missing_steps_and_missing_prompts() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    for (workflow, step, diagnostic) in [
        ("missing", "start", "not selected"),
        ("ticket", "missing", "unknown step"),
        ("ticket", "wait_ci", "no prompt"),
    ] {
        assert_render_error(
            &harness,
            request("acme-corp/api", workflow, step),
            &BTreeMap::new(),
            diagnostic,
        )?;
    }
    fs::remove_file(harness.0.join("prompts/start.md"))?;
    assert!(
        render_prompt(
            &harness.0,
            request("acme-corp/api", "ticket", "start"),
            &BTreeMap::new()
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn hot_invalid_templates_refuse_instead_of_reusing_previous_content() -> Result<(), Box<dyn Error>>
{
    let harness = Harness::new()?;
    let selection = request("acme-corp/api", "ticket", "start");
    let values = BTreeMap::from([("ticket.id".to_owned(), "ACME-90".to_owned())]);
    assert!(render_prompt(&harness.0, selection, &values).is_ok());
    for (source, diagnostic) in [
        ("{{unknown}}", "unknown variable"),
        ("{{ticket.title}}", "not declared"),
        ("{{repo", "unterminated variable"),
        ("{{ {{repo}} }}", "unmatched variable delimiter"),
        ("}} {{repo}}", "unmatched variable delimiter"),
        (" \n", "missing prompt content"),
    ] {
        fs::write(harness.0.join("prompts/start.md"), source)?;
        assert_render_error(&harness, selection, &values, diagnostic)?;
    }
    Ok(())
}

#[test]
fn rendering_requires_a_declared_scope_and_selected_workflow() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let selection = request("acme-corp/api", "ticket", "start");
    for (scoped, diagnostic) in [
        (
            PromptRequest {
                context: "missing",
                ..selection
            },
            "unknown context",
        ),
        (
            PromptRequest {
                repository: "acme-corp/missing",
                ..selection
            },
            "unknown repository",
        ),
        (
            PromptRequest {
                bot: Some("unknown-bot"),
                ..selection
            },
            "unknown bot identity",
        ),
    ] {
        assert_render_error(&harness, scoped, &BTreeMap::new(), diagnostic)?;
    }
    harness.write(&BASE.replace("workflows = [\"ticket\"]", "workflows = []"))?;
    assert_render_error(&harness, selection, &BTreeMap::new(), "not selected")?;
    Ok(())
}
