use std::{error::Error, fs};

use agent_supervisor_store::store::{RunMode, StateStore};
use clap::Parser;
use crossterm::event::KeyCode;

use super::super::{
    Snapshot,
    inspector::InspectorMode,
    interaction::Interaction,
    status_digest,
    timeline::ActivityFilter,
    tui::{RenderState, TopArgs, View, render_error_to_string, render_to_string},
};
use super::support::{NoopCommands, fixture_dir, press, temp_dir};

#[derive(Parser)]
struct TopCli {
    #[command(flatten)]
    args: TopArgs,
}

#[test]
fn wide_and_narrow_snapshots_render_cleanly_without_broken_borders() -> Result<(), Box<dyn Error>> {
    let store = StateStore::new(fixture_dir(), RunMode::Live);
    let snapshot = Snapshot::read_at(&store, Some("2026-12-01T10:12:30Z"))?;
    let state = RenderState::default();

    let wide = render_to_string(&snapshot, &state, 128, 34)?;
    let first_line = wide.lines().next().ok_or("status bar")?;
    assert!(first_line.contains("LIVE"), "{first_line}");
    assert!(first_line.contains("ACTIVE 0/3"), "{first_line}");
    assert!(first_line.contains("pass 10:12"), "{first_line}");
    assert!(first_line.contains("NEXT 01:30"), "{first_line}");
    assert!(!first_line.contains("ERR 0"), "{first_line}");
    assert!(!first_line.contains("INC 0"), "{first_line}");
    assert!(
        wide.lines()
            .any(|line| line.contains("Work │ Attention") && line.contains("Inspector │ [Detail]")),
        "expected side-by-side split rail on wide frame:\n{wide}"
    );
    assert!(wide.contains("Correlated timeline"), "{wide}");
    assert!(wide.contains("10:10:00"), "{wide}");
    assert!(!wide.contains("2026-12-01T10:10:00Z WEBHOOK"), "{wide}");

    let narrow = render_to_string(&snapshot, &state, 80, 24)?;
    let narrow_lines: Vec<&str> = narrow.lines().collect();
    assert_eq!(narrow_lines.len(), 24, "{narrow}");
    for line in &narrow_lines {
        assert!(
            line.chars().count() <= 80,
            "line exceeds 80 cols ({}): {line}",
            line.chars().count()
        );
    }
    let bar = narrow_lines.first().copied().unwrap_or_default();
    assert!(bar.contains("LIVE"), "{bar}");
    assert!(bar.contains("A:0/3"), "{bar}");
    assert!(bar.contains("N:01:30"), "{bar}");
    let rail_row = narrow_lines
        .iter()
        .position(|line| line.contains("Work │ Attention"))
        .ok_or("narrow rail header")?;
    let inspector_row = narrow_lines
        .iter()
        .position(|line| line.contains("Inspector │ [Detail]"))
        .ok_or("narrow inspector header")?;
    assert!(
        rail_row < inspector_row,
        "expected stacked layout:\n{narrow}"
    );
    Ok(())
}

fn render_interaction_frame(
    ui: &Interaction,
    snapshot: &Snapshot,
    width: u16,
    height: u16,
) -> Result<String, Box<dyn Error>> {
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))?;
    terminal.draw(|frame| ui.render(frame, snapshot))?;
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            if let Some(cell) = terminal.backend().buffer().cell((x, y)) {
                out.push_str(cell.symbol());
            }
        }
        out.push('\n');
    }
    Ok(out)
}

#[test]
fn interactive_rules_subtab_live_filter_and_activity_toggle_have_no_collisions()
-> Result<(), Box<dyn Error>> {
    let root = temp_dir("tui-test-interaction")?;
    fs::write(
        root.join("config.toml"),
        "version = 1\n[contexts.default.repositories.\"demo-org/agent-supervisor\"]\nforge = \"github\"\n[contexts.default.repositories.\"demo-org/dotfiles\"]\nforge = \"github\"\n",
    )?;
    let store = StateStore::new(fixture_dir(), RunMode::Live);
    let snapshot = Snapshot::read_at(&store, Some("2026-12-01T10:12:30Z"))?;
    let args = TopCli::try_parse_from([
        "top",
        "--config",
        root.join("config.toml").to_str().ok_or("path")?,
    ])?
    .args;

    let mut ui = Interaction::new(View::Attention);
    ui.refresh(&snapshot);
    let send = |ui: &mut Interaction, code: KeyCode| {
        ui.key(press(code), Some(&snapshot), &store, &args, &NoopCommands)
    };

    assert!(!send(&mut ui, KeyCode::Char('?')));
    assert_eq!(ui.inspector_mode, InspectorMode::Rules);
    let rules_frame = render_interaction_frame(&ui, &snapshot, 132, 34)?;
    assert!(rules_frame.contains("Work │ Attention"), "{rules_frame}");
    assert!(rules_frame.contains("[? Rules]"), "{rules_frame}");

    assert!(!send(&mut ui, KeyCode::Char('?')));
    assert_eq!(ui.inspector_mode, InspectorMode::Detail);

    assert!(!send(&mut ui, KeyCode::Char('/')));
    assert!(ui.filter_editing);
    for c in "dotfiles".chars() {
        assert!(!send(&mut ui, KeyCode::Char(c)));
    }
    assert!(!send(&mut ui, KeyCode::Char('q')));
    assert!(!send(&mut ui, KeyCode::Backspace));
    assert!(!send(&mut ui, KeyCode::Enter));
    assert!(!ui.filter_editing);
    assert_eq!(ui.filter, "dotfiles");
    assert_eq!(ui.view.len_filtered(&snapshot, &ui.filter), 1);

    assert!(!send(&mut ui, KeyCode::Esc));
    assert!(ui.filter.is_empty());

    assert!(!send(&mut ui, KeyCode::Char('t')));
    assert_eq!(ui.view, View::Log);
    assert_eq!(ui.activity_filter, ActivityFilter::All);
    assert!(!send(&mut ui, KeyCode::Char('c')));
    assert_eq!(ui.activity_filter, ActivityFilter::Urgent);
    assert!(!send(&mut ui, KeyCode::Tab));
    assert_eq!(ui.activity_filter, ActivityFilter::Webhooks);
    assert!(!send(&mut ui, KeyCode::Char('t')));
    assert_eq!(ui.view, View::Attention);

    assert!(send(&mut ui, KeyCode::Char('q')));
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn edge_states_render_clearly_in_top_and_status() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("tui-test-edge-states")?;
    let live_store = StateStore::new(&root, RunMode::Live);
    let empty_snapshot = Snapshot::read_at(&live_store, Some("2026-12-23T10:00:00Z"))?;

    let uninit_wide = render_to_string(&empty_snapshot, &RenderState::default(), 120, 30)?;
    assert!(uninit_wide.contains("UNINIT"), "{uninit_wide}");
    assert!(
        uninit_wide.contains("State is not initialized yet."),
        "{uninit_wide}"
    );
    let uninit_narrow = render_to_string(&empty_snapshot, &RenderState::default(), 80, 24)?;
    assert!(uninit_narrow.contains("UNINIT"), "{uninit_narrow}");

    let uninit_status = status_digest::render(&empty_snapshot);
    assert!(uninit_status.contains("UNINITIALIZED"), "{uninit_status}");
    assert!(
        uninit_status.contains("No recent events recorded."),
        "{uninit_status}"
    );

    agent_supervisor_runtime::control::set_paused(live_store.paths(), true)?;
    let paused_snapshot = Snapshot::read_at(&live_store, Some("2026-12-23T10:00:00Z"))?;
    let paused_frame = render_to_string(&paused_snapshot, &RenderState::default(), 120, 30)?;
    assert!(paused_frame.contains("PAUSED"), "{paused_frame}");
    let paused_status = status_digest::render(&paused_snapshot);
    assert!(paused_status.contains("PAUSED"), "{paused_status}");

    let dry_store = StateStore::new(&root, RunMode::DryRun);
    let dry_snapshot = Snapshot::read_at(&dry_store, Some("2026-12-23T10:00:00Z"))?;
    let dry_frame = render_to_string(&dry_snapshot, &RenderState::default(), 120, 30)?;
    assert!(dry_frame.contains("DRY-RUN"), "{dry_frame}");
    let dry_narrow = render_to_string(&dry_snapshot, &RenderState::default(), 80, 24)?;
    assert!(dry_narrow.contains("DRY"), "{dry_narrow}");
    let dry_status = status_digest::render(&dry_snapshot);
    assert!(dry_status.contains("DRY-RUN"), "{dry_status}");

    let err_wide = render_error_to_string("cannot read state.json", 120, 30)?;
    assert!(
        err_wide.contains("State unavailable: cannot read state.json"),
        "{err_wide}"
    );
    let err_narrow = render_error_to_string("cannot read state.json", 80, 24)?;
    assert!(err_narrow.contains("ERROR"), "{err_narrow}");
    assert!(err_narrow.contains("State unavailable"), "{err_narrow}");

    fs::remove_dir_all(root)?;
    Ok(())
}
