//! Replaced-element sizing (CSS 2.1 §10.3.2/§10.6.2, the §10.4 min/max
//! constraint table, css-sizing-4 `aspect-ratio`, css-images-3 `object-fit`).
//!
//! THE standard algorithm, replacing the old engine's `image_used_box`
//! fallback chains: natural size and ratio in, specified sizes resolved
//! against the containing block, the spec's auto-resolution and fallbacks,
//! then the ratio-preserving constraint table. Everything in f32 CSS px;
//! the caller quantizes at the paint boundary like all other geometry.

use crate::dom::{Dom, NodeId};
use crate::layout2::Units;

use super::value::{Len, Vp};

/// A replaced element's used geometry: the BOX (what layout flows around,
/// the element's used content size) and the PAINT rect (what the pixels map
/// to): the object's concrete object size (css-images-3 `object-fit`)
/// placed by `object-position`, relative to the content box. The paint rect
/// can extend past the box (`cover`, `none`, or an offset position).
#[derive(Debug, PartialEq)]
pub(crate) struct Replaced {
    pub box_w: f32,
    pub box_h: f32,
    pub paint_w: f32,
    pub paint_h: f32,
    pub off_x: f32,
    pub off_y: f32,
    /// The paint rect extends past the content box, to which css-images-3
    /// #the-object-fit clips replaced content ("replaced elements always clip
    /// their contents to the content box").
    pub crop: bool,
}

/// The size of an audio element's controls (HTML Rendering: "about one line
/// high, as wide as is necessary to expose the user agent's user interface
/// features"); the size Chrome's audio controls have.
pub(crate) const AUDIO_CONTROLS: (f32, f32) = (300.0, 54.0);
pub(super) const DEFAULT_OBJECT_SIZE: (f32, f32) = (300.0, 150.0);

/// Resource-dependent inputs to replaced-image sizing. Keeping the selected
/// dimension source, density-corrected natural size, and selected URL together
/// prevents callers from accidentally mixing metadata from the `src` fallback
/// with the active responsive candidate.
#[derive(Clone, Copy)]
pub(crate) struct ImageInput<'a> {
    pub density: f64,
    pub dimension_source: NodeId,
    pub natural: Option<(f32, f32)>,
    pub url: Option<&'a str>,
}

/// The natural dimensions of replaced content that is not an image
/// resource: a canvas's bitmap (HTML #the-canvas-element), or the video of
/// an inline media element once its player knows it (HTML
/// #the-video-element). Every replaced layout path sizes and fits such
/// content by these, ahead of any image URL's; `None` while the content
/// has none.
pub(crate) fn embedded_natural(dom: &Dom, node: NodeId) -> Option<(f32, f32)> {
    let replacement = dom.content_replacement_image(node).is_some();
    let media = dom.inline_media() && matches!(dom.tag_name(node), Some("video" | "audio"));
    (!replacement)
        .then(|| dom.canvas_size(node))
        .flatten()
        .or_else(|| media.then(|| dom.media_natural_size(node)).flatten())
        .or_else(|| {
            if !replacement && matches!(dom.tag_name(node), Some("object" | "embed")) {
                dom.embedded_image(node).map(|(_, size)| size)
            } else {
                None
            }
        })
        .map(|(w, h)| (w as f32, h as f32))
}

/// Resolve a replaced element's used size. `natural` is the decoded
/// intrinsic size in px when known. `None` = nothing determines a box (no
/// natural size, no usable specified sizes, no ratio): the element renders
/// its fallback content instead (HTML's "image not available" inline alt
/// representation).
pub(crate) fn size(
    dom: &Dom,
    node: NodeId,
    image: ImageInput<'_>,
    cb_w: Option<f32>,
    cb_h: Option<f32>,
    vp: Vp,
) -> Option<Replaced> {
    let ImageInput {
        density,
        dimension_source,
        natural,
        url,
    } = image;
    let replacement = dom.content_replacement_image(node).is_some();
    let inline_svg = !replacement && is_inline_svg(dom, node);
    // HTML #the-video-element: a video's natural dimensions are the video's
    // when available, else the poster frame's (`natural`, the poster
    // image); an audio element's controls are one line high.
    let media = dom
        .inline_media()
        .then(|| dom.tag_name(node))
        .flatten()
        .filter(|tag| matches!(*tag, "video" | "audio"));
    let natural = embedded_natural(dom, node)
        .or(natural)
        .or_else(|| (media == Some("audio")).then_some(AUDIO_CONTROLS))
        // CSS Content 3 #replaced: an unavailable replacement has zero
        // natural dimensions, never the HTML source's fallback/alt contents.
        .or_else(|| replacement.then_some((0.0, 0.0)));
    let style = super::style::BoxStyle::of(dom, node, vp);
    // CSS Containment 2 #containment-size and CSS Sizing 4
    // #intrinsic-size-override: replace the natural dimensions in the
    // contained axes for box sizing. Object-fit still uses the real image.
    let contained_w = style.contained_intrinsic_width();
    let contained_h = style.contained_intrinsic_height();
    let size_contained = contained_w.is_some() || contained_h.is_some();
    let u = Units::used(dom, node);
    // The HTML width/height attributes are presentational hints for the
    // specified size (and, as a pair, the modern pre-decode ratio source).
    // HTML #maps-to-the-dimension-property: a percentage is of the
    // containing block, and behaves as auto against an indefinite one.
    // Unlike the "(ignoring zero)" mapping, this uses the rules for parsing
    // dimension values, which accept zero: `width=0 height=0` is a definite
    // 0×0 box (a hidden counter image), never the natural size.
    let attr = |name: &str, basis: Option<f32>| match dom
        .attr(dimension_source, name)
        .and_then(html_dimension)?
    {
        HtmlDimension::Pixels(px) => (px >= 0.0).then_some(px * u.zoom),
        HtmlDimension::Percentage(percent) => basis.map(|basis| basis * percent / 100.0),
    };
    // HTML Rendering §14.3.3 maps width/height attributes to presentational
    // hints for the corresponding CSS properties and to `aspect-ratio`.
    // Presentational hints sit below ordinary author declarations in the
    // author origin. Apply that cascade independently per axis: an explicit
    // author `height:auto` therefore suppresses the `height` attribute even
    // though parsing `auto` yields no definite length, while a width attribute
    // remains available if the author did not declare `width`.
    //
    // Checking only the parsed lengths loses the distinction between an
    // undeclared axis and an explicitly-auto axis. On 9to5linux article hero
    // images that turned width=1400 height=800 + max-width:100%;height:auto
    // into a width-clamped but still 800px-tall box.
    // css-sizing-3 #box-sizing: under `border-box`, the <length-percentage>
    // values of the sizing properties (presentational hints included) apply
    // to the border box; the content box is that less the padding and
    // border, floored at zero. Every caller treats the result as the
    // content box, which receives the edges outside it.
    let (edges_w, edges_h) = if style.border_box {
        // CSS Box 4 #padding-physical: percentages refer to the containing
        // block's inline size, in both axes.
        let padding = |side: usize| style.padding[side].resolve(cb_w).unwrap_or(0.0).max(0.0);
        use super::style::{BOTTOM, LEFT, RIGHT, TOP};
        (
            style.border[LEFT] + style.border[RIGHT] + padding(LEFT) + padding(RIGHT),
            style.border[TOP] + style.border[BOTTOM] + padding(TOP) + padding(BOTTOM),
        )
    } else {
        (0.0, 0.0)
    };
    let content_w = |value: f32| (value - edges_w).max(0.0);
    let content_h = |value: f32| (value - edges_h).max(0.0);
    let stretch = |value: &Len, axis: usize, basis: Option<f32>| {
        let sides = if axis == 0 { [3, 1] } else { [0, 2] };
        let bp = sides
            .into_iter()
            .map(|side| {
                style.border[side] + style.padding[side].resolve(cb_w).unwrap_or(0.).max(0.)
            })
            .sum();
        super::stretch::content_size(dom, node, &style, value, axis, basis, cb_w, bp)
    };
    // SVG 2 #Sizing and #ViewportSpace. The root of an SVG document
    // uses its viewport for auto axes (100% in the typed style). An
    // SVG within the host document can instead need intrinsic sizing
    // from its viewBox. Leave indefinite percentages unresolved.
    let intrinsic_svg = inline_svg
        && !dom.is_document_element(node)
        && dom.internal_marker(node, "data-trust-frame-root").is_none();
    let css = |axis: usize, basis: Option<f32>| {
        let declared;
        let value = if intrinsic_svg {
            declared = dom
                .computed_value_resolved(node, ["width", "height"][axis])
                .and_then(|v| Len::parse(&v, u, vp))?;
            &declared
        } else if axis == 0 {
            &style.width
        } else {
            &style.height
        };
        stretch(value, axis, basis)
            .map(|content| content + if axis == 0 { edges_w } else { edges_h })
            .or_else(|| value.resolve(basis))
            .filter(|&v| v >= 0.)
    };
    let css_w = css(0, cb_w);
    let css_h = css(1, cb_h);
    // HTML #attr-canvas-width sets the bitmap's natural size; it is not
    // a presentational dimension hint for the CSS box.
    let use_css_dimensions = inline_svg || dom.tag_name(node) == Some("canvas");
    let spec_w = if use_css_dimensions || dom.author_declares(node, "width") {
        css_w
    } else {
        attr("width", cb_w)
    }
    .map(content_w);
    let spec_h = if use_css_dimensions || dom.author_declares(node, "height") {
        css_h
    } else {
        attr("height", cb_h)
    }
    .map(content_h);
    // An img representing its alt text is not a replaced box.
    if represents_alt_text(dom, node, dimension_source, url, vp) {
        return None;
    }
    // CSS 2.2 §10.3.2/§10.6.2: a replaced element with an intrinsic
    // ratio but NO intrinsic width or height (an SVG referenced with only a
    // `viewBox`), sized auto/auto, takes its width from the block constraint
    // equation — the containing block's available width — not the decoder's
    // fabricated default object size (the huge-icon bug). That equation needs a
    // definite containing-block width, so under an intrinsic-size probe (`cb_w`
    // None) it does not apply: sizing falls back to the decoder's natural size
    // (the element's intrinsic contribution), unchanged from before.
    // SVG 2 intrinsic sizing: a root `viewBox` supplies an intrinsic ratio even
    // when it supplies no intrinsic width or height. Read that ratio for every
    // auto-axis combination, including width:auto + definite height (the
    // absolute-replaced rule is width = height × ratio). The special
    // containing-block-width rule below remains limited to auto/auto.
    // Responsive images size from the selected resource, never the `src`
    // fallback that HTML suppresses when a width-descriptor source set is
    // active.
    // CSS Images 3 #default-sizing: two definite dimensions determine the
    // box without consulting the intrinsic ratio. In particular, do not
    // repeatedly decode/parse a potentially large data-URL SVG when neither
    // axis can use its metadata. Min/max still clamp those axes below, and
    // object-fit still receives the decoded natural size independently.
    // Test the resolved dimensions: an indefinite percentage remains auto.
    let inline_ratio = if inline_svg && !size_contained {
        inline_svg_ratio(dom, node)
    } else {
        None
    };
    let vector = if !inline_svg && !size_contained && (spec_w.is_none() || spec_h.is_none()) {
        svg_intrinsic(url)
    } else {
        None
    };
    let svg_ratio = vector.and_then(|v| v.ratio_only());
    // CSS Viewport 1 #zoom-property: magnify the density-corrected
    // natural size once. An aspect ratio has no length dimension.
    let scale = |(w, h): (f32, f32)| (w * u.zoom, h * u.zoom);
    let natural = match (vector, natural) {
        (Some(v), Some(_)) => Some(v.corrected(density)),
        _ => natural,
    }
    .map(scale);
    // Prefer the exact viewBox ratio for a ratio-only image. A decoder may
    // supply a rasterized fallback size whose ratio differs slightly from the
    // vector's author-provided viewBox.
    // SVG 2 §8.12: an inline SVG retains its exact viewBox ratio when only
    // one CSS dimension is definite. Baking that dimension into the image
    // resource must not hide the ratio before asynchronous raster decoding.
    // SVG 2 #SizingSVGInCSS obtains intrinsic dimensions from the SVG
    // element's width and height properties. Decoding its vector contents
    // can choose a rasterization size, but cannot change the SVG viewport.
    let sizing_natural = if size_contained {
        let (w, h) = natural
            .filter(|_| !inline_svg)
            .unwrap_or_else(|| scale(DEFAULT_OBJECT_SIZE));
        Some((contained_w.unwrap_or(w), contained_h.unwrap_or(h)))
    } else if inline_svg {
        None
    } else {
        natural
    };
    let ratio = if size_contained {
        // CSS Containment 2 #containment-size suppresses the natural
        // ratio, but HTML #dimRendering still supplies aspect-ratio:
        // auto w / h unless the author overrides it (even with auto).
        style.aspect_ratio.or_else(|| {
            if dom.tag_name(node) == Some("img") && !dom.author_declares(node, "aspect-ratio") {
                dimension_attribute_ratio(dom, dimension_source)
            } else {
                None
            }
        })
    } else if inline_svg {
        preferred_svg_ratio(dom, node, inline_ratio)
    } else if let Some(vector) = vector {
        preferred_svg_ratio(dom, node, vector.ratio)
    } else {
        ratio_of(dom, node, dimension_source, sizing_natural)
    }
    .filter(|ratio| ratio.is_finite() && *ratio > 0.0);
    let ratio_only = if spec_w.is_none()
        && spec_h.is_none()
        && cb_w.is_some()
        && svg_ratio.or(inline_ratio).is_some()
    {
        ratio
    } else {
        None
    };

    // CSS 2 §10.3.2/§10.6.2, CSS Images 3 #default-sizing and HTML
    // #the-video-element. Without an intrinsic dimension or aspect ratio,
    // the missing axis takes its own default. The default rectangle's
    // proportions do not establish an aspect ratio for the resource.
    let (default_w, default_h) = scale(DEFAULT_OBJECT_SIZE);
    // HTML Rendering #images-3: while waiting for an image the UA may
    // show its compact loading indicator. Keep that placeholder policy
    // local to images, independent of the video's default object size.
    let placeholder = sizing_natural.is_none()
        && vector.is_none()
        && matches!(dom.tag_name(node), Some("img" | "input"));
    let auto_size = |spec_w: Option<f32>, spec_h: Option<f32>| -> Option<(f32, f32)> {
        Some(match (spec_w, spec_h) {
            (Some(w), Some(h)) => (w, h),
            (Some(w), None) => {
                let h = match (ratio, sizing_natural) {
                    (Some(r), _) if r > 0.0 => w / r,
                    (None, Some((_, nh))) => nh,
                    _ if placeholder => (w / 2.0).min(default_h),
                    _ => default_h,
                };
                (w, h)
            }
            (None, Some(h)) => {
                let w = match (ratio, sizing_natural) {
                    (Some(r), _) => h * r,
                    (None, Some((nw, _))) => nw,
                    _ if placeholder => (h * 2.0).min(default_w),
                    _ => default_w,
                };
                (w, h)
            }
            (None, None) => match (ratio_only, sizing_natural, ratio) {
                // Rule 3: block-constraint width from the containing block; the
                // height follows the ratio.
                (Some(r), _, _) => {
                    // CSS 2 §10.3.2 points to §10.3.3, which fits the
                    // margin box. Auto horizontal margins resolve to zero.
                    let edges = [super::style::LEFT, super::style::RIGHT]
                        .into_iter()
                        .map(|side| {
                            style.border[side]
                                + style.padding[side]
                                    .resolve(cb_w)
                                    .unwrap_or_default()
                                    .max(0.)
                                + style.margin[side].resolve(cb_w).unwrap_or_default()
                        })
                        .sum::<f32>();
                    let w = (cb_w.unwrap_or(default_w) - edges).max(0.0);
                    (w, w / r)
                }
                (None, Some(n), _) => n,
                (None, None, Some(r)) if inline_svg => {
                    let w = default_w.min(default_h * r);
                    (w, w / r)
                }
                (None, None, Some(r)) if r > 0.0 => (default_w, default_w / r),
                // CSS Images 3 #default-object-size applies to an SVG with
                // neither intrinsic dimensions nor a ratio, or a video with
                // neither a video frame nor a poster to size it.
                (None, None, _) if inline_svg || media == Some("video") => (default_w, default_h),
                (None, None, _) => return None, // fallback-content representation
            },
        })
    };
    let (w0, h0) = auto_size(spec_w, spec_h)?;

    // §10.4 min/max. Ratio-preserving table when BOTH dimensions were auto
    // and a ratio exists; a specified axis clamps plainly and re-derives the
    // auto one through the ratio.
    //
    // css-sizing-3 #sizing-values: `min-content`, `max-content` and
    // `fit-content` (with or without a limit) in a min/max property are
    // the box's intrinsic sizes. A replaced element's min- and max-content
    // inline sizes are both its auto width given the other axis (CSS 2
    // §10.3.2; css-sizing-3 #intrinsic-sizes), so every keyword clamps to
    // that width; the block-axis keywords are the automatic height. These
    // are content-box sizes: box-sizing applies to lengths only.
    let limit =
        |prop: &str, basis: Option<f32>, content: &dyn Fn(f32) -> f32, auto: Option<f32>| match dom
            .computed_value_resolved(node, prop)
            .and_then(|v| Len::parse(&v, u, vp))?
        {
            Len::MinContent | Len::MaxContent | Len::FitContent | Len::FitContentLimit(_) => auto,
            value @ Len::Stretch => stretch(&value, usize::from(prop.ends_with("height")), basis),
            length => length.resolve(basis).filter(|&v| v >= 0.0).map(content),
        };
    let auto_w = || auto_size(None, spec_h).map(|(w, _)| w);
    let auto_h = || auto_size(spec_w, None).map(|(_, h)| h);
    let min_w = limit("min-width", cb_w, &content_w, auto_w()).unwrap_or(0.0);
    let max_w = limit("max-width", cb_w, &content_w, auto_w())
        .unwrap_or(f32::INFINITY)
        .max(min_w);
    let min_h = limit("min-height", cb_h, &content_h, auto_h()).unwrap_or(0.0);
    let max_h = limit("max-height", cb_h, &content_h, auto_h())
        .unwrap_or(f32::INFINITY)
        .max(min_h);

    let (box_w, box_h) = match (spec_w, spec_h, ratio) {
        (None, None, Some(r)) if r > 0.0 => constrain_ratio(w0, h0, min_w, max_w, min_h, max_h),
        (Some(_), None, Some(r)) if r > 0.0 => {
            let w = w0.clamp(min_w, max_w);
            let h = (w / r).clamp(min_h, max_h);
            (w, h)
        }
        (None, Some(_), Some(r)) if r > 0.0 => {
            let h = h0.clamp(min_h, max_h);
            let w = (h * r).clamp(min_w, max_w);
            (w, h)
        }
        _ => (w0.clamp(min_w, max_w), h0.clamp(min_h, max_h)),
    };
    // CSS2 #min-max-width and CSSOM View #dom-element-getclientrects:
    // zero and fractional used sizes remain zero/fractional CSS pixels.
    // A one-pixel floor here changed inline flow and fabricated image area.
    let (box_w, box_h) = (box_w.max(0.0), box_h.max(0.0));

    // object-fit / object-position (css-images-3 §5.5/§5.6) over the used box.
    // Only the content's own ratio fits the object: an attribute-mapped or
    // CSS `aspect-ratio` sizes the box, not the image inside it.
    let object_ratio = svg_ratio.or_else(|| inline_svg_ratio(dom, node));
    Some(apply_fit(
        dom,
        node,
        natural,
        object_ratio,
        box_w,
        box_h,
        vp,
    ))
}

/// HTML Rendering #images-3: an img with no image to show (no source, or
/// an unusable one) and a non-empty alt represents that text, and the user
/// agent does not expect it to change. In no-quirks and limited-quirks
/// documents it is then a non-replaced phrasing element whose content is the
/// text, whatever its dimension attributes or aspect ratio (which applies to
/// no inline box, css-sizing-4 #aspect-ratio). Only a quirks-mode img that
/// already has both dimensions stays a replaced element (holding the text).
pub(crate) fn represents_alt_text(
    dom: &Dom,
    node: NodeId,
    dimension_source: NodeId,
    url: Option<&str>,
    vp: Vp,
) -> bool {
    if url.is_some()
        || dom.tag_name(node) != Some("img")
        || dom
            .attr(node, "alt")
            .is_none_or(|alt| alt.trim().is_empty())
    {
        return false;
    }
    // HTML Rendering #images-3, rule two. A live responsive image
    // waiting for source selection is expected to obtain pixels. Its
    // dimensions already apply, but there is no URL to paint or fetch.
    if dom.uses_live_image_requests()
        && dom.requested_image(node).is_none()
        && !dom.image_broken(node)
        && crate::responsive_image::uses_srcset_or_picture(dom, node)
    {
        return false;
    }
    let quirks = dom.owner_document(node).is_some_and(|document| {
        dom.document_mode(document) == html5ever::tree_builder::QuirksMode::Quirks
    });
    if !quirks {
        return true;
    }
    let u = Units::used(dom, node);
    let sized = |prop: &str| {
        if dom.author_declares(node, prop) {
            matches!(
                dom.computed_value_resolved(node, prop)
                    .and_then(|v| Len::parse(&v, u, vp)),
                Some(Len::Val(_))
            )
        } else {
            dom.attr(dimension_source, prop)
                .and_then(html_dimension)
                .is_some()
        }
    };
    !(sized("width") && sized("height"))
}

/// css-images-3 #the-object-fit and #the-object-position (local CSSWG
/// snapshot 81c27f686901) over a used content box: the object's concrete
/// object size, positioned with `object-position` as a `<position>` resolved
/// with the concrete object size as the object area and the content box as
/// the positioning area. `natural` is the natural size in CSS px; `ratio` the
/// natural aspect ratio of an object without natural dimensions (a
/// viewBox-only SVG). Without either, the object fills the box.
pub(crate) fn apply_fit(
    dom: &Dom,
    node: NodeId,
    natural: Option<(f32, f32)>,
    ratio: Option<f32>,
    box_w: f32,
    box_h: f32,
    vp: Vp,
) -> Replaced {
    const EPSILON: f32 = 0.01;
    let fit = dom
        .computed_value_resolved(node, "object-fit")
        .map(|v| v.trim().to_ascii_lowercase());
    let natural = natural.filter(|&(w, h)| w > 0.0 && h > 0.0 && w.is_finite() && h.is_finite());
    let ratio = natural
        .map(|(w, h)| w / h)
        .or(ratio)
        .filter(|ratio| ratio.is_finite() && *ratio > 0.0);
    // css-images-3 #contain-constraint / #cover-constraint: the largest
    // (smallest) size with the ratio that fits within (covers) the box.
    let constrained = |ratio: f32, cover: bool| {
        let by_width = (box_w, box_w / ratio);
        let by_height = (box_h * ratio, box_h);
        if (by_width.1 <= box_h) != cover {
            by_width
        } else {
            by_height
        }
    };
    // `none`: the default sizing algorithm with no specified size, and the
    // used box as the default object size.
    let unscaled = |ratio: f32| natural.unwrap_or_else(|| constrained(ratio, false));
    let (paint_w, paint_h) = match (fit.as_deref(), ratio) {
        (Some("contain"), Some(ratio)) => constrained(ratio, false),
        (Some("cover"), Some(ratio)) => constrained(ratio, true),
        (Some("none"), Some(ratio)) => unscaled(ratio),
        (Some("scale-down"), Some(ratio)) => {
            // Whichever of `none` and `contain` is smaller; both keep the
            // ratio, so comparing widths decides.
            let (none, contain) = (unscaled(ratio), constrained(ratio, false));
            if none.0 <= contain.0 { none } else { contain }
        }
        _ => (box_w, box_h),
    };
    let (paint_w, paint_h) = (paint_w.max(0.0), paint_h.max(0.0));
    let position = dom
        .computed_value_resolved(node, "object-position")
        .unwrap_or_else(|| String::from("50% 50%"));
    let (off_x, off_y) = super::graphics::background_position(
        &position,
        crate::render::CssRect::new(0.0, 0.0, box_w, box_h),
        (paint_w, paint_h),
        super::graphics::LengthBasis::of(dom, node, vp),
    );
    let crop = off_x < -EPSILON
        || off_y < -EPSILON
        || off_x + paint_w > box_w + EPSILON
        || off_y + paint_h > box_h + EPSILON;
    Replaced {
        box_w,
        box_h,
        paint_w,
        paint_h,
        off_x,
        off_y,
        crop,
    }
}

/// HTML #maps-to-the-dimension-property: an img dimension attribute as the
/// `width`/`height` value it maps to, a pixel length or a percentage of the
/// containing block (the rules for parsing dimension values accept zero).
pub(crate) fn dimension_attribute(
    dom: &Dom,
    node: NodeId,
    dimension_source: NodeId,
    name: &str,
) -> Option<Len> {
    match dom.attr(dimension_source, name).and_then(html_dimension)? {
        HtmlDimension::Pixels(px) => {
            (px >= 0.0).then(|| Len::px(px * dom.effective_zoom(node) as f32))
        }
        HtmlDimension::Percentage(percent) => Some(Len::Val(super::value::Node::Lin {
            k: percent / 100.0,
            b: 0.0,
        })),
    }
}

/// HTML #map-to-the-aspect-ratio-property-(using-dimension-rules): two
/// positive pixel dimension attributes give `aspect-ratio: auto w / h`.
pub(crate) fn dimension_attribute_ratio(dom: &Dom, dimension_source: NodeId) -> Option<f32> {
    let attr = |name: &str| match dom.attr(dimension_source, name).and_then(html_dimension) {
        Some(HtmlDimension::Pixels(px)) if px > 0.0 => Some(px),
        _ => None,
    };
    Some(attr("width")? / attr("height")?).filter(|ratio| ratio.is_finite() && *ratio > 0.0)
}

/// SVG 2 intrinsic sizing: the exact `viewBox` ratio of an SVG image that
/// supplies a ratio but no natural width or height.
fn svg_intrinsic(url: Option<&str>) -> Option<crate::img::SvgIntrinsic> {
    let url = url?;
    crate::img::svg_url_intrinsic(url).or_else(|| crate::img::svg_intrinsic_get(url))
}

fn svg_view_box_ratio(url: Option<&str>) -> Option<f32> {
    svg_intrinsic(url)?.ratio_only()
}

pub(super) fn is_inline_svg(dom: &Dom, node: NodeId) -> bool {
    dom.tag_name(node) == Some("svg")
        && dom.namespace_uri(node) == Some("http://www.w3.org/2000/svg")
}

/// SVG 2 #SizingSVGInCSS and CSS Images 3 #default-sizing. Percentages
/// and auto have no intrinsic length. Resolve the omitted dimension from
/// the viewBox ratio or contain it inside the default 300 by 150 rectangle.
pub(super) fn svg_document_size(
    dom: &Dom,
    svg: NodeId,
    outer: &super::style::BoxStyle,
    vp: Vp,
) -> (f32, f32) {
    let units = Units::used(dom, svg);
    let length = |name| {
        dom.author_cascades(svg, name)
            .then(|| dom.computed_value_resolved(svg, name))
            .flatten()
            .as_deref()
            .or_else(|| dom.attr(svg, name))
            .and_then(|v| Len::parse(v, units, vp)?.resolve(None))
            .filter(|n| *n >= 0.)
    };
    let (w, h) = (length("width"), length("height"));
    let ratio = match (w, h) {
        (Some(w), Some(h)) if h > 0. && w > 0. => Some(w / h),
        _ => inline_svg_ratio(dom, svg),
    };
    let (ow, oh) = (outer.width.resolve(None), outer.height.resolve(None));
    if let Some(ratio) = ratio.filter(|r| r.is_finite() && *r > 0.) {
        match (ow, oh) {
            (Some(w), _) => return (w, w / ratio),
            (_, Some(h)) => return (h * ratio, h),
            _ => {}
        }
        if let Some(w) = w {
            return (w, w / ratio);
        }
        if let Some(h) = h {
            return (h * ratio, h);
        }
        return (
            (150. * ratio).min(300.) * units.zoom,
            (300. / ratio).min(150.) * units.zoom,
        );
    }
    (
        w.unwrap_or(300. * units.zoom),
        h.unwrap_or(150. * units.zoom),
    )
}

/// SVG 2 §8.12: an inline `svg` retains its exact `viewBox` ratio.
fn inline_svg_ratio(dom: &Dom, node: NodeId) -> Option<f32> {
    is_inline_svg(dom, node)
        .then(|| {
            dom.attr(node, "viewBox")
                .and_then(crate::img::view_box_ratio)
        })
        .flatten()
}

/// CSS Sizing 4 #aspect-ratio: a specified ratio is preferred unless
/// combined with auto and the SVG viewport has a natural ratio.
fn preferred_svg_ratio(dom: &Dom, node: NodeId, natural: Option<f32>) -> Option<f32> {
    let value = dom.computed_value_resolved(node, "aspect-ratio");
    let explicit = value.as_deref().and_then(parse_ratio);
    let auto = value
        .as_deref()
        .is_some_and(|value| value.split_ascii_whitespace().any(|part| part == "auto"));
    if auto {
        natural.or(explicit)
    } else {
        explicit.or(natural)
    }
}

/// The natural ratio `size` uses: a ratio-only SVG's `viewBox` before the
/// decoder's default object size, then `ratio_of`.
/// The natural aspect ratio of replaced content without natural dimensions
/// (an SVG with only a `viewBox`), for `object-fit`.
pub(crate) fn object_ratio(dom: &Dom, node: NodeId, url: Option<&str>) -> Option<f32> {
    svg_view_box_ratio(url)
        .or_else(|| inline_svg_ratio(dom, node))
        .filter(|ratio| ratio.is_finite() && *ratio > 0.0)
}

pub(crate) fn natural_ratio(
    dom: &Dom,
    node: NodeId,
    dimension_source: NodeId,
    url: Option<&str>,
    natural: Option<(f32, f32)>,
) -> Option<f32> {
    if is_inline_svg(dom, node) && dom.content_replacement_image(node).is_none() {
        preferred_svg_ratio(dom, node, inline_svg_ratio(dom, node))
    } else if let Some(vector) = svg_intrinsic(url) {
        preferred_svg_ratio(dom, node, vector.ratio)
    } else {
        ratio_of(dom, node, dimension_source, natural)
    }
    .filter(|ratio| ratio.is_finite() && *ratio > 0.0)
}

/// The natural-ratio chain a replaced element sizes through: intrinsic,
/// else the width/height ATTRIBUTE pair (HTML's pre-decode reservation
/// rule), else CSS `aspect-ratio`.
pub(crate) fn ratio_of(
    dom: &Dom,
    node: NodeId,
    dimension_source: NodeId,
    natural: Option<(f32, f32)>,
) -> Option<f32> {
    // HTML #map-to-the-aspect-ratio-property-(using-dimension-rules): only
    // two pixel dimensions form a ratio.
    let attr = |name: &str| match dom.attr(dimension_source, name).and_then(html_dimension) {
        Some(HtmlDimension::Pixels(px)) if px > 0.0 => Some(px),
        _ => None,
    };
    natural
        .map(|(w, h)| w / h.max(1.0))
        .or_else(|| match (attr("width"), attr("height")) {
            (Some(w), Some(h)) if h > 0.0 => Some(w / h),
            _ => None,
        })
        .or_else(|| {
            dom.computed_value_resolved(node, "aspect-ratio")
                .as_deref()
                .and_then(parse_ratio)
        })
}

/// CSS 2.1 §10.4's constraint table for replaced elements with a natural
/// ratio and both dimensions auto: min/max violations resolve preserving the
/// ratio where the table says so.
fn constrain_ratio(w: f32, h: f32, min_w: f32, max_w: f32, min_h: f32, max_h: f32) -> (f32, f32) {
    let over_w = w > max_w;
    let under_w = w < min_w;
    let over_h = h > max_h;
    let under_h = h < min_h;
    match (over_w, under_w, over_h, under_h) {
        (false, false, false, false) => (w, h),
        (true, _, false, false) => (max_w, (max_w * h / w).max(min_h)),
        (_, true, false, false) => (min_w, (min_w * h / w).min(max_h)),
        (false, false, true, _) => ((max_h * w / h).max(min_w), max_h),
        (false, false, _, true) => ((min_h * w / h).min(max_w), min_h),
        (true, _, true, _) => {
            if max_w / w <= max_h / h {
                (max_w, (max_w * h / w).max(min_h))
            } else {
                ((max_h * w / h).max(min_w), max_h)
            }
        }
        (_, true, _, true) => {
            if min_w / w <= min_h / h {
                ((min_h * w / h).min(max_w), min_h)
            } else {
                (min_w, (min_w * h / w).min(max_h))
            }
        }
        (_, true, true, _) => (min_w, max_h),
        (true, _, _, true) => (max_w, min_h),
    }
}

/// Parse a CSS `aspect-ratio`: `R`, `W / H`, `auto W / H` (`auto` with a
/// ratio uses the ratio for boxes without a natural one — our caller only
/// consults this when no natural ratio exists, which is that exact rule).
pub(crate) fn parse_ratio(value: &str) -> Option<f32> {
    let value = value.trim();
    let v = value
        .strip_prefix("auto")
        .or_else(|| value.strip_suffix("auto"))
        .unwrap_or(value)
        .trim();
    if v.is_empty() {
        return None;
    }
    let ratio = if let Some((a, b)) = v.split_once('/') {
        a.trim().parse::<f32>().ok()? / b.trim().parse::<f32>().ok()?
    } else {
        v.parse::<f32>().ok()?
    };
    (ratio.is_finite() && ratio > 0.0).then_some(ratio)
}

enum HtmlDimension {
    Pixels(f32),
    Percentage(f32),
}

/// HTML #rules-for-parsing-dimension-values: leading whitespace, digits with
/// an optional fraction, then `%` for a percentage; anything after is
/// ignored.
fn html_dimension(input: &str) -> Option<HtmlDimension> {
    let input = input.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let digits = input
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(input.len());
    let number = &input[..digits];
    let number = match number.find('.') {
        // A second '.' ends the number.
        Some(dot) => match number[dot + 1..].find('.') {
            Some(second) => &number[..dot + 1 + second],
            None => number,
        },
        None => number,
    };
    if !number.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let value = number.trim_end_matches('.').parse::<f32>().ok()?;
    Some(if input[number.len()..].starts_with('%') {
        HtmlDimension::Percentage(value)
    } else {
        HtmlDimension::Pixels(value)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn svg_size(
        attributes: &str,
        natural: Option<(f32, f32)>,
        cb_w: Option<f32>,
        cb_h: Option<f32>,
    ) -> (Replaced, usize) {
        let dom = Dom::parse_document(&format!("<!doctype html><img id='sized' {attributes}>"));
        let node = dom.get_by_id("sized").unwrap();
        let before = crate::img::SVG_URL_RATIO_READS.get();
        let result = size(
            &dom,
            node,
            ImageInput {
                density: 1.,
                dimension_source: node,
                natural,
                url: Some("data:image/svg+xml,%3Csvg%20viewBox='0%200%20300%20100'/%3E"),
            },
            cb_w,
            cb_h,
            Vp {
                w: 960.0,
                h: 1024.0,
            },
        )
        .unwrap();
        (result, crate::img::SVG_URL_RATIO_READS.get() - before)
    }

    /// `apply_fit` for a 200×100 natural image in a 100×100 content box.
    fn fit(style: &str, natural: Option<(f32, f32)>, ratio: Option<f32>) -> Replaced {
        let dom = Dom::parse_document(&format!(
            "<!doctype html><img id=fitted style='font-size:10px;{style}'>"
        ));
        let node = dom.get_by_id("fitted").unwrap();
        apply_fit(
            &dom,
            node,
            natural,
            ratio,
            100.0,
            100.0,
            Vp { w: 400.0, h: 300.0 },
        )
    }

    fn rect(result: &Replaced) -> (f32, f32, f32, f32, bool) {
        (
            result.off_x,
            result.off_y,
            result.paint_w,
            result.paint_h,
            result.crop,
        )
    }

    /// css-images-3 #the-object-fit: each value's concrete object size,
    /// centered by the initial `object-position: 50% 50%`.
    #[test]
    fn object_fit_values_size_the_object() {
        let natural = Some((200.0, 100.0));
        for (style, expected) in [
            ("", (0.0, 0.0, 100.0, 100.0, false)),
            ("object-fit:fill", (0.0, 0.0, 100.0, 100.0, false)),
            ("object-fit:contain", (0.0, 25.0, 100.0, 50.0, false)),
            ("object-fit:cover", (-50.0, 0.0, 200.0, 100.0, true)),
            // `none` keeps the natural size, clipped by the content box.
            ("object-fit:none", (-50.0, 0.0, 200.0, 100.0, true)),
            // Smaller of none and contain.
            ("object-fit:scale-down", (0.0, 25.0, 100.0, 50.0, false)),
        ] {
            assert_eq!(rect(&fit(style, natural, None)), expected, "{style}");
        }
        // A small image: `none` and `scale-down` keep its natural size.
        for style in ["object-fit:none", "object-fit:scale-down"] {
            assert_eq!(
                rect(&fit(style, Some((40.0, 20.0)), None)),
                (30.0, 40.0, 40.0, 20.0, false),
                "{style}"
            );
        }
        // Without natural dimensions, the natural ratio still fits the
        // object; `none` is a contain constraint against the default object
        // size (css-images-3 #default-sizing).
        for style in ["object-fit:contain", "object-fit:none"] {
            assert_eq!(
                rect(&fit(style, None, Some(2.0))),
                (0.0, 25.0, 100.0, 50.0, false),
                "{style}"
            );
        }
        assert_eq!(
            rect(&fit("object-fit:cover", None, None)),
            (0.0, 0.0, 100.0, 100.0, false)
        );
    }

    /// The painted rectangle of the frame of video `surface` after laying
    /// `dom` out again on its retained caches (as a live page's render does).
    fn video_frame_rect(dom: &Dom, surface: u64) -> crate::render::CssRect {
        let layout = crate::layout2::lay_out_graphical(
            dom,
            &url::Url::parse("https://example.test/").unwrap(),
            crate::layout2::Viewport::new(400.0, 300.0),
            &[],
            &Default::default(),
            &Default::default(),
        );
        layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                crate::render::DisplayCommand::Image { rect, handle, .. }
                    if handle.video_surface() == Some(surface) =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("the video paints its frame")
    }

    /// HTML Rendering #embedded-content-rendering-rules and
    /// #the-video-element: a video's frame is the largest one that keeps its
    /// aspect ratio within the element (`video { object-fit: contain }`), so
    /// a frame whose size arrives after the first layout (the player's
    /// metadata) letterboxes the element's already laid-out box. The natural
    /// size is a layout input no retained computation observed as an image
    /// read; the arrival must drop the element's cached boxes.
    #[test]
    fn a_video_whose_natural_size_arrives_later_is_letterboxed() {
        for (name, container, video_style) in [
            (
                "in flow",
                "width:300px;height:240px",
                "width:300px;height:240px;display:block",
            ),
            (
                "absolutely positioned",
                "position:relative;width:300px;height:240px",
                "position:absolute;inset:0;width:100%;height:100%",
            ),
            (
                "absolutely positioned, auto margins",
                "position:relative;width:300px;height:240px",
                "position:absolute;top:0;right:0;bottom:0;left:0;width:100%;height:100%;margin:auto",
            ),
        ] {
            let mut dom = Dom::parse_document(&format!(
                "<!doctype html><body style='margin:0'><div style='{container}'>\
                 <video id=v style='{video_style}'></video></div>"
            ));
            dom.set_inline_media(true);
            let video = dom.get_by_id("v").unwrap();
            let presentation = |natural| crate::dom::media::MediaPresentation {
                surface: 11,
                natural,
                show_poster: false,
                controls: None,
            };
            dom.set_media_presentation(video, Some(presentation(None)));
            // No natural size yet: the frame fills the box.
            assert_eq!(
                video_frame_rect(&dom, 11),
                crate::render::CssRect::new(0.0, 0.0, 300.0, 240.0),
                "{name}"
            );
            // 96x64 (3:2) in 300x240 (5:4): 300x200, centered vertically.
            dom.set_media_presentation(video, Some(presentation(Some((96, 64)))));
            assert_eq!(
                video_frame_rect(&dom, 11),
                crate::render::CssRect::new(0.0, 20.0, 300.0, 200.0),
                "{name}"
            );
            // A resize of the video (an adaptive stream switching
            // renditions) lays the frame out again.
            dom.set_media_presentation(video, Some(presentation(Some((64, 96)))));
            assert_eq!(
                video_frame_rect(&dom, 11),
                crate::render::CssRect::new(70.0, 0.0, 160.0, 240.0),
                "{name}"
            );
        }
    }

    /// css-images-3 #the-object-position: a `<position>` resolved with the
    /// concrete object size as the object area and the content box as the
    /// positioning area; percentages are of the box minus the object.
    #[test]
    fn object_position_places_the_object_in_the_box() {
        let natural = Some((200.0, 100.0));
        for (style, expected) in [
            ("object-fit:cover;object-position:left top", (0.0, 0.0)),
            ("object-fit:cover;object-position:right", (-100.0, 0.0)),
            ("object-fit:cover;object-position:25% 0", (-25.0, 0.0)),
            ("object-fit:cover;object-position:10px 2em", (10.0, 20.0)),
            // CSS Values 4 #position: `<position>` has no three-value form
            // (only background-position does), so this keeps the previous
            // declaration.
            (
                "object-fit:cover;object-position:right 10px top 0px",
                (-110.0, 0.0),
            ),
            (
                "object-fit:cover;object-position:right;object-position:right 10px top",
                (-100.0, 0.0),
            ),
            (
                "object-fit:contain;object-position:left 5px bottom 10%",
                (5.0, 45.0),
            ),
            (
                "object-fit:contain;object-position:calc(50% + 5px) top",
                (5.0, 0.0),
            ),
            ("object-fit:contain;object-position:bottom", (0.0, 50.0)),
        ] {
            let result = fit(style, natural, None);
            assert_eq!((result.off_x, result.off_y), expected, "{style}");
        }
        // Moving a fitting object outside the box needs clipping.
        assert!(fit("object-fit:contain;object-position:0 80px", natural, None).crop);
        assert!(!fit("object-fit:contain;object-position:0 50px", natural, None).crop);
    }

    #[test]
    fn ratio_only_svg_fits_the_content_space_after_horizontal_edges() {
        let (result, reads) = svg_size(
            "style='display:block;margin:5px;border:5px solid teal;padding:2px 3px'",
            Some((300., 100.)),
            Some(746.),
            None,
        );
        assert_eq!((result.box_w, result.box_h), (720., 240.));
        assert_eq!(reads, 1);
    }

    #[test]
    fn definite_svg_dimensions_skip_intrinsic_metadata() {
        for attributes in [
            "style='width:240px;height:120px'",
            "width='240' height='120'",
            "style='width:50%;height:50%'",
        ] {
            let (result, reads) = svg_size(attributes, None, Some(480.0), Some(240.0));
            assert_eq!((result.box_w, result.box_h), (240.0, 120.0));
            assert_eq!(reads, 0, "{attributes}");
        }
    }

    #[test]
    fn definite_svg_dimensions_keep_min_max_and_object_fit() {
        let (result, reads) = svg_size(
            "style='width:240px;height:120px;max-width:180px;min-height:150px;object-fit:contain'",
            Some((320.0, 160.0)),
            Some(480.0),
            Some(240.0),
        );
        assert_eq!((result.box_w, result.box_h), (180.0, 150.0));
        // Fitting uses the supplied natural dimensions, not URL metadata.
        assert_eq!((result.paint_w, result.paint_h), (180.0, 90.0));
        assert_eq!((result.off_x, result.off_y), (0.0, 30.0));
        assert!(!result.crop);
        assert_eq!(reads, 0);
    }

    #[test]
    fn auto_svg_axis_still_reads_exact_intrinsic_ratio() {
        for (style, expected) in [
            ("width:240px;height:auto", (240.0, 80.0)),
            ("width:auto;height:120px", (360.0, 120.0)),
            ("width:auto;height:auto", (480.0, 160.0)),
        ] {
            // Raster fallback deliberately differs from the exact SVG ratio.
            let (result, reads) = svg_size(
                &format!("style='{style}'"),
                Some((152.0, 144.0)),
                Some(480.0),
                Some(240.0),
            );
            assert_eq!((result.box_w, result.box_h), expected, "{style}");
            assert_eq!(reads, 1, "{style}");
        }
    }

    #[test]
    fn indefinite_svg_percentage_still_reads_intrinsic_ratio() {
        let (result, reads) = svg_size("style='width:240px;height:50%'", None, Some(480.0), None);
        assert_eq!((result.box_w, result.box_h), (240.0, 80.0));
        assert_eq!(reads, 1);
        // An authored auto overrides an HTML presentational height hint.
        let (result, reads) = svg_size(
            "width='240' height='120' style='height:auto'",
            None,
            Some(480.0),
            Some(240.0),
        );
        assert_eq!((result.box_w, result.box_h), (240.0, 80.0));
        assert_eq!(reads, 1);
    }

    /// Used box of an `<img>` with the given attributes and a decoded natural
    /// size, in a 480×240 containing block.
    fn image_box(attributes: &str, natural: Option<(f32, f32)>) -> (f32, f32) {
        let dom = Dom::parse_document(&format!("<!doctype html><img id='sized' {attributes}>"));
        let node = dom.get_by_id("sized").unwrap();
        let result = size(
            &dom,
            node,
            ImageInput {
                density: 1.,
                dimension_source: node,
                natural,
                url: None,
            },
            Some(480.0),
            Some(240.0),
            Vp {
                w: 960.0,
                h: 1024.0,
            },
        )
        .unwrap();
        (result.box_w, result.box_h)
    }

    #[test]
    fn zero_dimension_attributes_are_definite_sizes() {
        // HTML #dimRendering: img width/height map to the dimension
        // properties with the rules for parsing dimension values, which
        // accept zero (only the "ignoring zero" variant rejects it).
        let natural = Some((30.0, 30.0));
        assert_eq!(image_box("width=0 height=0", natural), (0.0, 0.0));
        assert_eq!(image_box("width=40 height=0", natural), (40.0, 0.0));
        assert_eq!(image_box("width=0 height=40", natural), (0.0, 40.0));
        assert_eq!(image_box("width='0.0' height='0px'", natural), (0.0, 0.0));
        // A single zero axis is still a specified size; the other axis
        // follows the natural ratio from it.
        assert_eq!(image_box("width=0", natural), (0.0, 0.0));
        assert_eq!(image_box("width=40 height=40", natural), (40.0, 40.0));
    }

    #[test]
    fn constraint_table_preserves_ratio() {
        let inf = f32::INFINITY;
        // Natural 800×320 (2.5:1), max-width 320 → scaled to 320×128.
        assert_eq!(
            constrain_ratio(800.0, 320.0, 0.0, 320.0, 0.0, inf),
            (320.0, 128.0)
        );
        // min-width pulls up, height follows the ratio.
        assert_eq!(
            constrain_ratio(100.0, 50.0, 200.0, inf, 0.0, inf),
            (200.0, 100.0)
        );
        // max-height governs when it is the tighter constraint.
        assert_eq!(
            constrain_ratio(800.0, 320.0, 0.0, 400.0, 0.0, 80.0),
            (200.0, 80.0)
        );
        // Both under: the LARGER scale-up wins (table's min/min row).
        assert_eq!(constrain_ratio(100.0, 50.0, 300.0, inf, 0.0, inf).0, 300.0);
        // Cross violations pin both.
        assert_eq!(
            constrain_ratio(100.0, 500.0, 200.0, inf, 0.0, 300.0),
            (200.0, 300.0)
        );
    }

    #[test]
    fn ratio_parsing() {
        assert_eq!(parse_ratio("16 / 9"), Some(16.0 / 9.0));
        assert_eq!(parse_ratio("2"), Some(2.0));
        assert_eq!(parse_ratio("auto 4/3"), Some(4.0 / 3.0));
        assert_eq!(parse_ratio("auto"), None);
        assert_eq!(parse_ratio("0/5"), None);
    }
}
