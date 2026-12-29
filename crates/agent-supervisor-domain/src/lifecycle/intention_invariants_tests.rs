use std::{error::Error, num::NonZeroU64};

use crate::NonEmptyText;

use super::{
    ActiveIntention, FencingToken, IdempotencyKey, IntentionKind, IntentionState, LifecycleError,
    NoOpReason, ProbeOutcome, ProbeResolution, UnknownReason, WorkItemCommand, WorkItemLifecycle,
    reconcile,
    test_support::{
        lease, pending_start_intention, ready_observations, reconcile_ctx, ts, work_item,
    },
};

#[test]
fn invariant_1_at_most_one_intention_and_monotonic_fencing() -> Result<(), Box<dyn Error>> {
    let now = ts("2026-12-28T10:00:00Z")?;
    let id = work_item("acme/service", "issue-303", 1)?;
    let mut lifecycle = WorkItemLifecycle::new(id.clone());
    let obs = ready_observations(&now)?;
    let ctx = reconcile_ctx(now.clone());

    let (token1, key1, intention1) = pending_start_intention(
        &id,
        "sup-a",
        1,
        "2026-12-28T10:00:00Z",
        "2026-12-28T10:05:00Z",
        now.clone(),
    )?;
    lifecycle.register_intention(intention1)?;

    assert_eq!(
        reconcile(&lifecycle, &obs, &ctx),
        WorkItemCommand::DispatchPendingIntention {
            idempotency_key: key1.clone(),
            kind: IntentionKind::StartSession,
            fencing_token: token1,
        }
    );

    let (_, _, duplicate) = pending_start_intention(
        &id,
        "sup-a",
        2,
        "2026-12-28T10:00:10Z",
        "2026-12-28T10:05:10Z",
        now,
    )?;
    assert_eq!(
        lifecycle.register_intention(duplicate),
        Err(LifecycleError::IntentionAlreadyInFlight { key: key1.clone() })
    );

    lifecycle.mark_intention_dispatched(token1, ts("2026-12-28T10:00:05Z")?)?;
    assert_eq!(
        reconcile(&lifecycle, &obs, &ctx),
        WorkItemCommand::NoOp {
            reason: NoOpReason::IntentionInFlight {
                idempotency_key: key1,
            },
        }
    );

    let stale_token = FencingToken::new(99)?;
    assert_eq!(
        lifecycle.mark_intention_uncertain(
            stale_token,
            ts("2026-12-28T10:00:15Z")?,
            NonEmptyText::parse("rpc timeout")?,
        ),
        Err(LifecycleError::StaleFencingToken {
            expected: token1,
            received: stale_token,
        })
    );
    Ok(())
}

#[test]
fn invariant_1_uncertain_intention_requires_probe_before_reemission() -> Result<(), Box<dyn Error>>
{
    let now = ts("2026-12-28T10:00:00Z")?;
    let id = work_item("acme/service", "issue-303", 1)?;
    let mut lifecycle = WorkItemLifecycle::new(id.clone());
    let obs = ready_observations(&now)?;
    let ctx = reconcile_ctx(now.clone());

    let (token1, key1, intention1) = pending_start_intention(
        &id,
        "sup-a",
        1,
        "2026-12-28T10:00:00Z",
        "2026-12-28T10:05:00Z",
        now.clone(),
    )?;
    lifecycle.register_intention(intention1)?;
    lifecycle.mark_intention_dispatched(token1, ts("2026-12-28T10:00:05Z")?)?;
    lifecycle.mark_intention_uncertain(
        token1,
        ts("2026-12-28T10:00:15Z")?,
        NonEmptyText::parse("rpc timeout")?,
    )?;
    assert!(lifecycle.requires_intention_probe());

    let cmd = reconcile(&lifecycle, &obs, &ctx);
    assert_eq!(
        cmd,
        WorkItemCommand::ProbeUncertainIntention {
            idempotency_key: key1.clone(),
            kind: IntentionKind::StartSession,
            fencing_token: token1,
        }
    );
    assert!(!cmd.has_external_effect());
    assert_eq!(
        lifecycle.confirm_intention(token1, ts("2026-12-28T10:00:20Z")?),
        Err(LifecycleError::ProbeRequiredBeforeReemission { key: key1 })
    );
    let still_unknown = ProbeOutcome::StillUnknown {
        reason: UnknownReason::Unobserved,
    };
    assert_eq!(
        lifecycle.resolve_uncertain_intention(
            token1,
            &still_unknown,
            ts("2026-12-28T10:00:25Z")?
        )?,
        ProbeResolution::RemainsUncertain
    );
    assert_eq!(
        lifecycle.resolve_uncertain_intention(
            token1,
            &ProbeOutcome::EffectConfirmedAbsent,
            ts("2026-12-28T10:00:30Z")?,
        )?,
        ProbeResolution::ClearedForReemission
    );

    let key2 = IdempotencyKey::derive(
        &id,
        IntentionKind::StartSession,
        NonZeroU64::new(2).ok_or("non-zero")?,
    );
    let stale_reemission = ActiveIntention::new_pending(
        key2,
        IntentionKind::StartSession,
        lease("sup-old", 1, "2026-12-28T10:00:31Z", "2026-12-28T10:05:31Z")?,
        now,
    );
    assert_eq!(
        lifecycle.register_intention(stale_reemission),
        Err(LifecycleError::StaleFencingToken {
            expected: token1,
            received: token1,
        })
    );
    Ok(())
}

#[test]
fn invariant_1_probe_effect_observed_confirms_without_reemission() -> Result<(), Box<dyn Error>> {
    let now = ts("2026-12-28T10:00:00Z")?;
    let id = work_item("acme/service", "issue-303", 1)?;
    let mut lifecycle = WorkItemLifecycle::new(id.clone());
    let (token, _, intention) = pending_start_intention(
        &id,
        "sup-b",
        2,
        "2026-12-28T10:00:35Z",
        "2026-12-28T10:05:35Z",
        now,
    )?;
    lifecycle.register_intention(intention)?;
    lifecycle.mark_intention_uncertain(
        token,
        ts("2026-12-28T10:00:40Z")?,
        NonEmptyText::parse("disconnect")?,
    )?;
    let observed = lifecycle.resolve_uncertain_intention(
        token,
        &ProbeOutcome::EffectObserved,
        ts("2026-12-28T10:00:45Z")?,
    )?;
    assert_eq!(observed, ProbeResolution::Confirmed);
    assert!(matches!(
        lifecycle.active_intention().map(ActiveIntention::state),
        Some(IntentionState::Confirmed { .. })
    ));
    lifecycle.clear_confirmed_intention(token)?;
    assert!(lifecycle.active_intention().is_none());
    Ok(())
}
