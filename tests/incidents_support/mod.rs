use agent_supervisor_domain::{RepositoryId, Timestamp};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_runtime::incidents::IssueForge;
use agent_supervisor_runtime::plan::PlanPolicy;
use agent_supervisor_store::incidents::{
    Evidence, IncidentState, Intent, Observation, PublicationConfig, Receipt,
};
use std::cell::{Cell, RefCell};

pub type TestResult = Result<(), Box<dyn std::error::Error>>;
#[derive(Default)]
pub struct MemoryForge {
    pub writes: RefCell<Vec<Intent>>,
    pub reads: RefCell<Vec<String>>,
    pub fail_read: Cell<bool>,
    pub cut: Cell<bool>,
}
impl IssueForge for MemoryForge {
    fn find_marker(
        &self,
        _: &RepositoryId,
        marker: &str,
        _: Option<u64>,
    ) -> Result<Option<Receipt>, String> {
        self.reads.borrow_mut().push(marker.into());
        if self.fail_read.get() {
            return Err("Discovery unavailable".into());
        }
        Ok(self
            .writes
            .borrow()
            .iter()
            .position(|intent| intent.marker == marker)
            .map(|index| Receipt {
                issue: 7,
                revision: format!("revision-{index}"),
            }))
    }
    fn find_open(&self, _: &RepositoryId, fingerprint: &str) -> Result<Option<u64>, String> {
        if self.fail_read.get() {
            return Err("Discovery unavailable".into());
        }
        Ok(self
            .writes
            .borrow()
            .iter()
            .any(|intent| intent.body.contains(fingerprint))
            .then_some(7))
    }
    fn write(&self, intent: &Intent) -> Result<Receipt, String> {
        self.writes.borrow_mut().push(intent.clone());
        if self.cut.get() {
            return Err("Cut after forge accepted write".into());
        }
        Ok(Receipt {
            issue: 7,
            revision: format!("revision-{}", self.writes.borrow().len().saturating_sub(1)),
        })
    }
}
pub fn setup() -> Result<(IncidentState, PublicationConfig, PlanPolicy), Box<dyn std::error::Error>>
{
    let source = RepositoryId::parse("acme-corp/service")?;
    let mut policy = PlanPolicy::default();
    policy.repositories.insert(
        source.clone(),
        RepositoryRule {
            policy: RepositoryPolicy::Trusted,
            ..RepositoryRule::default()
        },
    );
    let config = PublicationConfig {
        target: RepositoryId::parse("acme-corp/harness")?,
        allowed_sources: vec![source],
    };
    let mut state = IncidentState::default();
    state.observe(&[observation("1")?], &time(0)?)?;
    Ok((state, config, policy))
}
pub fn observation(epoch: &str) -> Result<Observation, Box<dyn std::error::Error>> {
    Ok(Observation {
        task: "acme-corp/service#42".into(),
        epoch: epoch.into(),
        source: Some(RepositoryId::parse("acme-corp/service")?),
        step: "implement".into(),
        harness_version: "0.3.0".into(),
        harness_build_id: None,
        attempts: 2,
        blocked: true,
        wait: None,
        evidence: Evidence::StartUnverified,
    })
}
pub fn time(minute: u8) -> Result<Timestamp, agent_supervisor_domain::ValidationError> {
    Timestamp::parse(format!("2026-01-01T00:{minute:02}:00Z"))
}
