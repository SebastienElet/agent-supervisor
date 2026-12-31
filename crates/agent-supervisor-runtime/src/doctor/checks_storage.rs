use agent_supervisor_store::store::resolve_state_root;

use super::{
    model::{CheckCategory, DoctorCheck, DoctorOptions},
    probes::DoctorProbe,
};

pub(super) fn check_storage(probe: &dyn DoctorProbe, options: &DoctorOptions) -> Vec<DoctorCheck> {
    let mut checks = Vec::new();

    let state_root = if let Some(explicit) = &options.state_dir {
        explicit.clone()
    } else {
        let xdg = probe.env_var_os("XDG_STATE_HOME");
        let home = probe.env_var_os("HOME");
        match resolve_state_root(xdg.as_deref(), home.as_deref()) {
            Ok(root) => root,
            Err(error) => {
                checks.push(DoctorCheck::fail(
                    "storage.state_dir",
                    CheckCategory::Storage,
                    "State directory",
                    error.to_string(),
                    "Set HOME or XDG_STATE_HOME, or pass --state-dir PATH",
                ));
                checks.push(DoctorCheck::skip(
                    "storage.sqlite",
                    CheckCategory::Storage,
                    "SQLite database",
                    "Skipped because state directory could not be resolved",
                ));
                return checks;
            }
        }
    };

    match probe.check_state_dir(&state_root) {
        Ok(detail) => checks.push(DoctorCheck::pass(
            "storage.state_dir",
            CheckCategory::Storage,
            "State directory",
            detail,
        )),
        Err(error) => checks.push(DoctorCheck::fail(
            "storage.state_dir",
            CheckCategory::Storage,
            "State directory",
            error,
            format!(
                "Ensure {} is creatable, writable, and on a filesystem supporting file locks",
                state_root.display()
            ),
        )),
    }

    match probe.inspect_sqlite(&state_root) {
        Ok(None) => checks.push(DoctorCheck::skip(
            "storage.sqlite",
            CheckCategory::Storage,
            "SQLite database",
            format!(
                "state.sqlite3 not yet initialized under {} (created on first run)",
                state_root.display()
            ),
        )),
        Ok(Some(pragmas)) => {
            let wal_ok = pragmas.journal_mode.eq_ignore_ascii_case("wal");
            let sync_ok = pragmas.synchronous == 2;
            let fk_ok = pragmas.foreign_keys;
            let fullfsync_ok = pragmas.fullfsync.unwrap_or(true);
            let fullfsync_label = match pragmas.fullfsync {
                Some(true) => ", fullfsync=ON",
                Some(false) => ", fullfsync=OFF",
                None => "",
            };
            let summary = format!(
                "journal_mode={}, synchronous={}, foreign_keys={}{fullfsync_label}",
                pragmas.journal_mode,
                pragmas.synchronous,
                if pragmas.foreign_keys { "ON" } else { "OFF" },
            );
            if wal_ok && sync_ok && fk_ok && fullfsync_ok {
                checks.push(DoctorCheck::pass(
                    "storage.sqlite",
                    CheckCategory::Storage,
                    "SQLite database",
                    summary,
                ));
            } else {
                checks.push(DoctorCheck::warn(
                    "storage.sqlite",
                    CheckCategory::Storage,
                    "SQLite database",
                    format!("Unexpected SQLite durability pragmas ({summary})"),
                    "Ensure state.sqlite3 is on a local filesystem supporting WAL and FULL durability",
                ));
            }
        }
        Err(error) => checks.push(DoctorCheck::fail(
            "storage.sqlite",
            CheckCategory::Storage,
            "SQLite database",
            error,
            "Check file permissions or repair/backup state.sqlite3 before running",
        )),
    }

    checks
}
