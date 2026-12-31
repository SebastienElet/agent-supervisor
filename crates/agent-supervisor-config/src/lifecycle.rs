use std::{collections::BTreeMap, fmt, path::PathBuf, str::FromStr};

use agent_supervisor_domain::{HerdrRuntime, NonEmptyText};
use agent_supervisor_planning::RepositoryPolicy;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{
        self, MapAccess, SeqAccess, Visitor,
        value::{MapAccessDeserializer, SeqAccessDeserializer},
    },
};

use super::{
    BotOverride, CapOverrides, ConfigError, ContextDefinition, OwnerOverride, RepositoryConfig,
    ReviewYieldPolicy, Step, WorkflowForge, fail,
};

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

fn deserialize_string_mode<'de, D>(deserializer: D) -> Result<GithubLifecycleMode, D::Error>
where
    D: Deserializer<'de>,
{
    struct LifecycleModeVisitor;

    impl Visitor<'_> for LifecycleModeVisitor {
        type Value = GithubLifecycleMode;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a string (\"legacy\", \"shadow\", or \"pilot\")")
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            value.parse().map_err(E::custom)
        }
    }

    deserializer.deserialize_str(LifecycleModeVisitor)
}

fn deserialize_string_runtime<'de, D>(deserializer: D) -> Result<HerdrRuntime, D::Error>
where
    D: Deserializer<'de>,
{
    struct HerdrRuntimeVisitor;

    impl Visitor<'_> for HerdrRuntimeVisitor {
        type Value = HerdrRuntime;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a string (\"tui\" or \"core\")")
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            value.parse().map_err(|_| {
                E::custom(format!(
                    "invalid herdr_runtime {value:?}; expected \"tui\" or \"core\""
                ))
            })
        }
    }

    deserializer.deserialize_str(HerdrRuntimeVisitor)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyRepositoryConfig {
    forge: WorkflowForge,
    #[serde(default = "crate::document::default_true")]
    collect: bool,
    #[serde(default)]
    checkout: Option<PathBuf>,
    #[serde(default)]
    policy: RepositoryPolicy,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    bot: Option<String>,
    #[serde(default)]
    exclude_destination_branches: Vec<NonEmptyText>,
    #[serde(default)]
    ci_fix_only_own_pull_requests: bool,
    #[serde(default)]
    exclude_ci_check_keys: Vec<NonEmptyText>,
    #[serde(default)]
    review_yield: ReviewYieldPolicy,
    #[serde(default)]
    workflows: Option<Vec<String>>,
    #[serde(default)]
    caps: CapOverrides,
    #[serde(default)]
    steps: BTreeMap<String, BTreeMap<String, Step>>,
    #[serde(default)]
    bots: BTreeMap<String, BotOverride>,
}

impl From<LegacyRepositoryConfig> for RepositoryConfig {
    fn from(value: LegacyRepositoryConfig) -> Self {
        Self {
            forge: value.forge,
            collect: value.collect,
            checkout: value.checkout,
            policy: value.policy,
            user: value.user,
            bot: value.bot,
            exclude_destination_branches: value.exclude_destination_branches,
            ci_fix_only_own_pull_requests: value.ci_fix_only_own_pull_requests,
            exclude_ci_check_keys: value.exclude_ci_check_keys,
            review_yield: value.review_yield,
            workflows: value.workflows,
            caps: value.caps,
            steps: value.steps,
            bots: value.bots,
            lifecycle_mode: GithubLifecycleMode::Legacy,
            herdr_runtime: HerdrRuntime::Tui,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NamedRepositoryConfig {
    forge: WorkflowForge,
    #[serde(default = "crate::document::default_true")]
    collect: bool,
    #[serde(default)]
    checkout: Option<PathBuf>,
    #[serde(default)]
    policy: RepositoryPolicy,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    bot: Option<String>,
    #[serde(default)]
    exclude_destination_branches: Vec<NonEmptyText>,
    #[serde(default)]
    ci_fix_only_own_pull_requests: bool,
    #[serde(default)]
    exclude_ci_check_keys: Vec<NonEmptyText>,
    #[serde(default)]
    review_yield: ReviewYieldPolicy,
    #[serde(default)]
    workflows: Option<Vec<String>>,
    #[serde(default)]
    caps: CapOverrides,
    #[serde(default)]
    steps: BTreeMap<String, BTreeMap<String, Step>>,
    #[serde(default)]
    bots: BTreeMap<String, BotOverride>,
    #[serde(default, deserialize_with = "deserialize_string_mode")]
    lifecycle_mode: GithubLifecycleMode,
    #[serde(default, deserialize_with = "deserialize_string_runtime")]
    herdr_runtime: HerdrRuntime,
}

impl From<NamedRepositoryConfig> for RepositoryConfig {
    fn from(value: NamedRepositoryConfig) -> Self {
        Self {
            forge: value.forge,
            collect: value.collect,
            checkout: value.checkout,
            policy: value.policy,
            user: value.user,
            bot: value.bot,
            exclude_destination_branches: value.exclude_destination_branches,
            ci_fix_only_own_pull_requests: value.ci_fix_only_own_pull_requests,
            exclude_ci_check_keys: value.exclude_ci_check_keys,
            review_yield: value.review_yield,
            workflows: value.workflows,
            caps: value.caps,
            steps: value.steps,
            bots: value.bots,
            lifecycle_mode: value.lifecycle_mode,
            herdr_runtime: value.herdr_runtime,
        }
    }
}

impl<'de> Deserialize<'de> for RepositoryConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RepositoryConfigVisitor;

        impl<'de> Visitor<'de> for RepositoryConfigVisitor {
            type Value = RepositoryConfig;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a repository configuration table or positional sequence")
            }

            fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                NamedRepositoryConfig::deserialize(MapAccessDeserializer::new(map)).map(Into::into)
            }

            fn visit_seq<A>(self, seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                LegacyRepositoryConfig::deserialize(SeqAccessDeserializer::new(seq)).map(Into::into)
            }
        }

        deserializer.deserialize_any(RepositoryConfigVisitor)
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct NamedContextDefinition {
    webhook: Option<String>,
    bot: Option<String>,
    bots: Vec<String>,
    worktrees: Vec<PathBuf>,
    workflows: Option<Vec<String>>,
    caps: CapOverrides,
    steps: BTreeMap<String, BTreeMap<String, Step>>,
    owners: BTreeMap<String, OwnerOverride>,
    repositories: BTreeMap<String, RepositoryConfig>,
}

impl From<NamedContextDefinition> for ContextDefinition {
    fn from(value: NamedContextDefinition) -> Self {
        Self {
            webhook: value.webhook,
            bot: value.bot,
            bots: value.bots,
            worktrees: value.worktrees,
            workflows: value.workflows,
            caps: value.caps,
            steps: value.steps,
            owners: value.owners,
            repositories: value.repositories,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PositionalContextDefinition {
    webhook: Option<String>,
    bot: Option<String>,
    bots: Vec<String>,
    worktrees: Vec<PathBuf>,
    workflows: Option<Vec<String>>,
    caps: CapOverrides,
    steps: BTreeMap<String, BTreeMap<String, Step>>,
    owners: BTreeMap<String, OwnerOverride>,
    repositories: BTreeMap<String, LegacyRepositoryConfig>,
}

impl From<PositionalContextDefinition> for ContextDefinition {
    fn from(value: PositionalContextDefinition) -> Self {
        Self {
            webhook: value.webhook,
            bot: value.bot,
            bots: value.bots,
            worktrees: value.worktrees,
            workflows: value.workflows,
            caps: value.caps,
            steps: value.steps,
            owners: value.owners,
            repositories: value
                .repositories
                .into_iter()
                .map(|(name, repo)| (name, repo.into()))
                .collect(),
        }
    }
}

impl<'de> Deserialize<'de> for ContextDefinition {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ContextDefinitionVisitor;

        impl<'de> Visitor<'de> for ContextDefinitionVisitor {
            type Value = ContextDefinition;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a context configuration table or positional sequence")
            }

            fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                NamedContextDefinition::deserialize(MapAccessDeserializer::new(map)).map(Into::into)
            }

            fn visit_seq<A>(self, seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                PositionalContextDefinition::deserialize(SeqAccessDeserializer::new(seq))
                    .map(Into::into)
            }
        }

        deserializer.deserialize_any(ContextDefinitionVisitor)
    }
}
