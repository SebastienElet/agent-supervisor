use std::{
    borrow::Cow,
    fmt::Write as _,
    path::{Path, PathBuf},
};

use agent_supervisor_store::store::DecisionId;

use super::error;
use crate::run::RunError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExecutionContextScope {
    Standard,
    LinearTicket,
}

pub(super) fn append_execution_context(
    prompt: &mut String,
    decision_id: &str,
    state_root: &Path,
    scope: ExecutionContextScope,
) -> Result<(), RunError> {
    let decision = DecisionId::parse(decision_id).map_err(RunError::Store)?;
    let state_dir = resolve_state_dir(state_root)?;
    let quoted_decision = shell_quote(decision.as_str());
    let quoted_state_dir = shell_quote(&state_dir);
    let question_command = format!(
        "agent-supervisor events question --decision {quoted_decision} --state-dir {quoted_state_dir}",
    );
    let separator = blank_line_separator(prompt);
    let decision_fence = markdown_fence(decision.as_str());
    let state_fence = markdown_fence(&state_dir);
    let question_fence = markdown_fence(&question_command);
    let _ = write!(
        prompt,
        "{separator}Supervisor execution context:\n\
         - Decision ID:\n\
         {decision_fence}text\n\
         {decision}\n\
         {decision_fence}\n\
         - State directory:\n\
         {state_fence}text\n\
         {state_dir}\n\
         {state_fence}\n\
         - Record operator question (stdin):\n\
         {question_fence}sh\n\
         {question_command}\n\
         {question_fence}\n"
    );
    if scope == ExecutionContextScope::LinearTicket {
        let reserve_command = format!(
            "agent-supervisor events reserve-linear-update --decision {quoted_decision} --state-dir {quoted_state_dir}",
        );
        let reserve_fence = markdown_fence(&reserve_command);
        let _ = write!(
            prompt,
            "- Reserve Linear status update:\n\
             {reserve_fence}sh\n\
             {reserve_command}\n\
             {reserve_fence}\n"
        );
    }
    Ok(())
}

fn resolve_state_dir(state_root: &Path) -> Result<String, RunError> {
    if state_root.as_os_str().is_empty() {
        return Err(error("supervisor state directory path must not be empty"));
    }
    let resolved: Cow<'_, Path> = if state_root.is_absolute() {
        Cow::Borrowed(state_root)
    } else {
        let absolute: PathBuf = std::path::absolute(state_root).map_err(|failure| {
            error(format!(
                "cannot resolve supervisor state directory: {failure}"
            ))
        })?;
        Cow::Owned(absolute)
    };
    let text = resolved
        .to_str()
        .ok_or_else(|| error("supervisor state directory path must be valid UTF-8"))?;
    if text.contains('\0') {
        return Err(error(
            "supervisor state directory path must not contain NUL bytes",
        ));
    }
    Ok(text.to_owned())
}

fn shell_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn markdown_fence(content: &str) -> String {
    let longest = content
        .split(|ch| ch != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    "`".repeat(longest.max(2) + 1)
}

fn blank_line_separator(prompt: &str) -> &'static str {
    if prompt.is_empty() || prompt.ends_with("\n\n") {
        ""
    } else if prompt.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    }
}

#[cfg(test)]
mod tests {
    use std::{error::Error, path::Path};

    use super::{ExecutionContextScope, append_execution_context, shell_quote};

    #[test]
    fn shell_quote_keeps_metacharacters_and_single_quotes_literal() {
        assert_eq!(shell_quote("dec-123"), "'dec-123'");
        assert_eq!(
            shell_quote("/tmp/my's dir/$HOME/$(id)/`uname`;echo hi|cat"),
            "'/tmp/my'\\''s dir/$HOME/$(id)/`uname`;echo hi|cat'"
        );
    }

    #[test]
    fn appends_fenced_context_and_resolves_relative_state_dir() -> Result<(), Box<dyn Error>> {
        let mut linear_prompt = "Implement ACME-42.\n".to_owned();
        append_execution_context(
            &mut linear_prompt,
            "issue_start-abc123",
            Path::new("rel/state"),
            ExecutionContextScope::LinearTicket,
        )?;
        let expected_abs = std::path::absolute(Path::new("rel/state"))?;
        let expected_str = expected_abs.to_str().ok_or("utf8")?;
        assert!(
            linear_prompt.starts_with("Implement ACME-42.\n\nSupervisor execution context:\n"),
            "{linear_prompt}"
        );
        assert!(
            linear_prompt.contains("issue_start-abc123"),
            "{linear_prompt}"
        );
        assert!(linear_prompt.contains(expected_str), "{linear_prompt}");
        assert!(
            linear_prompt.contains(&format!(
                "agent-supervisor events question --decision 'issue_start-abc123' --state-dir '{expected_str}'"
            )),
            "{linear_prompt}"
        );
        assert!(
            linear_prompt.contains(&format!(
                "agent-supervisor events reserve-linear-update --decision 'issue_start-abc123' --state-dir '{expected_str}'"
            )),
            "{linear_prompt}"
        );

        let mut standard_prompt = "Review PR 7.\n".to_owned();
        append_execution_context(
            &mut standard_prompt,
            "review_requested-xyz",
            Path::new("rel/state"),
            ExecutionContextScope::Standard,
        )?;
        assert!(
            standard_prompt.contains(&format!(
                "agent-supervisor events question --decision 'review_requested-xyz' --state-dir '{expected_str}'"
            )),
            "{standard_prompt}"
        );
        assert!(
            !standard_prompt.contains("reserve-linear-update"),
            "{standard_prompt}"
        );
        Ok(())
    }

    #[test]
    fn lengthens_markdown_fences_for_paths_containing_triple_backticks()
    -> Result<(), Box<dyn Error>> {
        let mut prompt = "Task".to_owned();
        let hostile = Path::new("/tmp/a```b'c/state");
        append_execution_context(
            &mut prompt,
            "issue-1",
            hostile,
            ExecutionContextScope::LinearTicket,
        )?;
        assert!(
            prompt.contains("````text\n/tmp/a```b'c/state\n````"),
            "{prompt}"
        );
        assert!(
            prompt.contains(
                "````sh\nagent-supervisor events question --decision 'issue-1' --state-dir '/tmp/a```b'\\''c/state'\n````"
            ),
            "{prompt}"
        );
        assert!(
            prompt.contains(
                "````sh\nagent-supervisor events reserve-linear-update --decision 'issue-1' --state-dir '/tmp/a```b'\\''c/state'\n````"
            ),
            "{prompt}"
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_decision_id_and_empty_or_non_utf8_state_dir() {
        let mut prompt = String::new();
        assert!(
            append_execution_context(
                &mut prompt,
                "../bad",
                Path::new("/tmp/state"),
                ExecutionContextScope::Standard,
            )
            .is_err()
        );
        assert!(
            append_execution_context(
                &mut prompt,
                "issue-1",
                Path::new(""),
                ExecutionContextScope::Standard,
            )
            .is_err()
        );
        assert!(
            append_execution_context(
                &mut prompt,
                "issue-1",
                Path::new("/tmp/a\0b"),
                ExecutionContextScope::Standard,
            )
            .is_err()
        );

        #[cfg(unix)]
        {
            use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
            let invalid = Path::new(OsStr::from_bytes(b"/tmp/invalid-\xff-state"));
            assert!(
                append_execution_context(
                    &mut prompt,
                    "issue-1",
                    invalid,
                    ExecutionContextScope::Standard,
                )
                .is_err()
            );
        }
    }
}
