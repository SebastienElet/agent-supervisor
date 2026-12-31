use std::path::{Path, PathBuf};

use agent_supervisor_config::WebhookDestinationConfig;
use agent_supervisor_webhook::{WEBHOOK_SECRET_ENV, WEBHOOK_URL_ENV, WebhookSecret, WebhookUrl};

use super::{
    checks_config::LoadedConfigContext,
    model::{CheckCategory, DoctorCheck},
    probes::DoctorProbe,
};

enum EnvRead {
    Missing,
    Valid(String),
    InvalidUtf8,
}

pub(super) fn check_webhooks(
    probe: &dyn DoctorProbe,
    loaded: Option<&LoadedConfigContext>,
) -> Vec<DoctorCheck> {
    let mut checks = Vec::new();

    let default_env_url = read_env(probe, WEBHOOK_URL_ENV);
    let default_env_secret = read_env(probe, WEBHOOK_SECRET_ENV);
    let has_default_env = !matches!(default_env_url, EnvRead::Missing)
        || !matches!(default_env_secret, EnvRead::Missing);

    if has_default_env {
        checks.push(check_env_pair(
            "webhooks.env",
            "Webhook environment variables",
            WEBHOOK_URL_ENV,
            WEBHOOK_SECRET_ENV,
            &default_env_url,
            &default_env_secret,
        ));
    }

    if let Some(ctx) = loaded {
        let doc = ctx.config.document();
        let worktrees = collect_worktrees(ctx);

        if let Some(default_spec) = &doc.webhook {
            checks.push(check_toml_destination(
                probe,
                "webhooks.default",
                "Default webhook ([webhook])",
                default_spec,
                &ctx.config_dir,
                &worktrees,
                true,
                has_default_env,
            ));
        }

        for (name, spec) in &doc.webhooks {
            let referenced = doc
                .contexts
                .values()
                .any(|context| context.webhook.as_deref() == Some(name.as_str()));
            checks.push(check_toml_destination(
                probe,
                &format!("webhooks.{name}"),
                &format!("Webhook `{name}`"),
                spec,
                &ctx.config_dir,
                &worktrees,
                referenced,
                false,
            ));
        }
    }

    if checks.is_empty() {
        checks.push(DoctorCheck::skip(
            "webhooks.configured",
            CheckCategory::Webhooks,
            "Webhooks",
            "No webhooks configured",
        ));
    }

    checks
}

fn read_env(probe: &dyn DoctorProbe, key: &str) -> EnvRead {
    let Some(raw) = probe.env_var_os(key) else {
        return EnvRead::Missing;
    };
    if raw.is_empty() {
        return EnvRead::Missing;
    }
    raw.into_string()
        .map_or(EnvRead::InvalidUtf8, EnvRead::Valid)
}

fn check_env_pair(
    id: &str,
    label: &str,
    url_var: &str,
    secret_var: &str,
    url_read: &EnvRead,
    secret_read: &EnvRead,
) -> DoctorCheck {
    match (url_read, secret_read) {
        (EnvRead::InvalidUtf8, _) => DoctorCheck::fail(
            id,
            CheckCategory::Webhooks,
            label,
            format!("{url_var} is not valid UTF-8"),
            format!("Set {url_var} to a valid UTF-8 https:// or loopback http:// URL"),
        ),
        (_, EnvRead::InvalidUtf8) => DoctorCheck::fail(
            id,
            CheckCategory::Webhooks,
            label,
            format!("{secret_var} is not valid UTF-8"),
            format!("Set {secret_var} to a valid non-empty UTF-8 webhook secret"),
        ),
        (EnvRead::Valid(_), EnvRead::Missing) => DoctorCheck::fail(
            id,
            CheckCategory::Webhooks,
            label,
            format!("{url_var} is set without {secret_var} (live runs fail closed)"),
            format!("Set {secret_var} or unset {url_var}"),
        ),
        (EnvRead::Missing, EnvRead::Valid(_)) => DoctorCheck::fail(
            id,
            CheckCategory::Webhooks,
            label,
            format!("{secret_var} is set without {url_var} (live runs fail closed)"),
            format!("Set {url_var} or unset {secret_var}"),
        ),
        (EnvRead::Valid(raw_url), EnvRead::Valid(raw_secret)) => {
            let parsed_url = match WebhookUrl::parse(raw_url.as_str()) {
                Ok(url) => url,
                Err(err) => {
                    return DoctorCheck::fail(
                        id,
                        CheckCategory::Webhooks,
                        label,
                        format!("{url_var} is invalid: {err}"),
                        format!("Use https:// (or loopback http://) for {url_var}"),
                    );
                }
            };
            if let Err(err) = WebhookSecret::parse(raw_secret.as_str()) {
                return DoctorCheck::fail(
                    id,
                    CheckCategory::Webhooks,
                    label,
                    format!("{secret_var} is invalid: {err}"),
                    format!(
                        "Set {secret_var} to a valid non-empty secret without control characters"
                    ),
                );
            }
            DoctorCheck::pass(
                id,
                CheckCategory::Webhooks,
                label,
                format!(
                    "Valid destination {} (secret configured)",
                    parsed_url.redacted()
                ),
            )
        }
        (EnvRead::Missing, EnvRead::Missing) => DoctorCheck::skip(
            id,
            CheckCategory::Webhooks,
            label,
            format!("{url_var} and {secret_var} are unset"),
        ),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "webhook destination check carries explicit config context and activation flags"
)]
fn check_toml_destination(
    probe: &dyn DoctorProbe,
    id: &str,
    label: &str,
    spec: &WebhookDestinationConfig,
    config_dir: &Path,
    worktrees: &[PathBuf],
    is_default_or_referenced: bool,
    overridden_by_default_env: bool,
) -> DoctorCheck {
    let mut missing_env_vars = Vec::new();
    let url_summary = match validate_destination_url(probe, id, label, spec, &mut missing_env_vars)
    {
        Ok(summary) => summary,
        Err(check) => return check,
    };
    let secret_checked = match validate_destination_secret(
        probe,
        id,
        label,
        spec,
        config_dir,
        worktrees,
        &mut missing_env_vars,
    ) {
        Ok(checked) => checked,
        Err(check) => return check,
    };

    if !missing_env_vars.is_empty() {
        let vars = missing_env_vars.join(", ");
        if overridden_by_default_env {
            return DoctorCheck::pass(
                id,
                CheckCategory::Webhooks,
                label,
                format!("Overridden by {WEBHOOK_URL_ENV}/{WEBHOOK_SECRET_ENV} ({vars} unset)"),
            );
        }
        let partial_pair =
            spec.url_env.is_some() && spec.secret_env.is_some() && missing_env_vars.len() == 1;
        if partial_pair || (is_default_or_referenced && id == "webhooks.default") {
            return DoctorCheck::fail(
                id,
                CheckCategory::Webhooks,
                label,
                format!("Missing webhook environment variable(s): {vars}"),
                format!("Export {vars} before running live passes"),
            );
        }
        return DoctorCheck::warn(
            id,
            CheckCategory::Webhooks,
            label,
            format!("Inactive because environment variable(s) unset: {vars}"),
            format!("Export {vars} to enable this webhook destination"),
        );
    }

    let url_desc = url_summary.unwrap_or_else(|| "configured URL".to_owned());
    let secret_desc = if secret_checked {
        "secret verified"
    } else {
        "secret configured"
    };
    DoctorCheck::pass(
        id,
        CheckCategory::Webhooks,
        label,
        format!("{url_desc} ({secret_desc})"),
    )
}

fn validate_destination_url<'a>(
    probe: &dyn DoctorProbe,
    id: &str,
    label: &str,
    spec: &'a WebhookDestinationConfig,
    missing_env_vars: &mut Vec<&'a str>,
) -> Result<Option<String>, DoctorCheck> {
    if let Some(raw_url) = &spec.url {
        let parsed = WebhookUrl::parse(raw_url.as_str()).map_err(|err| {
            DoctorCheck::fail(
                id,
                CheckCategory::Webhooks,
                label,
                format!("Invalid URL: {err}"),
                "Use an https:// URL (or http:// for loopback only)",
            )
        })?;
        return Ok(Some(parsed.redacted().to_owned()));
    }
    if let Some(url_env) = &spec.url_env {
        match read_env(probe, url_env) {
            EnvRead::InvalidUtf8 => {
                return Err(DoctorCheck::fail(
                    id,
                    CheckCategory::Webhooks,
                    label,
                    format!("{url_env} is not valid UTF-8"),
                    format!("Set {url_env} to a valid UTF-8 URL"),
                ));
            }
            EnvRead::Missing => missing_env_vars.push(url_env.as_str()),
            EnvRead::Valid(raw_url) => {
                let parsed = WebhookUrl::parse(raw_url.as_str()).map_err(|err| {
                    DoctorCheck::fail(
                        id,
                        CheckCategory::Webhooks,
                        label,
                        format!("{url_env} is invalid: {err}"),
                        format!("Use an https:// URL (or loopback http://) for {url_env}"),
                    )
                })?;
                return Ok(Some(parsed.redacted().to_owned()));
            }
        }
    }
    Ok(None)
}

fn validate_destination_secret<'a>(
    probe: &dyn DoctorProbe,
    id: &str,
    label: &str,
    spec: &'a WebhookDestinationConfig,
    config_dir: &Path,
    worktrees: &[PathBuf],
    missing_env_vars: &mut Vec<&'a str>,
) -> Result<bool, DoctorCheck> {
    if let Some(secret_file) = &spec.secret_file {
        probe
            .validate_secret_file(secret_file, config_dir, worktrees)
            .map_err(|err| {
                DoctorCheck::fail(
                    id,
                    CheckCategory::Webhooks,
                    label,
                    err,
                    format!(
                        "Ensure secret_file {} exists as a regular file with mode 0600 (or 0400)",
                        secret_file.display()
                    ),
                )
            })?;
        return Ok(true);
    }
    if let Some(secret_env) = &spec.secret_env {
        match read_env(probe, secret_env) {
            EnvRead::InvalidUtf8 => {
                return Err(DoctorCheck::fail(
                    id,
                    CheckCategory::Webhooks,
                    label,
                    format!("{secret_env} is not valid UTF-8"),
                    format!("Set {secret_env} to a valid non-empty UTF-8 secret"),
                ));
            }
            EnvRead::Missing => missing_env_vars.push(secret_env.as_str()),
            EnvRead::Valid(raw_secret) => {
                WebhookSecret::parse(raw_secret.as_str()).map_err(|err| {
                    DoctorCheck::fail(
                        id,
                        CheckCategory::Webhooks,
                        label,
                        format!("{secret_env} is invalid: {err}"),
                        format!("Set {secret_env} to a valid non-empty webhook secret"),
                    )
                })?;
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn collect_worktrees(ctx: &LoadedConfigContext) -> Vec<PathBuf> {
    let mut worktrees = Vec::new();
    for context in ctx.config.document().contexts.values() {
        for wt in &context.worktrees {
            worktrees.push(wt.canonicalize().unwrap_or_else(|_| wt.clone()));
        }
    }
    worktrees
}
