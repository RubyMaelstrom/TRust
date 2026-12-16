//! WebVTT 0648025 #processing-model and #processing-cue-settings.
//! Layout is in video-local CSS pixels. All tracks share one collision
//! space. Paint stays inside the replaced element's clip, transforms and
//! compositing effects, separate from the browser's controls and hit tests.

use super::{
    Viewport,
    flow::{Frag, FragKind},
    graphics, session,
};
use crate::dom::{
    Dom, NodeId,
    captions::{Captions, Context, Cue, Region, Rules},
};
use crate::render::{Affine2d, CssRect, DisplayCommand as Cmd, PaintColor, PaintShape};
use rustc_hash::FxHashMap;
use url::Url;

#[derive(Default)]
pub(crate) struct Display {
    key: Option<([u64; 3], u64, f32, f32, f32)>,
    valid: bool,
    pub(super) images: Vec<(String, Option<(u32, u32)>)>,
    region_tails: FxHashMap<u64, u64>,
    placed: FxHashMap<u64, CssRect>,
    commands: Vec<Cmd>,
}

impl Display {
    pub(crate) fn retained_bytes(&self) -> usize {
        self.images.iter().map(|(s, _)| s.capacity()).sum::<usize>()
            + self.commands.capacity() * std::mem::size_of::<Cmd>()
            + self.placed.capacity() * std::mem::size_of::<(u64, CssRect)>()
            + self.region_tails.capacity() * std::mem::size_of::<(u64, u64)>()
    }

    pub(crate) fn retain(&mut self, previous: &Captions, next: &Captions) {
        // A continuing cue keeps its display state. Retiring one line
        // need not send the line above it jumping downwards.
        self.valid = false;
        self.commands.clear();
        if next.tracks.is_empty() {
            self.region_tails.clear();
            self.images.clear();
        }
        self.placed.retain(|key, _| {
            previous.tracks.iter().any(|old| {
                let Some(cue) = old.cues.iter().find(|c| c.key == *key) else {
                    return false;
                };
                next.tracks.iter().any(|new| {
                    new.ordinal == old.ordinal
                        && new.language == old.language
                        && new.styles == old.styles
                        && new.cues.contains(cue)
                })
            })
        });
    }

    pub(super) fn append(
        &mut self,
        context: &Context<'_>,
        base: &Url,
        data: &Captions,
        reserved: f32,
        images: &super::ImageSizes,
        out: &mut Vec<Cmd>,
    ) {
        let w = context.width;
        let h = context.height;
        if w <= 0. || h <= 0. || data.tracks.is_empty() {
            return;
        }
        let key = (
            context.page.presentation_style_key(),
            crate::font_system::page_font_epoch(),
            w,
            h,
            reserved,
        );
        if self.key != Some(key) {
            self.key = Some(key);
            self.placed.clear();
            self.region_tails.clear();
            self.valid = false;
        }
        if !self.valid
            || self
                .images
                .iter()
                .any(|(source, size)| images.get(source).copied() != *size)
        {
            self.images.clear();
            self.layout(context, base, data, reserved, images);
            self.valid = true;
        }
        out.extend_from_slice(&self.commands);
    }
}

#[derive(Debug, Clone, Copy)]
struct Settings {
    rtl: bool,
    vertical: bool,
    origin: f32,
    inline: f32,
    line: f64,
    anchor: f32,
    position: f32,
}

impl Settings {
    fn new(cue: &Cue, ordinal: u32, length: f32) -> Self {
        let mut text = String::new();
        for part in &cue.nodes {
            if part.1 == "text" {
                text.push_str(&part.3);
                if part.3.contains('\n') {
                    break;
                }
            }
        }
        let rtl = unicode_bidi::BidiInfo::new(text.split('\n').next().unwrap_or_default(), None)
            .paragraphs
            .first()
            .is_some_and(|p| p.level.is_rtl());
        let position = cue
            .position
            .unwrap_or(match cue.align.as_str() {
                "left" => 0.,
                "right" => 100.,
                _ => 50.,
            })
            .clamp(0., 100.)
            / 100.;
        let anchor = match cue.position_align.as_str() {
            "line-left" => 0.,
            "line-right" => 1.,
            "center" => 0.5,
            _ => match cue.align.as_str() {
                "left" => 0.,
                "right" => 1.,
                "start" if !rtl => 0.,
                "end" if rtl => 0.,
                "start" | "end" => 1.,
                _ => 0.5,
            },
        };
        let limit = if anchor == 0. {
            1. - position
        } else if anchor == 1. {
            position
        } else {
            2. * position.min(1. - position)
        };
        let inline = (cue.size.clamp(0., 100.) / 100.).min(limit) * length;
        let origin = position * length - anchor * inline;
        let line = if cue.snap {
            cue.line.unwrap_or(-f64::from(ordinal.max(1)))
        } else {
            cue.line
                .filter(|n| (0.0..=100.0).contains(n))
                .unwrap_or(100.)
        };
        Self {
            rtl,
            vertical: !cue.vertical.is_empty(),
            origin,
            inline,
            line,
            anchor,
            position,
        }
    }
}

// CSS Writing Modes 4 #vertical-orientations, UAX #50 rev. 35 §3.2.1.
// The outer transform turns the entire inline axis clockwise. Counter-rotate
// only upright clusters, retaining marks on their base and leaving Latin
// sequences, joining forms, ligatures and decoration geometry intact.
fn upright(text: &str) -> bool {
    use icu_properties::{
        CodePointMapData,
        props::{GeneralCategory, VerticalOrientation},
    };
    let Some(first) = text.chars().next() else {
        return false;
    };
    CodePointMapData::<VerticalOrientation>::new().get(first) != VerticalOrientation::Rotated
        || text.chars().skip(1).any(|c| {
            CodePointMapData::<GeneralCategory>::new().get(c) == GeneralCategory::EnclosingMark
        })
}

fn orient_text(command: Cmd, combine: bool, out: &mut Vec<Cmd>) {
    let Cmd::GlyphRun {
        origin, ref shaped, ..
    } = command
    else {
        out.push(command);
        return;
    };
    let vertical = |c: &crate::text::Cluster| upright(&shaped.text[c.text_range.clone()]);
    if !combine && !shaped.clusters.iter().any(vertical) {
        out.push(command);
        return;
    }
    let mut ranges: Vec<(f32, f32, bool)> = Vec::new();
    if combine {
        ranges.push((0., shaped.advance, true));
    } else {
        let mut clusters: Vec<_> = shaped.clusters.iter().filter(|c| c.advance > 0.).collect();
        clusters.sort_by(|a, b| a.x.total_cmp(&b.x));
        for c in clusters {
            let end = c.x + c.advance;
            if vertical(c) {
                ranges.push((c.x, end, true));
            } else if let Some((_, last, false)) = ranges.last_mut() {
                *last = end;
            } else {
                ranges.push((c.x, end, false));
            }
        }
    }
    // Use the existing cluster slicing for small pieces; bisect unusually
    // long unwrapped runs to keep processing subquadratic.
    if ranges.len() > 32 {
        let mid = ranges[ranges.len() / 2].0;
        if mid > 0. && mid < shaped.advance {
            for (from, to) in [(0., mid), (mid, shaped.advance)] {
                let mut child = command.clone();
                if let Cmd::GlyphRun {
                    origin,
                    shaped: part,
                    ..
                } = &mut child
                {
                    origin.x += from;
                    *part = shaped.visual_range(from, to);
                }
                orient_text(child, false, out);
            }
            return;
        }
    }
    for (from, to, upright) in ranges {
        let mut part = command.clone();
        let Cmd::GlyphRun {
            origin: point,
            shaped: run,
            ..
        } = &mut part
        else {
            unreachable!()
        };
        point.x += from;
        if from > 0. || to < shaped.advance {
            *run = shaped.visual_range(from, to);
        }
        if upright {
            let x = origin.x + (from + to) * 0.5;
            let y = origin.y + shaped.line_height * 0.5;
            let scale = if combine {
                let em = shaped
                    .runs
                    .first()
                    .map_or(shaped.line_height, |r| r.font_size);
                (em / (to - from).max(0.001)).min(1.)
            } else {
                1.
            };
            out.push(Cmd::PushTransform(Affine2d([
                0.,
                -scale,
                1.,
                0.,
                x - y,
                y + scale * x,
            ])));
        }
        out.push(part);
        if upright {
            out.push(Cmd::PopTransform);
        }
    }
}

struct Lines {
    commands: Vec<Cmd>,
    extent: f32,
    step: f32,
}

/// WebVTT #obtaining-css-boxes. Use the same line breaker, bidi algorithm,
/// font metrics, ruby boxes and display-list generator as the page. Only
/// raster operations leave this isolated tree; no page hits or link targets.
fn shape(
    tree: &Dom,
    vertical: &str,
    video: NodeId,
    base: &Url,
    viewport: Viewport,
    images: &super::ImageSizes,
    requests: &mut Vec<(String, Option<(u32, u32)>)>,
) -> Option<Lines> {
    fn first_line(f: &Frag) -> Option<f32> {
        match &f.kind {
            FragKind::Line(_) if f.h > 0. => Some(f.h),
            _ => f.children.iter().find_map(first_line),
        }
    }
    session::with_layout(
        tree,
        base,
        viewport,
        &[],
        &Default::default(),
        images,
        |result| {
            let mut layout = result?;
            let step = first_line(&layout.root)?;
            let extent = layout.root.h;
            if vertical == "lr" {
                for child in &mut layout.root.children {
                    let shift = extent - 2. * child.y - child.h;
                    super::flow::Flow::offset_frag(child, 0., shift);
                }
            }
            let (paint, _, _) = graphics::paint(
                tree,
                base,
                images,
                &layout.root,
                &layout.fixed,
                &layout.top_layer,
                layout.flow_bottom,
                viewport.width,
                viewport.height,
            );
            for request in paint.image_requests {
                let size = images.get(&request.source).copied();
                requests.push((request.source, size));
            }
            let mut commands = Vec::with_capacity(paint.primitives.len());
            for mut command in paint.primitives {
                match &mut command {
                    Cmd::GlyphRun {
                        node,
                        link,
                        selection,
                        ..
                    } => {
                        let combine = !vertical.is_empty()
                            && *node != super::NO_NODE
                            && tree.is_valid(*node)
                            && tree
                                .computed_value(*node, "text-combine-upright")
                                .as_deref()
                                == Some("all");
                        *node = video;
                        *link = None;
                        *selection = Default::default();
                        if !vertical.is_empty() {
                            orient_text(command, combine, &mut commands);
                            continue;
                        }
                    }
                    Cmd::Image { node, link, .. } => {
                        *node = video;
                        *link = None;
                    }
                    Cmd::Fill { .. }
                    | Cmd::Stroke { .. }
                    | Cmd::FillRect { .. }
                    | Cmd::FillPolygon { .. }
                    | Cmd::Shadow { .. }
                    | Cmd::PushClip(_)
                    | Cmd::PopClip
                    | Cmd::PushLayer(_)
                    | Cmd::PopLayer
                    | Cmd::PushTransform(_)
                    | Cmd::PopTransform => {}
                    _ => continue,
                }
                commands.push(command);
            }
            Some(Lines {
                commands,
                extent,
                step,
            })
        },
    )
}

struct Boxed<'a> {
    settings: Settings,
    cue: &'a Cue,
    lines: Lines,
}

fn overlaps(a: CssRect, b: CssRect) -> bool {
    const EPS: f32 = 1.0 / 1024.;
    a.x + EPS < b.x + b.width
        && b.x + EPS < a.x + a.width
        && a.y + EPS < b.y + b.height
        && b.y + EPS < a.y + a.height
}

fn fits(rect: CssRect, view: CssRect, reserved: &[CssRect]) -> bool {
    const EPS: f32 = 1.0 / 1024.;
    rect.x >= -EPS
        && rect.y >= -EPS
        && rect.x + rect.width <= view.width + EPS
        && rect.y + rect.height <= view.height + EPS
        && !reserved.iter().any(|&r| overlaps(r, rect))
}

/// Percentage placement. The closest point in the free space either has
/// the requested x coordinate, or touches an edge of an obstacle or the
/// viewport. At each x, merge the excluded y intervals. Avoid pixel scans
/// (and cubic searches over pairs of corners on densely captioned video).
fn closest(rect: CssRect, view: CssRect, reserved: &[CssRect]) -> CssRect {
    if fits(rect, view, reserved) || rect.width > view.width || rect.height > view.height {
        return rect;
    }
    let right = view.width - rect.width;
    let bottom = view.height - rect.height;
    let mut best = None;
    let mut spans = Vec::with_capacity(reserved.len());
    let mut xs = vec![rect.x.clamp(0., right), 0., right];
    for r in reserved {
        xs.extend([r.x - rect.width, r.x + r.width]);
    }
    xs.sort_by(f32::total_cmp);
    xs.dedup();
    for x in xs {
        if !(0.0..=right).contains(&x) {
            continue;
        }
        spans.clear();
        for r in reserved {
            if x < r.x + r.width - 0.0001 && r.x < x + rect.width - 0.0001 {
                spans.push((r.y - rect.height, r.y + r.height));
            }
        }
        spans.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut start = 0f32;
        for &(a, b) in spans.iter().chain(std::iter::once(&(bottom, bottom))) {
            if start <= a && start <= bottom {
                let y = rect.y.clamp(start, a.min(bottom));
                let candidate = ((x - rect.x).hypot(y - rect.y), y, x);
                if best.is_none_or(|prev| candidate < prev) {
                    best = Some(candidate);
                }
            }
            start = start.max(b);
        }
    }
    best.map_or(rect, |(_, y, x)| CssRect { x, y, ..rect })
}

impl Boxed<'_> {
    fn place(&self, view: CssRect, occupied: &[CssRect]) -> Option<CssRect> {
        let Self {
            settings: s,
            lines,
            cue,
            ..
        } = self;
        let full = if s.vertical { view.width } else { view.height };
        let extent = lines.extent;
        let at = |p| {
            if s.vertical {
                CssRect::new(p, s.origin, extent, s.inline)
            } else {
                CssRect::new(s.origin, p, s.inline, extent)
            }
        };
        if !cue.snap {
            let align = match cue.line_align.as_str() {
                "center" => 0.5,
                "end" => 1.,
                _ => 0.,
            };
            return Some(closest(
                at(full * (s.line as f32 / 100.) - extent * align),
                view,
                occupied,
            ));
        }
        if lines.step <= 0. {
            return Some(at(0.));
        }
        if extent > full + 0.001 {
            return None;
        }
        // #processing-cue-settings: round, adjust for vertical-rl, try
        // the specified direction, then switch direction exactly once.
        // Skip straight to the reachable part of the line lattice, even
        // for a script-supplied line such as Number.MAX_VALUE.
        let mut line = (s.line + 0.5).floor();
        let mut origin = 0.;
        if cue.vertical == "rl" {
            line = -(line + 1.);
            origin = lines.step - extent;
        }
        let negative = line < 0.;
        if negative {
            origin += full;
        }
        let lo = ((-origin - 0.0001) / lines.step).ceil() as f64;
        let hi = ((full - extent - origin + 0.0001) / lines.step).floor() as f64;
        for backwards in [negative, !negative] {
            let mut row = if backwards {
                line.min(hi)
            } else {
                line.max(lo)
            };
            // Every jump clears at least one colliding box for the rest
            // of this sweep. No dependence on absurd font sizes or lines.
            for _ in 0..=occupied.len() {
                if row < lo || row > hi {
                    break;
                }
                let rect = at(origin + row as f32 * lines.step);
                let Some(block) = occupied.iter().find(|&&r| overlaps(rect, r)) else {
                    if fits(rect, view, &[]) {
                        return Some(rect);
                    }
                    break;
                };
                let (start, size) = if s.vertical {
                    (block.x, block.width)
                } else {
                    (block.y, block.height)
                };
                row = if backwards {
                    (row - 1.).min(((start - extent - origin + 0.0001) / lines.step).floor() as f64)
                } else {
                    (row + 1.).max(((start + size - origin - 0.0001) / lines.step).ceil() as f64)
                };
            }
        }
        None
    }

    fn paint(self, rect: CssRect, commands: &mut Vec<Cmd>) {
        // A vertical inline axis runs top-to-bottom. The common horizontal
        // shaping path lays the inline axis in x. Position in the video
        // while retaining clockwise glyph orientation.
        let transform = if self.settings.vertical {
            Affine2d([0., 1., -1., 0., rect.x + rect.width, rect.y])
        } else {
            Affine2d::translate(rect.x, rect.y)
        };
        commands.push(Cmd::PushTransform(transform));
        commands.extend(self.lines.commands);
        commands.push(Cmd::PopTransform);
    }
}

/// WebVTT #processing-model, scrolling regions. Only the region contents
/// move. The clip and region backdrop stay fixed. An ordinary finite CSS
/// transition lets the compositor sleep as soon as it reaches the final top.
fn roll_up(start_seconds: f32, delta: f32) -> crate::render::CssAnimationScope {
    use crate::core::CssPoint;
    use crate::render::{CssAnimationPoint, CssAnimationScope, CssPaintAnimation};
    CssAnimationScope {
        composition: None,
        animations: vec![CssPaintAnimation {
            name: String::new(),
            duration_seconds: 0.433,
            delay_seconds: 0.,
            iteration_count: Some(1.),
            direction: "normal".into(),
            fill_mode: "none".into(),
            timing_function: "ease".into(),
            running: true,
            start_seconds,
            hold_seconds: None,
            position: vec![
                CssAnimationPoint {
                    offset: 0.,
                    value: CssPoint::new(0., delta),
                },
                CssAnimationPoint {
                    offset: 1.,
                    value: CssPoint::default(),
                },
            ],
            transform: Vec::new(),
            transform_origin: CssPoint::default(),
            transform_origin_z: 0.,
            individual_transform: crate::render::matrix3d::IDENTITY,
            static_transform: Affine2d::IDENTITY,
            static_opacity: 1.,
            opacity: Vec::new(),
        }],
    }
}

struct Group<'a> {
    region: &'a Region,
    items: Vec<Boxed<'a>>,
    style: crate::dom::cssom::Declarations,
}

impl Group<'_> {
    fn paint(
        self,
        context: &Context<'_>,
        view: CssRect,
        bar: f32,
        previous: Option<u64>,
        commands: &mut Vec<Cmd>,
    ) -> CssRect {
        let r = self.region;
        let width = (r.width / 100.).clamp(0., 1.) * view.width;
        let limit = 0.06 * view.height * r.lines as f32;
        let total = self.items.iter().map(|c| c.lines.extent).sum::<f32>();
        let height = total.min(limit);
        let x = view.width * r.viewport_anchor_x / 100. - width * r.region_anchor_x / 100.;
        let y = view.height * r.viewport_anchor_y / 100. - limit * r.region_anchor_y / 100. + limit
            - height;
        let y = if bar > 0. {
            y.min(view.height - bar - height)
        } else {
            y
        };
        let rect = CssRect::new(x, y, width, height);
        if height <= 0. {
            return rect;
        }
        let color = self
            .style
            .iter()
            .find(|(k, _, _)| k == "background-color")
            .and_then(|(_, value, _)| {
                graphics::resolve_element_color(context.page, context.video, value)
            })
            .unwrap_or(PaintColor::Rgba(0, 0, 0, 204));
        commands.push(Cmd::PushClip(PaintShape::Rect(rect)));
        commands.push(Cmd::FillRect { rect, color });
        let transition = if r.roll_up
            && !crate::dom::reduced_motion_matches(None)
            && let Some(at) =
                previous.and_then(|key| self.items.iter().position(|item| item.cue.key == key))
            && at + 1 < self.items.len()
            && let Some(origin) = context.page.document_timeline_origin()
        {
            let now = ((crate::performance::now_ms() - origin) / 1000.).max(0.) as f32;
            let delta = self.items[at + 1..]
                .iter()
                .map(|c| c.lines.extent)
                .sum::<f32>();
            commands.push(Cmd::BeginCssAnimation(roll_up(now, delta.min(height))));
            true
        } else {
            false
        };
        let mut top = y + height - total;
        for b in self.items {
            let left = x + (b.settings.position - b.settings.anchor) * width;
            let extent = b.lines.extent;
            b.paint(CssRect::new(left, top, width, extent), commands);
            top += extent;
        }
        if transition {
            commands.push(Cmd::EndCssAnimation);
        }
        commands.push(Cmd::PopClip);
        rect
    }
}

impl Display {
    fn layout(
        &mut self,
        context: &Context<'_>,
        base: &Url,
        data: &Captions,
        bar: f32,
        images: &super::ImageSizes,
    ) {
        let (w, h) = (context.width, context.height);
        let view = CssRect::new(0., 0., w, h);
        let mut occupied = Vec::new();
        if bar > 0. {
            occupied.push(CssRect::new(0., h - bar, w, bar));
        }
        let mut groups: Vec<Group<'_>> = Vec::new();
        let mut pending = Vec::new();
        let page_rules = Rules::for_video(context.page, context.video);
        for track in &data.tracks {
            let rules = page_rules.for_track(track, (w, h), context.page.device_pixel_ratio());
            for cue in &track.cues {
                let mut settings = Settings::new(
                    cue,
                    track.ordinal,
                    if cue.vertical.is_empty() { w } else { h },
                );
                let style = cue
                    .region
                    .as_ref()
                    .map(|r| context.region_style(&rules, r))
                    .unwrap_or_default();
                if let Some(region) = &cue.region {
                    settings.inline = region.width / 100. * w;
                    settings.vertical = false;
                }
                let tree = context.tree(&rules, track, cue, settings.inline, settings.rtl, &style);
                let Some(lines) = shape(
                    &tree,
                    if settings.vertical { &cue.vertical } else { "" },
                    context.video,
                    base,
                    Viewport::new(w, h),
                    images,
                    &mut self.images,
                ) else {
                    continue;
                };
                let b = Boxed {
                    settings,
                    cue,
                    lines,
                };
                if let Some(region) = &cue.region {
                    if let Some(group) = groups.iter_mut().find(|g| g.region.key == region.key) {
                        group.items.push(b);
                    } else {
                        groups.push(Group {
                            region,
                            items: vec![b],
                            style,
                        });
                    }
                } else {
                    pending.push(b);
                }
            }
        }
        self.commands.clear();
        let previous = std::mem::take(&mut self.region_tails);
        for group in groups {
            let key = group.region.key;
            if let Some(last) = group.items.last() {
                self.region_tails.insert(key, last.cue.key);
            }
            occupied.push(group.paint(
                context,
                view,
                bar,
                previous.get(&key).copied(),
                &mut self.commands,
            ));
        }
        occupied.extend(self.placed.values().copied());
        for b in pending {
            let key = b.cue.key;
            let rect = if let Some(existing) = self.placed.get(&key) {
                *existing
            } else {
                let Some(rect) = b.place(view, &occupied) else {
                    continue;
                };
                self.placed.insert(key, rect);
                occupied.push(rect);
                rect
            };
            b.paint(rect, &mut self.commands);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue() -> Cue {
        serde_json::from_str(
            r#"{"key":1,"id":"t","vertical":"","snap":true,"lineAlign":"start",
            "positionAlign":"auto","size":100,"align":"center","nodes":[[0,"text","","text",0]]}"#,
        )
        .unwrap()
    }

    fn place(cue: &Cue, occupied: &[CssRect]) -> Option<CssRect> {
        Boxed {
            settings: Settings::new(cue, 1, if cue.vertical.is_empty() { 320. } else { 180. }),
            cue,
            lines: Lines {
                commands: vec![],
                extent: 12.,
                step: 12.,
            },
        }
        .place(CssRect::new(0., 0., 320., 180.), occupied)
    }

    #[test]
    fn webvtt_vertical_orientation_uses_grapheme_clusters_and_animated_regions_settle() {
        assert!(upright("語"));
        assert!(!upright("A"));
        assert!(upright("A\u{20dd}"));
        let scope = roll_up(4., 20.);
        let mut paint = crate::render::PagePaint::default();
        paint.primitives.push(Cmd::BeginCssAnimation(scope));
        paint.primitives.push(Cmd::EndCssAnimation);
        assert!(paint.has_css_animations());
        assert!(paint.css_animation_wake(4.2).is_some());
        assert!(paint.css_animation_wake(4.5).is_none());
    }

    #[test]
    fn webvtt_lines_avoid_controls_in_both_directions_with_bounded_extreme_values() {
        let mut c = cue();
        let bottom = CssRect::new(0., 168., 320., 12.);
        assert_eq!(place(&c, &[]), Some(bottom));
        let bar = CssRect::new(0., 144., 320., 36.);
        let one = place(&c, &[bar]).unwrap();
        assert_eq!(one.y, 132.);
        assert_eq!(place(&c, &[bar, one]).unwrap().y, 120.);
        assert_eq!(place(&c, &[CssRect::new(0., 0., 320., 180.)]), None);
        c.line = Some(f64::MAX);
        assert_eq!(place(&c, &[bar]), Some(one));
        c.line = Some(-f64::MAX);
        assert_eq!(place(&c, &[]).unwrap().y, 0.);
        c.line = Some(0.);
        c.vertical = "rl".into();
        assert_eq!(place(&c, &[]).unwrap().x, 308.);
        c.vertical = "lr".into();
        assert_eq!(place(&c, &[]).unwrap().x, 0.);
        c.line = Some(-1.);
        assert_eq!(place(&c, &[]).unwrap().x, 308.);
    }

    #[test]
    fn webvtt_percentages_use_closest_free_box_and_per_cue_direction() {
        let mut c = cue();
        c.snap = false;
        c.line = Some(50.);
        c.line_align = "center".into();
        c.size = 50.;
        let center = place(&c, &[]).unwrap();
        assert_eq!(center, CssRect::new(80., 84., 160., 12.));
        assert_eq!(place(&c, &[center]), Some(center.translate(0., -12.)));
        c.align = "start".into();
        c.position = Some(25.);
        assert_eq!(place(&c, &[]).unwrap().x, 80.);
        c.nodes[0].3 = "שלום".into();
        assert_eq!(place(&c, &[]).unwrap(), CssRect::new(0., 84., 80., 12.));
        c.line = Some(250.);
        c.line_align = "end".into();
        assert_eq!(place(&c, &[]).unwrap().y, 168.);
    }
}
