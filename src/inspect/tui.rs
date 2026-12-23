use std::{
    io::{self, Write},
    path::PathBuf,
    process::{Child, Command, ExitCode, Stdio},
    time::Duration,
};

use clap::{Args, ValueEnum};
use crossterm::event::{self, Event};
use ratatui::{
    Frame, Terminal,
    backend::TestBackend,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Cell, Paragraph, Row, Table, TableState, Wrap},
};

use super::{Snapshot, StateArgs, action_context::Target, pipeline::PipelineRow, terminal_text};
use agent_supervisor_domain::{EventId, RepositoryId};
use agent_supervisor_process::herdr::AgentSnapshot;
use agent_supervisor_runtime::{plan::PlanPolicy, run::dispatch::SystemDispatchCommand};
use agent_supervisor_store::store::StateStore;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(super) enum View {
    Attention,
    Observations,
    All,
    Queue,
    Log,
    Webhooks,
}

impl View {
    pub(super) fn rows(self, snapshot: &Snapshot) -> Vec<&PipelineRow> {
        let mut rows: Vec<_> = snapshot
            .pipeline
            .iter()
            .filter(|row| match self {
                Self::Attention => !row.observation && (!row.webhook || row.status == "ERROR"),
                Self::Observations => row.observation,
                Self::Webhooks => row.webhook,
                Self::All => true,
                Self::Queue | Self::Log => false,
            })
            .collect();
        if self == Self::Attention {
            rows.sort_by_key(|row| row.candidate_id.is_none());
        }
        rows
    }
    pub(super) fn target(self, snapshot: &Snapshot, selected: usize) -> Target {
        if self == Self::Queue {
            return snapshot
                .planned
                .items
                .get(selected)
                .map_or_else(Target::default, |item| {
                    let decision = snapshot
                        .decisions
                        .iter()
                        .find(|row| row.id == item.candidate.id)
                        .map(|row| row.id.clone());
                    Target::from_item(item, decision)
                });
        }
        let Some(row) = self.rows(snapshot).get(selected).copied() else {
            return Target::default();
        };
        let mut target = row
            .candidate_id
            .as_ref()
            .and_then(|id| {
                snapshot
                    .planned
                    .items
                    .iter()
                    .find(|item| &item.candidate.id == id)
            })
            .map_or_else(Target::default, |item| {
                Target::from_item(item, row.decision_id.clone())
            });
        target.decision_id.clone_from(&row.decision_id);
        target.detail = Some(row.detail.clone());
        target.terminal_id = row.terminal_id.clone().or_else(|| {
            snapshot
                .decisions
                .iter()
                .find(|decision| Some(&decision.id) == row.decision_id.as_ref())
                .and_then(|decision| {
                    decision.event_ids.iter().find_map(|event| {
                        if let EventId::Herdr { terminal_id, .. } = event {
                            Some(terminal_id.to_string())
                        } else {
                            None
                        }
                    })
                })
        });
        if target.repository.is_none() {
            let repositories = snapshot
                .decisions
                .iter()
                .find(|decision| Some(&decision.id) == target.decision_id.as_ref())
                .into_iter()
                .flat_map(|decision| &decision.sources)
                .filter_map(|source| source.repository.as_ref())
                .collect::<std::collections::BTreeSet<_>>();
            if let Some(repository) = repositories.first().filter(|_| repositories.len() == 1) {
                target.repository = RepositoryId::parse(repository.as_str()).ok();
            }
        }
        if target.repository.is_none() {
            target.repository = snapshot
                .agents
                .iter()
                .find(|agent| Some(agent.terminal_id().as_str()) == target.terminal_id.as_deref())
                .and_then(AgentSnapshot::issue_key)
                .and_then(|key| key.as_str().rsplit_once('#'))
                .and_then(|(repo, _)| RepositoryId::parse(repo).ok());
        }
        target
    }

    pub(super) fn len(self, snapshot: &Snapshot) -> usize {
        if self == Self::Queue {
            snapshot.planned.items.len()
        } else {
            self.rows(snapshot).len()
        }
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
                let snapshot = Snapshot::read_at(&store, args.state.at.as_deref())
                    .map_err(io::Error::other)?;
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
    let mut interaction = super::interaction::Interaction::new(args.view);
    let commands = SystemDispatchCommand {
        timeout: Duration::from_secs(15),
    };
    loop {
        interaction.poll_child()?;
        let mut snapshot = Snapshot::read_at(store, args.state.at.as_deref());
        match &mut snapshot {
            Ok(snapshot) => {
                match super::action_context::sources(args) {
                    Ok(sources) => snapshot.operator_policy = sources.planning,
                    Err(error) => {
                        snapshot.operator_policy = PlanPolicy::default();
                        interaction.message = format!("Controls disabled: {error}");
                    }
                }
                interaction.refresh(snapshot);
                terminal.draw(|frame| interaction.render(frame, snapshot))?;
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
        if let Event::Key(key) = event::read()?
            && interaction.key(key, snapshot.as_ref().ok(), store, args, &commands)
        {
            return Ok(());
        }
    }
}

pub(super) fn force_pass(
    store: &StateStore,
    args: &TopArgs,
    work: Option<&str>,
) -> io::Result<Child> {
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
    if let Some(work) = work {
        command.arg("--only-work").arg(work);
    }
    command.spawn()
}

pub(super) fn render(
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
        Constraint::Length(super::header::height(snapshot)),
        Constraint::Length(2),
        Constraint::Min(0),
        Constraint::Length(3),
    ])
    .areas(area);
    super::header::render(frame, header, snapshot, message);
    render_tabs(frame, tabs, snapshot, view);
    match view {
        View::Queue => render_queue(frame, content, snapshot, selected, scroll),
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
    let target = view.target(snapshot, selected);
    let controls = if target.saved_writable(snapshot) {
        "p pause/resume | P priority | n start once | i ignore | r relaunch | f force pass"
    } else {
        "DISABLED: observe / unresolved · p pause/resume | P priority | n start | i ignore | r relaunch | f force"
    };
    frame.render_widget(Paragraph::new(format!("j/k select | PgUp/PgDn scroll | Enter join | ? explain | a arbitrate | q quit\n{controls}")), footer);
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
            "WATCHING" | "PENDING" | "DEFERRED" | "OVERLAP" | "ADVISORY" => Color::Yellow,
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
    selected: usize,
    scroll: u16,
) {
    let queue_text = if snapshot
        .status
        .get("planning_inputs_available")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        snapshot
            .planned
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                format!(
                    "{}{}. {} · {:?} · {:?}\n   {}",
                    if index == selected { "› " } else { "  " },
                    index + 1,
                    terminal_text(&item.candidate.work_id),
                    item.candidate.kind,
                    item.candidate.priority,
                    terminal_text(&item.explanation)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        "Planning inputs unavailable; run a successful pass to capture them.".to_owned()
    };
    frame.render_widget(
        Paragraph::new(queue_text)
            .scroll((
                scroll.max(
                    u16::try_from(selected.saturating_mul(2))
                        .unwrap_or(u16::MAX)
                        .saturating_sub(area.height.saturating_sub(4)),
                ),
                0,
            ))
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title("Queue by priority")),
        area,
    );
}
