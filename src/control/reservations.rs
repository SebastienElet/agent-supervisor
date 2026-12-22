use std::{
    io::{self, Write},
    process::ExitCode,
};

use clap::Args;

use crate::{
    claims::ClaimStore,
    digest::now_utc_timestamp,
    inspect::StateArgs,
    state::Timestamp,
    store::{RunLockAcquisition, StateStore, StoreError},
};

#[derive(Debug, Clone, Args)]
pub struct ReleaseReservationArgs {
    #[arg(
        value_name = "WORK_ID",
        help = "Work ID from status --json reservations"
    )]
    pub work_id: String,
    #[command(flatten)]
    pub state: StateArgs,
}

fn release(store: &StateStore, work: &str, now: &Timestamp) -> Result<bool, StoreError> {
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err(StoreError::InvalidCombination {
            reason: "supervisor pass is running; retry after it finishes",
        });
    };
    let mut state = lock.load_state()?.ok_or(StoreError::InvalidCombination {
        reason: "no saved supervisor state",
    })?;
    let Some(reservation) = state.planning().reservations.get(work) else {
        return Ok(false);
    };
    if !state.reservation_completed(work) {
        return Err(StoreError::InvalidCombination {
            reason: "only completed dispatched reservations can be released",
        });
    }
    let id = crate::store::DecisionId::parse(&reservation.candidate_id)?;
    if ClaimStore::from_store(store)
        .read_lease(&id)
        .map_err(|_| StoreError::InvalidCombination {
            reason: "cannot inspect reservation lease",
        })?
        .is_some()
    {
        return Err(StoreError::InvalidCombination {
            reason: "reservation has a lease; resolve it before releasing",
        });
    }
    state.set_updated_at(now.clone())?;
    state.retire_reservation(work, now)?;
    lock.save_state(&state)?;
    Ok(true)
}

#[must_use]
pub fn run_release_reservation(args: &ReleaseReservationArgs) -> ExitCode {
    let result = args.state.store().and_then(|store| {
        let now = args
            .state
            .at
            .as_ref()
            .map_or_else(now_utc_timestamp, |at| {
                Timestamp::parse(at).map_err(crate::digest::DigestError::Validation)
            })
            .map_err(|error| error.to_string())?;
        release(&store, &args.work_id, &now).map_err(|error| error.to_string())
    });
    match result {
        Ok(released) => {
            let outcome = if released {
                "Released reservation for"
            } else {
                "No reservation for"
            };
            if writeln!(io::stdout().lock(), "{outcome} {}", args.work_id).is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "release-reservation: {error}");
            ExitCode::FAILURE
        }
    }
}
