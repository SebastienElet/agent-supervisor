use std::{error::Error, fs, io::Write as _, path::Path, time::Duration};

use super::{
    ClaudeTranscriptCursor, encode_claude_project_dir, format_invocation_with_context_file,
    generate_claude_session_id, write_context_file,
};

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-entry-skill-{label}-{}-{}",
            std::process::id(),
            super::COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn generates_valid_unique_v4_uuids() {
    let first = generate_claude_session_id("dec-1", "term-1");
    let second = generate_claude_session_id("dec-1", "term-1");
    assert_ne!(first, second);
    for uuid in [&first, &second] {
        let parts: Vec<&str> = uuid.split('-').collect();
        assert_eq!(parts.len(), 5, "{uuid}");
        assert_eq!(parts.first().map(|s| s.len()), Some(8));
        assert_eq!(parts.get(1).map(|s| s.len()), Some(4));
        assert_eq!(parts.get(2).map(|s| s.len()), Some(4));
        assert_eq!(parts.get(3).map(|s| s.len()), Some(4));
        assert_eq!(parts.get(4).map(|s| s.len()), Some(12));
        assert!(
            parts.get(2).is_some_and(|part| part.starts_with('4')),
            "{uuid}"
        );
        assert!(
            parts
                .get(3)
                .is_some_and(|part| { matches!(part.chars().next(), Some('8' | '9' | 'a' | 'b')) }),
            "{uuid}"
        );
    }
}

#[test]
fn writes_context_file_and_rejects_invalid_paths_or_control_chars() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new("context-file")?;
    let written = write_context_file(root.path(), "review-1", "Workflow context body")?;
    assert!(written.path.is_file());
    assert_eq!(fs::read_to_string(&written.path)?, "Workflow context body");

    let single_line = format_invocation_with_context_file("/pr-fix 42", &written.path)?;
    assert!(!single_line.contains('\n'));
    assert!(single_line.starts_with("/pr-fix 42 — Context file: "));

    assert!(write_context_file(root.path(), "../escape", "body").is_err());
    assert!(write_context_file(Path::new(""), "review-1", "body").is_err());
    assert!(write_context_file(Path::new("/tmp/bad\nline"), "review-1", "body").is_err());
    assert!(format_invocation_with_context_file("/pr-fix 42\nbody", &written.path).is_err());
    Ok(())
}

#[test]
fn transcript_cursor_confirms_only_new_command_entries_and_rejects_failures()
-> Result<(), Box<dyn Error>> {
    let root = TempDir::new("transcript")?;
    let config_dir = root.path().join("claude-config");
    let work_dir = root.path().join("repo.work_dir");
    fs::create_dir_all(&work_dir)?;
    let project_dir = config_dir
        .join("projects")
        .join(encode_claude_project_dir(&work_dir));
    fs::create_dir_all(&project_dir)?;
    let settings = root.path().join("settings.json");
    fs::write(
        &settings,
        serde_json::json!({
            "env": { "CLAUDE_CONFIG_DIR": config_dir.to_string_lossy() }
        })
        .to_string(),
    )?;

    let session_id = "11111111-2222-4333-8444-555555555555";
    let transcript = project_dir.join(format!("{session_id}.jsonl"));
    fs::write(
        &transcript,
        "{\"type\":\"user\",\"message\":{\"content\":\"<command-name>/pr-fix</command-name>\"}}\n",
    )?;

    let cursor_before_turn2 =
        ClaudeTranscriptCursor::capture(Some(&settings), &work_dir, Some(session_id));
    let stale_err = cursor_before_turn2
        .confirm_entry_skill("pr-fix", Duration::ZERO)
        .err()
        .ok_or("stale turn-1 command must not confirm turn-2")?;
    assert!(stale_err.contains("<command-name>/pr-fix</command-name>"));

    fs::OpenOptions::new()
        .append(true)
        .open(&transcript)?
        .write_all(
            b"not-json\n{\"type\":\"user\",\"queueSkipSlashCommands\":true,\"message\":{\"content\":\"<pasted_content id=\\\"1\\\">/pr-fix 42</pasted_content>\"}}\n",
        )?;
    let skip_err = cursor_before_turn2
        .confirm_entry_skill("pr-fix", Duration::ZERO)
        .err()
        .ok_or("pasted content must fail")?;
    assert!(skip_err.contains("queueSkipSlashCommands=true"));

    let cursor_before_turn3 =
        ClaudeTranscriptCursor::capture(Some(&settings), &work_dir, Some(session_id));
    fs::OpenOptions::new()
        .append(true)
        .open(&transcript)?
        .write_all(
            b"{\"type\":\"system\",\"subtype\":\"informational\",\"content\":\"Unknown command: /pr-fix\"}\n",
        )?;
    let unknown_err = cursor_before_turn3
        .confirm_entry_skill("pr-fix", Duration::ZERO)
        .err()
        .ok_or("unknown command must fail")?;
    assert!(unknown_err.contains("unknown entry skill '/pr-fix'"));

    let cursor_before_turn4 =
        ClaudeTranscriptCursor::capture(Some(&settings), &work_dir, Some(session_id));
    fs::OpenOptions::new()
        .append(true)
        .open(&transcript)?
        .write_all(
            b"{\"type\":\"user\",\"message\":{\"content\":\"<command-message>pr-fix</command-message>\\n<command-name>/pr-fix</command-name>\\n<command-args>42</command-args>\"}}\n",
        )?;
    cursor_before_turn4.confirm_entry_skill("pr-fix", Duration::ZERO)?;
    Ok(())
}
