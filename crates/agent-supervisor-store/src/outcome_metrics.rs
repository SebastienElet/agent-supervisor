use serde::{Deserialize, Deserializer, Serialize, Serializer, de::IgnoredAny};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutcomeMetricsConfig;

impl<'de> Deserialize<'de> for OutcomeMetricsConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let _ = IgnoredAny::deserialize(deserializer)?;
        Ok(Self)
    }
}

impl Serialize for OutcomeMetricsConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_unit()
    }
}
