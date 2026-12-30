use std::path::Path;

use agent_supervisor_domain::{CommitSha, Forge};
use agent_supervisor_forge::dispatch::DispatchForgePort;
use agent_supervisor_process::{git::GitDispatchPort, herdr::HerdrControlPort};
use agent_supervisor_store::store::MachineState;

use super::{
    super::{HeadCheck, Session, check_live_pr_head, error, herdr, recovery},
    pull_request,
};
use crate::run::{RunError, WakeupBatch};

pub(in crate::run::dispatch) fn verify_head(
    forge: &dyn DispatchForgePort,
    batch: &WakeupBatch,
    state: &MachineState,
) -> Result<Option<CommitSha>, RunError> {
    if let Some(pr) = pull_request(batch, state) {
        let current_head = forge
            .view_pull_request_head(pr.repository(), pr.number().get())
            .map_err(error)?;
        match check_live_pr_head(pr.head_sha(), current_head.as_deref()) {
            HeadCheck::Match => {}
            HeadCheck::Moved(live_head) => return Ok(Some(live_head)),
            HeadCheck::MissingOrInvalid => {
                return Err(error("PR head changed before prompt submission"));
            }
        }
    }
    Ok(None)
}

pub(in crate::run::dispatch) enum LocalCheckoutCheck {
    Verified(Session),
    TransientSkip,
    Mismatch(String),
}

pub(in crate::run::dispatch) fn verify_local_checkout(
    herdr_port: &dyn HerdrControlPort,
    git: &dyn GitDispatchPort,
    session: &Session,
    forge: Forge,
    repository: &str,
    branch: &str,
    expected_head: &CommitSha,
) -> LocalCheckoutCheck {
    let Ok(snapshot) = herdr_port.snapshot() else {
        return LocalCheckoutCheck::TransientSkip;
    };
    let prefix = recovery::STALE_CHECKOUT_PREFIX;
    let expected = herdr::sanitize_reason_value(branch);
    let verified = match herdr::terminal_checkout(&snapshot, session) {
        herdr::TerminalCheckoutLookup::Ready(verified) => verified,
        herdr::TerminalCheckoutLookup::Busy => return LocalCheckoutCheck::TransientSkip,
        herdr::TerminalCheckoutLookup::Unverifiable => {
            return LocalCheckoutCheck::Mismatch(format!(
                "{prefix}session '{}' checkout could not be verified for {repository} ('{expected}'); inspect before relaunch",
                herdr::sanitize_reason_value(&session.terminal_id)
            ));
        }
    };
    match herdr::align_existing_checkout(
        git,
        Path::new(&verified.checkout_path),
        forge,
        repository,
        branch,
        expected_head,
    ) {
        herdr::CheckoutAlignment::Aligned => LocalCheckoutCheck::Verified(verified.session),
        herdr::CheckoutAlignment::RemoteHeadMoved(_) => LocalCheckoutCheck::TransientSkip,
        herdr::CheckoutAlignment::Unalignable(reason) => LocalCheckoutCheck::Mismatch(reason),
    }
}
