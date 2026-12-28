use std::{
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

use agent_supervisor_config::WorkflowForge;
use agent_supervisor_forge::Target;
use agent_supervisor_process::command::{
    JsonCommandRunner, SystemJsonCommandRunner, TextCommandRunner,
};
use serde_json::Value;

use super::{DispatchConfig, error};
use crate::run::RunError;

pub(super) fn review_worker_args(
    config: &DispatchConfig,
    target: &Target,
    state_root: &Path,
) -> Vec<String> {
    let mut args = vec!["review".to_owned()];
    if let Some(config_path) = &config.config_path {
        args.push("--config".to_owned());
        args.push(config_path.to_string_lossy().into_owned());
    } else {
        args.push("--config-dir".to_owned());
        args.push(config.config_dir.to_string_lossy().into_owned());
    }
    args.extend([
        "--context".to_owned(),
        target.context.clone(),
        "--forge".to_owned(),
        match target.forge {
            WorkflowForge::Github => "github".to_owned(),
            WorkflowForge::Bitbucket => "bitbucket".to_owned(),
        },
        "--repo".to_owned(),
        target.repository.clone(),
        "--bot".to_owned(),
        target.bot.clone(),
        "--pr".to_owned(),
        target.number.to_string(),
        "--state-dir".to_owned(),
        state_root.to_string_lossy().into_owned(),
    ]);
    if let Some(bkt_context) = &config.bkt_context {
        args.push("--bkt-context".to_owned());
        args.push(bkt_context.clone());
    }
    args
}

pub trait DispatchCommand {
    /// # Errors
    /// Returns execution, timeout, output or JSON errors without retrying mutations.
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError>;

    /// # Errors
    /// Returns execution, timeout, or output errors without retrying mutations.
    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError>;

    /// Spawns a detached non-blocking subprocess without waiting for its exit.
    ///
    /// # Errors
    /// Returns an error when launching the background command fails or is unsupported.
    fn spawn_detached(&self, program: &str, args: &[String]) -> Result<(), RunError> {
        let _ = (program, args);
        Err(error("detached process launch is not configured"))
    }
}

pub struct SystemDispatchCommand {
    pub timeout: Duration,
}

impl DispatchCommand for SystemDispatchCommand {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        SystemJsonCommandRunner {
            timeout: self.timeout,
        }
        .run(program, args)
        .map_err(error)
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        SystemJsonCommandRunner {
            timeout: self.timeout,
        }
        .run_text(program, args)
        .map_err(error)
    }

    fn spawn_detached(&self, program: &str, args: &[String]) -> Result<(), RunError> {
        let _child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| error(format!("failed to launch `{program}`: {err}")))?;
        Ok(())
    }
}

pub struct CommandRunnerBridge<'a>(pub &'a dyn DispatchCommand);

impl JsonCommandRunner for CommandRunnerBridge<'_> {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, String> {
        self.0.run(program, args).map_err(|err| {
            if let RunError::WakeupDispatch { message } = err {
                message
            } else {
                err.to_string()
            }
        })
    }
}

impl TextCommandRunner for CommandRunnerBridge<'_> {
    fn run_text(&self, program: &str, args: &[String]) -> Result<String, String> {
        self.0.run_text(program, args).map_err(|err| {
            if let RunError::WakeupDispatch { message } = err {
                message
            } else {
                err.to_string()
            }
        })
    }
}
