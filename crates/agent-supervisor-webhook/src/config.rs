use std::{env, fmt, time::Duration};

use super::WebhookError;

pub const WEBHOOK_URL_ENV: &str = "AGENT_SUPERVISOR_WEBHOOK_URL";
pub const WEBHOOK_SECRET_ENV: &str = "AGENT_SUPERVISOR_WEBHOOK_SECRET";
pub const DEFAULT_WEBHOOK_TIMEOUT_SECS: u64 = 15;
pub const DEFAULT_WEBHOOK_TIMEOUT: Duration = Duration::from_secs(DEFAULT_WEBHOOK_TIMEOUT_SECS);

const MAX_URL_BYTES: usize = 2048;
const MAX_SECRET_BYTES: usize = 4096;

#[derive(Clone, PartialEq, Eq)]
pub struct WebhookUrl {
    raw: String,
    redacted: String,
}

impl WebhookUrl {
    /// Parses and validates a webhook destination URL.
    ///
    /// Accepts `https://` for any valid host and `http://` exclusively for loopback hosts
    /// (`127.0.0.1`, `localhost`, `[::1]`). Rejects embedded credentials, whitespace, control
    /// characters, backslashes, quotes, and non-ASCII bytes.
    ///
    /// # Errors
    /// Returns [`WebhookError::InvalidUrl`] if the URL violates scheme, authority, or character
    /// constraints.
    pub fn parse(raw: impl Into<String>) -> Result<Self, WebhookError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_URL_BYTES {
            return Err(WebhookError::InvalidUrl {
                reason: "URL must be between 1 and 2048 bytes",
            });
        }
        if value.bytes().any(|b| {
            !b.is_ascii()
                || b.is_ascii_control()
                || b.is_ascii_whitespace()
                || matches!(b, b'"' | b'\\')
        }) {
            return Err(WebhookError::InvalidUrl {
                reason: "URL contains forbidden whitespace, control, quote, backslash, or non-ASCII bytes",
            });
        }

        let (scheme, after_scheme) = if let Some(rest) = value.strip_prefix("https://") {
            ("https", rest)
        } else if let Some(rest) = value.strip_prefix("http://") {
            ("http", rest)
        } else {
            return Err(WebhookError::InvalidUrl {
                reason: "URL scheme must be `https://` (or `http://` for loopback only)",
            });
        };

        let authority_end = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        let Some(authority) = after_scheme.get(..authority_end) else {
            return Err(WebhookError::InvalidUrl {
                reason: "URL authority bounds are invalid",
            });
        };
        if authority.is_empty() {
            return Err(WebhookError::InvalidUrl {
                reason: "URL must include a non-empty host",
            });
        }
        if authority.contains('@') {
            return Err(WebhookError::InvalidUrl {
                reason: "URL authority must not contain embedded credentials (`@`)",
            });
        }

        let host = parse_authority_host(authority)?;
        if scheme == "http" && !is_loopback_host(host) {
            return Err(WebhookError::InvalidUrl {
                reason: "cleartext `http://` is permitted only for loopback hosts (`127.0.0.1`, `localhost`, `[::1]`)",
            });
        }

        let redacted_end = value.find(['?', '#']).unwrap_or(value.len());
        let redacted = value.get(..redacted_end).unwrap_or(&value).to_owned();

        Ok(Self {
            raw: value,
            redacted,
        })
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    #[must_use]
    pub fn redacted(&self) -> &str {
        &self.redacted
    }
}

impl fmt::Debug for WebhookUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("WebhookUrl").field(&self.redacted).finish()
    }
}

impl fmt::Display for WebhookUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.redacted)
    }
}

fn parse_authority_host(authority: &str) -> Result<&str, WebhookError> {
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6_host, rest)) = after_open.split_once(']') else {
            return Err(WebhookError::InvalidUrl {
                reason: "unclosed IPv6 host bracket in URL",
            });
        };
        if ipv6_host.is_empty()
            || !ipv6_host
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.'))
        {
            return Err(WebhookError::InvalidUrl {
                reason: "invalid IPv6 host in URL",
            });
        }
        if !rest.is_empty() {
            let Some(port_raw) = rest.strip_prefix(':') else {
                return Err(WebhookError::InvalidUrl {
                    reason: "unexpected characters after IPv6 host bracket",
                });
            };
            validate_port(port_raw)?;
        }
        let bracketed_end = ipv6_host.len().saturating_add(2);
        return authority
            .get(..bracketed_end)
            .ok_or(WebhookError::InvalidUrl {
                reason: "invalid IPv6 host bounds",
            });
    }

    let (host, port_opt) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if host.is_empty() {
        return Err(WebhookError::InvalidUrl {
            reason: "URL host must not be empty",
        });
    }
    if host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return Err(WebhookError::InvalidUrl {
            reason: "URL host contains empty labels",
        });
    }
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
    {
        return Err(WebhookError::InvalidUrl {
            reason: "URL host contains invalid characters",
        });
    }
    if let Some(port_raw) = port_opt {
        validate_port(port_raw)?;
    }
    Ok(host)
}

fn validate_port(port_raw: &str) -> Result<(), WebhookError> {
    if port_raw.is_empty() || !port_raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(WebhookError::InvalidUrl {
            reason: "URL port must be numeric",
        });
    }
    let port: u16 = port_raw.parse().map_err(|_| WebhookError::InvalidUrl {
        reason: "URL port out of 1..=65535 range",
    })?;
    if port == 0 {
        return Err(WebhookError::InvalidUrl {
            reason: "URL port must be >= 1",
        });
    }
    Ok(())
}

fn is_loopback_host(host: &str) -> bool {
    host == "127.0.0.1" || host == "[::1]" || host.eq_ignore_ascii_case("localhost")
}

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
    pub fn redact_text(&self, text: &str) -> String {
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
        match (lookup(WEBHOOK_URL_ENV), lookup(WEBHOOK_SECRET_ENV)) {
            (None, None) => Ok(None),
            (Some(_), None) => Err(WebhookError::MissingSecret),
            (None, Some(_)) => Err(WebhookError::MissingUrl),
            (Some(raw_url), Some(raw_secret)) => {
                let url = WebhookUrl::parse(raw_url)?;
                let secret = WebhookSecret::parse(raw_secret)?;
                Ok(Some(Self::new(url, secret)))
            }
        }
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
        match (raw_url, raw_secret) {
            (None, None) => Ok(None),
            (Some(_), None) => Err(WebhookError::MissingDestinationEnv {
                destination: destination.to_owned(),
                field: "secret",
                env_var: secret_env.to_owned(),
            }),
            (None, Some(_)) => Err(WebhookError::MissingDestinationEnv {
                destination: destination.to_owned(),
                field: "URL",
                env_var: url_env.to_owned(),
            }),
            (Some(url_str), Some(secret_str)) => {
                let url = WebhookUrl::parse(url_str)?;
                let secret = WebhookSecret::parse(secret_str)?;
                Ok(Some(Self::new(url, secret)))
            }
        }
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

fn read_env_utf8(key: &str, field: &'static str) -> Result<Option<String>, WebhookError> {
    env::var_os(key).map_or(Ok(None), |raw| {
        raw.into_string()
            .map(Some)
            .map_err(|_| WebhookError::InvalidConfig {
                field,
                reason: "environment variable is not valid UTF-8",
            })
    })
}
