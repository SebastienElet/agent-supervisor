use super::{
    Snapshot,
    action_context::Target,
    actions::{Action, Outcome},
    terminal_text,
    tui::{TopArgs, View, force_pass, render},
};
use agent_supervisor_planning::Priority;
use agent_supervisor_runtime::run::dispatch::DispatchCommand;
use agent_supervisor_store::store::StateStore;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use ratatui::{
    Frame,
    widgets::{Block, Clear, Paragraph, Wrap},
};
use std::{io, process::Child};

pub(super) struct Interaction {
    pub selected: usize,
    pub view: View,
    pub scroll: u16,
    pub message: String,
    pub child: Option<Child>,
    detail: Option<String>,
    modal_target: Option<Target>,
    priority_target: Option<Target>,
    selection: Option<String>,
}

impl Interaction {
    pub const fn new(view: View) -> Self {
        Self {
            selected: 0,
            view,
            scroll: 0,
            message: String::new(),
            child: None,
            detail: None,
            modal_target: None,
            priority_target: None,
            selection: None,
        }
    }

    pub fn poll_child(&mut self) -> io::Result<()> {
        if let Some(running) = self.child.as_mut()
            && let Some(status) = running.try_wait()?
        {
            self.message = format!("Guarded pass finished: {status}");
            self.child = None;
        }
        Ok(())
    }

    pub fn refresh(&mut self, snapshot: &Snapshot) {
        if let Some(identity) = &self.selection
            && let Some(index) = (0..self.view.len(snapshot)).find(|index| {
                Self::identity(&self.view.target(snapshot, *index)).as_ref() == Some(identity)
            })
        {
            self.selected = index;
        }
        self.selected = self.selected.min(self.view.len(snapshot).saturating_sub(1));
        self.selection = Self::identity(&self.view.target(snapshot, self.selected));
    }

    fn identity(target: &Target) -> Option<String> {
        target
            .item
            .as_ref()
            .map(|item| item.candidate.id.clone())
            .or_else(|| target.decision_id.clone())
            .or_else(|| target.terminal_id.clone())
    }

    pub fn render(&self, frame: &mut Frame<'_>, snapshot: &Snapshot) {
        render(
            frame,
            snapshot,
            self.view,
            self.selected,
            self.scroll,
            &self.message,
        );
        if let Some(detail) = &self.detail {
            frame.render_widget(Clear, frame.area());
            frame.render_widget(
                Paragraph::new(
                    detail
                        .lines()
                        .map(terminal_text)
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
                .scroll((self.scroll, 0))
                .wrap(Wrap { trim: false })
                .block(Block::bordered().title(
                    "Decision / arbitration · Esc closes · Enter join · i ignore · r relaunch",
                )),
                frame.area(),
            );
        }
    }

    pub fn key(
        &mut self,
        key: KeyEvent,
        snapshot: Option<&Snapshot>,
        store: &StateStore,
        args: &TopArgs,
        commands: &dyn DispatchCommand,
    ) -> bool {
        if key.kind != KeyEventKind::Press {
            return false;
        }
        if let Some(target) = self.priority_target.take() {
            let priority = if let KeyCode::Char(value) = key.code {
                Priority::from_name(&format!("P{value}"))
            } else {
                None
            };
            self.message = priority.map_or_else(
                || "Priority cancelled".to_owned(),
                |priority| {
                    super::actions::write_priority(args, &target, priority, commands)
                        .unwrap_or_else(|error| error)
                },
            );
            return false;
        }
        if self.detail.is_some() {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                self.detail = None;
                self.modal_target = None;
                self.scroll = 0;
            } else if key.code == KeyCode::PageDown {
                self.scroll = self.scroll.saturating_add(5);
            } else if key.code == KeyCode::PageUp {
                self.scroll = self.scroll.saturating_sub(5);
            } else if let Some(action) = Action::key(key)
                && matches!(action, Action::Join | Action::Ignore | Action::Relaunch)
            {
                let target = self.modal_target.clone().unwrap_or_default();
                self.execute(action, &target, store, args, commands);
                if let Some(detail) = &mut self.detail {
                    detail.push('\n');
                    detail.push_str(&self.message);
                }
            }
            return false;
        }
        if matches!(key.code, KeyCode::Char('q') | KeyCode::Esc) && self.child.is_none() {
            return true;
        }
        if let KeyCode::Char(character) = key.code {
            let view = match character {
                '1' => Some(View::Attention),
                '2' => Some(View::Observations),
                '3' => Some(View::All),
                '4' => Some(View::Queue),
                '5' => Some(View::Log),
                '6' => Some(View::Webhooks),
                _ => None,
            };
            if let Some(view) = view {
                self.view = view;
                self.selected = 0;
                self.selection = None;
                self.scroll = 0;
                return false;
            }
        }
        if matches!(key.code, KeyCode::Down | KeyCode::Char('j')) {
            self.scroll = 0;
            self.selected = self.selected.saturating_add(1);
            self.selection = None;
        }
        if matches!(key.code, KeyCode::Up | KeyCode::Char('k')) {
            self.scroll = 0;
            self.selected = self.selected.saturating_sub(1);
            self.selection = None;
        }
        if key.code == KeyCode::PageDown {
            self.scroll = self.scroll.saturating_add(5);
        }
        if key.code == KeyCode::PageUp {
            self.scroll = self.scroll.saturating_sub(5);
        }
        if let Some(action) = Action::key(key) {
            let target = snapshot.map_or_else(Target::default, |snapshot| {
                self.view.target(snapshot, self.selected)
            });
            self.execute(action, &target, store, args, commands);
        }
        false
    }

    fn execute(
        &mut self,
        action: Action,
        target: &Target,
        store: &StateStore,
        args: &TopArgs,
        commands: &dyn DispatchCommand,
    ) {
        if self.child.is_some() {
            "Wait for the current pass before another action".clone_into(&mut self.message);
            return;
        }
        match super::actions::perform(action, store, args, target, commands) {
            Ok(Outcome::Message(result)) => self.message = result,
            Ok(Outcome::Detail(result)) => {
                self.detail = Some(result);
                self.modal_target = Some(target.clone());
                self.scroll = 0;
            }
            Ok(Outcome::Priority) => {
                self.priority_target = Some(target.clone());
                "Priority: 0=P0 1=P1 2=P2 3=P3; any other key cancels"
                    .clone_into(&mut self.message);
            }
            Ok(Outcome::Pass(work)) => match force_pass(store, args, work.as_deref()) {
                Ok(child) => {
                    self.child = Some(child);
                    "Guarded pass started".clone_into(&mut self.message);
                }
                Err(error) => self.message = format!("Pass failed to start: {error}"),
            },
            Err(error) => self.message = error,
        }
    }
}
