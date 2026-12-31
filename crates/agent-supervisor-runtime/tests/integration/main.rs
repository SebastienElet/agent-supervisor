#[path = "../../../../tests/support/fakes.rs"]
#[expect(
    dead_code,
    unused_imports,
    reason = "shared fakes are used selectively across workspace crates"
)]
mod fakes;
mod forge_support;
#[path = "../../../../tests/support/linear.rs"]
mod linear_support;
#[path = "../../../../tests/support/plan_run.rs"]
#[expect(
    dead_code,
    reason = "shared plan_run helpers are used selectively across workspace crates"
)]
mod plan_run_support;
mod queue_support;
#[path = "../../../../tests/support/quota.rs"]
#[expect(
    dead_code,
    reason = "shared quota fakes are used selectively across workspace crates"
)]
mod quota_support;
mod runtime_support;
#[path = "../../../../tests/support/planning.rs"]
mod scheduling;
#[path = "../../../../tests/support/self_update.rs"]
mod self_update_support;
#[path = "../../../../tests/support/mod.rs"]
mod support;
#[path = "../../../../tests/support/temp.rs"]
#[expect(
    dead_code,
    reason = "shared temp helpers are used selectively across workspace crates"
)]
mod temp;
#[path = "../../../../tests/support/tools.rs"]
#[expect(
    dead_code,
    reason = "shared tool stub helpers are used selectively across workspace crates"
)]
mod tools;

mod blocked;
mod budget;
mod debounce;
mod digest_collection;
mod dispatch;
mod dispatch_bitbucket_linear;
mod dispatch_multi_context;
mod forge_permissions;
mod herdr_core;
mod herdr_unresolved_workspace;
mod inspection_plan;
mod issue_016;
mod issue_017;
mod issue_020;
mod issue_113;
mod linear_polling;
mod plan;
mod plan_run;
mod provider_pools;
mod queue;
mod queue_guards;
mod run;
mod run_sources_polling;
mod runtime;
mod self_update;
mod unified_lifecycle;
mod webhook;
mod webhook_context_isolation;
mod webhook_dispatch_routing;
mod webhook_routing;
