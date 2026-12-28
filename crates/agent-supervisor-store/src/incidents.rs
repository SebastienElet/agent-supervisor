use serde::{Deserialize, Deserializer, Serialize, Serializer, de::IgnoredAny};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IncidentState;

impl IncidentState {
    #[must_use]
    pub const fn empty() -> Self {
        Self
    }
}

impl<'de> Deserialize<'de> for IncidentState {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let _ = IgnoredAny::deserialize(deserializer)?;
        Ok(Self)
    }
}

impl Serialize for IncidentState {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_unit()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PublicationConfig;

impl<'de> Deserialize<'de> for PublicationConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let _ = IgnoredAny::deserialize(deserializer)?;
        Ok(Self)
    }
}

impl Serialize for PublicationConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_unit()
    }
}
