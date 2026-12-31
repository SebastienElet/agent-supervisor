use std::{collections::BTreeSet, path::PathBuf};

use super::record_tool_dir;
use crate::doctor::{
    checks_config::LoadedConfigContext,
    model::{CheckCategory, DoctorCheck},
    probes::{DoctorProbe, check_bkt_auth, check_gh_auth, check_linear_auth},
};

pub(super) fn check_gh(
    probe: &dyn DoctorProbe,
    loaded: Option<&LoadedConfigContext>,
    checks: &mut Vec<DoctorCheck>,
    required_tool_dirs: &mut BTreeSet<PathBuf>,
) {
    let required = match loaded {
        Some(ctx) if ctx.uses_github() => true,
        Some(_) => {
            checks.push(DoctorCheck::skip(
                "tools.gh",
                CheckCategory::Tools,
                "GitHub CLI (gh)",
                "Skipped (no GitHub repositories or Linear sources configured)",
            ));
            return;
        }
        None => false,
    };

    let Some(path) = probe.resolve_executable("gh") else {
        if required {
            checks.push(DoctorCheck::fail(
                "tools.gh",
                CheckCategory::Tools,
                "GitHub CLI (gh)",
                "gh executable not found on PATH",
                "Install GitHub CLI (`gh`) and run `gh auth login --hostname github.com`",
            ));
        } else {
            checks.push(DoctorCheck::warn(
                "tools.gh",
                CheckCategory::Tools,
                "GitHub CLI (gh)",
                "gh executable not found on PATH (advisory check without config)",
                "Install GitHub CLI (`gh`) if you intend to monitor GitHub repositories",
            ));
        }
        return;
    };
    if required {
        record_tool_dir(&path, required_tool_dirs);
    }
    match check_gh_auth(probe, &path) {
        Ok(login) => checks.push(DoctorCheck::pass(
            "tools.gh",
            CheckCategory::Tools,
            "GitHub CLI (gh)",
            format!("Authenticated as `{login}` ({})", path.display()),
        )),
        Err(error) => {
            if required {
                checks.push(DoctorCheck::fail(
                    "tools.gh",
                    CheckCategory::Tools,
                    "GitHub CLI (gh)",
                    error,
                    "Run `gh auth login --hostname github.com`",
                ));
            } else {
                checks.push(DoctorCheck::warn(
                    "tools.gh",
                    CheckCategory::Tools,
                    "GitHub CLI (gh)",
                    error,
                    "Run `gh auth login --hostname github.com` before monitoring GitHub repositories",
                ));
            }
        }
    }
}

pub(super) fn check_bkt(
    probe: &dyn DoctorProbe,
    loaded: Option<&LoadedConfigContext>,
    checks: &mut Vec<DoctorCheck>,
    required_tool_dirs: &mut BTreeSet<PathBuf>,
) {
    let Some(ctx) = loaded.filter(|ctx| ctx.uses_bitbucket()) else {
        checks.push(DoctorCheck::skip(
            "tools.bkt",
            CheckCategory::Tools,
            "Bitbucket CLI (bkt)",
            "Skipped (no Bitbucket repositories or discovery configured)",
        ));
        return;
    };
    let Some(path) = probe.resolve_executable("bkt") else {
        checks.push(DoctorCheck::fail(
            "tools.bkt",
            CheckCategory::Tools,
            "Bitbucket CLI (bkt)",
            "bkt executable not found on PATH",
            "Install `bkt` and authenticate for your Bitbucket workspace",
        ));
        return;
    };
    record_tool_dir(&path, required_tool_dirs);
    let bkt_context = ctx
        .config
        .document()
        .bitbucket
        .as_ref()
        .and_then(|cfg| cfg.bkt_context.as_deref());
    match check_bkt_auth(probe, &path, bkt_context) {
        Ok(identity) => checks.push(DoctorCheck::pass(
            "tools.bkt",
            CheckCategory::Tools,
            "Bitbucket CLI (bkt)",
            format!("Authenticated as `{identity}` ({})", path.display()),
        )),
        Err(error) => checks.push(DoctorCheck::fail(
            "tools.bkt",
            CheckCategory::Tools,
            "Bitbucket CLI (bkt)",
            error,
            "Authenticate `bkt` and verify `bkt api /user --method GET` succeeds",
        )),
    }
}

pub(super) fn check_linear(
    probe: &dyn DoctorProbe,
    loaded: Option<&LoadedConfigContext>,
    checks: &mut Vec<DoctorCheck>,
    required_tool_dirs: &mut BTreeSet<PathBuf>,
) {
    let Some(ctx) = loaded.filter(|ctx| ctx.linear_enabled) else {
        checks.push(DoctorCheck::skip(
            "tools.linear",
            CheckCategory::Tools,
            "Linear CLI (linear)",
            "Skipped (Linear team/discover not configured)",
        ));
        return;
    };
    let Some(path) = probe.resolve_executable("linear") else {
        checks.push(DoctorCheck::fail(
            "tools.linear",
            CheckCategory::Tools,
            "Linear CLI (linear)",
            "linear executable not found on PATH",
            "Install the Linear CLI (`linear`) and run `linear auth login`",
        ));
        return;
    };
    record_tool_dir(&path, required_tool_dirs);
    let workspace = ctx
        .config
        .document()
        .linear
        .as_ref()
        .and_then(|cfg| cfg.workspace.as_deref());
    match check_linear_auth(probe, &path, workspace) {
        Ok(viewer_id) => checks.push(DoctorCheck::pass(
            "tools.linear",
            CheckCategory::Tools,
            "Linear CLI (linear)",
            format!("Authenticated (viewer `{viewer_id}`, {})", path.display()),
        )),
        Err(error) => checks.push(DoctorCheck::fail(
            "tools.linear",
            CheckCategory::Tools,
            "Linear CLI (linear)",
            error,
            "Run `linear auth login` to authenticate the Linear CLI",
        )),
    }
}
