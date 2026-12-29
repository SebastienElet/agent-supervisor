use super::normalize_work_key;

pub(in crate::inspect) fn terminal_text(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

pub(in crate::inspect) fn human_duration(seconds: u64) -> String {
    if seconds >= 86_400 {
        let days = seconds.div_euclid(86_400);
        let hours = seconds.rem_euclid(86_400).div_euclid(3600);
        if hours > 0 {
            format!("{days}d{hours:02}h")
        } else {
            format!("{days}d")
        }
    } else if seconds >= 3600 {
        let hours = seconds.div_euclid(3600);
        let minutes = seconds.rem_euclid(3600).div_euclid(60);
        if minutes > 0 {
            format!("{hours}h{minutes:02}m")
        } else {
            format!("{hours}h")
        }
    } else if seconds >= 60 {
        format!("{}m", seconds.div_euclid(60))
    } else {
        format!("{seconds}s")
    }
}

pub(in crate::inspect) fn humanize_summary_text(text: &str) -> String {
    let mut out = terminal_text(text);
    if let Some(start) = out.find("(threshold ")
        && let Some(end_rel) = out[start..].find("s)")
    {
        let num_str = &out[start + "(threshold ".len()..start + end_rel];
        if let Ok(secs) = num_str.parse::<u64>() {
            let replacement = format!("(threshold {})", human_duration(secs));
            out.replace_range(start..start + end_rel + 2, &replacement);
        }
    }
    if let Some(pos) = out.find("since ") {
        let rest = &out[pos + 6..];
        if rest.len() >= 20
            && rest.as_bytes().get(4) == Some(&b'-')
            && rest.as_bytes().get(10) == Some(&b'T')
            && rest.as_bytes().get(19) == Some(&b'Z')
        {
            let hhmm = &rest[11..16];
            out.replace_range(pos + 6..pos + 26, &format!("{hhmm} UTC"));
        }
    }
    out
}

pub(in crate::inspect) fn clock_time(timestamp: &str) -> String {
    let bytes = timestamp.as_bytes();
    if bytes.len() >= 19
        && bytes.get(10).copied() == Some(b'T')
        && let Some(slice) = timestamp.get(11..19)
    {
        return slice.to_owned();
    }
    terminal_text(timestamp)
}

pub(in crate::inspect) fn short_clock(timestamp: &str) -> String {
    clock_time(timestamp).chars().take(5).collect()
}

pub(in crate::inspect) fn truncate(text: &str, max_chars: usize) -> String {
    let clean = terminal_text(text);
    if max_chars == 0 {
        return String::new();
    }
    let count = clean.chars().count();
    if count <= max_chars {
        return clean;
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let mut out: String = clean.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

pub(in crate::inspect) fn short_work_id(raw: &str, multi_repo: bool) -> String {
    let normalized = normalize_work_key(raw);
    if let Some((repo_part, num)) = normalized.rsplit_once('#')
        && !num.is_empty()
        && num.chars().all(|c| c.is_ascii_digit())
    {
        if multi_repo {
            let repo_name = repo_part
                .rsplit_once('/')
                .map_or(repo_part, |(_, name)| name);
            return format!("{repo_name}#{num}");
        }
        return format!("#{num}");
    }
    if let Some(terminal) = normalized.strip_prefix("herdr:") {
        return terminal
            .rsplit_once("terminal=")
            .map_or(terminal, |(_, tid)| tid)
            .to_owned();
    }
    normalized
}

pub(in crate::inspect) fn truncate_preserving_number(text: &str, max_chars: usize) -> String {
    let clean = terminal_text(text);
    if clean.chars().count() <= max_chars {
        return clean;
    }
    if let Some((prefix, num)) = clean.rsplit_once('#')
        && !num.is_empty()
        && num.chars().all(|c| c.is_ascii_digit())
    {
        let suffix = format!("#{num}");
        let suffix_len = suffix.chars().count();
        if max_chars > suffix_len + 1 {
            let keep = max_chars - suffix_len - 1;
            let head: String = prefix.chars().take(keep).collect();
            return format!("{head}…{suffix}");
        }
        return suffix;
    }
    truncate(&clean, max_chars)
}
