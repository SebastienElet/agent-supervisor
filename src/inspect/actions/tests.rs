use super::*;
use agent_supervisor_domain::{RepositoryId, Timestamp};
use agent_supervisor_planning::{Candidate, CandidateKind, Priority, Readiness, Reason};
use agent_supervisor_store::store::{RunLockAcquisition, RunMode};
use serde_json::json;
use std::{cell::RefCell, error::Error, fs};

use harness::{Commands, Harness, dispatch, label_responses, update_plan};

#[test]
fn keys_are_distinct_and_ignore_release_and_control_chords() {
    let keys = [
        ('p', Action::Pause),
        ('P', Action::Priority),
        ('n', Action::Start),
        ('?', Action::Explain),
        ('a', Action::Arbitrate),
        ('A', Action::AnswerReview),
        ('i', Action::Ignore),
        ('r', Action::Relaunch),
        ('f', Action::Force),
    ];
    for (key, action) in keys {
        assert_eq!(
            Action::key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE)),
            Some(action)
        );
        assert_eq!(
            Action::key(KeyEvent::new_with_kind(
                KeyCode::Char(key),
                KeyModifiers::NONE,
                KeyEventKind::Release
            )),
            None
        );
        assert_eq!(
            Action::key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL)),
            None
        );
    }
    assert_eq!(
        Action::key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        Some(Action::Join)
    );
}

#[test]
fn pause_and_force_keep_their_behavior() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let commands = Commands::default();
    perform(Action::Pause, &h.store, &h.args, &h.target, &commands)?;
    assert!(control::is_paused(h.store.paths())?);
    perform(Action::Pause, &h.store, &h.args, &h.target, &commands)?;
    assert!(!control::is_paused(h.store.paths())?);
    assert!(matches!(
        perform(Action::Force, &h.store, &h.args, &h.target, &commands)?,
        Outcome::Pass(None)
    ));
    assert!(commands.calls.borrow().is_empty());
    Ok(())
}

#[test]
fn observe_execution_guards_block_every_mutation_even_with_a_stale_writable_frame()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    h.sources("observe")?;
    let commands = Commands::default();
    let before = fs::read(h.store.paths().database_file())?;
    for action in [
        Action::Pause,
        Action::Priority,
        Action::Start,
        Action::Ignore,
        Action::Relaunch,
        Action::AnswerReview,
        Action::Force,
    ] {
        let error = perform(action, &h.store, &h.args, &h.target, &commands)
            .err()
            .ok_or("mutation admitted")?;
        assert!(error.contains("DISABLED: observe"), "{error}");
    }
    assert!(write_priority(&h.args, &h.target, Priority::P0, &commands).is_err());
    assert!(submit_review_answer(&h.store, &h.args, &h.target, "Use label A").is_err());
    assert_eq!(before, fs::read(h.store.paths().database_file())?);
    assert!(!h.root.join("paused").exists());
    assert!(!h.root.join("ignored").exists());
    assert!(!h.root.join("relaunch").exists());
    assert!(!h.root.join("review-continue").exists());
    assert!(commands.calls.borrow().is_empty());
    Ok(())
}

#[test]
fn enter_focuses_the_exact_session_and_remains_available_on_observe() -> Result<(), Box<dyn Error>>
{
    let mut h = Harness::new()?;
    h.sources("observe")?;
    h.target.terminal_id = Some("terminal-work-bot".into());
    let commands = Commands::default();
    assert!(perform(Action::Join, &h.store, &h.args, &h.target, &commands).is_err());
    assert!(commands.calls.borrow().is_empty());
    h.observe_session()?;
    perform(Action::Join, &h.store, &h.args, &h.target, &commands)?;
    assert_eq!(
        *commands.calls.borrow(),
        vec![(
            "herdr".into(),
            vec!["agent".into(), "focus".into(), "w1:p1".into()]
        )]
    );
    h.target.terminal_id = None;
    assert!(perform(Action::Join, &h.store, &h.args, &h.target, &commands).is_err());
    assert_eq!(commands.calls.borrow().len(), 1);
    Ok(())
}

#[test]
fn explain_and_arbitration_include_winning_policy_and_never_clear_blockers()
-> Result<(), Box<dyn Error>> {
    let mut h = Harness::new()?;
    let commands = Commands::default();
    for reason in [Reason::NeedsTriage, Reason::Blocked] {
        let item = h.target.item.as_mut().ok_or("item")?;
        item.reason = reason;
        item.explanation = reason.as_str().into();
        for action in [Action::Explain, Action::Arbitrate] {
            let Outcome::Detail(text) = perform(action, &h.store, &h.args, &h.target, &commands)?
            else {
                return Err("detail".into());
            };
            assert!(text.contains(reason.as_str()));
            assert!(text.contains("Arbitration:"));
            assert!(
                text.contains("winning planning rule: planning.repositories[acme-corp/service]")
            );
            assert!(text.contains("n never overrides"));
        }
    }
    assert!(commands.calls.borrow().is_empty());
    Ok(())
}

#[test]
fn priority_writes_to_forge_and_preserves_nonpriority_labels_without_pausing()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let commands = Commands {
        responses: RefCell::new(label_responses().into()),
        ..Default::default()
    };
    write_priority(&h.args, &h.target, Priority::P0, &commands)?;
    let calls = commands.calls.borrow();
    let (_, args) = calls.last().ok_or("write")?;
    assert!(args.contains(&"PATCH".to_owned()));
    assert!(args.contains(&"repos/acme-corp/service/issues/1".to_owned()));
    assert!(args.contains(&"labels[]=bug".to_owned()));
    assert!(args.contains(&"labels[]=P0".to_owned()));
    assert!(!args.contains(&"labels[]=P3".to_owned()));
    assert!(!control::is_paused(h.store.paths())?);
    Ok(())
}

#[test]
fn incomplete_priority_metadata_and_unconfirmed_writes_fail_visibly() -> Result<(), Box<dyn Error>>
{
    let h = Harness::new()?;
    for response in [
        json!({}),
        json!({"errors":[{"message":"unavailable"}]}),
        json!({"data":{"repository":{"issueOrPullRequest":null}}}),
    ] {
        let commands = Commands {
            responses: RefCell::new(vec![response].into()),
            ..Default::default()
        };
        assert!(write_priority(&h.args, &h.target, Priority::P0, &commands).is_err());
        assert_eq!(commands.calls.borrow().len(), 1);
    }
    let mut responses = label_responses();
    responses.pop();
    responses.push(json!({}));
    let commands = Commands {
        responses: RefCell::new(responses.into()),
        ..Default::default()
    };
    let error = write_priority(&h.args, &h.target, Priority::P0, &commands)
        .err()
        .ok_or("accepted")?;
    assert!(error.contains("unconfirmed"));
    Ok(())
}

mod coverage;
mod harness;
mod interaction;
mod priority;
mod review_answer;
