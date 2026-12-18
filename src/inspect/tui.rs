use std::{
    io::{self, Write},
    path::PathBuf,
    process::{Child, Command, ExitCode, Stdio},
    time::Duration,
};

use clap::{Args, ValueEnum};
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::{
    Frame, Terminal,
    backend::TestBackend,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Cell, Paragraph, Row, Table, TableState, Wrap},
};

use super::{Snapshot, StateArgs, pipeline::PipelineRow, terminal_text};
use crate::{
    digest::now_utc_timestamp,
    store::{DecisionId, StateStore},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum View {
    Attention,
    Observations,
    All,
    Queue,
    Log,
    Webhooks,
}

impl View {
    fn rows(self, snapshot: &Snapshot) -> Vec<&PipelineRow> {
        snapshot
            .pipeline
            .iter()
            .filter(|row| match self {
                Self::Attention => !row.observation && (!row.webhook || row.status == "ERROR"),
                Self::Observations => row.observation,
                Self::Webhooks => row.webhook,
                Self::All => true,
                Self::Queue | Self::Log => false,
            })
            .collect()
    }
}

#[derive(Debug, Clone, Args)]
pub struct TopArgs {
    #[command(flatten)]
    pub state: StateArgs,
    #[arg(
        long,
        help = "Render one frame as text without terminal setup or controls"
    )]
    pub snapshot: bool,
    #[arg(long, value_enum, default_value_t = View::Attention)]
    view: View,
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
                    Terminal::new(TestBackend::new(132, 38)).map_err(io::Error::other)?;
                terminal
                    .draw(|frame| render(frame, &snapshot, args.view, 0, 0, "Read-only snapshot"))
                    .map_err(io::Error::other)?;
                let buffer = terminal.backend().buffer();
                let mut output = String::new();
                for y in 0..38 {
                    let mut line = String::new();
                    for x in 0..132 {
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
    let mut view = args.view;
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
                selected = selected.min(view.rows(snapshot).len().saturating_sub(1));
                terminal.draw(|frame| {
                    render(frame, snapshot, view, selected, queue_scroll, &message);
                })?;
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
        let next_view = if let KeyCode::Char(character) = key.code {
            match character {
                '1' => Some(View::Attention),
                '2' => Some(View::Observations),
                '3' => Some(View::All),
                '4' => Some(View::Queue),
                '5' => Some(View::Log),
                '6' => Some(View::Webhooks),
                _ => None,
            }
        } else {
            None
        };
        if let Some(next) = next_view {
            view = next;
            selected = 0;
            queue_scroll = 0;
            continue;
        }
        if matches!(key.code, KeyCode::Down | KeyCode::Char('j')) {
            queue_scroll = 0;
            selected = selected.saturating_add(1);
        }
        if matches!(key.code, KeyCode::Up | KeyCode::Char('k')) {
            queue_scroll = 0;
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
                .and_then(|snapshot| view.rows(snapshot).get(selected).copied())
                .and_then(|row| row.decision_id.as_deref());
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
    view: View,
    selected: usize,
    scroll: u16,
    message: &str,
) {
    let area = ratatui::layout::Rect {
        width: frame.area().width.min(132),
        ..frame.area()
    };
    let [header, tabs, content, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(2),
        Constraint::Min(0),
        Constraint::Length(2),
    ])
    .areas(area);
    let count = |status: &str| {
        snapshot
            .decisions
            .iter()
            .filter(|decision| decision.status == status)
            .count()
    };
    let watching = snapshot
        .pipeline
        .iter()
        .filter(|row| row.status == "WATCHING")
        .count();
    let cyan = Style::default().fg(Color::Cyan);
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled(
                    " AGENT SUPERVISOR  /  Pipeline",
                    cyan.add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!(
                    "   {}   paused={}   last pass={}",
                    snapshot
                        .status
                        .get("mode")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown"),
                    snapshot
                        .status
                        .get("paused")
                        .unwrap_or(&serde_json::Value::Null),
                    snapshot
                        .status
                        .get("last_pass")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown")
                )),
            ]),
            Line::from(format!(
                " Watching {watching}    Pending {}    Sent {}    Claimed {}    Expired {}    Handled {}",
                count("pending"),
                count("sent"),
                count("claimed"),
                count("expired"),
                count("handled")
            )),
            Line::from(format!(" {}", terminal_text(message))),
        ]),
        header,
    );
    render_tabs(frame, tabs, snapshot, view);
    match view {
        View::Queue => render_queue(frame, content, snapshot, scroll),
        View::Log => frame.render_widget(
            Paragraph::new(
                snapshot
                    .events
                    .iter()
                    .map(|event| terminal_text(event))
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .scroll((scroll, 0))
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title("Live event stream")),
            content,
        ),
        View::Attention | View::Observations | View::All | View::Webhooks => {
            render_pipeline(frame, content, &view.rows(snapshot), selected, scroll);
        }
    }
    frame.render_widget(Paragraph::new("j/k select | PgUp/PgDn scroll | p pause/resume | r relaunch selected | i ignore selected | f force pass | q quit\nControls are mode-scoped. Force respects pause, leases, debounce, quotas and budget."), footer);
}

fn render_tabs(
    frame: &mut Frame<'_>,
    tabs: ratatui::layout::Rect,
    snapshot: &Snapshot,
    view: View,
) {
    let attention = View::Attention.rows(snapshot).len();
    let observed = View::Observations.rows(snapshot).len();
    let cyan = Style::default().fg(Color::Cyan);
    let mut tab_spans = Vec::new();
    for (tab, label) in [
        (View::Attention, format!("1 Attention ({attention})")),
        (View::Observations, format!("2 Observations ({observed})")),
        (View::All, "3 All".to_owned()),
        (View::Queue, "4 Queue".to_owned()),
        (View::Log, "5 Log".to_owned()),
        (View::Webhooks, "6 Webhooks".to_owned()),
    ] {
        tab_spans.push(Span::raw("  "));
        tab_spans.push(Span::styled(
            label,
            if view == tab {
                cyan.add_modifier(Modifier::REVERSED)
            } else {
                Style::default()
            },
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(tab_spans)), tabs);
}

fn render_pipeline(
    frame: &mut Frame<'_>,
    area: ratatui::layout::Rect,
    rows: &[&PipelineRow],
    selected: usize,
    scroll: u16,
) {
    let table_height = u16::try_from(rows.len().saturating_mul(3).saturating_add(4))
        .unwrap_or(u16::MAX)
        .min(area.height.saturating_sub(13))
        .max(4);
    let [table_area, detail_area] =
        Layout::vertical([Constraint::Length(table_height), Constraint::Min(0)]).areas(area);
    let cyan = Style::default().fg(Color::Cyan);
    let items = rows.iter().map(|row| {
        let status_color = match row.status.as_str() {
            "EXPIRED" | "ERROR" => Color::Red,
            "WATCHING" | "PENDING" | "DEFERRED" => Color::Yellow,
            "SENT" | "CLAIMED" | "HANDLED" => Color::Green,
            _ => Color::Gray,
        };
        Row::new([
            Cell::from(vec![
                Line::styled(
                    terminal_text(&row.title),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Line::styled(terminal_text(&row.origin), Style::default().fg(Color::Gray)),
            ]),
            Cell::from(Line::styled(
                terminal_text(&row.status),
                Style::default().fg(status_color),
            )),
            Cell::from(terminal_text(&row.delivery)),
        ])
        .height(2)
        .bottom_margin(1)
    });
    let table = Table::new(
        items,
        [
            Constraint::Percentage(48),
            Constraint::Percentage(22),
            Constraint::Percentage(30),
        ],
    )
    .header(
        Row::new(["SOURCE / WORK ITEM", "→ SUPERVISOR", "→ BOT / DESTINATION"])
            .style(cyan.add_modifier(Modifier::BOLD))
            .bottom_margin(1),
    )
    .block(Block::bordered().title(" Pipeline "))
    .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED))
    .highlight_symbol("› ");
    let mut selection = TableState::default().with_selected((!rows.is_empty()).then_some(selected));
    frame.render_stateful_widget(table, table_area, &mut selection);
    let detail = rows.get(selected).map_or_else(
        || "No matching events or decisions recorded.".to_owned(),
        |row| {
            let links = if row.links.is_empty() {
                "Unavailable".to_owned()
            } else {
                row.links
                    .iter()
                    .map(|link| terminal_text(link))
                    .collect::<Vec<_>>()
                    .join("\n              ")
            };
            format!(
                "Source        {}\nLink          {}\n\n{}\nDelivery      {}",
                terminal_text(&row.origin),
                links,
                row.detail
                    .lines()
                    .map(terminal_text)
                    .collect::<Vec<_>>()
                    .join("\n"),
                terminal_text(&row.delivery)
            )
        },
    );
    let title = rows.get(selected).map_or_else(
        || " Detail ".to_owned(),
        |row| format!(" Detail / {} ", terminal_text(&row.title)),
    );
    frame.render_widget(
        Paragraph::new(detail)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0))
            .block(Block::bordered().title(title)),
        detail_area,
    );
}

fn render_queue(
    frame: &mut Frame<'_>,
    area: ratatui::layout::Rect,
    snapshot: &Snapshot,
    scroll: u16,
) {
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
            .scroll((scroll, 0))
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title("Queue by priority")),
        area,
    );
}
