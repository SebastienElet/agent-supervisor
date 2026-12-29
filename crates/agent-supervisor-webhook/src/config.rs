use std::{fmt, time::Duration};

pub use super::secret::WebhookSecret;
pub use super::url::WebhookUrl;
use super::{WebhookError, env::read_env_utf8};

pub const WEBHOOK_URL_ENV: &str = "AGENT_SUPERVISOR_WEBHOOK_URL";
pub const WEBHOOK_SECRET_ENV: &str = "AGENT_SUPERVISOR_WEBHOOK_SECRET";
pub const DEFAULT_WEBHOOK_TIMEOUT_SECS: u64 = 15;
pub const DEFAULT_WEBHOOK_TIMEOUT: Duration = Duration::from_secs(DEFAULT_WEBHOOK_TIMEOUT_SECS);

#[derive(Clone)]
pub struct WebhookConfig {
    url: WebhookUrl,
    secret: WebhookSecret,
    timeout: Duration,
}

impl WebhookConfig {
    /// Constructs a validated [`WebhookConfig`] with the default timeout.
    #[must_use]
    pub const fn new(url: WebhookUrl, secret: WebhookSecret) -> Self {
        Self {
            url,
            secret,
            timeout: DEFAULT_WEBHOOK_TIMEOUT,
        }
    }

    /// Loads [`WebhookConfig`] from `AGENT_SUPERVISOR_WEBHOOK_URL` and
    /// `AGENT_SUPERVISOR_WEBHOOK_SECRET`.
    ///
    /// # Errors
    /// Returns [`WebhookError`] if either environment variable is missing, non-UTF-8, or invalid.
    pub fn from_env() -> Result<Self, WebhookError> {
        let raw_url = read_env_utf8(WEBHOOK_URL_ENV, "url")?.ok_or(WebhookError::MissingUrl)?;
        let raw_secret =
            read_env_utf8(WEBHOOK_SECRET_ENV, "secret")?.ok_or(WebhookError::MissingSecret)?;
        let url = WebhookUrl::parse(raw_url)?;
        let secret = WebhookSecret::parse(raw_secret)?;
        Ok(Self::new(url, secret))
    }

    /// Loads [`WebhookConfig`] using an explicit environment reader.
    ///
    /// # Errors
    /// Returns [`WebhookError`] if the URL or secret is missing or fails validation.
    pub fn from_env_with<F>(mut lookup: F) -> Result<Self, WebhookError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let raw_url = lookup(WEBHOOK_URL_ENV).ok_or(WebhookError::MissingUrl)?;
        let raw_secret = lookup(WEBHOOK_SECRET_ENV).ok_or(WebhookError::MissingSecret)?;
        let url = WebhookUrl::parse(raw_url)?;
        let secret = WebhookSecret::parse(raw_secret)?;
        Ok(Self::new(url, secret))
    }

    /// Parses an optional `(url, secret)` pair, failing closed if only one side is present.
    ///
    /// # Errors
    /// Returns [`WebhookError`] if only one value is present or either value fails validation.
    pub fn from_optional_pair(
        raw_url: Option<String>,
        raw_secret: Option<String>,
    ) -> Result<Option<Self>, WebhookError> {
        match (raw_url, raw_secret) {
            (None, None) => Ok(None),
            (Some(_), None) => Err(WebhookError::MissingSecret),
            (None, Some(_)) => Err(WebhookError::MissingUrl),
            (Some(url_str), Some(secret_str)) => {
                let url = WebhookUrl::parse(url_str)?;
                let secret = WebhookSecret::parse(secret_str)?;
                Ok(Some(Self::new(url, secret)))
            }
        }
    }

    /// Loads an optional [`WebhookConfig`] from process environment variables.
    ///
    /// Returns `Ok(None)` only when neither `AGENT_SUPERVISOR_WEBHOOK_URL` nor
    /// `AGENT_SUPERVISOR_WEBHOOK_SECRET` is set. Partial or non-UTF-8 configuration fails closed.
    ///
    /// # Errors
    /// Returns [`WebhookError`] if only one variable is set, is non-UTF-8, or fails validation.
    pub fn optional_from_env() -> Result<Option<Self>, WebhookError> {
        let raw_url = read_env_utf8(WEBHOOK_URL_ENV, "url")?;
        let raw_secret = read_env_utf8(WEBHOOK_SECRET_ENV, "secret")?;
        Self::from_optional_pair(raw_url, raw_secret)
    }

    /// Loads an optional [`WebhookConfig`] from an explicit environment reader.
    ///
    /// Returns `Ok(None)` only when neither `AGENT_SUPERVISOR_WEBHOOK_URL` nor
    /// `AGENT_SUPERVISOR_WEBHOOK_SECRET` is set. Partial configuration fails closed.
    ///
    /// # Errors
    /// Returns [`WebhookError`] if only one variable is set or either value is invalid.
    pub fn optional_from_env_with<F>(mut lookup: F) -> Result<Option<Self>, WebhookError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        Self::from_optional_pair(lookup(WEBHOOK_URL_ENV), lookup(WEBHOOK_SECRET_ENV))
    }

    /// Loads an optional named destination [`WebhookConfig`] from process environment variables.
    ///
    /// Returns `Ok(None)` only when neither `url_env` nor `secret_env` is set. Partial or invalid
    /// configuration fails closed without exposing secret values.
    ///
    /// # Errors
    /// Returns [`WebhookError`] if only one variable is set, is non-UTF-8, or fails validation.
    pub fn optional_from_env_vars(
        destination: &str,
        url_env: &str,
        secret_env: &str,
    ) -> Result<Option<Self>, WebhookError> {
        let raw_url = read_env_utf8(url_env, "url")?;
        let raw_secret = read_env_utf8(secret_env, "secret")?;
        Self::parse_optional_destination_pair(destination, url_env, secret_env, raw_url, raw_secret)
    }

    /// Loads an optional named destination [`WebhookConfig`] using an explicit environment reader.
    ///
    /// # Errors
    /// Returns [`WebhookError`] if only one variable is set or either value fails validation.
    pub fn optional_from_env_vars_with<F>(
        destination: &str,
        url_env: &str,
        secret_env: &str,
        mut lookup: F,
    ) -> Result<Option<Self>, WebhookError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        Self::parse_optional_destination_pair(
            destination,
            url_env,
            secret_env,
            lookup(url_env),
            lookup(secret_env),
        )
    }

    fn parse_optional_destination_pair(
        destination: &str,
        url_env: &str,
        secret_env: &str,
        raw_url: Option<String>,
        raw_secret: Option<String>,
    ) -> Result<Option<Self>, WebhookError> {
        Self::from_optional_pair(raw_url, raw_secret).map_err(|err| {
            if matches!(err, WebhookError::MissingSecret) {
                WebhookError::MissingDestinationEnv {
                    destination: destination.to_owned(),
                    field: "secret",
                    env_var: secret_env.to_owned(),
                }
            } else if matches!(err, WebhookError::MissingUrl) {
                WebhookError::MissingDestinationEnv {
                    destination: destination.to_owned(),
                    field: "URL",
                    env_var: url_env.to_owned(),
                }
            } else {
                err
            }
        })
    }

    /// Overrides the HTTP request timeout.
    ///
    /// # Errors
    /// Returns [`WebhookError::InvalidConfig`] if `timeout` is zero.
    pub fn with_timeout(mut self, timeout: Duration) -> Result<Self, WebhookError> {
        if timeout.is_zero() {
            return Err(WebhookError::InvalidConfig {
                field: "timeout",
                reason: "webhook timeout must be > 0",
            });
        }
        self.timeout = timeout;
        Ok(self)
    }

    #[must_use]
    pub const fn url(&self) -> &WebhookUrl {
        &self.url
    }

    #[must_use]
    pub const fn secret(&self) -> &WebhookSecret {
        &self.secret
    }

    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    #[must_use]
    pub fn redact_diagnostic(&self, text: &str) -> String {
        let without_raw_url = if self.url.as_str() == self.url.redacted() {
            text.to_owned()
        } else {
            text.replace(self.url.as_str(), self.url.redacted())
        };
        self.secret.redact_text(&without_raw_url)
    }
}

impl fmt::Debug for WebhookConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookConfig")
            .field("url", &self.url)
            .field("secret", &self.secret)
            .field("timeout", &self.timeout)
            .finish()
    }
}

#[must_use]
pub fn sanitize_diagnostic(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(512));
    for ch in raw.chars() {
        if out.len() >= 512 {
            break;
        }
        if ch.is_control() {
            if matches!(ch, '\n' | '\r' | '\t') {
                out.push(' ');
            }
        } else {
            out.push(ch);
        }
    }
    out.trim().to_owned()
}
