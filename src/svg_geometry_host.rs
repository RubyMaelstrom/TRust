//! Host backing for the SVG 2 geometry DOM methods (`__svg_geometry`).
//!
//! `SVGGraphicsElement.getBBox/getCTM/getScreenCTM`, the
//! `SVGGeometryElement` path queries and the `SVGTextContentElement` text
//! metrics read geometry that `Dom` derives with the inline-SVG paint
//! pipeline. This adapter supplies the viewport and transforms from CSS
//! layout, then converts results to values in the current realm.
//! The platform performs the Web IDL argument conversion and brand checks.

use super::{Ctx, Value, ensure_host_geometry, host_arg_node, host_dom};
use crate::dom::svg_geometry::BoundingBoxOptions;

/// CSS Images 3 #default-object-size, also used for an outermost `svg`
/// element that has no box (display:none or not in a document).
const DEFAULT_VIEWPORT: (f64, f64) = (300.0, 150.0);

const BBOX: u8 = 0;
const CTM: u8 = 1;
const SCREEN_CTM: u8 = 2;
const TOTAL_LENGTH: u8 = 3;
const POINT_AT_LENGTH: u8 = 4;
const POINT_IN_FILL: u8 = 5;
const POINT_IN_STROKE: u8 = 6;
const NUMBER_OF_CHARS: u8 = 7;
const COMPUTED_TEXT_LENGTH: u8 = 8;
const SUBSTRING_LENGTH: u8 = 9;
/// SVG 2 types.html#__svg__SVGLength__value: the percentage bases
/// for an element, `[viewport width, viewport height]`.
const LENGTH_CONTEXT: u8 = 10;
/// SVG 2 text.html#__svg__SVGTextContentElement__getExtentOfChar.
const CHAR_EXTENT: u8 = 11;
/// SVG Paths #InterfaceSVGPathData. Reads the attribute without layout.
const BASE_PATH_SEGMENTS: u8 = 12;
const PARSE_LENGTH: u8 = 13;
const LENGTH_VALUE: u8 = 14;
const LENGTH_COMPONENTS: u8 = 15;

fn number<'s>(args: &[Value<'s>], index: usize) -> f64 {
    args.get(index)
        .and_then(Value::as_num_opt)
        .unwrap_or(f64::NAN)
}

/// The viewport of `id`'s outermost `svg` element: its definite cascaded
/// size, otherwise its laid-out `width`/`height` used values. Only consulted
/// when a result can depend on it: always for matrices, and for the other
/// queries when the outermost `svg` element has no `viewBox` (whose size
/// would otherwise establish the user space).
pub(super) fn outer_viewport<'s>(ctx: &mut Ctx<'s>, id: usize, matrix: bool) -> (f64, f64) {
    let (outermost, definite) = {
        let dom = host_dom(ctx);
        let dom = dom.borrow();
        let Some(outermost) = dom.svg_outermost(id) else {
            return DEFAULT_VIEWPORT;
        };
        if !matrix
            && dom
                .attr(outermost, "viewBox")
                .is_some_and(svg_view_box_is_valid)
        {
            return DEFAULT_VIEWPORT;
        }
        let connected = dom.is_connected(outermost);
        (
            connected.then_some(outermost),
            dom.svg_definite_viewport(outermost),
        )
    };
    if let Some(size) = definite {
        return size;
    }
    let Some(outermost) = outermost else {
        return DEFAULT_VIEWPORT;
    };
    let cache = ensure_host_geometry(ctx, "svg-viewport", Some(outermost));
    let cached = cache.borrow();
    cached
        .boxes
        .get(&outermost)
        .map_or(DEFAULT_VIEWPORT, |rect| {
            (
                rect.css_width.unwrap_or(rect.width),
                rect.css_height.unwrap_or(rect.height),
            )
        })
}

fn svg_view_box_is_valid(value: &str) -> bool {
    value
        .parse::<svgtypes::ViewBox>()
        .is_ok_and(|view_box| view_box.w > 0.0 && view_box.h > 0.0)
}

/// Share the layout transform and the scroll placement used by
/// getBoundingClientRect. Map nested documents into their own viewport
/// before converting out of the embedding document's zoom.
fn viewport_matrix<'s>(
    ctx: &mut Ctx<'s>,
    id: usize,
    screen: bool,
    args: &[Value<'s>],
) -> Option<[f64; 6]> {
    use crate::core::CssPoint;
    let handle = host_dom(ctx);
    let root = {
        let dom = handle.borrow();
        if !dom.is_connected(id) {
            return None;
        }
        let root = dom.svg_outermost(id)?;
        // The common getCTM path needs no CSS layout. A screen query
        // always needs its ancestor boxes, including the current scroll.
        if !screen
            && dom.svg_foreign_container(id).is_none()
            && ["transform", "translate", "rotate", "scale"]
                .iter()
                .all(|name| dom.computed_value_resolved(root, name).is_none())
        {
            return None;
        }
        root
    };
    let cache = ensure_host_geometry(ctx, "svg-matrix", Some(root));
    let cached = cache.borrow();
    let fragments = cached.fragments.as_ref()?;
    let dom = handle.borrow();
    let mut matrix = fragments.svg_viewport_matrix(&dom, id, root, screen)?;
    if screen {
        let zoom = dom.document_zoom(id);
        let coord = |index| {
            args.get(index)
                .and_then(Value::as_num_opt)
                .filter(|v| v.is_finite())
                .unwrap_or(0.)
        };
        let scroll = CssPoint::new((coord(2) * zoom) as f32, (coord(3) * zoom) as f32);
        let (offset, fixed) = fragments.scroll_placement_at(&dom, root, scroll);
        matrix[4] += f64::from(offset.x);
        matrix[5] += f64::from(offset.y);
        if let Some(owner) = dom.frame_owner(root) {
            let view = cached.frame_viewports.get(&owner)?;
            matrix[4] -= f64::from(view.x);
            matrix[5] -= f64::from(view.y);
        }
        for v in &mut matrix {
            *v /= zoom;
        }
        if !fixed {
            matrix[4] -= coord(2);
            matrix[5] -= coord(3);
        }
    }
    Some(matrix)
}

/// `__svg_geometry(node, operation, a, b, c)`. Returns `null` for a stale or
/// inaccessible node, for a matrix of a node outside the document, and for a
/// substring that starts past the last addressable character.
pub(super) fn call<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    let operation = number(args, 1);
    let operation = if operation.is_finite() && (0.0..=255.0).contains(&operation) {
        operation as u8
    } else {
        return Ok(Value::Null);
    };
    // Parsing and initial font metrics need no element, DOM lookup,
    // layout or styling. Only the explicit null sentinel is detached.
    if operation == LENGTH_COMPONENTS {
        let Some(text) = args.get(2).and_then(Value::as_text) else {
            return Ok(Value::Null);
        };
        let Some(components) = crate::dom::Dom::svg_length_components(&text) else {
            return Ok(Value::Null);
        };
        let parts = components
            .into_iter()
            .map(|part| ctx.string_from_engine_text(part.to_owned()))
            .collect();
        return Ok(ctx.make_array(parts));
    }
    if operation == PARSE_LENGTH {
        let Some(text) = args.get(2).and_then(Value::as_text) else {
            return Ok(Value::Null);
        };
        let Some((factor, unit)) = crate::dom::Dom::svg_parse_length(&text) else {
            return Ok(Value::Null);
        };
        let text = ctx.string_from_engine_text(unit);
        return Ok(ctx.make_array(vec![factor.map_or(Value::Null, Value::Num), text]));
    }
    if operation == LENGTH_VALUE {
        let dom = host_dom(ctx);
        let id = if matches!(args.first().map(Value::kind), Some(super::ValueKind::Null)) {
            None
        } else {
            let document = dom.borrow();
            let Some(id) = host_arg_node(&document, args, 0)
                .filter(|&id| document.namespace_uri(id) == Some("http://www.w3.org/2000/svg"))
            else {
                return Ok(Value::Null);
            };
            Some(id)
        };
        let Some(text) = args.get(2).and_then(Value::as_text) else {
            return Ok(Value::Null);
        };
        if id.is_some() {
            super::sync_css_transitions(ctx);
        }
        return Ok(dom
            .borrow()
            .svg_length_value(id, &text, number(args, 3))
            .map_or(Value::Null, Value::Num));
    }
    let Some(id) = ({
        let dom = host_dom(ctx);
        let dom = dom.borrow();
        host_arg_node(&dom, args, 0)
            .filter(|&id| dom.namespace_uri(id) == Some("http://www.w3.org/2000/svg"))
    }) else {
        return Ok(Value::Null);
    };
    if operation == BASE_PATH_SEGMENTS {
        let normalize = args
            .get(2)
            .is_some_and(|arg| matches!(arg.kind(), super::ValueKind::Bool(true)));
        let distance = args
            .get(3)
            .and_then(Value::as_num_opt)
            .filter(|n| n.is_finite());
        let segments = host_dom(ctx)
            .borrow()
            .svg_base_path_segments(id, normalize, distance);
        return Ok(ctx.string_from_engine_text(serde_json::to_string(&segments).unwrap()));
    }
    // SVG 2 #BoundingBoxes and Web Animations #model-liveness.
    // A definite SVG viewport needs no layout flush, but even there
    // geometry must see a seek or style change in the current task.
    super::sync_css_transitions(ctx);
    if matches!(operation, CTM | SCREEN_CTM)
        && let Some(matrix) = viewport_matrix(ctx, id, operation == SCREEN_CTM, args)
    {
        return Ok(ctx.make_array(matrix.into_iter().map(Value::Num).collect()));
    }
    // Only a percentage on the outermost svg itself can need its CSS
    // box in spite of a viewBox. Descendants use the SVG user space.
    let needs_box = matches!(operation, CTM | SCREEN_CTM)
        || (operation == LENGTH_CONTEXT && {
            let dom = host_dom(ctx);
            let dom = dom.borrow();
            dom.tag_name(id) == Some("svg") && dom.svg_outermost(id) == Some(id)
        });
    let outer = outer_viewport(ctx, id, needs_box);
    let dom = host_dom(ctx);
    let dom = dom.borrow();
    Ok(match operation {
        BBOX => {
            let flags = number(args, 2);
            let flags = if flags.is_finite() { flags as u32 } else { 1 };
            let options = BoundingBoxOptions {
                fill: flags & 1 != 0,
                stroke: flags & 2 != 0,
                markers: flags & 4 != 0,
                clipped: flags & 8 != 0,
            };
            let rect = dom.svg_bbox(id, options, outer);
            drop(dom);
            ctx.make_array(rect.into_iter().map(Value::Num).collect())
        }
        CTM | SCREEN_CTM => match dom.svg_ctm(id, operation == SCREEN_CTM, outer) {
            Some(matrix) => {
                drop(dom);
                ctx.make_array(matrix.into_iter().map(Value::Num).collect())
            }
            None => Value::Null,
        },
        TOTAL_LENGTH => Value::Num(dom.svg_geometry_path(id, outer).total_length()),
        POINT_AT_LENGTH => {
            let (x, y) = dom
                .svg_geometry_path(id, outer)
                .point_at_length(number(args, 2));
            drop(dom);
            ctx.make_array(vec![Value::Num(x), Value::Num(y)])
        }
        POINT_IN_FILL => Value::Bool(
            dom.svg_geometry_path(id, outer)
                .contains_in_fill(number(args, 2), number(args, 3)),
        ),
        POINT_IN_STROKE => Value::Bool(
            dom.svg_geometry_path(id, outer)
                .contains_in_stroke(number(args, 2), number(args, 3)),
        ),
        NUMBER_OF_CHARS => Value::Num(f64::from(dom.svg_text_metrics(id, outer).number_of_chars())),
        COMPUTED_TEXT_LENGTH => Value::Num(dom.svg_text_metrics(id, outer).computed_length()),
        SUBSTRING_LENGTH => {
            let index = |value: f64| {
                (value.is_finite() && value >= 0.0).then(|| value.min(f64::from(u32::MAX)) as u32)
            };
            match (index(number(args, 2)), index(number(args, 3))) {
                (Some(charnum), Some(nchars)) => dom
                    .svg_text_metrics(id, outer)
                    .substring_length(charnum, nchars)
                    .map_or(Value::Null, Value::Num),
                _ => Value::Null,
            }
        }
        LENGTH_CONTEXT => {
            let [width, height] = dom.svg_length_context(id, outer);
            ctx.make_array(vec![Value::Num(width), Value::Num(height)])
        }
        CHAR_EXTENT => {
            let charnum = number(args, 2);
            let cell = (charnum.is_finite() && charnum >= 0.0 && charnum <= f64::from(u32::MAX))
                .then(|| dom.svg_text_extent(id, charnum as u32, outer))
                .flatten();
            drop(dom);
            cell.map_or(Value::Null, |cell| {
                ctx.make_array(cell.into_iter().map(Value::Num).collect())
            })
        }
        _ => Value::Null,
    })
}
