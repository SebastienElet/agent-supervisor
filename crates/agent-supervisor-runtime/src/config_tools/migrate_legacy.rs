use std::{
    collections::BTreeMap,
    num::NonZeroU32,
    path::{Path, PathBuf},
};

use agent_supervisor_config::{
    BitbucketSettings, BudgetConfig, CapOverrides, ConfigDocument, DecisionRetryPolicy,
    DefaultSettings, DispatchSettings, LinearSettings, Permission, Profile, ProviderPoolPolicy,
    ReviewConfig, SelfUpdateConfig, SourceContexts, Step, WebhookDestinationConfig, Workflow,
    WorkflowForge, WorktreeOverlapConfig,
};
use agent_supervisor_domain::RepositoryId;
use agent_supervisor_planning::{RepositoryRule, StepScores, wakeup::WakeupPolicy};
use agent_supervisor_store::{
    incidents::PublicationConfig, loop_detection::LoopDetectionConfig,
    outcome_metrics::OutcomeMetricsConfig, session_events::SessionEventConfig,
};
use serde::Deserialize;

use super::{
    migrate_contexts::build_contexts,
    migrate_rules::{apply_legacy_rules, combine_caps, reconcile_active_caps},
};
use crate::run::sources::merge_provider_pools;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct LegacyPlanPolicy {
    pub repositories: BTreeMap<RepositoryId, RepositoryRule>,
    pub caps: Option<CapOverrides>,
    pub provider_pools: BTreeMap<String, ProviderPoolPolicy>,
    pub step_scores: StepScores,
    #[serde(default, rename = "workflow_priorities")]
    pub _workflow_priorities: BTreeMap<RepositoryId, BTreeMap<String, i64>>,
    pub linear_targets: BTreeMap<String, Vec<RepositoryId>>,
    pub wakeup: WakeupPolicy,
    pub webhook_retry: DecisionRetryPolicy,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LegacyDispatchConfig {
    pub config_dir: PathBuf,
    pub context: String,
    pub bot: Option<String>,
    pub repositories: BTreeMap<RepositoryId, PathBuf>,
    pub completion_confirm_secs: Option<NonZeroU32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct LegacyBitbucketConfig {
    pub bkt_context: Option<String>,
    pub poll_interval_secs: Option<u64>,
    pub requests_per_hour: Option<u64>,
    pub max_requests_per_pass: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct LegacySources {
    pub github_repos: Vec<String>,
    pub bitbucket_repos: Vec<String>,
    pub bitbucket_discover: bool,
    pub bitbucket: LegacyBitbucketConfig,
    pub linear_team: Option<String>,
    pub linear_workspace: Option<String>,
    pub linear_assignee_id: Option<String>,
    pub webhook: Option<WebhookDestinationConfig>,
    pub planning: LegacyPlanPolicy,
    pub dispatch: Option<LegacyDispatchConfig>,
    pub incidents: Option<PublicationConfig>,
    pub session_events: SessionEventConfig,
    pub worktree_overlaps: Option<WorktreeOverlapConfig>,
    pub loop_detection: Option<LoopDetectionConfig>,
    pub outcome_metrics: Option<OutcomeMetricsConfig>,
    pub contexts: SourceContexts,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct LegacySettings {
    pub caps: CapOverrides,
    pub workflows: Option<Vec<String>>,
    pub permissions: Option<Vec<Permission>>,
    pub review: Option<ReviewConfig>,
    pub steps: BTreeMap<String, BTreeMap<String, Step>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct LegacyGlobal {
    pub caps: Option<CapOverrides>,
    pub budget: BudgetConfig,
    pub self_update: Option<SelfUpdateConfig>,
    pub prohibited: Vec<Permission>,
    pub defaults: LegacySettings,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct LegacyContextConfig {
    pub webhook: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LegacyRule {
    pub context: String,
    pub forge: WorkflowForge,
    pub repo: String,
    pub bot: Option<String>,
    #[serde(default)]
    pub config: LegacySettings,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LegacyWorkflowDocument {
    pub version: u32,
    #[serde(default)]
    pub global: LegacyGlobal,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub workflows: BTreeMap<String, Workflow>,
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
    #[serde(default)]
    pub provider_pools: BTreeMap<String, ProviderPoolPolicy>,
    #[serde(default)]
    pub webhooks: BTreeMap<String, WebhookDestinationConfig>,
    #[serde(default)]
    pub contexts: BTreeMap<String, LegacyContextConfig>,
    #[serde(default)]
    pub rules: Vec<LegacyRule>,
}

pub(super) fn convert_legacy_to_config(
    canonical_dir: &Path,
    sources: LegacySources,
    workflows: Option<LegacyWorkflowDocument>,
    loose_webhook: Option<WebhookDestinationConfig>,
) -> Result<ConfigDocument, String> {
    validate_legacy_inputs(canonical_dir, sources.dispatch.as_ref(), workflows.as_ref())?;
    let webhook = resolve_legacy_webhook(sources.webhook, loose_webhook)?;
    let has_workflows = workflows.is_some();
    let mut caps = combine_caps(
        sources.planning.caps.as_ref(),
        workflows.as_ref().and_then(|wf| wf.global.caps.as_ref()),
        workflows.as_ref().map(|wf| &wf.global.defaults.caps),
    );
    let mut provider_pools = sources.planning.provider_pools;
    if let Some(wf) = &workflows {
        merge_provider_pools(&mut provider_pools, &wf.provider_pools);
    }
    let linear = build_linear_settings(
        sources.linear_team,
        sources.linear_workspace,
        sources.linear_assignee_id,
        sources.planning.linear_targets,
    );
    let has_explicit_sources = !sources.github_repos.is_empty()
        || !sources.bitbucket_repos.is_empty()
        || sources.bitbucket_discover
        || linear.as_ref().and_then(|l| l.team.as_ref()).is_some();

    let mut contexts = build_contexts(
        &sources.contexts,
        workflows.as_ref(),
        sources.dispatch.as_ref(),
        &sources.github_repos,
        &sources.bitbucket_repos,
        &sources.planning.repositories,
        has_explicit_sources,
    )?;
    if let Some(wf) = &workflows {
        apply_legacy_rules(&mut contexts, &wf.rules)?;
    }
    reconcile_active_caps(
        &mut caps,
        &mut contexts,
        &sources.planning.repositories,
        has_workflows,
    );

    let dispatch = sources
        .dispatch
        .and_then(|d| d.completion_confirm_secs)
        .filter(|secs| secs.get() != agent_supervisor_config::DEFAULT_COMPLETION_CONFIRM_SECS)
        .map(|completion_confirm_secs| DispatchSettings {
            completion_confirm_secs,
        });
    let bitbucket_settings = BitbucketSettings {
        discover: sources.bitbucket_discover,
        bkt_context: sources.bitbucket.bkt_context,
        poll_interval_secs: sources.bitbucket.poll_interval_secs,
        requests_per_hour: sources.bitbucket.requests_per_hour,
        max_requests_per_pass: sources.bitbucket.max_requests_per_pass,
    };
    let bitbucket = (!bitbucket_settings.is_empty()).then_some(bitbucket_settings);
    let wf_parts = extract_workflow_parts(workflows);

    Ok(ConfigDocument {
        version: 1,
        skills: wf_parts.skills,
        prohibited: wf_parts.prohibited,
        caps,
        budget: wf_parts.budget,
        self_update: wf_parts.self_update,
        dispatch,
        wakeup: sources.planning.wakeup,
        webhook_retry: sources.planning.webhook_retry,
        step_scores: sources.planning.step_scores,
        bitbucket,
        linear,
        webhook,
        webhooks: wf_parts.webhooks,
        profiles: wf_parts.profiles,
        provider_pools,
        defaults: wf_parts.defaults,
        workflows: wf_parts.workflows,
        contexts,
        incidents: sources.incidents,
        session_events: sources.session_events,
        worktree_overlaps: sources.worktree_overlaps,
        loop_detection: sources.loop_detection,
        outcome_metrics: sources.outcome_metrics,
    })
}

struct WorkflowParts {
    skills: Vec<String>,
    prohibited: Vec<Permission>,
    budget: BudgetConfig,
    self_update: Option<SelfUpdateConfig>,
    webhooks: BTreeMap<String, WebhookDestinationConfig>,
    profiles: BTreeMap<String, Profile>,
    defaults: DefaultSettings,
    workflows: BTreeMap<String, Workflow>,
}

fn extract_workflow_parts(workflows: Option<LegacyWorkflowDocument>) -> WorkflowParts {
    workflows.map_or_else(
        || WorkflowParts {
            skills: Vec::new(),
            prohibited: Vec::new(),
            budget: BudgetConfig::default(),
            self_update: None,
            webhooks: BTreeMap::new(),
            profiles: BTreeMap::new(),
            defaults: DefaultSettings::default(),
            workflows: BTreeMap::new(),
        },
        |wf| WorkflowParts {
            skills: wf.skills,
            prohibited: wf.global.prohibited,
            budget: wf.global.budget,
            self_update: wf.global.self_update,
            webhooks: wf.webhooks,
            profiles: wf.profiles,
            defaults: DefaultSettings {
                workflows: wf.global.defaults.workflows,
                steps: wf.global.defaults.steps,
            },
            workflows: wf.workflows,
        },
    )
}

fn validate_legacy_inputs(
    canonical_dir: &Path,
    dispatch: Option<&LegacyDispatchConfig>,
    workflows: Option<&LegacyWorkflowDocument>,
) -> Result<(), String> {
    if let Some(dispatch) = dispatch {
        let same_dir = dispatch.config_dir == canonical_dir
            || dispatch
                .config_dir
                .canonicalize()
                .is_ok_and(|resolved| resolved == canonical_dir);
        if !same_dir {
            return Err(format!(
                "dispatch.config_dir ({}) points outside {}; move workflows.toml and prompts into {} before migrating",
                dispatch.config_dir.display(),
                canonical_dir.display(),
                canonical_dir.display(),
            ));
        }
    }
    if let Some(wf) = workflows
        && wf.version != 1
    {
        return Err(format!(
            "workflows.toml: unsupported workflow version {}; expected 1",
            wf.version
        ));
    }
    Ok(())
}

fn resolve_legacy_webhook(
    sources_webhook: Option<WebhookDestinationConfig>,
    loose_webhook: Option<WebhookDestinationConfig>,
) -> Result<Option<WebhookDestinationConfig>, String> {
    match (sources_webhook, loose_webhook) {
        (Some(_), Some(_)) => Err(
            "sources config already defines [webhook]; remove loose webhook files or merge manually"
                .to_owned(),
        ),
        (Some(configured), None) => Ok(Some(configured)),
        (None, Some(loose)) => Ok(Some(loose)),
        (None, None) => Ok(None),
    }
}

fn build_linear_settings(
    team: Option<String>,
    workspace: Option<String>,
    assignee_id: Option<String>,
    targets: BTreeMap<String, Vec<RepositoryId>>,
) -> Option<LinearSettings> {
    (team.is_some() || workspace.is_some() || assignee_id.is_some() || !targets.is_empty())
        .then_some(LinearSettings {
            team,
            workspace,
            assignee_id,
            targets,
            ..LinearSettings::default()
        })
}
