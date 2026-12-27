use std::fmt::Write as _;

use agent_supervisor_domain::{EventId, Tracker};
use agent_supervisor_planning::{Candidate, CandidateKind};
use agent_supervisor_store::store::DecisionRecord;

use crate::run::WakeupBatch;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TicketTracker {
    Linear,
    IssueTracker,
}

fn ticket_tracker(candidate: &Candidate, batch: &WakeupBatch) -> Option<TicketTracker> {
    match candidate.kind {
        CandidateKind::Review | CandidateKind::CiFix | CandidateKind::Cleanup => return None,
        CandidateKind::Issue | CandidateKind::LinearIssue | CandidateKind::Resume => {}
    }
    let mut found_issue_tracker = false;
    for event in batch.decisions.iter().flat_map(DecisionRecord::event_ids) {
        match event {
            EventId::Ticket { tracker, .. } | EventId::TicketComment { tracker, .. } => {
                match tracker {
                    Tracker::Linear => return Some(TicketTracker::Linear),
                    Tracker::GithubIssues | Tracker::GitlabIssues => found_issue_tracker = true,
                }
            }
            EventId::PullRequestHead { .. }
            | EventId::CiRun { .. }
            | EventId::Review { .. }
            | EventId::Comment { .. }
            | EventId::Task { .. }
            | EventId::Herdr { .. } => {}
        }
    }
    if found_issue_tracker {
        return Some(TicketTracker::IssueTracker);
    }
    match candidate.kind {
        CandidateKind::LinearIssue => Some(TicketTracker::Linear),
        CandidateKind::Issue => Some(TicketTracker::IssueTracker),
        CandidateKind::Review
        | CandidateKind::CiFix
        | CandidateKind::Resume
        | CandidateKind::Cleanup => None,
    }
}

fn write_superseded_ticket_rule(prompt: &mut String, close_action: &str) {
    let _ = write!(
        prompt,
        "When a later active ADR or operator-approved merged PR contradicts the ticket, the more recent accepted written decision takes precedence: do not implement anything contrary to it, add a factual comment stating that the ticket is superseded (citing the superseding ADR or PR and the obsolete acceptance criteria), and {close_action} without asking a human question. For conflicts with prior decisions, ask a human question only if two accepted decisions contradict each other without a clear order or if you propose reversing an active ADR.",
    );
}

pub(super) fn append_agent_instructions(
    prompt: &mut String,
    candidate: &Candidate,
    batch: &WakeupBatch,
    state_root: &std::path::Path,
) {
    let _ = write!(
        prompt,
        "\n\nIf a human decision is required to proceed, record the exact, single-line question (no secret or transcript) on stdin of `agent-supervisor events question --decision {} --state-dir PATH`. Use the supervisor state root {} for PATH. If the state is busy, retry recording the same question before stopping.",
        candidate.id,
        state_root.display(),
    );
    match ticket_tracker(candidate, batch) {
        Some(TicketTracker::Linear) => {
            prompt.push_str(
                "\n\nSkip locally excluded tickets. Move the ticket to In Review as soon as you publish its PR, including tickets reserved for post-merge validation. Verify every acceptance criterion and continue any remaining work. Move a fully implemented and verified ticket to Done without asking for confirmation only when it is not reserved for post-merge validation. ",
            );
            write_superseded_ticket_rule(prompt, "move the ticket to Done");
            let _ = write!(
                prompt,
                " Never cancel a ticket. Before each Linear status update attempt, run `agent-supervisor events reserve-linear-update --decision {} --state-dir PATH` against the same supervisor state root. Proceed only after a successful reservation. If the shared budget is unavailable, defer the status update.",
                candidate.id,
            );
        }
        Some(TicketTracker::IssueTracker) => {
            prompt.push_str("\n\n");
            write_superseded_ticket_rule(prompt, "close the issue as completed");
        }
        None => {}
    }
}
