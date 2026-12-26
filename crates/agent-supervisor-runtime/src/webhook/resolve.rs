use std::{env, path::Path, time::Duration};

use agent_supervisor_config::{WebhookDestinationConfig, resolve_secret_file_path};
use agent_supervisor_webhook::{
    WEBHOOK_SECRET_ENV, WEBHOOK_URL_ENV, WebhookConfig, WebhookError, WebhookSecret, WebhookUrl,
    read_secret_file,
};

use super::WebhookRoutingConfig;

pub(super) fn read_env_utf8(
    key: &str,
    field: &'static str,
) -> Result<Option<String>, WebhookError> {
    env::var_os(key).map_or(Ok(None), |raw| {
        raw.into_string()
            .map(Some)
            .map_err(|_| WebhookError::InvalidConfig {
                field,
                reason: "environment variable is not valid UTF-8",
            })
    })
}

pub(super) fn resolve_default_webhook<F>(
    routing: &WebhookRoutingConfig,
    worktrees: &[std::path::PathBuf],
    default_timeout: Duration,
    lookup: &mut F,
) -> Result<Option<WebhookConfig>, WebhookError>
where
    F: FnMut(&str, &'static str) -> Result<Option<String>, WebhookError>,
{
    let env_url = lookup(WEBHOOK_URL_ENV, "url")?;
    let env_secret = lookup(WEBHOOK_SECRET_ENV, "secret")?;
    let Some(spec) = &routing.default_webhook else {
        return match (env_url, env_secret) {
            (None, None) => Ok(None),
            (Some(_), None) => Err(WebhookError::MissingSecret),
            (None, Some(_)) => Err(WebhookError::MissingUrl),
            (Some(raw_url), Some(raw_secret)) => Ok(Some(
                WebhookConfig::new(
                    WebhookUrl::parse(raw_url)?,
                    WebhookSecret::parse(raw_secret)?,
                )
                .with_timeout(default_timeout)?,
            )),
        };
    };

    let raw_url = match (env_url, &spec.url, &spec.url_env) {
        (Some(override_url), _, _) => override_url,
        (None, Some(toml_url), _) => toml_url.clone(),
        (None, None, Some(url_env)) => {
            lookup(url_env, "url")?.ok_or_else(|| WebhookError::MissingDestinationEnv {
                destination: "default".to_owned(),
                field: "URL",
                env_var: url_env.clone(),
            })?
        }
        (None, None, None) => return Err(WebhookError::MissingUrl),
    };
    let secret = match (env_secret, &spec.secret_file, &spec.secret_env) {
        (Some(override_secret), _, _) => WebhookSecret::parse(override_secret)?,
        (None, Some(secret_file), _) => {
            load_configured_secret_file(secret_file, routing.config_dir.as_deref(), worktrees)?
        }
        (None, None, Some(secret_env)) => {
            let raw = lookup(secret_env, "secret")?.ok_or_else(|| {
                WebhookError::MissingDestinationEnv {
                    destination: "default".to_owned(),
                    field: "secret",
                    env_var: secret_env.clone(),
                }
            })?;
            WebhookSecret::parse(raw)?
        }
        (None, None, None) => return Err(WebhookError::MissingSecret),
    };
    let timeout = spec
        .timeout_secs
        .map_or(default_timeout, Duration::from_secs);
    Ok(Some(
        WebhookConfig::new(WebhookUrl::parse(raw_url)?, secret).with_timeout(timeout)?,
    ))
}

pub(super) fn resolve_named_destination<F>(
    name: &str,
    spec: &WebhookDestinationConfig,
    base_dir: Option<&Path>,
    worktrees: &[std::path::PathBuf],
    default_timeout: Duration,
    lookup: &mut F,
) -> Result<Option<WebhookConfig>, WebhookError>
where
    F: FnMut(&str, &'static str) -> Result<Option<String>, WebhookError>,
{
    let timeout = spec
        .timeout_secs
        .map_or(default_timeout, Duration::from_secs);
    match (
        &spec.url,
        &spec.url_env,
        &spec.secret_file,
        &spec.secret_env,
    ) {
        (None, Some(url_env), None, Some(secret_env)) => {
            match (lookup(url_env, "url")?, lookup(secret_env, "secret")?) {
                (None, None) => Ok(None),
                (Some(_), None) => Err(WebhookError::MissingDestinationEnv {
                    destination: name.to_owned(),
                    field: "secret",
                    env_var: secret_env.clone(),
                }),
                (None, Some(_)) => Err(WebhookError::MissingDestinationEnv {
                    destination: name.to_owned(),
                    field: "URL",
                    env_var: url_env.clone(),
                }),
                (Some(raw_url), Some(raw_secret)) => Ok(Some(
                    WebhookConfig::new(
                        WebhookUrl::parse(raw_url)?,
                        WebhookSecret::parse(raw_secret)?,
                    )
                    .with_timeout(timeout)?,
                )),
            }
        }
        (Some(raw_url), None, Some(secret_file), None) => {
            let secret = load_configured_secret_file(secret_file, base_dir, worktrees)?;
            Ok(Some(
                WebhookConfig::new(WebhookUrl::parse(raw_url.clone())?, secret)
                    .with_timeout(timeout)?,
            ))
        }
        (Some(raw_url), None, None, Some(secret_env)) => {
            let Some(raw_secret) = lookup(secret_env, "secret")? else {
                return Ok(None);
            };
            Ok(Some(
                WebhookConfig::new(
                    WebhookUrl::parse(raw_url.clone())?,
                    WebhookSecret::parse(raw_secret)?,
                )
                .with_timeout(timeout)?,
            ))
        }
        (None, Some(url_env), Some(secret_file), None) => {
            let Some(raw_url) = lookup(url_env, "url")? else {
                return Ok(None);
            };
            let secret = load_configured_secret_file(secret_file, base_dir, worktrees)?;
            Ok(Some(
                WebhookConfig::new(WebhookUrl::parse(raw_url)?, secret).with_timeout(timeout)?,
            ))
        }
        _ => Err(WebhookError::InvalidConfig {
            field: "webhook",
            reason: "webhook destination must specify one URL source and one secret source",
        }),
    }
}

pub(super) fn missing_destination_hint(
    destination: &str,
    context: &str,
    spec: &WebhookDestinationConfig,
) -> String {
    match (&spec.url_env, &spec.secret_env) {
        (Some(url_env), Some(secret_env)) => format!(
            "webhook destination `{destination}` for context `{context}` is not configured (set {url_env} and {secret_env})"
        ),
        (None, Some(secret_env)) => format!(
            "webhook destination `{destination}` for context `{context}` is not configured (set {secret_env})"
        ),
        (Some(url_env), None) => format!(
            "webhook destination `{destination}` for context `{context}` is not configured (set {url_env})"
        ),
        (None, None) => {
            format!("webhook destination `{destination}` for context `{context}` is not configured")
        }
    }
}

fn load_configured_secret_file(
    secret_file: &Path,
    base_dir: Option<&Path>,
    worktrees: &[std::path::PathBuf],
) -> Result<WebhookSecret, WebhookError> {
    let config_dir = base_dir.unwrap_or_else(|| Path::new("."));
    let resolved =
        resolve_secret_file_path(secret_file, config_dir, worktrees).map_err(|error| {
            WebhookError::SecretFile {
                message: error.to_string(),
            }
        })?;
    read_secret_file(&resolved)
}
