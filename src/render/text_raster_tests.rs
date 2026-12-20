//! Raster regressions independent of the host's installed fonts. Reference
//! heights were measured with FreeType's FT_LOAD_TARGET_LIGHT at 96dpi.

use std::sync::{Arc, OnceLock};

use super::vello_cpu::{OwnedRgbaFrame, VelloCpuRenderer};
use super::vello_hybrid::VelloHybridRenderer;
use super::*;
use crate::core::ScaleFactor;
use crate::text::{FontFace, ShapedGlyph, ShapedRun, ShapedText, ShapedTextData};

const FONT: &[u8] = include_bytes!("fixtures/jetbrains-mono/Bold-ASCII.ttf");

fn font() -> &'static parley::FontData {
    static FONT_DATA: OnceLock<parley::FontData> = OnceLock::new();
    FONT_DATA.get_or_init(|| parley::FontData::new(parley::fontique::Blob::new(Arc::new(FONT)), 0))
}

fn glyph_id() -> u32 {
    u32::from(
        ttf_parser::Face::parse(FONT, 0)
            .unwrap()
            .glyph_index('F')
            .unwrap()
            .0,
    )
}

fn glyph_scene(scale: f64) -> Scene {
    glyph_scene_with(scale, false)
}

fn glyph_scene_with(scale: f64, synth_bold: bool) -> Scene {
    let size = crate::theme::TERMINAL_FONT_SIZE_CSS_PX;
    let advance = size * 0.6;
    let shaped: ShapedText = ShapedTextData {
        text: "F".into(),
        advance,
        ascent: 16.0,
        descent: 4.0,
        baseline: 16.0,
        line_height: 20.0,
        runs: vec![ShapedRun {
            font: FontFace::from_test_data(font().clone()),
            font_size: size,
            color: None,
            normalized_coords: Vec::new(),
            glyphs: vec![ShapedGlyph {
                id: glyph_id(),
                x: 0.0,
                y: 16.0,
                advance,
            }],
            text_range: 0..1,
            rtl: false,
            synth_bold,
            synth_skew_degrees: None,
        }],
        ..Default::default()
    }
    .into();
    Scene {
        viewport: ViewportMetrics::from_physical(
            PhysicalSize::new(128, 128),
            ScaleFactor::new(scale),
        ),
        primitives: vec![DisplayCommand::GlyphRun {
            origin: CssPoint::new(8.0, 8.0),
            shaped,
            color: PaintColor::Rgba(0, 0, 0, 255),
            decoration: TextDecorationPaint {
                color: PaintColor::Rgba(0, 0, 0, 255),
                style: DecorationStyle::Solid,
                thickness: None,
                underline_offset: None,
            },
            shadows: Vec::new(),
            clip: None,
            node: 1,
            link: None,
            selection: Default::default(),
        }],
        controls: Vec::new(),
        content_viewport: CssRect::new(0.0, 0.0, 64.0, 64.0),
        image_store: Default::default(),
        canvas_images: Default::default(),
        page_scroll_containers: Vec::new(),
        page_size: CssSize::new(64.0, 64.0),
    }
}

#[test]
fn canvas_text_unhinted_ink_keeps_font_units_until_double_precision_scaling() {
    // HTML TextMetrics and OpenType §Converting FUnits to pixels.
    // The fixture has 1000 units per em. Rounding 100 / 1000 to f32
    // before measuring the outline introduces a visible API error.
    let DisplayCommand::GlyphRun { mut shaped, .. } = glyph_scene(1.).primitives.remove(0) else {
        unreachable!()
    };
    let font = ttf_parser::Face::parse(FONT, 0).unwrap();
    let bbox = font
        .glyph_bounding_box(font.glyph_index('F').unwrap())
        .unwrap();
    let scale = 100. / f64::from(font.units_per_em());
    shaped.runs[0].font_size = 100.;
    shaped.runs[0].glyphs[0].y -= 12.;
    let text = crate::canvas_text::PreparedText {
        shaped,
        anchor_x: 0.,
        baseline_y: 0.,
        ascent: 80.,
        descent: 20.,
        em_ascent: 80.,
        em_descent: 20.,
        hanging: 64.,
        alphabetic: 0.,
        ideographic: -20.,
    };
    let metrics = text.metrics();
    assert_eq!(metrics[5], f64::from(bbox.y_max) * scale + 12.);
    assert_eq!(metrics[6], -f64::from(bbox.y_min) * scale - 12.);
}

#[test]
fn mutated_glyph_snapshot_leaves_prior_scene_pixels_unchanged() {
    let old = glyph_scene(1.0);
    let mut changed = old.clone();
    let DisplayCommand::GlyphRun { shaped, .. } = &mut changed.primitives[0] else {
        unreachable!()
    };
    shaped.runs[0].glyphs[0].x += 8.0;
    let mut renderer = VelloCpuRenderer::new();
    let old_pixels = renderer.render_rgba(&old).unwrap().pixels;
    let changed_pixels = renderer.render_rgba(&changed).unwrap().pixels;
    assert_ne!(old_pixels, changed_pixels);
    assert_eq!(renderer.render_rgba(&old).unwrap().pixels, old_pixels);
}

fn ink_height(frame: &OwnedRgbaFrame) -> usize {
    let mut rows = frame
        .pixels
        .chunks_exact(frame.size.width as usize * 4)
        .enumerate()
        .filter(|(_, row)| row.as_chunks::<4>().0.iter().any(|pixel| pixel[3] > 32))
        .map(|(y, _)| y);
    let first = rows.next().expect("the glyph must contain visible ink");
    rows.next_back().unwrap_or(first) - first + 1
}

/// The columns and rows holding visible ink: (left, top, right, bottom).
fn ink_bounds(frame: &OwnedRgbaFrame) -> (usize, usize, usize, usize) {
    let width = frame.size.width as usize;
    let mut bounds = (usize::MAX, usize::MAX, 0, 0);
    for (index, pixel) in frame.pixels.as_chunks::<4>().0.iter().enumerate() {
        if pixel[3] > 32 {
            let (x, y) = (index % width, index / width);
            bounds = (
                bounds.0.min(x),
                bounds.1.min(y),
                bounds.2.max(x),
                bounds.3.max(y),
            );
        }
    }
    bounds
}

#[test]
fn synthetic_bold_thickens_glyphs_by_its_stroke_on_both_backends() {
    // CSS Fonts 4 #font-synthesis-weight: synthetic bold is drawn as a fill
    // plus a stroke of the outline (as in Skia), which widens each stem by
    // the stroke and never reaches beyond half of it.
    let mut frames = vec![{
        let mut cpu = VelloCpuRenderer::new();
        [false, true].map(|bold| cpu.render_rgba(&glyph_scene_with(1.0, bold)).unwrap())
    }];
    if let Ok(mut hybrid) = futures::executor::block_on(VelloHybridRenderer::new_headless()) {
        frames.push(
            [false, true].map(|bold| hybrid.render_rgba(&glyph_scene_with(1.0, bold)).unwrap()),
        );
    }
    let half = (f64::from(crate::theme::TERMINAL_FONT_SIZE_CSS_PX) * 0.025).ceil() as usize + 1;
    for [regular, bold] in frames {
        let (r, b) = (ink_bounds(&regular), ink_bounds(&bold));
        assert!(b.2 - b.0 > r.2 - r.0, "wider: {r:?} {b:?}");
        assert!(r.0 - b.0 <= half && b.2 - r.2 <= half, "{r:?} {b:?}");
        assert!(r.1 - b.1 <= half && b.3 - r.3 <= half, "{r:?} {b:?}");
    }
}

#[test]
fn light_hinting_matches_terminal_cap_height_at_device_scales() {
    let mut cpu = VelloCpuRenderer::new();
    for (scale, expected) in [(1.0, 10), (1.25, 13), (2.0, 22)] {
        let scene = glyph_scene(scale);
        for _ in 0..3 {
            let frame = cpu.render_rgba(&scene).unwrap();
            assert_eq!(ink_height(&frame), expected, "scale {scale}");
        }
    }
}

#[test]
fn light_hinting_cpu_and_hybrid_agree_at_device_scales() {
    let Ok(mut hybrid) = futures::executor::block_on(VelloHybridRenderer::new_headless()) else {
        eprintln!("Light-hinting GPU regression not exercised: no Hybrid adapter");
        return;
    };
    let mut cpu = VelloCpuRenderer::new();
    for (scale, expected) in [(1.0, 10), (1.25, 13), (2.0, 22)] {
        let scene = glyph_scene(scale);
        let reference = cpu.render_rgba(&scene).unwrap();
        for _ in 0..3 {
            let frame = hybrid.render_rgba(&scene).unwrap();
            assert_eq!(ink_height(&frame), expected, "scale {scale}");
            let diff = headless::compare_rgba(&reference, &frame, 8).unwrap();
            assert!(diff.fraction_over_tolerance < 0.001, "{diff:?}");
        }
    }
}

fn draw_with_mode(
    resources: &mut ::vello_cpu::Resources,
    mode: glifo::HintingMode,
    atlas: bool,
    transform: ::vello_cpu::kurbo::Affine,
    hint: bool,
) -> OwnedRgbaFrame {
    let mut context = ::vello_cpu::RenderContext::new(64, 64);
    let mut pixmap = ::vello_cpu::Pixmap::new(64, 64);
    context.set_transform(transform);
    context.set_paint(::vello_cpu::color::palette::css::BLACK);
    context
        .glyph_run(resources, font())
        .font_size(crate::theme::TERMINAL_FONT_SIZE_CSS_PX)
        .hinting_mode(mode)
        .hint(hint)
        .atlas_cache(atlas)
        .fill_glyphs(
            [::vello_cpu::Glyph {
                id: glyph_id(),
                x: 8.0,
                y: 24.0,
            }]
            .into_iter(),
        )
        .expect("test glyph renders");
    context.render(&mut pixmap, resources);
    OwnedRgbaFrame {
        size: PhysicalSize::new(64, 64),
        pixels: pixmap.data_as_u8_slice().to_vec(),
    }
}

#[test]
fn light_hinting_caches_distinguish_native_and_light_outlines() {
    use glifo::HintingMode::{Light, Vertical};
    for atlas in [false, true] {
        let mut resources = ::vello_cpu::Resources::new();
        let mut reference = None;
        // Exercise hinter, outline, and bitmap-atlas reuse in both directions.
        for (mode, expected) in [(Vertical, 12), (Light, 10), (Vertical, 12), (Light, 10)] {
            let frame = draw_with_mode(
                &mut resources,
                mode,
                atlas,
                ::vello_cpu::kurbo::Affine::IDENTITY,
                true,
            );
            assert_eq!(ink_height(&frame), expected, "{mode:?}, atlas={atlas}");
            if mode == Light
                && let Some(previous) = reference.replace(frame.clone())
            {
                assert_eq!(frame, previous, "cache reuse changed the glyph");
            }
        }
    }
}

#[test]
fn light_hinting_stays_disabled_for_rotated_text() {
    let mut resources = ::vello_cpu::Resources::new();
    let rotation = ::vello_cpu::kurbo::Affine::rotate(0.2);
    let draw = |resources: &mut _, hint| {
        draw_with_mode(resources, glifo::HintingMode::Light, true, rotation, hint)
    };
    assert_eq!(draw(&mut resources, true), draw(&mut resources, false));
}
