use std::error::Error;

use agent_supervisor_domain::lifecycle::{
    FencingToken, IntentionKind, IntentionState, LifecycleError, Observation, ProbeOutcome,
    ProbeResolution, ReconcileContext, UnknownReason, WorkItemCommand, WorkItemObservations,
    reconcile,
};

use super::{
    fixtures::{Rng, make_intention, text, ts},
    sim::SimItem,
};

impl SimItem {
    pub(super) fn run_intention(
        &mut self,
        rng: &mut Rng,
        kind: IntentionKind,
        obs: &WorkItemObservations,
        now_secs: u64,
    ) -> Result<(), Box<dyn Error>> {
        let (token_num, attempt) = (self.next_token, self.attempt);
        self.next_token += 1;
        self.attempt += 1;
        let (token, intention) =
            make_intention(self.lifecycle.id(), kind, attempt, token_num, now_secs)?;
        self.lifecycle.register_intention(intention.clone())?;
        assert!(matches!(
            self.lifecycle.register_intention(intention),
            Err(LifecycleError::IntentionAlreadyInFlight { .. })
        ));
        let ctx = ReconcileContext {
            now: ts(now_secs)?,
            has_capacity: true,
            completion_confirm_secs: 300,
        };
        assert!(matches!(
            reconcile(&self.lifecycle, obs, &ctx),
            WorkItemCommand::DispatchPendingIntention { kind: got, .. } if got == kind
        ));
        let mut unknown_obs = obs.clone();
        unknown_obs.checkout = Observation::unknown(UnknownReason::Unobserved);
        assert!(reconcile(&self.lifecycle, &unknown_obs, &ctx).is_suspended());
        if rng.chance(1, 3) {
            self.lifecycle.mark_intention_uncertain(
                token,
                ts(now_secs)?,
                text("crash before dispatch")?,
            )?;
            return Ok(());
        }
        self.lifecycle
            .mark_intention_dispatched(token, ts(now_secs)?)?;
        self.settle_after_dispatch(rng, kind, token, now_secs + 1, "rpc timeout")
    }

    pub(super) fn resolve_probe(
        &mut self,
        rng: &mut Rng,
        kind: IntentionKind,
        token: FencingToken,
        now_secs: u64,
    ) -> Result<(), Box<dyn Error>> {
        assert!(matches!(
            self.lifecycle.confirm_intention(token, ts(now_secs)?),
            Err(LifecycleError::ProbeRequiredBeforeReemission { .. })
        ));
        let outcome = match rng.next_mod(3) {
            0 => ProbeOutcome::StillUnknown {
                reason: UnknownReason::Unobserved,
            },
            1 => ProbeOutcome::EffectObserved,
            _ => ProbeOutcome::EffectConfirmedAbsent,
        };
        match self
            .lifecycle
            .resolve_uncertain_intention(token, &outcome, ts(now_secs)?)?
        {
            ProbeResolution::Confirmed => {
                self.lifecycle.clear_confirmed_intention(token)?;
                self.apply_effect(kind)?;
            }
            ProbeResolution::ClearedForReemission | ProbeResolution::RemainsUncertain => {}
        }
        Ok(())
    }

    pub(super) fn settle_dispatched_intention(
        &mut self,
        rng: &mut Rng,
        now_secs: u64,
    ) -> Result<(), Box<dyn Error>> {
        let Some(intention) = self.lifecycle.active_intention() else {
            return Ok(());
        };
        if !matches!(intention.state(), IntentionState::Dispatched { .. }) {
            return Ok(());
        }
        let (kind, token) = (intention.kind(), intention.fencing_token());
        self.settle_after_dispatch(rng, kind, token, now_secs, "delayed rpc timeout")
    }

    fn settle_after_dispatch(
        &mut self,
        rng: &mut Rng,
        kind: IntentionKind,
        token: FencingToken,
        at_secs: u64,
        timeout_reason: &str,
    ) -> Result<(), Box<dyn Error>> {
        match rng.next_mod(3) {
            0 => {
                self.lifecycle.mark_intention_uncertain(
                    token,
                    ts(at_secs)?,
                    text(timeout_reason)?,
                )?;
            }
            1 => {
                self.lifecycle.confirm_intention(token, ts(at_secs)?)?;
                self.lifecycle.clear_confirmed_intention(token)?;
                self.apply_effect(kind)?;
            }
            _ => {}
        }
        Ok(())
    }
}
