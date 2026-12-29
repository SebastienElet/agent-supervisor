use std::{cell::Cell, error::Error};

use agent_supervisor_domain::{AdapterId, Timestamp};
use agent_supervisor_runtime::run::{AdapterSource, WakeupOutcome};
use agent_supervisor_store::store::RunLockAcquisition;
use serde_json::{Value, json};

pub(crate) use crate::plan_run_support::{Dispatcher, Harness, Source};

mod capacity;
mod delivery;
mod dependencies;
mod linear_and_issues;
mod manual_sessions;
mod pr_lifecycle;
mod preview;
mod queue;
mod reservations;
mod resilience;
mod upgrade;
