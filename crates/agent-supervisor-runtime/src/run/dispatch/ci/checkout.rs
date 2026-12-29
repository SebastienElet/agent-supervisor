use agent_supervisor_domain::{CommitSha, Forge};
use agent_supervisor_forge::dispatch::DispatchForgePort;
use agent_supervisor_process::{git::GitDispatchPort, herdr::HerdrControlPort};
use agent_supervisor_store::store::MachineState;

use super::{
    super::{Session, error, herdr, recovery},
    pull_request,
};
use crate::run::{RunError, WakeupBatch};

pub(in crate::run::dispatch) fn verify_head(
    forge: &dyn DispatchForgePort,
    batch: &WakeupBatch,
    state: &MachineState,
) -> Result<(), RunError> {
    if let Some(pr) = pull_request(batch, state) {
        let current_head = forge
            .view_pull_request_head(pr.repository(), pr.number().get())
            .map_err(error)?;
        if current_head.as_deref() != Some(pr.head_sha().as_str()) {
            return Err(error("PR head changed before prompt submission"));
        }
    }
    Ok(())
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
    let display = herdr::sanitize_reason_value(&verified.checkout_path);
    match git.repository_matches(&verified.checkout_path, forge, repository) {
        Ok(true) => {}
        Ok(false) => {
            return LocalCheckoutCheck::Mismatch(format!(
                "{prefix}'{display}' does not belong to {repository}; inspect before relaunch"
            ));
        }
        Err(_) => {
            return LocalCheckoutCheck::Mismatch(format!(
                "{prefix}'{display}' repository could not be verified for {repository}; inspect before relaunch"
            ));
        }
    }
    match git.current_branch(&verified.checkout_path) {
        Ok(current) if current.trim() == branch => {}
        Ok(current) if current.trim().is_empty() => {
            return LocalCheckoutCheck::Mismatch(format!(
                "{prefix}'{display}' is on a detached HEAD instead of expected branch '{expected}'; inspect before relaunch"
            ));
        }
        Ok(current) => {
            return LocalCheckoutCheck::Mismatch(format!(
                "{prefix}'{display}' is on branch '{}' instead of expected branch '{expected}'; inspect before relaunch",
                herdr::sanitize_reason_value(&current)
            ));
        }
        Err(_) => {
            return LocalCheckoutCheck::Mismatch(format!(
                "{prefix}'{display}' branch could not be verified (expected '{expected}'); inspect before relaunch"
            ));
        }
    }
    match git.head_commit(&verified.checkout_path) {
        Ok(local_head) if local_head == *expected_head => {
            LocalCheckoutCheck::Verified(verified.session)
        }
        Ok(local_head) => LocalCheckoutCheck::Mismatch(format!(
            "{prefix}'{display}' is at commit '{local_head}' instead of expected PR head '{expected_head}'; align or clean checkout before relaunch"
        )),
        Err(_) => LocalCheckoutCheck::Mismatch(format!(
            "{prefix}'{display}' HEAD commit could not be verified against expected PR head '{expected_head}'; inspect before relaunch"
        )),
    }
}
