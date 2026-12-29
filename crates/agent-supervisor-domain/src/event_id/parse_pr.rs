use std::num::NonZeroU32;

use crate::{
    CommitSha, ExternalId, Forge, PullRequestKey, PullRequestNumber, RepositoryId, ValidationError,
};

use super::{
    EventId,
    parse::{invalid_event_id, is_canonical_decimal, strip_required_prefix},
};

fn parse_canonical_positive_u64(raw: &str) -> Result<PullRequestNumber, ValidationError> {
    if !is_canonical_decimal(raw, false) {
        return Err(invalid_event_id(
            "pull request number must be a canonical positive integer without leading zeros",
        ));
    }
    let parsed: u64 = raw
        .parse()
        .map_err(|_| invalid_event_id("pull request number overflows u64"))?;
    PullRequestNumber::new(parsed)
}

fn parse_canonical_positive_u32(raw: &str) -> Result<NonZeroU32, ValidationError> {
    if !is_canonical_decimal(raw, false) {
        return Err(invalid_event_id(
            "attempt must be a canonical positive integer without leading zeros",
        ));
    }
    let parsed: u32 = raw
        .parse()
        .map_err(|_| invalid_event_id("attempt overflows u32"))?;
    NonZeroU32::new(parsed).ok_or(invalid_event_id("attempt must be >= 1"))
}

fn split_exact_two<'a>(
    input: &'a str,
    missing_first: &'static str,
    missing_second: &'static str,
    trailing: &'static str,
) -> Result<(&'a str, &'a str), ValidationError> {
    let mut parts = input.split(':');
    let first = parts.next().ok_or(ValidationError::InvalidEventId {
        reason: missing_first,
    })?;
    let second = parts.next().ok_or(ValidationError::InvalidEventId {
        reason: missing_second,
    })?;
    if parts.next().is_some() {
        return Err(invalid_event_id(trailing));
    }
    Ok((first, second))
}

fn parse_ci_event(pr: PullRequestKey, ci_rest: &str) -> Result<EventId, ValidationError> {
    let mut parts = ci_rest.split(':');
    let ci_id_raw = parts.next().ok_or(invalid_event_id("missing ci id"))?;
    let attempt_part = parts.next().ok_or(invalid_event_id(
        "missing `attempt=<k>` segment in ci event id",
    ))?;
    let conclusion_raw = parts.next().ok_or(invalid_event_id(
        "missing conclusion segment in ci event id",
    ))?;
    if parts.next().is_some() {
        return Err(invalid_event_id(
            "unexpected trailing segment in ci event id",
        ));
    }
    let attempt_raw = strip_required_prefix(
        attempt_part,
        "attempt=",
        "ci event id requires `attempt=<k>`",
    )?;
    Ok(EventId::CiRun {
        pr,
        ci_id: ExternalId::parse(ci_id_raw)?,
        attempt: parse_canonical_positive_u32(attempt_raw)?,
        conclusion: conclusion_raw.parse()?,
    })
}

pub(super) fn parse_pr_event(forge: Forge, rest: &str) -> Result<EventId, ValidationError> {
    let (repo_and_number, suffix) = rest.split_once(':').ok_or(invalid_event_id(
        "missing PR event payload after `forge:repo#n:`",
    ))?;
    let (repo_raw, number_raw) = repo_and_number
        .split_once('#')
        .ok_or(invalid_event_id("missing `#<number>` in PR event id"))?;
    if number_raw.contains('#') {
        return Err(invalid_event_id("unexpected `#` in PR number"));
    }
    let pr = PullRequestKey::new(
        forge,
        RepositoryId::parse(repo_raw)?,
        parse_canonical_positive_u64(number_raw)?,
    );

    if let Some(sha_raw) = suffix.strip_prefix("head=") {
        return Ok(EventId::PullRequestHead {
            pr,
            head_sha: CommitSha::parse(sha_raw)?,
        });
    }
    if let Some(ci_rest) = suffix.strip_prefix("ci=") {
        return parse_ci_event(pr, ci_rest);
    }
    if let Some(review_rest) = suffix.strip_prefix("review=") {
        let (review_id_raw, decision_raw) = split_exact_two(
            review_rest,
            "missing review id",
            "missing review decision",
            "unexpected trailing segment in review event id",
        )?;
        return Ok(EventId::Review {
            pr,
            review_id: ExternalId::parse(review_id_raw)?,
            decision: decision_raw.parse()?,
        });
    }
    if let Some(comment_raw) = suffix.strip_prefix("comment=") {
        return Ok(EventId::Comment {
            pr,
            comment_id: ExternalId::parse(comment_raw)?,
        });
    }
    if let Some(task_rest) = suffix.strip_prefix("task=") {
        let (task_id_raw, state_raw) = split_exact_two(
            task_rest,
            "missing task id",
            "missing task state",
            "unexpected trailing segment in task event id",
        )?;
        return Ok(EventId::Task {
            pr,
            task_id: ExternalId::parse(task_id_raw)?,
            state: state_raw.parse()?,
        });
    }

    Err(invalid_event_id("unknown PR event kind"))
}
