mod forges;
mod herdr_core;

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use agent_supervisor_config::{Harness, ProviderPoolQuota};
use agent_supervisor_process::route::Provider;
use agent_supervisor_webhook::{WEBHOOK_SECRET_ENV, WEBHOOK_URL_ENV};

use super::{
    checks_config::LoadedConfigContext,
    model::{CheckCategory, DoctorCheck},
    probes::{DoctorProbe, check_codexbar, check_herdr_snapshot, query_tool_version},
};

pub(super) struct ToolsProbeResult {
    pub checks: Vec<DoctorCheck>,
    pub required_tool_dirs: BTreeSet<PathBuf>,
}

const ALL_HARNESSES: [(Harness, &str); 4] = [
    (Harness::Claude, "claude"),
    (Harness::Codex, "codex"),
    (Harness::Agy, "agy"),
    (Harness::Cursor, "cursor-agent"),
];

pub(super) const fn harness_binary(harness: Harness) -> &'static str {
    match harness {
        Harness::Claude => "claude",
        Harness::Codex => "codex",
        Harness::Agy => "agy",
        Harness::Cursor => "cursor-agent",
    }
}

pub(super) fn check_tools(
    probe: &dyn DoctorProbe,
    loaded: Option<&LoadedConfigContext>,
) -> ToolsProbeResult {
    let mut checks = Vec::new();
    let mut required_tool_dirs = BTreeSet::new();

    check_git(probe, &mut checks, &mut required_tool_dirs);
    let (use_tui, use_core) = herdr_core::required_herdr_runtimes(loaded);
    if use_tui {
        check_herdr(probe, &mut checks, &mut required_tool_dirs);
    }
    if use_core {
        herdr_core::check_herdr_core(probe, &mut checks, &mut required_tool_dirs);
    }
    check_codexbar_tool(probe, loaded, &mut checks, &mut required_tool_dirs);
    forges::check_gh(probe, loaded, &mut checks, &mut required_tool_dirs);
    forges::check_bkt(probe, loaded, &mut checks, &mut required_tool_dirs);
    forges::check_linear(probe, loaded, &mut checks, &mut required_tool_dirs);
    check_curl(probe, loaded, &mut checks, &mut required_tool_dirs);
    check_harnesses(probe, loaded, &mut checks, &mut required_tool_dirs);
    check_cargo(probe, loaded, &mut checks, &mut required_tool_dirs);

    ToolsProbeResult {
        checks,
        required_tool_dirs,
    }
}

pub(super) fn record_tool_dir(path: &Path, dirs: &mut BTreeSet<PathBuf>) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        dirs.insert(parent.to_path_buf());
    }
}

fn check_git(
    probe: &dyn DoctorProbe,
    checks: &mut Vec<DoctorCheck>,
    required_tool_dirs: &mut BTreeSet<PathBuf>,
) {
    let Some(path) = probe.resolve_executable("git") else {
        checks.push(DoctorCheck::fail(
            "tools.git",
            CheckCategory::Tools,
            "git",
            "git executable not found on PATH",
            "Install Git and ensure `git` is on PATH",
        ));
        return;
    };
    record_tool_dir(&path, required_tool_dirs);
    let summary = query_tool_version(probe, &path).map_or_else(
        || format!("Found at {}", path.display()),
        |version| format!("{version} ({})", path.display()),
    );
    checks.push(DoctorCheck::pass(
        "tools.git",
        CheckCategory::Tools,
        "git",
        summary,
    ));
}

fn check_herdr(
    probe: &dyn DoctorProbe,
    checks: &mut Vec<DoctorCheck>,
    required_tool_dirs: &mut BTreeSet<PathBuf>,
) {
    let Some(path) = probe.resolve_executable("herdr") else {
        checks.push(DoctorCheck::fail(
            "tools.herdr",
            CheckCategory::Tools,
            "herdr",
            "herdr executable not found on PATH",
            "Install the Herdr CLI and ensure `herdr` is on PATH",
        ));
        return;
    };
    record_tool_dir(&path, required_tool_dirs);
    match check_herdr_snapshot(probe, &path) {
        Ok(health) => checks.push(DoctorCheck::pass(
            "tools.herdr",
            CheckCategory::Tools,
            "herdr",
            format!(
                "v{} (protocol {}, {} workspace(s), {} agent(s)) at {}",
                health.version,
                health.protocol,
                health.workspaces,
                health.agents,
                path.display()
            ),
        )),
        Err(error) => checks.push(DoctorCheck::fail(
            "tools.herdr",
            CheckCategory::Tools,
            "herdr",
            format!("herdr api snapshot failed: {error}"),
            "Start the Herdr app and verify `herdr api snapshot` succeeds",
        )),
    }
}

fn codexbar_requirement(loaded: Option<&LoadedConfigContext>) -> (bool, Vec<Provider>) {
    let Some(loaded) = loaded else {
        return (false, Vec::new());
    };
    let doc = loaded.config.document();
    let mut providers = Vec::new();
    let mut push_unique = |provider: Provider| {
        if !providers.contains(&provider) {
            providers.push(provider);
        }
    };

    if doc.budget.max_grok_bot_usage_percent.is_some() {
        push_unique(Provider::Cursor);
    }
    for (pool_name, policy) in &doc.provider_pools {
        if policy.quota == ProviderPoolQuota::None {
            continue;
        }
        if let Some(provider) = provider_for_pool(pool_name) {
            push_unique(provider);
        }
    }
    for profile in doc.profiles.values() {
        if let Some(provider) = provider_for_pool(&profile.provider_pool) {
            let disabled = doc
                .provider_pools
                .get(&profile.provider_pool)
                .is_some_and(|policy| policy.quota == ProviderPoolQuota::None);
            if !disabled {
                push_unique(provider);
            }
        }
    }

    let required = !providers.is_empty() || doc.budget.max_grok_bot_usage_percent.is_some();
    (required, providers)
}

fn provider_for_pool(pool: &str) -> Option<Provider> {
    match pool {
        "codex" => Some(Provider::Codex),
        "antigravity" => Some(Provider::Antigravity),
        "cursor" => Some(Provider::Cursor),
        _ => None,
    }
}

fn check_codexbar_tool(
    probe: &dyn DoctorProbe,
    loaded: Option<&LoadedConfigContext>,
    checks: &mut Vec<DoctorCheck>,
    required_tool_dirs: &mut BTreeSet<PathBuf>,
) {
    let (required, providers) = codexbar_requirement(loaded);
    let Some(path) = probe.resolve_executable("codexbar") else {
        if required {
            checks.push(DoctorCheck::fail(
                "tools.codexbar",
                CheckCategory::Tools,
                "codexbar",
                "codexbar not found on PATH (required by configured provider pools or budget)",
                "Install codexbar and ensure it is on PATH",
            ));
        } else {
            checks.push(DoctorCheck::warn(
                "tools.codexbar",
                CheckCategory::Tools,
                "codexbar",
                "codexbar not found on PATH (optional for current configuration)",
                "Install codexbar to enable quota-aware agent routing",
            ));
        }
        return;
    };
    if required {
        record_tool_dir(&path, required_tool_dirs);
    }
    match check_codexbar(probe, &path, &providers) {
        Ok(health) => checks.push(DoctorCheck::pass(
            "tools.codexbar",
            CheckCategory::Tools,
            "codexbar",
            format!("{} ({})", health.detail, path.display()),
        )),
        Err(error) => {
            if required {
                checks.push(DoctorCheck::fail(
                    "tools.codexbar",
                    CheckCategory::Tools,
                    "codexbar",
                    error,
                    "Verify `codexbar usage --provider <provider> --json` succeeds",
                ));
            } else {
                checks.push(DoctorCheck::warn(
                    "tools.codexbar",
                    CheckCategory::Tools,
                    "codexbar",
                    error,
                    "Check codexbar configuration if you plan to use quota-based routing",
                ));
            }
        }
    }
}

fn check_curl(
    probe: &dyn DoctorProbe,
    loaded: Option<&LoadedConfigContext>,
    checks: &mut Vec<DoctorCheck>,
    required_tool_dirs: &mut BTreeSet<PathBuf>,
) {
    let env_webhook_present = probe
        .env_var_os(WEBHOOK_URL_ENV)
        .is_some_and(|val| !val.is_empty())
        || probe
            .env_var_os(WEBHOOK_SECRET_ENV)
            .is_some_and(|val| !val.is_empty());
    let toml_webhook_present = loaded.is_some_and(|ctx| {
        let doc = ctx.config.document();
        doc.webhook.is_some() || !doc.webhooks.is_empty()
    });
    if !env_webhook_present && !toml_webhook_present {
        checks.push(DoctorCheck::skip(
            "tools.curl",
            CheckCategory::Tools,
            "curl",
            "Skipped (no webhook destinations configured)",
        ));
        return;
    }
    let Some(path) = probe.resolve_executable("curl") else {
        checks.push(DoctorCheck::fail(
            "tools.curl",
            CheckCategory::Tools,
            "curl",
            "curl executable not found on PATH (required for webhook delivery)",
            "Install `curl` and ensure it is on PATH",
        ));
        return;
    };
    record_tool_dir(&path, required_tool_dirs);
    let summary = query_tool_version(probe, &path).map_or_else(
        || format!("Found at {}", path.display()),
        |version| format!("{version} ({})", path.display()),
    );
    checks.push(DoctorCheck::pass(
        "tools.curl",
        CheckCategory::Tools,
        "curl",
        summary,
    ));
}

fn check_harnesses(
    probe: &dyn DoctorProbe,
    loaded: Option<&LoadedConfigContext>,
    checks: &mut Vec<DoctorCheck>,
    required_tool_dirs: &mut BTreeSet<PathBuf>,
) {
    let mut required_binaries: BTreeSet<&'static str> = BTreeSet::new();
    if let Some(ctx) = loaded {
        let doc = ctx.config.document();
        for profile in doc.profiles.values() {
            required_binaries.insert(harness_binary(profile.harness));
        }
        let has_review = doc.contexts.values().any(|context| {
            context
                .repositories
                .values()
                .any(|repo| repo.bots.values().any(|bot| bot.review.is_some()))
        });
        if has_review {
            required_binaries.insert(harness_binary(Harness::Codex));
        }
    }

    if !required_binaries.is_empty() {
        for binary in required_binaries {
            let id = format!("tools.harness.{binary}");
            let label = format!("Agent harness ({binary})");
            if let Some(path) = probe.resolve_executable(binary) {
                record_tool_dir(&path, required_tool_dirs);
                checks.push(DoctorCheck::pass(
                    id,
                    CheckCategory::Tools,
                    label,
                    path.display().to_string(),
                ));
            } else {
                checks.push(DoctorCheck::fail(
                    id,
                    CheckCategory::Tools,
                    label,
                    format!("Configured agent CLI `{binary}` not found on PATH"),
                    format!("Install `{binary}` and ensure it is on PATH"),
                ));
            }
        }
        return;
    }

    let mut detected = Vec::new();
    for (_, binary) in ALL_HARNESSES {
        if let Some(path) = probe.resolve_executable(binary) {
            detected.push(format!("{binary} ({})", path.display()));
        }
    }
    if detected.is_empty() {
        checks.push(DoctorCheck::warn(
            "tools.harnesses",
            CheckCategory::Tools,
            "Agent harness CLIs",
            "None of claude, codex, agy, cursor-agent found on PATH",
            "Install at least one coding agent CLI (claude, codex, agy, or cursor-agent)",
        ));
    } else {
        checks.push(DoctorCheck::pass(
            "tools.harnesses",
            CheckCategory::Tools,
            "Agent harness CLIs",
            format!("Detected: {}", detected.join(", ")),
        ));
    }
}

fn check_cargo(
    probe: &dyn DoctorProbe,
    loaded: Option<&LoadedConfigContext>,
    checks: &mut Vec<DoctorCheck>,
    required_tool_dirs: &mut BTreeSet<PathBuf>,
) {
    let self_update_enabled = loaded.is_some_and(|ctx| {
        ctx.config
            .self_update()
            .is_some_and(|config| config.enabled)
    });
    if !self_update_enabled {
        checks.push(DoctorCheck::skip(
            "tools.cargo",
            CheckCategory::Tools,
            "cargo",
            "Skipped (self_update is disabled)",
        ));
        return;
    }
    let cargo_name = probe
        .env_var("CARGO")
        .filter(|val| !val.trim().is_empty())
        .unwrap_or_else(|| "cargo".to_owned());
    let Some(path) = probe.resolve_executable(&cargo_name) else {
        checks.push(DoctorCheck::fail(
            "tools.cargo",
            CheckCategory::Tools,
            "cargo",
            format!("`{cargo_name}` not found on PATH (required for [self_update])"),
            "Install Rust/Cargo or set [self_update] enabled = false",
        ));
        return;
    };
    record_tool_dir(&path, required_tool_dirs);
    let summary = query_tool_version(probe, &path).map_or_else(
        || format!("Found at {}", path.display()),
        |version| format!("{version} ({})", path.display()),
    );
    checks.push(DoctorCheck::pass(
        "tools.cargo",
        CheckCategory::Tools,
        "cargo",
        summary,
    ));
}
