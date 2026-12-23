mod cli;

pub use agent_supervisor_forge::{
    CodexAgent, CodingAgent, Evaluation, ForgePort, Outcome, Progress, Result, Snapshot, Target,
    advance,
};
pub use cli::{PrFixArgs, run_cli};

use agent_supervisor_process::command::JsonCommandRunner;
use serde_json::Value;

use crate::{config::Permission, run::dispatch::DispatchCommand};

struct DispatchCommandAdapter<'a>(&'a dyn DispatchCommand);

impl JsonCommandRunner for DispatchCommandAdapter<'_> {
    fn run(&self, program: &str, args: &[String]) -> Result<Value> {
        self.0.run(program, args).map_err(|e| e.to_string())
    }
}

pub struct Github<'a> {
    pub commands: &'a dyn DispatchCommand,
}

impl ForgePort for Github<'_> {
    fn snapshot(&self, target: &Target) -> Result<Snapshot> {
        let runner = DispatchCommandAdapter(self.commands);
        agent_supervisor_forge::Github { commands: &runner }.snapshot(target)
    }

    fn write(&self, target: &Target, permission: Permission, verdict: &Evaluation) -> Result<()> {
        let runner = DispatchCommandAdapter(self.commands);
        agent_supervisor_forge::Github { commands: &runner }.write(target, permission, verdict)
    }
}

pub struct Bitbucket<'a> {
    pub commands: &'a dyn DispatchCommand,
    pub context: &'a str,
}

impl ForgePort for Bitbucket<'_> {
    fn snapshot(&self, target: &Target) -> Result<Snapshot> {
        let runner = DispatchCommandAdapter(self.commands);
        agent_supervisor_forge::Bitbucket {
            commands: &runner,
            context: self.context,
        }
        .snapshot(target)
    }

    fn write(&self, target: &Target, permission: Permission, verdict: &Evaluation) -> Result<()> {
        let runner = DispatchCommandAdapter(self.commands);
        agent_supervisor_forge::Bitbucket {
            commands: &runner,
            context: self.context,
        }
        .write(target, permission, verdict)
    }
}
