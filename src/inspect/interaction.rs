use std::{io, process::Child};

use agent_supervisor_planning::Priority;
use agent_supervisor_runtime::run::dispatch::DispatchCommand;
use agent_supervisor_store::store::StateStore;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;

use super::{
    Snapshot,
    action_context::Target,
    actions::{Action, Outcome},
    inspector::InspectorMode,
    timeline::ActivityFilter,
    tui::{RenderState, TopArgs, View, force_pass, render},
};

pub(super) struct Interaction {
    pub selected: usize,
    pub view: View,
    pub previous_view: View,
    pub scroll: u16,
    pub message: String,
    pub child: Option<Child>,
    pub filter: String,
    pub filter_editing: bool,
    pub inspector_mode: InspectorMode,
    pub activity_filter: ActivityFilter,
    overlay_text: Option<String>,
    overlay_target: Option<Target>,
    priority_target: Option<Target>,
    answer_target: Option<Target>,
    answer_input: String,
    selection: Option<String>,
}

impl Interaction {
    pub const fn new(view: View) -> Self {
        let previous = match view {
            View::Log => View::Attention,
            View::Attention | View::Observations | View::All | View::Queue | View::Webhooks => view,
        };
        Self {
            selected: 0,
            view,
            previous_view: previous,
            scroll: 0,
            message: String::new(),
            child: None,
            filter: String::new(),
            filter_editing: false,
            inspector_mode: InspectorMode::Detail,
            activity_filter: ActivityFilter::All,
            overlay_text: None,
            overlay_target: None,
            priority_target: None,
            answer_target: None,
            answer_input: String::new(),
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
        let len = self.view.len_filtered(snapshot, &self.filter);
        if let Some(identity) = &self.selection
            && let Some(index) = (0..len).find(|index| {
                Self::identity(&self.view.target_filtered(snapshot, *index, &self.filter)).as_ref()
                    == Some(identity)
            })
        {
            self.selected = index;
        }
        self.selected = self.selected.min(len.saturating_sub(1));
        self.selection = Self::identity(&self.view.target_filtered(
            snapshot,
            self.selected,
            &self.filter,
        ));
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
        let state = RenderState {
            view: self.view,
            selected: self.selected,
            scroll: self.scroll,
            message: &self.message,
            filter: &self.filter,
            filter_editing: self.filter_editing,
            inspector_mode: self.inspector_mode,
            overlay_text: self.overlay_text.as_deref(),
            activity_filter: self.activity_filter,
            answer_input: self
                .answer_target
                .as_ref()
                .map(|_| self.answer_input.as_str()),
        };
        render(frame, snapshot, &state);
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
        if self.answer_target.is_some() {
            self.handle_answer_key(key, store, args);
            return false;
        }
        if self.filter_editing {
            self.handle_filter_key(key, snapshot);
            return false;
        }
        if self.handle_overlay_or_escape(key, snapshot, store, args, commands) {
            return false;
        }
        if matches!(key.code, KeyCode::Char('q') | KeyCode::Esc) && self.child.is_none() {
            return true;
        }
        if self.handle_navigation_and_modes(key, snapshot, store, args, commands) {
            return false;
        }
        if let Some(action) = Action::key(key) {
            let target = snapshot.map_or_else(Target::default, |snapshot| {
                self.view
                    .target_filtered(snapshot, self.selected, &self.filter)
            });
            self.execute(action, &target, store, args, commands);
        }
        false
    }

    fn handle_answer_key(&mut self, key: KeyEvent, store: &StateStore, args: &TopArgs) {
        if key.code == KeyCode::Esc {
            self.answer_target = None;
            self.answer_input.clear();
            "Review answer cancelled".clone_into(&mut self.message);
        } else if key.code == KeyCode::Enter {
            let target = self.answer_target.take().unwrap_or_default();
            let raw = std::mem::take(&mut self.answer_input);
            self.message = super::actions::submit_review_answer(store, args, &target, &raw)
                .unwrap_or_else(|error| error);
            if self.inspector_mode == InspectorMode::Arbitrate
                && let Some(text) = &mut self.overlay_text
            {
                text.push('\n');
                text.push_str(&self.message);
            }
        } else if key.code == KeyCode::Backspace {
            self.answer_input.pop();
        } else if let KeyCode::Char(c) = key.code
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
            && self.answer_input.len() < agent_supervisor_runtime::control::MAX_REVIEW_ANSWER_BYTES
        {
            self.answer_input.push(c);
        }
    }

    fn handle_filter_key(&mut self, key: KeyEvent, snapshot: Option<&Snapshot>) {
        if key.code == KeyCode::Enter {
            self.filter_editing = false;
        } else if key.code == KeyCode::Esc {
            self.filter.clear();
            self.filter_editing = false;
            self.selected = 0;
            self.selection = None;
            self.scroll = 0;
        } else if key.code == KeyCode::Backspace {
            self.filter.pop();
            self.selected = 0;
            self.selection = None;
            self.scroll = 0;
        } else if let KeyCode::Char(c) = key.code
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            self.filter.push(c);
            self.selected = 0;
            self.selection = None;
            self.scroll = 0;
        }
        if let Some(snapshot) = snapshot {
            self.refresh(snapshot);
        }
    }

    fn handle_overlay_or_escape(
        &mut self,
        key: KeyEvent,
        snapshot: Option<&Snapshot>,
        store: &StateStore,
        args: &TopArgs,
        commands: &dyn DispatchCommand,
    ) -> bool {
        if self.inspector_mode != InspectorMode::Detail {
            if key.code == KeyCode::Esc
                || (self.inspector_mode == InspectorMode::Rules && key.code == KeyCode::Char('?'))
            {
                self.close_overlay();
                return true;
            }
            if self.inspector_mode == InspectorMode::Arbitrate
                && let Some(action) = Action::key(key)
                && matches!(
                    action,
                    Action::Join | Action::Ignore | Action::Relaunch | Action::AnswerReview
                )
            {
                let target = self
                    .overlay_target
                    .clone()
                    .or_else(|| {
                        snapshot.map(|s| self.view.target_filtered(s, self.selected, &self.filter))
                    })
                    .unwrap_or_default();
                self.execute(action, &target, store, args, commands);
                if let Some(text) = &mut self.overlay_text {
                    text.push('\n');
                    text.push_str(&self.message);
                }
                return true;
            }
        }
        if key.code == KeyCode::Esc && !self.filter.is_empty() {
            self.filter.clear();
            self.selected = 0;
            self.selection = None;
            self.scroll = 0;
            if let Some(snapshot) = snapshot {
                self.refresh(snapshot);
            }
            return true;
        }
        if key.code == KeyCode::Esc && self.view == View::Log {
            self.view = self.previous_view;
            self.scroll = 0;
            return true;
        }
        false
    }

    fn handle_navigation_and_modes(
        &mut self,
        key: KeyEvent,
        snapshot: Option<&Snapshot>,
        store: &StateStore,
        args: &TopArgs,
        commands: &dyn DispatchCommand,
    ) -> bool {
        let unmodified = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        if unmodified && key.code == KeyCode::Char('/') {
            self.filter_editing = true;
            return true;
        }
        if unmodified && key.code == KeyCode::Char('t') {
            self.toggle_full_view(View::Log);
            return true;
        }
        if unmodified
            && self.view == View::Log
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Tab)
        {
            self.activity_filter = self.activity_filter.next();
            self.scroll = 0;
            return true;
        }
        if unmodified && let KeyCode::Char(character) = key.code {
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
                if view != View::Log {
                    self.previous_view = view;
                }
                self.view = view;
                self.selected = 0;
                self.selection = None;
                self.scroll = 0;
                self.close_overlay();
                return true;
            }
        }
        if matches!(key.code, KeyCode::Down | KeyCode::Char('j')) {
            self.scroll = 0;
            self.selected = self.selected.saturating_add(1);
            self.selection = None;
            if let Some(snapshot) = snapshot {
                self.refresh(snapshot);
                self.refresh_overlay(snapshot, store, args, commands);
            }
            return true;
        }
        if matches!(key.code, KeyCode::Up | KeyCode::Char('k')) {
            self.scroll = 0;
            self.selected = self.selected.saturating_sub(1);
            self.selection = None;
            if let Some(snapshot) = snapshot {
                self.refresh(snapshot);
                self.refresh_overlay(snapshot, store, args, commands);
            }
            return true;
        }
        if key.code == KeyCode::PageDown {
            self.scroll = self.scroll.saturating_add(5);
            return true;
        }
        if key.code == KeyCode::PageUp {
            self.scroll = self.scroll.saturating_sub(5);
            return true;
        }
        false
    }

    fn refresh_overlay(
        &mut self,
        snapshot: &Snapshot,
        store: &StateStore,
        args: &TopArgs,
        commands: &dyn DispatchCommand,
    ) {
        let action = match self.inspector_mode {
            InspectorMode::Detail => return,
            InspectorMode::Rules => Action::Explain,
            InspectorMode::Arbitrate => Action::Arbitrate,
        };
        let target = self
            .view
            .target_filtered(snapshot, self.selected, &self.filter);
        match super::actions::perform(action, store, args, &target, commands) {
            Ok(Outcome::Detail(result)) => {
                self.overlay_text = Some(result);
                self.overlay_target = Some(target);
            }
            Err(error) => {
                self.overlay_text = Some(error);
                self.overlay_target = Some(target);
            }
            Ok(_) => {}
        }
    }

    fn toggle_full_view(&mut self, target: View) {
        if self.view == target {
            self.view = self.previous_view;
        } else {
            if self.view != View::Log {
                self.previous_view = self.view;
            }
            self.view = target;
            self.close_overlay();
        }
        self.scroll = 0;
    }

    fn close_overlay(&mut self) {
        self.inspector_mode = InspectorMode::Detail;
        self.overlay_text = None;
        self.overlay_target = None;
        self.scroll = 0;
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
                self.inspector_mode = if action == Action::Explain {
                    InspectorMode::Rules
                } else {
                    InspectorMode::Arbitrate
                };
                self.overlay_text = Some(result);
                self.overlay_target = Some(target.clone());
                self.scroll = 0;
            }
            Ok(Outcome::Priority) => {
                self.priority_target = Some(target.clone());
                "Priority: 0=P0 1=P1 2=P2 3=P3; any other key cancels"
                    .clone_into(&mut self.message);
            }
            Ok(Outcome::AnswerReview) => {
                self.answer_target = Some(target.clone());
                self.answer_input.clear();
                "Type recorded answer or discussion reference; Enter submits, Esc cancels"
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
