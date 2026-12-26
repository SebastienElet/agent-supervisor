use agent_supervisor_collect::bitbucket::{
    BitbucketConfig, BitbucketEdition, DEFAULT_MAX_REQUESTS_PER_PASS, DEFAULT_POLL_INTERVAL_SECS,
    DEFAULT_REQUESTS_PER_HOUR,
};
use agent_supervisor_collect::linear::{LinearConfig, LinearError};

use super::{RunError, RunSources, SourceOverrides};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BitbucketSourceConfig {
    pub bkt_context: Option<String>,
    pub poll_interval_secs: Option<u64>,
    pub requests_per_hour: Option<u64>,
    pub max_requests_per_pass: Option<u64>,
}

impl BitbucketSourceConfig {
    pub(super) fn from_settings(
        settings: Option<&agent_supervisor_config::BitbucketSettings>,
    ) -> Self {
        settings.map_or_else(Self::default, |bb| Self {
            bkt_context: bb.bkt_context.clone(),
            poll_interval_secs: bb.poll_interval_secs,
            requests_per_hour: bb.requests_per_hour,
            max_requests_per_pass: bb.max_requests_per_pass,
        })
    }

    pub(super) fn apply_overrides(&mut self, overrides: &SourceOverrides) {
        self.bkt_context = overrides
            .bitbucket_bkt_context
            .clone()
            .or_else(|| self.bkt_context.take());
        self.poll_interval_secs = overrides
            .bitbucket_poll_interval_secs
            .or(self.poll_interval_secs);
        self.requests_per_hour = overrides
            .bitbucket_requests_per_hour
            .or(self.requests_per_hour);
        self.max_requests_per_pass = overrides
            .bitbucket_max_requests_per_pass
            .or(self.max_requests_per_pass);
    }

    pub(super) fn validate(&self) -> Result<(), RunError> {
        if let Some(context) = &self.bkt_context
            && context.trim().is_empty()
        {
            return Err(RunError::SourceConfig {
                message: "bitbucket.bkt_context must not be empty".to_owned(),
            });
        }
        if self.poll_interval_secs.is_some()
            || self.requests_per_hour.is_some()
            || self.max_requests_per_pass.is_some()
        {
            BitbucketConfig::validate_polling(
                BitbucketEdition::Cloud,
                self.poll_interval_secs
                    .unwrap_or(DEFAULT_POLL_INTERVAL_SECS),
                self.requests_per_hour.unwrap_or(DEFAULT_REQUESTS_PER_HOUR),
                self.max_requests_per_pass
                    .unwrap_or(DEFAULT_MAX_REQUESTS_PER_PASS),
            )
            .map_err(RunError::Bitbucket)?;
        }
        Ok(())
    }
}

impl RunSources {
    /// Resolves the Linear collector configuration.
    ///
    /// # Errors
    /// Returns an error if a required assignee ID is missing or a source setting is malformed.
    pub fn linear_config(&self) -> Result<Option<LinearConfig>, RunError> {
        let settings = &self.linear_settings;
        let config = if settings.discover {
            let teams = self
                .linear_team
                .clone()
                .map_or_else(|| settings.teams.clone(), |team| vec![team]);
            let assignee = self.linear_assignee_id.clone().ok_or_else(|| {
                RunError::Linear(LinearError::new("Linear discovery requires an assignee ID"))
            })?;
            LinearConfig::discovery(teams, assignee).map_err(RunError::Linear)?
        } else if let Some(team) = &self.linear_team {
            let mut config = LinearConfig::new(team.clone()).map_err(RunError::Linear)?;
            if let Some(assignee) = &self.linear_assignee_id {
                config = config
                    .with_assignee_id(assignee.clone())
                    .map_err(RunError::Linear)?;
            }
            config
        } else {
            return Ok(None);
        };
        let config = if let Some(workspace) = &self.linear_workspace {
            config
                .with_workspace(workspace.clone())
                .map_err(RunError::Linear)?
        } else {
            config
        };
        Ok(Some(config.with_exclusions(
            settings.exclude_tickets.clone(),
            settings.exclude_labels.clone(),
        )))
    }
}
