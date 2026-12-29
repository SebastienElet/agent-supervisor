use std::collections::BTreeSet;

use agent_supervisor_domain::{PartialErrorScope, Timestamp};

use super::{
    LinearConfig, LinearError, LinearPass, LinearTransport, MAX_ISSUE_PAGES, discovery, limits,
    parser,
};

fn finish_adapter_error(
    budget: limits::PassBudget,
    now: Timestamp,
    code: &str,
    message: &str,
) -> Result<LinearPass, LinearError> {
    budget.finish(
        now,
        Vec::new(),
        vec![parser::partial(PartialErrorScope::Adapter, code, message)?],
    )
}

enum CursorDecision {
    Done,
    Continue(String),
    Truncated(String),
}

fn next_cursor(
    page: usize,
    has_next_page: bool,
    end_cursor: Option<String>,
    seen_cursors: &mut BTreeSet<String>,
) -> CursorDecision {
    if !has_next_page {
        return CursorDecision::Done;
    }
    let Some(cursor) = end_cursor.filter(|value| !value.trim().is_empty()) else {
        return CursorDecision::Truncated(
            "Linear pagination omitted endCursor; previous tickets must be retained".to_owned(),
        );
    };
    if !seen_cursors.insert(cursor.clone()) {
        return CursorDecision::Truncated(
            "Linear pagination repeated endCursor; previous tickets must be retained".to_owned(),
        );
    }
    if page == MAX_ISSUE_PAGES {
        return CursorDecision::Truncated(format!(
            "Linear issues exceeded the {MAX_ISSUE_PAGES}-page collection cap; narrow the configured filter"
        ));
    }
    CursorDecision::Continue(cursor)
}

pub(super) fn collect_pages(
    config: &LinearConfig,
    now: Timestamp,
    transport: &impl LinearTransport,
) -> Result<LinearPass, LinearError> {
    let mut collection = discovery::Collection::new(config, &now, transport)?;
    let mut tickets = Vec::new();
    let mut ticket_errors = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut seen_cursors = BTreeSet::new();
    let mut after: Option<String> = None;

    for page in 1..=MAX_ISSUE_PAGES {
        let Some(raw) = collection.read(&config.request_page(after.as_deref()))? else {
            break;
        };
        let parsed = parser::parse_page(&raw, Some(&mut collection))?;
        if collection.budget.rate_limited() {
            break;
        }
        match parsed {
            parser::ParsedPage::AdapterError { code, message } => {
                return finish_adapter_error(collection.budget, now, code, &message);
            }
            parser::ParsedPage::Issues {
                node_ids,
                tickets: page_tickets,
                ticket_errors: page_errors,
                has_next_page,
                end_cursor,
            } => {
                let mut page_ids = BTreeSet::new();
                for id in node_ids {
                    if !page_ids.insert(id.clone()) {
                        return Err(LinearError(format!(
                            "duplicate Linear issue identifier `{id}`"
                        )));
                    }
                    if seen_ids.contains(&id) {
                        return finish_adapter_error(
                            collection.budget,
                            now,
                            "graphql_truncated",
                            "Linear pagination returned duplicate issue; previous tickets must be retained",
                        );
                    }
                }
                seen_ids.extend(page_ids);
                tickets.extend(
                    page_tickets
                        .into_iter()
                        .filter(|ticket| config.includes(ticket)),
                );
                ticket_errors.extend(page_errors);
                match next_cursor(page, has_next_page, end_cursor, &mut seen_cursors) {
                    CursorDecision::Done => break,
                    CursorDecision::Continue(cursor) => after = Some(cursor),
                    CursorDecision::Truncated(message) => {
                        return finish_adapter_error(
                            collection.budget,
                            now,
                            "graphql_truncated",
                            &message,
                        );
                    }
                }
            }
        }
    }
    collection.budget.finish(now, tickets, ticket_errors)
}
