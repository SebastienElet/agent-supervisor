pub const PR_GITHUB_WORK_ID_PREFIX: &str = "pr:github:";
pub const PR_BITBUCKET_WORK_ID_PREFIX: &str = "pr:bitbucket:";
pub const PR_WORK_ID_PREFIXES: [&str; 2] = [PR_GITHUB_WORK_ID_PREFIX, PR_BITBUCKET_WORK_ID_PREFIX];

pub const WORKFLOW_BRANCH_SUFFIX: &str = "-workflow";
pub const POST_MERGE_VALIDATION_BRANCH_SUFFIX: &str = "-post-merge-validation";

pub const ISSUE_BRANCH_DASH_PREFIX: &str = "issue-";
pub const ISSUE_BRANCH_SLASH_PREFIX: &str = "issue/";
pub const ISSUE_BRANCH_PLURAL_SLASH_PREFIX: &str = "issues/";
pub const ISSUE_BRANCH_PREFIXES: [&str; 3] = [
    ISSUE_BRANCH_DASH_PREFIX,
    ISSUE_BRANCH_SLASH_PREFIX,
    ISSUE_BRANCH_PLURAL_SLASH_PREFIX,
];

#[must_use]
pub fn strip_pr_work_id_prefix(work_id: &str) -> &str {
    PR_WORK_ID_PREFIXES
        .into_iter()
        .find_map(|prefix| work_id.strip_prefix(prefix))
        .unwrap_or(work_id)
}

#[must_use]
pub fn workflow_branch(work_id: &str) -> String {
    format!("{work_id}{WORKFLOW_BRANCH_SUFFIX}")
}

#[must_use]
pub fn post_merge_validation_branch(work_id: &str) -> String {
    format!("{work_id}{POST_MERGE_VALIDATION_BRANCH_SUFFIX}")
}

#[must_use]
pub fn default_github_issue_branch(issue_number: &str) -> String {
    format!("{ISSUE_BRANCH_DASH_PREFIX}{issue_number}{WORKFLOW_BRANCH_SUFFIX}")
}

#[must_use]
pub fn branch_matches_github_issue_number(branch: &str, number: &str) -> bool {
    if let Some(rest) = branch.strip_prefix(ISSUE_BRANCH_DASH_PREFIX) {
        return rest
            .strip_prefix(number)
            .is_some_and(|tail| tail.starts_with('-'));
    }
    if let Some(rest) = branch.strip_prefix(ISSUE_BRANCH_SLASH_PREFIX) {
        return rest
            .strip_prefix(number)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'));
    }
    false
}

#[must_use]
pub fn branch_matches_github_issue(branch: &str, key: &str) -> bool {
    key.rsplit_once('#')
        .is_some_and(|(_, number)| branch_matches_github_issue_number(branch, number))
}

#[must_use]
pub fn parse_github_issue_branch_number(branch: &str) -> Option<u64> {
    let suffix = ISSUE_BRANCH_PREFIXES
        .into_iter()
        .find_map(|prefix| branch.strip_prefix(prefix))?;
    let number = suffix.split(['-', '/']).next()?;
    if number.starts_with('0') {
        return None;
    }
    number.parse().ok().filter(|number| *number > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_pr_work_id_prefix_strips_known_forge_prefixes_only() {
        assert_eq!(
            strip_pr_work_id_prefix("pr:github:acme-corp/service#42"),
            "acme-corp/service#42"
        );
        assert_eq!(
            strip_pr_work_id_prefix("pr:bitbucket:acme-corp/service#7"),
            "acme-corp/service#7"
        );
        assert_eq!(
            strip_pr_work_id_prefix("pr:gitlab:acme-corp/service#9"),
            "pr:gitlab:acme-corp/service#9"
        );
        assert_eq!(
            strip_pr_work_id_prefix("acme-corp/service#42"),
            "acme-corp/service#42"
        );
        assert_eq!(strip_pr_work_id_prefix("ENG-42"), "ENG-42");
        assert_eq!(strip_pr_work_id_prefix(""), "");
    }

    #[test]
    fn branch_formatters_preserve_expected_conventions() {
        assert_eq!(workflow_branch("ENG-42"), "ENG-42-workflow");
        assert_eq!(
            post_merge_validation_branch("ENG-42"),
            "ENG-42-post-merge-validation"
        );
        assert_eq!(default_github_issue_branch("446"), "issue-446-workflow");
    }

    #[test]
    fn branch_matches_github_issue_number_checks_delimiters_strictly() {
        assert!(branch_matches_github_issue_number(
            "issue-42-workflow",
            "42"
        ));
        assert!(branch_matches_github_issue_number("issue-42-", "42"));
        assert!(branch_matches_github_issue_number("issue/42", "42"));
        assert!(branch_matches_github_issue_number("issue/42/", "42"));
        assert!(branch_matches_github_issue_number("issue/42/fix", "42"));

        assert!(!branch_matches_github_issue_number("issue-42", "42"));
        assert!(!branch_matches_github_issue_number("issue-420-fix", "42"));
        assert!(!branch_matches_github_issue_number("issue/420", "42"));
        assert!(!branch_matches_github_issue_number("issue/42-fix", "42"));
        assert!(!branch_matches_github_issue_number("issues/42", "42"));
        assert!(!branch_matches_github_issue_number(
            "feature/issue-42-fix",
            "42"
        ));
    }

    #[test]
    fn branch_matches_github_issue_requires_hash_delimited_key() {
        assert!(branch_matches_github_issue(
            "issue-42-workflow",
            "acme-corp/service#42"
        ));
        assert!(branch_matches_github_issue(
            "issue/42/topic",
            "acme-corp/service#42"
        ));
        assert!(!branch_matches_github_issue(
            "issue-42-workflow",
            "acme-corp/service#43"
        ));
        assert!(!branch_matches_github_issue("issue-42-workflow", "ENG-42"));
    }

    #[test]
    fn parse_github_issue_branch_number_supports_all_prefixes_and_rejects_invalid_numbers() {
        assert_eq!(
            parse_github_issue_branch_number("issue-11-status"),
            Some(11)
        );
        assert_eq!(parse_github_issue_branch_number("issue/11"), Some(11));
        assert_eq!(
            parse_github_issue_branch_number("issue/11-status"),
            Some(11)
        );
        assert_eq!(parse_github_issue_branch_number("issues/11/fix"), Some(11));
        assert_eq!(
            parse_github_issue_branch_number("issues/11-status"),
            Some(11)
        );

        assert_eq!(parse_github_issue_branch_number("issue-0-status"), None);
        assert_eq!(parse_github_issue_branch_number("issue-01-status"), None);
        assert_eq!(parse_github_issue_branch_number("issue/00"), None);
        assert_eq!(parse_github_issue_branch_number("issue-abc"), None);
        assert_eq!(parse_github_issue_branch_number("issue-"), None);
        assert_eq!(parse_github_issue_branch_number("ENG-11-workflow"), None);
        assert_eq!(
            parse_github_issue_branch_number("feature/issue-11-fix"),
            None
        );
    }
}
