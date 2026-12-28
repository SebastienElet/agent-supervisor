macro_rules! impl_ignored_unit_serde {
    ($name:ty) => {
        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let _ = <serde::de::IgnoredAny as serde::Deserialize>::deserialize(deserializer)?;
                Ok(Self)
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                serializer.serialize_unit()
            }
        }
    };
}

pub(crate) use impl_ignored_unit_serde;

mod atomic_fs;
pub mod cleanup;
pub mod clock;
pub mod control;
mod decision_id;
pub mod incidents;
pub mod journal;
pub mod lifecycle;
pub mod loop_detection;
pub mod outcome_metrics;
pub mod planning;
pub mod retention;
pub mod session_events;
pub mod store;
pub use decision_id::{derive_decision_id, derive_hashed_decision_id};
