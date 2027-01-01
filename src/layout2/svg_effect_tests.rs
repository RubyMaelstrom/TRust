//! End-to-end conformance for CSS effects that reference SVG resources or
//! read the backdrop: Filter Effects 1 `filter: <url>`, Filter Effects 2
//! `backdrop-filter`, CSS Masking 1 `clip-path` (`<url>`, `path()`,
//! `shape()`, box values) and `mask-image: <url>` to a `mask` element.
//! Documents are laid out and painted by the graphical adapter, then
//! rasterized by the CPU reference renderer.

use std::collections::HashMap;

use url::Url;

use crate::core::{CssPoint, CssSize};
use crate::dom::Dom;
use crate::render::vello_cpu::{OwnedRgbaFrame, VelloCpuRenderer};
use crate::render::{DisplayCommand, ImageStore, PaintShape, Scene};

const SIZE: (f32, f32) = (200., 100.);

/// Lay out and paint `html`, decoding the `data:` images it requests (the
/// generated mask documents) before painting it again.
fn render(html: &str) -> (Scene, OwnedRgbaFrame) {
    render_page(Dom::parse_document(html))
}
fn render_page(dom: Dom) -> (Scene, OwnedRgbaFrame) {
    let base = Url::parse("https://example.test/page.html").unwrap();
    let store = ImageStore::default();
    let mut sizes = HashMap::new();
    // Document SVG images carry the current navigation, which concurrently
    // running tests may advance: lay out until a pass needs no new image,
    // and paint that pass.
    let mut layout;
    let mut passes = 0;
    loop {
        layout = crate::layout2::lay_out_graphical(
            &dom,
            &base,
            crate::layout2::Viewport::new(SIZE.0, SIZE.1),
            &[],
            &HashMap::new(),
            &sizes,
        );
        let mut decoded_any = false;
        for request in &layout.paint.image_requests {
            if sizes.contains_key(&request.source) {
                continue;
            }
            if let Some(Ok(image)) = crate::img::decode_graphical_svg_data_url(&request.source) {
                sizes.insert(request.source.clone(), (image.width, image.height));
                store.insert(request.handle, image);
                decoded_any = true;
            }
        }
        passes += 1;
        if !decoded_any || passes == 8 {
            break;
        }
    }
    let mut scene = Scene {
        viewport: crate::core::ViewportMetrics::from_physical(
            crate::core::PhysicalSize::new(SIZE.0 as u32, SIZE.1 as u32),
            crate::core::ScaleFactor::default(),
        ),
        primitives: Vec::new(),
        controls: Vec::new(),
        content_viewport: crate::render::CssRect::new(0., 0., SIZE.0, SIZE.1),
        image_store: store,
        canvas_images: Default::default(),
        page_scroll_containers: Vec::new(),
        page_size: CssSize::default(),
    };
    scene.append_page(&layout.paint, CssPoint::default());
    let frame = VelloCpuRenderer::new().render_rgba(&scene).unwrap();
    (scene, frame)
}

fn pixel(frame: &OwnedRgbaFrame, x: usize, y: usize) -> [u8; 4] {
    let at = (y * frame.size.width as usize + x) * 4;
    frame.pixels[at..at + 4].try_into().unwrap()
}

const RED: [u8; 4] = [255, 0, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];

#[test]
fn svg_filter_references_run_their_primitive_tree() {
    // Filter Effects 1 #FilterProperty `<url>`: the referenced filter's
    // primitives replace the element's rendering; feFlood + feComposite in
    // recolors its silhouette.
    let (_, frame) = render(
        r##"<body style="margin:0;background:white">
        <svg width=0 height=0 style="position:absolute"><filter id=recolor x=0 y=0 width=1 height=1>
          <feFlood flood-color="blue"/><feComposite in2="SourceGraphic" operator="in"/>
        </filter><filter id=empty></filter><rect id=not-a-filter/></svg>
        <div style="position:absolute;left:10px;top:10px;width:40px;height:40px;background:red;filter:url(#recolor)"></div>
        <div style="position:absolute;left:60px;top:10px;width:40px;height:40px;background:red;filter:url(#missing) invert(1)"></div>
        <div style="position:absolute;left:110px;top:10px;width:40px;height:40px;background:red;filter:url(#not-a-filter)"></div>
        <div style="position:absolute;left:160px;top:10px;width:30px;height:40px;background:red;filter:url(#empty)"></div>"##,
    );
    assert_eq!(pixel(&frame, 30, 30), BLUE);
    // An invalid reference ignores the whole chain (no invert either).
    assert_eq!(pixel(&frame, 80, 30), RED);
    assert_eq!(pixel(&frame, 130, 30), RED);
    // A filter without primitives does not render the element.
    assert_eq!(pixel(&frame, 175, 30), WHITE);
}

#[test]
fn svg_filter_lengths_follow_primitive_units_and_turbulence_fills_its_subregion() {
    let (_, frame) = render(
        r##"<body style="margin:0;background:white">
        <svg width=0 height=0 style="position:absolute">
          <filter id=shift primitiveUnits="objectBoundingBox" x="0" y="0" width="2" height="1">
            <feOffset dx="0.5"/>
          </filter>
          <filter id=noise x=0 y=0 width=1 height=1 color-interpolation-filters="sRGB">
            <feTurbulence baseFrequency="0.05" numOctaves="2" type="fractalNoise" seed="3"/>
            <feColorMatrix values="0 0 0 0 0  0 0 0 0 0  0 0 0 0 0  0 0 0 0 1"/>
          </filter>
        </svg>
        <div style="position:absolute;left:0;top:0;width:40px;height:40px;background:red;filter:url(#shift)"></div>
        <div style="position:absolute;left:100px;top:0;width:80px;height:80px;filter:url(#noise)"></div>"##,
    );
    // dx 0.5 of the 40px bounding box moves the box 20px right.
    assert_eq!(pixel(&frame, 10, 20), WHITE);
    assert_eq!(pixel(&frame, 30, 20), RED);
    assert_eq!(pixel(&frame, 55, 20), RED);
    // Opaque black noise covers the element's box only.
    assert_eq!(pixel(&frame, 140, 40), [0, 0, 0, 255]);
    assert_eq!(pixel(&frame, 190, 40), WHITE);
}

#[test]
fn backdrop_filter_reads_content_behind_the_element() {
    // Filter Effects 2 #backdrop-filter-operation: the backdrop behind the
    // border box is filtered; the element's own background paints over it.
    let (scene, frame) = render(
        r#"<body style="margin:0;background:white">
        <div style="position:absolute;left:0;top:0;width:100px;height:100px;background:red"></div>
        <div id=glass style="position:absolute;left:50px;top:20px;width:100px;height:60px;backdrop-filter:invert(1)"></div>
        <div style="position:absolute;left:0;top:90px;width:200px;height:10px;backdrop-filter:url(#none)"></div>"#,
    );
    assert_eq!(pixel(&frame, 75, 50), [0, 255, 255, 255], "inverted red");
    assert_eq!(pixel(&frame, 125, 50), [0, 0, 0, 255], "inverted white");
    assert_eq!(pixel(&frame, 25, 50), RED);
    // An invalid reference ignores the backdrop filter.
    assert_eq!(pixel(&frame, 150, 95), WHITE);
    assert!(scene.primitives.iter().any(|command| matches!(
        command,
        DisplayCommand::PushLayer(layer) if layer.backdrop.is_some()
    )));
}

#[test]
fn hidden_backdrop_and_inline_svg_allow_visible_descendants() {
    // CSS Display 3 #visibility and SVG 2 #VisibilityControl. A hidden
    // ancestor suppresses both the backdrop and inherited SVG paint, while
    // explicitly visible descendants of each still paint.
    let (scene, frame) = render(
        r#"<!doctype html><body style="margin:0;background:white">
        <div style="visibility:hidden">
          <div style="position:absolute;top:0;left:0;width:100px;height:80px;backdrop-filter:invert(1)">
            <div style="visibility:visible;background:blue;width:20px;height:20px"></div>
          </div>
          <svg viewBox="0 0 80 80" width="80" height="80" style="position:absolute;top:0;left:100px">
            <rect width="40" height="80" fill="red"/>
            <rect x="40" width="40" height="80" fill="blue" style="visibility:visible"/>
          </svg>
        </div>"#,
    );
    assert_eq!(pixel(&frame, 10, 10), BLUE);
    assert_eq!(pixel(&frame, 50, 50), WHITE);
    assert_eq!(pixel(&frame, 120, 40), WHITE);
    assert_eq!(pixel(&frame, 160, 40), BLUE);
    assert!(!scene.primitives.iter().any(|command| matches!(
        command,
        DisplayCommand::PushLayer(layer) if layer.backdrop.is_some()
    )));
}

#[test]
fn backdrop_filter_stops_at_backdrop_roots_and_contains_fixed_boxes() {
    // #BackdropRoot: an ancestor with opacity < 1 bounds the backdrop. The
    // page's red is behind the root, so only the root's own (transparent)
    // content is inverted, and the element shows the page as it is.
    let (_, frame) = render(
        r#"<body style="margin:0;background:red">
        <div style="opacity:0.999;position:absolute;inset:0">
          <div style="position:absolute;left:0;top:0;width:200px;height:100px;backdrop-filter:invert(1)">
            <div style="position:fixed;left:10px;top:10px;width:10px;height:10px;background:blue"></div>
          </div>
        </div>"#,
    );
    let shown = pixel(&frame, 100, 50);
    assert!(shown[0] > 250 && shown[1] < 5, "{shown:?}");
    let fixed = pixel(&frame, 15, 15);
    assert!(fixed[0] < 5 && fixed[2] > 250, "{fixed:?}");
}

#[test]
fn css_clip_zoom_scales_local_distances_once_including_paths_and_svg_transforms() {
    let dom = Dom::parse_document(
        r##"<!doctype html>
      <style>body{margin:0;background:white}div{background:red;width:40px;height:45px;zoom:2;position:absolute;cursor:pointer}
        #triangle{clip-path:path("M0 0L40 0L0 45Z")}
        #box{left:50px;clip-path:url(#half)}</style>
      <svg width="0" height="0" style="position:absolute"><clipPath id="half" clipPathUnits="objectBoundingBox" transform="translate(20 0)">
        <rect width=".5" height="1"/></clipPath></svg>
      <div id="triangle"></div><div id="box"></div>"##,
    );
    let first = dom.get_by_id("triangle").unwrap();
    let second = dom.get_by_id("box").unwrap();
    let (scene, frame) = render_page(dom);
    for (x, y, id) in [
        (53, 10, Some(first)),
        (70, 75, None),
        (115, 60, None),
        (151, 60, Some(second)),
        (175, 10, Some(second)),
    ] {
        let pt = CssPoint::new(x as f32, y as f32);
        assert_eq!(
            pixel(&frame, x, y),
            if id.is_some() { RED } else { WHITE },
            "pixels {pt:?}"
        );
        let got = scene
            .page_hit_at(pt)
            .map(|hit| hit.node)
            .filter(|n| *n == first || *n == second);
        assert_eq!(got, id, "hit {pt:?}");
    }
}

#[test]
fn svg_transforms_map_paint_and_hit_regions_through_the_same_reference_box() {
    let dom = Dom::parse_document(
        r##"<!doctype html><style>
        body{margin:0;background:white}svg{display:block;cursor:crosshair}rect{fill:red}
        #g{scale:2;translate:calc(25% - 10px) 10px}
        #r{transform-box:fill-box;transform-origin:center;rotate:90deg;scale:200%}
        #t{transform:none}
        </style><svg id="s" width="200" height="100">
          <g transform="translate(5,0)"><g id="g" transform="translate(5,0)">
            <rect id="a" x="5" y="5" width="10" height="10"/>
          </g></g>
          <rect id="r" x="110" y="40" width="40" height="20"/>
          <rect id="t" x="5" y="60" width="20" height="20" transform="translate(30,0)"/>
        </svg>"##,
    );
    // a maps to (65,20)..(85,40). r rotates around (130,50), so
    // its vertical extent is now 10..90. t cancels its attribute.
    let checks = [
        (10, 10, "s"),
        (55, 25, "s"),
        (70, 25, "a"),
        (80, 35, "a"),
        (90, 35, "s"),
        (125, 15, "r"),
        (143, 85, "r"),
        (145, 95, "s"),
        (152, 50, "s"),
        (16, 70, "t"),
        (45, 70, "s"),
    ]
    .map(|(x, y, name)| {
        (
            x,
            y,
            dom.get_by_id(name).unwrap(),
            if name == "s" { WHITE } else { RED },
        )
    });
    let (scene, frame) = render_page(dom);
    for (x, y, id, color) in checks {
        let p = CssPoint::new(x as f32, y as f32);
        assert_eq!(pixel(&frame, x, y), color, "pixel {p:?}");
        assert_eq!(
            scene.page_hit_at(p).map(|hit| hit.node),
            Some(id),
            "hit {p:?}"
        );
    }
}

#[test]
fn svg_non_scaling_strokes_use_host_lengths_for_uniform_and_anisotropic_transforms() {
    // SVG 2 #non-scaling-stroke. Both sides are 8px thick despite
    // differing X and Y scales. The second rectangle paints its stroke
    // behind its fill. The rightmost edge follows ordinary scaling.
    let dom = Dom::parse_document(
        r##"<!doctype html><style>
        body{margin:0;background:white}svg{display:block;cursor:crosshair}
        rect,path{stroke:red;stroke-width:8;fill:none}
        #b{vector-effect:non-scaling-stroke;fill:blue;paint-order:stroke fill}
        </style><svg id="s" width="200" height="100">
          <rect id="a" x="5" y="5" width="10" height="10" transform="scale(4)" vector-effect="non-scaling-stroke"/>
          <rect id="b" x="30" y="10" width="10" height="20" transform="scale(3,2)"/>
          <path id="normal" d="M56 7V20" transform="scale(3)"/>
          <path id="dashes" d="M5 20H30" transform="scale(4)" vector-effect="non-scaling-stroke" stroke-dasharray="10 10"/>
          <path id="d2" d="M50 40H90" transform="scale(2 2.2)" vector-effect="non-scaling-stroke" stroke-dasharray="10 10" stroke-dashoffset="5"/>
        </svg>"##,
    );
    let checks = [
        (14, 40, WHITE, "s"),
        (17, 40, RED, "a"),
        (22, 40, RED, "a"),
        (26, 40, WHITE, "s"),
        (85, 40, WHITE, "s"),
        (87, 40, RED, "b"),
        (91, 40, BLUE, "b"),
        (105, 15, WHITE, "s"),
        (105, 17, RED, "b"),
        (105, 22, BLUE, "b"),
        (123, 40, RED, "b"),
        (126, 40, WHITE, "s"),
        (154, 40, WHITE, "s"),
        (158, 40, RED, "normal"),
        (24, 80, RED, "dashes"),
        (34, 80, WHITE, "s"),
        (44, 80, RED, "dashes"),
        (102, 88, RED, "d2"),
        (111, 88, WHITE, "s"),
        (120, 88, RED, "d2"),
    ]
    .map(|(x, y, color, name)| (x, y, color, dom.get_by_id(name).unwrap()));
    let (scene, frame) = render_page(dom);
    for (x, y, color, id) in checks {
        let p = CssPoint::new(x as f32, y as f32);
        assert_eq!(pixel(&frame, x, y), color, "pixel {p:?}");
        assert_eq!(
            scene.page_hit_at(p).map(|hit| hit.node),
            Some(id),
            "hit {p:?}"
        );
    }
}

#[test]
fn svg_non_scaling_sheared_instances_retain_their_own_vector_effect() {
    let dom = Dom::parse_document(
        r##"<!doctype html><style>
        body{margin:0;background:white}svg{display:block;cursor:crosshair}
        </style><svg id="s" width="200" height="100">
          <defs>
            <path id="edge" d="M10 10V40" stroke-width="8"
              vector-effect="non-scaling-stroke"/>
          </defs>
          <use id="first" href="#edge" stroke="red" transform="matrix(3 0 1 2 0 0)"/>
          <use id="second" href="#edge" stroke="blue" transform="matrix(-3 0 -1 2 200 0)"/>
        </svg>"##,
    );
    let root = dom.get_by_id("s").unwrap();
    let first = dom.get_by_id("first").unwrap();
    let second = dom.get_by_id("second").unwrap();
    let (scene, frame) = render_page(dom);
    for (center, owner, color) in [(50, first, RED), (150, second, BLUE)] {
        for dx in [-7, -3, 0, 3, 7] {
            let x = (center + dx) as usize;
            let p = CssPoint::new(x as f32, 40.);
            let painted = (-4..=4).contains(&dx);
            assert_eq!(
                pixel(&frame, x, 40),
                if painted { color } else { WHITE },
                "pixel {p:?}"
            );
            assert_eq!(
                scene.page_hit_at(p).map(|hit| hit.node),
                Some(if painted { owner } else { root }),
                "hit {p:?}"
            );
        }
    }
}

#[test]
fn inline_svg_hits_and_pixels_share_local_css_clip_paths() {
    let dom = Dom::parse_document(
        r##"<!doctype html><style>
        body{margin:0;background:white}svg{display:block;cursor:crosshair}
        rect{fill:red;stroke:red;stroke-width:20px}
        #fill{clip-path:inset(0) fill-box}
        #stroke{clip-path:inset(5px) stroke-box}
        g{clip-path:inset(10px 10px 10px 145px) view-box}
        #ring {clip-path:path(evenodd,"M0 0H40V40H0Z M10 10h20v20H10Z") fill-box}
        </style>
        <svg id="root" width="200" height="100">
          <rect id="fill" x="15" y="15" width="40" height="30"/>
          <rect id="stroke" x="80" y="15" width="40" height="30"/>
          <g><rect id="view" x="145" y="15" width="40" height="30"/></g>
          <rect id="ring" x="15" y="57" width="40" height="40" style="stroke:none"/>
        </svg>"##,
    );
    let root = dom.get_by_id("root").unwrap();
    let checks = [
        (9, 25, None),
        (19, 25, Some("fill")),
        (72, 25, None),
        (77, 25, Some("stroke")),
        (140, 25, None),
        (150, 25, Some("view")),
        (192, 25, None),
        (19, 63, Some("ring")),
        (34, 75, None),
    ];
    let expected =
        checks.map(|(x, y, id)| (x, y, id.map_or(root, |name| dom.get_by_id(name).unwrap())));
    let (scene, frame) = render_page(dom);
    for (x, y, id) in expected {
        let p = CssPoint::new(x as f32, y as f32);
        assert_eq!(
            pixel(&frame, x, y),
            if id == root { WHITE } else { RED },
            "pixels at {p:?}"
        );
        assert_eq!(
            scene.page_hit_at(p).map(|hit| hit.node),
            Some(id),
            "hits at {p:?}"
        );
    }
}

#[test]
fn clip_path_references_paths_shapes_and_boxes() {
    // CSS Masking 1 #ClipPathElement: children are OR'ed; objectBoundingBox
    // units scale with the border box. Invalid references clip nothing.
    let (scene, frame) = render(
        r##"<body style="margin:0;background:white">
        <svg width=0 height=0 style="position:absolute"><defs>
          <clipPath id=two clipPathUnits="objectBoundingBox">
            <rect width="0.25" height="1"/><rect x="0.75" width="0.25" height="1"/>
          </clipPath>
        </defs></svg>
        <div style="position:absolute;left:0;top:0;width:80px;height:40px;background:red;clip-path:url(#two)"></div>
        <div style="position:absolute;left:100px;top:0;width:40px;height:40px;background:red;clip-path:url(#nothing)"></div>
        <div style="position:absolute;left:150px;top:0;width:40px;height:40px;background:red;clip-path:path(evenodd,'M0 0H40V40H0Z M10 10H30V30H10Z')"></div>
        <div style="position:absolute;left:0;top:50px;width:80px;height:40px;background:red;clip-path:shape(from 0 0, line to 100% 0, line to 0 100%, close)"></div>
        <div style="position:absolute;left:100px;top:60px;width:40px;height:20px;margin:10px;background:red;border-radius:10px;clip-path:margin-box">
          <div style="width:60px;height:40px;margin:-10px;background:blue"></div></div>"##,
    );
    assert_eq!(pixel(&frame, 10, 20), RED);
    assert_eq!(pixel(&frame, 40, 20), WHITE);
    assert_eq!(pixel(&frame, 70, 20), RED);
    assert_eq!(pixel(&frame, 120, 20), RED, "invalid reference");
    assert_eq!(pixel(&frame, 155, 20), RED, "even-odd ring");
    assert_eq!(pixel(&frame, 170, 20), WHITE, "even-odd hole");
    assert_eq!(pixel(&frame, 10, 55), RED);
    assert_eq!(pixel(&frame, 70, 85), WHITE);
    // margin-box: the margin edge, not the border box, clips; descendants
    // overflowing into the margin stay visible.
    assert_eq!(pixel(&frame, 112, 72), BLUE);
    // Hit testing follows the clip geometry too.
    assert!(scene.page_hit_at(CssPoint::new(40., 20.)).is_none());
    assert!(
        scene
            .primitives
            .iter()
            .any(|command| matches!(command, DisplayCommand::PushClip(PaintShape::Geometry(_))))
    );
}

#[test]
fn mask_image_references_render_the_mask_element() {
    // CSS Masking 1 #the-mask-image `<mask-source>`: a luminance mask whose
    // white left half keeps the content; `mask-mode: alpha` overrides
    // mask-type so the opaque black half keeps it as well.
    let (_, frame) = render(
        r##"<body style="margin:0;background:white">
        <svg width=0 height=0 style="position:absolute"><mask id=half maskContentUnits="objectBoundingBox">
          <rect width="0.5" height="1" fill="white"/><rect x="0.5" width="0.5" height="1" fill="black"/>
        </mask></svg>
        <div style="position:absolute;left:0;top:0;width:80px;height:40px;background:red;mask-image:url(#half)"></div>
        <div style="position:absolute;left:100px;top:0;width:80px;height:40px;background:red;mask:url(#half) alpha"></div>
        <div style="position:absolute;left:0;top:50px;width:80px;height:40px;background:red;mask-image:url(#missing)"></div>"##,
    );
    assert_eq!(pixel(&frame, 20, 20), RED);
    assert_eq!(pixel(&frame, 60, 20), WHITE);
    assert_eq!(pixel(&frame, 120, 20), RED);
    assert_eq!(pixel(&frame, 160, 20), RED);
    // A reference to nothing is a transparent black mask layer.
    assert_eq!(pixel(&frame, 40, 70), WHITE);
}

#[test]
fn luminance_masks_honour_the_mask_color_interpolation() {
    // CSS Masking 1 #MaskValues step 1: a `mask` element computing
    // `color-interpolation: linearRGB` takes the luminance of linear-light
    // values (0.2126/0.7152/0.0722, Filter Effects 1 #feColorMatrixElement);
    // the initial sRGB uses the gamma-encoded values. 50% gray masks red
    // over white to G = 255 × (1 − 0.502) in sRGB, 255 × (1 − 0.216) linear.
    let (_, frame) = render(
        r##"<body style="margin:0;background:white">
        <svg width=0 height=0 style="position:absolute">
          <mask id=srgb><rect width="100%" height="100%" fill="#808080"/></mask>
          <mask id=linear style="color-interpolation:linearRGB"><rect width="100%" height="100%" fill="#808080"/></mask>
          <g color-interpolation="linearRGB"><mask id=inherited><rect width="100%" height="100%" fill="#808080"/></mask></g>
        </svg>
        <div style="position:absolute;left:0;top:0;width:40px;height:40px;background:red;mask-image:url(#srgb)"></div>
        <div style="position:absolute;left:50px;top:0;width:40px;height:40px;background:red;mask-image:url(#linear)"></div>
        <div style="position:absolute;left:100px;top:0;width:40px;height:40px;background:red;mask-image:url(#inherited)"></div>
        <div style="position:absolute;left:150px;top:0;width:40px;height:40px;background:red;mask:url(#linear) alpha"></div>"##,
    );
    let near = |actual: [u8; 4], green: u8| {
        actual[0] == 255 && actual[1].abs_diff(green) <= 2 && actual[2].abs_diff(green) <= 2
    };
    assert!(
        near(pixel(&frame, 20, 20), 127),
        "{:?}",
        pixel(&frame, 20, 20)
    );
    assert!(
        near(pixel(&frame, 70, 20), 200),
        "{:?}",
        pixel(&frame, 70, 20)
    );
    assert!(
        near(pixel(&frame, 120, 20), 200),
        "{:?}",
        pixel(&frame, 120, 20)
    );
    // An alpha mask ignores color: the opaque gray keeps the content.
    assert_eq!(pixel(&frame, 170, 20), RED);
}

const LIME: [u8; 4] = [0, 255, 0, 255];

#[test]
fn fe_image_draws_images_and_referenced_elements() {
    // Filter Effects 1 #feImageElement: an image is fitted into the
    // primitive subregion by preserveAspectRatio (initially xMidYMid meet);
    // a referenced element renders like `use`, in the user space of
    // primitiveUnits, translated by the feImage's x and y.
    let square = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='10' \
                  height='10'%3E%3Crect width='10' height='10' fill='blue'/%3E%3C/svg%3E";
    let (_, frame) = render(&format!(
        r##"<body style="margin:0;background:white">
        <svg width=0 height=0 style="position:absolute">
          <filter id=meet x=0 y=0 width=1 height=1><feImage href="{square}"/></filter>
          <filter id=fill x=0 y=0 width=1 height=1><feImage href="{square}" preserveAspectRatio="none"/></filter>
          <filter id=dot filterUnits="userSpaceOnUse" x=0 y=0 width=80 height=40><feImage href="#disc"/></filter>
          <filter id=moved filterUnits="userSpaceOnUse" x=0 y=0 width=80 height=40><feImage href="#disc" x="30"/></filter>
          <circle id=disc cx=20 cy=20 r=10 fill=lime />
        </svg>
        <div style="position:absolute;left:0;top:0;width:80px;height:40px;background:red;filter:url(#meet)"></div>
        <div style="position:absolute;left:100px;top:0;width:80px;height:40px;background:red;filter:url(#fill)"></div>
        <div style="position:absolute;left:0;top:50px;width:80px;height:40px;background:red;filter:url(#dot)"></div>
        <div style="position:absolute;left:100px;top:50px;width:80px;height:40px;background:red;filter:url(#moved)"></div>"##
    ));
    // Meet: a 40px square centered in the 80×40 subregion.
    assert_eq!(pixel(&frame, 10, 20), WHITE);
    assert_eq!(pixel(&frame, 40, 20), BLUE);
    assert_eq!(pixel(&frame, 70, 20), WHITE);
    // None: stretched over the subregion.
    assert_eq!(pixel(&frame, 104, 20), BLUE);
    assert_eq!(pixel(&frame, 176, 20), BLUE);
    // The referenced circle, at its own user coordinates, then moved by x.
    assert_eq!(pixel(&frame, 20, 70), LIME);
    assert_eq!(pixel(&frame, 60, 70), WHITE);
    assert_eq!(pixel(&frame, 120, 70), WHITE);
    assert_eq!(pixel(&frame, 150, 70), LIME);
}

#[test]
fn tainted_displacement_maps_pass_their_input_through() {
    // Filter Effects 1 #fedisplacemnentmap-restrictions: SourceGraphic and a
    // currentColor flood are tainted (#tainted-filter-primitives), so a
    // displacement map reading them is a pass through filter; an ordinary
    // flood displaces by scale × (R − ½) = 20px.
    let (_, frame) = render(
        r##"<body style="margin:0;background:white">
        <svg width=0 height=0 style="position:absolute" color-interpolation-filters="sRGB">
          <filter id=source x=0 y=0 width=1 height=1>
            <feDisplacementMap in="SourceGraphic" in2="SourceGraphic" scale="40" xChannelSelector="R" yChannelSelector="B"/>
          </filter>
          <filter id=current x=0 y=0 width=1 height=1 style="color:#ff8080">
            <feFlood flood-color="currentColor" result="map"/>
            <feDisplacementMap in="SourceGraphic" in2="map" scale="40" xChannelSelector="R" yChannelSelector="A"/>
          </filter>
          <filter id=plain x=0 y=0 width=1 height=1>
            <feFlood flood-color="#ff8080" flood-opacity="0.5" result="map"/>
            <feDisplacementMap in="SourceGraphic" in2="map" scale="40" xChannelSelector="R" yChannelSelector="A"/>
          </filter>
        </svg>
        <div style="position:absolute;left:0;top:0;width:80px;height:20px;background:red;filter:url(#source)"></div>
        <div style="position:absolute;left:0;top:30px;width:80px;height:20px;background:red;filter:url(#current)"></div>
        <div style="position:absolute;left:0;top:60px;width:80px;height:20px;background:red;filter:url(#plain)"></div>"##,
    );
    assert_eq!(pixel(&frame, 75, 10), RED);
    assert_eq!(pixel(&frame, 75, 40), RED);
    // Displaced: x samples x + 20, past the box's right edge.
    assert_eq!(pixel(&frame, 30, 70), RED);
    assert_eq!(pixel(&frame, 75, 70), WHITE);
}

#[test]
fn external_resource_documents_apply_once_loaded() {
    // Filter Effects 1 #FilterProperty and CSS Masking 1 #the-clip-path /
    // #the-mask-image: references into another document resolve once it
    // has loaded. Until then a filter list and a clip-path apply nothing
    // and a mask layer is transparent black; a network error is as if the
    // value were `none` (#origin-restrictions, #priv-sec).
    let defs = "https://cdn.test/svg-effect-tests-defs.svg";
    let failed = "https://cdn.test/svg-effect-tests-missing.svg";
    let html = format!(
        r##"<body style="margin:0;background:white">
        <div style="position:absolute;left:0;top:0;width:40px;height:40px;background:red;filter:url({defs}#recolor)"></div>
        <div style="position:absolute;left:50px;top:0;width:40px;height:40px;background:red;clip-path:url({defs}#corner)"></div>
        <div style="position:absolute;left:100px;top:0;width:40px;height:40px;background:red;mask-image:url({defs}#half)"></div>
        <div style="position:absolute;left:150px;top:0;width:40px;height:40px;background:red;filter:url({failed}#f) invert(1)"></div>"##
    );
    let (_, frame) = render(&html);
    assert_eq!(pixel(&frame, 20, 20), RED);
    assert_eq!(pixel(&frame, 85, 35), RED);
    assert_eq!(pixel(&frame, 110, 20), WHITE);
    assert_eq!(pixel(&frame, 170, 20), RED);
    let dom = Dom::parse_document(&html);
    let key = |url: &str| crate::dom::ExternalSvgKey {
        use_element: false,
        document: crate::dom::DOCUMENT,
        partition: String::from("https://example.test"),
        url: url.to_string(),
        restricted: false,
    };
    dom.svg_resources().record(
        &key(defs),
        crate::dom::ExternalSvgOutcome::of_response(Some((
            "image/svg+xml",
            br##"<svg xmlns="http://www.w3.org/2000/svg">
              <filter id="recolor" x="0" y="0" width="1" height="1">
                <feFlood flood-color="blue"/><feComposite in2="SourceGraphic" operator="in"/>
              </filter>
              <clipPath id="corner"><rect width="20" height="20"/></clipPath>
              <mask id="half" maskContentUnits="objectBoundingBox">
                <rect width="0.5" height="1" fill="white"/>
              </mask>
            </svg>"##,
        ))),
        Default::default(),
    );
    dom.svg_resources().record(
        &key(failed),
        crate::dom::ExternalSvgOutcome::of_response(None),
        Default::default(),
    );
    let (_, frame) = render_page(dom);
    assert_eq!(pixel(&frame, 20, 20), BLUE);
    assert_eq!(pixel(&frame, 55, 5), RED);
    assert_eq!(pixel(&frame, 85, 35), WHITE);
    assert_eq!(pixel(&frame, 110, 20), RED);
    assert_eq!(pixel(&frame, 130, 20), WHITE);
    // The failed document: the whole filter list is ignored.
    assert_eq!(pixel(&frame, 170, 20), RED);
}

#[test]
fn mask_images_and_cross_origin_fe_images_use_cors_requests() {
    // CSS Masking 1 #priv-sec: mask-image images are fetched with CORS
    // requests in Anonymous mode; Filter Effects 1 #feImageElement's
    // `crossorigin` makes its image a CORS request too.
    let dom = Dom::parse_document(
        r##"<body><svg width=0 height=0>
        <filter id=f><feImage href="https://cdn.test/fe.png" crossorigin="use-credentials"/></filter>
        </svg>
        <div style="width:10px;height:10px;mask-image:url(https://cdn.test/mask.png)"></div>
        <div style="width:10px;height:10px;background-image:url(https://cdn.test/bg.png)"></div>
        <div style="width:10px;height:10px;filter:url(#f)"></div>"##,
    );
    let base = Url::parse("https://example.test/page.html").unwrap();
    let layout = crate::layout2::lay_out_graphical(
        &dom,
        &base,
        crate::layout2::Viewport::new(SIZE.0, SIZE.1),
        &[],
        &HashMap::new(),
        &HashMap::new(),
    );
    let targets: Vec<_> = layout
        .paint
        .image_requests
        .iter()
        .map(|request| {
            crate::img::cors_image_target(&request.source)
                .map(|(url, credentials)| (url.to_string(), Some(credentials)))
                .unwrap_or_else(|| (request.source.clone(), None))
        })
        .collect();
    use crate::http::CredentialsMode;
    assert!(targets.contains(&(
        "https://cdn.test/mask.png".to_string(),
        Some(CredentialsMode::SameOrigin)
    )));
    assert!(targets.contains(&("https://cdn.test/bg.png".to_string(), None)));
    assert!(targets.contains(&(
        "https://cdn.test/fe.png".to_string(),
        Some(CredentialsMode::Include)
    )));
}

#[test]
fn effects_agree_between_cpu_and_hybrid() {
    // Backend selection must not change output: Hybrid draws the effect
    // pixels the CPU reference renderer computes.
    let (scene, cpu) = render(
        r##"<body style="margin:0;background:linear-gradient(90deg,#f06,#48f)">
        <svg width=0 height=0 style="position:absolute">
          <filter id=f><feTurbulence baseFrequency=".05" result=t/><feDisplacementMap in=SourceGraphic in2=t scale=10/></filter>
          <clipPath id=c><circle cx=30 cy=30 r=28/><rect x=40 width=40 height=40/></clipPath>
        </svg>
        <div style="position:absolute;left:10px;top:10px;width:60px;height:60px;background:#ff0;filter:url(#f)"></div>
        <div style="position:absolute;left:80px;top:10px;width:80px;height:60px;background:#0f0;clip-path:url(#c)"></div>
        <div style="position:absolute;left:40px;top:40px;width:120px;height:50px;border-radius:12px;backdrop-filter:blur(4px) invert(1)"></div>"##,
    );
    let Ok(mut hybrid) = futures::executor::block_on(
        crate::render::vello_hybrid::VelloHybridRenderer::new_headless(),
    ) else {
        eprintln!("Effect backend agreement not exercised: no Hybrid adapter");
        return;
    };
    let gpu = hybrid.render_rgba(&scene).unwrap();
    let difference = crate::render::headless::compare_rgba(&cpu, &gpu, 16).unwrap();
    assert!(difference.fraction_over_tolerance < 0.01, "{difference:?}");
}

#[test]
fn terminal_clips_by_the_bounds_of_a_referenced_clip_path() {
    // The terminal adapter clips to clip-path bounds; an SVG `clipPath`
    // resolves to its geometry's bounds there too. An empty clipPath hides
    // the box's text entirely.
    let dom = Dom::parse_document(
        r#"<body style="margin:0"><p>Visible article</p>
      <svg width=0 height=0><clipPath id=none></clipPath></svg>
      <div style="clip-path:url(#none)">Hidden text</div></body>"#,
    );
    let base = Url::parse("https://example.test/").unwrap();
    let out = crate::layout2::lay_out_document(
        &dom,
        &base,
        crate::layout2::TerminalViewport::new(40, 24, 8., 16.),
        &[],
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
    );
    let text: String = out
        .rows
        .iter()
        .flat_map(|row| &row.items)
        .map(|item| item.text.as_str())
        .collect();
    assert!(text.contains("Visible article"), "{text}");
    assert!(!text.contains("Hidden"), "{text}");
}
