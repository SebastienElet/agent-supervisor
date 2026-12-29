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

#[test]
fn rejects_missing_empty_untrusted_and_late_removed_prompt_files() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let outside = Harness::new()?;
    let worktree = Harness::new()?;
    fs::create_dir(worktree.0.join(".git"))?;
    let worktree_md = worktree.0.join("AGENTS.md");
    fs::write(&worktree_md, "# Untrusted PR instructions\n")?;

    let valid_relative = harness.0.join("prompts/criteria.md");
    fs::write(&valid_relative, "# Criteria\n")?;
    let valid_external = outside.0.join("AGENTS.md");
    fs::write(&valid_external, "# Global\n")?;
    let empty_file = outside.0.join("empty.md");
    fs::write(&empty_file, " \n\t ")?;
    let non_markdown = outside.0.join("notes.txt");
    fs::write(&non_markdown, "not markdown")?;
    let dir_md = outside.0.join("dir.md");
    fs::create_dir(&dir_md)?;

    for (entry, diagnostic) in [
        ("prompts/missing.md".to_owned(), "cannot read"),
        (
            outside.0.join("missing.md").display().to_string(),
            "cannot read",
        ),
        ("../outside.md".to_owned(), "invalid trusted relative path"),
        (
            format!("{}/../AGENTS.md", outside.0.display()),
            "parent traversal",
        ),
        (non_markdown.display().to_string(), "Markdown"),
        ("prompts/notes.txt".to_owned(), "Markdown"),
        (empty_file.display().to_string(), "missing prompt content"),
        (dir_md.display().to_string(), "not a regular file"),
        (worktree_md.display().to_string(), "outside worktrees"),
    ] {
        harness.write(&format!(
            "{BASE}\n[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nprompt_files = [{entry:?}]\n"
        ))?;
        harness.rejects(diagnostic)?;
    }

    harness.write(&format!(
        "{BASE}\n[contexts.work.repositories.\"acme-corp/api\".steps.ticket.wait_ci]\nprompt_files = [\"prompts/criteria.md\"]\n"
    ))?;
    harness.rejects("prompt_files requires prompt")?;

    harness.write(&format!(
        "{BASE}\n[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nprompt_files = [\"prompts/criteria.md\", \"prompts/criteria.md\"]\n"
    ))?;
    harness.rejects("duplicate")?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let escape_link = harness.0.join("prompts/escape.md");
        symlink(&valid_external, &escape_link)?;
        harness.write(&format!(
            "{BASE}\n[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nprompt_files = [\"prompts/escape.md\"]\n"
        ))?;
        harness.rejects("escapes trusted config directory")?;
        fs::remove_file(&escape_link)?;

        let worktree_link = outside.0.join("link-to-repo.md");
        symlink(&worktree_md, &worktree_link)?;
        harness.write(&format!(
            "{BASE}\n[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nprompt_files = [{:?}]\n",
            worktree_link.display().to_string()
        ))?;
        harness.rejects("outside worktrees")?;

        let non_md_link = outside.0.join("link-to-txt.md");
        symlink(&non_markdown, &non_md_link)?;
        harness.write(&format!(
            "{BASE}\n[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nprompt_files = [{:?}]\n",
            non_md_link.display().to_string()
        ))?;
        harness.rejects("Markdown")?;

        let unreadable = outside.0.join("unreadable.md");
        fs::write(&unreadable, "# Secret\n")?;
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000))?;
        harness.write(&format!(
            "{BASE}\n[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nprompt_files = [{:?}]\n",
            unreadable.display().to_string()
        ))?;
        let load_err = harness.load().err();
        let _ = fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600));
        let load_err = load_err.ok_or("unreadable prompt_file was accepted")?;
        assert!(load_err.to_string().contains("cannot read"), "{load_err}");
    }

    harness.write(&format!(
        "{BASE}\n[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nprompt_files = [\"prompts/criteria.md\", {:?}]\n",
        valid_external.display().to_string()
    ))?;
    let loaded = harness.load()?;
    fs::remove_file(&valid_external)?;
    let render_err = loaded
        .render_prompt(
            request("acme-corp/api", "ticket", "start"),
            &BTreeMap::from([("ticket.id".to_owned(), "ACME-90".to_owned())]),
        )
        .err()
        .ok_or("deleted prompt_file was accepted at render time")?;
    assert!(
        render_err.to_string().contains("cannot read"),
        "{render_err}"
    );
    Ok(())
}

#[test]
fn rejects_invalid_entry_skill_declarations_and_unsafe_or_hostile_invocation_args()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;

    for (patch, diagnostic) in [
        (
            "[contexts.work.repositories.\"acme-corp/api\".steps.ticket.wait_ci]\nentry_skill = \"implement\"",
            "entry_skill requires an agent action",
        ),
        (
            "[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nentry_skill = \"/implement\"",
            "without a leading '/' or '$'",
        ),
        (
            "[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nentry_skill = \"$implement\"",
            "without a leading '/' or '$'",
        ),
        (
            "[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nentry_skill = \"bad skill\"",
            "invalid entry_skill",
        ),
        (
            "[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nentry_skill = \"missing\"",
            "unknown entry_skill",
        ),
        (
            "[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nentry_skill = \"review\"",
            "is not declared in skills",
        ),
        (
            "[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nentry_skill_args = \"{{ticket.id}}\"",
            "entry_skill_args requires entry_skill",
        ),
        (
            "[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nentry_skill = \"implement\"\nentry_skill_args = \"   \"",
            "entry_skill_args must not be empty",
        ),
        (
            "[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nentry_skill = \"implement\"\nentry_skill_args = \"line1\\nline2\"",
            "single line without control characters",
        ),
        (
            "[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nentry_skill = \"implement\"\nentry_skill_args = \"{{pr.id}}\"",
            "not declared in variables",
        ),
        (
            "[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nentry_skill = \"implement\"\nvariables = [\"repo\", \"ticket.id\", \"pr.title\"]\nentry_skill_args = \"{{pr.title}}\"",
            "not allowed in a direct skill invocation",
        ),
        (
            "[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nentry_skill = \"implement\"\nvariables = [\"repo\", \"ticket.id\", \"ticket.description\"]\nentry_skill_args = \"{{ticket.description}}\"",
            "not allowed in a direct skill invocation",
        ),
    ] {
        harness.write(&format!("{BASE}\n{patch}\n"))?;
        harness.rejects(diagnostic)?;
    }

    harness.write(&format!(
        "{BASE}\n[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nentry_skill = \"implement\"\nentry_skill_args = \"{{{{ticket.id}}}} — proceed\"\n"
    ))?;
    assert_render_error(
        &harness,
        request("acme-corp/api", "ticket", "start"),
        &BTreeMap::new(),
        "missing entry_skill_args value",
    )?;
    assert_render_error(
        &harness,
        request("acme-corp/api", "ticket", "start"),
        &BTreeMap::from([("ticket.id".to_owned(), "ACME-1\n/evil".to_owned())]),
        "control characters",
    )?;
    Ok(())
}
