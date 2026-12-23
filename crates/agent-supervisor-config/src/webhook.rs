use serde::{Deserialize, Serialize};

use super::{ConfigError, WorkflowConfig, fail, sources::identifier};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookDestinationConfig {
    pub url_env: String,
    pub secret_env: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContextConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webhook: Option<String>,
}

pub fn validate(config: &WorkflowConfig) -> Result<(), ConfigError> {
    for (name, destination) in &config.document.webhooks {
        if !identifier(name) {
            return fail(format!("invalid webhook destination identity {name:?}"));
        }
        if !env_var_name(&destination.url_env) {
            return fail(format!(
                "invalid environment variable name {:?} for webhook destination {name:?}",
                destination.url_env
            ));
        }
        if !env_var_name(&destination.secret_env) {
            return fail(format!(
                "invalid environment variable name {:?} for webhook destination {name:?}",
                destination.secret_env
            ));
        }
        if destination.url_env == destination.secret_env {
            return fail(format!(
                "webhook destination {name:?} url_env and secret_env must be distinct"
            ));
        }
    }

    for (context, settings) in &config.document.contexts {
        if !config.sources.contexts.contains_key(context) {
            return fail(format!("unknown context {context:?} in workflows.toml"));
        }
        if let Some(destination) = &settings.webhook
            && (!identifier(destination) || !config.document.webhooks.contains_key(destination))
        {
            return fail(format!(
                "unknown webhook destination {destination:?} for context {context:?}"
            ));
        }
    }

    Ok(())
}

fn env_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    name.len() <= 255
        && (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}
