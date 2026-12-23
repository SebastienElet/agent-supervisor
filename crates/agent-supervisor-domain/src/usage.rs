use serde::{Deserialize, Serialize};

use crate::ValidationError;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GrokBotUsageReading {
    pub used_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_minutes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum GrokBotUsageProbe {
    Available(GrokBotUsageReading),
    Unknown { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportedTokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
}

impl ReportedTokenUsage {
    /// Validates reported token usage consistency (`total_tokens >= input_tokens + output_tokens`
    /// when explicitly supplied).
    ///
    /// # Errors
    /// Returns [`ValidationError::InvalidCombination`] if explicit `total_tokens` is smaller than
    /// `input_tokens + output_tokens`.
    pub const fn validate(self) -> Result<(), ValidationError> {
        if let Some(total) = self.total_tokens {
            let minimum = self.input_tokens.saturating_add(self.output_tokens);
            if total < minimum {
                return Err(ValidationError::InvalidCombination {
                    reason: "reported total_tokens cannot be smaller than input_tokens + output_tokens",
                });
            }
        }
        Ok(())
    }

    #[must_use]
    pub const fn effective_total_tokens(self) -> u64 {
        match self.total_tokens {
            Some(total) => total,
            None => self
                .input_tokens
                .saturating_add(self.output_tokens)
                .saturating_add(match self.cache_read_tokens {
                    Some(v) => v,
                    None => 0,
                })
                .saturating_add(match self.cache_write_tokens {
                    Some(v) => v,
                    None => 0,
                }),
        }
    }

    #[must_use]
    pub const fn saturating_add(self, other: Self) -> Self {
        let cache_read_tokens = match (self.cache_read_tokens, other.cache_read_tokens) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let cache_write_tokens = match (self.cache_write_tokens, other.cache_write_tokens) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let total_tokens = Some(
            self.effective_total_tokens()
                .saturating_add(other.effective_total_tokens()),
        );
        Self {
            input_tokens: self.input_tokens.saturating_add(other.input_tokens),
            output_tokens: self.output_tokens.saturating_add(other.output_tokens),
            cache_read_tokens,
            cache_write_tokens,
            total_tokens,
        }
    }
}
