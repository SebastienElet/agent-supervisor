use std::{
    collections::BTreeMap,
    num::NonZeroU32,
    path::{Path, PathBuf},
};

use agent_supervisor_config::{
    DEFAULT_COMPLETION_CONFIRM_SECS as CONFIG_DEFAULT_COMPLETION_CONFIRM_SECS, HerdrRuntime,
    WorkflowConfig, WorkflowForge,
};
use agent_supervisor_domain::RepositoryId;

use crate::run::RunError;

pub const DEFAULT_COMPLETION_CONFIRM_SECS: u32 = CONFIG_DEFAULT_COMPLETION_CONFIRM_SECS;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchRepository {
    pub context: String,
    pub forge: WorkflowForge,
    pub bot: Option<String>,
    pub user: Option<String>,
    pub checkout: PathBuf,
    pub herdr_runtime: HerdrRuntime,
}

impl DispatchRepository {
    #[must_use]
    pub fn assignee(&self) -> Option<&str> {
        self.bot.as_deref().or(self.user.as_deref())
    }

    #[must_use]
    pub(super) fn linear_assignee(&self) -> Option<&str> {
        self.user.as_deref().or(self.bot.as_deref())
    }
}

#[derive(Debug, Clone)]
pub struct DispatchConfig {
    pub config_dir: PathBuf,
    pub config_path: Option<PathBuf>,
    pub repositories: BTreeMap<RepositoryId, DispatchRepository>,
    pub completion_confirm_secs: NonZeroU32,
    pub bkt_context: Option<String>,
    pub linear_workspace: Option<String>,
}

impl DispatchConfig {
    /// Loads the trusted `config.toml` (or explicit config file) backing this dispatch setup.
    ///
    /// # Errors
    /// Returns [`RunError::WakeupDispatch`] if the configuration cannot be read or fails validation.
    pub fn load_config(&self) -> Result<WorkflowConfig, RunError> {
        let loaded = self.config_path.as_ref().map_or_else(
            || WorkflowConfig::load_dir_for_run(&self.config_dir),
            |path| WorkflowConfig::load_file(path),
        );
        loaded.map_err(|failure| super::error(failure.to_string()))
    }

    #[must_use]
    pub fn entry(&self, repository: &RepositoryId) -> Option<&DispatchRepository> {
        self.repositories.get(repository)
    }

    #[must_use]
    pub fn checkout(&self, repository: &RepositoryId) -> Option<&Path> {
        self.repositories
            .get(repository)
            .map(|entry| entry.checkout.as_path())
    }
}

pub use agent_supervisor_store::planning::Execution;

#[derive(Debug, Clone)]
pub struct Session {
    pub terminal_id: String,
    pub pane_id: String,
    pub agent: Option<String>,
    pub status: String,
    pub state_change_seq: u64,
    pub completion_seq: Option<u64>,
    pub managed: bool,
}

impl Session {
    pub(super) fn started(&self, execution: &Execution) -> bool {
        self.terminal_id == execution.terminal_id
            && (self.state_change_seq > execution.before_seq
                && matches!(self.status.as_str(), "working" | "blocked")
                || self.completion_seq > execution.before_completion)
    }
}

#[cfg(test)]
mod tests {
    use agent_supervisor_config::DispatchSettings;

    use super::*;

    #[test]
    fn completion_confirm_secs_uses_documented_default_and_rejects_invalid_values()
    -> Result<(), Box<dyn std::error::Error>> {
        let omitted: DispatchSettings = toml::from_str("")?;
        assert_eq!(
            omitted.completion_confirm_secs.get(),
            DEFAULT_COMPLETION_CONFIRM_SECS
        );

        let custom: DispatchSettings = toml::from_str("completion_confirm_secs = 120\n")?;
        assert_eq!(custom.completion_confirm_secs.get(), 120);

        for invalid in [
            "completion_confirm_secs = 0",
            "completion_confirm_secs = -5",
            "completion_confirm_secs = \"300\"",
            "completion_confirm_secs = 4294967296",
        ] {
            assert!(
                toml::from_str::<DispatchSettings>(invalid).is_err(),
                "expected invalid dispatch settings to fail: {invalid}"
            );
        }
        Ok(())
    }
}
