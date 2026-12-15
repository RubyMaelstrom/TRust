//! MathML Core, W3C source 66256baa0e71. Independent CSS boxes retain
//! their own styling, hit regions and text-source positions. This module
//! aligns their margin boxes using the alphabetic baseline and math axis.

mod dictionary;
mod fraction;
mod metrics;
mod operator;
mod radical;
mod scripts;
mod stretch;

use super::NO_NODE;
use super::flow::{Flow, Frag, first_baseline};
use super::intrinsic::IMode;
use super::style::{BOTTOM, InlineStyle, LEFT, RIGHT, TOP};
use super::tree::{BoxNode, SharedBox};
use crate::dom::{Dom, NodeId};
use operator::{Class, Operator};
use stretch::Target;

#[derive(Clone, Copy)]
pub(super) struct Inherited {
    op: Operator,
    target: Option<Target>,
}

#[derive(Clone, Debug)]
pub(crate) struct MathBox {
    pub children: Vec<SharedBox>,
    class: Class,
}

impl MathBox {
    pub(super) fn new(dom: &Dom, tag: &str, children: Vec<SharedBox>) -> Self {
        Self {
            class: operator::group(dom, tag, &children),
            children,
        }
    }
    fn spacing(&self, tag: &str) -> bool {
        matches!(tag, "math" | "mtd") || !matches!(self.class, Class::Operator(_))
    }
}

struct Bar {
    start: f32,
    top: f32,
    width: f32,
    thickness: f32,
}

struct Item {
    fragment: Frag,
    anchors: Vec<(NodeId, f32)>,
    margin: [f32; 4],
    width: f32,
    ascent: f32,
    descent: f32,
    op: Operator,
    italic: f32,
    // Logical start and downward baseline offset from the parent.
    start: f32,
    shift: f32,
}

#[derive(Default)]
pub(super) struct Layout {
    pub children: Vec<Frag>,
    pub anchors: Vec<(NodeId, f32)>,
    pub width: f32,
    pub height: f32,
    pub baseline: f32,
}

#[derive(Clone, Copy, Default)]
struct Size {
    width: f32,
    ascent: f32,
    descent: f32,
}

fn row(items: &mut [Item], space: bool) -> Size {
    let mut size = Size::default();
    for item in items {
        if space {
            size.width += item.op.before;
        }
        item.start = size.width;
        size.width += item.width;
        if space {
            size.width += item.op.after;
        }
        size.ascent = size.ascent.max(item.ascent);
        size.descent = size.descent.max(item.descent);
    }
    size
}

impl Flow<'_> {
    pub(super) fn math_width(&self, b: &BoxNode, m: &MathBox, ctx: &InlineStyle) -> f32 {
        let name = self.dom.tag_name(b.node).unwrap_or("mrow");
        let operators = operator::row(self.dom, name, &m.children, self.vp);
        let contribution = |(child, op): (&SharedBox, &Operator)| {
            let mut w = self.contribution(child, IMode::Max, ctx, None);
            if op.core == Some(child.node)
                && ((!op.inline && op.stretchy) || op.large)
                && child.style.width.resolve(None).is_none()
                && crate::text::cell_metrics().is_none()
            {
                let text = self.dom.text_content(child.node);
                if text.chars().count() == 1 {
                    let here =
                        InlineStyle::for_box(self.dom, child.node, &child.style, ctx, self.base);
                    let glyph =
                        crate::text::shape_directed(&text, &here.text_style(), child.style.rtl);
                    w += (stretch::preferred(&glyph) - glyph.advance).max(0.);
                }
            }
            w
        };
        if name == "mfrac" && m.children.len() == 2 {
            return m
                .children
                .iter()
                .zip(&operators)
                .map(contribution)
                .fold(0., f32::max);
        }
        if let Some(scripts) = scripts::resolve(self.dom, b, m, name, &operators) {
            let widths = m
                .children
                .iter()
                .zip(&operators)
                .map(contribution)
                .collect::<Vec<_>>();
            return metrics::with_font(ctx, |font| scripts.width(&widths, font));
        }
        if name == "mroot" && m.children.len() == 2 {
            let index = contribution((&m.children[1], &operators[1]));
            return contribution((&m.children[0], &operators[0]))
                + radical::width(ctx, b.style.rtl, Some(index));
        }
        let spacing = m.spacing(name);
        let base = if name == "msqrt" {
            radical::width(ctx, b.style.rtl, None)
        } else {
            0.
        };
        base + m
            .children
            .iter()
            .zip(&operators)
            .map(|(child, op)| {
                contribution((child, op)) + if spacing { op.before + op.after } else { 0. }
            })
            .sum::<f32>()
            .max(0.)
    }

    fn math_item(
        &self,
        b: &BoxNode,
        ctx: &InlineStyle,
        op: Operator,
        target: Option<Target>,
        basis: f32,
        def_h: Option<f32>,
    ) -> Item {
        let style = &b.style;
        let (margin, _) = self.margins_of(style, basis);
        let edges = [TOP, RIGHT, BOTTOM, LEFT].map(|i| self.pad(style, i, basis) + style.border[i]);
        let natural = self.contribution(b, IMode::Max, ctx, def_h);
        let edge = edges[LEFT] + edges[RIGHT];
        let size = |v: f32| {
            if style.border_box {
                (v - edge).max(0.)
            } else {
                v.max(0.)
            }
        };
        let mut width = style.width.resolve(Some(basis)).map_or(
            (natural - edge - margin[LEFT] - margin[RIGHT]).max(0.),
            size,
        );
        if let Some(v) = style.max_width.resolve(Some(basis)) {
            width = width.min(size(v));
        }
        if let Some(v) = style.min_width.resolve(Some(basis)) {
            width = width.max(size(v));
        }
        let h = |v| self.height_value(v, b, edges[TOP], edges[BOTTOM], def_h, basis);
        let min = h(&style.min_height).unwrap_or(0.);
        let max = h(&style.max_height).unwrap_or(f32::INFINITY).max(min);
        let forced = h(&style.height).map(|v| v.clamp(min, max));
        let layout = |height| {
            if op.core.is_some() && op.core != Some(b.node) {
                self.math_wrapper(b, width, basis, height, ctx, Inherited { op, target })
            } else {
                self.item_frag(b, width, basis, height, ctx)
            }
        };
        let (mut fragment, mut anchors) = layout(forced);
        let used = (fragment.h - edges[TOP] - edges[BOTTOM]).max(0.);
        if forced.is_none() && !(min..=max).contains(&used) {
            (fragment, anchors) = layout(Some(used.clamp(min, max)));
        }
        let ink = if b.node != NO_NODE
            && self.dom.namespace_uri(b.node) == Some(crate::dom::mathml::NS)
            && matches!(
                self.dom.tag_name(b.node),
                Some("mi" | "mn" | "mo" | "mtext" | "ms")
            )
            && matches!(
                self.dom.effective_display(b.node).as_deref(),
                Some("block math" | "inline math")
            ) {
            let auto_height = forced.is_none() && min == 0. && max.is_infinite();
            let auto_width = style.width.resolve(Some(basis)).is_none()
                && style.max_width.resolve(Some(basis)).is_none()
                && style.min_width.resolve(Some(basis)).unwrap_or(0.) == 0.;
            stretch::apply(
                self,
                b,
                op,
                target,
                &mut fragment,
                edges,
                [auto_width, auto_height],
            )
            .or_else(|| metrics::ink(&mut fragment, edges, auto_height))
        } else {
            None
        };
        let baseline = if self.dom.tag_name(b.node) == Some("mtable") {
            fragment.h * 0.5 + metrics::with_font(ctx, |m| m.axis)
        } else {
            first_baseline(&fragment).unwrap_or(fragment.h - edges[BOTTOM])
        };
        let ascent = baseline + margin[TOP];
        let descent = fragment.h - baseline + margin[BOTTOM];
        Item {
            width: fragment.w + margin[LEFT] + margin[RIGHT],
            ascent,
            descent,
            fragment,
            anchors,
            margin,
            op,
            italic: ink.map_or(0., |(_, i)| i),
            start: 0.,
            shift: 0.,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn math_layout(
        &self,
        b: &BoxNode,
        m: &MathBox,
        ctx: &InlineStyle,
        width: f32,
        def_h: Option<f32>,
        [x, y]: [f32; 2],
        inherited: Option<Inherited>,
    ) -> Layout {
        let id = b.node;
        let name = self.dom.tag_name(id).unwrap_or("mrow");
        let length = |attr| operator::length(self.dom, id, attr, self.vp, None);
        if name == "mspace" {
            return Layout {
                width,
                baseline: length("height").unwrap_or(0.).max(0.),
                height: def_h.unwrap_or(0.),
                ..Default::default()
            };
        }
        let mut ops = operator::row(self.dom, name, &m.children, self.vp);
        if let Some(pass) = inherited
            && let Some(op) = ops.iter_mut().find(|o| o.core == pass.op.core)
        {
            *op = pass.op;
        }
        let script = scripts::resolve(self.dom, b, m, name, &ops);
        // MathML Core #algorithm-for-stretching-operators-along-the-block-axis
        // and #algorithm-for-stretching-operators-along-the-inline-axis.
        // Defer a stretchy operand until the non-stretchy ones have supplied
        // its target. Only an all-stretchy row needs two passes.
        let inline = matches!(script, Some(scripts::Scripts::Limits(..)));
        let block = script.is_none()
            && inherited.is_none()
            && !(matches!(name, "mfrac" | "mroot") && m.children.len() == 2);
        let stretches = |op: &Operator| {
            op.stretchy
                && (if op.inline { inline } else { block })
                && !inherited.is_some_and(|p| p.op.core == op.core)
        };
        let all = ops.iter().all(stretches);
        let zero = if inline {
            Target::Inline(0.)
        } else {
            Target::Block(0., 0.)
        };
        let mut measure = Size::default();
        let mut items: Vec<_> = m
            .children
            .iter()
            .zip(&ops)
            .map(|(child, op)| {
                let target = if stretches(op) {
                    if !all {
                        return None;
                    }
                    Some(zero)
                } else {
                    inherited
                        .filter(|p| p.op.core == op.core)
                        .and_then(|p| p.target)
                };
                let item = self.math_item(child, ctx, *op, target, width, def_h);
                measure.width = measure.width.max(item.width);
                measure.ascent = measure.ascent.max(item.ascent);
                measure.descent = measure.descent.max(item.descent);
                Some(item)
            })
            .collect();
        let target = if inline {
            Target::Inline(measure.width)
        } else {
            Target::Block(measure.ascent, measure.descent)
        };
        for ((slot, child), op) in items.iter_mut().zip(&m.children).zip(&ops) {
            if stretches(op) {
                *slot = Some(self.math_item(child, ctx, *op, Some(target), width, def_h));
            }
        }
        let mut items: Vec<_> = items.into_iter().map(Option::unwrap).collect();
        let mut surd = None;
        let (mut size, bar) = if name == "mfrac"
            && let [n, d] = items.as_mut_slice()
        {
            fraction::fraction(self, id, ctx, n, d)
        } else if name == "msqrt" || (name == "mroot" && items.len() == 2) {
            let (size, bar, glyph) = radical::layout(self.dom, b, ctx, &mut items, name == "mroot");
            surd = Some(glyph);
            (size, Some(bar))
        } else if let Some(kind) = script {
            (
                metrics::with_font(ctx, |font| kind.layout(self.dom, id, &mut items, font)),
                None,
            )
        } else {
            (row(&mut items, m.spacing(name)), None)
        };
        // A preferred size reserves the widest vertical construction.
        // A nested automatic operand uses the glyph actually chosen. A
        // table cell or an outer block keeps the track / containing width.
        let width = if !matches!(name, "math" | "mtd")
            && b.style.width.is_auto()
            && b.style.contained_intrinsic_width().is_none()
            && b.style.max_width.resolve(Some(width)).is_none()
            && b.style.min_width.resolve(Some(width)).unwrap_or(0.) == 0.
            && self
                .dom
                .parent_flat(id)
                .is_some_and(|p| self.dom.namespace_uri(p) == Some(crate::dom::mathml::NS))
        {
            size.width.max(0.)
        } else {
            width
        };
        let mut lead = 0.;
        if name == "mpadded" {
            size.ascent = length("height").unwrap_or(size.ascent).max(0.);
            size.descent = length("depth").unwrap_or(size.descent).max(0.);
            lead = length("lspace").unwrap_or(0.).max(0.);
            let rise = length("voffset").unwrap_or(0.);
            for item in &mut items {
                item.shift -= rise;
            }
        } else if matches!(script, Some(scripts::Scripts::Limits(..)))
            || (name == "mfrac" && items.len() == 2)
            || (name == "math" && self.dom.effective_display(id).as_deref() == Some("block math"))
            || (name == "mtd"
                && self
                    .dom
                    .computed_value_resolved(id, "text-align")
                    .as_deref()
                    == Some("center"))
        {
            lead = (width - size.width) * 0.5;
        }
        let mut layout = Layout {
            width,
            children: Vec::with_capacity(items.len()),
            anchors: Vec::new(),
            height: (size.ascent + size.descent).max(0.),
            baseline: size.ascent,
        };
        let left = |start: f32, w: f32| {
            x + if b.style.rtl {
                width - start - lead - w
            } else {
                start + lead
            }
        };
        if let Some(mut sign) = surd {
            sign.x = left(sign.x, sign.w);
            sign.y += y;
            layout.children.push(sign);
        }
        if let Some(bar) = bar
            && bar.width > 0.
            && bar.thickness > 0.
        {
            layout.children.push(Frag {
                x: left(bar.start, bar.width),
                y: y + bar.top,
                w: bar.width,
                h: bar.thickness,
                kind: super::flow::FragKind::MathBar(id),
                ..Frag::empty()
            });
        }
        for (child, mut item) in m.children.iter().zip(items) {
            let (dx, dy) = self.paint_offset(&child.style, width, def_h, &mut item.fragment);
            let dx = left(item.start, item.width) + item.margin[LEFT] + dx;
            let dy = y + size.ascent + item.shift - item.ascent + item.margin[TOP] + dy;
            Self::offset_frag(&mut item.fragment, dx, dy);
            if child.node != NO_NODE {
                layout.anchors.push((child.node, item.fragment.y));
            }
            layout.children.push(item.fragment);
            layout
                .anchors
                .extend(item.anchors.into_iter().map(|(node, top)| (node, top + dy)));
        }
        layout
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        core::CssSize,
        layout2::{Viewport, lay_out_graphical},
        render::headless::render_paint,
    };
    use url::Url;

    fn measure(html: &str) -> (Dom, crate::layout2::GraphicalLayout) {
        let dom = Dom::parse_document(html);
        let page = lay_out_graphical(
            &dom,
            &Url::parse("https://example.test/").unwrap(),
            Viewport::new(480., 320.),
            &[],
            &Default::default(),
            &Default::default(),
        );
        (dom, page)
    }

    #[test]
    fn mathml_rows_resolve_spacing_at_the_core_operator_and_align_depths() {
        let (dom, page) = measure(
            r#"<!doctype html><body style="margin:0">
         <math id=m style="font-size:18px">
           <mspace id=x width="12px" height="9px" depth="2px"/>
           <mrow><mo id=op lspace="50%" rspace="1em">+</mo></mrow>
           <mspace id=y width="15px" height="5px" depth="7px"/>
         </math><math dir=rtl><mn id=a>1</mn><mo>+</mo><mi id=b>x</mi></math>"#,
        );
        let r = |id| page.boxes[&dom.get_by_id(id).unwrap()];
        assert_eq!(r("x").height, 11.);
        assert_eq!(r("y").height, 12.);
        assert!((r("x").top + 9. - r("y").top - 5.).abs() < 0.01);
        assert!((r("op").left - r("x").left - 14.).abs() < 0.01);
        assert!((r("y").left - r("op").left - r("op").width - 18.).abs() < 0.01);
        assert!(r("a").left > r("b").left);
    }

    #[test]
    fn mathml_fraction_rule_uses_current_color_and_stacks_both_children() {
        let (dom, page) = measure(
            r#"<!doctype html><body style="margin:0;background:white">
        <math display=block><mfrac id=f linethickness="4px" style="color:#00a000">
         <mspace id=n width="40px" height="10px" depth="3px"/>
         <mspace id=d width="20px" height="11px" depth="2px"/>
        </mfrac></math>"#,
        );
        let r = |id| page.boxes[&dom.get_by_id(id).unwrap()];
        assert_eq!(r("f").width, 42.);
        assert_eq!(r("n").left, 220.);
        assert_eq!(r("d").left, 230.);
        assert!(r("n").top + r("n").height + 4. <= r("d").top);
        let pixels = render_paint(&page.paint, CssSize::new(480., 320.))
            .unwrap()
            .pixels;
        let green = (0..320)
            .filter(|y| {
                let i = (y * 480 + 240) * 4;
                pixels[i + 1] > 120 && pixels[i] < 80 && pixels[i + 2] < 80
            })
            .count();
        assert!((3..=4).contains(&green), "green rows {green}");
    }

    #[test]
    fn mathml_scripts_distinguish_limits_movable_indices_and_prescripts() {
        let (dom, page) = measure(
            r#"<!doctype html>
         <math display=block><munderover><mspace id=b width="25px" height="18px"/>
           <mspace id=u width="5px" height="8px"/><mspace id=o width="9px" height="9px"/>
         </munderover></math>
         <math><mover><mo id=s movablelimits="true">∑</mo><mn id=t>3</mn></mover>
         <mmultiscripts><mspace id=m width="22px" height="14px"/><mn id=r>4</mn><none/>
          <mprescripts/><none/><mn id=l>2</mn>
         </mmultiscripts></math>"#,
        );
        let r = |id| page.boxes[&dom.get_by_id(id).unwrap()];
        assert!(r("u").top >= r("b").top + r("b").height);
        assert!(r("o").top + r("o").height <= r("b").top + 0.01);
        assert!((r("u").left - r("b").left - 10.).abs() < 0.1);
        assert!(r("t").left >= r("s").left + r("s").width - 0.1);
        assert!(r("l").left < r("m").left && r("r").left >= r("m").left + 21.9);
        assert!(r("l").top < r("r").top);
    }

    #[test]
    fn mathml_roots_reserve_space_for_the_sign_and_raise_the_degree() {
        let (dom, page) = measure(
            r#"<!doctype html><body style="background:white">
         <math style="font-size:40px;color:#080"><mroot id=m>
           <mspace id=b width="40px" height="50px"/><mspace id=d width="8px" height="7px"/>
         </mroot></math>
         <math dir=rtl style="font-size:32px"><msqrt id=s>
           <mspace id=c width="30px" height="12px"/></msqrt></math>"#,
        );
        let r = |id| page.boxes[&dom.get_by_id(id).unwrap()];
        assert!(r("m").width > r("b").width && r("b").top > r("m").top);
        assert!(r("d").left < r("b").left && r("d").top + 7. < r("b").top + 50.);
        assert!(r("s").width > 30. && (r("c").left - r("s").left).abs() < 0.1);
        let pixels = render_paint(&page.paint, CssSize::new(480., 320.))
            .unwrap()
            .pixels;
        let x = (r("b").left + 20.) as usize;
        assert!((0..(r("b").top.ceil() as usize)).any(|y| {
            let i = (y * 480 + x) * 4;
            pixels[i + 1] > pixels[i] && pixels[i] < 170
        }));
    }
}
