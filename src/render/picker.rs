//! HTML input picker chrome. The renderer, desktop mouse/touch and windowless
//! replay share geometry. This overlay has no page nodes and cannot run script.

use super::context_menu::{fill, label, paint_menu_panel};
use super::{CssRect, PaintColor, Primitive, Scene, theme_color};
use crate::core::{BrowserController, CssPoint, KeyInput, KeyState, UserAction};
use crate::input_picker::{Action, Choice, Entry, Outcome, Picker, Request, Target};

const BACK: PaintColor = PaintColor::Rgba(30, 36, 55, 255);
const INK: PaintColor = PaintColor::Rgba(8, 15, 28, 255);
const TEXT: PaintColor = theme_color(crate::theme::TEXT);
const DIM: PaintColor = PaintColor::Rgba(130, 144, 168, 255);
const ACCENT: PaintColor = theme_color(crate::theme::NEON_CYAN);
const SELECTED: PaintColor = theme_color(crate::theme::PASTEL_GREEN);

struct Geometry {
    panel: CssRect,
    body: CssRect,
    height: f32,
}
impl Geometry {
    fn new(viewport: CssRect, rows: usize) -> Self {
        let width = (viewport.width - 8.).clamp(1., 456.);
        let height = ((viewport.height - 54.) / rows as f32)
            .clamp(1., 36.)
            .floor();
        let total = height * rows as f32 + 46.;
        let panel = CssRect::new(
            (viewport.x + (viewport.width - width) * 0.5).floor(),
            (viewport.y + ((viewport.height - total) * 0.5).max(0.)).floor(),
            width,
            total,
        );
        let body = CssRect::new(
            panel.x + 10.,
            panel.y + 34.,
            (width - 20.).max(1.),
            height * rows as f32,
        );
        Self {
            panel,
            body,
            height,
        }
    }
    fn cell(&self, row: usize, col: usize, n: usize) -> CssRect {
        let x = |i: usize| (self.body.width * i as f32 / n as f32).round();
        CssRect::new(
            self.body.x + x(col),
            self.body.y + row as f32 * self.height,
            x(col + 1) - x(col),
            self.height,
        )
    }
    fn hit(&self, picker: &Picker, point: CssPoint) -> Action {
        for (r, row) in picker.rows.iter().enumerate() {
            for (c, e) in row.iter().enumerate() {
                if self.cell(r, c, row.len()).contains(point) {
                    return e.action;
                }
            }
        }
        if self.panel.contains(point) {
            Action::Label
        } else {
            Action::Cancel
        }
    }
}

fn paint_entry(primitives: &mut Vec<Primitive>, cell: CssRect, entry: &Entry, focused: bool) {
    let rect = CssRect::new(
        cell.x + 1.,
        cell.y + 1.,
        (cell.width - 2.).max(0.),
        (cell.height - 2.).max(0.),
    );
    let (fg, bg) = if focused {
        (INK, Some(ACCENT))
    } else if entry.selected && entry.enabled {
        (INK, Some(SELECTED))
    } else if entry.action == Action::Label {
        (TEXT, None)
    } else if !entry.enabled {
        (DIM, Some(INK))
    } else if entry.action == Action::Apply {
        (SELECTED, Some(BACK))
    } else {
        (TEXT, Some(BACK))
    };
    if let Some(color) = bg {
        fill(primitives, rect, color);
    }
    let mut text = CssRect::new(rect.x + 3., rect.y, rect.width - 6., rect.height);
    if let Some([r, g, b, a]) = entry.preview {
        let palette = matches!(entry.action, Action::Preset(_));
        let w = if palette {
            text.width
        } else {
            text.height.min(44.)
        };
        let swatch = CssRect::new(text.x, text.y + 3., w, (text.height - 6.).max(0.));
        if a < 255 {
            fill(primitives, swatch, PaintColor::Rgba(255, 255, 255, 255));
            fill(
                primitives,
                CssRect::new(swatch.x, swatch.y, w / 2., swatch.height),
                INK,
            );
        }
        fill(primitives, swatch, PaintColor::Rgba(r, g, b, a));
        if palette {
            return;
        }
        text.x += w + 5.;
        text.width -= w + 5.;
    }
    // Bound work even for huge author-provided option labels. Do not
    // interpret control characters or extra lines as browser UI.
    let s: String = entry
        .label
        .chars()
        .take(256)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let size = (cell.height * 0.52).clamp(9., if cell.width < 96. { 12. } else { 14. });
    label(primitives, &s, text, size, fg, true);
}

/// Retain shaped chrome over media frames and animations until the picker
/// state or viewport changes. The window owns the interaction, never the DOM.
pub struct Dialog {
    picker: Picker,
    generation: u64,
    retained: Option<(CssRect, Vec<Primitive>)>,
}

impl Dialog {
    pub fn new(request: Request, generation: u64) -> Self {
        Self {
            picker: Picker::new(request),
            generation,
            retained: None,
        }
    }
    pub fn target(&self) -> Target {
        self.picker.target()
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn hit(&self, viewport: CssRect, point: CssPoint) -> Action {
        Geometry::new(viewport, self.picker.rows.len()).hit(&self.picker, point)
    }
    pub fn activate(&mut self, action: Action) -> Outcome {
        self.retained = None;
        self.picker.activate(action)
    }
    pub fn key(&mut self, input: &KeyInput, text: Option<&str>) -> Outcome {
        if input.state == KeyState::Released || input.composing {
            return Outcome::Continue;
        }
        let text = if input.modifiers.control || input.modifiers.alt || input.modifiers.meta {
            None
        } else {
            text
        };
        self.retained = None;
        self.picker
            .key(input.key.dom_name(), text, input.modifiers.shift)
    }
    pub fn insert(&mut self, text: &str) {
        self.retained = None;
        self.picker.key("", Some(text), false);
    }
    pub fn page(&mut self, down: bool) -> Outcome {
        self.retained = None;
        self.picker
            .key(if down { "PageDown" } else { "PageUp" }, None, false)
    }
    pub fn paint(&mut self, scene: &mut Scene) {
        let viewport = scene.content_viewport;
        if let Some((rect, commands)) = &self.retained
            && *rect == viewport
        {
            scene.primitives.extend_from_slice(commands);
            return;
        }
        let g = Geometry::new(viewport, self.picker.rows.len());
        let mut commands = Vec::new();
        fill(&mut commands, viewport, PaintColor::Rgba(0, 0, 10, 76));
        paint_menu_panel(
            &mut commands,
            g.panel,
            &self
                .picker
                .request
                .definition
                .input_type
                .to_ascii_uppercase(),
            "Tab / arrows    Enter chooses    Esc cancels",
        );
        for (r, row) in self.picker.rows.iter().enumerate() {
            for (c, e) in row.iter().enumerate() {
                paint_entry(
                    &mut commands,
                    g.cell(r, c, row.len()),
                    e,
                    self.picker.focus == e.action,
                );
            }
        }
        scene.primitives.extend_from_slice(&commands);
        self.retained = Some((viewport, commands));
    }
    /// Drop prompts on document replacement. Never send a stale arena ID
    /// into a different page, even if its new control has the same ID.
    pub fn sync(slot: &mut Option<Self>, controller: &mut BrowserController) -> bool {
        let generation = controller.document_generation();
        let stale = slot.as_ref().is_some_and(|p| p.generation != generation);
        if stale {
            *slot = None;
        }
        let Some(request) = controller.take_input_picker() else {
            return stale;
        };
        Self::finish(slot, controller, Outcome::Cancel);
        if let Target::Live(node) = request.target {
            controller.handle_action(UserAction::PickerOpen { node, open: true });
        }
        *slot = Some(Self::new(request, generation));
        true
    }
    /// A live page receives commands in order. For static pages, hand
    /// the chosen value to the owner of the script-free form instead.
    pub fn finish(
        slot: &mut Option<Self>,
        controller: &mut BrowserController,
        outcome: Outcome,
    ) -> Option<(usize, usize, String)> {
        if outcome == Outcome::Continue {
            return None;
        }
        let dialog = slot.take()?;
        if dialog.generation != controller.document_generation() {
            return None;
        }
        match dialog.target() {
            Target::Live(node) => {
                controller.handle_action(UserAction::PickerOpen { node, open: false });
                if let Outcome::Commit(choice) = outcome {
                    controller.handle_action(UserAction::PickValue {
                        node,
                        choice: Box::new(choice),
                    });
                }
            }
            Target::Field { form, field } => {
                if let Outcome::Commit(Choice::Input { value, .. }) = outcome {
                    return Some((form, field, value));
                }
            }
        }
        None
    }
}
