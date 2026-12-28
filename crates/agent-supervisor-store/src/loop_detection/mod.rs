use serde::{Deserialize, Deserializer, de::IgnoredAny};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoopDetectionConfig;

impl<'de> Deserialize<'de> for LoopDetectionConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let _ = IgnoredAny::deserialize(deserializer)?;
        Ok(Self)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoopDetectionState;

impl LoopDetectionState {
    #[must_use]
    pub const fn empty() -> Self {
        Self
    }
}

impl<'de> Deserialize<'de> for LoopDetectionState {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let _ = IgnoredAny::deserialize(deserializer)?;
        Ok(Self)
    }
}
