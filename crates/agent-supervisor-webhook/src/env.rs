use std::env;

use super::WebhookError;

/// Reads an optional environment variable and verifies that its value is valid UTF-8.
///
/// # Errors
/// Returns [`WebhookError::InvalidConfig`] if the variable is set to non-UTF-8 data.
pub fn read_env_utf8(key: &str, field: &'static str) -> Result<Option<String>, WebhookError> {
    env::var_os(key).map_or(Ok(None), |raw| {
        raw.into_string()
            .map(Some)
            .map_err(|_| WebhookError::InvalidConfig {
                field,
                reason: "environment variable is not valid UTF-8",
            })
    })
}
