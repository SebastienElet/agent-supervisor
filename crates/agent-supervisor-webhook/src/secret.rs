use std::fmt;

use super::{WebhookError, config::sanitize_diagnostic};

const MAX_SECRET_BYTES: usize = 4096;

#[derive(Clone, PartialEq, Eq)]
pub struct WebhookSecret(Vec<u8>);

impl WebhookSecret {
    /// Parses a non-empty webhook authentication secret.
    ///
    /// # Errors
    /// Returns [`WebhookError::InvalidConfig`] if the secret is empty, whitespace-only, contains
    /// control characters, or exceeds 4096 bytes.
    pub fn parse(raw: impl Into<String>) -> Result<Self, WebhookError> {
        let value = raw.into();
        if value.is_empty() || value.trim().is_empty() {
            return Err(WebhookError::InvalidConfig {
                field: "secret",
                reason: "webhook secret must not be empty or whitespace-only",
            });
        }
        if value.len() > MAX_SECRET_BYTES {
            return Err(WebhookError::InvalidConfig {
                field: "secret",
                reason: "webhook secret exceeds 4096 bytes",
            });
        }
        if value.bytes().any(|b| b.is_ascii_control()) {
            return Err(WebhookError::InvalidConfig {
                field: "secret",
                reason: "webhook secret must not contain ASCII control characters",
            });
        }
        Ok(Self(value.into_bytes()))
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    #[must_use]
    pub(crate) fn redact_text(&self, text: &str) -> String {
        let Ok(secret_str) = std::str::from_utf8(&self.0) else {
            return sanitize_diagnostic(text);
        };
        let scrubbed = if secret_str.is_empty() {
            text.to_owned()
        } else {
            text.replace(secret_str, "[REDACTED]")
        };
        sanitize_diagnostic(&scrubbed)
    }
}

impl fmt::Debug for WebhookSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WebhookSecret([REDACTED])")
    }
}

impl Drop for WebhookSecret {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}
