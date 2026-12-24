use std::{collections::BTreeMap, num::NonZeroU32, path::PathBuf};

use serde::Deserialize;

use agent_supervisor_domain::RepositoryId;

pub const DEFAULT_COMPLETION_CONFIRM_SECS: u32 = 300;

fn default_completion_confirm_secs() -> NonZeroU32 {
    NonZeroU32::new(DEFAULT_COMPLETION_CONFIRM_SECS).unwrap_or(NonZeroU32::MIN)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchConfig {
    pub config_dir: PathBuf,
    pub context: String,
    pub bot: Option<String>,
    pub repositories: BTreeMap<RepositoryId, PathBuf>,
    #[serde(default = "default_completion_confirm_secs")]
    pub completion_confirm_secs: NonZeroU32,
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
    use super::*;

    #[test]
    fn completion_confirm_secs_uses_documented_default_and_rejects_invalid_values()
    -> Result<(), Box<dyn std::error::Error>> {
        let omitted: DispatchConfig = toml::from_str(
            r#"
            config_dir = "/tmp/config"
            context = "work"
            [repositories]
            "acme-corp/service" = "/tmp/checkout"
            "#,
        )?;
        assert_eq!(
            omitted.completion_confirm_secs.get(),
            DEFAULT_COMPLETION_CONFIRM_SECS
        );

        let custom: DispatchConfig = toml::from_str(
            r#"
            config_dir = "/tmp/config"
            context = "work"
            completion_confirm_secs = 120
            [repositories]
            "acme-corp/service" = "/tmp/checkout"
            "#,
        )?;
        assert_eq!(custom.completion_confirm_secs.get(), 120);

        for invalid in [
            "completion_confirm_secs = 0",
            "completion_confirm_secs = -5",
            "completion_confirm_secs = \"300\"",
            "completion_confirm_secs = 4294967296",
        ] {
            let body = format!(
                "config_dir = \"/tmp/config\"\ncontext = \"work\"\n{invalid}\n[repositories]\n\"acme-corp/service\" = \"/tmp/checkout\"\n"
            );
            assert!(
                toml::from_str::<DispatchConfig>(&body).is_err(),
                "expected invalid dispatch config to fail: {invalid}"
            );
        }
        Ok(())
    }
}
