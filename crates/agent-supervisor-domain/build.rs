#[path = "src/build_id/validate.rs"]
mod validate;

#[path = "src/build_id/git_head.rs"]
mod git_head;

use std::{
    env,
    io::{self, Write as _},
    path::Path,
};

fn main() {
    let mut stdout = io::stdout().lock();
    let _ = writeln!(
        stdout,
        "cargo::rerun-if-env-changed=AGENT_SUPERVISOR_BUILD_ID"
    );

    let env_override = env::var("AGENT_SUPERVISOR_BUILD_ID").ok();
    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR");
    let resolved = manifest_dir.as_deref().map_or_else(
        || git_head::resolve_build_id(env_override.as_deref(), Path::new(".")),
        |dir| git_head::resolve_build_id(env_override.as_deref(), Path::new(dir)),
    );

    for path in &resolved.watched_paths {
        let _ = writeln!(stdout, "cargo::rerun-if-changed={}", path.display());
    }
    if resolved.invalid_env {
        let _ = writeln!(
            stdout,
            "cargo::warning=Ignoring invalid AGENT_SUPERVISOR_BUILD_ID; build identity will be unknown"
        );
    }

    let version = env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let cli_version = resolved.build_id.as_deref().map_or_else(
        || format!("{version} (build unknown)"),
        |build_id| {
            let _ = writeln!(
                stdout,
                "cargo::rustc-env=AGENT_SUPERVISOR_BUILD_ID={build_id}"
            );
            format!("{version} (build {build_id})")
        },
    );
    let _ = writeln!(
        stdout,
        "cargo::rustc-env=AGENT_SUPERVISOR_CLI_VERSION={cli_version}"
    );
}
