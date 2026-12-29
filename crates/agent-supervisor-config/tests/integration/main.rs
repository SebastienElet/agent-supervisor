#[path = "../../../../tests/support/temp.rs"]
#[expect(
    dead_code,
    reason = "shared temp helpers are used selectively across workspace crates"
)]
mod temp;
#[path = "../../../../tests/support/workflow_fixtures.rs"]
#[expect(
    dead_code,
    reason = "shared workflow fixtures are used selectively across workspace crates"
)]
mod workflow_fixtures;

mod workflow_support;

mod workflow_paths;
mod workflow_prompts;
mod workflow_resolution;
mod workflow_sources;
mod workflow_validation;
