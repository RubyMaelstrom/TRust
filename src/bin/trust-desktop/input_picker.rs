//! Browser-owned input pickers. Keep the page unaware of dialog gestures
//! until a value is explicitly committed.
use super::*;
use trust::input_picker::{Outcome, Request};
use trust::render::picker::Dialog;

impl DesktopWindow {
    pub(super) fn sync_input_picker(&mut self) {
        if Dialog::sync(&mut self.tab.input_dialog, &mut self.tab.browser) {
            if self.tab.input_dialog.is_some() {
                self.cancel_range_drag();
                self.tab.text_selection.gesture = None;
                self.close_select_popup();
                self.close_context_menu();
                if self.file_dialog.is_some() || self.unload_prompt.is_some() {
                    self.close_input_picker();
                }
            }
            self.request_redraw();
        }
    }
    pub(super) fn close_input_picker(&mut self) {
        if self.tab.input_dialog.is_some() {
            self.finish_input_picker(Outcome::Cancel);
        }
    }
    fn finish_input_picker(&mut self, outcome: Outcome) {
        if let Some((form, field, value)) =
            Dialog::finish(&mut self.tab.input_dialog, &mut self.tab.browser, outcome)
        {
            self.set_field_value(form, field, value, None);
            self.focus_form(form, field);
        }
        self.request_redraw();
    }
    pub(super) fn static_input_picker(
        &mut self,
        form: usize,
        field: usize,
        shortcut: bool,
    ) -> bool {
        if self.tab.browser.page_is_live() {
            return false;
        }
        let Some(control) = self
            .tab
            .page_layout
            .as_ref()
            .and_then(|page| page.document.forms.get(form)?.fields.get(field))
        else {
            return false;
        };
        let Some(request) = Request::from_field(control, form, field) else {
            return false;
        };
        if !shortcut && matches!(request.definition.input_type.as_str(), "number" | "range") {
            return false;
        }
        self.focus_form(form, field);
        self.tab.input_dialog = Some(Dialog::new(request, self.tab.browser.document_generation()));
        self.request_redraw();
        true
    }
    pub(super) fn input_picker_button(&mut self, state: ElementState, button: MouseButton) -> bool {
        if state == ElementState::Released && self.tab.input_picker_button == Some(button) {
            self.tab.input_picker_button = None;
            return true;
        }
        let Some(dialog) = self.tab.input_dialog.as_ref() else {
            return false;
        };
        if state == ElementState::Pressed {
            self.tab.input_picker_button = Some(button);
            if button == MouseButton::Left
                && let Some(scene) = &self.scene
            {
                let action = dialog.hit(scene.content_viewport, self.pointer);
                let result = self.tab.input_dialog.as_mut().unwrap().activate(action);
                self.finish_input_picker(result);
            } else {
                self.close_input_picker();
            }
        }
        true
    }
    pub(super) fn input_picker_key(&mut self, event: &winit::event::KeyEvent) -> bool {
        let Some(dialog) = &mut self.tab.input_dialog else {
            return false;
        };
        if event.state == ElementState::Pressed {
            self.swallowed_keys.insert(event.physical_key);
            let result = dialog.key(
                &KeyInput {
                    key: translate_key(&event.logical_key),
                    code: String::new(),
                    location: 0,
                    state: KeyState::Pressed,
                    modifiers: translate_modifiers(self.modifiers),
                    repeat: event.repeat,
                    composing: self.composing,
                },
                event.text.as_deref(),
            );
            self.finish_input_picker(result);
        }
        true
    }
    pub(super) fn input_picker_scroll(&mut self, delta: MouseScrollDelta) -> bool {
        let Some(dialog) = self.tab.input_dialog.as_mut() else {
            return false;
        };
        let dy = match delta {
            MouseScrollDelta::LineDelta(_, y) => y,
            MouseScrollDelta::PixelDelta(p) => p.y as f32,
        };
        if dy != 0. {
            let result = dialog.page(dy < 0.);
            self.finish_input_picker(result);
        }
        true
    }
}
