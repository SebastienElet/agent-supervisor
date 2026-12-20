use std::{
    error::Error,
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor::config::{Forge, ResolvedWorkflowConfig, WorkflowConfig};

pub const SOURCES: &str = r#"{
  "github_repos": ["acme-corp/api", "acme-corp/web"],
  "contexts": {
    "work": {
      "github": {"repos": ["acme-corp/api", "acme-corp/web"], "bots": ["work-bot"]},
      "bitbucket": {"repos": ["acme-corp/api"], "bots": ["work-bot"]}
    },
    "personal": {"github": {"repos": ["acme-corp/api"], "bots": ["work-bot"]}}
  }
}"#;

pub const BASE: &str = r#"
version = 1
skills = ["implement", "review"]

[global]
prohibited = ["merge"]
[global.caps]
active_agents = 3
open_tasks = 6
active_per_repo = 1
new_starts_per_pass = 1
[global.defaults]
workflows = ["ticket"]

[workflows.ticket.steps.start]
on = ["ticket_ready"]
when = ["assigned"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo", "ticket.id"]
required_variables = ["repo"]
next = { pr_opened = "wait_ci", blocked = "human" }

[workflows.ticket.steps.wait_ci]
on = ["pr_opened"]
priority = 80
action = "wait"
next = { ci_failed = "start", blocked = "human" }
max_visits = 3

[workflows.ticket.steps.human]
on = ["blocked"]
priority = 0
action = "human"
"#;

pub struct Harness(pub PathBuf);

impl Harness {
    pub fn new() -> Result<Self, Box<dyn Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "supervisor-workflows-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("prompts"))?;
        let harness = Self(root);
        fs::write(harness.0.join("sources.json"), SOURCES)?;
        harness.write(BASE)?;
        fs::write(
            harness.0.join("prompts/start.md"),
            "Implement {{ticket.id}} in {{repo}}.",
        )?;
        fs::write(harness.0.join("prompts/api.md"), "Review {{repo}}.")?;
        Ok(harness)
    }

    pub fn write(&self, body: &str) -> Result<(), Box<dyn Error>> {
        fs::write(self.0.join("workflows.toml"), body)?;
        Ok(())
    }

    pub fn load(&self) -> Result<WorkflowConfig, agent_supervisor::config::ConfigError> {
        WorkflowConfig::load(&self.0)
    }

    pub fn resolve(&self) -> Result<ResolvedWorkflowConfig, agent_supervisor::config::ConfigError> {
        self.load()?
            .resolve("work", Forge::Github, "acme-corp/api", Some("work-bot"))
    }

    pub fn cli(&self) -> Result<Output, Box<dyn Error>> {
        Ok(Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["validate", "--config-dir"])
            .arg(&self.0)
            .output()?)
    }

    pub fn rejects(&self, diagnostic: &str) -> Result<(), Box<dyn Error>> {
        let result = self.resolve();
        assert!(result.is_err(), "resolver accepted invalid configuration");
        let message = result.err().ok_or("expected resolver error")?.to_string();
        assert!(
            message.contains(diagnostic),
            "expected {diagnostic:?}: {message}"
        );
        let output = self.cli()?;
        assert!(
            !output.status.success(),
            "validate accepted invalid configuration"
        );
        let message = String::from_utf8(output.stderr)?;
        assert!(
            message.contains(diagnostic),
            "expected {diagnostic:?}: {message}"
        );
        assert!(output.stdout.is_empty());
        Ok(())
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
