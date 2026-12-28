use crate::workflow_support;

use std::error::Error;

use workflow_support::{BASE, Harness};

#[test]
fn context_and_repository_identities_reject_bad_names_and_duplicates() -> Result<(), Box<dyn Error>>
{
    let harness = Harness::new()?;
    for (body, message) in [
        (
            BASE.replace("[contexts.personal]", "[contexts.\"*\"]")
                .replace(
                    "[contexts.personal.repositories.\"personal-org/tool\"]",
                    "[contexts.\"*\".repositories.\"personal-org/tool\"]",
                ),
            "invalid source context",
        ),
        (
            BASE.replace("forge = \"bitbucket\"", "forge = \"missing\""),
            "unknown variant",
        ),
        (
            BASE.replace(
                "[contexts.work.repositories.\"acme-corp/web\"]",
                "[contexts.work.repositories.\"ACME-CORP/API\"]",
            ),
            "duplicate repository identity",
        ),
        (
            BASE.replace(
                "[contexts.personal.repositories.\"personal-org/tool\"]",
                "[contexts.personal.repositories.\"acme-corp/api\"]",
            ),
            "duplicate repository identity",
        ),
        (
            BASE.replace(
                "[contexts.work.repositories.\"acme-corp/web\"]",
                "[contexts.work.repositories.\"acme-corp/*\"]",
            ),
            "repository identity",
        ),
        (
            BASE.replace("bots = [\"work-bot\"]", "bots = [\"*\"]"),
            "bot identity",
        ),
        (
            BASE.replace("bots = [\"work-bot\"]", "bots = [\"Work Bot\"]"),
            "bot identity",
        ),
        (
            BASE.replace(
                "bots = [\"work-bot\"]",
                "bots = [\"work-bot\", \"work-bot\"]",
            ),
            "duplicate bot identity",
        ),
    ] {
        harness.write(&body)?;
        harness.rejects(message)?;
    }
    Ok(())
}
