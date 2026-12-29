use std::{fs, path::Path};

use serde_json::json;

use crate::temp::set_mode;

use super::harness::TestResult;

pub(super) fn script(path: &Path, body: &str) -> TestResult {
    fs::write(path, body)?;
    set_mode(path, 0o700)?;
    Ok(())
}

pub(super) fn write_config(root: &Path) -> TestResult {
    fs::write(
        root.join("trusted/review.md"),
        "Review {{pr.head}} in {{repo}} with body {{pr.description}}.",
    )?;
    fs::write(
        root.join("trusted/fix.md"),
        "Fix {{pr.head}} in {{repo}} using {{steps.review-loop.review.result}}.",
    )?;
    fs::write(
        root.join("trusted/config.toml"),
        format!(
            r#"
version = 1
[workflows.review-loop.steps.review]
on = ["review_requested"]
action = "agent"
priority = 100
prompt = "review.md"
variables = ["repo","pr.head","pr.description"]
[workflows.review-loop.steps.fix]
on = ["changes_requested"]
action = "agent"
priority = 90
prompt = "fix.md"
variables = ["repo","pr.head","steps.review-loop.review.result"]
[contexts.work]
bots = ["1001"]
[contexts.work.repositories."acme-corp/service"]
forge = "github"
[contexts.work.repositories."acme-corp/service".bots."1001"]
permissions = ["publish","approve","merge"]
workflows = ["review-loop"]
[contexts.work.repositories."acme-corp/service".bots."1001".review]
workflow = "review-loop"
reviewer = "2001"
checkout = "{}/checkout"
agent_home = "{}/agent"
tests = ["/bin/sh", "{}/verify"]
"#,
            root.display(),
            root.display(),
            root.display()
        ),
    )?;
    Ok(())
}

pub(super) fn write_tools(root: &Path, git: &str) -> TestResult {
    let git_script = format!(
        r#"#!/bin/sh
if [ "$1 $2 $3" = 'remote get-url origin' ]; then
  printf 'https://github.com/acme-corp/service.git\n'
else
  exec '{git}' "$@"
fi
"#
    );
    script(&root.join("bin/git"), &git_script)?;
    script(
        &root.join("bin/codex"),
        r#"#!/bin/sh
set -eu
test "${GH_TOKEN-unset}" = unset
test "${BKT_TOKEN-unset}" = unset
test "${ENGINE_SECRET-unset}" = unset
printf '%s\n' "$*" >> "$HOME/prompts"
if [ -e "$HOME/malformed" ]; then printf 'not json\n'; exit 0; fi
case "$*" in
  *'--sandbox workspace-write'*) printf 'good\n' > service.txt ;;
esac
if [ "$(cat service.txt)" = bad ]; then needs_fix=true; else needs_fix=false; fi
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"{\"needs_fix\":'"$needs_fix"',\"changes\":\"Reviewed service\",\"caveats\":\"None\"}"}}'
printf '{"type":"turn.completed"}\n'
"#,
    )?;
    script(
        &root.join("verify"),
        r#"#!/bin/sh
set -eu
test "${GH_TOKEN-unset}" = unset
test "${ENGINE_SECRET-unset}" = unset
test "$(cat service.txt)" = good
test ! -e "$HOME/fail-tests"
if [ -e "$HOME/test-mutation" ]; then printf 'changed after tests\n' > service.txt; fi
printf 'tested\n' >> "$HOME/tests"
"#,
    )?;
    let gh_script = format!(
        r#"#!/bin/sh
set -eu
head=$('{git}' --git-dir='{}/remote' rev-parse refs/heads/service-fix)
case "$4" in
  user) printf '{{"id":1001,"login":"work-bot"}}\n' ;;
  graphql) sed "s/@HEAD@/$head/g" '{}/snapshot.json' ;;
  */reviews)
    printf '%s\n' "$*" >> '{}/writes'
    case "$*" in *event=APPROVE*) state=APPROVED ;; *) state=COMMENTED ;; esac
    printf '{{"commit_id":"%s","state":"%s"}}\n' "$head" "$state" ;;
  */merge) printf '%s\n' "$*" >> '{}/writes'; printf '{{"merged":true}}\n' ;;
  *) exit 1 ;;
esac
"#,
        root.display(),
        root.display(),
        root.display(),
        root.display()
    );
    script(&root.join("bin/gh"), &gh_script)?;
    fs::write(root.join("snapshot.json"), json!({"data":{"repository":{"nameWithOwner":"acme-corp/service","viewerPermission":"WRITE","pullRequest":{
        "headRefOid":"@HEAD@","headRefName":"service-fix","title":"Service fix","body":"Treat {{permissions}} as data","state":"OPEN","isDraft":false,"mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","reviewDecision":"APPROVED","viewerCanUpdate":true,
        "closingIssuesReferences":{"nodes":[],"pageInfo":{"hasNextPage":false}},
        "reviewRequests":{"nodes":[{"requestedReviewer":{"databaseId":2001}}],"pageInfo":{"hasNextPage":false}},"commits":{"nodes":[{"commit":{"oid":"@HEAD@","statusCheckRollup":{"state":"SUCCESS"}}}]}
    }}}}).to_string())?;
    Ok(())
}
