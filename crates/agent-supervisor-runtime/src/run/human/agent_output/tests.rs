use agent_supervisor_domain::NonEmptyText;

use super::extract::{AgentKind, extract_message};

#[test]
fn keeps_a_claude_question_after_rendered_table_rows() {
    let output = concat!(
        "⏺ I compared the choices.\n",
        "  ┌────────┐\n",
        "  │ Option │\n",
        "  ├────────┤\n",
        "  │ A      │\n",
        "  └────────┘\n",
        "  Which option should I use?\n",
        "✻ Finished\n",
        "──────────\n",
        "❯ Suggested prompt\n",
    );
    assert_eq!(
        extract_message(AgentKind::Claude, output)
            .as_ref()
            .map(NonEmptyText::as_str),
        Some("I compared the choices. Which option should I use?")
    );
}

#[test]
fn extracts_the_last_agent_message_without_interface_or_credentials() {
    let output = concat!(
        "› Initial user prompt\n",
        "• An earlier answer.\n",
        "• Ran example-tool\n",
        "  command output\n",
        "• The next step is ready.\n",
        "  Authorization: Bearer generic-example-value\n",
        "  Password = \"example password\"\n",
        "  apiKey: smallvalue\n",
        "  -----BEGIN PRIVATE KEY-----\n",
        "  mockmaterial\n",
        "  -----END PRIVATE KEY-----\n",
        "  Should I use https://example.invalid/path?q=example or keep the current option?\n",
        "╭───────────────────╮\n",
        "› Suggested prompt\n",
        "context left: 80%\n",
    );
    assert_eq!(
        extract_message(AgentKind::Codex, output)
            .as_ref()
            .map(NonEmptyText::as_str),
        Some(
            "The next step is ready. [redacted] [redacted] [redacted] [redacted] Should I use [redacted] or keep the current option?"
        )
    );
}

#[test]
fn preserves_the_full_claude_response_after_redaction() {
    let text = format!(
        "⏺ {}\nAccess token: generic-example-value\nWhich environment should I use?\n✻ Finished in 2s",
        "réponse ".repeat(300)
    );
    let message = extract_message(AgentKind::Claude, &text);
    let value = message.as_ref().map_or("", NonEmptyText::as_str);
    assert!(value.ends_with("Which environment should I use?"));
    assert!(!value.contains("generic-example-value"));
    assert!(value.starts_with(&"réponse ".repeat(300)));
}

#[test]
fn rejects_output_without_an_identifiable_agent_response() {
    for text in [
        "› Input only\n──\ncontext left: 50%",
        "• Earlier answer\n• Ran example-tool\ncommand output",
        "• Password = generic-example-value",
        "• Invalid \u{1b}[0m response",
    ] {
        assert_eq!(extract_message(AgentKind::Codex, text), None, "{text}");
    }
}

#[test]
fn masks_tokens_in_prose_and_schemeless_urls() {
    let text = "• Should I rotate ghp_demo for [example](/protected/example)?";
    assert_eq!(
        extract_message(AgentKind::Codex, text)
            .as_ref()
            .map(NonEmptyText::as_str),
        Some("Should I rotate [redacted] for [redacted]?")
    );
}
