use std::fmt::Write as _;

use agent_supervisor_domain::{naming::strip_pr_work_id_prefix, sha256};

pub const DEFAULT_WORKSPACE_LABEL: &str = "work";
pub const WORKSPACE_ITEM_LABEL_PREFIX: char = '#';

pub const HERDR_AGENT_NAME_MAX_LEN: usize = 32;
pub const LEGACY_AGENT_NAME_PREFIX: &str = "work-bot-";
pub const LEGACY_AGENT_NAME_HASH_BYTES: usize = 11;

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

#[must_use]
pub fn agent_name(decision_id: &str) -> String {
    let mut name =
        String::with_capacity(LEGACY_AGENT_NAME_PREFIX.len() + LEGACY_AGENT_NAME_HASH_BYTES * 2);
    name.push_str(LEGACY_AGENT_NAME_PREFIX);
    for byte in sha256(decision_id.as_bytes())
        .iter()
        .take(LEGACY_AGENT_NAME_HASH_BYTES)
    {
        let _ = write!(name, "{byte:02x}");
    }
    name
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
    fn agent_name_preserves_legacy_sha256_format_and_satisfies_herdr_constraints() {
        let name = agent_name("decision-446");
        assert!(name.starts_with(LEGACY_AGENT_NAME_PREFIX));
        assert_eq!(
            name.len(),
            LEGACY_AGENT_NAME_PREFIX.len() + LEGACY_AGENT_NAME_HASH_BYTES * 2
        );
        assert!(is_valid_herdr_agent_name(&name));
        assert_eq!(name, agent_name("decision-446"));
        assert_ne!(name, agent_name("decision-447"));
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
}
