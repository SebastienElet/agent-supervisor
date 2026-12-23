mod workflow_support;

use std::{error::Error, fs};

use workflow_support::{Harness, SOURCES};

#[test]
fn source_catalog_rejects_bad_identities_and_duplicates() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    for (source, message) in [
        ("{}".to_owned(), "declare at least one context"),
        (
            SOURCES.replace("\"personal\"", "\"*\""),
            "invalid or empty source context",
        ),
        (
            SOURCES.replace("\"personal\": {\"github\"", "\"personal\": {\"missing\""),
            "unknown variant",
        ),
        (
            SOURCES.replace(
                "\"acme-corp/api\", \"acme-corp/web\"",
                "\"acme-corp/api\", \"acme-corp/api\"",
            ),
            "duplicate repository identity",
        ),
        (
            SOURCES.replace("acme-corp/web", "acme-corp/*"),
            "repository identity",
        ),
        (SOURCES.replace("work-bot", "*"), "bot identity"),
        (SOURCES.replace("work-bot", "Work Bot"), "bot identity"),
        (
            SOURCES.replace("[\"work-bot\"]", "[\"work-bot\",\"work-bot\"]"),
            "duplicate bot identity",
        ),
    ] {
        fs::write(harness.0.join("sources.json"), source)?;
        harness.rejects(message)?;
    }
    Ok(())
}
