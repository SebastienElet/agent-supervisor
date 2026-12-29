use std::{cell::Cell, error::Error, fs};

use agent_supervisor_domain::{AdapterId, AdapterResult, RepositoryId, Timestamp};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot};
use agent_supervisor_runtime::run::{
    AdapterSource, HerdrSource, RunError, WakeupOutcome, run_pass_with_planning,
};
use agent_supervisor_store::store::{RunMode, StateStore};
use serde_json::{Value, json};

use crate::{
    fakes::{StaticHerdr, StubCodexbar},
    plan_run_support::{Dispatcher, Harness, Source},
};

mod inspection;
mod inspection_controls;
mod metrics;
