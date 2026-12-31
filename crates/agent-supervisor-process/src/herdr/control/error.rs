use std::fmt;

use serde_json::Value;

pub const HERDR_AGENT_NAME_TAKEN_CODE: &str = "agent_name_taken";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HerdrControlError {
    Api {
        code: String,
        message: Option<String>,
        raw: String,
    },
    CommandFailed {
        detail: String,
    },
    InvalidResponse {
        detail: String,
    },
    UnconfirmedOperation {
        operation: &'static str,
    },
}

impl HerdrControlError {
    #[must_use]
    pub fn from_cli_error(raw: String) -> Self {
        let trimmed = raw.trim();
        let payload = trimmed
            .strip_prefix("herdr rejected operation:")
            .map_or(trimmed, str::trim);
        match serde_json::from_str::<Value>(payload) {
            Ok(parsed) => {
                let Some(code) = parsed
                    .pointer("/error/code")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                else {
                    return Self::CommandFailed { detail: raw };
                };
                let message = parsed
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned);
                Self::Api { code, message, raw }
            }
            Err(_) => {
                if payload.contains(HERDR_AGENT_NAME_TAKEN_CODE) {
                    Self::Api {
                        code: HERDR_AGENT_NAME_TAKEN_CODE.to_owned(),
                        message: None,
                        raw,
                    }
                } else {
                    Self::CommandFailed { detail: raw }
                }
            }
        }
    }

    #[must_use]
    pub fn is_agent_name_taken(&self) -> bool {
        match self {
            Self::Api { code, .. } => code == HERDR_AGENT_NAME_TAKEN_CODE,
            Self::CommandFailed { .. }
            | Self::InvalidResponse { .. }
            | Self::UnconfirmedOperation { .. } => false,
        }
    }
}

impl fmt::Display for HerdrControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Api { raw, .. } => f.write_str(raw),
            Self::CommandFailed { detail } | Self::InvalidResponse { detail } => {
                f.write_str(detail)
            }
            Self::UnconfirmedOperation { operation } => {
                write!(f, "{operation} was not confirmed")
            }
        }
    }
}

impl std::error::Error for HerdrControlError {}
