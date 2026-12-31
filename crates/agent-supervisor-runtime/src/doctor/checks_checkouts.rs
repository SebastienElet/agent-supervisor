use std::path::Path;

use agent_supervisor_config::WorkflowForge;

use super::{
    checks_config::LoadedConfigContext,
    model::{CheckCategory, DoctorCheck},
    probes::{DoctorProbe, inspect_git_checkout},
};

pub(super) fn check_checkouts(
    probe: &dyn DoctorProbe,
    loaded: Option<&LoadedConfigContext>,
) -> Vec<DoctorCheck> {
    let Some(ctx) = loaded else {
        return vec![DoctorCheck::skip(
            "checkouts.configured",
            CheckCategory::Checkouts,
            "Repository checkouts",
            "Skipped (configuration not loaded)",
        )];
    };

    let mut checks = Vec::new();
    for (context_name, context) in &ctx.config.document().contexts {
        for (repo_name, repo) in &context.repositories {
            if let Some(checkout) = &repo.checkout {
                checks.push(check_single_checkout(
                    probe,
                    context_name,
                    repo_name,
                    repo.forge,
                    checkout,
                ));
            }
        }
    }

    if checks.is_empty() {
        checks.push(DoctorCheck::skip(
            "checkouts.configured",
            CheckCategory::Checkouts,
            "Repository checkouts",
            "No repository checkouts configured",
        ));
    }

    checks
}

fn check_single_checkout(
    probe: &dyn DoctorProbe,
    context_name: &str,
    repo_name: &str,
    expected_forge: WorkflowForge,
    checkout: &Path,
) -> DoctorCheck {
    let id = format!("checkouts.{context_name}.{repo_name}");
    let label = format!("{repo_name} ({context_name})");

    if !probe.is_dir(checkout) {
        return DoctorCheck::fail(
            id,
            CheckCategory::Checkouts,
            label,
            format!("Checkout directory {} does not exist", checkout.display()),
            format!(
                "Clone {repo_name} to {} or update `checkout` in config.toml",
                checkout.display()
            ),
        );
    }

    let info = match inspect_git_checkout(probe, checkout) {
        Ok(info) => info,
        Err(error) => {
            return DoctorCheck::fail(
                id,
                CheckCategory::Checkouts,
                label,
                error,
                format!(
                    "Ensure {} is a valid Git clone of {repo_name}",
                    checkout.display()
                ),
            );
        }
    };

    let Some(origin_url) = info.origin_url.as_deref() else {
        return DoctorCheck::fail(
            id,
            CheckCategory::Checkouts,
            label,
            format!("{} has no `origin` remote configured", checkout.display()),
            format!(
                "Configure `git -C {} remote add origin ...` for {repo_name}",
                checkout.display()
            ),
        );
    };

    let matches = info.forge == Some(expected_forge)
        && info
            .repository
            .as_deref()
            .is_some_and(|found| repository_matches(expected_forge, found, repo_name));

    if matches {
        return DoctorCheck::pass(
            id,
            CheckCategory::Checkouts,
            label,
            format!(
                "{} -> {} ({})",
                checkout.display(),
                repo_name,
                forge_label(expected_forge)
            ),
        );
    }

    let actual = match (info.forge, info.repository.as_deref()) {
        (Some(forge), Some(found)) => format!("{} ({})", found, forge_label(forge)),
        _ => redact_remote_credentials(origin_url),
    };
    DoctorCheck::fail(
        id,
        CheckCategory::Checkouts,
        label,
        format!(
            "{} origin points to {actual}, expected {repo_name} ({})",
            checkout.display(),
            forge_label(expected_forge)
        ),
        "Fix the `origin` remote URL or update `checkout` in config.toml",
    )
}

const fn repository_matches(forge: WorkflowForge, found: &str, expected: &str) -> bool {
    match forge {
        WorkflowForge::Github | WorkflowForge::Bitbucket => found.eq_ignore_ascii_case(expected),
    }
}

const fn forge_label(forge: WorkflowForge) -> &'static str {
    match forge {
        WorkflowForge::Github => "github",
        WorkflowForge::Bitbucket => "bitbucket",
    }
}

fn redact_remote_credentials(remote: &str) -> String {
    if let Some(after_scheme) = remote.strip_prefix("https://")
        && let Some((authority, rest)) = after_scheme.split_once('/')
        && let Some((_, host)) = authority.rsplit_once('@')
    {
        return format!("https://***@{host}/{rest}");
    }
    remote.to_owned()
}
