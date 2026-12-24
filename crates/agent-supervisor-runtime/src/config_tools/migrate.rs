use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use agent_supervisor_config::{
    CONFIG_FILE_NAME, ConfigDocument, WebhookDestinationConfig, WorkflowConfig,
    validate_trusted_dir,
};
use agent_supervisor_webhook::{WEBHOOK_SECRET_ENV, WEBHOOK_URL_ENV, WebhookSecret, WebhookUrl};

use super::{
    migrate_legacy::{LegacySources, LegacyWorkflowDocument, convert_legacy_to_config},
    validate_config_dir,
};

const MAX_SECRET_READ_BYTES: u64 = 4099;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    pub already_migrated: bool,
    pub actions: Vec<String>,
}

/// Migrates a legacy configuration directory (`sources.toml`, `workflows.toml`, legacy
/// `sources.json`, and optional loose `webhook-url` / `webhook-secret` files) into a single
/// `config.toml` file.
///
/// Validates both legacy inputs and the generated `config.toml` before making any filesystem
/// change. Tightens `webhook-secret` permissions to `0600`, backs up replaced files to `*.bak`,
/// and never returns or prints secret contents.
///
/// # Errors
/// Returns a diagnostic if the directory is untrusted, inputs are malformed or conflicting,
/// backup files already exist, or the migrated configuration fails validation.
pub fn migrate_config_dir(directory: &Path, dry_run: bool) -> Result<MigrationReport, String> {
    let canonical_dir = validate_trusted_dir(directory).map_err(|error| error.to_string())?;
    let config_toml_path = canonical_dir.join(CONFIG_FILE_NAME);
    let sources_toml_path = canonical_dir.join("sources.toml");
    let workflows_toml_path = canonical_dir.join("workflows.toml");
    let sources_json_path = canonical_dir.join("sources.json");
    let webhook_url_path = canonical_dir.join("webhook-url");
    let webhook_secret_path = canonical_dir.join("webhook-secret");

    let has_config = fs::symlink_metadata(&config_toml_path).is_ok();
    let has_sources_toml = check_optional_regular_file(&sources_toml_path, "sources.toml")?;
    let has_workflows_toml = check_optional_regular_file(&workflows_toml_path, "workflows.toml")?;
    let has_sources_json = check_optional_regular_file(&sources_json_path, "sources.json")?;
    let has_webhook_url = check_optional_regular_file(&webhook_url_path, "webhook-url")?;
    let has_webhook_secret = check_optional_regular_file(&webhook_secret_path, "webhook-secret")?;

    let has_any_legacy =
        has_sources_toml || has_workflows_toml || has_sources_json || has_webhook_url;

    if has_config && !has_any_legacy {
        validate_config_dir(&canonical_dir)?;
        return Ok(MigrationReport {
            already_migrated: true,
            actions: vec![format!(
                "Configuration in {} is already migrated to {CONFIG_FILE_NAME} and valid",
                canonical_dir.display()
            )],
        });
    }
    if has_config {
        return Err(format!(
            "{CONFIG_FILE_NAME} already exists alongside legacy files in {}; merge or remove legacy files manually",
            canonical_dir.display()
        ));
    }
    if has_sources_toml && has_sources_json {
        return Err(format!(
            "both sources.toml and sources.json exist in {}; remove or merge one before migrating",
            canonical_dir.display()
        ));
    }
    if !has_any_legacy {
        return Err(format!(
            "nothing to migrate in {}: no sources.toml, workflows.toml, sources.json or webhook-url found",
            canonical_dir.display()
        ));
    }

    let (legacy_sources, legacy_workflows) = load_legacy_files(
        has_sources_toml.then_some(&sources_toml_path),
        has_sources_json.then_some(&sources_json_path),
        has_workflows_toml.then_some(&workflows_toml_path),
    )?;

    let mut actions = Vec::new();
    let loose_webhook =
        if has_webhook_url || (has_webhook_secret && legacy_sources.webhook.is_none()) {
            Some(build_loose_webhook(
                has_webhook_url.then_some(&webhook_url_path),
                has_webhook_secret.then_some(&webhook_secret_path),
                &mut actions,
                dry_run,
            )?)
        } else {
            None
        };

    let document = convert_legacy_to_config(
        &canonical_dir,
        legacy_sources,
        legacy_workflows,
        loose_webhook,
    )?;
    let rendered = render_and_verify_config_toml(&canonical_dir, &document)?;

    let backups = plan_backups(
        &canonical_dir,
        [
            (has_sources_toml, "sources.toml", sources_toml_path),
            (has_workflows_toml, "workflows.toml", workflows_toml_path),
            (has_sources_json, "sources.json", sources_json_path),
            (has_webhook_url, "webhook-url", webhook_url_path),
        ],
    )?;

    record_migration_actions(&mut actions, &config_toml_path, &backups, dry_run);
    if dry_run {
        return Ok(MigrationReport {
            already_migrated: false,
            actions,
        });
    }

    write_atomic(&canonical_dir, &config_toml_path, rendered.as_bytes())?;
    if has_webhook_secret {
        tighten_secret_permissions(&webhook_secret_path)?;
    }
    for (name, src, bak) in &backups {
        fs::rename(src, bak).map_err(|error| format!("cannot back up {name}: {error}"))?;
    }

    validate_config_dir(&canonical_dir)?;
    Ok(MigrationReport {
        already_migrated: false,
        actions,
    })
}

fn load_legacy_files(
    sources_toml_path: Option<&Path>,
    sources_json_path: Option<&Path>,
    workflows_toml_path: Option<&Path>,
) -> Result<(LegacySources, Option<LegacyWorkflowDocument>), String> {
    let legacy_sources = if let Some(path) = sources_toml_path {
        let body = fs::read_to_string(path)
            .map_err(|error| format!("cannot read sources.toml: {error}"))?;
        toml::from_str::<LegacySources>(&body).map_err(|error| format!("sources.toml: {error}"))?
    } else if let Some(path) = sources_json_path {
        let body = fs::read_to_string(path)
            .map_err(|error| format!("cannot read sources.json: {error}"))?;
        serde_json::from_str::<LegacySources>(&body)
            .map_err(|error| format!("sources.json: {error}"))?
    } else {
        LegacySources::default()
    };

    let legacy_workflows = workflows_toml_path
        .map(|path| {
            let body = fs::read_to_string(path)
                .map_err(|error| format!("cannot read workflows.toml: {error}"))?;
            toml::from_str::<LegacyWorkflowDocument>(&body)
                .map_err(|error| format!("workflows.toml: {error}"))
        })
        .transpose()?;
    Ok((legacy_sources, legacy_workflows))
}

fn plan_backups(
    canonical_dir: &Path,
    candidates: [(bool, &'static str, PathBuf); 4],
) -> Result<Vec<(&'static str, PathBuf, PathBuf)>, String> {
    let backups: Vec<(&'static str, PathBuf, PathBuf)> = candidates
        .into_iter()
        .filter_map(|(present, name, path)| {
            present.then(|| {
                let bak = canonical_dir.join(format!("{name}.bak"));
                (name, path, bak)
            })
        })
        .collect();
    for (_, _, bak) in &backups {
        if fs::symlink_metadata(bak).is_ok() {
            return Err(format!(
                "backup file {} already exists; move or remove it before migrating",
                bak.display()
            ));
        }
    }
    Ok(backups)
}

fn record_migration_actions(
    actions: &mut Vec<String>,
    config_toml_path: &Path,
    backups: &[(&str, PathBuf, PathBuf)],
    dry_run: bool,
) {
    actions.push(format!(
        "{} {}",
        if dry_run { "would write" } else { "wrote" },
        config_toml_path.display()
    ));
    let backup_verb = if dry_run {
        "would back up"
    } else {
        "backed up"
    };
    for (name, _, _) in backups {
        actions.push(format!("{backup_verb} {name} -> {name}.bak"));
    }
}

fn render_and_verify_config_toml(
    canonical_dir: &Path,
    document: &ConfigDocument,
) -> Result<String, String> {
    let rendered = toml::to_string_pretty(document)
        .map_err(|error| format!("cannot serialize {CONFIG_FILE_NAME}: {error}"))?;
    let reparsed: ConfigDocument = toml::from_str(&rendered)
        .map_err(|error| format!("migrated {CONFIG_FILE_NAME} failed to parse: {error}"))?;
    WorkflowConfig::validate_document_in_dir(canonical_dir, reparsed)
        .map_err(|error| format!("migrated {CONFIG_FILE_NAME} failed validation: {error}"))?;
    Ok(rendered)
}

fn check_optional_regular_file(path: &Path, label: &str) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!("{label} must be a regular file, not a symlink"));
            }
            if !meta.file_type().is_file() {
                return Err(format!("{label} must be a regular file"));
            }
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("cannot inspect {label}: {error}")),
    }
}

fn build_loose_webhook(
    webhook_url_path: Option<&Path>,
    webhook_secret_path: Option<&Path>,
    actions: &mut Vec<String>,
    dry_run: bool,
) -> Result<WebhookDestinationConfig, String> {
    let mut webhook = WebhookDestinationConfig::default();
    if let Some(url_path) = webhook_url_path {
        let raw = fs::read_to_string(url_path)
            .map_err(|error| format!("cannot read webhook-url: {error}"))?;
        let trimmed = raw.trim_end_matches(['\r', '\n']);
        let parsed = WebhookUrl::parse(trimmed).map_err(|error| format!("webhook-url: {error}"))?;
        webhook.url = Some(parsed.as_str().to_owned());
        actions.push(format!(
            "{} webhook URL ({}) into [webhook]",
            if dry_run { "would migrate" } else { "migrated" },
            parsed.redacted()
        ));
    } else {
        webhook.url_env = Some(WEBHOOK_URL_ENV.to_owned());
    }

    if let Some(secret_path) = webhook_secret_path {
        verify_secret_contents(secret_path)?;
        webhook.secret_file = Some(PathBuf::from("webhook-secret"));
        actions.push(format!(
            "{} webhook-secret permissions to 0600 and reference secret_file in [webhook]",
            if dry_run {
                "would tighten"
            } else {
                "tightened"
            }
        ));
    } else {
        webhook.secret_env = Some(WEBHOOK_SECRET_ENV.to_owned());
    }
    Ok(webhook)
}

fn verify_secret_contents(path: &Path) -> Result<(), String> {
    struct Zeroing(Vec<u8>);
    impl Drop for Zeroing {
        fn drop(&mut self) {
            self.0.fill(0);
        }
    }

    let file = File::open(path).map_err(|error| format!("cannot read webhook-secret: {error}"))?;
    let mut buf = Zeroing(Vec::new());
    file.take(MAX_SECRET_READ_BYTES)
        .read_to_end(&mut buf.0)
        .map_err(|error| format!("cannot read webhook-secret: {error}"))?;
    let raw = std::str::from_utf8(&buf.0)
        .map_err(|_| "webhook-secret must contain valid UTF-8".to_owned())?;
    let without_lf = raw.strip_suffix('\n').unwrap_or(raw);
    let trimmed = without_lf.strip_suffix('\r').unwrap_or(without_lf);
    let _secret =
        WebhookSecret::parse(trimmed).map_err(|error| format!("webhook-secret: {error}"))?;
    Ok(())
}

fn tighten_secret_permissions(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("cannot set 0600 permissions on webhook-secret: {error}"))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err("setting 0600 permissions on webhook-secret requires Unix".to_owned())
    }
}

fn write_atomic(dir: &Path, target: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = dir.join(format!(
        ".{CONFIG_FILE_NAME}.migrate.{}",
        std::process::id()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|error| format!("cannot stage {CONFIG_FILE_NAME}: {error}"))?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot write {CONFIG_FILE_NAME}: {error}"));
    }
    drop(file);
    if let Err(error) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot replace {CONFIG_FILE_NAME}: {error}"));
    }
    Ok(())
}
