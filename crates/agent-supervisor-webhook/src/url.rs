use std::fmt;

use super::WebhookError;

const MAX_URL_BYTES: usize = 2048;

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
