mod view;

use std::{
    io::{self, Write},
    path::PathBuf,
    process::{Child, Command, ExitCode, Stdio},
    time::Duration,
};

use clap::Args;
use crossterm::event::{self, Event};
use ratatui::{
    Frame, Terminal,
    backend::TestBackend,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Paragraph, Wrap},
};

use super::{
    Snapshot, StateArgs, activity, footer,
    format::terminal_text,
    header::{self, WIDE_MIN_WIDTH},
    inspector::{self, InspectorMode},
    rail,
    timeline::ActivityFilter,
};
use agent_supervisor_runtime::{plan::PlanPolicy, run::dispatch::SystemDispatchCommand};
use agent_supervisor_store::store::StateStore;

pub(super) use view::View;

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
    pub answer_input: Option<&'a str>,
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
            answer_input: None,
        }
    }
}

#[derive(Debug, Clone, Args)]
pub(crate) struct TopArgs {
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
        help = "Config TOML file used by a forced pass (default: ~/.config/agent-supervisor/config.toml)"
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
pub(crate) fn run_top(args: &TopArgs) -> ExitCode {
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
        .block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(" Supervisor State Error "),
        ),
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
        Constraint::Length(1),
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
        let (rail_area, inspector_area) = split_content_panes(area.width, content);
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
    footer::render(frame, footer, snapshot, state);
}

fn split_content_panes(frame_width: u16, content: Rect) -> (Rect, Rect) {
    if frame_width >= WIDE_MIN_WIDTH {
        let rail_w = content
            .width
            .saturating_mul(40)
            .div_euclid(100)
            .clamp(40, 52);
        let rail = Rect {
            x: content.x,
            y: content.y,
            width: rail_w,
            height: content.height,
        };
        let insp_x = content.x.saturating_add(rail_w.saturating_sub(1));
        let insp = Rect {
            x: insp_x,
            y: content.y,
            width: content.width.saturating_sub(rail_w.saturating_sub(1)),
            height: content.height,
        };
        (rail, insp)
    } else {
        let rail_h = content
            .height
            .saturating_mul(42)
            .div_euclid(100)
            .clamp(5, 10);
        let rail = Rect {
            x: content.x,
            y: content.y,
            width: content.width,
            height: rail_h,
        };
        let insp_y = content.y.saturating_add(rail_h.saturating_sub(1));
        let insp = Rect {
            x: content.x,
            y: insp_y,
            width: content.width,
            height: content.height.saturating_sub(rail_h.saturating_sub(1)),
        };
        (rail, insp)
    }
}
