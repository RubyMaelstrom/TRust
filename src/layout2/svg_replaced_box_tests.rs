//! An inline outer `<svg>` in an HTML document is a CSS replaced element
//! (CSS 2 §10.3.2 #inline-replaced-width, SVG 2 coords.html#ViewportSpace):
//! the element itself, styled by its own cascade, paints its background,
//! border and outline around replaced content placed in its content box
//! (CSS 2 Appendix E #painting-order step 7.2.1), and that content clips to
//! the curved content edge (CSS Backgrounds 3 #corner-clipping). These run the
//! static (pre-script) document paths, which used to swap the element for a
//! synthetic `<img>` and so lost its class/id selectors.

use std::collections::HashMap;

use url::Url;

use crate::core::{CssPoint, CssSize};
use crate::dom::{DOCUMENT, Dom, NodeId};
use crate::render::headless::scene_for_html;
use crate::render::vello_cpu::{OwnedRgbaFrame, VelloCpuRenderer};
use crate::render::vello_hybrid::VelloHybridRenderer;
use crate::render::{DisplayCommand, PageHitIndex, Scene};

const SIZE: (f32, f32) = (200., 120.);

/// `.box`: border box 10..72 on both axes (margin 10, border 5, padding 6,
/// content 21..61), outline 7..10/72..75. An `img` rule must not reach it.
/// `#round`: a 60px circle at (100,10) whose square content fills it.
/// `#clip`: border box 100..150 × 80..110 with a content-box-clipped
/// background behind a half-width red rect.
const FIXTURE: &str = r#"<!doctype html><style>
body { margin: 0; background: white }
img { border: 9px solid rgb(255, 0, 0) }
svg.box { display: block; margin: 10px; width: 40px; height: 40px; padding: 6px;
  border: 5px solid rgb(0, 0, 255); background: rgb(0, 255, 0);
  outline: 3px solid rgb(255, 0, 255) }
#round { position: absolute; left: 100px; top: 10px; width: 60px; height: 60px;
  border-radius: 50% }
#clip { position: absolute; left: 100px; top: 80px; width: 40px; height: 20px;
  padding: 5px; background: rgb(0, 255, 0); background-clip: content-box }
</style>
<svg class=box viewBox="0 0 10 10"><rect width="10" height="10" fill="rgb(255,0,0)"/></svg>
<svg id=round viewBox="0 0 10 10" preserveAspectRatio="none"><rect width="10" height="10" fill="rgb(255,0,0)"/></svg>
<svg id=clip viewBox="0 0 20 10" preserveAspectRatio="none"><rect width="10" height="10" fill="rgb(255,0,0)"/></svg>"#;

const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const MAGENTA: [u8; 4] = [255, 0, 255, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];

fn base() -> Url {
    Url::parse("https://example.test/").unwrap()
}

fn scene() -> Scene {
    scene_for_html(FIXTURE, &base(), CssSize::new(SIZE.0, SIZE.1))
}

fn pixel(frame: &OwnedRgbaFrame, x: usize, y: usize) -> [u8; 4] {
    let at = (y * frame.size.width as usize + x) * 4;
    frame.pixels[at..at + 4].try_into().unwrap()
}

fn check_svg_box_pixels(frame: &OwnedRgbaFrame, renderer: &str) {
    let expect = |x: usize, y: usize, color: [u8; 4], what: &str| {
        let got = pixel(frame, x, y);
        assert!(
            got.iter().zip(color).all(|(a, b)| a.abs_diff(b) <= 2),
            "{renderer}: {what} at ({x},{y}) is {got:?}, expected {color:?}"
        );
    };
    expect(41, 41, RED, "replaced content in the content box");
    for (x, y) in [(18, 41), (64, 41), (41, 18), (41, 64)] {
        expect(x, y, GREEN, "background under the padding");
    }
    for (x, y) in [(12, 41), (69, 41), (41, 12), (41, 69)] {
        expect(x, y, BLUE, "the svg's own 5px border, not img's");
    }
    for (x, y) in [(8, 41), (73, 41), (41, 8), (41, 73)] {
        expect(x, y, MAGENTA, "outline outside the border edge");
    }
    expect(4, 41, WHITE, "nothing beyond the outline");
    expect(130, 40, RED, "rounded content center");
    for (x, y) in [(103, 13), (157, 13), (103, 67), (157, 67)] {
        expect(x, y, WHITE, "content clipped to the curved content edge");
    }
    expect(115, 95, RED, "drawn half of the clipped svg");
    expect(
        135,
        95,
        GREEN,
        "content-box background behind transparent content",
    );
    expect(
        102,
        95,
        WHITE,
        "background-clip: content-box leaves padding bare",
    );
    expect(
        135,
        82,
        WHITE,
        "background-clip: content-box leaves padding bare",
    );
}

#[test]
fn inline_svg_paints_its_box_decorations_with_vello_cpu() {
    let frame = VelloCpuRenderer::new().render_rgba(&scene()).unwrap();
    check_svg_box_pixels(&frame, "Vello CPU");
}

#[test]
fn inline_svg_paints_its_box_decorations_with_hybrid() {
    let Ok(mut renderer) = futures::executor::block_on(VelloHybridRenderer::new_headless()) else {
        eprintln!("Inline svg box regression not exercised: no Hybrid adapter");
        return;
    };
    let frame = renderer.render_rgba(&scene()).unwrap();
    check_svg_box_pixels(&frame, "Hybrid");
}

fn svg_by_class(dom: &Dom, class: &str) -> NodeId {
    dom.descendants(DOCUMENT)
        .find(|&node| dom.tag_name(node) == Some("svg") && dom.attr(node, "class") == Some(class))
        .unwrap()
}

#[test]
fn svg_document_auto_axes_use_the_viewport_before_applying_viewbox() {
    // CSS Images 3 #object-negotiation, SVG 2 #ComputingAViewportsTransform.
    // The viewport is 2:1 and the drawing is square. Meet/slice is
    // resolved by the SVG renderer *inside* that viewport.
    for sizing in [
        "",
        r#"style="width:auto;height:auto""#,
        r#"width="100%" height="100%""#,
    ] {
        let mut live = Dom::parse_document(
            r#"<!doctype html><body style="margin:0"><iframe id=f style="display:block;width:300px;height:150px;border:0"></iframe>"#,
        );
        let frame = live.get_by_id("f").unwrap();
        let image = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" id="vector" {sizing}
            viewBox="0 0 10 10"><rect width="10" height="10" fill="red"/></svg>"#
        );
        live.install_frame_xml_document(
            frame,
            &image,
            "https://frame.test/chart.svg",
            "image/svg+xml",
        );
        let baked = Dom::parse_document(&live.serialize(DOCUMENT));
        let settled = Dom::parse_document(&live.serialize_live(DOCUMENT, &Default::default()));
        let standalone = Dom::parse_xml_page(&image, "image/svg+xml");
        for dom in [&live, &baked, &settled, &standalone] {
            let svg = dom.get_by_id("vector").unwrap();
            let layout = crate::layout2::lay_out_graphical(
                dom,
                &base(),
                crate::layout2::Viewport::new(300., 150.),
                &[],
                &HashMap::new(),
                &Default::default(),
            );
            let rect = layout
                .paint
                .primitives
                .iter()
                .find_map(|command| match command {
                    DisplayCommand::Image { node, rect, .. } if *node == svg => Some(rect),
                    _ => None,
                })
                .expect("SVG drawing");
            assert_eq!(
                (rect.width, rect.height),
                (300., 150.),
                "{sizing}: {}",
                dom.serialize(DOCUMENT)
            );
        }
    }
}

#[test]
fn nested_svg_document_still_paints_after_a_presentation_relayout() {
    // HTML #read-xml, SVG 2 #ViewportSpace. An image-size update can
    // reparse the presentation of a page whose actor has gone idle.
    let mut live = Dom::parse_document(
        r#"<!doctype html><body style="margin:0"><iframe id=f style="display:block;width:160px;height:90px;border:0"></iframe>"#,
    );
    let frame = live.get_by_id("f").unwrap();
    live.install_frame_xml_document(
        frame,
        r##"<svg xmlns="http://www.w3.org/2000/svg" id="vector"
        width="110" height="80" viewBox="0 0 22 16"><style>rect{fill:#234567}</style>
        <rect width="22" height="16"/><script>never()</script></svg>"##,
        "https://frame.test/chart.svg",
        "image/svg+xml",
    );
    let baked = Dom::parse_document(&live.serialize(DOCUMENT));
    let settled = Dom::parse_document(&live.serialize_live(DOCUMENT, &Default::default()));
    for dom in [&live, &baked, &settled] {
        let svg = dom.get_by_id("vector").unwrap();
        assert!(super::replaced::is_inline_svg(dom, svg));
        assert_eq!(dom.attr(svg, "viewBox"), Some("0 0 22 16"));
        let layout = crate::layout2::lay_out_graphical(
            dom,
            &base(),
            crate::layout2::Viewport::new(440., 320.),
            &[],
            &HashMap::new(),
            &Default::default(),
        );
        let rect = layout
            .paint
            .primitives
            .iter()
            .find_map(|command| match command {
                DisplayCommand::Image { node, rect, .. } if *node == svg => Some(rect),
                _ => None,
            })
            .expect("nested SVG image");
        assert_eq!(
            (rect.x, rect.y, rect.width, rect.height),
            (0., 0., 110., 80.)
        );
        let markup = String::from_utf8(
            crate::img::decode_data_url(&layout.paint.image_requests[0].source).unwrap(),
        )
        .unwrap();
        assert!(markup.contains("#234567"), "{markup}");
        assert!(!markup.contains("<script"));
    }
}

#[test]
fn inline_svg_geometry_and_hit_testing_follow_its_painted_box() {
    // CSSOM View measures the svg's border box; the replaced content paints
    // in its content box. The shape wins over its filled area. Only the
    // enclosing svg is sensitive in the padding.
    let dom = Dom::parse_document(FIXTURE);
    let svg = svg_by_class(&dom, "box");
    let layout = crate::layout2::lay_out_graphical(
        &dom,
        &base(),
        crate::layout2::Viewport::new(SIZE.0, SIZE.1),
        &[],
        &HashMap::new(),
        &crate::layout2::ImageSizes::new(),
    );
    let border_box = layout.boxes[&svg];
    assert_eq!(
        (
            border_box.left,
            border_box.top,
            border_box.width,
            border_box.height
        ),
        (10., 10., 62., 62.)
    );
    let content = layout
        .paint
        .primitives
        .iter()
        .find_map(|command| match command {
            DisplayCommand::Image { rect, node, .. } if *node == svg => Some(*rect),
            _ => None,
        })
        .expect("the svg's replaced content paints");
    assert_eq!(
        (content.x, content.y, content.width, content.height),
        (21., 21., 40., 40.)
    );
    let mut index = PageHitIndex::new(&layout.paint);
    let red = dom
        .descendants(svg)
        .find(|&id| dom.tag_name(id) == Some("rect"))
        .unwrap();
    for (point, expected) in [
        (CssPoint::new(41., 41.), red),
        (CssPoint::new(18., 41.), svg),
    ] {
        let hits = index.query(
            &layout.paint,
            CssSize::new(SIZE.0, SIZE.1),
            CssPoint::default(),
            point,
            0.,
        );
        assert_eq!(
            hits.first().map(|hit| hit.node),
            Some(expected),
            "{point:?}"
        );
        assert!(hits.iter().any(|hit| hit.node == svg));
    }
}

#[test]
fn inline_svg_hits_use_the_same_geometry_in_the_index_and_scene() {
    let dom = Dom::parse_document(
        r##"<!doctype html><style>
      body{margin:0}svg{display:block;width:200px;height:120px}
      #front{fill:none;stroke:transparent;stroke-width:4}
    </style><svg id="root" viewBox="0 0 100 60">
      <defs><circle id="model" cx="10" cy="10" r="8"/>
        <clipPath id="half"><rect width="8" height="25"/></clipPath>
      </defs>
      <rect id="base" width="100" height="60"/>
      <a href="page"><circle id="front" cx="20" cy="20" r="10"/></a>
      <g transform="translate(45,5)" clip-path="url(#half)">
        <rect id="slice" width="20" height="20" opacity="0"/>
      </g>
      <use id="instance" href="#model" x="65"/>
      <path id="ring" fill-rule="evenodd" d="M54 32h30v22h-30zM60 35h18v16h-18z"/>
      <path id="dashes" d="M5 45H40" stroke-width="3" stroke-dasharray="5 5" stroke="red" fill="none"/>
      <rect id="omitted" display="none" x="0" y="0" width="100" height="60"/>
    </svg>"##,
    );
    let layout = crate::layout2::lay_out_graphical(
        &dom,
        &base(),
        crate::layout2::Viewport::new(SIZE.0, SIZE.1),
        &[],
        &HashMap::new(),
        &crate::layout2::ImageSizes::new(),
    );
    let viewport = CssSize::new(SIZE.0, SIZE.1);
    let mut index = PageHitIndex::new(&layout.paint);
    for (x, y, id) in [
        (20., 20., "base"),
        (30., 20., "front"),
        (32., 20., "front"),
        (50., 16., "slice"),
        (58., 16., "base"),
        (75., 10., "instance"),
        (56., 43., "ring"),
        (65., 43., "base"),
        (6., 45., "dashes"),
        (12., 45., "base"),
    ] {
        let pt = CssPoint::new(x * 2., y * 2.);
        let expected = dom.get_by_id(id).unwrap();
        let hits = index.query(&layout.paint, viewport, CssPoint::default(), pt, 0.);
        let scene =
            crate::render::page_element_hits_at(&layout.paint, viewport, CssPoint::default(), pt);
        let nodes =
            |list: &[crate::render::PageHit]| list.iter().map(|h| h.node).collect::<Vec<_>>();
        assert_eq!(nodes(&hits), nodes(&scene), "{pt:?}");
        assert_eq!(
            hits.first().map(|h| h.node),
            Some(expected),
            "{pt:?} {id} {hits:?}"
        );
        assert!(
            hits.iter()
                .all(|h| h.node != dom.get_by_id("model").unwrap())
        );
        if id == "front" {
            let hit = crate::render::page_activation_hit_at(
                &layout.paint,
                viewport,
                CssPoint::default(),
                pt,
            )
            .unwrap();
            assert_eq!(hit.node, expected);
            assert!(hit.link.is_some());
        }
    }
}

#[test]
fn inline_svg_viewport_survives_an_unresolved_reference() {
    let mut dom = Dom::parse_document(
        r##"<!doctype html><style>
        body { margin:0 }
        main { display:flex; align-items:center; width:200px; height:44px }
        .control { display:flex; align-items:center; padding:0 8px; height:36px }
        .icon { width:20px; height:20px }
        #editor { flex:1 }
        </style>
        <svg style="display:none"><symbol id="symbol" viewBox="0 0 20 20">
          <path d="M0 0h20v20H0z"/>
        </symbol></svg>
        <main>
          <div id="control" class="control"><svg id="icon" class="icon" viewBox="0 0 20 20">
            <use id="reference" href="#pending"/>
          </svg></div>
          <div id="editor">Editor</div>
        </main>"##,
    );
    let icon = dom.get_by_id("icon").unwrap();
    let control = dom.get_by_id("control").unwrap();
    let editor = dom.get_by_id("editor").unwrap();
    let measure = |dom: &Dom| {
        crate::layout2::lay_out_graphical(
            dom,
            &base(),
            crate::layout2::Viewport::new(SIZE.0, SIZE.1),
            &[],
            &HashMap::new(),
            &crate::layout2::ImageSizes::new(),
        )
    };
    let image_is_painted = |commands: &[DisplayCommand]| {
        commands
            .iter()
            .any(|command| matches!(command, DisplayCommand::Image { node, .. } if *node == icon))
    };
    let pending = measure(&dom);
    assert_eq!(
        (pending.boxes[&icon].width, pending.boxes[&icon].height),
        (20., 20.)
    );
    assert_eq!(pending.boxes[&control].width, 36.);
    assert_eq!(pending.boxes[&editor].width, 164.);
    assert!(!image_is_painted(&pending.paint.primitives));

    dom.set_attr(dom.get_by_id("reference").unwrap(), "href", "#symbol");
    let ready = measure(&dom);
    for node in [icon, control, editor] {
        assert_eq!(pending.boxes[&node], ready.boxes[&node]);
    }
    assert!(image_is_painted(&ready.paint.primitives));
}

#[test]
fn empty_inline_svg_paints_and_hits_its_box_without_an_image() {
    let dom = Dom::parse_document(
        r##"<!doctype html><style>
        body {margin:0;background:white;line-height:0}
        svg {vertical-align:top;width:40px;height:20px;padding:4px;cursor:pointer;
             background:#00ff00;border:2px solid #0000ff}
        </style><svg id="icon"><use href="#missing"/></svg>"##,
    );
    let icon = dom.get_by_id("icon").unwrap();
    let scene = crate::render::headless::scene_for_dom(
        &dom,
        &base(),
        CssSize::new(SIZE.0, SIZE.1),
        &[],
        &HashMap::new(),
        &crate::layout2::ImageSizes::new(),
        Default::default(),
    );
    let frame = VelloCpuRenderer::new().render_rgba(&scene).unwrap();
    assert_eq!(pixel(&frame, 26, 16), GREEN);
    assert_eq!(pixel(&frame, 1, 16), BLUE);
    assert_eq!(pixel(&frame, 54, 16), WHITE);
    assert_eq!(
        scene
            .page_hit_at(CssPoint::new(26., 16.))
            .map(|hit| hit.node),
        Some(icon)
    );
}

#[test]
fn inline_svg_sizing_does_not_depend_on_drawable_contents() {
    let dom = Dom::parse_document(
        r#"<style>body {margin:0} div {width:400px; height:200px}</style>
        <div><svg id="empty"></svg></div>
        <div><svg id="pending" style="width:44px"><use href="missing.svg#symbol"/></svg></div>
        <div><svg id="ready" style="width:44px"><rect width="10" height="10"/></svg></div>
        <div><svg id="height" height="30"></svg></div>
        <div><svg id="viewBox" viewBox="0 0 60 20"></svg></div>
        <div><svg id="ratio" style="height:30px" viewBox="0 0 20 10"></svg></div>
        <div><svg id="preferred" style="height:30px;aspect-ratio:3" viewBox="0 0 20 10"></svg></div>
        <div><svg id="natural" style="height:30px;aspect-ratio:3 auto" viewBox="0 0 20 10"></svg></div>
        <div><svg id="overridden" width="50" height="50" style="width:auto;height:auto"></svg></div>
        <div style="display:flex;align-items:start;height:auto">
          <svg id="flex-empty" style="width:44px"></svg>
          <svg id="flex-ready" style="width:44px"><rect width="10" height="10"/></svg>
        </div>
        <div><svg id="hidden" style="display:none;width:20px;height:20px"></svg></div>
        <div><svg id="contents" style="display:contents">
          <svg id="nested" width="20" height="20"><rect width="10" height="10"/></svg>
        </svg></div>
        <div style="display:contents">
          <svg id="inherit" style="display:inherit" width="20" height="20"></svg>
        </div>"#,
    );
    let layout = crate::layout2::lay_out_graphical(
        &dom,
        &base(),
        crate::layout2::Viewport::new(500., 1200.),
        &[],
        &HashMap::new(),
        &crate::layout2::ImageSizes::new(),
    );
    for (id, expected) in [
        ("empty", (300., 150.)),
        ("pending", (44., 150.)),
        ("ready", (44., 150.)),
        ("height", (300., 30.)),
        ("viewBox", (400., 400. / 3.)),
        ("ratio", (60., 30.)),
        ("preferred", (90., 30.)),
        ("natural", (60., 30.)),
        ("overridden", (300., 150.)),
        ("flex-empty", (44., 150.)),
        ("flex-ready", (44., 150.)),
    ] {
        let rect = layout.boxes[&dom.get_by_id(id).unwrap()];
        assert!(
            (rect.width - expected.0).abs() < 0.001 && (rect.height - expected.1).abs() < 0.001,
            "{id}: {rect:?}, expected {expected:?}"
        );
    }
    for id in ["hidden", "contents", "nested", "inherit"] {
        assert!(
            !layout.boxes.contains_key(&dom.get_by_id(id).unwrap()),
            "{id}"
        );
    }
    for id in ["contents", "inherit"] {
        assert_eq!(
            dom.cssom_resolved_value(dom.get_by_id(id).unwrap(), "display")
                .as_deref(),
            Some("none"),
            "{id}"
        );
    }
}

#[test]
fn terminal_inline_svg_sits_in_its_content_box() {
    // The terminal's static renderer lays the same replaced box out in
    // 8×16 cells: border 8px + padding 16px = 3 columns, border 8px +
    // padding 8px = 1 row, and the 48×32px content box is 6×2 cells. A type
    // selector for `img` does not match the svg.
    let html = r#"<style>body{margin:0} img{border:16px solid red}
        svg.box{display:block;width:48px;height:32px;padding:8px 16px;
        border:8px solid blue;background:green}</style>
        <svg class=box viewBox="0 0 3 2"><rect width="3" height="2"/></svg>"#;
    let svg = svg_by_class(&Dom::parse_document(html), "box");
    // The first pass discovers the svg's image; the frontend decodes it and
    // lays the page out again.
    let pending = crate::http::parse(
        &base(),
        "text/html",
        html.as_bytes(),
        40,
        24,
        &crate::layout2::ImageSizes::new(),
    );
    let source = pending
        .image_urls
        .iter()
        .find(|source| source.starts_with("data:image/svg+xml"))
        .cloned()
        .expect("the inline svg's image is discovered");
    let decoded = crate::layout2::ImageSizes::from([(source.clone(), (48, 32))]);
    let doc = crate::http::parse(&base(), "text/html", html.as_bytes(), 40, 24, &decoded);
    let image = doc
        .rows
        .iter()
        .enumerate()
        .find_map(|(row, line)| {
            line.items
                .iter()
                .find(|item| item.image.as_deref() == Some(source.as_str()))
                .map(|item| (row, item.col, item.width, item.height, item.node))
        })
        .unwrap_or_else(|| panic!("no svg image item: {:#?}", doc.rows));
    assert_eq!(image, (1, 3, 6, 2, svg));
}
