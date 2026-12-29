use std::{cell::RefCell, collections::BTreeMap};

use agent_supervisor_collect::linear::{
    LinearError, LinearRequest, LinearResponse, LinearTransport,
};

pub(crate) const COMPLETE: &str = include_str!("../fixtures/linear/complete.json");

pub(crate) struct RecordingTransport {
    pub calls: RefCell<Vec<LinearRequest>>,
    pub response: LinearResponse,
}

impl RecordingTransport {
    pub(crate) fn complete() -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            response: LinearResponse {
                status_code: 200,
                body: COMPLETE.to_owned(),
                headers: BTreeMap::from([
                    ("X-Complexity".to_owned(), "850".to_owned()),
                    ("X-RateLimit-Requests-Limit".to_owned(), "2500".to_owned()),
                    (
                        "X-RateLimit-Requests-Remaining".to_owned(),
                        "2499".to_owned(),
                    ),
                    (
                        "X-RateLimit-Complexity-Limit".to_owned(),
                        "3000000".to_owned(),
                    ),
                    (
                        "X-RateLimit-Complexity-Remaining".to_owned(),
                        "2999150".to_owned(),
                    ),
                ]),
            },
        }
    }
}

impl LinearTransport for RecordingTransport {
    fn execute(&self, request: &LinearRequest) -> Result<LinearResponse, LinearError> {
        self.calls.borrow_mut().push(request.clone());
        Ok(self.response.clone())
    }
}
