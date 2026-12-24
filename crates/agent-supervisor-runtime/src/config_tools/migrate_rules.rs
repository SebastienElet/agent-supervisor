use std::collections::BTreeMap;

use agent_supervisor_config::{
    BotOverride, CapOverrides, ContextDefinition, OwnerOverride, RepositoryConfig, Step, identifier,
};
use agent_supervisor_domain::RepositoryId;
use agent_supervisor_planning::{CapacityCaps, RepositoryRule};

use super::migrate_legacy::{LegacyRule, LegacySettings};

pub(super) fn combine_caps(
    planning: Option<&CapOverrides>,
    global: Option<&CapOverrides>,
    defaults: Option<&CapOverrides>,
) -> CapOverrides {
    let pick = |p: Option<usize>, g: Option<usize>, d: Option<usize>| {
        let combined = match (p, g) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        match (combined, d) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    };
    CapOverrides {
        active_agents: pick(
            planning.and_then(|c| c.active_agents),
            global.and_then(|c| c.active_agents),
            defaults.and_then(|c| c.active_agents),
        ),
        open_tasks: pick(
            planning.and_then(|c| c.open_tasks),
            global.and_then(|c| c.open_tasks),
            defaults.and_then(|c| c.open_tasks),
        ),
        active_per_repo: pick(
            planning.and_then(|c| c.active_per_repo),
            global.and_then(|c| c.active_per_repo),
            defaults.and_then(|c| c.active_per_repo),
        ),
        new_starts_per_pass: pick(
            planning.and_then(|c| c.new_starts_per_pass),
            global.and_then(|c| c.new_starts_per_pass),
            defaults.and_then(|c| c.new_starts_per_pass),
        ),
    }
}

pub(super) fn apply_legacy_rules(
    contexts: &mut BTreeMap<String, ContextDefinition>,
    rules: &[LegacyRule],
) -> Result<(), String> {
    let mut ordered: Vec<&LegacyRule> = rules.iter().collect();
    ordered.sort_by_key(|rule| (rule_rank(&rule.repo), rule.bot.is_some()));

    for rule in ordered {
        let ctx = contexts
            .get_mut(&rule.context)
            .ok_or_else(|| format!("workflows.toml: unknown context {:?}", rule.context))?;
        let matching_repos: Vec<String> = ctx
            .repositories
            .iter()
            .filter(|(name, repo)| repo.forge == rule.forge && matches_repo(&rule.repo, name))
            .map(|(name, _)| name.clone())
            .collect();
        if matching_repos.is_empty() {
            return Err(format!(
                "workflows.toml: unknown repository reference {:?} in {}",
                rule.repo, rule.context
            ));
        }

        if let Some(bot) = &rule.bot {
            for repo_name in &matching_repos {
                if let Some(repo) = ctx.repositories.get_mut(repo_name) {
                    let bot_entry = repo.bots.entry(bot.clone()).or_default();
                    merge_bot_settings(bot_entry, &rule.config);
                }
            }
            continue;
        }

        if rule.repo == "*" {
            let all_same_forge = ctx.repositories.values().all(|r| r.forge == rule.forge);
            if all_same_forge {
                merge_context_settings(ctx, &rule.config);
            } else {
                for repo_name in &matching_repos {
                    if let Some(repo) = ctx.repositories.get_mut(repo_name) {
                        merge_repo_settings(repo, &rule.config);
                    }
                }
            }
        } else if let Some(owner) = rule.repo.strip_suffix("/*") {
            if !identifier(owner) {
                return Err(format!(
                    "workflows.toml: invalid owner selector {:?}",
                    rule.repo
                ));
            }
            let all_owner_same_forge = ctx
                .repositories
                .iter()
                .filter(|(name, _)| matches_repo(&rule.repo, name))
                .all(|(_, r)| r.forge == rule.forge);
            if all_owner_same_forge {
                let owner_entry = ctx.owners.entry(owner.to_owned()).or_default();
                merge_owner_settings(owner_entry, &rule.config);
            } else {
                for repo_name in &matching_repos {
                    if let Some(repo) = ctx.repositories.get_mut(repo_name) {
                        merge_repo_settings(repo, &rule.config);
                    }
                }
            }
        } else if let Some(repo) = ctx.repositories.get_mut(&rule.repo) {
            merge_repo_settings(repo, &rule.config);
        }
    }
    Ok(())
}

pub(super) fn reconcile_active_caps(
    caps: &mut CapOverrides,
    contexts: &mut BTreeMap<String, ContextDefinition>,
    planning_repos: &BTreeMap<RepositoryId, RepositoryRule>,
    has_workflows: bool,
) {
    let old_default = caps
        .active_per_repo
        .unwrap_or_else(|| CapacityCaps::default().active_per_repo);
    let max_active_cap = planning_repos
        .values()
        .filter_map(|rule| rule.active_cap)
        .max();
    let raised_default = if !has_workflows
        && let Some(max_cap) = max_active_cap
        && max_cap > old_default
    {
        caps.active_per_repo = Some(max_cap);
        true
    } else {
        false
    };
    let effective_global = caps
        .active_per_repo
        .unwrap_or_else(|| CapacityCaps::default().active_per_repo);

    for ctx in contexts.values_mut() {
        for (repo_name, repo) in &mut ctx.repositories {
            let planning_cap = planning_repos
                .iter()
                .find(|(id, _)| id.as_str().eq_ignore_ascii_case(repo_name))
                .and_then(|(_, rule)| rule.active_cap);
            if let Some(cap) = planning_cap {
                let effective = if has_workflows {
                    cap.min(effective_global)
                } else {
                    cap
                };
                let merged = repo
                    .caps
                    .active_per_repo
                    .map_or(effective, |existing| existing.min(effective));
                if merged != effective_global {
                    repo.caps.active_per_repo = Some(merged);
                }
            } else if raised_default && repo.caps.active_per_repo.is_none() {
                repo.caps.active_per_repo = Some(old_default);
            }
        }
    }
}

fn rule_rank(selector: &str) -> u8 {
    if selector == "*" {
        1
    } else if selector.ends_with("/*") {
        2
    } else {
        3
    }
}

fn matches_repo(selector: &str, repo: &str) -> bool {
    selector == "*"
        || selector == repo
        || selector.strip_suffix("/*").is_some_and(|owner| {
            repo.split_once('/')
                .is_some_and(|(candidate, _)| candidate == owner)
        })
}

const fn merge_caps(target: &mut CapOverrides, incoming: &CapOverrides) {
    if incoming.active_agents.is_some() {
        target.active_agents = incoming.active_agents;
    }
    if incoming.open_tasks.is_some() {
        target.open_tasks = incoming.open_tasks;
    }
    if incoming.active_per_repo.is_some() {
        target.active_per_repo = incoming.active_per_repo;
    }
    if incoming.new_starts_per_pass.is_some() {
        target.new_starts_per_pass = incoming.new_starts_per_pass;
    }
}

fn merge_steps(
    target: &mut BTreeMap<String, BTreeMap<String, Step>>,
    incoming: &BTreeMap<String, BTreeMap<String, Step>>,
) {
    for (wf, steps) in incoming {
        let wf_entry = target.entry(wf.clone()).or_default();
        for (step_name, patch) in steps {
            wf_entry
                .entry(step_name.clone())
                .and_modify(|existing| existing.apply(patch))
                .or_insert_with(|| patch.clone());
        }
    }
}

fn merge_context_settings(target: &mut ContextDefinition, incoming: &LegacySettings) {
    merge_caps(&mut target.caps, &incoming.caps);
    if incoming.workflows.is_some() {
        target.workflows.clone_from(&incoming.workflows);
    }
    merge_steps(&mut target.steps, &incoming.steps);
}

fn merge_owner_settings(target: &mut OwnerOverride, incoming: &LegacySettings) {
    merge_caps(&mut target.caps, &incoming.caps);
    if incoming.workflows.is_some() {
        target.workflows.clone_from(&incoming.workflows);
    }
    merge_steps(&mut target.steps, &incoming.steps);
}

fn merge_repo_settings(target: &mut RepositoryConfig, incoming: &LegacySettings) {
    merge_caps(&mut target.caps, &incoming.caps);
    if incoming.workflows.is_some() {
        target.workflows.clone_from(&incoming.workflows);
    }
    merge_steps(&mut target.steps, &incoming.steps);
}

fn merge_bot_settings(target: &mut BotOverride, incoming: &LegacySettings) {
    merge_caps(&mut target.caps, &incoming.caps);
    if incoming.workflows.is_some() {
        target.workflows.clone_from(&incoming.workflows);
    }
    if incoming.permissions.is_some() {
        target.permissions.clone_from(&incoming.permissions);
    }
    if incoming.review.is_some() {
        target.review.clone_from(&incoming.review);
    }
    merge_steps(&mut target.steps, &incoming.steps);
}
