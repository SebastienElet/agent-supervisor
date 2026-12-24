use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::Path,
};

use agent_supervisor_config::validate_trusted_dir;
use agent_supervisor_webhook::{WEBHOOK_SECRET_ENV, WEBHOOK_URL_ENV, WebhookSecret, WebhookUrl};
use serde_json::Value as JsonValue;

use super::validate_config_dir;
use crate::run::sources::RunSources;

const MAX_SECRET_READ_BYTES: u64 = 4099;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    pub already_migrated: bool,
    pub actions: Vec<String>,
}

/// Migrates a legacy configuration directory (`sources.json`, optional `workflows.toml`, and
/// optional loose `webhook-url` / `webhook-secret` files) to the unified TOML layout.
///
/// Validates both legacy inputs and the generated `sources.toml` before making any filesystem
/// change. Tightens `webhook-secret` permissions to `0600`, backs up `sources.json` to
/// `sources.json.bak` and `webhook-url` to `webhook-url.bak`, and never returns or prints secret
/// contents.
///
/// # Errors
/// Returns a diagnostic if the directory is untrusted, inputs are malformed or conflicting,
/// backup files already exist, or the migrated configuration fails validation.
pub fn migrate_config_dir(directory: &Path, dry_run: bool) -> Result<MigrationReport, String> {
    let canonical_dir = validate_trusted_dir(directory).map_err(|error| error.to_string())?;
    let sources_toml_path = canonical_dir.join("sources.toml");
    let sources_json_path = canonical_dir.join("sources.json");
    let webhook_url_path = canonical_dir.join("webhook-url");
    let webhook_secret_path = canonical_dir.join("webhook-secret");

    let has_toml = fs::symlink_metadata(&sources_toml_path).is_ok();
    let has_json = check_optional_regular_file(&sources_json_path, "sources.json")?;
    let has_webhook_url = check_optional_regular_file(&webhook_url_path, "webhook-url")?;
    let has_webhook_secret = check_optional_regular_file(&webhook_secret_path, "webhook-secret")?;

    if has_toml && !has_json && !has_webhook_url {
        validate_config_dir(&canonical_dir)?;
        return Ok(MigrationReport {
            already_migrated: true,
            actions: vec![format!(
                "Configuration in {} is already migrated to TOML and valid",
                canonical_dir.display()
            )],
        });
    }
    if has_toml {
        return Err(format!(
            "sources.toml already exists alongside legacy files in {}; merge or remove legacy files manually",
            canonical_dir.display()
        ));
    }
    if !has_json && !has_webhook_url {
        return Err(format!(
            "nothing to migrate in {}: no sources.json or webhook-url found",
            canonical_dir.display()
        ));
    }

    let mut table = if has_json {
        load_legacy_sources_table(&sources_json_path)?
    } else {
        toml::Table::new()
    };

    let mut actions = Vec::new();
    if has_webhook_url || has_webhook_secret {
        if table.contains_key("webhook") {
            return Err(
                "sources.json already defines webhook; remove loose webhook files or merge manually"
                    .to_owned(),
            );
        }
        let webhook_table = build_webhook_table(
            has_webhook_url.then_some(&webhook_url_path),
            has_webhook_secret.then_some(&webhook_secret_path),
            &mut actions,
            dry_run,
        )?;
        table.insert("webhook".to_owned(), toml::Value::Table(webhook_table));
    }

    let rendered = render_and_verify_sources_toml(&table)?;
    let sources_bak_path = canonical_dir.join("sources.json.bak");
    let webhook_url_bak_path = canonical_dir.join("webhook-url.bak");
    ensure_backups_absent(
        has_json.then_some(&sources_bak_path),
        has_webhook_url.then_some(&webhook_url_bak_path),
    )?;
    record_file_actions(
        &mut actions,
        &canonical_dir,
        &sources_toml_path,
        has_json,
        has_webhook_url,
        dry_run,
    );

    if dry_run {
        return Ok(MigrationReport {
            already_migrated: false,
            actions,
        });
    }

    write_atomic(&canonical_dir, &sources_toml_path, rendered.as_bytes())?;
    if has_webhook_secret {
        tighten_secret_permissions(&webhook_secret_path)?;
    }
    if has_json {
        fs::rename(&sources_json_path, &sources_bak_path)
            .map_err(|error| format!("cannot back up sources.json: {error}"))?;
    }
    if has_webhook_url {
        fs::rename(&webhook_url_path, &webhook_url_bak_path)
            .map_err(|error| format!("cannot back up webhook-url: {error}"))?;
    }

    validate_config_dir(&canonical_dir)?;
    Ok(MigrationReport {
        already_migrated: false,
        actions,
    })
}

fn load_legacy_sources_table(sources_json_path: &Path) -> Result<toml::Table, String> {
    let json_body = fs::read_to_string(sources_json_path)
        .map_err(|error| format!("cannot read sources.json: {error}"))?;
    let validated: RunSources =
        serde_json::from_str(&json_body).map_err(|error| format!("sources.json: {error}"))?;
    validated
        .validate_loaded()
        .map_err(|error| format!("sources.json: {error}"))?;
    let raw_json: JsonValue =
        serde_json::from_str(&json_body).map_err(|error| format!("sources.json: {error}"))?;
    json_root_to_toml_table(&raw_json)
}

fn render_and_verify_sources_toml(table: &toml::Table) -> Result<String, String> {
    let rendered = toml::to_string_pretty(table)
        .map_err(|error| format!("cannot serialize sources.toml: {error}"))?;
    let reparsed: RunSources = toml::from_str(&rendered)
        .map_err(|error| format!("migrated sources.toml failed to parse: {error}"))?;
    reparsed
        .validate_loaded()
        .map_err(|error| format!("migrated sources.toml failed validation: {error}"))?;
    Ok(rendered)
}

fn ensure_backups_absent(
    sources_bak: Option<&Path>,
    webhook_url_bak: Option<&Path>,
) -> Result<(), String> {
    for backup in [sources_bak, webhook_url_bak].into_iter().flatten() {
        if fs::symlink_metadata(backup).is_ok() {
            return Err(format!(
                "backup file {} already exists; move or remove it before migrating",
                backup.display()
            ));
        }
    }
    Ok(())
}

fn record_file_actions(
    actions: &mut Vec<String>,
    canonical_dir: &Path,
    sources_toml_path: &Path,
    has_json: bool,
    has_webhook_url: bool,
    dry_run: bool,
) {
    actions.push(format!(
        "{} {}",
        if dry_run { "would write" } else { "wrote" },
        sources_toml_path.display()
    ));
    let backup_verb = if dry_run {
        "would back up"
    } else {
        "backed up"
    };
    if has_json {
        actions.push(format!("{backup_verb} sources.json -> sources.json.bak"));
    }
    if has_webhook_url {
        actions.push(format!("{backup_verb} webhook-url -> webhook-url.bak"));
    }
    if fs::symlink_metadata(canonical_dir.join("workflows.toml")).is_ok() {
        actions.push("kept existing workflows.toml".to_owned());
    }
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

fn build_webhook_table(
    webhook_url_path: Option<&Path>,
    webhook_secret_path: Option<&Path>,
    actions: &mut Vec<String>,
    dry_run: bool,
) -> Result<toml::Table, String> {
    let mut webhook = toml::Table::new();
    if let Some(url_path) = webhook_url_path {
        let raw = fs::read_to_string(url_path)
            .map_err(|error| format!("cannot read webhook-url: {error}"))?;
        let trimmed = raw.trim_end_matches(['\r', '\n']);
        let parsed = WebhookUrl::parse(trimmed).map_err(|error| format!("webhook-url: {error}"))?;
        webhook.insert(
            "url".to_owned(),
            toml::Value::String(parsed.as_str().to_owned()),
        );
        actions.push(format!(
            "{} webhook URL ({}) into [webhook]",
            if dry_run { "would migrate" } else { "migrated" },
            parsed.redacted()
        ));
    } else {
        webhook.insert(
            "url_env".to_owned(),
            toml::Value::String(WEBHOOK_URL_ENV.to_owned()),
        );
    }

    if let Some(secret_path) = webhook_secret_path {
        verify_secret_contents(secret_path)?;
        webhook.insert(
            "secret_file".to_owned(),
            toml::Value::String("webhook-secret".to_owned()),
        );
        actions.push(format!(
            "{} webhook-secret permissions to 0600 and reference secret_file in [webhook]",
            if dry_run {
                "would tighten"
            } else {
                "tightened"
            }
        ));
    } else {
        webhook.insert(
            "secret_env".to_owned(),
            toml::Value::String(WEBHOOK_SECRET_ENV.to_owned()),
        );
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
    let tmp = dir.join(format!(".sources.toml.migrate.{}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|error| format!("cannot stage sources.toml: {error}"))?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot write sources.toml: {error}"));
    }
    drop(file);
    if let Err(error) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot replace sources.toml: {error}"));
    }
    Ok(())
}

fn json_root_to_toml_table(value: &JsonValue) -> Result<toml::Table, String> {
    let JsonValue::Object(map) = value else {
        return Err("sources.json root must be a JSON object".to_owned());
    };
    json_object_to_toml_table(map)
}

fn json_object_to_toml_table(
    map: &serde_json::Map<String, JsonValue>,
) -> Result<toml::Table, String> {
    let mut table = toml::Table::new();
    for (key, value) in map {
        if value.is_null() {
            continue;
        }
        table.insert(key.clone(), json_to_toml_value(value)?);
    }
    Ok(table)
}

fn json_to_toml_value(value: &JsonValue) -> Result<toml::Value, String> {
    match value {
        JsonValue::Null => Err("TOML does not support null values in arrays".to_owned()),
        JsonValue::Bool(flag) => Ok(toml::Value::Boolean(*flag)),
        JsonValue::Number(num) => json_number_to_toml(num),
        JsonValue::String(text) => Ok(toml::Value::String(text.clone())),
        JsonValue::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(json_to_toml_value(item)?);
            }
            Ok(toml::Value::Array(out))
        }
        JsonValue::Object(map) => Ok(toml::Value::Table(json_object_to_toml_table(map)?)),
    }
}

fn json_number_to_toml(num: &serde_json::Number) -> Result<toml::Value, String> {
    if let Some(int) = num.as_i64() {
        return Ok(toml::Value::Integer(int));
    }
    if let Some(uint) = num.as_u64() {
        return i64::try_from(uint)
            .map(toml::Value::Integer)
            .map_err(|_| format!("integer {uint} exceeds TOML signed 64-bit range"));
    }
    num.as_f64()
        .map(toml::Value::Float)
        .ok_or_else(|| format!("unsupported JSON number {num}"))
}
