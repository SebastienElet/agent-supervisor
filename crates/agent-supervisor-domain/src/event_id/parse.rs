use crate::{ExternalId, Forge, HerdrId, TicketState, Timestamp, Tracker, ValidationError};

use super::{EventId, parse_pr::parse_pr_event};

pub(super) const fn invalid_event_id(reason: &'static str) -> ValidationError {
    ValidationError::InvalidEventId { reason }
}

pub(super) fn strip_required_prefix<'a>(
    input: &'a str,
    prefix: &str,
    reason: &'static str,
) -> Result<&'a str, ValidationError> {
    input
        .strip_prefix(prefix)
        .ok_or(ValidationError::InvalidEventId { reason })
}

pub(super) fn is_canonical_decimal(raw: &str, allow_zero: bool) -> bool {
    let valid_leading = if allow_zero {
        raw.len() == 1 || !raw.starts_with('0')
    } else {
        !raw.starts_with('0')
    };
    !raw.is_empty() && valid_leading && raw.bytes().all(|b| b.is_ascii_digit())
}

pub(super) fn parse_event_id(s: &str) -> Result<EventId, ValidationError> {
    let (prefix, rest) = s
        .split_once(':')
        .ok_or(invalid_event_id("missing source prefix before `:`"))?;
    if prefix == "herdr" {
        return parse_herdr_event(rest);
    }
    if let Ok(forge) = prefix.parse::<Forge>() {
        return parse_pr_event(forge, rest);
    }
    if let Ok(tracker) = prefix.parse::<Tracker>() {
        return parse_ticket_event(tracker, rest);
    }
    Err(invalid_event_id("unknown forge or tracker prefix"))
}

fn parse_ticket_event(tracker: Tracker, rest: &str) -> Result<EventId, ValidationError> {
    let mut parts = rest.splitn(3, ':');
    let ticket_id_raw = parts.next().ok_or(invalid_event_id("missing ticket id"))?;
    let state_part = parts.next().ok_or(invalid_event_id(
        "missing `state=<state>` segment in ticket event id",
    ))?;
    if let Some(comment_id) = state_part.strip_prefix("comment=") {
        if parts.next().is_some() {
            return Err(invalid_event_id("unexpected ticket comment segment"));
        }
        return Ok(EventId::TicketComment {
            tracker,
            ticket_id: ExternalId::parse(ticket_id_raw)?,
            comment_id: ExternalId::parse(comment_id)?,
        });
    }
    let updated_part = parts.next().ok_or(invalid_event_id(
        "missing `updated=<timestamp>` segment in ticket event id",
    ))?;
    let state_raw = strip_required_prefix(
        state_part,
        "state=",
        "ticket event id requires `state=<state>`",
    )?;
    let updated_raw = strip_required_prefix(
        updated_part,
        "updated=",
        "ticket event id requires `updated=<timestamp>`",
    )?;
    Ok(EventId::Ticket {
        tracker,
        ticket_id: ExternalId::parse(ticket_id_raw)?,
        state: TicketState::parse(state_raw)?,
        updated_at: Timestamp::parse(updated_raw)?,
    })
}

fn parse_canonical_non_negative_u64(raw: &str) -> Result<u64, ValidationError> {
    if !is_canonical_decimal(raw, true) {
        return Err(invalid_event_id(
            "state_change_seq must be a canonical non-negative integer without leading zeros",
        ));
    }
    raw.parse()
        .map_err(|_| invalid_event_id("state_change_seq overflows u64"))
}

fn parse_herdr_event(rest: &str) -> Result<EventId, ValidationError> {
    let mut parts = rest.splitn(3, ':');
    let status_part = parts.next().ok_or(invalid_event_id(
        "missing `status=<status>` segment in herdr event id",
    ))?;
    let seq_part = parts.next().ok_or(invalid_event_id(
        "missing `seq=<n>` segment in herdr event id",
    ))?;
    let terminal_part = parts.next().ok_or(invalid_event_id(
        "missing `terminal=<id>` segment in herdr event id",
    ))?;
    let status_raw = strip_required_prefix(
        status_part,
        "status=",
        "herdr event id requires `status=<status>`",
    )?;
    let seq_raw = strip_required_prefix(seq_part, "seq=", "herdr event id requires `seq=<n>`")?;
    let terminal_raw = strip_required_prefix(
        terminal_part,
        "terminal=",
        "herdr event id requires `terminal=<id>`",
    )?;
    Ok(EventId::Herdr {
        terminal_id: HerdrId::parse(terminal_raw)?,
        status: status_raw.parse()?,
        state_change_seq: parse_canonical_non_negative_u64(seq_raw)?,
    })
}
