use std::{cell::RefCell, collections::VecDeque, error::Error};

use agent_supervisor_config::{Permission, WorkflowForge};
use agent_supervisor_domain::CommitSha;
use agent_supervisor_forge::{Bitbucket, Evaluation, ForgePort, Github, Target};
use agent_supervisor_process::command::JsonCommandRunner;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn Error>>;
const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct StubCommands {
    responses: RefCell<VecDeque<Value>>,
    calls: RefCell<Vec<Vec<String>>>,
}

impl StubCommands {
    fn new(responses: Vec<Value>) -> Self {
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

fn target() -> Target {
    Target {
        context: "work".into(),
        forge: WorkflowForge::Github,
        repository: "acme-corp/service".into(),
        number: 7,
        bot: "1001".into(),
    }
}

fn verdict() -> Result<Evaluation, Box<dyn Error>> {
    Ok(Evaluation {
        head: CommitSha::parse(SHA)?,
        needs_fix: false,
        changes: "Service fix".into(),
        tests: "Passed".into(),
        caveats: "None".into(),
    })
}

#[test]
fn github_adapter_enforces_revision_binding_and_rejects_mismatched_confirmation() -> TestResult {
    let commands = StubCommands::new(vec![
        json!({"commit_id": SHA, "state": "COMMENTED"}),
        json!({"commit_id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "state": "APPROVED"}),
        json!({"merged": false}),
    ]);
    let forge = Github {
        commands: &commands,
    };
    let evaluation = verdict()?;
    forge.write(&target(), Permission::Publish, &evaluation)?;
    assert!(
        forge
            .write(&target(), Permission::Approve, &evaluation)
            .is_err()
    );
    assert!(
        forge
            .write(&target(), Permission::Merge, &evaluation)
            .is_err()
    );
    Ok(())
}

#[test]
fn bitbucket_adapter_allows_commit_comment_and_refuses_approve_or_merge() -> TestResult {
    let commands = StubCommands::new(vec![json!({"id": 42})]);
    let forge = Bitbucket {
        commands: &commands,
        context: "work",
    };
    let evaluation = verdict()?;
    forge.write(&target(), Permission::Publish, &evaluation)?;
    assert!(
        forge
            .write(&target(), Permission::Approve, &evaluation)
            .is_err()
    );
    assert!(
        forge
            .write(&target(), Permission::Merge, &evaluation)
            .is_err()
    );
    Ok(())
}
