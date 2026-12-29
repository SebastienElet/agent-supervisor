mod adapter_memory;
mod decision;
mod error;
mod fs;
mod machine;
pub mod sqlite;

pub use adapter_memory::AdapterMemory;
pub use decision::{
    DecisionId, DecisionKind, DecisionRecord, DecisionStatus, DecisionTransition, DeliveryChannel,
    HumanDecisionContext, PersistedWebhookRoute,
};
pub use error::StoreError;
pub use fs::{
    RunLock, RunLockAcquisition, StagedPassCommit, StagedStateWrite, StatePaths, StateStore,
    default_state_root, load_blocked_file, load_observations, load_pass_journal, read_blocked_file,
    resolve_state_root,
};
pub use machine::{MachineState, RunMode, STATE_SCHEMA_VERSION};
pub use sqlite::{
    JsonBackupEntry, JsonBackupManifest, JsonImportReport, JsonRollbackReport, PassCommit,
    SqlitePragmas,
};
