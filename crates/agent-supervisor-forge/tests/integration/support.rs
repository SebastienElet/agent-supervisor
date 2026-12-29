use std::{cell::RefCell, collections::VecDeque, error::Error};

use agent_supervisor_config::{Permission, WorkflowForge};
use agent_supervisor_domain::{CommitSha, RepositoryId};
use agent_supervisor_forge::{Evaluation, ForgePort, Target};
use agent_supervisor_process::command::{JsonCommandRunner, TextCommandRunner};
use serde_json::Value;

pub(crate) type TestResult = Result<(), Box<dyn Error>>;

pub(crate) const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
pub(crate) const FULL_SHA: &str = "a1b2c3d4e5f60123456789abcdef0123456789ab";
pub(crate) const SHORT_SHA: &str = "a1b2c3d4e5f6";

pub(crate) struct StubCommands {
    responses: RefCell<VecDeque<Value>>,
    pub calls: RefCell<Vec<Vec<String>>>,
}

impl StubCommands {
    pub(crate) fn new(responses: Vec<Value>) -> Self {
        Self {
            responses: RefCell::new(responses.into()),
            calls: RefCell::new(Vec::new()),
        }
    }
}

impl JsonCommandRunner for StubCommands {
    fn run(&self, _program: &str, args: &[String]) -> Result<Value, String> {
        self.calls.borrow_mut().push(args.to_vec());
        self.responses
            .borrow_mut()
            .pop_front()
            .ok_or_else(|| "unexpected command".to_owned())
    }
}

type JsonHandler = Box<dyn Fn(&str, &[String]) -> Result<Value, String>>;
type TextHandler = Box<dyn Fn(&str, &[String]) -> Result<String, String>>;

pub(crate) struct StubRunner {
    pub calls: RefCell<Vec<(String, Vec<String>)>>,
    json: JsonHandler,
    text: TextHandler,
}

impl StubRunner {
    pub(crate) fn with_handlers(json: JsonHandler, text: TextHandler) -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            json,
            text,
        }
    }

    pub(crate) fn json_only(json: JsonHandler) -> Self {
        Self::with_handlers(
            json,
            Box::new(|_, _| Err("unexpected text call".to_owned())),
        )
    }

    pub(crate) fn text_only(text: TextHandler) -> Self {
        Self::with_handlers(
            Box::new(|_, _| Err("unexpected json call".to_owned())),
            text,
        )
    }

    pub(crate) fn all_calls_have_flag(&self, flag: &str, value: &str) -> bool {
        self.calls
            .borrow()
            .iter()
            .all(|(_, args)| args.windows(2).any(|pair| pair == [flag, value]))
    }
}

impl JsonCommandRunner for StubRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, String> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        (self.json)(program, args)
    }
}

impl TextCommandRunner for StubRunner {
    fn run_text(&self, program: &str, args: &[String]) -> Result<String, String> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        (self.text)(program, args)
    }
}

pub(crate) fn repo() -> Result<RepositoryId, Box<dyn Error>> {
    Ok(RepositoryId::parse("acme-corp/service")?)
}

pub(crate) fn target() -> Target {
    Target {
        context: "work".into(),
        forge: WorkflowForge::Github,
        repository: "acme-corp/service".into(),
        number: 7,
        bot: "1001".into(),
    }
}

pub(crate) fn verdict() -> Result<Evaluation, Box<dyn Error>> {
    Ok(Evaluation {
        head: CommitSha::parse(SHA)?,
        needs_fix: false,
        changes: "Service fix".into(),
        tests: "Passed".into(),
        caveats: "None".into(),
    })
}

pub(crate) fn assert_publish_succeeds_and_privileged_writes_fail<F: ForgePort>(
    forge: &F,
    evaluation: &Evaluation,
) -> TestResult {
    forge.write(&target(), Permission::Publish, evaluation)?;
    for permission in [Permission::Approve, Permission::Merge] {
        assert!(forge.write(&target(), permission, evaluation).is_err());
    }
    Ok(())
}
