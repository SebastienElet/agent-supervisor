#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IncidentState;

impl IncidentState {
    #[must_use]
    pub const fn empty() -> Self {
        Self
    }
}

crate::impl_ignored_unit_serde!(IncidentState);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PublicationConfig;

crate::impl_ignored_unit_serde!(PublicationConfig);
