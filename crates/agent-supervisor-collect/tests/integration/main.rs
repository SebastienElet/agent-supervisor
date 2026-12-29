#[path = "../../../../tests/support/github.rs"]
mod github;
#[path = "../../../../tests/support/linear.rs"]
mod linear_support;
#[path = "../../../../tests/support/mod.rs"]
mod support;
#[path = "../../../../tests/support/temp.rs"]
#[expect(
    dead_code,
    reason = "shared temp helpers are used selectively across workspace crates"
)]
mod temp;

mod bitbucket;
mod collect;
mod collect_support;
mod digest;
mod issue_019;
mod linear;
mod linear_discovery;
