mod validate;

#[cfg(test)]
mod git_head;
#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};

pub use validate::is_valid_build_id;

/// The semantic release version from `Cargo.toml` (`major.minor.patch`).
pub const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Human-readable CLI version string combining the release version and build identity.
pub const CLI_VERSION: &str = env!("AGENT_SUPERVISOR_CLI_VERSION");

/// Display label used when a build identifier is absent or unavailable.
pub const UNKNOWN_BUILD_ID: &str = "unknown";

/// Local build identity combining the release package version with an optional build identifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildIdentity {
    pub version: String,
    pub build_id: Option<String>,
}

/// Optional local build identifier embedded at compile time.
///
/// Populated from `AGENT_SUPERVISOR_BUILD_ID` or Git `HEAD` during compilation.
/// Returns `None` when build identity is unknown; never inspects Git at runtime.
#[must_use]
pub fn current_build_id() -> Option<&'static str> {
    option_env!("AGENT_SUPERVISOR_BUILD_ID").filter(|value| is_valid_build_id(value))
}

/// Returns the compile-time build identity of the running binary.
#[must_use]
pub fn current_build() -> BuildIdentity {
    BuildIdentity {
        version: PACKAGE_VERSION.to_owned(),
        build_id: current_build_id().map(str::to_owned),
    }
}

/// Validates and normalizes an optional local build identifier.
#[must_use]
pub fn normalize_build_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    is_valid_build_id(trimmed).then(|| trimmed.to_owned())
}

/// Formats an optional build identifier for human-facing local diagnostics.
#[must_use]
pub fn build_id_label(build_id: Option<&str>) -> &str {
    build_id
        .filter(|value| is_valid_build_id(value))
        .unwrap_or(UNKNOWN_BUILD_ID)
}
