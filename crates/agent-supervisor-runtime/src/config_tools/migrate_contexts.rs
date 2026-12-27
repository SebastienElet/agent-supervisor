use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_config::{
    CapOverrides, ContextDefinition, RepositoryConfig, SourceContexts, WorkflowForge,
};
use agent_supervisor_domain::RepositoryId;
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};

use super::migrate_legacy::{LegacyDispatchConfig, LegacyWorkflowDocument};

pub(super) fn build_contexts(
    legacy_contexts: &SourceContexts,
    workflows: Option<&LegacyWorkflowDocument>,
    dispatch: Option<&LegacyDispatchConfig>,
    github_repos: &[String],
    bitbucket_repos: &[String],
    planning_repos: &BTreeMap<RepositoryId, RepositoryRule>,
    has_explicit_sources: bool,
) -> Result<BTreeMap<String, ContextDefinition>, String> {
    let mut contexts: BTreeMap<String, ContextDefinition> = BTreeMap::new();
    let explicit_github: BTreeSet<String> = github_repos
        .iter()
        .map(|repo| repo.to_ascii_lowercase())
        .collect();
    let explicit_bitbucket: BTreeSet<String> = bitbucket_repos
        .iter()
        .map(|repo| repo.to_ascii_lowercase())
        .collect();
    let mut repo_locations: BTreeMap<String, (String, String)> = BTreeMap::new();

    populate_catalog_contexts(
        legacy_contexts,
        &explicit_github,
        &explicit_bitbucket,
        has_explicit_sources,
        &mut contexts,
        &mut repo_locations,
    )?;

    if let Some(wf) = workflows {
        for (ctx_name, cfg) in &wf.contexts {
            contexts
                .entry(ctx_name.clone())
                .or_default()
                .webhook
                .clone_from(&cfg.webhook);
        }
    }
    if let Some(d) = dispatch {
        let entry = contexts.entry(d.context.clone()).or_default();
        entry.bot.clone_from(&d.bot);
        if let Some(bot) = &d.bot {
            entry.bots.retain(|existing| existing != bot);
        }
    }

    let fallback_context = dispatch
        .map(|d| d.context.clone())
        .or_else(|| {
            (contexts.len() == 1)
                .then(|| contexts.keys().next().cloned())
                .flatten()
        })
        .unwrap_or_else(|| "default".to_owned());

    attach_explicit_repos(
        github_repos,
        WorkflowForge::Github,
        &fallback_context,
        &mut contexts,
        &mut repo_locations,
    )?;
    attach_explicit_repos(
        bitbucket_repos,
        WorkflowForge::Bitbucket,
        &fallback_context,
        &mut contexts,
        &mut repo_locations,
    )?;
    if let Some(d) = dispatch {
        attach_dispatch_repos(
            d,
            &explicit_github,
            has_explicit_sources,
            &mut contexts,
            &mut repo_locations,
        )?;
    }
    attach_planning_repos(
        planning_repos,
        &fallback_context,
        &mut contexts,
        &mut repo_locations,
    );

    Ok(contexts)
}

fn populate_catalog_contexts(
    legacy_contexts: &SourceContexts,
    explicit_github: &BTreeSet<String>,
    explicit_bitbucket: &BTreeSet<String>,
    has_explicit_sources: bool,
    contexts: &mut BTreeMap<String, ContextDefinition>,
    repo_locations: &mut BTreeMap<String, (String, String)>,
) -> Result<(), String> {
    for (ctx_name, forges) in legacy_contexts {
        let entry = contexts.entry(ctx_name.clone()).or_default();
        let mut bots = BTreeSet::new();
        let mut worktrees = Vec::new();
        for (forge, scope) in forges {
            bots.extend(scope.bots.iter().cloned());
            for wt in &scope.worktrees {
                if !worktrees.contains(wt) {
                    worktrees.push(wt.clone());
                }
            }
            for repo in &scope.repos {
                let lc = repo.to_ascii_lowercase();
                if let Some((existing_ctx, _)) = repo_locations.get(&lc) {
                    return Err(format!(
                        "repository {repo:?} is declared in multiple contexts ({existing_ctx:?} and {ctx_name:?}); assign each repository to a single context before migrating"
                    ));
                }
                let collect = if has_explicit_sources {
                    match forge {
                        WorkflowForge::Github => explicit_github.contains(&lc),
                        WorkflowForge::Bitbucket => explicit_bitbucket.contains(&lc),
                    }
                } else {
                    true
                };
                repo_locations.insert(lc, (ctx_name.clone(), repo.clone()));
                entry
                    .repositories
                    .insert(repo.clone(), empty_repo(*forge, collect));
            }
        }
        entry.bots = bots.into_iter().collect();
        entry.worktrees = worktrees;
    }
    Ok(())
}

fn attach_explicit_repos(
    repos: &[String],
    forge: WorkflowForge,
    fallback_context: &str,
    contexts: &mut BTreeMap<String, ContextDefinition>,
    repo_locations: &mut BTreeMap<String, (String, String)>,
) -> Result<(), String> {
    for repo in repos {
        let lc = repo.to_ascii_lowercase();
        if let Some((ctx_name, canonical_name)) = repo_locations.get(&lc) {
            if let Some(existing) = contexts
                .get_mut(ctx_name)
                .and_then(|c| c.repositories.get_mut(canonical_name))
            {
                if existing.forge != forge {
                    return Err(format!(
                        "repository {repo:?} conflicts across forges in context {ctx_name:?}"
                    ));
                }
                existing.collect = true;
            }
        } else {
            repo_locations.insert(lc, (fallback_context.to_owned(), repo.clone()));
            contexts
                .entry(fallback_context.to_owned())
                .or_default()
                .repositories
                .insert(repo.clone(), empty_repo(forge, true));
        }
    }
    Ok(())
}

fn attach_dispatch_repos(
    dispatch: &LegacyDispatchConfig,
    explicit_github: &BTreeSet<String>,
    has_explicit_sources: bool,
    contexts: &mut BTreeMap<String, ContextDefinition>,
    repo_locations: &mut BTreeMap<String, (String, String)>,
) -> Result<(), String> {
    for (repo_id, checkout) in &dispatch.repositories {
        let lc = repo_id.as_str().to_ascii_lowercase();
        if let Some((ctx_name, canonical_name)) = repo_locations.get(&lc) {
            if ctx_name != &dispatch.context {
                return Err(format!(
                    "dispatch repository {:?} belongs to context {:?}, not dispatch.context {:?}",
                    repo_id.as_str(),
                    ctx_name,
                    dispatch.context
                ));
            }
            if let Some(existing) = contexts
                .get_mut(ctx_name)
                .and_then(|c| c.repositories.get_mut(canonical_name))
            {
                existing.checkout = Some(checkout.clone());
            }
        } else {
            let name = repo_id.as_str().to_owned();
            let collect = !has_explicit_sources || explicit_github.contains(&lc);
            let mut repo = empty_repo(WorkflowForge::Github, collect);
            repo.checkout = Some(checkout.clone());
            repo_locations.insert(lc, (dispatch.context.clone(), name.clone()));
            contexts
                .entry(dispatch.context.clone())
                .or_default()
                .repositories
                .insert(name, repo);
        }
    }
    Ok(())
}

fn attach_planning_repos(
    planning_repos: &BTreeMap<RepositoryId, RepositoryRule>,
    fallback_context: &str,
    contexts: &mut BTreeMap<String, ContextDefinition>,
    repo_locations: &mut BTreeMap<String, (String, String)>,
) {
    for (repo_id, rule) in planning_repos {
        let lc = repo_id.as_str().to_ascii_lowercase();
        let (ctx_name, canonical_name) = repo_locations.get(&lc).cloned().unwrap_or_else(|| {
            let name = repo_id.as_str().to_owned();
            repo_locations.insert(lc, (fallback_context.to_owned(), name.clone()));
            contexts
                .entry(fallback_context.to_owned())
                .or_default()
                .repositories
                .insert(name.clone(), empty_repo(WorkflowForge::Github, false));
            (fallback_context.to_owned(), name)
        });
        if let Some(repo) = contexts
            .get_mut(&ctx_name)
            .and_then(|c| c.repositories.get_mut(&canonical_name))
        {
            repo.policy = rule.policy;
            repo.user.clone_from(&rule.user);
        }
    }
}

fn empty_repo(forge: WorkflowForge, collect: bool) -> RepositoryConfig {
    RepositoryConfig {
        forge,
        collect,
        checkout: None,
        policy: RepositoryPolicy::Observe,
        user: None,
        bot: None,
        exclude_destination_branches: Vec::new(),
        ci_fix_only_own_pull_requests: false,
        exclude_ci_check_keys: Vec::new(),
        workflows: None,
        caps: CapOverrides::default(),
        steps: BTreeMap::new(),
        bots: BTreeMap::new(),
    }
}
