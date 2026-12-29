use super::*;

#[test]
fn each_page_requires_its_full_node_budget() -> Result<(), DigestError> {
    let repo = GithubRepo::parse("example/project")?;
    for (page, expected) in [
        (
            Page::Initial {
                include_issues: true,
            },
            14_730,
        ),
        (
            Page::Initial {
                include_issues: false,
            },
            1_910,
        ),
        (Page::Issues("after"), 38_460),
        (Page::PullRequests("after"), 1_910),
        (Page::Detail(42), 1_221),
        (Page::MergedPullRequests, 25),
    ] {
        assert_eq!(page.build(&repo, expected)?, page.request(&repo)?);
        assert_eq!(page.build(&repo, expected - 1), Err(OVER_BUDGET));
    }
    Ok(())
}

#[test]
fn invalid_bounds_and_arithmetic_overflow_are_rejected() -> Result<(), DigestError> {
    for size in [0, 101, u32::MAX] {
        assert!(
            Selection::new("")
                .open("issues", size, false, &issue()?)
                .is_err()
        );
    }
    let mut fields = Selection::new("");
    fields.nodes = u32::MAX;
    assert_eq!(fields.nested("issue", &issue()?), Err(OVER_BUDGET));
    assert_eq!(
        Selection::new("").open("issues", 1, true, &fields),
        Err(OVER_BUDGET)
    );
    fields.nodes = u32::MAX - 1;
    assert_eq!(
        Selection::new("").open("issues", 2, true, &fields),
        Err(OVER_BUDGET)
    );
    Ok(())
}
