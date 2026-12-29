use super::{ConfigError, Step, WorkflowConfig, fail};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Part<'a> {
    Markdown(&'a str),
    Variable(&'a str),
}

pub(crate) fn parse(mut text: &str) -> Result<Vec<Part<'_>>, ConfigError> {
    let mut parts = Vec::new();
    while let Some((before, after)) = text.split_once("{{") {
        if before.contains("}}") {
            return fail("unmatched variable delimiter");
        }
        let (variable, rest) = after
            .split_once("}}")
            .ok_or_else(|| ConfigError("unterminated variable".to_owned()))?;
        if !before.is_empty() {
            parts.push(Part::Markdown(before));
        }
        parts.push(Part::Variable(variable.trim()));
        text = rest;
    }
    if text.contains("}}") {
        return fail("unmatched variable delimiter");
    }
    if !text.is_empty() {
        parts.push(Part::Markdown(text));
    }
    Ok(parts)
}

pub(crate) fn known_variable(config: &WorkflowConfig, variable: &str) -> bool {
    if [
        "repo",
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
    ]
    .contains(&variable)
    {
        return true;
    }
    let parts: Vec<_> = variable.split('.').collect();
    matches!(parts.as_slice(), ["steps", workflow, step, "result"]
        if config.document.workflows.get(*workflow).is_some_and(|value| value.steps.contains_key(*step)))
}

pub(crate) fn is_invocation_safe_variable(variable: &str) -> bool {
    [
        "repo",
        "ticket.id",
        "ticket.links",
        "pr.id",
        "pr.url",
        "pr.head",
        "pr.base",
        "pr.author",
    ]
    .contains(&variable)
}

pub(crate) fn validate_variable(
    config: &WorkflowConfig,
    step: &Step,
    variable: &str,
) -> Result<(), ConfigError> {
    if !known_variable(config, variable) {
        return fail(format!("unknown variable {variable:?}"));
    }
    if step
        .variables
        .as_ref()
        .is_none_or(|allowed| !allowed.iter().any(|name| name == variable))
    {
        return fail(format!(
            "variable {variable:?} is not declared in variables"
        ));
    }
    Ok(())
}

pub(crate) fn validate<'a>(
    config: &WorkflowConfig,
    step: &Step,
    text: &'a str,
) -> Result<Vec<Part<'a>>, ConfigError> {
    let parts = parse(text)?;
    for part in &parts {
        if let Part::Variable(variable) = part {
            validate_variable(config, step, variable)?;
        }
    }
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::{Part, parse};

    #[test]
    fn parses_adjacent_repeated_and_spaced_expressions_without_changing_markdown()
    -> Result<(), Box<dyn Error>> {
        assert_eq!(
            parse("# Catalog 🧭\n{{ ticket.title }}{{repo}} / {{repo}}")?,
            [
                Part::Markdown("# Catalog 🧭\n"),
                Part::Variable("ticket.title"),
                Part::Variable("repo"),
                Part::Markdown(" / "),
                Part::Variable("repo"),
            ]
        );
        assert_eq!(
            parse("Plain Markdown\n")?,
            [Part::Markdown("Plain Markdown\n")]
        );
        assert!(parse("")?.is_empty());
        Ok(())
    }

    #[test]
    fn rejects_incomplete_and_stray_delimiters() -> Result<(), Box<dyn Error>> {
        for (text, diagnostic) in [
            ("{{repo", "unterminated variable"),
            ("{{repo}} {{", "unterminated variable"),
            ("}} {{repo}}", "unmatched variable delimiter"),
            ("{{repo}} }}", "unmatched variable delimiter"),
        ] {
            let error = parse(text).err().ok_or("invalid syntax was accepted")?;
            assert!(error.to_string().contains(diagnostic), "{error}");
        }
        Ok(())
    }
}
