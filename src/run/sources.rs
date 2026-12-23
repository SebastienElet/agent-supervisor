use std::{
    fs, io,
    path::{Path, PathBuf},
};

use serde::Deserialize;

use crate::{budget::BudgetPolicy, config::WorkflowConfig};

use super::{RunArgs, RunError};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RunSources {
    pub planning: crate::plan::PlanPolicy,
    pub dispatch: Option<super::dispatch::DispatchConfig>,
    pub incidents: Option<crate::incidents::PublicationConfig>,
    pub github_repos: Vec<String>,
    #[serde(skip)]
    pub cleanup_repos: Vec<String>,
    #[serde(skip)]
    pub config_dir: Option<PathBuf>,
    pub bitbucket_repos: Vec<String>,
    pub bitbucket_discover: bool,
    pub linear_team: Option<String>,
    pub linear_workspace: Option<String>,
    pub linear_assignee_id: Option<String>,
    #[serde(rename = "contexts")]
    pub _workflow_contexts: crate::config::SourceContexts,
}

impl RunSources {
    pub fn load(args: &RunArgs) -> Result<Self, RunError> {
        let path = args.config.clone().map_or_else(
            || {
                std::env::var_os("HOME")
                    .map(|home| PathBuf::from(home).join(".config/agent-supervisor/sources.json"))
                    .ok_or_else(|| RunError::SourceConfig {
                        message: "HOME is unavailable; supply --config PATH".to_owned(),
                    })
            },
            Ok,
        )?;
        let mut sources: Self = match fs::read_to_string(&path) {
            Ok(body) => serde_json::from_str(&body).map_err(|error| RunError::SourceConfig {
                message: format!("{}: {error}", path.display()),
            })?,
            Err(error) if args.config.is_none() && error.kind() == io::ErrorKind::NotFound => {
                Self::default()
            }
            Err(error) => {
                return Err(RunError::SourceConfig {
                    message: format!("cannot read {}: {error}", path.display()),
                });
            }
        };
        let config_dir = path.parent().map(|parent| {
            if parent.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                parent.to_path_buf()
            }
        });
        sources.config_dir = config_dir;
        sources.cleanup_repos.clone_from(&sources.github_repos);
        sources.github_repos.extend(args.repos.iter().cloned());
        sources
            .bitbucket_repos
            .extend(args.bitbucket.bitbucket_repos.iter().cloned());
        sources.bitbucket_discover |= args.bitbucket.bitbucket_discover;
        sources.linear_team = args.linear_team.clone().or(sources.linear_team);
        sources.linear_workspace = args.linear_workspace.clone().or(sources.linear_workspace);
        sources.linear_assignee_id = args
            .linear_assignee_id
            .clone()
            .or(sources.linear_assignee_id);
        if sources.github_repos.is_empty()
            && sources.bitbucket_repos.is_empty()
            && !sources.bitbucket_discover
            && sources.linear_team.is_none()
        {
            return Err(RunError::InvalidConfig {
                reason: "select --repo, --bitbucket-repo, --bitbucket-discover or --linear-team, or configure sources",
            });
        }
        if !sources.github_repos.is_empty() && sources.linear_team.is_some() {
            return Err(RunError::InvalidConfig {
                reason: "GitHub repositories and a Linear team cannot be combined",
            });
        }
        if sources.linear_team.is_none()
            && (sources.linear_workspace.is_some() || sources.linear_assignee_id.is_some())
        {
            return Err(RunError::InvalidConfig {
                reason: "Linear workspace and assignee require a Linear team",
            });
        }
        let caps = sources.planning.caps;
        if [
            caps.active_agents,
            caps.open_tasks,
            caps.active_per_repo,
            caps.new_starts_per_pass,
        ]
        .contains(&0)
            || sources.planning.repositories.values().any(|rule| {
                rule.active_cap == Some(0)
                    || rule.policy != crate::plan::RepositoryPolicy::Observe
                        && rule.user.as_ref().is_none_or(|user| user.trim().is_empty())
            })
        {
            return Err(RunError::SourceConfig {
                message: "planning caps must be positive and dispatch policies require a user"
                    .to_owned(),
            });
        }
        sources.cleanup_repos.retain(|repo| {
            sources.planning.repositories.iter().any(|(id, rule)| {
                id.as_str() == repo && rule.policy != crate::plan::RepositoryPolicy::Observe
            })
        });
        Ok(sources)
    }

    pub(super) fn configure_workflow_policies(
        &mut self,
        budget: &mut BudgetPolicy,
    ) -> Result<(), RunError> {
        if let Some(config) = &self.dispatch {
            config.configure_policies(&mut self.planning, budget)
        } else if let Some(config_dir) = self.config_dir.as_deref() {
            load_optional_workflow_budget(config_dir, budget)
        } else {
            Ok(())
        }
    }
}

fn load_optional_workflow_budget(
    config_dir: &Path,
    budget: &mut BudgetPolicy,
) -> Result<(), RunError> {
    let workflow_path = config_dir.join("workflows.toml");
    match fs::symlink_metadata(&workflow_path) {
        Ok(_) => {
            let loaded =
                WorkflowConfig::load(config_dir).map_err(|failure| RunError::SourceConfig {
                    message: failure.to_string(),
                })?;
            if let Some(limit) = loaded.max_grok_bot_usage_percent() {
                *budget = budget
                    .with_max_grok_bot_usage_percent(limit)
                    .map_err(RunError::Budget)?;
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(RunError::SourceConfig {
            message: format!("cannot inspect {}: {error}", workflow_path.display()),
        }),
    }
}
