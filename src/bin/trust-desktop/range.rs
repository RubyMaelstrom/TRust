//! Native slider interaction uses the painted thumb travel. The page actor
//! owns live values and event defaults (HTML #common-input-element-events).

use super::*;
use trust::doc::RangeEdit;
use trust::js::RangePointer;

/// Keep the pointer attached to the same slider even across other elements.
/// Grab offsets and samples are fractions of the painted thumb's travel.
pub(super) struct RangeDrag {
    node: usize,
    actor: Option<usize>,
    generation: u64,
    serial: u32,
    grab_offset: f64,
    last_point: CssPoint,
    last_fraction: f64,
    last_update: Option<f64>,
}

impl RangeDrag {
    pub(super) fn cancel(&self) -> Option<RangePointer> {
        self.actor.map(|node| RangePointer::Cancel {
            node,
            serial: self.serial,
        })
    }
}

impl DesktopWindow {
    pub(super) fn focused_range(&self) -> bool {
        let FocusTarget::Form { form, field } = self.tab.focus else {
            return false;
        };
        self.tab.page_layout.as_ref().is_some_and(|page| {
            page.document
                .forms
                .get(form)
                .and_then(|form| form.fields.get(field))
                .is_some_and(|control| matches!(control.kind, FieldKind::Range(_)))
        })
    }

    pub(super) fn begin_range_drag(
        &mut self,
        hit: &PageHit,
        point: CssPoint,
    ) -> Option<(RangeDrag, Option<RangePointer>)> {
        let (form, field) = self.form_target_for_hit(hit)?;
        let page = self.tab.page_layout.as_ref()?;
        let control = page.document.forms.get(form)?.fields.get(field)?;
        if control.disabled || !matches!(control.kind, FieldKind::Range(_)) {
            return None;
        }
        let (&node, _) = page
            .document
            .controls
            .iter()
            .find(|(_, indices)| **indices == (form, field))?;
        let geometry = self.scene.as_ref()?.range_control(node)?;
        let unit = geometry.unit_at(point)?;
        let thumb = geometry
            .is_on_thumb(point)
            .then(|| geometry.thumb_fraction())
            .flatten();
        let grab_offset = thumb.map_or(0.0, |thumb| thumb - unit);
        let fraction = (unit + grab_offset).clamp(0.0, 1.0);
        let actor = if self.tab.browser.page_is_live() {
            Some(control.live_node?)
        } else {
            None
        };
        self.range_drag_serial = self.range_drag_serial.wrapping_add(1);
        let serial = self.range_drag_serial;
        let initial = thumb.is_none().then_some(fraction);
        let drag = RangeDrag {
            node,
            actor,
            generation: self.tab.browser.document_generation(),
            serial,
            grab_offset,
            last_point: point,
            last_fraction: fraction,
            last_update: initial,
        };
        if let Some(node) = actor {
            Some((
                drag,
                Some(RangePointer::Begin {
                    node,
                    serial,
                    fraction: initial,
                }),
            ))
        } else {
            self.focus_form(form, field);
            if let Some(fraction) = initial {
                self.edit_range_control(form, field, RangeEdit::SetFraction(fraction));
            }
            Some((drag, None))
        }
    }

    /// Prepare the next default action for an actual native sample. Moving
    /// off the widget still changes its value. Releasing without movement
    /// commits earlier changes without rewriting a script-modified value.
    pub(super) fn range_drag_sample(
        &mut self,
        drag: &mut RangeDrag,
        point: CssPoint,
        released: bool,
    ) -> Option<RangePointer> {
        if drag.generation != self.tab.browser.document_generation() {
            return None;
        }
        let fraction = (point != drag.last_point)
            .then(|| {
                let geometry = self.scene.as_ref()?.range_control(drag.node)?;
                geometry.unit_at(point)
            })
            .flatten()
            .map(|unit| (unit + drag.grab_offset).clamp(0.0, 1.0))
            .filter(|fraction| *fraction != drag.last_fraction);
        drag.last_point = point;
        if let Some(fraction) = fraction {
            drag.last_fraction = fraction;
            drag.last_update = Some(fraction);
        }
        if let Some(node) = drag.actor {
            let serial = drag.serial;
            if released {
                // A discrete release can overtake a coalesced motion in the
                // actor's queue. The serial and final sample let the actor
                // commit the right position once, even in that ordering.
                Some(RangePointer::End {
                    node,
                    serial,
                    fraction: drag.last_update,
                })
            } else {
                fraction.map(|fraction| RangePointer::Move {
                    node,
                    serial,
                    fraction,
                })
            }
        } else {
            if let Some(fraction) = fraction
                && let Some((form, field)) = self
                    .tab
                    .page_layout
                    .as_ref()
                    .and_then(|page| page.document.controls.get(&drag.node).copied())
            {
                self.edit_range_control(form, field, RangeEdit::SetFraction(fraction));
            }
            None
        }
    }

    pub(super) fn range_pointer_button(
        &mut self,
        hit: Option<&PageHit>,
        pressed: bool,
    ) -> Option<RangePointer> {
        if pressed {
            self.cancel_range_drag();
            let (drag, metadata) = self.begin_range_drag(hit?, self.pointer)?;
            self.range_drag = Some(drag);
            metadata
        } else {
            let mut drag = self.range_drag.take()?;
            self.range_drag_sample(&mut drag, self.pointer, true)
        }
    }

    pub(super) fn range_pointer_move(&mut self, point: CssPoint) -> Option<RangePointer> {
        let mut drag = self.range_drag.take()?;
        if drag.generation != self.tab.browser.document_generation() {
            return None;
        }
        let metadata = self.range_drag_sample(&mut drag, point, false);
        self.range_drag = Some(drag);
        metadata
    }

    pub(super) fn cancel_range_drag(&mut self) {
        if let Some(drag) = self.range_drag.take()
            && let Some(node) = drag.actor
            && drag.generation == self.tab.browser.document_generation()
        {
            self.tab.browser.handle_action(UserAction::EditRange {
                node,
                edit: RangeEdit::CancelDrag {
                    serial: drag.serial,
                },
            });
        }
    }

    pub(super) fn edit_range_control(&mut self, form: usize, field: usize, edit: RangeEdit) {
        let Some(control) = self
            .tab
            .page_layout
            .as_ref()
            .and_then(|page| page.document.forms.get(form)?.fields.get(field))
            .filter(|control| !control.disabled)
        else {
            return;
        };
        let FieldKind::Range(range) = &control.kind else {
            return;
        };
        if self.tab.browser.page_is_live() {
            if let Some(node) = control.live_node {
                self.dispatch(UserAction::EditRange { node, edit });
            }
        } else if let Some(value) = range.edited_value(&control.value, edit) {
            self.set_field_value(form, field, value, None);
            self.request_redraw();
        }
    }

    pub(super) fn range_accessibility_action(
        &mut self,
        form: usize,
        field: usize,
        request: &ActionRequest,
    ) -> bool {
        let Some(control) = self
            .tab
            .page_layout
            .as_ref()
            .and_then(|page| page.document.forms.get(form)?.fields.get(field))
            .filter(|control| matches!(control.kind, FieldKind::Range(_)))
        else {
            return false;
        };
        if control.disabled {
            return true;
        }
        let edit = match request.action {
            AccessAction::Increment => Some(RangeEdit::Step(1)),
            AccessAction::Decrement => Some(RangeEdit::Step(-1)),
            AccessAction::SetValue => match request.data.as_ref() {
                Some(ActionData::NumericValue(value)) => Some(RangeEdit::SetValue(*value)),
                Some(ActionData::Value(value)) => value.parse().ok().map(RangeEdit::SetValue),
                _ => None,
            },
            AccessAction::ScrollIntoView => {
                self.scroll_control_into_view(form, field);
                None
            }
            AccessAction::Focus | AccessAction::Click => {
                self.focus_form(form, field);
                None
            }
            _ => None,
        };
        if let Some(edit) = edit {
            self.edit_range_control(form, field, edit);
        }
        true
    }

    /// UI Events #event-type-keydown: familiar native slider keys move one
    /// step, one page of steps, or to the corresponding endpoint. The live
    /// page applies its defaults after its key listeners have run.
    pub(super) fn static_range_key(&mut self, form: usize, field: usize, input: &KeyInput) {
        if input.composing || input.modifiers.control || input.modifiers.alt || input.modifiers.meta
        {
            return;
        }
        let geometry = self.tab.page_layout.as_ref().and_then(|page| {
            let (&node, _) = page
                .document
                .controls
                .iter()
                .find(|(_, indices)| **indices == (form, field))?;
            self.scene.as_ref()?.range_control(node)
        });
        let (vertical, reversed) =
            geometry.map_or((false, false), |slider| (slider.vertical, slider.reversed));
        let key = match input.key {
            Key::ArrowLeft => "ArrowLeft",
            Key::ArrowRight => "ArrowRight",
            Key::ArrowUp => "ArrowUp",
            Key::ArrowDown => "ArrowDown",
            Key::PageUp => "PageUp",
            Key::PageDown => "PageDown",
            Key::Home => "Home",
            Key::End => "End",
            _ => return,
        };
        if let Some(edit) = RangeEdit::for_key(key, vertical, reversed) {
            self.edit_range_control(form, field, edit);
        }
    }
}
