#[cfg(test)]
mod tests;

use agent_supervisor_domain::mentions_ticket_key;

const BLOCKER_TERMS: &[&str] = &[
    "prerequisite",
    "pre-requisite",
    "dependency",
    "dependencies",
    "blocker",
    "blocked by",
    "blocking",
    "upstream",
    "prérequis",
    "prerequis",
    "dépendance",
    "dependance",
    "bloquant",
    "bloquante",
    "bloqué par",
    "bloque par",
];

const REQUEST_PHRASES: &[&str] = &[
    "waiting for your",
    "need your input",
    "let me know",
    "please confirm",
    "j'attends votre",
    "j'ai besoin de votre",
    "pouvez-vous",
    "merci de confirmer",
];

const SUBORDINATING_PREFIXES: &[&str] = &[
    "while ",
    "whilst ",
    "as ",
    "since ",
    "because ",
    "given ",
    "until ",
    "before ",
    "when ",
    "if ",
    "once ",
    "en attendant",
    "pendant que ",
    "pendant qu'",
    "pendant l'attente",
    "tant que ",
    "tant qu'",
    "comme ",
    "puisque ",
    "vu que ",
    "lorsque ",
    "lorsqu'",
    "quand ",
    "avant que ",
    "avant qu'",
    "si ",
];

const TRAILING_SUBORDINATORS: &[&str] = &[
    " while ",
    " whilst ",
    " until ",
    " because ",
    " en attendant ",
    " pendant que ",
    " pendant qu'",
    " tant que ",
    " tant qu'",
    " puisque ",
    " vu que ",
    " parce que ",
    " parce qu'",
];

const INTERROGATIVE_OR_ACTION_STARTERS: &[&str] = &[
    "should ",
    "do ",
    "does ",
    "can ",
    "could ",
    "would ",
    "shall ",
    "must ",
    "will ",
    "wait ",
    "pause ",
    "defer ",
    "hold off",
    "dois-je ",
    "faut-il ",
    "puis-je ",
    "devons-nous ",
    "souhaitez-vous ",
    "voulez-vous ",
    "attendre ",
];

const WAIT_ACTION_PHRASES: &[&str] = &[
    "wait for",
    "wait on",
    "wait until",
    "wait till",
    "should i wait",
    "should we wait",
    "do i wait",
    "do we wait",
    "want me to wait",
    "waiting for",
    "waiting on",
    "keep waiting",
    "continue waiting",
    "stay waiting",
    "pause",
    "defer",
    "hold off",
    "attendre",
    "attend",
    "attends",
    "attendons",
    "patiente",
    "patienter",
    "mettre en pause",
    "rester en attente",
    "laisser en attente",
    "mettre en attente",
    "reporter ce",
    "reporter le",
    "reporter la",
    "reporter l'",
    "reporter cette",
    "reporter les",
    "faut-il reporter",
    "dois-je reporter",
    "devons-nous reporter",
    "souhaitez-vous reporter",
    "voulez-vous reporter",
    "puis-je reporter",
    "on reporte",
    "je reporte",
];

const WAIT_STATUS_PHRASES: &[&str] = &["en attente", "waiting", "wait", "paused", "deferred"];

const PREREQUISITE_ALTERNATIVE_PHRASES: &[&str] = &[
    "proceed anyway",
    "proceed without",
    "continue without",
    "start without",
    "work without",
    "widen",
    "same pr",
    "this pr",
    "deliver it",
    "implement it",
    "include it",
    "continuer sans",
    "avancer sans",
    "démarrer sans",
    "demarrer sans",
    "élargir",
    "elargir",
    "même pr",
    "meme pr",
    "cette pr",
    "l'inclure",
    "l'implémenter",
    "l'implementer",
    "le livrer",
    "la livrer",
    "l'intégrer",
    "l'integrer",
];

const DELIVER_BLOCKER_VERBS: &[&str] = &[
    "deliver",
    "implement",
    "include",
    "livrer",
    "implémenter",
    "implementer",
    "inclure",
];

pub(in crate::run) fn is_prerequisite_wait_question(question: &str, blockers: &[String]) -> bool {
    if blockers.is_empty() {
        return false;
    }
    let lower = normalize(question);
    if !mentions_blocker(question, &lower, blockers) {
        return false;
    }
    let segments = split_segments(question);
    if segments.is_empty() {
        return false;
    }
    let mut saw_wait = false;
    for segment in segments {
        if is_question_or_request(segment) {
            if !is_pure_wait_request(segment, blockers) {
                return false;
            }
            saw_wait = true;
        } else {
            let cleaned = strip_background_clauses(&normalize(segment), blockers);
            let has_wait = has_wait_action(&cleaned) || has_wait_status(&cleaned);
            let has_blocker = mentions_blocker(&cleaned, &cleaned, blockers);
            if !has_wait && !has_blocker {
                return false;
            }
            saw_wait |= has_wait;
        }
    }
    saw_wait
}

fn normalize(text: &str) -> String {
    text.to_lowercase().replace(['’', '‘', 'ʼ'], "'")
}

fn has_phrase(haystack: &str, phrase: &str) -> bool {
    haystack.match_indices(phrase).any(|(start, matched)| {
        let before = haystack[..start].chars().next_back();
        let after = haystack[start + matched.len()..].chars().next();
        before.is_none_or(|ch| !ch.is_alphanumeric())
            && after.is_none_or(|ch| !ch.is_alphanumeric())
    })
}

fn mentions_blocker(raw: &str, lower: &str, blockers: &[String]) -> bool {
    blockers.iter().any(|blocker| {
        mentions_ticket_key(raw, blocker)
            || blocker
                .rsplit_once('#')
                .is_some_and(|(_, number)| mentions_ticket_key(raw, &format!("#{number}")))
    }) || BLOCKER_TERMS.iter().any(|term| has_phrase(lower, term))
}

fn split_segments(text: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        let next_byte = idx + ch.len_utf8();
        let is_boundary = match ch {
            '\n' | '\r' | '?' | '¿' | '？' | '!' | ';' => true,
            '.' | ':' => chars.peek().is_none_or(|(_, next)| next.is_whitespace()),
            '—' | '–' => {
                text[..idx].ends_with(char::is_whitespace)
                    && chars.peek().is_some_and(|(_, next)| next.is_whitespace())
            }
            _ => false,
        };
        if is_boundary {
            let end = if matches!(ch, '?' | '¿' | '？' | '!' | '.') {
                next_byte
            } else {
                idx
            };
            let segment = text[start..end].trim();
            if !segment.is_empty() {
                segments.push(segment);
            }
            start = next_byte;
        }
    }
    let tail = text[start..].trim();
    if !tail.is_empty() {
        segments.push(tail);
    }
    segments
}

fn is_question_or_request(segment: &str) -> bool {
    let trimmed = segment.trim_end();
    if trimmed.ends_with(['?', '¿', '？']) {
        return true;
    }
    let lower = normalize(trimmed);
    REQUEST_PHRASES
        .iter()
        .any(|phrase| has_phrase(&lower, phrase))
}

fn is_pure_wait_request(segment: &str, blockers: &[String]) -> bool {
    let trimmed = normalize(
        segment
            .trim()
            .trim_end_matches(['?', '¿', '？', '.', '!'])
            .trim(),
    );
    if trimmed.is_empty() {
        return false;
    }
    let core = strip_background_clauses(&trimmed, blockers);
    let branches = split_coordinated_branches(&core);
    if branches.is_empty() {
        return false;
    }
    let mut saw_decision_action = false;
    for (index, branch) in branches.iter().enumerate() {
        let cleaned = strip_background_clauses(branch, blockers);
        if has_wait_action(&cleaned) || is_prerequisite_alternative(&cleaned, blockers) {
            saw_decision_action = true;
            continue;
        }
        if index > 0 && is_blocker_only_fragment(&cleaned, blockers) {
            continue;
        }
        return false;
    }
    saw_decision_action
}

fn strip_background_clauses(normalized_segment: &str, blockers: &[String]) -> String {
    let mut current = normalized_segment.trim().to_owned();
    while let Some((left, right)) = current.split_once(',') {
        let left_t = left.trim();
        let right_t = right.trim();
        if right_t.is_empty() || starts_with_coordinator(right_t) {
            break;
        }
        if is_background_preamble(left_t, blockers) {
            current = right_t.to_owned();
            continue;
        }
        if let Some((mid, tail)) = right_t.split_once(',')
            && SUBORDINATING_PREFIXES
                .iter()
                .any(|prefix| mid.trim().starts_with(prefix))
            && !tail.trim().is_empty()
        {
            current = format!("{left_t} {}", tail.trim());
            continue;
        }
        break;
    }
    if let Some(pos) = TRAILING_SUBORDINATORS
        .iter()
        .filter_map(|marker| current.find(marker))
        .filter(|pos| !current[*pos..].contains(','))
        .min()
    {
        let prefix = current[..pos].trim();
        if !prefix.is_empty() {
            return prefix.to_owned();
        }
    }
    current
}

fn is_background_preamble(lower: &str, blockers: &[String]) -> bool {
    if SUBORDINATING_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return true;
    }
    let is_interrogative = INTERROGATIVE_OR_ACTION_STARTERS
        .iter()
        .any(|starter| lower.starts_with(starter));
    !is_interrogative && (mentions_blocker(lower, lower, blockers) || has_wait_status(lower))
}

fn starts_with_coordinator(lower: &str) -> bool {
    ["or ", "ou ", "and ", "et "]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

fn split_coordinated_branches(lower: &str) -> Vec<&str> {
    let mut branches = Vec::new();
    let mut start = 0;
    let mut idx = 0;
    while idx < lower.len() {
        let rest = &lower[idx..];
        let matched = [
            ", or ", " or ", ", ou ", " ou ", ", and ", " and ", ", et ", " et ",
        ]
        .iter()
        .find(|sep| rest.starts_with(**sep));
        if let Some(sep) = matched {
            let piece = lower[start..idx].trim();
            if !piece.is_empty() {
                branches.push(piece);
            }
            idx += sep.len();
            start = idx;
            continue;
        }
        idx += rest.chars().next().map_or(1, char::len_utf8);
    }
    let tail = lower[start..].trim();
    if !tail.is_empty() {
        branches.push(tail);
    }
    branches
}

fn has_wait_action(lower: &str) -> bool {
    WAIT_ACTION_PHRASES
        .iter()
        .any(|phrase| has_phrase(lower, phrase))
        || lower
            .split_whitespace()
            .last()
            .is_some_and(|word| word == "wait")
}

fn has_wait_status(lower: &str) -> bool {
    WAIT_STATUS_PHRASES
        .iter()
        .any(|phrase| has_phrase(lower, phrase))
}

fn is_prerequisite_alternative(lower: &str, blockers: &[String]) -> bool {
    if PREREQUISITE_ALTERNATIVE_PHRASES
        .iter()
        .any(|phrase| has_phrase(lower, phrase))
    {
        return true;
    }
    if DELIVER_BLOCKER_VERBS
        .iter()
        .any(|verb| has_phrase(lower, verb))
        && mentions_blocker(lower, lower, blockers)
    {
        return true;
    }
    let stripped = [
        "should i ",
        "should we ",
        "do i ",
        "can i ",
        "i ",
        "dois-je ",
        "faut-il ",
        "puis-je ",
        "on ",
    ]
    .iter()
    .fold(lower.trim(), |acc, prefix| {
        acc.strip_prefix(prefix).unwrap_or(acc)
    })
    .trim();
    matches!(
        stripped,
        "proceed"
            | "proceed now"
            | "proceed here"
            | "continue"
            | "continue now"
            | "continuer"
            | "continuer quand même"
            | "continuer quand meme"
            | "avancer"
            | "avancer quand même"
            | "avancer quand meme"
    )
}

fn is_blocker_only_fragment(lower: &str, blockers: &[String]) -> bool {
    mentions_blocker(lower, lower, blockers) && lower.split_whitespace().count() <= 4
}
