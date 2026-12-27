const MASK: &str = "[redacted]";

pub(super) fn message(lines: &[&str]) -> String {
    let mut private_key = false;
    let mut output = Vec::new();
    let mut credential_continuation = false;
    for line in lines {
        if line.contains("-----BEGIN ") {
            private_key = true;
            output.push(MASK.to_owned());
        }
        if private_key {
            private_key = !line.contains("-----END ");
            continue;
        }
        let words = mask_words(line);
        if std::mem::take(&mut credential_continuation) || credential_assignment(line) {
            credential_continuation = line.ends_with(['=', ':']);
            output.push(MASK.to_owned());
        } else {
            output.push(words);
        }
    }
    output.join(" ")
}

fn mask_words(line: &str) -> String {
    let mut after_bearer = false;
    line.split_whitespace()
        .map(|word| {
            let mask = after_bearer || resembles_url(word) || resembles_token(word);
            after_bearer = word
                .trim_matches(|c: char| !c.is_ascii_alphabetic())
                .eq_ignore_ascii_case("bearer");
            if mask && word.ends_with('?') {
                "[redacted]?"
            } else if mask {
                MASK
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn credential_assignment(line: &str) -> bool {
    let normalized = line.to_ascii_lowercase();
    let label = |word: &str| {
        let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-');
        matches!(
            word,
            "authorization"
                | "passwd"
                | "password"
                | "secret"
                | "token"
                | "credential"
                | "key"
                | "cookie"
                | "apikey"
                | "accesstoken"
                | "refreshtoken"
                | "clientsecret"
                | "privatekey"
                | "api_key"
                | "api-key"
                | "private_key"
                | "private-key"
        ) || [
            "_token",
            "_secret",
            "_password",
            "_key",
            "-token",
            "-secret",
            "-password",
            "-key",
        ]
        .iter()
        .any(|suffix| word.ends_with(suffix))
    };
    normalized.split_inclusive(['=', ':']).any(|segment| {
        if !segment.ends_with(['=', ':']) {
            return false;
        }
        segment
            .trim_end_matches(['=', ':'])
            .split_whitespace()
            .next_back()
            .is_some_and(label)
    }) || normalized
        .split_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .any(|pair| matches!(pair, [name, "is"] if label(name)))
}

fn resembles_url(word: &str) -> bool {
    if word.contains("://")
        || word.contains("](")
        || word.contains('@')
        || word.to_ascii_lowercase().contains("mailto:")
        || word.to_ascii_lowercase().contains("www.")
    {
        return true;
    }
    word.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '.' | '-'))
        .any(|part| {
            let part = part.trim_matches('.');
            let Some((host, suffix)) = part.rsplit_once('.') else {
                return false;
            };
            !host.is_empty()
                && ((suffix.len() >= 2 && suffix.bytes().all(|byte| byte.is_ascii_alphabetic()))
                    || part.parse::<std::net::Ipv4Addr>().is_ok())
        })
}

fn resembles_token(word: &str) -> bool {
    let normalized = word.to_ascii_lowercase();
    if [
        "ghp_",
        "gho_",
        "ghs_",
        "ghu_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "sk-",
        "xoxb-",
        "xoxp-",
        "token_",
        "secret_",
        "api_key_",
    ]
    .iter()
    .any(|prefix| {
        normalized
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
            .any(|part| part.len() > prefix.len() && part.starts_with(prefix))
    }) {
        return true;
    }
    word.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '+' | '/'))
        .any(|part| {
            part.starts_with("eyJ") && part.len() >= 10
                || part.len() == 20 && (part.starts_with("AKIA") || part.starts_with("ASIA"))
                || (part.len() >= 6 && part.bytes().all(|byte| byte.is_ascii_digit()))
                || part.len() >= 24
                || part.len() >= 18
                    && (part.bytes().any(|byte| byte.is_ascii_digit())
                        || (part.bytes().any(|byte| byte.is_ascii_uppercase())
                            && part.bytes().any(|byte| byte.is_ascii_lowercase())))
        })
}
