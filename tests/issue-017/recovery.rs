use super::*;

#[test]
fn killed_staged_write_preserves_previous_state_and_replays_all_events()
-> Result<(), Box<dyn Error>> {
    assert_recovery("staged")
}

#[test]
fn killed_partial_write_is_discarded_without_losing_events() -> Result<(), Box<dyn Error>> {
    assert_recovery("truncated")
}

#[test]
fn killed_run_after_commit_keeps_pending_decisions_without_duplicates() -> Result<(), Box<dyn Error>>
{
    assert_recovery("committed")
}
