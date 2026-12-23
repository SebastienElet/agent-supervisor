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
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph, Wrap},
};

use super::{
    Snapshot, StateArgs,
    action_context::Target,
    activity,
    format::terminal_text,
    header::{self, WIDE_MIN_WIDTH},
    inspector::{self, InspectorMode},
    pipeline::PipelineRow,
    rail,
    timeline::ActivityFilter,
};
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
        if matches!(self, Self::Attention | Self::All) {
            rows.sort_by_key(|row| {
                (
                    rail::classify_row(row),
                    usize::from(row.candidate_id.is_none()),
                )
            });
        }
        rows
    }

    #[cfg(test)]
    pub(super) fn target(self, snapshot: &Snapshot, selected: usize) -> Target {
        self.target_filtered(snapshot, selected, "")
    }

    pub(super) fn target_filtered(
        self,
        snapshot: &Snapshot,
        selected: usize,
        filter: &str,
    ) -> Target {
        if self == Self::Queue {
            return rail::filtered_queue(snapshot, filter)
                .get(selected)
                .copied()
                .map_or_else(Target::default, |item| {
                    let decision = snapshot
                        .decisions
                        .iter()
                        .find(|row| row.id == item.candidate.id)
                        .map(|row| row.id.clone());
                    Target::from_item(item, decision)
                });
        }
        let Some(row) = rail::filtered_rows(snapshot, self, filter)
            .get(selected)
            .copied()
        else {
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

    pub(super) fn len_filtered(self, snapshot: &Snapshot, filter: &str) -> usize {
        if self == Self::Queue {
            rail::filtered_queue(snapshot, filter).len()
        } else {
            rail::filtered_rows(snapshot, self, filter).len()
        }
    }

    #[cfg(test)]
    pub(super) fn len(self, snapshot: &Snapshot) -> usize {
        self.len_filtered(snapshot, "")
    }
}

pub(super) struct RenderState<'a> {
    pub view: View,
    pub selected: usize,
    pub scroll: u16,
    pub message: &'a str,
    pub filter: &'a str,
    pub filter_editing: bool,
    pub inspector_mode: InspectorMode,
    pub overlay_text: Option<&'a str>,
    pub activity_filter: ActivityFilter,
}

impl Default for RenderState<'_> {
    fn default() -> Self {
        Self {
            view: View::Attention,
            selected: 0,
            scroll: 0,
            message: "",
            filter: "",
            filter_editing: false,
            inspector_mode: InspectorMode::Detail,
            overlay_text: None,
            activity_filter: ActivityFilter::All,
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
                let state = RenderState {
                    view: args.view,
                    message: "Read-only snapshot",
                    ..RenderState::default()
                };
                let output = render_to_string(&snapshot, &state, 132, 38)?;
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

pub(super) fn render_to_string(
    snapshot: &Snapshot,
    state: &RenderState<'_>,
    width: u16,
    height: u16,
) -> io::Result<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).map_err(io::Error::other)?;
    terminal
        .draw(|frame| render(frame, snapshot, state))
        .map_err(io::Error::other)?;
    Ok(buffer_to_string(terminal.backend().buffer(), width, height))
}

#[cfg(test)]
pub(super) fn render_error_to_string(error: &str, width: u16, height: u16) -> io::Result<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).map_err(io::Error::other)?;
    terminal
        .draw(|frame| render_error(frame, error))
        .map_err(io::Error::other)?;
    Ok(buffer_to_string(terminal.backend().buffer(), width, height))
}

fn buffer_to_string(buffer: &ratatui::buffer::Buffer, width: u16, height: u16) -> String {
    let mut output = String::new();
    for y in 0..height {
        let mut line = String::new();
        for x in 0..width {
            if let Some(cell) = buffer.cell((x, y)) {
                line.push_str(cell.symbol());
            }
        }
        output.push_str(line.trim_end());
        output.push('\n');
    }
    output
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
                terminal.draw(|frame| render_error(frame, error))?;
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

pub(super) fn render_error(frame: &mut Frame<'_>, error: &str) {
    let area = frame.area();
    let [bar, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(3)]).areas(area);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                " ERROR ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Red)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" State unavailable"),
        ]))
        .style(Style::default().bg(Color::DarkGray)),
        bar,
    );
    frame.render_widget(
        Paragraph::new(format!(
            "State unavailable: {}\n\nPress q to quit. The console retries every second.",
            terminal_text(error)
        ))
        .wrap(Wrap { trim: false })
        .block(Block::bordered().title(" Supervisor State Error ")),
        body,
    );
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

pub(super) fn render(frame: &mut Frame<'_>, snapshot: &Snapshot, state: &RenderState<'_>) {
    let area = frame.area();
    let [bar, content, footer] = Layout::vertical([
        Constraint::Length(header::height(snapshot)),
        Constraint::Min(6),
        Constraint::Length(2),
    ])
    .areas(area);

    header::render(frame, bar, snapshot);
    if state.view == View::Log {
        activity::render(
            frame,
            content,
            snapshot,
            state.scroll,
            state.activity_filter,
            state.filter,
        );
    } else {
        let [rail_area, inspector_area] = if area.width >= WIDE_MIN_WIDTH {
            Layout::horizontal([Constraint::Percentage(46), Constraint::Percentage(54)])
                .areas(content)
        } else {
            let rail_height = content
                .height
                .saturating_mul(42)
                .div_euclid(100)
                .clamp(5, 10);
            Layout::vertical([Constraint::Length(rail_height), Constraint::Min(6)]).areas(content)
        };
        rail::render(
            frame,
            rail_area,
            snapshot,
            state.view,
            state.selected,
            state.filter,
        );
        inspector::render(frame, inspector_area, snapshot, state);
    }
    render_footer(frame, footer, snapshot, state);
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, snapshot: &Snapshot, state: &RenderState<'_>) {
    let narrow = area.width < WIDE_MIN_WIDTH;
    let line1 = if state.filter_editing {
        Line::from(vec![
            Span::styled(
                format!("Filter: /{}_", terminal_text(state.filter)),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "  (Enter apply · Esc clear)",
                Style::default().fg(Color::Gray),
            ),
        ])
    } else if narrow {
        Line::raw("j/k sel | PgUp/Dn | Enter join | ? explain | a arb | / filt | t act | q quit")
    } else {
        Line::raw(
            "j/k select | PgUp/PgDn scroll | Enter join | ? explain | a arbitrate | / filter | t activity | 1-6 views | q quit",
        )
    };

    let target = state
        .view
        .target_filtered(snapshot, state.selected, state.filter);
    let writable = target.saved_writable(snapshot);
    let controls = match (writable, narrow) {
        (true, false) => {
            "p pause/resume | P priority | n start once | i ignore | r relaunch | f force pass"
        }
        (true, true) => "p pause | P prio | n start | i ign | r relaunch | f force",
        (false, false) => {
            "DISABLED: observe / unresolved · p pause/resume | P priority | n start | i ignore | r relaunch | f force"
        }
        (false, true) => "DISABLED: observe · p/P/n/i/r/f blocked",
    };

    let line2 = if !state.message.is_empty() && state.message != "Read-only snapshot" {
        Line::from(vec![
            Span::styled(
                terminal_text(state.message),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  │  "),
            Span::styled(
                controls,
                Style::default().fg(if writable { Color::Gray } else { Color::Yellow }),
            ),
        ])
    } else if !state.filter.trim().is_empty() && !state.filter_editing {
        Line::from(vec![
            Span::styled(
                format!("Filter: /{} (Esc clear)  │  ", terminal_text(state.filter)),
                Style::default().fg(Color::Cyan),
            ),
            Span::styled(
                controls,
                Style::default().fg(if writable { Color::Gray } else { Color::Yellow }),
            ),
        ])
    } else {
        Line::styled(
            controls,
            Style::default().fg(if writable { Color::Gray } else { Color::Yellow }),
        )
    };

    frame.render_widget(Paragraph::new(vec![line1, line2]), area);
}
