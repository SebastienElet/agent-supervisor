use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    error::Error,
    fs,
    path::{Path, PathBuf},
};

use agent_supervisor_config::{Permission, WorkflowConfig, WorkflowForge};
use agent_supervisor_domain::CommitSha;
use agent_supervisor_forge::{
    CodingAgent, Evaluation, ForgePort, Result, Snapshot, Target, WithdrawReviewOutcome,
};

use crate::runtime_support::temp_root::TempRoot;

pub(crate) use crate::runtime_support::TestResult;
pub(crate) const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
pub(crate) const NEXT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

const ALL_PERMISSIONS: &[&str] = &["publish", "approve", "merge"];
const BOTS_LINE: &str =
    "bots = [\"1001\", \"1002\", \"work-bot\", \"{11111111-1111-1111-1111-111111111111}\"]";

pub(crate) struct Harness {
    root: TempRoot,
}

impl Harness {
    pub(crate) fn new() -> std::result::Result<Self, Box<dyn Error>> {
        let root = TempRoot::new("forge", "review")?;
        fs::write(
            root.join("review.md"),
            "Review {{pr.head}} in {{repo}}: {{pr.description}}",
        )?;
        fs::write(
            root.join("fix.md"),
            "Fix {{pr.head}} in {{repo}}: {{steps.review-loop.review.result}}",
        )?;
        Ok(Self { root })
    }

    pub(crate) fn path(&self) -> &Path {
        self.root.path()
    }

    pub(crate) fn join(&self, segment: impl AsRef<Path>) -> PathBuf {
        self.root.join(segment)
    }

    pub(crate) fn default_config(&self) -> std::result::Result<WorkflowConfig, Box<dyn Error>> {
        self.config("work", "acme-corp/service", "1001", ALL_PERMISSIONS, true)
    }

    pub(crate) fn enable_review_yield(
        &self,
        mode: &str,
    ) -> std::result::Result<WorkflowConfig, Box<dyn Error>> {
        let path = self.join("config.toml");
        let raw = fs::read_to_string(&path)?.replace(
            "forge = \"github\"",
            &format!("forge = \"github\"\nreview_yield = \"{mode}\""),
        );
        fs::write(&path, raw)?;
        Ok(WorkflowConfig::load(self.path())?)
    }

    pub(crate) fn config(
        &self,
        context: &str,
        selector: &str,
        bot: &str,
        permissions: &[&str],
        opt_in: bool,
    ) -> std::result::Result<WorkflowConfig, Box<dyn Error>> {
        self.config_for_forge(context, "github", selector, bot, permissions, opt_in)
    }

    pub(crate) fn config_for_forge(
        &self,
        context: &str,
        forge: &str,
        selector: &str,
        bot: &str,
        permissions: &[&str],
        opt_in: bool,
    ) -> std::result::Result<WorkflowConfig, Box<dyn Error>> {
        let grants = permissions
            .iter()
            .map(|p| format!("\"{p}\""))
            .collect::<Vec<_>>()
            .join(",");
        let review_block = |header: &str| {
            if opt_in {
                format!(
                    "[{header}.review]\nworkflow = \"review-loop\"\nreviewer = \"2001\"\ncheckout = \"/tmp/acme-corp/service\"\nagent_home = \"/tmp/work-bot\"\ntests = [\"cargo\", \"test\"]"
                )
            } else {
                String::new()
            }
        };
        let rule_section = if selector == "*" {
            let opt = review_block(&format!("contexts.{context}"));
            format!(
                "[contexts.{context}]\n{BOTS_LINE}\npermissions = [{grants}]\nworkflows = [\"review-loop\"]\n{opt}\n[contexts.{context}.repositories.\"acme-corp/service\"]\nforge = \"{forge}\"\n"
            )
        } else if let Some(owner) = selector.strip_suffix("/*") {
            let opt = review_block(&format!("contexts.{context}.owners.\"{owner}\""));
            format!(
                "[contexts.{context}]\n{BOTS_LINE}\n[contexts.{context}.owners.\"{owner}\"]\npermissions = [{grants}]\nworkflows = [\"review-loop\"]\n{opt}\n[contexts.{context}.repositories.\"acme-corp/service\"]\nforge = \"{forge}\"\n"
            )
        } else {
            let opt = review_block(&format!(
                "contexts.{context}.repositories.\"{selector}\".bots.\"{bot}\""
            ));
            format!(
                "[contexts.{context}]\n{BOTS_LINE}\n[contexts.{context}.repositories.\"{selector}\"]\nforge = \"{forge}\"\n[contexts.{context}.repositories.\"{selector}\".bots.\"{bot}\"]\npermissions = [{grants}]\nworkflows = [\"review-loop\"]\n{opt}\n"
            )
        };
        fs::write(
            self.join("config.toml"),
            format!(
                r#"
version = 1
[workflows.review-loop.steps.review]
on = ["review_requested"]
priority = 100
action = "agent"
prompt = "review.md"
variables = ["repo", "pr.head", "pr.description"]
[workflows.review-loop.steps.fix]
on = ["changes_requested"]
priority = 90
action = "agent"
prompt = "fix.md"
variables = ["repo", "pr.head", "steps.review-loop.review.result"]
{rule_section}
"#
            ),
        )?;
        Ok(WorkflowConfig::load(self.path())?)
    }
}

pub(crate) fn target() -> Target {
    Target {
        context: "work".into(),
        forge: WorkflowForge::Github,
        repository: "acme-corp/service".into(),
        number: 7,
        bot: "1001".into(),
    }
}

pub(crate) fn snapshot() -> std::result::Result<Snapshot, Box<dyn Error>> {
    Ok(Snapshot {
        head: CommitSha::parse(SHA)?,
        bot: "1001".into(),
        requested_reviewers: vec!["2001".into()],
        reviewer_logins: BTreeMap::from([("2001".into(), "work-bot".into())]),
        open: true,
        ci_green: true,
        protections_satisfied: true,
        additional_approver: false,
        can_publish: true,
        can_approve: true,
        can_merge: true,
        title: "Improve service".into(),
        description: "Neutral task data".into(),
        branch: "service-fix".into(),
    })
}

pub(crate) struct ForgeStub {
    pub current: RefCell<Snapshot>,
    pub writes: RefCell<Vec<(Permission, Evaluation)>>,
    pub withdrawals: RefCell<Vec<String>>,
    pub withdraw_outcome: Cell<WithdrawReviewOutcome>,
    pub add_reviewer_at: RefCell<Option<(usize, String)>>,
    pub reads: Cell<usize>,
    pub change_at: Cell<Option<usize>>,
    pub fail_write: Cell<bool>,
    pub fail_read: Cell<bool>,
}

impl ForgeStub {
    pub(crate) fn new() -> std::result::Result<Self, Box<dyn Error>> {
        Ok(Self {
            current: RefCell::new(snapshot()?),
            writes: RefCell::new(vec![]),
            withdrawals: RefCell::new(vec![]),
            withdraw_outcome: Cell::new(WithdrawReviewOutcome::Withdrawn),
            add_reviewer_at: RefCell::new(None),
            reads: Cell::new(0),
            change_at: Cell::new(None),
            fail_write: Cell::new(false),
            fail_read: Cell::new(false),
        })
    }
}

impl ForgePort for ForgeStub {
    fn snapshot(&self, _: &Target) -> Result<Snapshot> {
        self.reads.set(self.reads.get() + 1);
        if self.fail_read.get() {
            return Err("unavailable evidence".into());
        }
        if self.change_at.get() == Some(self.reads.get()) {
            self.current.borrow_mut().head = CommitSha::parse(NEXT).map_err(|e| e.to_string())?;
        }
        if let Some((at, reviewer)) = self.add_reviewer_at.borrow().as_ref()
            && *at == self.reads.get()
        {
            self.current
                .borrow_mut()
                .requested_reviewers
                .push(reviewer.clone());
        }
        Ok(self.current.borrow().clone())
    }

    fn write(&self, _: &Target, permission: Permission, verdict: &Evaluation) -> Result<()> {
        self.writes.borrow_mut().push((permission, verdict.clone()));
        if self.fail_write.get() {
            Err("permission denied or uncertain write".into())
        } else {
            Ok(())
        }
    }

    fn withdraw_review_request(
        &self,
        _: &Target,
        reviewer_login: &str,
    ) -> Result<WithdrawReviewOutcome> {
        let outcome = self.withdraw_outcome.get();
        if outcome == WithdrawReviewOutcome::Withdrawn {
            self.withdrawals
                .borrow_mut()
                .push(reviewer_login.to_owned());
        }
        Ok(outcome)
    }
}

#[derive(Default)]
pub(crate) struct AgentStub {
    pub calls: Cell<usize>,
    pub needs_fix: Cell<bool>,
}

impl CodingAgent for AgentStub {
    fn evaluate(&self, _: &WorkflowConfig, _: &Target, snapshot: &Snapshot) -> Result<Evaluation> {
        self.calls.set(self.calls.get() + 1);
        Ok(Evaluation {
            head: snapshot.head.clone(),
            needs_fix: self.needs_fix.get(),
            changes: "Reviewed service".into(),
            tests: "cargo test passed".into(),
            caveats: "None".into(),
        })
    }
}
