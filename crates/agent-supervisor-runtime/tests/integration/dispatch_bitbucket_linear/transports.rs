use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    rc::Rc,
};

use agent_supervisor_collect::{
    bitbucket::{BitbucketError, BktTransport},
    linear::{LinearError, LinearRequest, LinearResponse, LinearTransport},
};
use agent_supervisor_domain::{AdapterId, AdapterResult, ApiConsumption, Timestamp};
use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot};
use agent_supervisor_runtime::run::{AdapterSource, HerdrSource, RunError};
use serde_json::json;

use super::EmptyHerdr;

pub(super) struct StubBktTransport(pub serde_json::Value);

impl BktTransport for StubBktTransport {
    fn get(&self, path: &str) -> Result<String, BitbucketError> {
        self.0
            .get(path)
            .map(ToString::to_string)
            .ok_or_else(|| BitbucketError::Transport(format!("unexpected bkt path {path}")))
    }
}

pub(super) struct CountingLinearTransport {
    pub body: String,
    pub calls: Rc<Cell<usize>>,
}

impl LinearTransport for CountingLinearTransport {
    fn execute(&self, _request: &LinearRequest) -> Result<LinearResponse, LinearError> {
        self.calls.set(self.calls.get() + 1);
        Ok(LinearResponse {
            status_code: 200,
            headers: BTreeMap::new(),
            body: self.body.clone(),
        })
    }
}

pub(super) struct CountingHerdr {
    pub reads: Cell<usize>,
    pub appear_active_on_read: Option<usize>,
}

impl HerdrSource for CountingHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        let read = self.reads.get();
        self.reads.set(read + 1);
        let mut value =
            serde_json::to_value(EmptyHerdr.read_snapshot()?).map_err(HerdrError::InvalidJson)?;
        if self
            .appear_active_on_read
            .is_some_and(|threshold| read >= threshold)
        {
            *value
                .get_mut("active_issue_sessions")
                .ok_or(HerdrError::EmptySnapshot)? = json!(["ACME-42"]);
        }
        serde_json::from_value(value).map_err(HerdrError::InvalidJson)
    }
}

pub(super) struct SequenceLinearAdapter {
    pub results: RefCell<VecDeque<Result<AdapterResult, RunError>>>,
}

impl AdapterSource for SequenceLinearAdapter {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Linear
    }

    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        _now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        self.results
            .borrow_mut()
            .pop_front()
            .ok_or(RunError::InvalidConfig {
                reason: "exhausted sequence adapter",
            })?
    }
}
