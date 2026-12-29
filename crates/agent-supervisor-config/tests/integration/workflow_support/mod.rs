use std::{error::Error, fs};

use agent_supervisor_config::{ConfigError, ResolvedWorkflowConfig, WorkflowConfig, WorkflowForge};

use crate::temp::TempDir;
pub(crate) use crate::workflow_fixtures::{
    BASE_WORKFLOW_TOML as BASE, CONTEXT_OVERRIDE_TOML, EXACT_BOT_OVERRIDE_TOML,
    OWNER_OVERRIDE_TOML, expected_override_fields, ordered_profile_list_toml,
    single_profile_override_toml, write_base_workflow_dir,
};

pub(crate) struct Harness(pub TempDir);

impl Harness {
    pub(crate) fn new() -> Result<Self, Box<dyn Error>> {
        let root = TempDir::new("workflows")?;
        write_base_workflow_dir(root.path())?;
        Ok(Self(root))
    }

    pub(crate) fn write(&self, body: &str) -> Result<(), Box<dyn Error>> {
        fs::write(self.0.join("config.toml"), body)?;
        Ok(())
    }

    pub(crate) fn load(&self) -> Result<WorkflowConfig, ConfigError> {
        WorkflowConfig::load(self.0.path())
    }

    pub(crate) fn resolve(&self) -> Result<ResolvedWorkflowConfig, ConfigError> {
        self.load()?.resolve(
            "work",
            WorkflowForge::Github,
            "acme-corp/api",
            Some("work-bot"),
        )
    }

    pub(crate) fn rejects(&self, diagnostic: &str) -> Result<(), Box<dyn Error>> {
        let result = self.resolve();
        assert!(result.is_err(), "resolver accepted invalid configuration");
        let message = result.err().ok_or("expected resolver error")?.to_string();
        assert!(
            message.contains(diagnostic),
            "expected {diagnostic:?}: {message}"
        );
        Ok(())
    }
}
