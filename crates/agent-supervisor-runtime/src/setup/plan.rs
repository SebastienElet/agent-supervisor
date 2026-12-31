use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
};

use agent_supervisor_config::{
    BitbucketSettings, CapOverrides, ConfigDocument, ContextDefinition, LinearSettings,
    RepositoryConfig, ReviewYieldPolicy, WorkflowForge, identifier,
};
use agent_supervisor_domain::RepositoryId;
use agent_supervisor_planning::RepositoryPolicy;

pub use super::execute::{plan_setup, plan_setup_with_defaults};
use super::model::{DetectedEnvironment, SetupRequest};

struct NormalizedInputs {
    explicit_checkout: Option<PathBuf>,
    explicit_user: Option<String>,
    detected_github_user: Option<String>,
    bkt_context: Option<String>,
    linear_team: Option<String>,
    linear_workspace: Option<String>,
    linear_assignee_id: Option<String>,
}

struct BuiltSources {
    repositories: BTreeMap<String, RepositoryConfig>,
    bitbucket: Option<BitbucketSettings>,
    linear: Option<LinearSettings>,
}

/// Builds a validated `version = 1` [`ConfigDocument`] from explicit CLI options and
/// auto-detected environment facts.
///
/// # Errors
/// Returns a human-readable diagnostic when context names, repository slugs, checkout paths,
/// tracker options, or non-observe policy user requirements are invalid.
pub fn build_config_document(
    req: &SetupRequest,
    detected: &DetectedEnvironment,
) -> Result<ConfigDocument, String> {
    let context_name = req.context.trim();
    if !identifier(context_name) {
        return Err(format!("invalid context name {:?}", req.context));
    }

    let inputs = normalize_inputs(req, detected)?;
    let built = if req.has_explicit_sources() {
        build_explicit_sources(req, detected, &inputs)?
    } else {
        build_detected_sources(req, detected, &inputs)?
    };

    if built.repositories.is_empty()
        && req.policy != RepositoryPolicy::Observe
        && inputs.explicit_user.is_none()
    {
        return Err(format!(
            "policy {:?} requires a non-empty --user",
            policy_name(req.policy)
        ));
    }

    let mut contexts = BTreeMap::new();
    if !built.repositories.is_empty() {
        contexts.insert(
            context_name.to_owned(),
            ContextDefinition {
                repositories: built.repositories,
                ..ContextDefinition::default()
            },
        );
    }

    Ok(ConfigDocument {
        version: 1,
        bitbucket: built.bitbucket,
        linear: built.linear,
        contexts,
        ..ConfigDocument::default()
    })
}

fn normalize_inputs(
    req: &SetupRequest,
    detected: &DetectedEnvironment,
) -> Result<NormalizedInputs, String> {
    let explicit_checkout = req
        .checkout
        .as_deref()
        .map(|path| validate_checkout_path(path, "--checkout"))
        .transpose()?;
    let explicit_user = normalize_optional_non_empty(req.user.as_deref(), "--user")?;
    let detected_github_user = detected
        .github_user
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let bkt_context = normalize_optional_non_empty(req.bkt_context.as_deref(), "--bkt-context")?;
    let linear_team = normalize_optional_non_empty(req.linear_team.as_deref(), "--linear-team")?;
    let linear_workspace =
        normalize_optional_non_empty(req.linear_workspace.as_deref(), "--linear-workspace")?;
    let linear_assignee_id =
        normalize_optional_non_empty(req.linear_assignee_id.as_deref(), "--linear-assignee-id")?;

    Ok(NormalizedInputs {
        explicit_checkout,
        explicit_user,
        detected_github_user,
        bkt_context,
        linear_team,
        linear_workspace,
        linear_assignee_id,
    })
}

fn build_explicit_sources(
    req: &SetupRequest,
    detected: &DetectedEnvironment,
    inputs: &NormalizedInputs,
) -> Result<BuiltSources, String> {
    let mut planned_repos = Vec::new();
    let mut seen = BTreeSet::new();

    for raw_repo in &req.github_repos {
        let repo = validate_repo_slug(raw_repo, "GitHub")?;
        insert_unique_repo(&mut seen, &repo)?;
        planned_repos.push((WorkflowForge::Github, repo));
    }
    for raw_repo in &req.bitbucket_repos {
        let repo = validate_repo_slug(raw_repo, "Bitbucket")?;
        insert_unique_repo(&mut seen, &repo)?;
        planned_repos.push((WorkflowForge::Bitbucket, repo));
    }

    if inputs.explicit_checkout.is_some() {
        if planned_repos.is_empty() {
            return Err(
                "--checkout requires a configured GitHub or Bitbucket repository".to_owned(),
            );
        }
        if planned_repos.len() > 1 {
            return Err(
                "--checkout can only be used when configuring a single repository".to_owned(),
            );
        }
    }

    let mut repositories = BTreeMap::new();
    for (forge, repo_name) in planned_repos {
        let checkout = if let Some(path) = &inputs.explicit_checkout {
            Some(path.clone())
        } else {
            matching_cwd_checkout(detected, forge, &repo_name)?
        };
        let user = resolve_repo_user(
            &repo_name,
            forge,
            req.policy,
            inputs.explicit_user.as_deref(),
            inputs.detected_github_user.as_deref(),
        )?;
        repositories.insert(
            repo_name,
            build_repository_config(forge, checkout, req.policy, user),
        );
    }

    let bitbucket =
        (req.bitbucket_discover || inputs.bkt_context.is_some()).then(|| BitbucketSettings {
            discover: req.bitbucket_discover,
            bkt_context: inputs.bkt_context.clone(),
            ..BitbucketSettings::default()
        });

    let linear = build_linear_settings(
        inputs.linear_team.clone(),
        inputs.linear_workspace.clone(),
        inputs.linear_assignee_id.clone(),
        req.linear_discover,
    )?;

    Ok(BuiltSources {
        repositories,
        bitbucket,
        linear,
    })
}

fn build_detected_sources(
    req: &SetupRequest,
    detected: &DetectedEnvironment,
    inputs: &NormalizedInputs,
) -> Result<BuiltSources, String> {
    let mut repositories = BTreeMap::new();
    let bitbucket = inputs.bkt_context.clone().map(|context| BitbucketSettings {
        bkt_context: Some(context),
        ..BitbucketSettings::default()
    });

    if let Some(cwd) = &detected.cwd_checkout {
        if inputs.linear_workspace.is_some() || inputs.linear_assignee_id.is_some() {
            return Err(
                "Linear workspace and assignee require --linear-team or --linear-discover"
                    .to_owned(),
            );
        }
        let repo_name = validate_repo_slug(&cwd.repo, "detected checkout")?;
        let checkout = match &inputs.explicit_checkout {
            Some(path) => path.clone(),
            None => validate_checkout_path(&cwd.root, "detected checkout")?,
        };
        let user = resolve_repo_user(
            &repo_name,
            cwd.forge,
            req.policy,
            inputs.explicit_user.as_deref(),
            inputs.detected_github_user.as_deref(),
        )?;
        repositories.insert(
            repo_name,
            build_repository_config(cwd.forge, Some(checkout), req.policy, user),
        );
        return Ok(BuiltSources {
            repositories,
            bitbucket,
            linear: None,
        });
    }

    if inputs.explicit_checkout.is_some() {
        return Err(
            "--checkout requires a configured repository or a detected Git checkout".to_owned(),
        );
    }

    let linear = build_linear_settings(
        None,
        inputs.linear_workspace.clone(),
        inputs.linear_assignee_id.clone(),
        detected.linear_authenticated,
    )?;

    Ok(BuiltSources {
        repositories,
        bitbucket,
        linear,
    })
}

fn build_linear_settings(
    team: Option<String>,
    workspace: Option<String>,
    assignee_id: Option<String>,
    discover: bool,
) -> Result<Option<LinearSettings>, String> {
    if team.is_none() && !discover && workspace.is_none() && assignee_id.is_none() {
        return Ok(None);
    }
    if !discover && team.is_none() {
        return Err(
            "Linear workspace and assignee require --linear-team or --linear-discover".to_owned(),
        );
    }
    Ok(Some(LinearSettings {
        team,
        workspace,
        assignee_id,
        discover,
        ..LinearSettings::default()
    }))
}

fn build_repository_config(
    forge: WorkflowForge,
    checkout: Option<PathBuf>,
    policy: RepositoryPolicy,
    user: Option<String>,
) -> RepositoryConfig {
    RepositoryConfig {
        forge,
        collect: true,
        checkout,
        policy,
        user,
        bot: None,
        exclude_destination_branches: Vec::new(),
        ci_fix_only_own_pull_requests: false,
        exclude_ci_check_keys: Vec::new(),
        review_yield: ReviewYieldPolicy::Disabled,
        workflows: None,
        caps: CapOverrides::default(),
        steps: BTreeMap::new(),
        bots: BTreeMap::new(),
        lifecycle_mode: agent_supervisor_config::GithubLifecycleMode::Legacy,
        herdr_runtime: agent_supervisor_config::HerdrRuntime::Tui,
    }
}

fn resolve_repo_user(
    repo_name: &str,
    forge: WorkflowForge,
    policy: RepositoryPolicy,
    explicit_user: Option<&str>,
    detected_github_user: Option<&str>,
) -> Result<Option<String>, String> {
    let resolved = match forge {
        WorkflowForge::Github => explicit_user.or(detected_github_user).map(str::to_owned),
        WorkflowForge::Bitbucket => explicit_user.map(str::to_owned),
    };
    if policy != RepositoryPolicy::Observe && resolved.is_none() {
        return Err(format!(
            "repository {repo_name:?} with policy {:?} requires a non-empty user (--user)",
            policy_name(policy)
        ));
    }
    Ok(resolved)
}

const fn policy_name(policy: RepositoryPolicy) -> &'static str {
    match policy {
        RepositoryPolicy::Observe => "observe",
        RepositoryPolicy::Assigned => "assigned",
        RepositoryPolicy::Trusted => "trusted",
    }
}

fn matching_cwd_checkout(
    detected: &DetectedEnvironment,
    forge: WorkflowForge,
    repo_name: &str,
) -> Result<Option<PathBuf>, String> {
    let Some(cwd) = &detected.cwd_checkout else {
        return Ok(None);
    };
    if cwd.forge == forge && cwd.repo.eq_ignore_ascii_case(repo_name) {
        let path = validate_checkout_path(&cwd.root, "detected checkout")?;
        return Ok(Some(path));
    }
    Ok(None)
}

fn validate_repo_slug(raw: &str, label: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.split('/').count() != 2 || RepositoryId::parse(trimmed).is_err() {
        return Err(format!(
            "invalid {label} repository {raw:?}; expected OWNER/NAME"
        ));
    }
    Ok(trimmed.to_owned())
}

fn insert_unique_repo(seen: &mut BTreeSet<String>, repo: &str) -> Result<(), String> {
    let key = repo.to_ascii_lowercase();
    if !seen.insert(key) {
        return Err(format!("duplicate repository {repo:?}"));
    }
    Ok(())
}

fn validate_checkout_path(path: &Path, label: &str) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty()
        || !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(format!(
            "{label} path {} must be an absolute path without parent traversal",
            path.display()
        ));
    }
    Ok(path.to_path_buf())
}

fn normalize_optional_non_empty(value: Option<&str>, flag: &str) -> Result<Option<String>, String> {
    match value {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(format!("{flag} must not be empty"));
            }
            Ok(Some(trimmed.to_owned()))
        }
    }
}
