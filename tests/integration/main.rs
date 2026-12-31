#[path = "../support/cli.rs"]
mod cli_support;
#[path = "../support/fakes.rs"]
#[expect(
    dead_code,
    reason = "shared fakes are used selectively across workspace crates"
)]
mod fakes;
#[path = "../support/github.rs"]
mod github;
#[path = "../support/plan_run.rs"]
#[expect(
    dead_code,
    reason = "shared plan_run helpers are used selectively across workspace crates"
)]
mod plan_run_support;
#[path = "../support/quota.rs"]
#[expect(
    dead_code,
    reason = "shared quota fakes are used selectively across workspace crates"
)]
mod quota_support;
#[path = "../support/planning.rs"]
#[expect(
    dead_code,
    reason = "shared planning test helpers are used selectively across workspace crates"
)]
mod scheduling;
#[path = "../support/self_update.rs"]
mod self_update_support;
#[path = "../support/mod.rs"]
mod support;
#[path = "../support/temp.rs"]
mod temp;
#[path = "../support/tools.rs"]
mod tools;
#[path = "../support/webhook_server.rs"]
#[expect(
    dead_code,
    reason = "shared webhook server helpers are used selectively across workspace crates"
)]
mod webhook_server;
#[path = "../support/workflow_fixtures.rs"]
mod workflow_fixtures;

mod bitbucket;
mod blocked;
mod budget;
mod cleanup;
mod cli;
mod combined_sources;
mod digest;
mod dispatch;
mod doctor;
mod explain_handled;
mod inspect;
mod inspect_pass_errors;
mod inspection_plan;
mod issue_018;
mod linear;
mod plan_run;
mod provider_pools;
#[cfg(unix)]
mod review_cli;
mod route;
mod run;
mod run_sources;
mod self_update;
mod session_events;
mod setup;
mod toml_config;
mod webhook;
mod webhook_context_isolation_cli;
mod workflow_cli;
