use agent_supervisor_domain::{EventId, Tracker};
use agent_supervisor_planning::Candidate;
use agent_supervisor_store::store::DecisionRecord;

use crate::run::WakeupBatch;

pub(super) fn append_agent_instructions(
    prompt: &mut String,
    candidate: &Candidate,
    batch: &WakeupBatch,
    state_root: &std::path::Path,
) {
    use std::fmt::Write as _;
    let _ = write!(
        prompt,
        "\n\nIf a human decision is required to proceed, record the exact, single-line question (no secret or transcript) on stdin of `agent-supervisor events question --decision {} --state-dir PATH`. Use the supervisor state root {} for PATH. If the state is busy, retry recording the same question before stopping.",
        candidate.id,
        state_root.display(),
    );
    if batch
        .decisions
        .iter()
        .flat_map(DecisionRecord::event_ids)
        .any(|event| {
            matches!(
                event,
                EventId::Ticket {
                    tracker: Tracker::Linear,
                    ..
                } | EventId::TicketComment {
                    tracker: Tracker::Linear,
                    ..
                }
            )
        })
    {
        let _ = write!(
            prompt,
            "\n\nSkip locally excluded tickets. Move the ticket to In Review as soon as you publish its PR, including tickets reserved for post-merge validation. Verify every acceptance criterion and continue any remaining work. Move a fully implemented and verified ticket to Done without asking for confirmation only when it is not reserved for post-merge validation. Never cancel a ticket. Before each Linear status update attempt, run `agent-supervisor events reserve-linear-update --decision {} --state-dir PATH` against the same supervisor state root. Proceed only after a successful reservation. If the shared budget is unavailable, defer the status update.",
            candidate.id,
        );
    }
}
