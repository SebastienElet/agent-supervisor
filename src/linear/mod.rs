mod cli;

pub use agent_supervisor_collect::linear::*;
pub use cli::{LinearArgs, run_cli};

use crate::state::{AdapterId, AdapterResult, ApiConsumption, Timestamp};

#[derive(Debug, Clone)]
pub struct LinearAdapterSource<T: LinearTransport> {
    config: LinearConfig,
    transport: T,
}

impl<T: LinearTransport> LinearAdapterSource<T> {
    #[must_use]
    pub const fn new(config: LinearConfig, transport: T) -> Self {
        Self { config, transport }
    }
}

impl<T: LinearTransport> crate::run::AdapterSource for LinearAdapterSource<T> {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Linear
    }

    fn collect_with_previous(
        &self,
        previous: Option<&AdapterResult>,
        now: Timestamp,
    ) -> Result<AdapterResult, crate::run::RunError> {
        collect_linear_with_previous(&self.config, previous, now, &self.transport)
            .map_err(crate::run::RunError::Linear)
    }

    fn collect(
        &self,
        previous_consumption: Option<&ApiConsumption>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, crate::run::RunError> {
        collect_linear(
            &self.config,
            previous_consumption,
            collected_at,
            &self.transport,
        )
        .map_err(crate::run::RunError::Linear)
    }
}
