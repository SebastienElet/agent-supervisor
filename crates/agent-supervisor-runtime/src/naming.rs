use std::collections::BTreeSet;

use agent_supervisor_domain::naming::{
    ISSUE_BRANCH_DASH_PREFIX, PR_WORK_ID_PREFIXES, strip_pr_work_id_prefix,
};

pub const DEFAULT_WORKSPACE_LABEL: &str = "work";
pub const WORKSPACE_ITEM_LABEL_PREFIX: char = '#';

pub const DEFAULT_AGENT_NAME: &str = DEFAULT_WORKSPACE_LABEL;
pub const PR_AGENT_NAME_PREFIX: &str = "pr-";
pub const ISSUE_AGENT_NAME_PREFIX: &str = ISSUE_BRANCH_DASH_PREFIX;
pub const HERDR_AGENT_NAME_MAX_LEN: usize = 32;
pub const HERDR_AGENT_NAME_TAKEN_CODE: &str = "agent_name_taken";
pub const MAX_AGENT_NAME_START_ATTEMPTS: usize = 16;

#[must_use]
pub const fn is_herdr_agent_name_start(byte: u8) -> bool {
    byte.is_ascii_lowercase()
}

#[must_use]
pub const fn is_herdr_agent_name_char(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
}

#[must_use]
pub fn is_valid_herdr_agent_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= HERDR_AGENT_NAME_MAX_LEN
        && bytes
            .first()
            .copied()
            .is_some_and(is_herdr_agent_name_start)
        && bytes.iter().copied().all(is_herdr_agent_name_char)
}

#[must_use]
pub fn is_herdr_agent_name_taken(raw: &str) -> bool {
    let trimmed = raw.trim();
    let payload = trimmed
        .strip_prefix("herdr rejected operation:")
        .map_or(trimmed, str::trim);
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(payload) {
        return parsed
            .pointer("/error/code")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            == Some(HERDR_AGENT_NAME_TAKEN_CODE);
    }
    payload.contains(HERDR_AGENT_NAME_TAKEN_CODE)
}

fn short_work_label(work_id: &str) -> Option<&str> {
    strip_pr_work_id_prefix(work_id)
        .rsplit('/')
        .next()
        .map(str::trim)
        .filter(|label| {
            !label.is_empty() && !label.starts_with('-') && !label.contains(char::is_control)
        })
}

#[must_use]
pub fn workspace_label(work_id: &str) -> &str {
    let Some(short) = short_work_label(work_id) else {
        return DEFAULT_WORKSPACE_LABEL;
    };
    if let Some(hash) = short.rfind(WORKSPACE_ITEM_LABEL_PREFIX)
        && let Some(item) = short.get(hash..)
        && let Some(number) = item.strip_prefix(WORKSPACE_ITEM_LABEL_PREFIX)
    {
        if !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()) {
            return item;
        }
        if number.is_empty() {
            return DEFAULT_WORKSPACE_LABEL;
        }
    }
    short
}

#[must_use]
pub fn item_workspace_label(item_id: &str) -> String {
    format!("{WORKSPACE_ITEM_LABEL_PREFIX}{item_id}")
}

fn is_ascii_digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn truncate_agent_name_prefix(base: &str, max_len: usize) -> String {
    let end = base.len().min(max_len);
    let truncated = base.get(..end).unwrap_or(DEFAULT_AGENT_NAME);
    let trimmed = truncated.trim_end_matches(['-', '_']);
    if trimmed.is_empty() {
        truncated.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn sanitize_agent_base_name(raw: &str) -> String {
    let mut sanitized = String::with_capacity(raw.len().min(HERDR_AGENT_NAME_MAX_LEN));
    let mut pending_dash = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() || lower == '_' {
            if pending_dash && !sanitized.is_empty() {
                sanitized.push('-');
            }
            pending_dash = false;
            sanitized.push(lower);
        } else if lower == '-' || !sanitized.is_empty() {
            pending_dash = true;
        }
    }
    let trimmed = sanitized.trim_end_matches(['-', '_']);
    if trimmed.is_empty()
        || !trimmed
            .as_bytes()
            .first()
            .copied()
            .is_some_and(is_herdr_agent_name_start)
    {
        return DEFAULT_AGENT_NAME.to_owned();
    }
    truncate_agent_name_prefix(trimmed, HERDR_AGENT_NAME_MAX_LEN)
}

#[must_use]
pub fn agent_base_name(work_id: &str) -> String {
    let trimmed = work_id.trim();
    if trimmed.is_empty() {
        return DEFAULT_AGENT_NAME.to_owned();
    }
    if let Some(rest) = PR_WORK_ID_PREFIXES
        .into_iter()
        .find_map(|prefix| trimmed.strip_prefix(prefix))
    {
        return match rest.rsplit_once('#') {
            Some((_, number)) if is_ascii_digits(number) => truncate_agent_name_prefix(
                &format!("{PR_AGENT_NAME_PREFIX}{number}"),
                HERDR_AGENT_NAME_MAX_LEN,
            ),
            _ => DEFAULT_AGENT_NAME.to_owned(),
        };
    }
    if let Some((repo, number)) = trimmed.rsplit_once('#') {
        if !repo.is_empty() && !repo.contains(':') && is_ascii_digits(number) {
            return truncate_agent_name_prefix(
                &format!("{ISSUE_AGENT_NAME_PREFIX}{number}"),
                HERDR_AGENT_NAME_MAX_LEN,
            );
        }
        return DEFAULT_AGENT_NAME.to_owned();
    }
    if trimmed.contains('/') || trimmed.contains(':') {
        return DEFAULT_AGENT_NAME.to_owned();
    }
    sanitize_agent_base_name(trimmed)
}

#[must_use]
pub fn agent_name_with_suffix(base: &str, suffix: usize) -> String {
    let normalized = if is_valid_herdr_agent_name(base) {
        base
    } else {
        DEFAULT_AGENT_NAME
    };
    if suffix <= 1 {
        return truncate_agent_name_prefix(normalized, HERDR_AGENT_NAME_MAX_LEN);
    }
    let tag = format!("-{suffix}");
    let max_base_len = HERDR_AGENT_NAME_MAX_LEN.saturating_sub(tag.len());
    let prefix = truncate_agent_name_prefix(normalized, max_base_len);
    format!("{prefix}{tag}")
}

#[must_use]
pub fn resolve_agent_name<'a>(
    work_id: &str,
    live_names: impl IntoIterator<Item = &'a str>,
) -> String {
    let taken: BTreeSet<&str> = live_names.into_iter().collect();
    let base = agent_base_name(work_id);
    if !taken.contains(base.as_str()) {
        return base;
    }
    for suffix in 2.. {
        let candidate = agent_name_with_suffix(&base, suffix);
        if !taken.contains(candidate.as_str()) {
            return candidate;
        }
    }
    base
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_label_extracts_numbered_items_tickets_and_fallbacks() {
        assert_eq!(workspace_label("acme-corp/service#42"), "#42");
        assert_eq!(workspace_label("pr:github:acme-corp/service#7"), "#7");
        assert_eq!(workspace_label("pr:bitbucket:acme-corp/service#19"), "#19");
        assert_eq!(workspace_label("POL-640"), "POL-640");
        assert_eq!(workspace_label("  ENG-12  "), "ENG-12");
        assert_eq!(workspace_label("acme-corp/service#abc"), "service#abc");

        assert_eq!(workspace_label(""), DEFAULT_WORKSPACE_LABEL);
        assert_eq!(workspace_label("   "), DEFAULT_WORKSPACE_LABEL);
        assert_eq!(workspace_label("-flag"), DEFAULT_WORKSPACE_LABEL);
        assert_eq!(workspace_label("bad\nlabel"), DEFAULT_WORKSPACE_LABEL);
        assert_eq!(
            workspace_label("acme-corp/service#"),
            DEFAULT_WORKSPACE_LABEL
        );
        assert_eq!(workspace_label("acme-corp/"), DEFAULT_WORKSPACE_LABEL);
    }

    #[test]
    fn item_workspace_label_prefixes_with_hash() {
        assert_eq!(item_workspace_label("446"), "#446");
        assert_eq!(item_workspace_label("7"), "#7");
    }

    #[test]
    fn agent_base_name_derives_readable_names_for_prs_issues_tickets_and_fallbacks() {
        assert_eq!(agent_base_name("pr:github:acme-corp/service#42"), "pr-42");
        assert_eq!(agent_base_name("pr:bitbucket:workspace/service#7"), "pr-7");
        assert_eq!(agent_base_name("acme-corp/service#441"), "issue-441");
        assert_eq!(agent_base_name("POL-640"), "pol-640");
        assert_eq!(agent_base_name("  ENG-42  "), "eng-42");
        assert_eq!(agent_base_name("TEAM_A-99"), "team_a-99");
        assert_eq!(agent_base_name("My..Ticket!!123"), "my-ticket-123");

        for fallback in [
            "",
            "   ",
            "12345",
            "123-abc",
            "---",
            "___",
            "!!!...???",
            "#42",
            "owner/",
            "owner/repo#",
            "owner/repo#abc",
            "pr:github:owner/repo#",
            "pr:github:owner/repo#abc",
            "pr:gitlab:owner/repo#9",
            "CI:123/Å",
            "ÅÄÖ",
        ] {
            let name = agent_base_name(fallback);
            assert_eq!(name, DEFAULT_AGENT_NAME, "input={fallback:?}");
            assert!(is_valid_herdr_agent_name(&name), "input={fallback:?}");
        }
    }

    #[test]
    fn resolve_agent_name_appends_numeric_suffixes_and_enforces_32_char_limit() {
        assert_eq!(resolve_agent_name("acme-corp/service#42", []), "issue-42");
        assert_eq!(
            resolve_agent_name("acme-corp/service#42", ["issue-42"]),
            "issue-42-2"
        );
        assert_eq!(
            resolve_agent_name("acme-corp/service#42", ["issue-42", "issue-42-2"]),
            "issue-42-3"
        );
        assert_eq!(
            resolve_agent_name("acme-corp/service#42", ["issue-42", "issue-42-3"]),
            "issue-42-2"
        );
        assert_eq!(
            resolve_agent_name("pr:github:other/repo#42", ["pr-42"]),
            "pr-42-2"
        );

        let long_ticket = "VERYLONGLINEARPROJECTIDENTIFIERS-1234567890";
        let base = resolve_agent_name(long_ticket, []);
        assert_eq!(base.len(), HERDR_AGENT_NAME_MAX_LEN);
        assert!(is_valid_herdr_agent_name(&base));

        let second = resolve_agent_name(long_ticket, [base.as_str()]);
        assert!(second.ends_with("-2"));
        assert_eq!(second.len(), HERDR_AGENT_NAME_MAX_LEN);
        assert!(is_valid_herdr_agent_name(&second));

        let mut taken: Vec<String> = vec![base];
        for n in 2..=12 {
            let next = resolve_agent_name(long_ticket, taken.iter().map(String::as_str));
            assert!(next.ends_with(&format!("-{n}")), "{next}");
            assert!(next.len() <= HERDR_AGENT_NAME_MAX_LEN, "{next}");
            assert!(is_valid_herdr_agent_name(&next), "{next}");
            taken.push(next);
        }

        let dash_at_boundary = "VERYLONGLINEARPROJECTIDENTIFIER-1234567890";
        assert_eq!(
            resolve_agent_name(dash_at_boundary, []),
            "verylonglinearprojectidentifier"
        );

        let boundary = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bb";
        let with_dash_trim = resolve_agent_name(boundary, [boundary]);
        assert_eq!(with_dash_trim, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaa-2");
        assert!(is_valid_herdr_agent_name(&with_dash_trim));
    }

    #[test]
    fn herdr_agent_name_validation_enforces_length_and_charset() {
        assert!(is_valid_herdr_agent_name("a"));
        assert!(is_valid_herdr_agent_name("issue-42_a"));
        assert!(is_valid_herdr_agent_name(
            &"a".repeat(HERDR_AGENT_NAME_MAX_LEN)
        ));

        assert!(!is_valid_herdr_agent_name(""));
        assert!(!is_valid_herdr_agent_name("1issue"));
        assert!(!is_valid_herdr_agent_name("-issue"));
        assert!(!is_valid_herdr_agent_name("_issue"));
        assert!(!is_valid_herdr_agent_name("Issue-42"));
        assert!(!is_valid_herdr_agent_name("issue.42"));
        assert!(!is_valid_herdr_agent_name("issue 42"));
        assert!(!is_valid_herdr_agent_name(
            &"a".repeat(HERDR_AGENT_NAME_MAX_LEN + 1)
        ));
    }

    #[test]
    fn is_herdr_agent_name_taken_matches_only_duplicate_name_errors() {
        assert!(is_herdr_agent_name_taken(
            r#"herdr rejected operation: {"error":{"code":"agent_name_taken","message":"agent name 'issue-42' is already in use"},"id":"cli:agent:start"}"#
        ));
        assert!(is_herdr_agent_name_taken(
            r#"{"error":{"code":"agent_name_taken","message":"duplicate"}}"#
        ));
        assert!(is_herdr_agent_name_taken(
            "agent_name_taken: issue-42 already exists"
        ));

        assert!(!is_herdr_agent_name_taken(
            r#"herdr rejected operation: {"error":{"code":"agent_not_ready","message":"blocked"},"id":"cli:agent:start"}"#
        ));
        assert!(!is_herdr_agent_name_taken(
            r#"herdr rejected operation: {"error":{"code":"internal_error","message":"agent_name_taken in text"},"id":"cli:agent:start"}"#
        ));
        assert!(!is_herdr_agent_name_taken("start rejected"));
    }
}
