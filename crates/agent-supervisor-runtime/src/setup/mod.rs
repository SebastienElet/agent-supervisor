pub mod detect;
#[cfg(test)]
mod detect_tests;
pub mod execute;
mod fs_ops;
pub mod model;
pub mod plan;
pub mod service;
#[cfg(test)]
mod tests;

pub use detect::{
    detect_environment, detect_environment_with_probe, run_setup, run_setup_with_probe,
};
pub use execute::{execute_setup, execute_setup_with_defaults};
pub use model::{
    DEFAULT_CONTEXT_NAME, DetectedCheckout, DetectedEnvironment, RenderedServiceFile,
    RepositoryPolicy, ServicePlan, ServiceTarget, SetupAction, SetupActionKind, SetupActionStatus,
    SetupDefaults, SetupOutcome, SetupPlan, SetupRequest, WorkflowForge,
};
pub use plan::{build_config_document, plan_setup, plan_setup_with_defaults};
pub use service::{
    LAUNCHD_LABEL, LAUNCHD_PLIST_FILE, SYSTEMD_ACTIVATION_COMMAND, SYSTEMD_SERVICE_FILE,
    SYSTEMD_TIMER_FILE, apply_service_plan, compose_service_path, default_service_dir, escape_xml,
    render_service_plan,
};
