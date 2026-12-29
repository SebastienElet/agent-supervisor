use agent_supervisor_runtime::run::dispatch::DispatchCommand;
use agent_supervisor_store::store::StateStore;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::super::{
    Snapshot,
    actions::Action,
    inspector::InspectorMode,
    tui::{TopArgs, View},
};
use super::Interaction;

const VIEW_SHORTCUTS: &[(char, View)] = &[
    ('1', View::Attention),
    ('2', View::Observations),
    ('3', View::All),
    ('4', View::Queue),
    ('5', View::Log),
    ('6', View::Webhooks),
];

fn is_unmodified(key: KeyEvent) -> bool {
    !key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
}

impl Interaction {
    pub(super) fn handle_answer_key(&mut self, key: KeyEvent, store: &StateStore, args: &TopArgs) {
        if key.code == KeyCode::Esc {
            self.answer_target = None;
            self.answer_input.clear();
            "Review answer cancelled".clone_into(&mut self.message);
        } else if key.code == KeyCode::Enter {
            let target = self.answer_target.take().unwrap_or_default();
            let raw = std::mem::take(&mut self.answer_input);
            self.message = super::super::actions::submit_review_answer(store, args, &target, &raw)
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
            && is_unmodified(key)
            && self.answer_input.len() < agent_supervisor_runtime::control::MAX_REVIEW_ANSWER_BYTES
        {
            self.answer_input.push(c);
        }
    }

    pub(super) fn handle_filter_key(&mut self, key: KeyEvent, snapshot: Option<&Snapshot>) {
        if key.code == KeyCode::Enter {
            self.filter_editing = false;
        } else if key.code == KeyCode::Esc {
            self.filter.clear();
            self.filter_editing = false;
            self.reset_selection();
        } else if key.code == KeyCode::Backspace {
            self.filter.pop();
            self.reset_selection();
        } else if let KeyCode::Char(c) = key.code
            && is_unmodified(key)
        {
            self.filter.push(c);
            self.reset_selection();
        }
        if let Some(snapshot) = snapshot {
            self.refresh(snapshot);
        }
    }

    pub(super) fn handle_overlay_or_escape(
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
            self.reset_selection();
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

    pub(super) fn handle_navigation_and_modes(
        &mut self,
        key: KeyEvent,
        snapshot: Option<&Snapshot>,
        store: &StateStore,
        args: &TopArgs,
        commands: &dyn DispatchCommand,
    ) -> bool {
        if is_unmodified(key) && self.handle_view_shortcut(key.code) {
            return true;
        }
        if matches!(key.code, KeyCode::Down | KeyCode::Char('j')) {
            self.move_selection(true, snapshot, store, args, commands);
            return true;
        }
        if matches!(key.code, KeyCode::Up | KeyCode::Char('k')) {
            self.move_selection(false, snapshot, store, args, commands);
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

    fn handle_view_shortcut(&mut self, code: KeyCode) -> bool {
        if code == KeyCode::Char('/') {
            self.filter_editing = true;
            return true;
        }
        if code == KeyCode::Char('t') {
            self.toggle_full_view(View::Log);
            return true;
        }
        if self.view == View::Log && matches!(code, KeyCode::Char('c') | KeyCode::Tab) {
            self.activity_filter = self.activity_filter.next();
            self.scroll = 0;
            return true;
        }
        if let KeyCode::Char(character) = code
            && let Some(view) = VIEW_SHORTCUTS
                .iter()
                .find_map(|&(shortcut, view)| (shortcut == character).then_some(view))
        {
            if view != View::Log {
                self.previous_view = view;
            }
            self.view = view;
            self.reset_selection();
            self.close_overlay();
            return true;
        }
        false
    }
}
