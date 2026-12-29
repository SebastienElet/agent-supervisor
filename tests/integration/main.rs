#[path = "../support/cli.rs"]
mod cli_support;
#[path = "../support/fakes.rs"]
mod fakes;
#[path = "../support/github.rs"]
mod github;
#[path = "../support/planning.rs"]
#[expect(
    dead_code,
    reason = "shared planning test helpers are used selectively across workspace crates"
)]
mod scheduling;
#[path = "../support/mod.rs"]
mod support;
#[path = "../support/temp.rs"]
mod temp;
#[path = "../support/tools.rs"]
mod tools;
#[path = "../support/webhook_server.rs"]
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
mod toml_config;
mod webhook;
mod webhook_context_isolation_cli;
mod workflow_cli;
