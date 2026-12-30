use std::{
    borrow::Cow,
    collections::BTreeMap,
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{Read as _, Seek as _, SeekFrom, Write as _},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use agent_supervisor_domain::sha256;
use agent_supervisor_store::store::DecisionId;
use serde_json::Value;

use super::error;
use crate::run::RunError;

pub(super) const CLAUDE_ENTRY_SKILL_CONFIRM_TIMEOUT: Duration = Duration::from_secs(3);
const TRANSCRIPT_POLL_INTERVAL: Duration = Duration::from_millis(50);

static COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ContextFile {
    pub path: PathBuf,
    pub dir: PathBuf,
}

pub(super) fn write_context_file(
    state_root: &Path,
    decision_id: &str,
    content: &str,
) -> Result<ContextFile, RunError> {
    let decision = DecisionId::parse(decision_id).map_err(RunError::Store)?;
    let abs_state_root = resolve_safe_dir(state_root)?;
    let dir = abs_state_root.join("dispatch-context");
    fs::create_dir_all(&dir)
        .map_err(|err| error(format!("cannot create dispatch context directory: {err}")))?;
    set_dir_permissions(&dir)?;
    let path = dir.join(format!("{}.md", decision.as_str()));
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = dir.join(format!(
        ".{}.tmp.{}.{}",
        decision.as_str(),
        std::process::id(),
        seq
    ));
    write_private_file(&temp_path, content.as_bytes())?;
    if let Err(err) = fs::rename(&temp_path, &path) {
        let _ = fs::remove_file(&temp_path);
        return Err(error(format!(
            "cannot finalize dispatch context file: {err}"
        )));
    }
    Ok(ContextFile { path, dir })
}

pub(super) fn format_invocation_with_context_file(
    invocation: &str,
    context_file: &Path,
) -> Result<String, RunError> {
    let path_str = context_file
        .to_str()
        .ok_or_else(|| error("dispatch context file path must be valid UTF-8"))?;
    if invocation.chars().any(char::is_control) || path_str.chars().any(char::is_control) {
        return Err(error(
            "entry skill invocation and context file path must be a single line without control characters",
        ));
    }
    Ok(format!("{invocation} — Context file: {path_str}"))
}

pub(super) fn generate_claude_session_id(decision_id: &str, terminal_id: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut seed = Vec::new();
    seed.extend_from_slice(decision_id.as_bytes());
    seed.push(0);
    seed.extend_from_slice(terminal_id.as_bytes());
    seed.push(0);
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    seed.extend_from_slice(&nanos.to_le_bytes());
    seed.extend_from_slice(&seq.to_le_bytes());
    let [
        b0,
        b1,
        b2,
        b3,
        b4,
        b5,
        b6,
        b7,
        b8,
        b9,
        b10,
        b11,
        b12,
        b13,
        b14,
        b15,
        ..,
    ] = sha256(&seed);
    let v6 = (b6 & 0x0f) | 0x40;
    let v8 = (b8 & 0x3f) | 0x80;
    let mut uuid = String::with_capacity(36);
    let _ = write!(
        uuid,
        "{b0:02x}{b1:02x}{b2:02x}{b3:02x}-{b4:02x}{b5:02x}-{v6:02x}{b7:02x}-{v8:02x}{b9:02x}-{b10:02x}{b11:02x}{b12:02x}{b13:02x}{b14:02x}{b15:02x}"
    );
    uuid
}

pub(super) fn resolve_claude_config_dir(settings: Option<&Path>) -> Option<PathBuf> {
    if let Some(settings_path) = settings
        && let Ok(raw) = fs::read_to_string(settings_path)
        && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
        && let Some(dir) = parsed
            .pointer("/env/CLAUDE_CONFIG_DIR")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    {
        return Some(PathBuf::from(dir));
    }
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(|home| PathBuf::from(home).join(".claude"))
}

pub(super) fn encode_claude_project_dir(cwd: &Path) -> String {
    let canonical = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    canonical
        .to_string_lossy()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect()
}

#[derive(Debug, Clone)]
pub(super) struct ClaudeTranscriptCursor {
    config_dir: Option<PathBuf>,
    project_dir: Option<PathBuf>,
    session_id: Option<String>,
    offsets: BTreeMap<PathBuf, u64>,
}

#[derive(Debug, PartialEq, Eq)]
enum TranscriptObservation {
    Confirmed,
    Rejected(String),
    Pending,
}

impl ClaudeTranscriptCursor {
    pub(super) fn capture(settings: Option<&Path>, cwd: &Path, session_id: Option<&str>) -> Self {
        let config_dir = resolve_claude_config_dir(settings);
        let project_dir = config_dir
            .as_ref()
            .map(|dir| dir.join("projects").join(encode_claude_project_dir(cwd)));
        let session_id = session_id.map(str::to_owned);
        let mut cursor = Self {
            config_dir,
            project_dir,
            session_id,
            offsets: BTreeMap::new(),
        };
        for path in cursor.candidate_files() {
            if let Ok(meta) = fs::metadata(&path) {
                cursor.offsets.insert(path, meta.len());
            }
        }
        cursor
    }

    pub(super) fn confirm_entry_skill(&self, skill: &str, timeout: Duration) -> Result<(), String> {
        if self.config_dir.is_none() {
            return Err(
                "cannot resolve Claude configuration directory to verify entry skill transcript"
                    .to_owned(),
            );
        }
        let deadline = Instant::now() + timeout;
        loop {
            match self.inspect_once(skill) {
                TranscriptObservation::Confirmed => return Ok(()),
                TranscriptObservation::Rejected(reason) => return Err(reason),
                TranscriptObservation::Pending => {}
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!(
                    "no <command-name>/{skill}</command-name> entry observed in Claude Code transcript"
                ));
            }
            let remaining = deadline.saturating_duration_since(now);
            thread::sleep(remaining.min(TRANSCRIPT_POLL_INTERVAL));
        }
    }

    fn inspect_once(&self, skill: &str) -> TranscriptObservation {
        let mut rejection: Option<String> = None;
        for path in self.candidate_files() {
            let offset = self.offsets.get(&path).copied().unwrap_or(0);
            let Some(new_content) = read_from_offset(&path, offset) else {
                continue;
            };
            match inspect_transcript_chunk(&new_content, skill) {
                TranscriptObservation::Confirmed => return TranscriptObservation::Confirmed,
                TranscriptObservation::Rejected(reason) => {
                    if rejection.is_none() {
                        rejection = Some(reason);
                    }
                }
                TranscriptObservation::Pending => {}
            }
        }
        rejection.map_or(
            TranscriptObservation::Pending,
            TranscriptObservation::Rejected,
        )
    }

    fn candidate_files(&self) -> Vec<PathBuf> {
        let Some(config_dir) = self.config_dir.as_ref() else {
            return Vec::new();
        };
        let mut files = Vec::new();
        if let Some(session_id) = self.session_id.as_deref() {
            let filename = format!("{session_id}.jsonl");
            if let Some(project_dir) = self.project_dir.as_ref() {
                let direct = project_dir.join(&filename);
                if direct.is_file() {
                    files.push(direct);
                    return files;
                }
            }
            if let Ok(entries) = fs::read_dir(config_dir.join("projects")) {
                for entry in entries.flatten() {
                    let candidate = entry.path().join(&filename);
                    if candidate.is_file() {
                        files.push(candidate);
                    }
                }
            }
            return files;
        }
        if let Some(project_dir) = self.project_dir.as_ref()
            && let Ok(entries) = fs::read_dir(project_dir)
        {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl") && path.is_file()
                {
                    files.push(path);
                }
            }
        }
        files
    }
}

fn read_from_offset(path: &Path, offset: u64) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len <= offset {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn inspect_transcript_chunk(chunk: &str, skill: &str) -> TranscriptObservation {
    let expected_tag = format!("<command-name>/{skill}</command-name>");
    let unknown_command = format!("Unknown command: /{skill}");
    let mut rejection: Option<String> = None;
    for line in chunk.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let entry_type = entry.get("type").and_then(Value::as_str);
        match entry_type {
            Some("user") => {
                let skip_slash =
                    entry.get("queueSkipSlashCommands").and_then(Value::as_bool) == Some(true);
                let text = extract_entry_text(&entry);
                if !skip_slash && text.contains(&expected_tag) {
                    return TranscriptObservation::Confirmed;
                }
                if skip_slash {
                    rejection.get_or_insert_with(|| {
                        "Claude Code marked the entry skill prompt with queueSkipSlashCommands=true"
                            .to_owned()
                    });
                } else if text.contains("<pasted_content") {
                    rejection.get_or_insert_with(|| {
                        "Claude Code wrapped the entry skill prompt in <pasted_content> instead of invoking it".to_owned()
                    });
                }
            }
            Some("system") => {
                let text = extract_entry_text(&entry);
                if text.contains(&unknown_command) || text.contains("Unknown skill") {
                    rejection.get_or_insert_with(|| {
                        format!("Claude Code reported unknown entry skill '/{skill}'")
                    });
                }
            }
            Some(_) | None => {}
        }
    }
    rejection.map_or(
        TranscriptObservation::Pending,
        TranscriptObservation::Rejected,
    )
}

fn extract_entry_text(entry: &Value) -> String {
    let content = entry
        .pointer("/message/content")
        .or_else(|| entry.get("content"));
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => {
            let mut joined = String::new();
            for item in items {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    if !joined.is_empty() {
                        joined.push('\n');
                    }
                    joined.push_str(text);
                }
            }
            joined
        }
        Some(Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_)) | None => {
            String::new()
        }
    }
}

fn resolve_safe_dir(state_root: &Path) -> Result<PathBuf, RunError> {
    if state_root.as_os_str().is_empty() {
        return Err(error("supervisor state directory path must not be empty"));
    }
    let resolved: Cow<'_, Path> =
        if state_root.is_absolute() {
            Cow::Borrowed(state_root)
        } else {
            Cow::Owned(std::path::absolute(state_root).map_err(|err| {
                error(format!("cannot resolve supervisor state directory: {err}"))
            })?)
        };
    let text = resolved
        .to_str()
        .ok_or_else(|| error("supervisor state directory path must be valid UTF-8"))?;
    if text.chars().any(char::is_control) {
        return Err(error(
            "supervisor state directory path must not contain control characters",
        ));
    }
    Ok(resolved.into_owned())
}

fn set_dir_permissions(path: &Path) -> Result<(), RunError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|err| error(format!("cannot secure dispatch context directory: {err}")))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), RunError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|err| error(format!("cannot create dispatch context file: {err}")))?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(path);
        return Err(error(format!("cannot write dispatch context file: {err}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
