use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::ValidationError;

const MAX_HERDR_ID_BYTES: usize = 128;
pub const CORE_HERDR_ID_PREFIX: &str = "hc:";
const CORE_SPACE_PREFIX: &str = "hc:space:";
const CORE_DETACHED_PREFIX: &str = "hc:detached:";
const CORE_TAB_PREFIX: &str = "hc:tab:";
const CORE_PANE_PREFIX: &str = "hc:pane:";
const CORE_PENDING_WORKSPACE_PREFIX: &str = "hc:pending:ws:";
const CORE_PENDING_PANE_PREFIX: &str = "hc:pending:pane:";
const CORE_PENDING_TERMINAL_PREFIX: &str = "hc:pending:term:";

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum HerdrRuntime {
    #[default]
    Tui,
    Core,
}

impl HerdrRuntime {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tui => "tui",
            Self::Core => "core",
        }
    }

    #[must_use]
    pub const fn is_tui(&self) -> bool {
        matches!(self, Self::Tui)
    }

    #[must_use]
    pub const fn is_core(&self) -> bool {
        matches!(self, Self::Core)
    }
}

impl fmt::Display for HerdrRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for HerdrRuntime {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "tui" => Ok(Self::Tui),
            "core" => Ok(Self::Core),
            _ => Err(ValidationError::InvalidField {
                field: "herdr_runtime",
                reason: "must be one of tui, core",
            }),
        }
    }
}

fn validate_core_segment(segment: &str, field: &'static str) -> Result<(), ValidationError> {
    if segment.is_empty()
        || segment.starts_with('-')
        || segment.contains('/')
        || segment.contains('\\')
        || segment.contains(':')
        || segment.contains("..")
        || segment.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(ValidationError::InvalidField {
            field,
            reason: "must be a local non-empty identifier without '/', ':', '..', or whitespace",
        });
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct HerdrId(String);

impl HerdrId {
    /// Parses a validated Herdr topology or terminal identifier.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the identifier is empty, exceeds 128 bytes, or contains
    /// whitespace or control characters.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_HERDR_ID_BYTES {
            return Err(ValidationError::InvalidField {
                field: "herdr_id",
                reason: "must be between 1 and 128 bytes",
            });
        }
        if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(ValidationError::InvalidField {
                field: "herdr_id",
                reason: "must not contain whitespace or control characters",
            });
        }
        Ok(Self(value))
    }

    /// Encodes a local Herdr Core terminal address (e.g. `t7`) into a disjoint [`HerdrId`] (`hc:t7`).
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `address` is empty, remote (contains `/`), or invalid.
    pub fn core_terminal(address: &str) -> Result<Self, ValidationError> {
        validate_core_segment(address, "herdr_core_terminal")?;
        Self::parse(format!("{CORE_HERDR_ID_PREFIX}{address}"))
    }

    /// Encodes a local Herdr App space ID into a disjoint [`HerdrId`] (`hc:space:<id>`).
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `space_id` is empty, remote, or invalid.
    pub fn core_space(space_id: &str) -> Result<Self, ValidationError> {
        validate_core_segment(space_id, "herdr_core_space")?;
        Self::parse(format!("{CORE_SPACE_PREFIX}{space_id}"))
    }

    /// Encodes a detached local Herdr Core terminal as a synthetic workspace ID (`hc:detached:<addr>`).
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `address` is empty, remote, or invalid.
    pub fn core_detached_space(address: &str) -> Result<Self, ValidationError> {
        validate_core_segment(address, "herdr_core_terminal")?;
        Self::parse(format!("{CORE_DETACHED_PREFIX}{address}"))
    }

    /// Encodes a local Herdr App tab ID into a disjoint [`HerdrId`] (`hc:tab:<id>`).
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `tab_id` is empty, remote, or invalid.
    pub fn core_tab(tab_id: &str) -> Result<Self, ValidationError> {
        validate_core_segment(tab_id, "herdr_core_tab")?;
        Self::parse(format!("{CORE_TAB_PREFIX}{tab_id}"))
    }

    /// Encodes a local Herdr App pane and Core terminal address into a disjoint [`HerdrId`].
    ///
    /// # Errors
    /// Returns [`ValidationError`] if either segment is empty, remote, or invalid.
    pub fn core_pane(pane_id: &str, terminal_address: &str) -> Result<Self, ValidationError> {
        validate_core_segment(pane_id, "herdr_core_pane")?;
        validate_core_segment(terminal_address, "herdr_core_terminal")?;
        Self::parse(format!("{CORE_PANE_PREFIX}{pane_id}:{terminal_address}"))
    }

    /// Encodes a pending Core workspace placeholder prior to App space launch.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the resulting identifier is invalid.
    pub fn core_pending_workspace(seq: u64) -> Result<Self, ValidationError> {
        Self::parse(format!("{CORE_PENDING_WORKSPACE_PREFIX}{seq}"))
    }

    /// Encodes a pending Core pane placeholder prior to App space launch.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the resulting identifier is invalid.
    pub fn core_pending_pane(seq: u64) -> Result<Self, ValidationError> {
        Self::parse(format!("{CORE_PENDING_PANE_PREFIX}{seq}"))
    }

    /// Encodes a pending Core terminal placeholder prior to App space launch.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the resulting identifier is invalid.
    pub fn core_pending_terminal(seq: u64) -> Result<Self, ValidationError> {
        Self::parse(format!("{CORE_PENDING_TERMINAL_PREFIX}{seq}"))
    }

    #[must_use]
    pub fn runtime(&self) -> HerdrRuntime {
        if self.0.starts_with(CORE_HERDR_ID_PREFIX) {
            HerdrRuntime::Core
        } else {
            HerdrRuntime::Tui
        }
    }

    #[must_use]
    pub fn is_core_pending(&self) -> bool {
        self.0.starts_with(CORE_PENDING_WORKSPACE_PREFIX)
            || self.0.starts_with(CORE_PENDING_PANE_PREFIX)
            || self.0.starts_with(CORE_PENDING_TERMINAL_PREFIX)
    }

    #[must_use]
    pub fn core_space_id(&self) -> Option<&str> {
        self.0
            .strip_prefix(CORE_SPACE_PREFIX)
            .filter(|id| !id.is_empty() && !id.contains(':'))
    }

    #[must_use]
    pub fn core_detached_terminal_address(&self) -> Option<&str> {
        self.0
            .strip_prefix(CORE_DETACHED_PREFIX)
            .filter(|id| !id.is_empty() && !id.contains(':'))
    }

    #[must_use]
    pub fn core_pane_id(&self) -> Option<&str> {
        let rest = self.0.strip_prefix(CORE_PANE_PREFIX)?;
        let (pane, _term) = rest.split_once(':')?;
        (!pane.is_empty()).then_some(pane)
    }

    #[must_use]
    pub fn core_terminal_address(&self) -> Option<&str> {
        if let Some(rest) = self.0.strip_prefix(CORE_PANE_PREFIX) {
            let (_pane, term) = rest.split_once(':')?;
            return (!term.is_empty() && !term.contains(':')).then_some(term);
        }
        if let Some(term) = self.0.strip_prefix(CORE_DETACHED_PREFIX) {
            return (!term.is_empty() && !term.contains(':')).then_some(term);
        }
        let rest = self.0.strip_prefix(CORE_HERDR_ID_PREFIX)?;
        (!rest.is_empty() && !rest.contains(':')).then_some(rest)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for HerdrId {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<HerdrId> for String {
    fn from(value: HerdrId) -> Self {
        value.0
    }
}

impl FromStr for HerdrId {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for HerdrId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Idle,
    Working,
    Blocked,
    Done,
    Unknown,
}

impl AgentStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for AgentStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AgentStatus {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "idle" => Ok(Self::Idle),
            "working" => Ok(Self::Working),
            "blocked" => Ok(Self::Blocked),
            "done" => Ok(Self::Done),
            "unknown" => Ok(Self::Unknown),
            _ => Err(ValidationError::InvalidField {
                field: "agent_status",
                reason: "must be one of idle, working, blocked, done, unknown",
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{HerdrId, HerdrRuntime};

    #[test]
    fn core_herdr_ids_encode_decode_and_reject_remote_addresses()
    -> Result<(), Box<dyn std::error::Error>> {
        let term = HerdrId::core_terminal("t7")?;
        assert_eq!(term.as_str(), "hc:t7");
        assert_eq!(term.runtime(), HerdrRuntime::Core);
        assert_eq!(term.core_terminal_address(), Some("t7"));

        let space = HerdrId::core_space("sp1")?;
        assert_eq!(space.as_str(), "hc:space:sp1");
        assert_eq!(space.runtime(), HerdrRuntime::Core);
        assert_eq!(space.core_space_id(), Some("sp1"));
        assert_eq!(space.core_terminal_address(), None);

        let pane = HerdrId::core_pane("p2", "t7")?;
        assert_eq!(pane.as_str(), "hc:pane:p2:t7");
        assert_eq!(pane.runtime(), HerdrRuntime::Core);
        assert_eq!(pane.core_pane_id(), Some("p2"));
        assert_eq!(pane.core_terminal_address(), Some("t7"));

        let detached = HerdrId::core_detached_space("t9")?;
        assert_eq!(detached.core_detached_terminal_address(), Some("t9"));
        assert_eq!(detached.core_terminal_address(), Some("t9"));

        let tui = HerdrId::parse("w1:p1")?;
        assert_eq!(tui.runtime(), HerdrRuntime::Tui);
        assert_eq!(tui.core_terminal_address(), None);

        assert!(HerdrId::core_terminal("vps/t7").is_err());
        assert!(HerdrId::core_space("vps/sp1").is_err());
        assert!(HerdrId::core_pane("p1", "vps/t7").is_err());
        assert!(HerdrId::core_terminal("").is_err());
        assert!(HerdrId::core_terminal("-t1").is_err());

        assert_eq!("tui".parse::<HerdrRuntime>()?, HerdrRuntime::Tui);
        assert_eq!("core".parse::<HerdrRuntime>()?, HerdrRuntime::Core);
        assert!("remote".parse::<HerdrRuntime>().is_err());
        Ok(())
    }
}
