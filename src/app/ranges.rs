//! Native HTML sliders for the terminal's cell-oriented browser.

use super::{App, Mode};
use crate::core::{Key, Modifiers};
use crate::doc::{Field, FieldKind, Link, RangeEdit};
use crate::js::{PageCmd, PointerMetadata, RangePointer};
use crate::layout2::{ItemKind, RangeTrack, effective_row, visual_columns};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};

#[derive(Clone, Copy)]
struct Target {
    generation: u64,
    form: usize,
    field: usize,
    node: Option<usize>,
}

impl Target {
    fn control(self, app: &App) -> Option<&Field> {
        if self.generation != app.document_generation {
            return None;
        }
        let forms = &app.browser.as_ref()?.doc.forms;
        let original = forms
            .get(self.form)
            .and_then(|form| form.fields.get(self.field));
        let field = if let Some(node) = self.node {
            original
                .filter(|field| field.live_node == Some(node))
                .or_else(|| {
                    forms
                        .iter()
                        .flat_map(|form| &form.fields)
                        .find(|field| field.live_node == Some(node))
                })?
        } else {
            original?
        };
        matches!(field.kind, FieldKind::Range(_)).then_some(field)
    }
}

#[derive(Clone, Copy)]
struct Track {
    cells: RangeTrack,
    /// The first cell on the full track, which can be clipped off-screen.
    start: i64,
}

impl Track {
    fn cell(self, col: u16, row: u16) -> u16 {
        let pointer = if self.cells.vertical { row } else { col };
        (i64::from(pointer) - self.start).clamp(0, i64::from(self.cells.length - 1)) as u16
    }

    fn fraction(self, cell: u16) -> f64 {
        let last = self.cells.length - 1;
        let cell = if self.cells.reversed {
            last - cell
        } else {
            cell
        };
        f64::from(cell) / f64::from(last)
    }
}

#[derive(Clone, Copy)]
struct Drag {
    track: Track,
    serial: u32,
    last_cell: u16,
    moved: bool,
}

#[derive(Clone, Copy)]
pub(super) struct RangeAdjustment {
    target: Target,
    track: Option<Track>,
    drag: Option<Drag>,
}

impl App {
    fn range_target(&self, form: usize, field: usize) -> Option<Target> {
        let control = self
            .browser
            .as_ref()?
            .doc
            .forms
            .get(form)?
            .fields
            .get(field)?;
        (!control.disabled && matches!(control.kind, FieldKind::Range(_))).then_some(Target {
            generation: self.document_generation,
            form,
            field,
            node: self.live_page.as_ref().and(control.live_node),
        })
    }

    fn selected_range_track(&self) -> Option<Track> {
        let g = self.browser.as_ref()?;
        let Track { cells, start } = if let Some((fi, row, idx)) = g.sel_fixed {
            let layer = g.doc.fixed.get(fi)?;
            let item = layer.rows.get(row)?.items.get(idx)?;
            let ItemKind::Range(cells) = item.kind else {
                return None;
            };
            let start = if cells.vertical {
                i64::from(self.last_content_area.y) + i64::from(layer.row) + row as i64
            } else {
                i64::from(self.last_content_area.x) + i64::from(layer.col) + i64::from(item.col)
            };
            Track { cells, start }
        } else {
            let (r, i) = g.sel_item.filter(|&(r, _)| r < g.doc.rows.len())?;
            let row = effective_row(&g.doc.rows, &g.doc.regions, r);
            let ItemKind::Range(cells) = row.items.get(i)?.kind else {
                return None;
            };
            let start = if cells.vertical {
                i64::from(self.last_content_area.y) + r as i64 - g.scroll as i64
            } else {
                let (_, col, _, cut) = visual_columns(&row, &g.doc.carousels, r)
                    .into_iter()
                    .find(|&(index, ..)| index == i)?;
                i64::from(self.last_content_area.x) + i64::from(col) - cut as i64
            };
            Track { cells, start }
        };
        Some(Track {
            cells,
            start: start - i64::from(cells.offset),
        })
    }

    pub(crate) fn adjusting_range(&self) -> Option<&Field> {
        if self.mode != Mode::Session {
            return None;
        }
        self.range_adjustment?
            .target
            .control(self)
            .filter(|field| !field.disabled)
    }

    pub(super) fn start_range_adjustment(&mut self, form: usize, field: usize) {
        let Some(target) = self.range_target(form, field) else {
            return;
        };
        self.range_adjustment = Some(RangeAdjustment {
            target,
            track: self.selected_range_track(),
            drag: None,
        });
        self.dispatch_page_focus(target.node);
    }

    pub(super) fn stop_range_adjustment(&mut self, blur: bool) {
        let Some(adjustment) = self.range_adjustment.take() else {
            return;
        };
        if adjustment.target.generation != self.document_generation {
            return;
        }
        if let (Some(drag), Some(node)) = (adjustment.drag, adjustment.target.node) {
            self.try_range_command(PageCmd::EditRange {
                node,
                edit: RangeEdit::CancelDrag {
                    serial: drag.serial,
                },
            });
        }
        if blur {
            self.dispatch_page_focus(None);
        }
    }

    /// Enter picks the terminal control. The browser retains its navigation
    /// keys until that explicit activation, then delivers the slider's keys.
    pub(super) fn range_nav(&mut self, key: KeyEvent) -> bool {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return false;
        }
        let Some(adjustment) = self.range_adjustment else {
            return false;
        };
        if self.adjusting_range().is_none() {
            self.stop_range_adjustment(true);
            return false;
        }
        if matches!(key.code, KeyCode::Enter | KeyCode::Esc) {
            if key.kind == KeyEventKind::Press {
                self.stop_range_adjustment(true);
            }
            return true;
        }
        let input = crate::terminal::from_crossterm(key);
        let name = match input.key {
            Key::ArrowLeft => "ArrowLeft",
            Key::ArrowRight => "ArrowRight",
            Key::ArrowUp => "ArrowUp",
            Key::ArrowDown => "ArrowDown",
            Key::Home => "Home",
            Key::End => "End",
            Key::PageUp => "PageUp",
            Key::PageDown => "PageDown",
            _ => return false,
        };
        self.notice = false;
        if adjustment.target.node.is_some() {
            // UI Events resolves each key against the current focus. In
            // particular, a canceled press never focuses its range control.
            self.try_range_command(PageCmd::Key { node: None, input });
        } else if key.kind != KeyEventKind::Release {
            let vertical = adjustment.track.is_some_and(|track| track.cells.vertical);
            let reversed = adjustment.track.is_some_and(|track| track.cells.reversed);
            if let Some(edit) = RangeEdit::for_key(name, vertical, reversed) {
                self.edit_static_range(adjustment.target, edit);
            }
        }
        true
    }

    pub(super) fn begin_range_pointer(
        &mut self,
        link: Option<&Link>,
        actor: Option<usize>,
        mouse: MouseEvent,
    ) -> bool {
        let Some(Link::Form { form, field }) = link else {
            return false;
        };
        let Some(target) = self.range_target(*form, *field) else {
            return false;
        };
        let track = self.selected_range_track();
        let mut drag = track.filter(|track| track.cells.length > 1).map(|track| {
            self.range_gesture_serial = self.range_gesture_serial.wrapping_add(1);
            Drag {
                track,
                serial: self.range_gesture_serial,
                last_cell: track.cell(mouse.column, mouse.row),
                moved: false,
            }
        });
        let fraction = drag.and_then(|drag| {
            (drag.last_cell != drag.track.cells.thumb).then(|| drag.track.fraction(drag.last_cell))
        });
        if let (Some(dragging), Some(node)) = (drag, target.node) {
            if !self.range_pointer_button(
                actor,
                true,
                mouse,
                RangePointer::Begin {
                    node,
                    serial: dragging.serial,
                    fraction,
                },
            ) {
                drag = None;
            }
        } else {
            self.dispatch_primary_pointer(actor, true, mouse.column, mouse.row);
        }
        self.range_adjustment = Some(RangeAdjustment {
            target,
            track,
            drag,
        });
        if target.node.is_none()
            && let Some(fraction) = fraction
        {
            self.edit_static_range(target, RangeEdit::SetFraction(fraction));
        }
        true
    }

    pub(super) fn range_pointer_event(&mut self, mouse: MouseEvent) -> bool {
        let released = match mouse.kind {
            MouseEventKind::Drag(MouseButton::Left) => false,
            MouseEventKind::Up(MouseButton::Left) => true,
            _ => return false,
        };
        let Some(adjustment) = &mut self.range_adjustment else {
            return false;
        };
        let Some(drag) = &mut adjustment.drag else {
            return false;
        };
        let target = adjustment.target;
        let cell = drag.track.cell(mouse.column, mouse.row);
        let changed = cell != drag.last_cell;
        drag.last_cell = cell;
        drag.moved |= changed;
        let fraction = drag.track.fraction(cell);
        let serial = drag.serial;
        let commit_value = drag.moved || cell != drag.track.cells.thumb;
        if released {
            adjustment.drag = None;
        }
        if let Some(node) = target.node {
            if released {
                let hovered = self.browser_mouse_hover(mouse.column, mouse.row);
                let link = hovered.then(|| self.selected_link()).flatten();
                let actor = self.page_focus_actor(link.as_ref(), mouse.column, mouse.row);
                self.range_pointer_button(
                    actor,
                    false,
                    mouse,
                    RangePointer::End {
                        node,
                        serial,
                        fraction: commit_value.then_some(fraction),
                    },
                );
            } else if changed && let Some(page) = &self.live_page {
                // Motion is a latest-value sample, so slow pages cannot build
                // up a queue of out-of-date positions during a drag.
                let (x, y) = self.viewport_px_of(mouse.column, mouse.row);
                let actor = self.pointer_hit(mouse.column, mouse.row).hover;
                let metadata = range_metadata(
                    mouse,
                    RangePointer::Move {
                        node,
                        serial,
                        fraction,
                    },
                );
                if page.send_hover_with_metadata(actor, x, y, metadata) {
                    self.hover_sent = actor;
                    self.hover_want = None;
                }
            }
        } else if changed {
            self.edit_static_range(target, RangeEdit::SetFraction(fraction));
        }
        true
    }

    fn range_pointer_button(
        &mut self,
        actor: Option<usize>,
        pressed: bool,
        mouse: MouseEvent,
        range: RangePointer,
    ) -> bool {
        let (x, y) = self.viewport_px_of(mouse.column, mouse.row);
        self.try_range_command(PageCmd::PointerButton {
            node: actor,
            pressed,
            x,
            y,
            button: 0,
            metadata: range_metadata(mouse, range),
        })
    }

    fn try_range_command(&mut self, command: PageCmd) -> bool {
        let Some(page) = &self.live_page else {
            return false;
        };
        if page.try_send_user(command).is_ok() {
            return true;
        }
        self.status = String::from("Page script is busy; try again.");
        self.notice = true;
        false
    }

    fn edit_static_range(&mut self, target: Target, edit: RangeEdit) {
        if target.generation != self.document_generation {
            return;
        }
        let Some(field) = self
            .browser
            .as_mut()
            .and_then(|g| g.doc.forms.get_mut(target.form))
            .and_then(|form| form.fields.get_mut(target.field))
        else {
            return;
        };
        if !field.disabled
            && let FieldKind::Range(range) = &field.kind
            && let Some(value) = range.edited_value(&field.value, edit)
        {
            field.value = value;
            self.refresh_forms();
        }
    }
}

fn range_metadata(mouse: MouseEvent, range: RangePointer) -> PointerMetadata {
    PointerMetadata {
        modifiers: modifiers(mouse.modifiers),
        range: Some(range),
        ..PointerMetadata::default()
    }
}

fn modifiers(key: KeyModifiers) -> Modifiers {
    Modifiers {
        shift: key.contains(KeyModifiers::SHIFT),
        control: key.contains(KeyModifiers::CONTROL),
        alt: key.contains(KeyModifiers::ALT),
        meta: key.contains(KeyModifiers::SUPER),
    }
}
