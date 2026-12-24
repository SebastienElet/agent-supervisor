use std::{cell::RefCell, path::Path};

use agent_supervisor_process::{
    command::JsonCommandRunner,
    herdr::{AgentStartRequest, HerdrCliAdapter, HerdrControlPort},
};
use serde_json::{Value, json};

#[derive(Default)]
struct RecordingRunner {
    calls: RefCell<Vec<(String, Vec<String>)>>,
}

impl JsonCommandRunner for RecordingRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, String> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        Ok(json!({ "ok": true }))
    }
}

struct StartCase<'a> {
    name: &'a str,
    kind: &'a str,
    model: Option<&'a str>,
    settings: Option<&'a Path>,
    passthrough: &'a [&'a str],
}

#[test]
fn start_agent_omits_model_flag_when_model_is_absent_and_preserves_settings()
-> Result<(), Box<dyn std::error::Error>> {
    let settings = Path::new("/opt/work-bot/claude.json");
    let cases = [
        StartCase {
            name: "work-bot-1",
            kind: "codex",
            model: None,
            settings: None,
            passthrough: &[],
        },
        StartCase {
            name: "work-bot-2",
            kind: "agy",
            model: Some("gemini-4-neon-high"),
            settings: None,
            passthrough: &["--", "--model", "gemini-4-neon-high"],
        },
        StartCase {
            name: "work-bot-3",
            kind: "claude",
            model: None,
            settings: Some(settings),
            passthrough: &["--", "--settings", "/opt/work-bot/claude.json"],
        },
        StartCase {
            name: "work-bot-4",
            kind: "claude",
            model: Some("qwen3-coder"),
            settings: Some(settings),
            passthrough: &[
                "--",
                "--model",
                "qwen3-coder",
                "--settings",
                "/opt/work-bot/claude.json",
            ],
        },
    ];

    for case in cases {
        let runner = RecordingRunner::default();
        let adapter = HerdrCliAdapter { commands: &runner };
        adapter.start_agent(&AgentStartRequest {
            name: case.name,
            kind: case.kind,
            pane_id: "w1:p1",
            model: case.model,
            settings: case.settings,
        })?;
        let mut expected = vec![
            "agent",
            "start",
            case.name,
            "--kind",
            case.kind,
            "--pane",
            "w1:p1",
            "--timeout",
            "10000",
        ];
        expected.extend_from_slice(case.passthrough);
        let calls = runner.calls.borrow();
        let (program, args) = calls.first().ok_or("expected herdr start call")?;
        assert_eq!(program, "herdr");
        assert_eq!(args, &expected);
    }

    Ok(())
}
