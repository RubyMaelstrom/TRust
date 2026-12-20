//! Window-free HTML rendering for tests and developer snapshots.
//!
//! This deliberately uses the production DOM → layout2 → display list → Vello
//! CPU path. It is not a second painter and does not initialize winit.

use std::path::Path;

use url::Url;

use super::vello_cpu::{OwnedRgbaFrame, VelloCpuRenderer};
use super::{ImageStore, Scene};
use crate::core::{CssPoint, CssSize, PhysicalSize, ScaleFactor, ViewportMetrics};
use crate::layout2::{ControlMap, ImageSizes, Viewport};

/// Rasterize an existing authoritative display list with its inline resources.
/// No reparse/relayout and no network requests; useful for release diagnostics.
pub fn render_paint(page: &super::PagePaint, viewport: CssSize) -> Result<OwnedRgbaFrame, String> {
    render_paint_with_images(page, viewport, ImageStore::default(), 0.0)
}

/// [`render_paint`] with images the caller already decoded (keyed by request
/// handle); `data:` images missing from `store` are still decoded inline.
/// CSS animations are sampled `elapsed_seconds` into the document timeline.
pub fn render_paint_with_images(
    page: &super::PagePaint,
    viewport: CssSize,
    store: ImageStore,
    elapsed_seconds: f32,
) -> Result<OwnedRgbaFrame, String> {
    render_paint_with_picker(page, viewport, store, elapsed_seconds, None)
}

/// Include the same browser-owned input dialog as the desktop frontend.
pub fn render_paint_with_picker(
    page: &super::PagePaint,
    viewport: CssSize,
    store: ImageStore,
    elapsed_seconds: f32,
    picker: Option<&mut super::picker::Dialog>,
) -> Result<OwnedRgbaFrame, String> {
    render_interactive_paint(
        page,
        viewport,
        store,
        elapsed_seconds,
        picker,
        &Default::default(),
    )
}

/// Capture the visible viewport. A fixed layer stays at its own screen
/// position while the document and independent scrollports move below it.
/// CSSOM View #dom-window-scrolly, CSS Position 3 #fixed-pos.
pub fn render_interactive_paint(
    page: &super::PagePaint,
    viewport: CssSize,
    store: ImageStore,
    elapsed_seconds: f32,
    picker: Option<&mut super::picker::Dialog>,
    interaction: &crate::core::InteractionState,
) -> Result<OwnedRgbaFrame, String> {
    for request in page
        .image_requests
        .iter()
        .filter(|request| !store.contains(request.handle))
    {
        if let Some(bytes) = crate::img::decode_data_url(&request.source)
            && let Ok(image) = crate::img::decode_graphical(&bytes)
        {
            store.insert(request.handle, image);
        }
    }
    let mut scene = super::compose_chromeless(
        page,
        viewport,
        store,
        interaction.scroll,
        &interaction.nested_scroll,
        elapsed_seconds,
    );
    scene.append_browser_media_with_scroll_offsets(
        page,
        interaction.scroll,
        0.,
        &interaction.nested_scroll,
    );
    if let Some(picker) = picker {
        picker.paint(&mut scene);
    }
    VelloCpuRenderer::new().render_rgba(&scene)
}

/// Render a self-contained HTML fixture. `data:` images are decoded
/// synchronously between an intrinsic-discovery pass and the final layout.
pub fn render_html(html: &str, base: &Url, viewport: CssSize) -> Result<OwnedRgbaFrame, String> {
    VelloCpuRenderer::new().render_rgba(&scene_for_html(html, base, viewport))
}

/// The scene [`render_html`] rasterizes, for backend differential tests.
pub fn scene_for_html(html: &str, base: &Url, viewport: CssSize) -> Scene {
    let dom = crate::dom::Dom::parse_document(html);
    let (forms, controls) = crate::http::extract_forms_arena(&dom, base, None);
    let mut sizes = ImageSizes::new();
    let store = ImageStore::default();
    let discovery = crate::layout2::lay_out_graphical(
        &dom,
        base,
        Viewport::new(viewport.width, viewport.height),
        &forms,
        &controls,
        &sizes,
    );
    for request in &discovery.paint.image_requests {
        if let Some(bytes) = crate::img::decode_data_url(&request.source)
            && let Ok(image) = crate::img::decode_graphical(&bytes)
        {
            sizes.insert(request.source.clone(), (image.width, image.height));
            store.insert(request.handle, image);
        }
    }
    scene_for_dom(&dom, base, viewport, &forms, &controls, &sizes, store)
}

/// Render an already-parsed DOM with caller-provided immutable image
/// resources. This is useful for deterministic fixtures whose pixels are
/// generated in the test rather than fetched from a network.
pub fn render_dom_with_resources(
    dom: &crate::dom::Dom,
    base: &Url,
    viewport: CssSize,
    forms: &[crate::doc::Form],
    controls: &ControlMap,
    sizes: &ImageSizes,
    image_store: ImageStore,
) -> Result<OwnedRgbaFrame, String> {
    let scene = scene_for_dom(dom, base, viewport, forms, controls, sizes, image_store);
    VelloCpuRenderer::new().render_rgba(&scene)
}

/// Build the production renderer-neutral scene without rasterizing it. This
/// is the common input for backend differential tests and local benchmarks.
pub fn scene_for_dom(
    dom: &crate::dom::Dom,
    base: &Url,
    viewport: CssSize,
    forms: &[crate::doc::Form],
    controls: &ControlMap,
    sizes: &ImageSizes,
    image_store: ImageStore,
) -> Scene {
    let physical = PhysicalSize::new(
        viewport.width.ceil().max(1.0) as u32,
        viewport.height.ceil().max(1.0) as u32,
    );
    let metrics = ViewportMetrics::from_physical(physical, ScaleFactor::default());
    let layout = crate::layout2::lay_out_graphical(
        dom,
        base,
        Viewport::new(viewport.width, viewport.height),
        forms,
        controls,
        sizes,
    );
    let mut scene = Scene {
        viewport: metrics,
        primitives: Vec::new(),
        controls: Vec::new(),
        content_viewport: super::CssRect::new(0.0, 0.0, viewport.width, viewport.height),
        image_store,
        canvas_images: Default::default(),
        page_scroll_containers: Vec::new(),
        page_size: CssSize::default(),
    };
    scene.append_page(&layout.paint, CssPoint::default());
    scene.append_browser_media(&layout.paint, CssPoint::default(), 0.);
    scene
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PixelDifference {
    pub mean_absolute_channel_error: f64,
    pub maximum_channel_error: u8,
    pub fraction_over_tolerance: f64,
}

/// Compare straight-alpha RGBA frames. A channel tolerance keeps expected
/// edge-coverage and glyph-rasterization differences separate from semantic
/// paint failures (wrong color, clip, transform, or missing content).
pub fn compare_rgba(
    reference: &OwnedRgbaFrame,
    candidate: &OwnedRgbaFrame,
    tolerance: u8,
) -> Result<PixelDifference, String> {
    if reference.size != candidate.size || reference.pixels.len() != candidate.pixels.len() {
        return Err(format!(
            "frame dimensions differ: CPU={:?}/{} Hybrid={:?}/{}",
            reference.size,
            reference.pixels.len(),
            candidate.size,
            candidate.pixels.len()
        ));
    }
    if reference.pixels.is_empty() {
        return Ok(PixelDifference::default());
    }
    let mut total = 0_u64;
    let mut maximum = 0_u8;
    let mut over = 0_usize;
    for (&left, &right) in reference.pixels.iter().zip(&candidate.pixels) {
        let difference = left.abs_diff(right);
        total += u64::from(difference);
        maximum = maximum.max(difference);
        over += usize::from(difference > tolerance);
    }
    Ok(PixelDifference {
        mean_absolute_channel_error: total as f64 / reference.pixels.len() as f64,
        maximum_channel_error: maximum,
        fraction_over_tolerance: over as f64 / reference.pixels.len() as f64,
    })
}

/// Save a headless frame as PNG. Image encoding is tooling-only; the HTML
/// painter and its on-screen presentation remain Vello CPU based.
pub fn write_png(frame: &OwnedRgbaFrame, path: impl AsRef<Path>) -> Result<(), String> {
    image::save_buffer_with_format(
        path,
        &frame.pixels,
        frame.size.width,
        frame.size.height,
        image::ColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::{
        CssRect, DisplayCommand, ImageFit, ImageHandle, ImageResource, ImageSampling, PaintBrush,
        PaintColor, PaintShape, raster_damage,
    };

    const FIXTURE: &str = r#"
      <style>
        body { margin:0; color:#123456; background:#fafafa }
        .box { width:90px; height:45px; background:linear-gradient(to right, red, blue);
               border:4px dashed rebeccapurple; border-radius:12px; opacity:.8;
               transform:translateX(5px) rotate(2deg); overflow:hidden }
        .over { position:absolute; left:40px; top:20px; width:50px; height:50px;
                z-index:2; background:rgb(0 200 0 / 60%) }
        .fixed { position:fixed; right:0; top:0; background:#ff0 }
        .flex { display:flex } .grid { display:grid; grid-template-columns:1fr 1fr }
        table { border:1px solid black }
      </style>
      <div class=box>proportional text</div><div class=over></div>
      <div class=flex><b>flex</b><i>item</i></div>
      <div class=grid><span>grid</span><span>item</span></div>
      <table><tr><td>cell</td></tr></table><div class=fixed>fixed</div>
    "#;

    #[test]
    fn background_and_mix_blend_modes_composite_like_browsers() {
        // CSS Compositing 1: background layers blend with the layers and
        // color beneath them in an isolated group; a non-normal
        // mix-blend-mode forms a stacking context that blends with its
        // backdrop, and isolation:isolate stops that backdrop at the parent.
        // Expected pixels were measured in LibreWolf 153.
        let base = Url::parse("https://example.test/").unwrap();
        let dom = crate::dom::Dom::parse_document(
            r#"<!doctype html><style>body{margin:0;background:#fff}div{width:20px;height:10px}</style>
            <div style="background:#00f linear-gradient(#f00,#f00);background-blend-mode:multiply"></div>
            <div style="background:linear-gradient(#f00,#f00);background-blend-mode:multiply"></div>
            <div style="background:#808080;mix-blend-mode:screen"></div>
            <div style="background:#ff0;height:auto;isolation:isolate"><div style="background:#808080;mix-blend-mode:multiply"></div></div>
            <div style="background:#ff0;height:auto"><div style="background:#808080;mix-blend-mode:difference"></div></div>"#,
        );
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &base,
            crate::layout2::Viewport::new(20., 50.),
            &[],
            &Default::default(),
            &Default::default(),
        );
        let frame = render_paint_with_images(
            &layout.paint,
            CssSize::new(20., 50.),
            ImageStore::default(),
            0.,
        )
        .unwrap();
        let pixel = |y: usize| frame.pixels[(y * 20 + 10) * 4..(y * 20 + 10) * 4 + 3].to_vec();
        assert_eq!(pixel(5), [0, 0, 0]);
        assert_eq!(pixel(15), [255, 0, 0]);
        assert_eq!(pixel(25), [255, 255, 255]);
        assert_eq!(pixel(35), [128, 128, 0]);
        let difference = pixel(45);
        assert!(
            difference
                .iter()
                .all(|channel| (126..=129).contains(channel)),
            "{difference:?}"
        );
    }

    #[test]
    fn css_opacity_animations_fade_on_the_document_timeline() {
        // CSS Animations 1: the mixed-case keyframes name matches exactly,
        // and the fade-out overlay is opaque at first, half faded midway and
        // gone once its forwards fill holds the last keyframe.
        let base = Url::parse("https://example.test/").unwrap();
        let dom = crate::dom::Dom::parse_document(
            r#"<!doctype html><style>body{margin:0;background:#f00}
            #o{position:fixed;top:0;left:0;width:100%;height:100%;background:#fff;
               animation:fadeOut 1s linear forwards}
            @keyframes fadeOut{from{opacity:1}to{opacity:0}}</style><div id=o></div>"#,
        );
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &base,
            crate::layout2::Viewport::new(20., 20.),
            &[],
            &Default::default(),
            &Default::default(),
        );
        let at = |seconds| {
            let frame = render_paint_with_images(
                &layout.paint,
                CssSize::new(20., 20.),
                ImageStore::default(),
                seconds,
            )
            .unwrap();
            frame.pixels[(10 * 20 + 10) * 4..(10 * 20 + 10) * 4 + 3].to_vec()
        };
        assert_eq!(at(0.0), [255, 255, 255]);
        let midway = at(0.5);
        assert!((100..160).contains(&midway[1]), "{midway:?}");
        assert_eq!(at(2.0), [255, 0, 0]);
    }

    #[test]
    fn transformed_generated_image_keeps_ancestor_clip_in_parent_coordinates() {
        let base = Url::parse("https://example.test/").unwrap();
        let mut dom = crate::dom::Dom::parse_document(
            r#"<!doctype html><style>
            body{margin:0;background:white}
            #icon{position:absolute;left:40px;top:40px;width:20px;height:20px;overflow:hidden}
            #icon::after{content:url(sprite.png);display:inline-block;position:relative;
                transform:scale(.5);transform-origin:-80px 0}
        </style><span id=icon></span>"#,
        );
        dom.set_doc_url(Some(base.clone()));
        let source = "https://example.test/sprite.png";
        let sizes = [(source.to_string(), (160, 40))].into_iter().collect();
        let store = ImageStore::default();
        let mut pixels = vec![0; 160 * 40 * 4];
        for row in pixels.as_chunks_mut::<{ 160 * 4 }>().0 {
            for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                pixel.copy_from_slice(if (80..120).contains(&x) {
                    &[240, 20, 40, 255]
                } else {
                    &[0, 180, 60, 255]
                });
            }
        }
        store.insert(
            super::super::ImageHandle::for_source(source),
            super::super::ImageResource {
                svg_source: None,
                width: 160,
                height: 40,
                rgba: std::sync::Arc::from(pixels),
                has_alpha: false,
            },
        );
        let frame = render_dom_with_resources(
            &dom,
            &base,
            CssSize::new(100., 100.),
            &[],
            &Default::default(),
            &sizes,
            store,
        )
        .unwrap();
        let pixel = |x: usize, y: usize| &frame.pixels[(y * 100 + x) * 4..(y * 100 + x + 1) * 4];
        assert_eq!(pixel(50, 50), &[240, 20, 40, 255]);
        assert_eq!(pixel(39, 50), &[255, 255, 255, 255]);
        assert_eq!(pixel(60, 50), &[255, 255, 255, 255]);
        assert_eq!(pixel(50, 60), &[255, 255, 255, 255]);
    }

    #[test]
    fn css_color_filters_preserve_groups_alpha_and_operation_order_on_both_backends() {
        let html = r#"<!doctype html><style>
            body{margin:0;background:white} .tile{position:absolute;top:0;width:32px;height:32px;background:rgb(200,100,50)}
            #group{left:0;filter:brightness(.5)} #group span{position:absolute;left:8px;top:8px;width:16px;height:16px;background:rgba(0,0,255,.5)}
            #alpha{left:40px;filter:brightness(.5);background:rgba(200,0,0,.5)}
            #chain{left:80px;filter:brightness(2) brightness(.5)}
            #reverse{left:120px;filter:brightness(.5) brightness(2)}
            #invert{left:160px;filter:invert(.5)}
            #opacity{left:200px;filter:opacity(.5);opacity:.5}
        </style><div class=tile id=group><span></span></div><div class=tile id=alpha></div><div class=tile id=chain></div><div class=tile id=reverse></div><div class=tile id=invert></div><div class=tile id=opacity></div>"#;
        let base = Url::parse("https://example.test/").unwrap();
        let dom = crate::dom::Dom::parse_document(html);
        let scene = scene_for_dom(
            &dom,
            &base,
            CssSize::new(240., 48.),
            &[],
            &Default::default(),
            &ImageSizes::new(),
            ImageStore::default(),
        );
        let cpu = VelloCpuRenderer::new().render_rgba(&scene).unwrap();
        let check = |frame: &OwnedRgbaFrame| {
            for (x, y, expected) in [
                (4, 4, [100, 50, 25, 255]),
                (12, 12, [50, 25, 76, 255]),
                (44, 4, [177, 127, 127, 255]),
                (84, 4, [128, 100, 50, 255]),
                (124, 4, [200, 100, 50, 255]),
                (164, 4, [128, 128, 128, 255]),
                (204, 4, [241, 216, 204, 255]),
                (236, 4, [255, 255, 255, 255]),
            ] {
                let actual = &frame.pixels[(y * 240 + x) * 4..(y * 240 + x + 1) * 4];
                assert!(
                    actual.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 2),
                    "pixel ({x},{y}): {actual:?}, expected {expected:?}"
                );
            }
        };
        check(&cpu);
        if let Ok(mut hybrid) = futures::executor::block_on(
            crate::render::vello_hybrid::VelloHybridRenderer::new_headless(),
        ) {
            let gpu = hybrid.render_rgba(&scene).unwrap();
            check(&gpu);
            let difference = compare_rgba(&cpu, &gpu, 2).unwrap();
            assert!(difference.fraction_over_tolerance < 0.01, "{difference:?}");
        }
    }

    #[test]
    fn css_cross_channel_color_filters_match_on_both_backends() {
        // Filter Effects 1 #sepiaEquivalent and #grayscaleEquivalent (local
        // csswg-drafts 81c27f68): every color row mixes all three channels, so
        // these exercise the off-diagonal matrix entries that brightness,
        // invert and opacity leave at zero. The GPU pass must read the same
        // row-major 4-by-5 matrix as the CPU reference.
        let html = r#"<!doctype html><style>
            body{margin:0;background:white} .tile{position:absolute;top:0;width:32px;height:32px;background:rgb(200,100,50)}
            #sepia{left:0;filter:sepia(1)}
            #gray{left:40px;filter:grayscale(1)}
            #hue{left:80px;filter:hue-rotate(90deg)}
            #sat{left:120px;filter:saturate(.3)}
            #mixed{left:160px;filter:sepia(.5) hue-rotate(200deg);background:rgba(40,160,220,.6)}
        </style><div class=tile id=sepia></div><div class=tile id=gray></div><div class=tile id=hue></div><div class=tile id=sat></div><div class=tile id=mixed></div>"#;
        let base = Url::parse("https://example.test/").unwrap();
        let dom = crate::dom::Dom::parse_document(html);
        let scene = scene_for_dom(
            &dom,
            &base,
            CssSize::new(200., 40.),
            &[],
            &Default::default(),
            &ImageSizes::new(),
            ImageStore::default(),
        );
        let cpu = VelloCpuRenderer::new().render_rgba(&scene).unwrap();
        let pixel = |frame: &OwnedRgbaFrame, x: usize, y: usize| {
            frame.pixels[(y * 200 + x) * 4..(y * 200 + x + 1) * 4].to_vec()
        };
        for (x, expected) in [(4, [165, 147, 114, 255]), (44, [118, 118, 118, 255])] {
            let actual = pixel(&cpu, x, 4);
            assert!(
                actual.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 2),
                "CPU pixel ({x},4): {actual:?}, expected {expected:?}"
            );
        }
        let Ok(mut hybrid) = futures::executor::block_on(
            crate::render::vello_hybrid::VelloHybridRenderer::new_headless(),
        ) else {
            eprintln!("Cross-channel GPU color matrix not exercised: no Hybrid adapter");
            return;
        };
        let gpu = hybrid.render_rgba(&scene).unwrap();
        for x in [4, 44, 84, 124, 164] {
            let (cpu, gpu) = (pixel(&cpu, x, 4), pixel(&gpu, x, 4));
            assert!(
                cpu.iter().zip(&gpu).all(|(a, b)| a.abs_diff(*b) <= 2),
                "pixel ({x},4): CPU {cpu:?}, GPU {gpu:?}"
            );
        }
        let difference = compare_rgba(&cpu, &gpu, 2).unwrap();
        assert!(difference.fraction_over_tolerance < 0.01, "{difference:?}");
    }

    #[test]
    fn css_drop_shadow_and_blur_filters_paint_on_both_backends() {
        // Filter Effects 1 #FilterFunction: drop-shadow() paints the
        // offset alpha in its color under the element, blur() spreads it.
        let html = r#"<!doctype html><style>
            body{margin:0;background:white} .tile{position:absolute;top:4px;width:20px;height:20px;background:blue}
            #shadow{left:4px;filter:drop-shadow(10px 10px 0 red)}
            #chain{left:64px;filter:drop-shadow(10px 0 0 lime) drop-shadow(0 10px 0 red)}
            #blur{left:124px;filter:blur(4px)}
        </style><div class=tile id=shadow></div><div class=tile id=chain></div><div class=tile id=blur></div>"#;
        let base = Url::parse("https://example.test/").unwrap();
        let dom = crate::dom::Dom::parse_document(html);
        let scene = scene_for_dom(
            &dom,
            &base,
            CssSize::new(180., 48.),
            &[],
            &Default::default(),
            &ImageSizes::new(),
            ImageStore::default(),
        );
        let check = |frame: &OwnedRgbaFrame| {
            let at = |x: usize, y: usize| frame.pixels[(y * 180 + x) * 4..][..3].to_vec();
            assert_eq!(at(8, 8), [0, 0, 255], "the element over its shadow");
            assert_eq!(at(28, 28), [255, 0, 0], "the shadow");
            assert_eq!(at(28, 8), [255, 255, 255]);
            assert_eq!(at(88, 8), [0, 255, 0], "the first shadow");
            assert_eq!(at(88, 28), [255, 0, 0], "the second shadows the first");
            assert_eq!(at(68, 28), [255, 0, 0]);
            let edge = at(124, 14);
            assert!(edge[0] > 60 && edge[0] < 220, "a blurred edge: {edge:?}");
        };
        check(&VelloCpuRenderer::new().render_rgba(&scene).unwrap());
        if let Ok(mut hybrid) = futures::executor::block_on(
            crate::render::vello_hybrid::VelloHybridRenderer::new_headless(),
        ) {
            check(&hybrid.render_rgba(&scene).unwrap());
        }
    }

    /// CSS Compositing 2 #porterduffcompositingoperators_plus_lighter: the
    /// element's colors are added to the backdrop, clamped.
    #[test]
    fn plus_lighter_adds_to_the_backdrop_on_both_backends() {
        let html = r#"<!doctype html><style>
            body{margin:0;background:black}
            div{position:absolute;top:0;width:40px;height:20px}
            #a{left:0;background:rgb(100,0,0)} #b{left:20px;background:rgb(0,100,200);mix-blend-mode:plus-lighter}
            #c{left:100px;background:rgb(200,0,0)} #d{left:120px;background:rgb(100,0,0);mix-blend-mode:plus-lighter}
        </style><div id=a></div><div id=b></div><div id=c></div><div id=d></div>"#;
        let base = Url::parse("https://example.test/").unwrap();
        let dom = crate::dom::Dom::parse_document(html);
        let scene = scene_for_dom(
            &dom,
            &base,
            CssSize::new(180., 20.),
            &[],
            &Default::default(),
            &ImageSizes::new(),
            ImageStore::default(),
        );
        let check = |frame: &OwnedRgbaFrame| {
            let at = |x: usize| frame.pixels[(10 * 180 + x) * 4..][..3].to_vec();
            let near = |actual: Vec<u8>, expected: [u8; 3]| {
                actual.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 2)
            };
            assert!(near(at(30), [100, 100, 200]), "sum: {:?}", at(30));
            assert!(near(at(50), [0, 100, 200]), "over black: {:?}", at(50));
            assert!(near(at(130), [255, 0, 0]), "clamped: {:?}", at(130));
        };
        check(&VelloCpuRenderer::new().render_rgba(&scene).unwrap());
        if let Ok(mut hybrid) = futures::executor::block_on(
            crate::render::vello_hybrid::VelloHybridRenderer::new_headless(),
        ) {
            check(&hybrid.render_rgba(&scene).unwrap());
        }
    }

    #[test]
    fn box_shadows_with_unequal_radii_are_blurred_on_both_backends() {
        // CSS Backgrounds 3 #shadow-blur: every shadow shape takes the
        // Gaussian blur, including top-only and elliptical corner radii.
        let html = r#"<!doctype html><style>
            body{margin:0;background:white}
            .card{position:absolute;top:20px;width:40px;height:40px;background:white}
            #outer{left:20px;border-radius:12px 12px 0 0;box-shadow:0 0 16px black}
            #inset{left:100px;border-radius:50% / 30%;box-shadow:inset 0 0 16px black}
            #sharp{left:180px;border-radius:12px 12px 0 0;box-shadow:0 0 0 4px black}
        </style><div class=card id=outer></div><div class=card id=inset></div>
        <div class=card id=sharp></div>"#;
        let base = Url::parse("https://example.test/").unwrap();
        let dom = crate::dom::Dom::parse_document(html);
        let scene = scene_for_dom(
            &dom,
            &base,
            CssSize::new(240., 80.),
            &[],
            &Default::default(),
            &ImageSizes::new(),
            ImageStore::default(),
        );
        let check = |frame: &OwnedRgbaFrame| {
            let at = |x: usize, y: usize| frame.pixels[(y * 240 + x) * 4..][..3].to_vec();
            // Outside the box the shadow fades with distance, rather than
            // ending in a hard edge at its unblurred extent.
            let (near, far) = (at(18, 40)[0], at(10, 40)[0]);
            assert!(near < far && near < 200 && far > 60, "outer: {near} {far}");
            // Beside the box's straight left side the blur is a Gaussian
            // with σ = 8px: coverage ½·erfc(d / (σ√2)) at distance d, times
            // erf(20 / (σ√2)) for the 40px side's finite height.
            let erf = |x: f32| {
                // Abramowitz & Stegun 7.1.26.
                let t = 1.0 / (1.0 + 0.327_591_1 * x.abs());
                let poly = t
                    * (0.254_829_6
                        + t * (-0.284_496_7
                            + t * (1.421_413_7 + t * (-1.453_152 + t * 1.061_405_4))));
                (1.0 - poly * (-x * x).exp()).copysign(x)
            };
            let side = erf(20.0 / (8.0 * 2f32.sqrt()));
            for x in [4usize, 10, 14, 19] {
                let d = 20.0 - x as f32 - 0.5;
                let coverage = 0.5 * (1.0 - erf(d / (8.0 * 2f32.sqrt()))) * side;
                let expected = 255.0 * (1.0 - coverage);
                let actual = f32::from(at(x, 40)[0]);
                assert!(
                    (actual - expected).abs() <= 6.0,
                    "{x}: {actual} vs {expected}"
                );
            }
            // An inset shadow darkens toward the padding edge.
            let (edge, middle) = (at(101, 40)[0], at(120, 40)[0]);
            assert!(edge < middle && middle > 200, "inset: {edge} {middle}");
            // An unblurred spread stays a hard edge.
            assert_eq!(at(177, 40), [0, 0, 0]);
            assert_eq!(at(175, 40), [255, 255, 255]);
        };
        check(&VelloCpuRenderer::new().render_rgba(&scene).unwrap());
        if let Ok(mut hybrid) = futures::executor::block_on(
            crate::render::vello_hybrid::VelloHybridRenderer::new_headless(),
        ) {
            check(&hybrid.render_rgba(&scene).unwrap());
        }
    }

    #[test]
    fn blurred_content_stays_inside_rounded_overflow_clips_on_both_backends() {
        // CSS Filter Effects 1 §4 and CSS Overflow 3: an element's filter
        // output, including blur that spreads past its content, is clipped
        // by an ancestor's rounded overflow clip. YouTube's buttons wash a
        // blurred light inside such a clip; Chromium shows nothing outside.
        let html = r#"<!doctype html><style>
            body{margin:0;background:black}
            .btn{position:absolute;left:20px;top:20px;width:80px;height:40px;border-radius:20px}
            .light{position:absolute;inset:0;border-radius:inherit;overflow:hidden}
            .wash{position:absolute;inset:0;background:white;filter:blur(8px)}
        </style><div class=btn><div class=light><div class=wash></div></div></div>"#;
        let base = Url::parse("https://example.test/").unwrap();
        let dom = crate::dom::Dom::parse_document(html);
        let scene = scene_for_dom(
            &dom,
            &base,
            CssSize::new(120., 80.),
            &[],
            &Default::default(),
            &ImageSizes::new(),
            ImageStore::default(),
        );
        let check = |frame: &OwnedRgbaFrame| {
            let at = |x: usize, y: usize| frame.pixels[(y * 120 + x) * 4..][..3].to_vec();
            assert!(at(60, 40)[0] > 150, "the wash inside: {:?}", at(60, 40));
            assert_eq!(at(14, 40), [0, 0, 0], "no glow left of the clip");
            assert_eq!(at(60, 14), [0, 0, 0], "no glow above the clip");
            assert_eq!(at(22, 22), [0, 0, 0], "the rounded corner clips the blur");
        };
        check(&VelloCpuRenderer::new().render_rgba(&scene).unwrap());
        if let Ok(mut hybrid) = futures::executor::block_on(
            crate::render::vello_hybrid::VelloHybridRenderer::new_headless(),
        ) {
            check(&hybrid.render_rgba(&scene).unwrap());
        }
    }

    #[test]
    fn legacy_html_colors_reach_desktop_pixels_without_a_stylesheet() {
        // HTML #the-page / #phrasing-content-3: these hints must reach the
        // same cascade and canvas painting path as authored CSS.
        let html = r##"<!DOCTYPE HTML PUBLIC "-//W3C//DTD HTML 2.0//EN">
            <body bgcolor="#2d2d2d" text="#ffffff" link="#ff69b4">
              <font color="#4a90d9" size=7>News</font>
              <p>Readable text</p><a href=/news>Headlines</a>
            </body>"##;
        let base = Url::parse("https://example.test/").unwrap();
        let frame = render_html(html, &base, CssSize::new(320., 240.)).unwrap();
        let pixels = frame.pixels.as_chunks::<4>().0;
        assert_eq!(pixels[320 * 230 + 310], [45, 45, 45, 255]);
        for color in [
            [74, 144, 217, 255],
            [255, 255, 255, 255],
            [255, 105, 180, 255],
        ] {
            assert!(pixels.contains(&color), "missing authored color {color:?}");
        }
    }

    #[test]
    fn css_color4_queries_paint_dark_theme_pixels() {
        // CSS Conditional 3 #support-definition, nested inside a media rule
        // and assigning custom properties as modern compiled stylesheets do.
        let html = r#"
            <style>
                :root { --surface: #fff; --ink: #000 }
                @media (prefers-color-scheme: dark) {
                    :root { --surface: #00ff00; --ink: #f00 }
                    @supports (color: color(display-p3 0 0 0)) {
                        :root { --surface: color(display-p3 .067 .067 .063) }
                    }
                    @supports (color: lab(0% 0 0)) {
                        :root { --ink: lab(100% 0 0) }
                    }
                    @supports (color: color(unknown-space 0 0 0)) {
                        :root { --surface: white }
                    }
                }
                body { margin: 0; background-color: var(--surface); color: var(--ink) }
                p { margin: 0; font-size: 32px }
            </style>
            <p>Readable text</p>
        "#;
        let base = Url::parse("https://example.test/").unwrap();
        let frame = render_html(html, &base, CssSize::new(240.0, 100.0)).unwrap();
        let pixels = frame.pixels.as_chunks::<4>().0;
        assert_eq!(pixels[240 * 90 + 230], [17, 17, 16, 255]);
        assert!(
            pixels.contains(&[255, 255, 255, 255]),
            "white glyphs must paint over the dark canvas"
        );
    }

    #[test]
    fn blurred_text_shadows_glow_beyond_the_glyphs_even_at_the_viewport_edge() {
        // CSS Text Decoration 4 §4: a blurred shadow (σ = radius / 2) spreads
        // ink beyond the glyph outline; a zero-offset unblurred one cannot.
        let base = Url::parse("https://example.test/").unwrap();
        let red = |shadow: &str, x: usize, y: usize| {
            let html = format!(
                "<body style='margin:0;background:#000'><p style='margin:0 0 0 6px;\
                 font:40px serif;line-height:60px;color:#fff;text-shadow:{shadow}'>W</p>"
            );
            let frame = render_html(&html, &base, CssSize::new(200.0, 100.0)).unwrap();
            let pixel = frame.pixels.as_chunks::<4>().0[y * 200 + x];
            (pixel[0], pixel[1])
        };
        for (x, y) in [(1, 30), (25, 6)] {
            let (r, g) = red("0 0 20px red", x, y);
            assert!(r > 8 && g == 0, "glow at ({x},{y}): {r},{g}");
            assert_eq!(red("0 0 0 red", x, y), (0, 0), "no blur at ({x},{y})");
        }
    }

    #[test]
    fn fixture_builds_semantic_display_list_and_headless_pixels() {
        let base = Url::parse("https://example.test/").unwrap();
        let dom = crate::dom::Dom::parse_document(FIXTURE);
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &base,
            Viewport::new(240.0, 180.0),
            &forms,
            &controls,
            &ImageSizes::new(),
        );
        // The padding-box gradient tile repeats into the dashed border area,
        // clipped to the rounded border box.
        assert!(layout.paint.primitives.iter().any(|command| matches!(
            command,
            DisplayCommand::PushClip(PaintShape::RoundedRect { .. })
        )));
        assert!(layout.paint.primitives.iter().any(|command| matches!(
            command,
            DisplayCommand::Fill {
                brush: PaintBrush::LinearGradient { .. },
                ..
            }
        )));
        assert!(layout.paint.primitives.iter().any(
            |command| matches!(command, DisplayCommand::PushLayer(layer) if layer.opacity == 0.8)
        ));
        assert!(
            layout
                .paint
                .primitives
                .iter()
                .any(|command| matches!(command, DisplayCommand::PushTransform(_)))
        );
        assert!(!layout.paint.fixed_primitives.is_empty());

        let frame = render_html(FIXTURE, &base, CssSize::new(240.0, 180.0)).unwrap();
        assert_eq!(frame.pixels.len(), 240 * 180 * 4);
        let distinct: std::collections::HashSet<_> = frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| pixel.to_vec())
            .collect();
        assert!(
            distinct.len() > 8,
            "fixture should rasterize varied page paint"
        );
    }

    #[test]
    fn custom_web_font_fallback_rasterizes_ascii_digits() {
        let base = Url::parse("https://example.test/").unwrap();
        let frame = render_html(
            "<style>body{margin:0;background:#111;color:#eee;font:700 32px faustina,faustina-fallback}</style><div>0123456789 $1.4 8/11/2026</div><div style='font:600 12px exo\\ 2,exo\\ 2-fallback'>BETH MOLE 2.5 8/11/2026 44</div>",
            &base,
            CssSize::new(600.0, 80.0),
        )
        .unwrap();
        let non_background = frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[0] > 40 || pixel[1] > 40 || pixel[2] > 40)
            .count();
        assert!(
            non_background > 1000,
            "ASCII digits disappeared from a custom-family fallback"
        );
    }

    #[test]
    fn one_axis_overflow_clip_stays_finite_and_rasterizes() {
        // CSS Overflow L3 allows overflow-x:hidden with the y axis left
        // unbounded. The display-list boundary must materialize that axis as
        // a finite document extent: sending ±∞ to a backend clip path makes
        // an otherwise valid page disappear.
        let base = Url::parse("https://example.test/").unwrap();
        let html = r#"
            <style>html,body { margin:0; background:#101010 }</style>
            <div style="width:120px;height:64px;overflow-x:hidden;background:#24364a">
              <div style="height:180px;background:#5a2d72;color:white">visible</div>
            </div>
        "#;
        let dom = crate::dom::Dom::parse_document(html);
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &base,
            Viewport::new(240.0, 180.0),
            &forms,
            &controls,
            &ImageSizes::new(),
        );
        for command in layout
            .paint
            .primitives
            .iter()
            .chain(layout.paint.fixed_primitives.iter())
        {
            if let DisplayCommand::PushClip(PaintShape::Rect(rect)) = command {
                assert!(
                    rect.x.is_finite()
                        && rect.y.is_finite()
                        && rect.width.is_finite()
                        && rect.height.is_finite(),
                    "CSS clip reached the display list with non-finite geometry: {rect:?}"
                );
            }
        }
        let frame = render_html(html, &base, CssSize::new(240.0, 180.0)).unwrap();
        assert!(
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .contains(&[90, 45, 114, 255]),
            "the visible child background was lost during rasterization"
        );
    }

    #[test]
    fn transformed_descendant_remains_inside_ancestor_overflow_clip() {
        // CSS Overflow 3 §3.1 + CSS Transforms 1 §2: a transformed
        // element is painted as a layer in its parent stacking context, where
        // the parent's overflow clip must still clip that layer. Applying the
        // absolute ancestor clip inside the child transform rotates the clip
        // a second time and lets carousel artwork escape its container.
        let base = Url::parse("https://example.test/").unwrap();
        let html = r#"
            <style>
              html, body { margin:0; background:#fff }
              #clip { position:absolute; left:40px; top:40px; width:80px;
                      height:60px; overflow:hidden; background:#00f }
              #moving { width:120px; height:120px; background:#f00;
                        transform:rotate(25deg) }
            </style>
            <div id="clip"><div id="moving"></div></div>
        "#;
        let frame = render_html(html, &base, CssSize::new(180.0, 140.0)).unwrap();
        let mut red_pixels = 0;
        for (index, pixel) in frame.pixels.as_chunks::<4>().0.iter().enumerate() {
            if *pixel != [255, 0, 0, 255] {
                continue;
            }
            red_pixels += 1;
            let x = index % 180;
            let y = index / 180;
            assert!(
                (40..120).contains(&x) && (40..100).contains(&y),
                "transformed descendant escaped overflow clip at ({x}, {y})"
            );
        }
        assert!(
            red_pixels > 0,
            "the transformed descendant was over-clipped"
        );
    }

    #[test]
    fn transformed_descendant_remains_inside_scrollport() {
        // CSS Overflow 3 §2.3 defines the scrollport as the fixed viewport
        // through which scrollable content is seen. CSS Transforms 1 §3
        // applies a descendant transform to the content, not to that
        // ancestor viewport. This is the same ordering used by BookReader's
        // scaled page layer inside its overflow:auto reader root.
        let base = Url::parse("https://example.test/").unwrap();
        let html = r#"
            <style>
              html, body { margin:0; background:#fff }
              #scroll { position:absolute; left:40px; top:40px; width:80px;
                        height:60px; overflow:auto; background:#00f }
              #moving { width:120px; height:120px; background:#f00;
                        transform:rotate(25deg) }
            </style>
            <div id="scroll"><div id="moving"></div></div>
        "#;
        let frame = render_html(html, &base, CssSize::new(180.0, 140.0)).unwrap();
        let mut red_pixels = 0;
        for (index, pixel) in frame.pixels.as_chunks::<4>().0.iter().enumerate() {
            if *pixel != [255, 0, 0, 255] {
                continue;
            }
            red_pixels += 1;
            let x = index % 180;
            let y = index / 180;
            assert!(
                (40..120).contains(&x) && (40..100).contains(&y),
                "transformed descendant escaped scrollport at ({x}, {y})"
            );
        }
        assert!(red_pixels > 0, "transformed descendant was over-clipped");
    }

    #[test]
    fn interactive_snapshot_and_clicks_share_document_and_nested_offsets() {
        let dom = crate::dom::Dom::parse_document(
            r#"
            <!doctype html><style>
            body{margin:0;height:400px;background:black}
            #s{position:absolute;top:130px;left:0;width:50px;height:48px;overflow:auto}
            #s div{height:48px;background:red} #s #next{background:lime}
            aside{position:fixed;top:0;left:60px;width:20px;height:18px;background:blue}
            </style><div id=s><div></div><div id=next></div></div><aside></aside>"#,
        );
        let base = Url::parse("https://example.test/").unwrap();
        let viewport = CssSize::new(80., 64.);
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &base,
            Viewport::new(80., 64.),
            &[],
            &ControlMap::new(),
            &ImageSizes::new(),
        );
        let page = &layout.paint;
        let container = page
            .scroll_containers
            .iter()
            .find(|c| c.node == dom.get_by_id("s").unwrap())
            .unwrap();
        let state = crate::core::InteractionState {
            scroll: CssPoint::new(0., 130.),
            nested_scroll: [(
                container.actor.unwrap_or(container.node),
                CssPoint::new(0., 48.),
            )]
            .into(),
            ..Default::default()
        };
        let scene = crate::render::chromeless_interactive_scene(page, viewport, &state);
        let next = dom.get_by_id("next").unwrap();
        assert!(
            scene
                .page_element_hits_at(CssPoint::new(10., 10.))
                .iter()
                .any(|hit| hit.node == next)
        );
        let frame =
            render_interactive_paint(page, viewport, ImageStore::default(), 0., None, &state)
                .unwrap();
        let pixel = |x: usize, y: usize| &frame.pixels[(y * 80 + x) * 4..(y * 80 + x + 1) * 4];
        assert_eq!(pixel(10, 10), [0, 255, 0, 255]);
        assert_eq!(pixel(66, 10), [0, 0, 255, 255]);
        assert_eq!(pixel(10, 56), [0, 0, 0, 255]);
    }

    #[test]
    fn viewport_fixed_auto_context_paints_above_inflow_backgrounds() {
        // CSS Positioned Layout 3 #stacking and CSS2 Appendix E.2 step 8:
        // viewport coverage does not turn an auto-z stacking context into a
        // backdrop below the body's in-flow background. Zero-level positioned
        // siblings still paint in tree order.
        let base = Url::parse("https://example.test/").unwrap();
        for fixed_first in [true, false] {
            let fixed = "<div style='position:fixed;inset:0;background:red'></div>";
            let sibling = "<div style='position:relative;margin-left:40px;width:40px;height:64px;background:lime'></div>";
            let body = if fixed_first {
                format!("{fixed}{sibling}")
            } else {
                format!("{sibling}{fixed}")
            };
            let html = format!(
                "<!doctype html><style>html,body{{margin:0;height:100%;background:black}}</style>{body}"
            );
            let frame = render_html(&html, &base, CssSize::new(80., 64.)).unwrap();
            let pixel = |x: usize| &frame.pixels[(32 * 80 + x) * 4..(32 * 80 + x) * 4 + 4];
            assert_eq!(pixel(20), &[255, 0, 0, 255], "fixed paints above body");
            assert_eq!(
                pixel(60),
                if fixed_first {
                    &[0, 255, 0, 255]
                } else {
                    &[255, 0, 0, 255]
                },
                "equal stacking levels preserve tree order"
            );
        }
    }

    #[test]
    fn fixed_viewport_backdrop_paints_under_later_positioned_content() {
        // CSS Positioned Layout §2.2 + CSS 2.1 Appendix E §E.2: a fixed
        // backdrop remains viewport-pinned, but a later z-index:auto positioned
        // sibling paints above it in tree order. The old renderer appended all
        // fixed commands after the document and hid the red app surface.
        let base = Url::parse("https://example.test/").unwrap();
        let html = r#"
            <style>
              html, body { margin:0; width:240px; height:180px }
              .backdrop { position:fixed; inset:0; background:#112233 }
              #app { position:relative; width:240px; height:180px; background:#f00 }
            </style>
            <div class="backdrop"><a href="/credit">credit</a></div><div id="app"></div>
        "#;
        let dom = crate::dom::Dom::parse_document(html);
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &base,
            Viewport::new(240.0, 180.0),
            &forms,
            &controls,
            &ImageSizes::new(),
        );
        assert!(layout.paint.fixed_under_primitives.is_empty());
        assert!(layout.paint.fixed_interleaved);
        assert!(
            layout
                .paint
                .primitives
                .iter()
                .any(|command| matches!(command, super::super::DisplayCommand::BeginFixed))
        );
        let frame = render_html(html, &base, CssSize::new(240.0, 180.0)).unwrap();
        let center = ((90 * 240 + 120) * 4) as usize;
        assert_eq!(
            &frame.pixels[center..center + 4],
            &[255, 0, 0, 255],
            "later positioned content must paint above the fixed backdrop"
        );
    }

    #[test]
    fn caller_supplied_image_handle_rasterizes_without_blob_in_command() {
        let base = Url::parse("https://example.test/").unwrap();
        let html = "<img src='pixel.png' width=8 height=8>";
        let dom = crate::dom::Dom::parse_document(html);
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let source = base.join("pixel.png").unwrap().to_string();
        let handle = ImageHandle::for_source(&source);
        let store = ImageStore::default();
        store.insert(
            handle,
            super::super::ImageResource {
                svg_source: None,
                width: 1,
                height: 1,
                rgba: std::sync::Arc::from([255, 0, 128, 255]),
                has_alpha: false,
            },
        );
        let sizes = ImageSizes::from([(source, (1, 1))]);
        let frame = render_dom_with_resources(
            &dom,
            &base,
            CssSize::new(20.0, 20.0),
            &forms,
            &controls,
            &sizes,
            store,
        )
        .unwrap();
        assert!(
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .contains(&[255, 0, 128, 255])
        );
    }

    #[test]
    fn cpu_and_hybrid_preserve_fixture_paint_semantics() {
        let base = Url::parse("https://example.test/").unwrap();
        let dom = crate::dom::Dom::parse_document(FIXTURE);
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let store = ImageStore::default();
        let handle = ImageHandle::for_source("parity:test-image");
        store.insert(
            handle,
            super::super::ImageResource {
                svg_source: None,
                width: 2,
                height: 2,
                rgba: std::sync::Arc::from([
                    255, 0, 0, 255, 0, 255, 0, 192, 0, 0, 255, 128, 255, 255, 0, 255,
                ]),
                has_alpha: true,
            },
        );
        let mut scene = scene_for_dom(
            &dom,
            &base,
            CssSize::new(240.0, 180.0),
            &forms,
            &controls,
            &ImageSizes::new(),
            store,
        );
        scene.primitives.push(DisplayCommand::Image {
            rect: CssRect::new(150.0, 100.0, 48.0, 48.0),
            handle,
            source_rect: None,
            fit: ImageFit::Fill,
            sampling: ImageSampling::Nearest,
            clip: Some(CssRect::new(150.0, 100.0, 42.0, 42.0)),
            node: 0,
            link: None,
        });

        let cpu = VelloCpuRenderer::new().render_rgba(&scene).unwrap();
        let Ok(mut hybrid) = futures::executor::block_on(
            crate::render::vello_hybrid::VelloHybridRenderer::new_headless(),
        ) else {
            // CI without a GPU-capable wgpu adapter still verifies the CPU
            // reference and the renderer-neutral command contract elsewhere.
            return;
        };
        let hybrid = hybrid.render_rgba(&scene).unwrap();
        let difference = compare_rgba(&cpu, &hybrid, 12).unwrap();
        eprintln!("CPU/Hybrid fixture difference: {difference:?}");
        assert!(
            difference.mean_absolute_channel_error < 8.0,
            "backend mean channel error was {difference:?}"
        );
        assert!(
            difference.fraction_over_tolerance < 0.08,
            "backend semantic difference was {difference:?}"
        );
    }

    #[test]
    fn hybrid_damage_crop_matches_the_same_area_of_a_full_frame() {
        let metrics =
            ViewportMetrics::from_physical(PhysicalSize::new(96, 64), ScaleFactor::default());
        let scene = Scene {
            viewport: metrics,
            primitives: vec![
                DisplayCommand::FillRect {
                    rect: CssRect::new(0.0, 0.0, 96.0, 64.0),
                    color: PaintColor::Rgba(240, 240, 240, 255),
                },
                DisplayCommand::FillRect {
                    rect: CssRect::new(17.0, 13.0, 31.0, 23.0),
                    color: PaintColor::Rgba(15, 80, 220, 255),
                },
            ],
            controls: Vec::new(),
            content_viewport: CssRect::new(0.0, 0.0, 96.0, 64.0),
            image_store: ImageStore::default(),
            canvas_images: Default::default(),
            page_scroll_containers: Vec::new(),
            page_size: CssSize::new(96.0, 64.0),
        };
        let damage = raster_damage(&scene, CssRect::new(14.0, 10.0, 38.0, 30.0)).unwrap();
        let Ok(mut hybrid) = futures::executor::block_on(
            crate::render::vello_hybrid::VelloHybridRenderer::new_headless(),
        ) else {
            return;
        };
        let full = hybrid.render_rgba(&scene).unwrap();
        let crop = hybrid.render_rgba(&damage.scene).unwrap();
        for row in 0..crop.size.height as usize {
            let full_start =
                ((damage.y as usize + row) * full.size.width as usize + damage.x as usize) * 4;
            let crop_start = row * crop.size.width as usize * 4;
            assert_eq!(
                &crop.pixels[crop_start..crop_start + crop.size.width as usize * 4],
                &full.pixels[full_start..full_start + crop.size.width as usize * 4],
            );
        }
    }

    #[test]
    fn hybrid_reuploads_reinserted_stable_image_handle_without_erasing_it() {
        // WebGPU §19.2 places writeTexture() and submit() work on the same
        // queue timeline. Replacing animation pixels must not enqueue an atlas
        // clear after the replacement write when an allocation is reused.
        let metrics =
            ViewportMetrics::from_physical(PhysicalSize::new(32, 32), ScaleFactor::default());
        let store = ImageStore::default();
        let handle = ImageHandle::for_source("test:stable-animation-handle");
        let image = |rgba| super::super::ImageResource {
            svg_source: None,
            width: 1,
            height: 1,
            rgba: std::sync::Arc::from(rgba),
            has_alpha: false,
        };
        store.insert(handle, image([255, 0, 0, 255]));
        let scene = Scene {
            viewport: metrics,
            primitives: vec![DisplayCommand::Image {
                rect: CssRect::new(0.0, 0.0, 32.0, 32.0),
                handle,
                source_rect: None,
                fit: ImageFit::Fill,
                sampling: ImageSampling::Nearest,
                clip: None,
                node: 0,
                link: None,
            }],
            controls: Vec::new(),
            content_viewport: CssRect::new(0.0, 0.0, 32.0, 32.0),
            image_store: store.clone(),
            canvas_images: Default::default(),
            page_scroll_containers: Vec::new(),
            page_size: CssSize::new(32.0, 32.0),
        };

        let Ok(mut hybrid) = futures::executor::block_on(
            crate::render::vello_hybrid::VelloHybridRenderer::new_headless(),
        ) else {
            return;
        };
        let first = hybrid.render_rgba(&scene).unwrap();
        assert_eq!(
            &first.pixels[16 * 32 * 4 + 16 * 4..][..4],
            &[255, 0, 0, 255]
        );

        // Navigation clears document-local decoded resources, then restores
        // embedded UI images under their stable handles. Animation frames use
        // the same stable-handle replacement path without the clear().
        store.clear();
        store.insert(handle, image([0, 255, 0, 255]));
        let second = hybrid.render_rgba(&scene).unwrap();
        assert_eq!(
            &second.pixels[16 * 32 * 4 + 16 * 4..][..4],
            &[0, 255, 0, 255]
        );
    }

    #[test]
    fn hybrid_recycles_image_slots_without_erasing_replacement_pixels() {
        // SVG hover changes the serialized data URL, and therefore its image
        // handle. The previous frame's allocation can be reused in the same
        // frame that clears it. Exercise actual GPU readback, not just decode.
        let metrics =
            ViewportMetrics::from_physical(PhysicalSize::new(32, 32), ScaleFactor::default());
        let store = ImageStore::default();
        let mut scene = Scene {
            viewport: metrics,
            primitives: Vec::new(),
            controls: Vec::new(),
            content_viewport: CssRect::new(0.0, 0.0, 32.0, 32.0),
            image_store: store.clone(),
            canvas_images: Default::default(),
            page_scroll_containers: Vec::new(),
            page_size: CssSize::new(32.0, 32.0),
        };
        let Ok(mut hybrid) = futures::executor::block_on(
            crate::render::vello_hybrid::VelloHybridRenderer::new_headless(),
        ) else {
            eprintln!("GPU slot-reuse regression not exercised: no Hybrid adapter");
            return;
        };
        for (step, color) in [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 0, 0, 255],
        ]
        .into_iter()
        .enumerate()
        {
            let handle = ImageHandle::for_source(&format!("test:svg-paint-{step}"));
            store.insert(
                handle,
                ImageResource {
                    svg_source: None,
                    width: 1,
                    height: 1,
                    rgba: std::sync::Arc::from(color),
                    has_alpha: false,
                },
            );
            scene.primitives = vec![DisplayCommand::Image {
                rect: CssRect::new(0.0, 0.0, 32.0, 32.0),
                handle,
                source_rect: None,
                fit: ImageFit::Fill,
                sampling: ImageSampling::Nearest,
                clip: None,
                node: 0,
                link: None,
            }];
            for repaint in 0..2 {
                let frame = hybrid.render_rgba(&scene).unwrap();
                assert_eq!(
                    &frame.pixels[16 * 32 * 4 + 16 * 4..][..4],
                    &color,
                    "replacement step {step}, repaint {repaint}"
                );
            }
        }
    }

    #[test]
    fn archive_svg_pixels_survive_hover_and_resource_key_changes() {
        let base = Url::parse("https://example.test/").unwrap();
        let mut dom =
            crate::dom::Dom::parse_document(include_str!("fixtures/archive-svg-repaint.html"));
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let viewport = CssSize::new(240.0, 120.0);
        let book = dom.get_by_id("book").unwrap();
        let svgs: Vec<_> = dom
            .descendants(crate::dom::DOCUMENT)
            .filter(|&node| dom.tag_name(node) == Some("svg"))
            .collect();
        assert_eq!(svgs.len(), 2);
        let mut sizes = ImageSizes::new();
        let store = ImageStore::default();
        let Ok(mut hybrid) = futures::executor::block_on(
            crate::render::vello_hybrid::VelloHybridRenderer::new_headless(),
        ) else {
            eprintln!("Archive SVG pixel regression not exercised: no Hybrid adapter");
            return;
        };
        for step in 0..6 {
            dom.set_hover_chain((step % 2 == 1).then_some(book));
            // A harmless metadata change makes a different serialized resource
            // key without changing the artwork. Both changed and steady SVG
            // paints must survive atlas eviction/reallocation across frames.
            for &svg in &svgs {
                dom.set_attr(svg, "data-frame", &step.to_string());
                let (source, _) = dom.svg_image_data(svg, Some(&base)).unwrap();
                let bytes = crate::img::decode_data_url(&source).unwrap();
                let image = crate::img::decode_graphical(&bytes).unwrap();
                assert!(
                    image
                        .rgba
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .filter(|p| p[3] > 0)
                        .count()
                        > 100
                );
                sizes.insert(source.clone(), (image.width, image.height));
                store.insert(ImageHandle::for_source(&source), image);
            }
            let scene = scene_for_dom(
                &dom,
                &base,
                viewport,
                &forms,
                &controls,
                &sizes,
                store.clone(),
            );
            let reference = VelloCpuRenderer::new().render_rgba(&scene).unwrap();
            let image_rects: Vec<_> = scene
                .primitives
                .iter()
                .filter_map(|command| {
                    if let DisplayCommand::Image { rect, .. } = command {
                        Some(*rect)
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(image_rects.len(), 2, "both Archive SVGs must paint");
            for repaint in 0..2 {
                let actual = hybrid.render_rgba(&scene).unwrap();
                let difference = compare_rgba(&reference, &actual, 2).unwrap();
                assert!(
                    difference.fraction_over_tolerance < 0.005,
                    "step {step}, repaint {repaint}: {difference:?}"
                );
                // Check each icon's own rectangle: a missing small book must
                // not disappear into a whole-page error tolerance.
                for rect in &image_rects {
                    let mut compared = 0;
                    let mut wrong = 0;
                    // A visible-overflow inline-block can export a baseline
                    // below its own bottom edge and move the next icon partly
                    // outside the viewport. Compare its visible intersection.
                    let right =
                        ((rect.x + rect.width).max(0.) as usize).min(actual.size.width as usize);
                    let bottom =
                        ((rect.y + rect.height).max(0.) as usize).min(actual.size.height as usize);
                    for y in rect.y.max(0.) as usize..bottom {
                        for x in rect.x.max(0.) as usize..right {
                            let offset = (y * actual.size.width as usize + x) * 4;
                            for channel in 0..4 {
                                compared += 1;
                                wrong += usize::from(
                                    reference.pixels[offset + channel]
                                        .abs_diff(actual.pixels[offset + channel])
                                        > 2,
                                );
                            }
                        }
                    }
                    assert!(
                        compared > 0 && wrong * 200 < compared,
                        "step {step}, repaint {repaint}, {rect:?}: {wrong}/{compared} channels differ"
                    );
                }
            }
        }
    }

    #[test]
    fn nested_scroll_and_sticky_metadata_stays_in_css_pixels() {
        let base = Url::parse("https://example.test/").unwrap();
        let dom = crate::dom::Dom::parse_document(
            r#"<div id=s style="width:80px;height:40px;overflow:auto">
                 <div style="width:180px;height:120px">
                   <div id=k style="position:sticky;top:3px">sticky</div>
                 </div>
               </div>"#,
        );
        let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
        let layout = crate::layout2::lay_out_graphical(
            &dom,
            &base,
            Viewport::new(240.0, 180.0),
            &forms,
            &controls,
            &ImageSizes::new(),
        );
        let scroll = layout
            .paint
            .scroll_containers
            .iter()
            .find(|scroll| scroll.node == dom.get_by_id("s").unwrap())
            .unwrap();
        assert_eq!(scroll.viewport.width, 80.0);
        assert!(scroll.content.width >= 180.0);
        assert!(scroll.content.height >= 120.0);
        let sticky = layout
            .paint
            .sticky_constraints
            .iter()
            .find(|sticky| sticky.node == dom.get_by_id("k").unwrap())
            .unwrap();
        assert_eq!(sticky.container, Some(scroll.node));
        assert_eq!(sticky.insets[0], Some(3.0));
    }

    /// Isolate native scene composition and damage after an editor update in
    /// a long transcript. Run on a quiet machine with:
    ///
    /// `cargo test --release --lib transcript_composition_bench -- --ignored --nocapture`
    ///
    /// This synthetic diagnostic is not a chatgpt.com measurement. It keeps
    /// all offscreen commands, as the production Scene does, and reports the
    /// complete compose, damage, crop and CPU-raster stages separately.
    #[test]
    #[ignore = "synthetic long-transcript diagnostic"]
    fn transcript_composition_bench() {
        use crate::render::{
            BackdropFilter, BlendMode, CompositingLayer, CssFilter, PagePaint, SceneDamage,
            TextDecorationPaint, scene_damage,
        };
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let iterations = std::env::var("TRUST_TRANSCRIPT_BENCH_ITERATIONS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(7)
            .clamp(1, 100);
        let viewport = CssSize::new(960.0, 640.0);
        let metrics =
            ViewportMetrics::from_physical(PhysicalSize::new(960, 640), ScaleFactor::default());
        let style = crate::text::TextStyle::default();
        let transcript = crate::text::shape(
            "A representative transcript line with proportional glyphs, punctuation, and 0123456789.",
            &style,
        );
        let empty_scene = || Scene {
            viewport: metrics,
            primitives: Vec::new(),
            controls: Vec::new(),
            content_viewport: CssRect::new(0.0, 0.0, viewport.width, viewport.height),
            image_store: ImageStore::default(),
            canvas_images: Default::default(),
            page_scroll_containers: Vec::new(),
            page_size: CssSize::default(),
        };
        let color = PaintColor::Rgba(24, 30, 36, 255);
        let glyph = |text, x, y, node| DisplayCommand::GlyphRun {
            origin: CssPoint::new(x, y),
            shaped: text,
            color,
            decoration: TextDecorationPaint {
                color,
                style: super::super::DecorationStyle::Solid,
                thickness: None,
                underline_offset: None,
            },
            shadows: Vec::new(),
            clip: None,
            node,
            link: None,
            selection: Default::default(),
        };

        for rows in [1_000, 5_000] {
            for backdrop in [false, true] {
                let mut page = PagePaint {
                    width: viewport.width,
                    height: rows as f32 * 24.0 + 100.0,
                    ..PagePaint::default()
                };
                for row in 0..rows {
                    page.primitives.push(glyph(
                        transcript.clone(),
                        30.0,
                        row as f32 * 24.0,
                        row + 1,
                    ));
                }
                if backdrop {
                    // Filter Effects 2 #backdrop-filter-operation: a fixed
                    // header reads the backdrop behind its own border box.
                    // Its effects are intentionally separate from the editor.
                    let mut layer = CompositingLayer::new(1.0, BlendMode::Normal, Arc::from([]));
                    layer.backdrop = Some(Arc::new(BackdropFilter {
                        filters: Arc::from([CssFilter::Blur(2.0)]),
                        shape: PaintShape::Rect(CssRect::new(0.0, 0.0, 960.0, 35.0)),
                    }));
                    page.fixed_primitives.push(DisplayCommand::PushLayer(layer));
                    page.fixed_primitives.push(DisplayCommand::FillRect {
                        rect: CssRect::new(0.0, 0.0, 960.0, 35.0),
                        color: PaintColor::Rgba(255, 255, 255, 180),
                    });
                    page.fixed_primitives.push(DisplayCommand::PopLayer);
                }
                let text_index = page.fixed_primitives.len();
                page.fixed_primitives.push(glyph(
                    crate::text::shape("Pending text", &style),
                    36.0,
                    570.0,
                    rows + 1,
                ));
                let caret_index = page.fixed_primitives.len();
                page.fixed_primitives.push(DisplayCommand::FillRect {
                    rect: CssRect::new(136.0, 570.0, 1.5, 20.0),
                    color,
                });
                let scroll = CssPoint::new(0.0, (page.height - viewport.height).max(0.0));
                let mut old = empty_scene();
                old.append_page(&page, scroll);
                for edit in [false, true] {
                    let mut next_page = page.clone();
                    if edit {
                        next_page.fixed_primitives[text_index] = glyph(
                            crate::text::shape("Pending text!", &style),
                            36.0,
                            570.0,
                            rows + 1,
                        );
                    }
                    if let DisplayCommand::FillRect { rect, .. } =
                        &mut next_page.fixed_primitives[caret_index]
                    {
                        rect.x += 8.0;
                    }
                    let mut composition = Vec::with_capacity(iterations);
                    let mut comparison = Vec::with_capacity(iterations);
                    let mut crop = Vec::with_capacity(iterations);
                    let mut raster = Vec::with_capacity(iterations);
                    let mut renderer = VelloCpuRenderer::new();
                    let mut last_damage = SceneDamage::Unchanged;
                    for _ in 0..iterations {
                        let started = Instant::now();
                        let mut next = empty_scene();
                        next.append_page(&next_page, scroll);
                        composition.push(started.elapsed());
                        let started = Instant::now();
                        last_damage = scene_damage(&old, &next);
                        comparison.push(started.elapsed());
                        let started = Instant::now();
                        let partial = match last_damage {
                            SceneDamage::Partial(rect) => raster_damage(&next, rect),
                            _ => None,
                        };
                        crop.push(started.elapsed());
                        let started = Instant::now();
                        renderer
                            .render_rgba(partial.as_ref().map_or(&next, |p| &p.scene))
                            .unwrap();
                        raster.push(started.elapsed());
                    }
                    assert!(matches!(last_damage, SceneDamage::Full) == backdrop);
                    let median = |values: &mut [Duration]| {
                        values.sort_unstable();
                        values[values.len() / 2].as_secs_f64() * 1_000.0
                    };
                    eprintln!(
                        "TRANSCRIPT rows={rows} backdrop={backdrop} edit={} cmds={} damage={last_damage:?} compose={:.3}ms compare={:.3}ms crop={:.3}ms cpu={:.3}ms",
                        if edit { "text" } else { "caret" },
                        old.primitives.len(),
                        median(&mut composition),
                        median(&mut comparison),
                        median(&mut crop),
                        median(&mut raster),
                    );
                }
            }
        }
    }

    /// Repeatable end-to-end desktop pipeline benchmark.
    ///
    /// Run with:
    /// `TRUST_DESKTOP_BENCH=1 cargo test --release desktop_pipeline_bench -- --ignored --nocapture`
    ///
    /// Layout2 currently emits its stable `PagePaint` as part of layout, so
    /// those two stages are reported together. Scene composition, CPU raster,
    /// Hybrid raster+headless readback, and full CPU frame are measured
    /// independently. Actual swapchain presentation is measured with
    /// `TRUST_DESKTOP_TRACE=1 trust-desktop --renderer=... URL`.
    #[test]
    #[ignore]
    fn desktop_pipeline_bench() {
        if std::env::var_os("TRUST_DESKTOP_BENCH").is_none() {
            eprintln!("set TRUST_DESKTOP_BENCH=1 to run the desktop pipeline benchmark");
            return;
        }
        use std::time::{Duration, Instant};

        fn repeat(fragment: &str, count: usize) -> String {
            std::iter::repeat_n(fragment, count).collect()
        }

        let cases = [
            (
                "text-article",
                format!(
                    "<style>body{{max-width:760px;margin:auto;font:16px serif;line-height:1.5}}h2{{color:#245}} </style>{}",
                    repeat(
                        "<h2>Measured typography</h2><p>Unicode العربية 日本語 हिन्दी — proportional browser text with <b>bold</b>, <i>italic</i>, links and wrapping.</p>",
                        90
                    )
                ),
            ),
            (
                "flex-grid",
                format!(
                    "<style>.g{{display:grid;grid-template-columns:repeat(5,1fr);gap:7px}}.c{{display:flex;min-height:70px;padding:8px;border:2px solid #357;border-radius:9px;background:linear-gradient(135deg,#def,#9bc)}}</style><div class=g>{}</div>",
                    repeat(
                        "<div class=c><b>flex</b>&nbsp;grid item with wrapping</div>",
                        350
                    )
                ),
            ),
            (
                "overlapping-cards",
                format!(
                    "<style>.c{{position:relative;display:inline-block;width:125px;height:90px;margin:-8px 4px;padding:8px;background:#fff8;border-radius:12px;box-shadow:4px 5px 12px #0006;transform:rotate(.5deg)}}.c:nth-child(3n){{opacity:.72;transform:translate(8px) rotate(-2deg)}}</style>{}",
                    repeat("<div class=c>stacking context card</div>", 280)
                ),
            ),
            (
                "large-scroll",
                format!(
                    "<style>.row{{height:42px;border-bottom:1px solid #bbb}}.sticky{{position:sticky;top:0;background:#ffc}}</style><div class=sticky>sticky header</div>{}",
                    repeat("<div class=row>Long scrolling document row</div>", 1_200)
                ),
            ),
            (
                "dynamic-dom",
                format!(
                    "<style>.item{{display:flex;padding:3px}}.item:nth-child(odd){{background:#eef}}</style><div id=tick>tick 0</div>{}<script>/* mutation workload marker */</script>",
                    repeat("<div class=item>live DOM item</div>", 500)
                ),
            ),
        ];
        let cases = if let Some(path) = std::env::var_os("TRUST_DESKTOP_BENCH_HTML") {
            vec![("local-capture", std::fs::read_to_string(path).unwrap())]
        } else {
            cases.into_iter().collect()
        };
        let iterations = std::env::var("TRUST_DESKTOP_BENCH_ITERATIONS")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(5)
            .max(1);
        let base = Url::parse("https://bench.invalid/").unwrap();
        let viewport = CssSize::new(960.0, 640.0);
        let mut hybrid = futures::executor::block_on(
            crate::render::vello_hybrid::VelloHybridRenderer::new_headless(),
        )
        .ok();

        eprintln!(
            "desktop benchmark: {iterations} iterations; Hybrid includes deterministic GPU readback"
        );
        for (name, html) in cases {
            let parse_started = Instant::now();
            let mut dom = crate::dom::Dom::parse_document(&html);
            let parse = parse_started.elapsed();
            let (forms, controls) = crate::http::extract_forms_arena(&dom, &base, None);
            let mut layout_total = Duration::ZERO;
            let mut compose_total = Duration::ZERO;
            let mut cpu_total = Duration::ZERO;
            let mut hybrid_total = Duration::ZERO;
            let mut full_total = Duration::ZERO;
            let mut interaction_total = Duration::ZERO;
            let mut cpu_renderer = VelloCpuRenderer::new();
            let mut full_cpu_renderer = VelloCpuRenderer::new();
            for iteration in 0..iterations {
                if name == "dynamic-dom"
                    && let Some(node) = dom.get_by_id("tick")
                {
                    dom.set_text(node, &format!("tick {iteration}"));
                }
                let layout_started = Instant::now();
                let layout = crate::layout2::lay_out_graphical(
                    &dom,
                    &base,
                    Viewport::new(viewport.width, viewport.height),
                    &forms,
                    &controls,
                    &ImageSizes::new(),
                );
                layout_total += layout_started.elapsed();

                let compose_started = Instant::now();
                let metrics = ViewportMetrics::from_physical(
                    PhysicalSize::new(960, 640),
                    ScaleFactor::default(),
                );
                let mut scene = Scene {
                    viewport: metrics,
                    primitives: Vec::new(),
                    controls: Vec::new(),
                    content_viewport: CssRect::new(0.0, 0.0, 960.0, 640.0),
                    image_store: ImageStore::default(),
                    canvas_images: Default::default(),
                    page_scroll_containers: Vec::new(),
                    page_size: CssSize::default(),
                };
                scene.append_page(&layout.paint, CssPoint::default());
                compose_total += compose_started.elapsed();

                let interaction_started = Instant::now();
                std::hint::black_box(scene.page_hit_at(CssPoint::new(400., 300.)));
                interaction_total += interaction_started.elapsed();

                let cpu_started = Instant::now();
                cpu_renderer.render_rgba(&scene).unwrap();
                cpu_total += cpu_started.elapsed();
                if let Some(renderer) = &mut hybrid {
                    let hybrid_started = Instant::now();
                    renderer.render_rgba(&scene).unwrap();
                    hybrid_total += hybrid_started.elapsed();
                }

                let full_started = Instant::now();
                let fresh = crate::dom::Dom::parse_document(&html);
                let (fresh_forms, fresh_controls) =
                    crate::http::extract_forms_arena(&fresh, &base, None);
                let full_scene = scene_for_dom(
                    &fresh,
                    &base,
                    viewport,
                    &fresh_forms,
                    &fresh_controls,
                    &ImageSizes::new(),
                    ImageStore::default(),
                );
                full_cpu_renderer.render_rgba(&full_scene).unwrap();
                full_total += full_started.elapsed();
            }
            let per = |duration: Duration| duration.as_secs_f64() * 1_000.0 / f64::from(iterations);
            eprintln!(
                "{name:18} parse={:7.2}ms layout+paint={:8.2}ms compose={:7.2}ms cpu={:8.2}ms hybrid+readback={:8.2}ms full-cpu={:8.2}ms hit={:7.2}ms",
                parse.as_secs_f64() * 1_000.0,
                per(layout_total),
                per(compose_total),
                per(cpu_total),
                if hybrid.is_some() {
                    per(hybrid_total)
                } else {
                    f64::NAN
                },
                per(full_total),
                per(interaction_total),
            );
        }

        let metrics =
            ViewportMetrics::from_physical(PhysicalSize::new(960, 640), ScaleFactor::default());
        let store = ImageStore::default();
        let mut image_scene = Scene {
            viewport: metrics,
            primitives: vec![DisplayCommand::FillRect {
                rect: CssRect::new(0.0, 0.0, 960.0, 640.0),
                color: PaintColor::Rgba(245, 246, 248, 255),
            }],
            controls: Vec::new(),
            content_viewport: CssRect::new(0.0, 0.0, 960.0, 640.0),
            image_store: store.clone(),
            canvas_images: Default::default(),
            page_scroll_containers: Vec::new(),
            page_size: CssSize::new(960.0, 1_600.0),
        };
        for index in 0..200_u32 {
            let handle = ImageHandle::for_source(&format!("bench:image:{index}"));
            let r = (index.wrapping_mul(37) & 0xff) as u8;
            let g = (index.wrapping_mul(71) & 0xff) as u8;
            let b = (index.wrapping_mul(113) & 0xff) as u8;
            store.insert(
                handle,
                ImageResource {
                    svg_source: None,
                    width: 32,
                    height: 32,
                    rgba: std::sync::Arc::from([r, g, b, 255].repeat(32 * 32).into_boxed_slice()),
                    has_alpha: false,
                },
            );
            let col = index % 10;
            let row = index / 10;
            image_scene.primitives.push(DisplayCommand::Image {
                rect: CssRect::new(col as f32 * 94.0 + 8.0, row as f32 * 76.0 + 8.0, 86.0, 68.0),
                handle,
                source_rect: None,
                fit: ImageFit::Cover,
                sampling: ImageSampling::Smooth,
                clip: None,
                node: index as usize,
                link: None,
            });
        }
        let mut cpu = VelloCpuRenderer::new();
        let cpu_started = Instant::now();
        for _ in 0..iterations {
            cpu.render_rgba(&image_scene).unwrap();
        }
        let cpu_images = cpu_started.elapsed();
        let hybrid_images = hybrid.as_mut().map(|renderer| {
            let started = Instant::now();
            for _ in 0..iterations {
                renderer.render_rgba(&image_scene).unwrap();
            }
            started.elapsed()
        });
        eprintln!(
            "{:<18} cpu={:8.2}ms hybrid+readback={:8.2}ms (200 resources; retained after first frame)",
            "image-grid",
            cpu_images.as_secs_f64() * 1_000.0 / f64::from(iterations),
            hybrid_images.map_or(f64::NAN, |elapsed| elapsed.as_secs_f64() * 1_000.0
                / f64::from(iterations)),
        );

        let mut terminal = crate::terminal_view::TerminalView::new(34, 100);
        terminal.process(
            repeat(
                "\x1b[38;5;45mTRust MUD\x1b[0m  status line with ANSI colors\r\n",
                34,
            )
            .as_bytes(),
        );
        let paint = terminal.paint();
        let metrics =
            ViewportMetrics::from_physical(PhysicalSize::new(960, 646), ScaleFactor::default());
        let mut scene = Scene {
            viewport: metrics,
            primitives: Vec::new(),
            controls: Vec::new(),
            content_viewport: CssRect::new(0.0, 0.0, 960.0, 646.0),
            image_store: ImageStore::default(),
            canvas_images: Default::default(),
            page_scroll_containers: Vec::new(),
            page_size: CssSize::default(),
        };
        scene.append_page(paint, CssPoint::default());
        let started = Instant::now();
        let mut cpu = VelloCpuRenderer::new();
        for _ in 0..iterations {
            cpu.render_rgba(&scene).unwrap();
        }
        eprintln!(
            "{:<18} raster={:8.2}ms (retained CPU backend)",
            "telnet-redraw",
            started.elapsed().as_secs_f64() * 1_000.0 / f64::from(iterations)
        );
    }
}
