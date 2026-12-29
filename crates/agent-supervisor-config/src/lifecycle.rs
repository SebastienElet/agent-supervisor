use std::{collections::BTreeMap, fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use super::{ConfigError, fail};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GithubLifecycleMode {
    #[default]
    Legacy,
    Shadow,
    Pilot,
}

impl GithubLifecycleMode {
    #[must_use]
    pub const fn is_legacy(&self) -> bool {
        matches!(self, Self::Legacy)
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Shadow => "shadow",
            Self::Pilot => "pilot",
        }
    }
}

impl fmt::Display for GithubLifecycleMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for GithubLifecycleMode {
    type Err = ConfigError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "legacy" => Ok(Self::Legacy),
            "shadow" => Ok(Self::Shadow),
            "pilot" => Ok(Self::Pilot),
            other => fail(format!(
                "invalid lifecycle_mode {other:?}; expected \"legacy\", \"shadow\", or \"pilot\""
            )),
        }
    }
}

pub(crate) fn extract_github_lifecycle_modes(
    table: &mut toml::Table,
    file_name: &str,
) -> Result<BTreeMap<String, GithubLifecycleMode>, ConfigError> {
    let mut modes = BTreeMap::new();
    let Some(contexts) = table
        .get_mut("contexts")
        .and_then(toml::Value::as_table_mut)
    else {
        return Ok(modes);
    };
    for (_, context) in contexts.iter_mut() {
        let Some(repositories) = context
            .as_table_mut()
            .and_then(|ctx| ctx.get_mut("repositories"))
            .and_then(toml::Value::as_table_mut)
        else {
            continue;
        };
        for (repo_name, repo_value) in repositories.iter_mut() {
            let Some(repo_table) = repo_value.as_table_mut() else {
                continue;
            };
            let Some(raw_mode) = repo_table.remove("lifecycle_mode") else {
                continue;
            };
            let Some(mode_str) = raw_mode.as_str() else {
                return fail(format!(
                    "{file_name}: repository {repo_name:?}: lifecycle_mode must be a string (\"legacy\", \"shadow\", or \"pilot\")"
                ));
            };
            let parsed = mode_str.parse::<GithubLifecycleMode>().map_err(|err| {
                ConfigError(format!("{file_name}: repository {repo_name:?}: {err}"))
            })?;
            if !parsed.is_legacy() {
                modes.insert(repo_name.clone(), parsed);
            }
        }
    }
    Ok(modes)
}
