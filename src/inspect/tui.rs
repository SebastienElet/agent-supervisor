use std::{
    io::{self, Write},
    path::PathBuf,
    process::{Child, Command, ExitCode, Stdio},
    time::Duration,
};

use clap::Args;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::{
    Frame, Terminal,
    backend::TestBackend,
    layout::{Constraint, Layout},
    style::{Color, Style},
    widgets::{Block, List, ListItem, ListState, Paragraph, Wrap},
};

use super::{Snapshot, StateArgs, terminal_text};
use crate::{
    digest::now_utc_timestamp,
    store::{DecisionId, StateStore},
};

#[derive(Debug, Clone, Args)]
pub struct TopArgs {
    #[command(flatten)]
    pub state: StateArgs,
    #[arg(
        long,
        help = "Render one frame as text without terminal setup or controls"
    )]
    pub snapshot: bool,
    #[arg(
        long,
        value_name = "PATH",
        help = "Source configuration used by a forced pass"
    )]
    pub config: Option<PathBuf>,
    #[arg(
        long = "repo",
        value_name = "OWNER/NAME",
        help = "Personal repository used by a forced pass"
    )]
    pub repos: Vec<String>,
}

#[must_use]
pub fn run_top(args: &TopArgs) -> ExitCode {
    let result = args
        .state
        .store()
        .map_err(io::Error::other)
        .and_then(|store| {
            if args.snapshot {
                let snapshot = Snapshot::read(&store).map_err(io::Error::other)?;
                let mut terminal =
                    Terminal::new(TestBackend::new(160, 48)).map_err(io::Error::other)?;
                terminal
                    .draw(|frame| render(frame, &snapshot, 0, 0, "Read-only snapshot"))
                    .map_err(io::Error::other)?;
                let buffer = terminal.backend().buffer();
                let mut output = String::new();
                for y in 0..48 {
                    let mut line = String::new();
                    for x in 0..160 {
                        if let Some(cell) = buffer.cell((x, y)) {
                            line.push_str(cell.symbol());
                        }
                    }
                    output.push_str(line.trim_end());
                    output.push('\n');
                }
                io::stdout().lock().write_all(output.as_bytes())
            } else {
                ratatui::run(|terminal| interact(terminal, &store, args))
            }
        });
    if result.is_ok() {
        ExitCode::SUCCESS
    } else {
        let _ = writeln!(
            io::stderr().lock(),
            "top: cannot read state or operate terminal/control"
        );
        ExitCode::FAILURE
    }
}

fn interact(
    terminal: &mut ratatui::DefaultTerminal,
    store: &StateStore,
    args: &TopArgs,
) -> io::Result<()> {
    let mut selected = 0;
    let mut queue_scroll = 0_u16;
    let mut message = String::new();
    let mut child: Option<Child> = None;
    loop {
        if let Some(running) = child.as_mut()
            && let Some(status) = running.try_wait()?
        {
            message = format!("Forced pass finished: {status}");
            child = None;
        }
        let snapshot = Snapshot::read(store);
        match &snapshot {
            Ok(snapshot) => {
                selected = selected.min(snapshot.decisions.len().saturating_sub(1));
                terminal.draw(|frame| render(frame, snapshot, selected, queue_scroll, &message))?;
            }
            Err(error) => {
                terminal.draw(|frame| {
                    frame.render_widget(
                        Paragraph::new(format!(
                            "State unavailable: {error}\nq quit; state will be retried"
                        )),
                        frame.area(),
                    );
                })?;
            }
        }
        if !event::poll(Duration::from_secs(1))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if matches!(key.code, KeyCode::Char('q') | KeyCode::Esc) && child.is_none() {
            return Ok(());
        }
        if matches!(key.code, KeyCode::Down | KeyCode::Char('j')) {
            selected = selected.saturating_add(1);
        }
        if matches!(key.code, KeyCode::Up | KeyCode::Char('k')) {
            selected = selected.saturating_sub(1);
        }
        if key.code == KeyCode::PageDown {
            queue_scroll = queue_scroll.saturating_add(5);
        }
        if key.code == KeyCode::PageUp {
            queue_scroll = queue_scroll.saturating_sub(5);
        }
        if key.code == KeyCode::Char('f') && child.is_none() {
            child = Some(force_pass(store, args)?);
            "Forced pass started".clone_into(&mut message);
        } else if let KeyCode::Char(action) = key.code {
            let id = snapshot
                .as_ref()
                .ok()
                .and_then(|snapshot| snapshot.decisions.get(selected))
                .map(|row| row.id.as_str());
            if matches!(action, 'p' | 'i' | 'r') {
                message = control_action(action, store, id);
            }
        }
    }
}

fn force_pass(store: &StateStore, args: &TopArgs) -> io::Result<Child> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("run")
        .arg("--state-dir")
        .arg(store.paths().root())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if args.state.dry_run {
        command.arg("--dry-run");
    }
    if let Some(config) = &args.config {
        command.arg("--config").arg(config);
    }
    for repo in &args.repos {
        command.arg("--repo").arg(repo);
    }
    command.spawn()
}

fn control_action(action: char, store: &StateStore, id: Option<&str>) -> String {
    let result = if action == 'p' {
        crate::control::is_paused(store.paths())
            .and_then(|paused| crate::control::set_paused(store.paths(), !paused))
    } else if let Some(id) = id {
        DecisionId::parse(id).and_then(|id| {
            if action == 'i' {
                crate::control::ignore(store, &id)
            } else {
                let now =
                    now_utc_timestamp().map_err(|_| crate::store::StoreError::InvalidField {
                        field: "clock",
                        reason: "current time unavailable",
                    })?;
                crate::control::relaunch(store, &id, &now)
            }
        })
    } else {
        return "Select a decision first".to_owned();
    };
    if result.is_ok() {
        "Control saved; run honours leases and delivery guards"
    } else {
        "Control failed or request already exists"
    }
    .to_owned()
}

fn render(
    frame: &mut Frame<'_>,
    snapshot: &Snapshot,
    selected: usize,
    queue_scroll: u16,
    message: &str,
) {
    let [header, events, decisions, queue, footer] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Percentage(20),
        Constraint::Percentage(40),
        Constraint::Percentage(40),
        Constraint::Length(2),
    ])
    .areas(frame.area());
    frame.render_widget(
        Paragraph::new(format!(
            "agent-supervisor | mode={} paused={} last pass={}\n{}",
            snapshot
                .status
                .get("mode")
                .unwrap_or(&serde_json::Value::Null),
            snapshot
                .status
                .get("paused")
                .unwrap_or(&serde_json::Value::Null),
            snapshot
                .status
                .get("last_pass")
                .unwrap_or(&serde_json::Value::Null),
            terminal_text(message)
        )),
        header,
    );
    frame.render_widget(
        List::new(
            snapshot
                .events
                .iter()
                .take(100)
                .map(|event| ListItem::new(terminal_text(event))),
        )
        .block(Block::bordered().title("Live event stream (newest first)")),
        events,
    );
    let items = snapshot.decisions.iter().map(|row| {
        let links = row
            .sources
            .iter()
            .map(|source| source.url.as_deref().unwrap_or(&source.reference))
            .collect::<Vec<_>>()
            .join(" ");
        ListItem::new(format!(
            "{} [{}] {}\n  {}\n  {}",
            terminal_text(&row.id),
            row.status,
            terminal_text(&row.kind),
            terminal_text(&row.reason),
            terminal_text(&links)
        ))
    });
    let mut selection = ListState::default().with_selected(Some(selected));
    frame.render_stateful_widget(
        List::new(items)
            .highlight_style(Style::default().fg(Color::Cyan))
            .highlight_symbol("> ")
            .block(Block::bordered().title("Decision history | j/k select | reasons and links")),
        decisions,
        &mut selection,
    );
    let queue_text = snapshot
        .queue
        .iter()
        .take(100)
        .map(|row| {
            format!(
                "{}. {} — {}\n   {} | {}",
                row.order,
                terminal_text(&row.source.reference),
                terminal_text(&row.title),
                terminal_text(&row.priority_reason),
                terminal_text(&row.waiting_for)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    frame.render_widget(
        Paragraph::new(queue_text)
            .scroll((queue_scroll, 0))
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title("Queue by priority | PgUp/PgDn scroll")),
        queue,
    );
    frame.render_widget(Paragraph::new("p pause/resume | r relaunch selected | i ignore selected | f force pass | q quit\nControls are mode-scoped. Force respects pause, leases, debounce, quotas and budget."), footer);
}
