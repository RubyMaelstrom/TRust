//! Image decoding and terminal-graphics encoding for the viewer panel.
//!
//! Decoding sniffs the format from the bytes (servers lie about
//! content types) and guards dimensions against decompression bombs.
//! Encoding goes through ratatui-image's `Picker` — sixel where the
//! terminal answered the startup query for it (foot does), unicode
//! half-blocks anywhere else. Network images and terminal encodings run on
//! blocking tasks. Desktop SVG snapshots already embedded in a display list
//! are prepared with that frame so animated vectors never paint a loading box.

use std::borrow::Cow;
use std::io::Read as _;
use std::sync::Arc;
use std::time::Duration;

use image::{AnimationDecoder as _, DynamicImage, ImageDecoder as _};
use ratatui::layout::Size;
use ratatui_image::picker::Picker;
use ratatui_image::protocol::Protocol;
use ratatui_image::sliced::SlicedProtocol;
use ratatui_image::{FilterType, Resize};

mod avif;
pub(crate) mod color;
mod inline_svg;
pub(crate) mod jpeg_cmyk;
mod svg_color;
mod xml_dtd;
mod yuv;
#[cfg(test)]
pub(crate) use inline_svg::document_svg_data_url_for_navigation;
pub(crate) use inline_svg::{
    begin_document_svg_navigation, cors_image_source, cors_image_target, document_svg_data_url,
    document_svg_geometry_tree, document_svg_image_requests, document_svg_image_target,
    document_svg_image_url, document_svg_navigation, document_svg_revision, is_document_svg_source,
    record_document_svg_image, svg_element_source,
};

/// Hard ceiling on decoded raster dimensions: a small download can still claim
/// to be a gigapixel image.
pub(crate) const MAX_DIMENSION: u32 = 12_000;
/// Decoded-allocation ceiling for AVIF, matching the 512 MiB `max_alloc` that
/// `image::Limits::default()` applies to the `image` codecs.
const MAX_AVIF_BYTES: u64 = 512 * 1024 * 1024;
/// SVG and SVGZ are text formats whose compressed representation can be tiny.
/// Bound the expanded XML before usvg sees it.
pub(crate) const MAX_SVG_BYTES: usize = 16 * 1024 * 1024;
/// A resvg pixmap is four bytes per pixel. Sixteen megapixels caps one SVG
/// rasterization at 64 MiB even if a terminal or document requests a huge box.
const MAX_SVG_PIXELS: u64 = 16 * 1024 * 1024;
const SVG_MIME: &str = "image/svg+xml";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageInfo {
    pub width: u32,
    pub height: u32,
    pub mime: &'static str,
    /// Whether the decoded raster carries any non-opaque pixel (a real
    /// transparency, not merely an alpha channel that is fully 255). Layout's
    /// overlap compositor (layout2 architecture P8) reads this to decide
    /// whether an image painted OVER another must be alpha-composited into one
    /// emission (transparent → the lower image shows through its holes) or can
    /// stay a separate, cheap opaque overwrite. SVG is silhouette-tinted to a
    /// fully opaque duotone, so it reports `false`.
    pub has_alpha: bool,
}

/// Compressed source for a raster animation.  The desktop keeps this bounded
/// separately from its one-current-frame decoded image cache, and constructs a
/// sequential decoder only while the image is visible.  Keeping the encoded
/// source instead of every full-canvas frame is important for GIF/APNG/WebP:
/// their disposal algorithms can make every returned frame canvas-sized even
/// when the source changes only a few pixels.
#[derive(Clone, Debug)]
pub struct GraphicalAnimation {
    bytes: Arc<[u8]>,
    format: AnimatedRasterFormat,
    loop_count_override: Option<AnimationLoopCount>,
    canvas_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnimatedRasterFormat {
    Gif,
    Png,
    WebP,
    /// An AVIF image sequence (AVIF §3).
    Avif,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnimationLoopCount {
    Infinite,
    Finite(u32),
}

impl GraphicalAnimation {
    pub fn encoded_len(&self) -> usize {
        self.bytes.len()
    }

    /// Conservative persistent decoder-canvas estimate. GIF/APNG disposal can
    /// require a current and previous canvas in addition to the emitted frame.
    /// An AV1 decoder keeps up to eight reference frames (AV1 §7.20), for the
    /// colour and any alpha track.
    pub fn decoder_working_set_bytes(&self) -> usize {
        let canvases = match self.format {
            AnimatedRasterFormat::Avif => 6,
            _ => 3,
        };
        self.canvas_bytes.saturating_mul(canvases)
    }

    /// Start one play at its first frame.  Format decoders implement the
    /// normative logical-canvas blend/disposal algorithms; callers only own
    /// presentation timing and loop restarts.
    pub fn decoder(&self) -> Result<GraphicalAnimationDecoder, String> {
        animation_decoder(
            self.format,
            Arc::clone(&self.bytes),
            self.loop_count_override,
        )
    }
}

/// The first display frame and, for a genuine multi-frame resource, its
/// restartable compressed animation source.
#[derive(Debug)]
pub struct DecodedGraphicalImage {
    pub image: crate::render::ImageResource,
    pub animation: Option<GraphicalAnimation>,
    /// Natural hotspot carried by a Windows CUR directory entry. CSS UI 4
    /// uses it when `cursor: url(...)` omits explicit hotspot coordinates.
    pub cursor_hotspot: Option<(u16, u16)>,
}

pub struct GraphicalAnimationFrame {
    pub image: crate::render::ImageResource,
    /// How long this frame is displayed before advancing to the next one.
    pub delay: Duration,
}

/// A single sequential play. `image::Frames` deliberately erases `Send`; the
/// desktop constructs and owns this value exclusively on its one animation
/// worker thread.
pub struct GraphicalAnimationDecoder {
    frames: AnimationFrames,
    loop_count: AnimationLoopCount,
    /// The resource's metadata orientation, applied to every frame.
    orientation: image::metadata::Orientation,
    /// The resource's colour tag, converted to sRGB on every frame (CSS
    /// Color 4 #tagged-images).
    color: Option<Arc<color::Conversion>>,
}

enum AnimationFrames {
    Codec(image::Frames<'static>),
    Avif(Box<avif::Sequence>),
}

impl GraphicalAnimationDecoder {
    pub fn loop_count(&self) -> AnimationLoopCount {
        self.loop_count
    }

    pub fn next_frame(&mut self) -> Result<Option<GraphicalAnimationFrame>, String> {
        let (mut rgba, delay) = match &mut self.frames {
            AnimationFrames::Codec(frames) => {
                let Some(frame) = frames.next() else {
                    return Ok(None);
                };
                let frame = frame.map_err(|error| format!("animation decode: {error}"))?;
                let delay = frame.delay().into();
                (frame.into_buffer(), delay)
            }
            // The sequence converts its own colour while reconstructing.
            AnimationFrames::Avif(sequence) => match sequence.next_frame()? {
                Some(frame) => frame,
                None => return Ok(None),
            },
        };
        if let Some(conversion) = &self.color {
            let width = rgba.width() as usize;
            conversion.apply_rgba8(&mut rgba, width);
        }
        let rgba = oriented_rgba(rgba, self.orientation);
        let has_alpha = rgba.pixels().any(|pixel| pixel[3] < 255);
        Ok(Some(GraphicalAnimationFrame {
            image: crate::render::ImageResource {
                svg_source: None,
                width: rgba.width(),
                height: rgba.height(),
                rgba: Arc::from(rgba.into_raw()),
                has_alpha,
            },
            delay,
        }))
    }
}

/// Whether `image` has any genuinely transparent pixel. A color type without an
/// alpha channel is opaque outright (no scan); otherwise the alpha channel is
/// scanned with an early exit on the first non-opaque pixel — so an opaque RGBA
/// PNG costs a scan that a browser would also pay, and a badge with transparent
/// corners exits almost immediately.
fn image_has_alpha(image: &DynamicImage) -> bool {
    match image {
        DynamicImage::ImageRgba8(buf) => buf.pixels().any(|p| p[3] < 255),
        DynamicImage::ImageLumaA8(buf) => buf.pixels().any(|p| p[1] < 255),
        DynamicImage::ImageRgba16(buf) => buf.pixels().any(|p| p[3] < u16::MAX),
        DynamicImage::ImageLumaA16(buf) => buf.pixels().any(|p| p[1] < u16::MAX),
        DynamicImage::ImageRgba32F(buf) => buf.pixels().any(|p| p[3] < 1.0),
        // Any other variant has no alpha channel — opaque by construction.
        other => other.color().has_alpha() && other.to_rgba8().pixels().any(|p| p[3] < 255),
    }
}

/// How an SVG is recolored to match the UI. We deliberately do NOT honor an
/// SVG's own colors (the same call as not honoring HTML/CSS color — see the
/// cascade notes): a vector is rendered as a SILHOUETTE — its coverage painted
/// in `fg` over `bg` — so a black-on-transparent icon designed for a light page
/// reads cleanly on the cyberpunk canvas instead of vanishing. `fg` is the
/// element's role color (link accent vs. body text); `bg` is the UI background.
/// Only SVG is tinted; raster images keep their pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SvgTint {
    pub fg: [u8; 3],
    pub bg: [u8; 3],
}

/// Replace every pixel's color with the tint, keeping the artwork's coverage:
/// `out = bg·(1-α) + fg·α`, fully opaque. The anti-aliased edges blend into the
/// UI background exactly as the on-screen background does, and the result is a
/// flat duotone (one accent color), never the source art's clashing palette.
fn apply_silhouette(image: DynamicImage, tint: SvgTint) -> DynamicImage {
    let mut rgba = image.to_rgba8();
    for px in rgba.pixels_mut() {
        let a = px[3] as f32 / 255.0;
        for c in 0..3 {
            px[c] = (tint.bg[c] as f32 * (1.0 - a) + tint.fg[c] as f32 * a).round() as u8;
        }
        px[3] = 255;
    }
    DynamicImage::ImageRgba8(rgba)
}

/// Wrap serialized SVG markup as a self-contained `data:` URL. Inline `<svg>`
/// elements are rewritten to `<img src=…>` carrying this (through
/// `document_svg_data_url`, which adds their document context) so they reuse
/// the whole `<img>` decode/cache/reflow/tint pipeline (an inline vector has
/// no URL of its own). base64 keeps the payload safe inside an HTML `src`
/// attribute (the markup is full of `"`/`<`/`>`).
pub(crate) fn svg_data_url(svg: &str) -> String {
    format!(
        "data:image/svg+xml;base64,{}",
        base64_encode(svg.as_bytes())
    )
}

pub(crate) use crate::data_url::decode_data_url;

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64[(n >> 18 & 63) as usize] as char);
        out.push(B64[(n >> 12 & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6 & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// A raster format TRust decodes: one of `image`'s codecs, or AVIF.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RasterFormat {
    Codec(image::ImageFormat),
    Avif,
}

impl RasterFormat {
    fn mime(self) -> &'static str {
        match self {
            Self::Codec(format) => format.to_mime_type(),
            Self::Avif => avif::MIME,
        }
    }
}

fn checked_raster_dimensions(width: u32, height: u32) -> Result<(u32, u32), String> {
    let max_alloc = image::Limits::default().max_alloc.unwrap_or(u64::MAX);
    if width == 0
        || height == 0
        || width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || u64::from(width) * u64::from(height) * 4 > max_alloc
    {
        return Err(String::from("image dimensions exceed the decode limits"));
    }
    Ok((width, height))
}

/// HTML #img-inc, #dom-img-naturalwidth and CSS Images 3 §6.2.
/// Use the final decoder's own bounded header and orientation checks.
/// Never try a full AVIF, cursor or SVG decode on partial input.
pub(crate) fn partial_raster_size(bytes: &[u8]) -> Option<(u32, u32)> {
    use image::ImageFormat::{Bmp, Gif, Jpeg, Png, WebP};
    match raster_format(bytes) {
        Some(RasterFormat::Codec(Png)) => {
            // PNG §11.2.2. IHDR precedes potentially very large ancillary
            // chunks. The image decoder waits for IDAT to check metadata,
            // so use its header reader when those chunks are incomplete.
            // Complete metadata (notably eXIf) always wins when present.
            natural_size(bytes).ok().or_else(|| {
                let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
                let header = decoder.read_header_info().ok()?;
                checked_raster_dimensions(header.width, header.height).ok()
            })
        }
        Some(RasterFormat::Codec(Gif | Jpeg | WebP | Bmp)) => natural_size(bytes).ok(),
        _ => None,
    }
}

/// Identify a raster format from its signature. `image` only recognizes an
/// `avif` major brand; AVIF files may instead list `avif`/`avis` among the
/// compatible brands (see [`avif::sniff`]).
fn raster_format(bytes: &[u8]) -> Option<RasterFormat> {
    match image::guess_format(bytes) {
        Ok(image::ImageFormat::Avif) => Some(RasterFormat::Avif),
        _ if avif::sniff(bytes) => Some(RasterFormat::Avif),
        Ok(format) => Some(RasterFormat::Codec(format)),
        Err(_) => None,
    }
}

fn avif_limits(max_bytes: u64) -> avif::Limits {
    avif::Limits {
        max_dimension: MAX_DIMENSION,
        max_bytes,
    }
}

/// Decode an AVIF image to straight-alpha RGBA within `max_bytes` of pixels.
/// `None` when `bytes` is not AVIF.
pub(crate) fn decode_avif_rgba(
    bytes: &[u8],
    max_bytes: u64,
) -> Option<Result<image::RgbaImage, String>> {
    (raster_format(bytes) == Some(RasterFormat::Avif))
        .then(|| avif::decode(bytes, avif_limits(max_bytes)))
}

/// Whether a raster MIME type names a format TRust can decode.
pub fn raster_mime_supported(mime: &str) -> bool {
    mime.eq_ignore_ascii_case(avif::MIME)
        || image::ImageFormat::from_mime_type(mime).is_some_and(|format| format.reading_enabled())
}

/// Sniff the image format from magic bytes or a bounded SVG/XML prologue.
/// This remains deliberately cheap because HTTP uses it on the UI thread for
/// application/octet-stream responses; full XML validation happens off-thread.
pub fn sniff(bytes: &[u8]) -> Option<&'static str> {
    raster_format(bytes)
        .map(RasterFormat::mime)
        .or_else(|| looks_like_svg(bytes).then_some(SVG_MIME))
}

/// The media type reported for a canvas presentation frame.
pub(crate) const CANVAS_FRAME_MIME: &str = "image/x-trust-canvas-frame";

/// A canvas presentation handed to the terminal image pipeline as raw pixels:
/// a header (magic, a per-process key, width and height as u32 LE, an alpha
/// flag) and straight-alpha RGBA8 rows. The key keeps network or page bytes
/// from ever being taken for a frame: only [`canvas_frame`] can build one.
const CANVAS_FRAME_MAGIC: &[u8; 8] = b"\0TRUSTRF";
const CANVAS_FRAME_HEADER: usize = 8 + 8 + 4 + 4 + 1;

fn canvas_frame_key() -> [u8; 8] {
    static KEY: std::sync::LazyLock<[u8; 8]> = std::sync::LazyLock::new(|| {
        use std::hash::{BuildHasher as _, Hasher as _};
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_usize(&KEY as *const _ as usize);
        hasher.finish().to_le_bytes()
    });
    *KEY
}

/// Packs a canvas presentation for the terminal image pipeline.
pub(crate) fn canvas_frame(width: u32, height: u32, has_alpha: bool, rgba: &[u8]) -> Arc<[u8]> {
    let mut frame = Vec::with_capacity(CANVAS_FRAME_HEADER + rgba.len());
    frame.extend_from_slice(CANVAS_FRAME_MAGIC);
    frame.extend_from_slice(&canvas_frame_key());
    frame.extend_from_slice(&width.to_le_bytes());
    frame.extend_from_slice(&height.to_le_bytes());
    frame.push(u8::from(has_alpha));
    frame.extend_from_slice(rgba);
    frame.into()
}

/// The width, height, alpha flag and pixels of a frame built by [`canvas_frame`].
fn canvas_frame_parts(bytes: &[u8]) -> Option<(u32, u32, bool, &[u8])> {
    let header = bytes.get(..CANVAS_FRAME_HEADER)?;
    if &header[..8] != CANVAS_FRAME_MAGIC || header[8..16] != canvas_frame_key() {
        return None;
    }
    let word = |at: usize| u32::from_le_bytes(header[at..at + 4].try_into().unwrap());
    let (width, height) = (word(16), word(20));
    let pixels = &bytes[CANVAS_FRAME_HEADER..];
    (pixels.len() as u64 == u64::from(width) * u64::from(height) * 4).then_some((
        width,
        height,
        header[24] != 0,
        pixels,
    ))
}

/// The newest presentation of each live canvas, for `canvas:` image keys.
/// Canvases present faster than the terminal loads images, so a key resolves
/// to its canvas's newest frame, never an older one; bounded by canvas count.
static CANVAS_FRAMES: std::sync::Mutex<Vec<CanvasFrameEntry>> = std::sync::Mutex::new(Vec::new());
/// A canvas handle, the generation of its newest frame, and that frame.
type CanvasFrameEntry = (u64, u64, Arc<[u8]>);
const MAX_CANVAS_FRAMES: usize = 64;

/// Registers a canvas presentation and returns its terminal image key.
pub(crate) fn register_canvas_frame(
    handle: u64,
    generation: u64,
    frame: impl FnOnce() -> Arc<[u8]>,
) -> String {
    let mut frames = CANVAS_FRAMES.lock().unwrap_or_else(|e| e.into_inner());
    match frames.iter().position(|(h, _, _)| *h == handle) {
        Some(index) => {
            let (_, newest, _) = frames[index];
            if generation > newest {
                frames.remove(index);
                frames.push((handle, generation, frame()));
            }
        }
        None => {
            if frames.len() >= MAX_CANVAS_FRAMES {
                frames.remove(0);
            }
            frames.push((handle, generation, frame()));
        }
    }
    format!("canvas:{handle:x}/{generation}")
}

/// The newest frame of the canvas a `canvas:` key names.
pub(crate) fn registered_canvas_frame(key: &str) -> Option<Arc<[u8]>> {
    let (handle, _) = key.strip_prefix("canvas:")?.split_once('/')?;
    let handle = u64::from_str_radix(handle, 16).ok()?;
    let frames = CANVAS_FRAMES.lock().unwrap_or_else(|e| e.into_inner());
    frames
        .iter()
        .find(|(h, _, _)| *h == handle)
        .map(|(_, _, frame)| frame.clone())
}

/// Return intrinsic image metadata without exposing an SVG renderer tree to the
/// rest of the app. Raster images retain the existing decode-first behavior;
/// SVG is parsed in secure static mode and reports its CSS-pixel viewport.
pub fn info(bytes: &[u8]) -> Result<ImageInfo, String> {
    if let Some((width, height, has_alpha, _)) = canvas_frame_parts(bytes) {
        return Ok(ImageInfo {
            width,
            height,
            mime: CANVAS_FRAME_MIME,
            has_alpha,
        });
    }
    if raster_format(bytes).is_some() {
        let (image, mime) = decode_raster(bytes)?;
        return Ok(ImageInfo {
            width: image.width(),
            height: image.height(),
            mime,
            has_alpha: image_has_alpha(&image),
        });
    }

    let svg = parse_svg(bytes)?;
    Ok(svg.info)
}

/// HTML #the-object-element. A raster handler must not interpret an SVG
/// response as a bitmap when its MIME metadata selected a non-XML image.
/// SVG Documents go through the XML loader and a separate Window.
pub(crate) fn raster_natural_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if raster_format(bytes).is_none() && cur_hotspot(bytes).is_none() {
        return None;
    }
    natural_size(bytes).ok()
}

/// The natural dimensions of an image resource, without decoding its pixels
/// where the format allows. HTML #img-load and #img-error make an image
/// request completely available once the user agent can determine the image's
/// width and height; it is broken only when the data is so corrupted that they
/// cannot be obtained. This applies `decode`'s format support and size limits,
/// so a resource probed here is also one `decode` presents (damaged pixel data
/// becomes transparent, see `decode_damaged_raster`).
pub fn natural_size(bytes: &[u8]) -> Result<(u32, u32), String> {
    natural_image_size(bytes).map(|size| size.pixels)
}

/// The physical drawing viewport and (for vector images) the actual
/// intrinsic lengths from the very same response. Keep these together
/// even if a different document loads another representation of its URL.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NaturalImageSize {
    pub(crate) pixels: (u32, u32),
    pub(crate) svg: Option<SvgIntrinsic>,
}

fn natural_image_size(bytes: &[u8]) -> Result<NaturalImageSize, String> {
    let raster = |pixels| NaturalImageSize { pixels, svg: None };
    if cur_hotspot(bytes).is_some() {
        let (image, _) = decode_cur(bytes)?;
        return Ok(raster((image.width(), image.height())));
    }
    match raster_format(bytes) {
        Some(RasterFormat::Codec(format)) => {
            use image::ImageDecoder as _;
            let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
            reader.limits(raster_limits());
            let mut decoder = reader
                .into_decoder()
                .map_err(|error| format!("decode: {error}"))?;
            let (width, height) = decoder.dimensions();
            // CSS Images 3: natural dimensions follow the metadata rotation.
            let transposed = decoder.orientation().is_ok_and(orientation_transposes);
            let (width, height) = if transposed {
                (height, width)
            } else {
                (width, height)
            };
            checked_raster_dimensions(width, height).map(raster)
        }
        Some(RasterFormat::Avif) => {
            let image = avif::decode(bytes, avif_limits(MAX_AVIF_BYTES))?;
            Ok(raster((image.width(), image.height())))
        }
        None => {
            let svg = parse_svg(bytes)?;
            Ok(NaturalImageSize {
                pixels: (svg.info.width, svg.info.height),
                svg: Some(svg.intrinsic),
            })
        }
    }
}

/// Decode raw bytes into pixels, returning the detected MIME type too.
/// Animated raster formats decode to their first frame. SVG uses its intrinsic
/// viewport, reduced when necessary to stay inside the pixmap allocation cap.
/// Viewer and inline-image callers should prefer encode_bytes so SVG is
/// rasterized at the actual terminal box instead of this intrinsic fallback.
pub fn decode(bytes: &[u8]) -> Result<(DynamicImage, &'static str), String> {
    if cur_hotspot(bytes).is_some() {
        return decode_cur(bytes);
    }
    if raster_format(bytes).is_some() {
        return decode_raster(bytes);
    }

    let svg = parse_svg(bytes)?;
    let image = rasterize_svg(&svg.tree, svg.info.width, svg.info.height, false)?;
    Ok((image, SVG_MIME))
}

pub(crate) const MAX_ICON_BYTES: usize = 4 * 1024 * 1024;

/// HTML #rel-icon, MIME Sniffing #sniffing-in-an-image-context.
/// Use raw device pixels and never retain the original network response.
/// Rasterize vector artwork directly at the requested dimensions.
pub(crate) fn decode_tab_icon(
    mime: &str,
    bytes: &[u8],
    size: u32,
) -> Option<crate::render::TabIcon> {
    if bytes.is_empty() || bytes.len() > MAX_ICON_BYTES || !(1..=128).contains(&size) {
        return None;
    }
    let essence = mime.split(';').next()?.trim_ascii();
    let image = if essence.eq_ignore_ascii_case("image/svg+xml") {
        let svg = parse_svg_at_size(bytes, Some((size as f32, size as f32))).ok()?;
        rasterize_svg(&svg.tree, size, size, false).ok()?
    } else {
        if essence.eq_ignore_ascii_case("text/xml")
            || essence.eq_ignore_ascii_case("application/xml")
            || essence
                .get(essence.len().saturating_sub(4)..)
                .is_some_and(|s| s.eq_ignore_ascii_case("+xml"))
            || raster_format(bytes).is_none() && cur_hotspot(bytes).is_none()
        {
            return None;
        }
        let image = decode(bytes).ok()?.0;
        if image.width() == size && image.height() == size {
            image
        } else {
            image.resize(size, size, image::imageops::FilterType::Triangle)
        }
    };
    Some(crate::render::TabIcon::new(crate::render::ImageResource {
        svg_source: None,
        width: image.width(),
        height: image.height(),
        has_alpha: image_has_alpha(&image),
        rgba: Arc::from(image.into_rgba8().into_raw()),
    }))
}

/// Decode an HTML/CSS image into the renderer-neutral resource format. Raster
/// formats keep their decoded alpha; SVG remains on the existing secure resvg
/// static-image path, retaining its source for rasterization at paint size. No terminal
/// tinting, cell sizing, or graphics protocol enters this path.
pub fn decode_graphical(bytes: &[u8]) -> Result<crate::render::ImageResource, String> {
    let (image, mime) = decode(bytes)?;
    let has_alpha = image_has_alpha(&image);
    let rgba = image.into_rgba8();
    Ok(crate::render::ImageResource {
        svg_source: (mime == SVG_MIME).then(|| Arc::from(bytes)),
        width: rgba.width(),
        height: rgba.height(),
        rgba: Arc::from(rgba.into_raw()),
        has_alpha,
    })
}

/// Decode a fetched HTML/CSS image and publish the intrinsic metadata that
/// layout cannot obtain from an external resource URL alone.
///
/// SVG 2 §8.12 requires an outer `viewBox` to provide an intrinsic aspect
/// ratio while `auto`/percentage root dimensions provide no intrinsic width
/// or height. Keeping that distinction beside the decoded resource prevents
/// the SVG renderer's concrete fallback bitmap size from masquerading as an
/// intrinsic size during the subsequent CSS replaced-element layout pass.
pub fn decode_graphical_for_source(
    source: &str,
    bytes: &[u8],
) -> Result<crate::render::ImageResource, String> {
    let image = decode_graphical(bytes)?;
    record_svg_intrinsic_metadata(source, bytes);
    Ok(image)
}

/// Prepare a self-contained SVG snapshot without network or worker scheduling.
/// Native presentation uses this before drawing a new inline-SVG frame; routing
/// each changed path through the asynchronous image loader would insert a
/// loading rectangle between animation frames. Other resource types return
/// `None` and retain their ordinary asynchronous loading lifecycle.
pub fn decode_graphical_svg_data_url(
    source: &str,
) -> Option<Result<crate::render::ImageResource, String>> {
    let (metadata, _) = source.strip_prefix("data:")?.split_once(',')?;
    if !metadata.split(';').next()?.eq_ignore_ascii_case(SVG_MIME) {
        return None;
    }
    // Bound even a fully percent-escaped payload before allocating its decode.
    // The SVG parser separately enforces the expanded XML and raster limits.
    if source.len() > MAX_SVG_BYTES * 4 {
        return Some(Err(String::from("SVG data URL exceeds the source limit")));
    }
    Some(
        decode_data_url(source)
            .ok_or_else(|| String::from("invalid SVG data URL"))
            .and_then(|bytes| decode_graphical_for_source(source, &bytes)),
    )
}

/// Decode the first presentation frame and retain a restartable source when
/// the resource has at least two frames. This is the desktop `<img>` path;
/// terminal protocols intentionally continue to use the static first frame
/// because updating sixel/Kitty encodings would require a different renderer
/// contract.
///
/// HTML §4.8.4.3 says image resources should honor their animation. GIF89a
/// §23, PNG 3 §11.3.6, and the WebP Container Specification's “Animation” and
/// “Canvas Assembly from Frames” sections define per-frame delay and logical
/// canvas disposal. The `image` format decoders implement that assembly and
/// yield complete straight-alpha canvases, which keeps this layer from
/// accidentally reinterpreting format-specific disposal state.
pub fn decode_graphical_image_for_source(
    source: &str,
    bytes: impl Into<Arc<[u8]>>,
) -> Result<DecodedGraphicalImage, String> {
    let bytes: Arc<[u8]> = bytes.into();
    let cursor_hotspot = cur_hotspot(&bytes);
    let animated_format = match raster_format(&bytes) {
        Some(RasterFormat::Codec(format)) => animated_raster_format(format),
        Some(RasterFormat::Avif) => Some(AnimatedRasterFormat::Avif),
        None => None,
    };
    if let Some(format) = animated_format {
        let mut animation = GraphicalAnimation {
            bytes: Arc::clone(&bytes),
            format,
            // GIF89a ends at its Trailer and defines no looping control. The
            // widespread NETSCAPE application extension is optional; in its
            // absence the standards-correct play count is one. `image` cannot
            // distinguish absent from its zero/infinite sentinel, so retain
            // the distinction from the parsed data stream here.
            loop_count_override: (format == AnimatedRasterFormat::Gif)
                .then(|| gif_loop_count(bytes.as_ref())),
            canvas_bytes: 0,
        };
        if animation_declared(format, Arc::clone(&animation.bytes))?
            && let Ok(mut decoder) = animation.decoder()
            && let Ok(Some(first)) = decoder.next_frame()
        {
            // A one-frame GIF/APNG is still a useful static image, but keeping
            // its compressed source and waking the scheduler can never change
            // the presentation. Peek once and retain only genuine animations.
            let animation = match decoder.next_frame() {
                Ok(Some(_)) => {
                    animation.canvas_bytes = first.image.rgba.len();
                    Some(animation)
                }
                Ok(None) | Err(_) => None,
            };
            record_svg_intrinsic_metadata(source, &bytes);
            return Ok(DecodedGraphicalImage {
                image: first.image,
                animation,
                cursor_hotspot,
            });
        }
    }

    let image = decode_graphical_for_source(source, bytes.as_ref())?;
    Ok(DecodedGraphicalImage {
        image,
        animation: None,
        cursor_hotspot,
    })
}

fn animated_raster_format(format: image::ImageFormat) -> Option<AnimatedRasterFormat> {
    match format {
        image::ImageFormat::Gif => Some(AnimatedRasterFormat::Gif),
        image::ImageFormat::Png => Some(AnimatedRasterFormat::Png),
        image::ImageFormat::WebP => Some(AnimatedRasterFormat::WebP),
        _ => None,
    }
}

pub(crate) fn raster_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits
}

fn animation_declared(format: AnimatedRasterFormat, bytes: Arc<[u8]>) -> Result<bool, String> {
    if format == AnimatedRasterFormat::Avif {
        // An image sequence of two or more samples; the file's primary item
        // or first sample is otherwise its still image.
        return Ok(avif::Sequence::open(bytes, avif_limits(MAX_AVIF_BYTES))?.is_some());
    }
    let cursor = std::io::Cursor::new(bytes);
    match format {
        // GIF89a has no stream-level animation bit. Multiple table-based image
        // blocks are the animation, so the bounded frame peek above decides.
        AnimatedRasterFormat::Gif => Ok(true),
        AnimatedRasterFormat::Png => {
            let decoder = image::codecs::png::PngDecoder::with_limits(cursor, raster_limits())
                .map_err(|error| format!("PNG animation header: {error}"))?;
            decoder
                .is_apng()
                .map_err(|error| format!("PNG animation header: {error}"))
        }
        AnimatedRasterFormat::WebP => {
            let decoder = image::codecs::webp::WebPDecoder::new(cursor)
                .map_err(|error| format!("WebP animation header: {error}"))?;
            let (width, height) = decoder.dimensions();
            if width > MAX_DIMENSION || height > MAX_DIMENSION {
                return Err(format!(
                    "image dimensions {width}x{height} exceed {MAX_DIMENSION}px cap"
                ));
            }
            Ok(decoder.has_animation())
        }
        AnimatedRasterFormat::Avif => unreachable!("handled above"),
    }
}

fn animation_loop_count(loop_count: image::metadata::LoopCount) -> AnimationLoopCount {
    match loop_count {
        image::metadata::LoopCount::Infinite => AnimationLoopCount::Infinite,
        image::metadata::LoopCount::Finite(count) => AnimationLoopCount::Finite(count.get()),
    }
}

/// Read the de-facto NETSCAPE/ANIMEXTS loop application extension without
/// searching arbitrary compressed image bytes for a magic substring. GIF89a
/// §26 makes application data a properly framed extension; walking those
/// blocks also lets absence retain the base format's one-pass behavior.
fn gif_loop_count(bytes: &[u8]) -> AnimationLoopCount {
    fn skip_sub_blocks(bytes: &[u8], position: &mut usize) -> bool {
        loop {
            let Some(&length) = bytes.get(*position) else {
                return false;
            };
            *position += 1;
            if length == 0 {
                return true;
            }
            let Some(next) = position.checked_add(usize::from(length)) else {
                return false;
            };
            if next > bytes.len() {
                return false;
            }
            *position = next;
        }
    }

    if bytes.len() < 13 || !matches!(&bytes[..6], b"GIF87a" | b"GIF89a") {
        return AnimationLoopCount::Finite(1);
    }
    let packed = bytes[10];
    let global_table = if packed & 0x80 != 0 {
        3usize << (usize::from(packed & 0x07) + 1)
    } else {
        0
    };
    let Some(mut position) = 13usize.checked_add(global_table) else {
        return AnimationLoopCount::Finite(1);
    };

    while let Some(&marker) = bytes.get(position) {
        position += 1;
        match marker {
            0x3b => break, // Trailer
            0x2c => {
                // Image Descriptor, optional local color table, LZW code size,
                // then data sub-blocks.
                let Some(descriptor_end) = position.checked_add(9) else {
                    break;
                };
                if descriptor_end > bytes.len() {
                    break;
                }
                let image_packed = bytes[position + 8];
                position = descriptor_end;
                if image_packed & 0x80 != 0 {
                    let table = 3usize << (usize::from(image_packed & 0x07) + 1);
                    let Some(next) = position.checked_add(table) else {
                        break;
                    };
                    position = next;
                }
                if position >= bytes.len() {
                    break;
                }
                position += 1;
                if !skip_sub_blocks(bytes, &mut position) {
                    break;
                }
            }
            0x21 => {
                let Some(&label) = bytes.get(position) else {
                    break;
                };
                position += 1;
                if label != 0xff {
                    if !skip_sub_blocks(bytes, &mut position) {
                        break;
                    }
                    continue;
                }

                let Some(&identifier_len) = bytes.get(position) else {
                    break;
                };
                position += 1;
                let Some(identifier_end) = position.checked_add(usize::from(identifier_len)) else {
                    break;
                };
                let Some(identifier) = bytes.get(position..identifier_end) else {
                    break;
                };
                position = identifier_end;
                let recognized = matches!(identifier, b"NETSCAPE2.0" | b"ANIMEXTS1.0");
                while let Some(&length) = bytes.get(position) {
                    position += 1;
                    if length == 0 {
                        break;
                    }
                    let Some(end) = position.checked_add(usize::from(length)) else {
                        return AnimationLoopCount::Finite(1);
                    };
                    let Some(data) = bytes.get(position..end) else {
                        return AnimationLoopCount::Finite(1);
                    };
                    if recognized && data.len() >= 3 && data[0] == 1 {
                        let count = u16::from_le_bytes([data[1], data[2]]);
                        return if count == 0 {
                            AnimationLoopCount::Infinite
                        } else {
                            AnimationLoopCount::Finite(u32::from(count))
                        };
                    }
                    position = end;
                }
            }
            _ => break,
        }
    }
    AnimationLoopCount::Finite(1)
}

fn animation_decoder(
    format: AnimatedRasterFormat,
    bytes: Arc<[u8]>,
    loop_count_override: Option<AnimationLoopCount>,
) -> Result<GraphicalAnimationDecoder, String> {
    let codec = match format {
        AnimatedRasterFormat::Gif => image::ImageFormat::Gif,
        AnimatedRasterFormat::Png => image::ImageFormat::Png,
        AnimatedRasterFormat::WebP => image::ImageFormat::WebP,
        AnimatedRasterFormat::Avif => {
            let sequence = avif::Sequence::open(bytes, avif_limits(MAX_AVIF_BYTES))?
                .ok_or("AVIF file has no image sequence")?;
            let loop_count = sequence
                .plays()
                .map_or(AnimationLoopCount::Infinite, AnimationLoopCount::Finite);
            return Ok(GraphicalAnimationDecoder {
                frames: AnimationFrames::Avif(Box::new(sequence)),
                loop_count,
                orientation: image::metadata::Orientation::NoTransforms,
                color: None,
            });
        }
    };
    let orientation = metadata_orientation(&bytes, codec);
    match format {
        AnimatedRasterFormat::Gif => {
            let mut decoder =
                image::codecs::gif::GifDecoder::new(std::io::Cursor::new(Arc::clone(&bytes)))
                    .map_err(|error| format!("GIF animation header: {error}"))?;
            decoder
                .set_limits(raster_limits())
                .map_err(|error| format!("GIF animation limits: {error}"))?;
            let loop_count =
                loop_count_override.unwrap_or_else(|| animation_loop_count(decoder.loop_count()));
            // GIF carries an ICC profile in an `ICCRGBG1` application
            // extension before its first image.
            let color = raster_color(&bytes, codec, decoder.icc_profile().ok().flatten());
            Ok(GraphicalAnimationDecoder {
                frames: AnimationFrames::Codec(decoder.into_frames()),
                loop_count,
                orientation,
                color,
            })
        }
        AnimatedRasterFormat::Png => {
            let decoder = image::codecs::png::PngDecoder::with_limits(
                std::io::Cursor::new(Arc::clone(&bytes)),
                raster_limits(),
            )
            .map_err(|error| format!("PNG animation header: {error}"))?;
            let decoder = decoder
                .apng()
                .map_err(|error| format!("PNG animation: {error}"))?;
            let loop_count = animation_loop_count(decoder.loop_count());
            // PNG 3: the colour chunks apply to every frame (fdAT included).
            let color = raster_color(&bytes, codec, None);
            Ok(GraphicalAnimationDecoder {
                frames: AnimationFrames::Codec(decoder.into_frames()),
                loop_count,
                orientation,
                color,
            })
        }
        AnimatedRasterFormat::WebP => {
            let mut decoder =
                image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(Arc::clone(&bytes)))
                    .map_err(|error| format!("WebP animation header: {error}"))?;
            let (width, height) = decoder.dimensions();
            if width > MAX_DIMENSION || height > MAX_DIMENSION {
                return Err(format!(
                    "image dimensions {width}x{height} exceed {MAX_DIMENSION}px cap"
                ));
            }
            // WebP Container Specification, “Canvas Assembly from Frames”:
            // each loop begins with the ANIM background *or an
            // application-defined color*, and a disposal method of 1 fills
            // the previous frame rectangle with that same color. HTML image
            // resources use a transparent canvas, so make transparent black
            // explicit; leaving the decoder's optional background unset turns
            // disposal into a no-op and accumulates subframes as ghost trails.
            decoder
                .set_background_color(image::Rgba([0, 0, 0, 0]))
                .map_err(|error| format!("WebP animation background: {error}"))?;
            let loop_count = animation_loop_count(decoder.loop_count());
            let color = raster_color(&bytes, codec, decoder.icc_profile().ok().flatten());
            Ok(GraphicalAnimationDecoder {
                frames: AnimationFrames::Codec(decoder.into_frames()),
                loop_count,
                orientation,
                color,
            })
        }
        AnimatedRasterFormat::Avif => unreachable!("returned above"),
    }
}

/// The conversion of a raster image's tagged samples to sRGB (CSS Color 4
/// #tagged-images): PNG's colour chunks by their PNG 3 priority, otherwise
/// the embedded ICC profile the decoder reports. `None` for untagged or
/// sRGB images, and for invalid tags.
fn raster_color(
    bytes: &[u8],
    format: image::ImageFormat,
    icc: Option<Vec<u8>>,
) -> Option<Arc<color::Conversion>> {
    let tag = match format {
        image::ImageFormat::Png => color::png_tag(bytes),
        _ => color::icc_tag(icc),
    }?;
    color::conversion(&tag)
}

pub(crate) fn cur_hotspot(bytes: &[u8]) -> Option<(u16, u16)> {
    (bytes.len() >= 14 && bytes[..4] == [0, 0, 2, 0] && bytes[4..6] != [0, 0]).then(|| {
        (
            u16::from_le_bytes([bytes[10], bytes[11]]),
            u16::from_le_bytes([bytes[12], bytes[13]]),
        )
    })
}

pub(crate) fn decode_cur(bytes: &[u8]) -> Result<(DynamicImage, &'static str), String> {
    // ICO and CUR share the same directory/image representation; CUR replaces
    // the planes/bit-depth fields with hotspot coordinates. `image`'s bounded
    // ICO decoder intentionally accepts both directory variants but its magic
    // sniffer only recognizes ICO, so select it explicitly here.
    let decoder = image::codecs::ico::IcoDecoder::new(std::io::Cursor::new(bytes))
        .map_err(|error| format!("cursor header: {error}"))?;
    let (width, height) = decoder.dimensions();
    if width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(format!(
            "image dimensions {width}x{height} exceed {MAX_DIMENSION}px cap"
        ));
    }
    DynamicImage::from_decoder(decoder)
        .map(|image| (image, "image/x-icon"))
        .map_err(|error| format!("cursor decode: {error}"))
}

fn decode_raster(bytes: &[u8]) -> Result<(DynamicImage, &'static str), String> {
    let format = match raster_format(bytes) {
        Some(RasterFormat::Codec(format)) => format,
        Some(RasterFormat::Avif) => {
            let image = avif::decode(bytes, avif_limits(MAX_AVIF_BYTES))?;
            return Ok((DynamicImage::ImageRgba8(image), avif::MIME));
        }
        None => return Err(String::from("unrecognized image format")),
    };
    let mime = format.to_mime_type();
    // A CMYK JPEG tagged with a CMYK profile is colour managed from its raw
    // samples; every other JPEG, and any it cannot convert, decodes below.
    if format == image::ImageFormat::Jpeg
        && let Some(image) = jpeg_cmyk::decode(
            bytes,
            MAX_DIMENSION,
            image::Limits::default().max_alloc.unwrap_or(u64::MAX),
            false,
        )
    {
        let mut image = DynamicImage::ImageRgb8(image);
        image.apply_orientation(metadata_orientation(bytes, format));
        return Ok((image, mime));
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    reader.limits(raster_limits());
    let mut orientation = image::metadata::Orientation::NoTransforms;
    let mut icc = None;
    let decoded = reader
        .into_decoder()
        .and_then(|mut decoder| {
            use image::ImageDecoder as _;
            orientation = decoder.orientation().unwrap_or(orientation);
            icc = decoder.icc_profile().ok().flatten();
            DynamicImage::from_decoder(decoder)
        })
        .map_err(|error| format!("decode: {error}"));
    let mut image = match decoded {
        Ok(image) => image,
        // HTML #img-error: an image is broken only when it is corrupted so
        // fatally that its dimensions cannot be obtained. Otherwise it is
        // completely available (the load event fires) and presents the pixel
        // data that decoded, with the rest transparent.
        Err(error) => decode_damaged_raster(bytes, format).ok_or(error)?,
    };
    image.apply_orientation(orientation);
    if let Some(conversion) = raster_color(bytes, format, icc) {
        image = conversion.apply_image(image);
    }
    Ok((image, mime))
}

/// CSS Images 3 #the-image-orientation: `from-image`, the initial value,
/// rotates and flips an image as its metadata (EXIF in JPEG APP1, PNG eXIf
/// or the WebP EXIF chunk) specifies, and "all CSS layout and rendering
/// processes use the image after rotation", natural dimensions included.
/// TRust does not offer the optional `none` and `<angle>` values (the
/// property is not a supported declaration), so every image is oriented.
fn metadata_orientation(bytes: &[u8], format: image::ImageFormat) -> image::metadata::Orientation {
    use image::ImageDecoder as _;
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    reader.limits(raster_limits());
    reader
        .into_decoder()
        .ok()
        .and_then(|mut decoder| decoder.orientation().ok())
        .unwrap_or(image::metadata::Orientation::NoTransforms)
}

/// Whether `orientation` exchanges an image's width and height.
fn orientation_transposes(orientation: image::metadata::Orientation) -> bool {
    use image::metadata::Orientation::*;
    matches!(
        orientation,
        Rotate90 | Rotate270 | Rotate90FlipH | Rotate270FlipH
    )
}

fn oriented_rgba(
    rgba: image::RgbaImage,
    orientation: image::metadata::Orientation,
) -> image::RgbaImage {
    if orientation == image::metadata::Orientation::NoTransforms {
        return rgba;
    }
    let mut image = DynamicImage::ImageRgba8(rgba);
    image.apply_orientation(orientation);
    image.into_rgba8()
}

/// The presentable image of a raster whose header decodes but whose pixel
/// data does not, or None when its dimensions cannot be obtained either.
fn decode_damaged_raster(bytes: &[u8], format: image::ImageFormat) -> Option<DynamicImage> {
    match format {
        image::ImageFormat::Png => return decode_damaged_png(bytes),
        image::ImageFormat::Gif => return decode_damaged_gif(bytes),
        // The JPEG decoder is tolerant and presents truncated scans itself;
        // the remaining decoders yield no partial output.
        _ => {}
    }
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    reader.limits(raster_limits());
    let (width, height) = reader.into_dimensions().ok()?;
    transparent_raster(width, height)
}

/// A fully transparent image, within the raster decode limits.
fn transparent_raster(width: u32, height: u32) -> Option<DynamicImage> {
    let max_alloc = image::Limits::default().max_alloc.unwrap_or(u64::MAX);
    (width > 0
        && height > 0
        && width <= MAX_DIMENSION
        && height <= MAX_DIMENSION
        && u64::from(width) * u64::from(height) * 4 <= max_alloc)
        .then(|| DynamicImage::ImageRgba8(image::RgbaImage::new(width, height)))
}

/// Decode a GIF whose image data is damaged: the first frame's decoded rows
/// on its logical screen, the remainder transparent.
fn decode_damaged_gif(bytes: &[u8]) -> Option<DynamicImage> {
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    let mut decoder = options.read_info(std::io::Cursor::new(bytes)).ok()?;
    let (width, height) = (u32::from(decoder.width()), u32::from(decoder.height()));
    let DynamicImage::ImageRgba8(mut canvas) = transparent_raster(width, height)? else {
        return None;
    };
    let Ok(Some(frame)) = decoder.next_frame_info() else {
        return Some(DynamicImage::ImageRgba8(canvas));
    };
    let (left, top) = (u32::from(frame.left), u32::from(frame.top));
    let (frame_width, frame_height) = (u32::from(frame.width), u32::from(frame.height));
    if transparent_raster(frame_width, frame_height).is_none() {
        return Some(DynamicImage::ImageRgba8(canvas));
    }
    let mut pixels = vec![0; decoder.buffer_size()];
    // A decoding error leaves the rows decoded before it in the buffer.
    let _ = decoder.read_into_buffer(&mut pixels);
    for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
        let (x, y) = (index as u32 % frame_width, index as u32 / frame_width);
        if left + x < width && top + y < height {
            canvas.put_pixel(left + x, top + y, image::Rgba(*pixel));
        }
    }
    Some(DynamicImage::ImageRgba8(canvas))
}

/// Decode a PNG whose image data is damaged: rows decoded before the damage
/// keep their pixels and the remainder is transparent. Every output carries
/// an alpha channel, so undecoded (zero) samples are transparent.
fn decode_damaged_png(bytes: &[u8]) -> Option<DynamicImage> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;
    let (width, height) = (reader.info().width, reader.info().height);
    let DynamicImage::ImageRgba8(blank) = transparent_raster(width, height)? else {
        return None;
    };
    let mut buffer = vec![0; reader.output_buffer_size()?];
    // A decoding error leaves the rows decoded before it in the buffer.
    let _ = reader.next_frame(&mut buffer);
    let (color, depth) = reader.output_color_type();
    if depth != png::BitDepth::Eight {
        return Some(DynamicImage::ImageRgba8(blank));
    }
    let rows = height as usize;
    let image = match color {
        png::ColorType::Rgba if buffer.len() >= width as usize * rows * 4 => {
            buffer.truncate(width as usize * rows * 4);
            image::RgbaImage::from_raw(width, height, buffer)?
        }
        png::ColorType::GrayscaleAlpha if buffer.len() >= width as usize * rows * 2 => {
            buffer.truncate(width as usize * rows * 2);
            DynamicImage::ImageLumaA8(image::GrayAlphaImage::from_raw(width, height, buffer)?)
                .to_rgba8()
        }
        _ => blank,
    };
    Some(DynamicImage::ImageRgba8(image))
}

/// Parse a top-level SVG in the SVG 2 secure static processing mode used for
/// image resources: scripting/animation are absent in usvg, and our resolver
/// permits embedded data URLs but rejects every external string reference.
/// This is also used for the deliberately static standalone image viewer.
/// Inline SVG serialized by the DOM carries a marker for its host document's
/// context instead: document fonts and the document images it references.
struct SvgImage {
    intrinsic: SvgIntrinsic,
    space: u8,
    tree: resvg::usvg::Tree,
    info: ImageInfo,
}

fn parse_svg(bytes: &[u8]) -> Result<SvgImage, String> {
    parse_svg_at_size(bytes, None)
}

fn parse_svg_at_size(bytes: &[u8], viewport: Option<(f32, f32)>) -> Result<SvgImage, String> {
    parse_svg_at_size_with(bytes, viewport, false)
}

/// [`parse_svg_at_size`]; `stretch` treats the root's `preserveAspectRatio`
/// as `none`, as an SVG `image` element requires of the SVG it embeds (SVG 2
/// embedded.html #ImageElement, svgwg c403ca46ad04).
fn parse_svg_at_size_with(
    bytes: &[u8],
    viewport: Option<(f32, f32)>,
    stretch: bool,
) -> Result<SvgImage, String> {
    parse_svg_for_space(bytes, |_| viewport, stretch, false)
}

/// An SVG source for a canvas or ImageBitmap keeps CSS Color 4 paints in
/// the wider display gamut. The same static-document limits apply.
pub(crate) fn decode_canvas_svg(bytes: &[u8]) -> Option<Result<(image::RgbaImage, u8), String>> {
    if !looks_like_svg(bytes) {
        return None;
    }
    Some(
        parse_svg_for_space(bytes, |_| None, false, true).and_then(|svg| {
            let pixels = rasterize_svg(&svg.tree, svg.info.width, svg.info.height, false)?;
            Ok((pixels.into_rgba8(), svg.space))
        }),
    )
}

/// HTML #dom-createImageBitmap. Keep vector data until the source
/// rectangle and destination dimensions are known. A resize of a
/// naturally sized SVG changes sampling density, not its CSS viewport.
pub(crate) struct BitmapSvg(SvgImage);

impl BitmapSvg {
    pub(crate) fn parse(bytes: &[u8], element_size: Option<(u32, u32)>) -> Option<Self> {
        // CSS Images 3 #natural-dimensions includes a natural aspect
        // ratio even when an SVG has no fixed width or height.
        let no_dimensions =
            |s: SvgIntrinsic| s.width.is_none() && s.height.is_none() && s.ratio.is_none();
        let viewport = |s: SvgIntrinsic| {
            // A viewBox supplies a ratio but no pixel grid for a crop.
            // With two explicit resize options, use that rectangle as
            // the default object size (HTML #dom-createimagebitmap,
            // CSS Images 3 #default-sizing, SVG 2 #Sizing). Keep the
            // natural pixel grid whenever the image supplies a length.
            if s.width.is_none() && s.height.is_none() {
                element_size.map(|(w, h)| contain_viewport(w as f32, h as f32, s.ratio))
            } else {
                None
            }
        };
        let svg = parse_svg_for_space(bytes, viewport, false, true).ok()?;
        let intrinsic = svg.intrinsic;
        // A Blob supplies no element sizing context. A zero natural
        // dimension also fails the image usability check.
        if (no_dimensions(intrinsic) && element_size.is_none())
            || intrinsic.width == Some(0.)
            || intrinsic.height == Some(0.)
        {
            return None;
        }
        Some(Self(svg))
    }

    pub(crate) fn size(&self) -> (u32, u32) {
        (self.0.info.width, self.0.info.height)
    }

    pub(crate) fn rasterize(
        self,
        source: (i64, i64, u32, u32),
        output: (u32, u32),
    ) -> Option<(image::RgbaImage, u8)> {
        // HTML #cropped-to-the-source-rectangle-with-formatting puts the
        // source on transparent black. Never expose overflow outside its
        // viewport when a requested crop extends past the image edges.
        let (x, y, w, h) = source;
        let (iw, ih) = self.size();
        let (width, height) = bounded_svg_size(output.0, output.1);
        let mut pixmap = tiny_skia::Pixmap::new(width, height)?;
        let left = x.max(0);
        let top = y.max(0);
        let right = (x + i64::from(w)).min(i64::from(iw));
        let bottom = (y + i64::from(h)).min(i64::from(ih));
        if left < right && top < bottom {
            let tree = self.0.tree;
            let sx = width as f32 / w as f32;
            let sy = height as f32 / h as f32;
            let transform = tiny_skia::Transform::from_row(
                iw as f32 / tree.size().width() * sx,
                0.,
                0.,
                ih as f32 / tree.size().height() * sy,
                -(x as f32) * sx,
                -(y as f32) * sy,
            );
            resvg::render(&tree, transform, &mut pixmap.as_mut());
            if left != x || right - left != i64::from(w) || top != y || bottom - top != i64::from(h)
            {
                let edge = |start: i64, end: i64, n: u32, d: u32| -> usize {
                    (((end - start) as f64 * f64::from(n) / f64::from(d)).round() as usize)
                        .min(n as usize)
                };
                let columns = edge(x, left, width, w)..edge(x, right, width, w);
                let rows = edge(y, top, height, h)..edge(y, bottom, height, h);
                for (index, row) in pixmap
                    .data_mut()
                    .chunks_exact_mut(width as usize * 4)
                    .enumerate()
                {
                    if rows.contains(&index) {
                        row[..columns.start * 4].fill(0);
                        row[columns.end * 4..].fill(0);
                    } else {
                        row.fill(0);
                    }
                }
            }
        }
        Some((
            image::RgbaImage::from_raw(width, height, pixmap.take_demultiplied())?,
            self.0.space,
        ))
    }
}

fn parse_svg_for_space(
    bytes: &[u8],
    viewport: impl FnOnce(SvgIntrinsic) -> Option<(f32, f32)>,
    stretch: bool,
    wide: bool,
) -> Result<SvgImage, String> {
    let data = bounded_svg_data(bytes)?;
    let text = std::str::from_utf8(&data).map_err(|_| String::from("SVG is not UTF-8"))?;
    let text = svg_without_doctype(text)?;
    let xml = resvg::usvg::roxmltree::Document::parse(text.as_ref())
        .map_err(|e| format!("svg XML parse: {e}"))?;
    let root = xml.root_element();
    if root.tag_name().name() != "svg" {
        return Err(String::from("SVG document root is not <svg>"));
    }

    // CSS Images default sizing for a replaced image: natural dimensions come
    // from definite root width/height; a viewBox contributes a natural ratio;
    // missing dimensions use the 300x150 default object size constrained by
    // that ratio. Wrapping the original root in that concrete viewport also
    // prevents usvg's no-viewBox fallback from shrinking to the artwork bbox.
    // CSS Values 4 #font-relative-lengths: `em` on the root's own width and
    // height is the root's computed font-size.
    let (declared_font_size, intrinsic) = svg_root_style(root, &xml);
    let viewport = viewport(intrinsic);
    // A zero intrinsic length is real for HTML sizing but cannot be
    // used as an allocation dimension. The root retains the zero value.
    let width = intrinsic.width.filter(|w| *w > 0.);
    let height = intrinsic.height.filter(|h| *h > 0.);
    let ratio = intrinsic.ratio;
    let natural = width.zip(height);
    let (width, height) = concrete_object_size(width, height, ratio)?;
    let (width, height) = viewport.unwrap_or((width, height));
    let original_root = &text[root.range()];
    let mut edits = Vec::new();
    let space = svg_color::paints(&text, root, wide, &mut edits);
    let name_end = root.range().start
        + original_root
            .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
            .unwrap_or(4);
    // usvg honors root CSS over presentation attributes as well. A declared
    // root font-size is carried as the computed px value resolved above, so
    // `em` inside the document agrees with the root's size.
    let mut root_style = declared_font_size
        .map(|size| format!("font-size:{size}px!important;"))
        .unwrap_or_default();
    if viewport.is_some() {
        // CSS Images 3 #object-negotiation passes the concrete object size to
        // SVG. SVG 2 #ViewportSpace / #ComputingAViewportsTransform then apply
        // viewBox and preserveAspectRatio inside that viewport. Do not stretch
        // a bitmap rendered at the 300x150 default object size.
        for (name, value) in [("width", width), ("height", height)] {
            if let Some(attr) = root
                .attributes()
                .find(|a| a.name() == name && a.namespace().is_none())
            {
                edits.push((attr.range(), format!("{name}=\"{value}\"")));
            } else {
                edits.push((name_end..name_end, format!(" {name}=\"{value}\"")));
            }
        }
        // An image document without a viewBox still scales to the concrete
        // object size: CSS Images 3 #object-negotiation step 3 lets the object
        // adjust itself, and engines synthesize `viewBox="0 0 w h"` from the
        // natural dimensions for an SVG document used as an image (Blink and
        // Gecko `ShouldSynthesizeViewBox`). Without it the artwork would be
        // drawn at natural scale and clipped to the box. A specified viewBox,
        // including a zero-sized one that disables rendering (SVG 2 #ViewBoxAttribute),
        // is kept; an invalid one is treated as unspecified.
        let view_box = root
            .attributes()
            .find(|a| a.name() == "viewBox" && a.namespace().is_none());
        if let Some((natural_width, natural_height)) = natural
            && !view_box.is_some_and(|a| view_box_specified(a.value()))
        {
            let synthesized = format!("viewBox=\"0 0 {natural_width} {natural_height}\"");
            match view_box {
                Some(attr) => edits.push((attr.range(), synthesized)),
                None => edits.push((name_end..name_end, format!(" {synthesized}"))),
            }
        }
        if stretch {
            let none = String::from("preserveAspectRatio=\"none\"");
            match root
                .attributes()
                .find(|a| a.name() == "preserveAspectRatio" && a.namespace().is_none())
            {
                Some(attr) => edits.push((attr.range(), none)),
                None => edits.push((name_end..name_end, format!(" {none}"))),
            }
        }
        root_style.push_str(&format!(
            "width:{width}px!important;height:{height}px!important"
        ));
    }
    if !root_style.is_empty() {
        if let Some(attr) = root.attributes().find(|a| a.name() == "style") {
            let end = attr.range().end - 1;
            edits.push((end..end, format!(";{root_style}")));
        } else {
            edits.push((name_end..name_end, format!(r#" style="{root_style}""#)));
        }
    }
    // Emit all edits in a single pass, including on SVG documents with
    // thousands of distinct paint declarations.
    edits.sort_by_key(|(range, _)| (range.start, range.end));
    let mut original_root = Cow::Borrowed(original_root);
    if !edits.is_empty() {
        let mut out = String::with_capacity(original_root.len());
        let mut pos = root.range().start;
        for (range, value) in edits {
            out.push_str(&text[pos..range.start]);
            out.push_str(&value);
            pos = range.end;
        }
        out.push_str(&text[pos..root.range().end]);
        original_root = Cow::Owned(out);
    }
    let viewport_style = if viewport.is_some() {
        format!(r#" style="width:{width}px!important;height:{height}px!important""#)
    } else {
        String::new()
    };
    let wrapped = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}"{viewport_style} viewBox="0 0 {width} {height}">{original_root}</svg>"#
    );
    // SVG Integration #referencing-modes: inline SVG shares its host
    // document's mode; every other SVG image is a separate static image
    // document in secure static mode (see `inline_svg`).
    let mut options = inline_svg::DocumentSvgContext::of(text.as_ref())
        .map_or_else(secure_svg_options, inline_svg::DocumentSvgContext::options);
    // SVG 2 #non-scaling-stroke. Only the raster tree converts strokes
    // to paint outlines. Geometry queries retain the original path.
    options.expand_non_scaling_strokes = true;
    let tree =
        resvg::usvg::Tree::from_str(&wrapped, &options).map_err(|e| format!("svg parse: {e}"))?;
    Ok(SvgImage {
        intrinsic,
        space,
        tree,
        info: ImageInfo {
            width: css_pixels(width),
            height: css_pixels(height),
            mime: SVG_MIME,
            // SVG rasterizes to an opaque silhouette (`apply_silhouette` forces
            // α=255), so it never composites as a transparent overlay.
            has_alpha: false,
        },
    })
}

/// Return XML markup without its document type declaration.
///
/// XML 1.0 Fifth Edition, §2.8 permits a `doctypedecl`, while §5.1 allows a
/// non-validating processor not to read its external subset. SVG 1.1 assets in
/// the wild still commonly carry the published W3C external identifier, and
/// Illustrator exports declare their namespaces as internal entities. The
/// declaration is validated, its system ID is never resolved, and an internal
/// subset is processed by TRust's bounded expander (`xml_dtd`) before the
/// remaining document reaches the secure static SVG parser, which therefore
/// never sees document-authored entity definitions.
fn svg_without_doctype(text: &str) -> Result<Cow<'_, str>, String> {
    Ok(
        match xml_dtd::without_doctype(text, xml_dtd::Limits::for_svg(MAX_SVG_BYTES))
            .map_err(|error| format!("SVG document type declaration: {error}"))?
        {
            Some(expanded) => Cow::Owned(expanded),
            None => Cow::Borrowed(text),
        },
    )
}

/// The initial `font-size` (CSS Fonts 4 #font-size-prop: `medium`, 16px). An
/// SVG image is a separate document, so its root inherits nothing.
const SVG_INITIAL_FONT_SIZE: f32 = 16.0;

/// The font size and intrinsic dimensions of an SVG image document's
/// root. Consider its presentation attributes (SVG 2 §6.6,
/// lowest precedence), the document's `<style>` sheets in specificity order
/// and its `style` attribute, with `!important` declarations winning as in
/// usvg's own cascade. Relative values resolve against the initial 16px.
fn svg_root_style(
    root: resvg::usvg::roxmltree::Node<'_, '_>,
    document: &resvg::usvg::roxmltree::Document<'_>,
) -> (Option<f32>, SvgIntrinsic) {
    struct Element<'a, 'input>(resvg::usvg::roxmltree::Node<'a, 'input>);
    impl simplecss::Element for Element<'_, '_> {
        fn parent_element(&self) -> Option<Self> {
            self.0.parent_element().map(Element)
        }
        fn prev_sibling_element(&self) -> Option<Self> {
            self.0.prev_sibling_element().map(Element)
        }
        fn has_local_name(&self, local_name: &str) -> bool {
            self.0.tag_name().name() == local_name
        }
        fn attribute_matches(
            &self,
            local_name: &str,
            operator: simplecss::AttributeOperator,
        ) -> bool {
            self.0
                .attribute(local_name)
                .is_some_and(|value| operator.matches(value))
        }
        fn pseudo_class_matches(&self, class: simplecss::PseudoClass) -> bool {
            matches!(class, simplecss::PseudoClass::FirstChild)
                && self.0.prev_sibling_element().is_none()
        }
    }
    let mut declared = ["font-size", "width", "height"]
        .map(|name| root.attribute(name).map(|value| (value.to_owned(), false)));
    let mut consider = |name: &str, value: &str, important: bool| {
        let slot = match name {
            "font-size" => &mut declared[0],
            "width" => &mut declared[1],
            "height" => &mut declared[2],
            _ => return,
        };
        if name != "font-size"
            && !value.trim().eq_ignore_ascii_case("auto")
            && !value
                .trim()
                .parse::<svgtypes::Length>()
                .is_ok_and(|length| length.number >= 0.0)
        {
            return;
        }
        if slot
            .as_ref()
            .is_none_or(|(_, existing)| important || !*existing)
        {
            *slot = Some((value.to_string(), important));
        }
    };
    let mut sheet = simplecss::StyleSheet::new();
    for style in document
        .descendants()
        .filter(|node| node.has_tag_name("style"))
    {
        if style
            .attribute("type")
            .is_none_or(|kind| kind == "text/css")
            && let Some(text) = style.text()
        {
            sheet.parse_more(text);
        }
    }
    for rule in &sheet.rules {
        if rule.selector.matches(&Element(root)) {
            for declaration in &rule.declarations {
                consider(declaration.name, declaration.value, declaration.important);
            }
        }
    }
    if let Some(style) = root.attribute("style") {
        for declaration in simplecss::DeclarationTokenizer::from(style) {
            consider(declaration.name, declaration.value, declaration.important);
        }
    }
    let [font, width, height] = declared;
    let font = font
        .and_then(|(value, _)| {
            crate::dom::font_size_px(&value, SVG_INITIAL_FONT_SIZE, SVG_INITIAL_FONT_SIZE)
        })
        .filter(|size| size.is_finite() && *size > 0.0);
    let em = font.unwrap_or(SVG_INITIAL_FONT_SIZE);
    let width = width.and_then(|(value, _)| svg_length_px(&value, em));
    let height = height.and_then(|(value, _)| svg_length_px(&value, em));
    let ratio = match (width, height) {
        (Some(w), Some(h)) => (w > 0. && h > 0.).then_some(w / h),
        _ => root.attribute("viewBox").and_then(view_box_ratio),
    }
    .filter(|ratio| ratio.is_finite() && *ratio > 0.);
    (
        font,
        SvgIntrinsic {
            width,
            height,
            ratio,
        },
    )
}

/// An SVG root dimension in px. `em` is the root's computed font-size; `ex`
/// is half of it (CSS Values 4 #ex permits 0.5em when the x-height cannot
/// be determined, which is also the value usvg uses inside the document and
/// TRust's CSS layout uses, so the root and its content agree).
fn svg_length_px(value: &str, em: f32) -> Option<f32> {
    use svgtypes::LengthUnit as Unit;

    let length: svgtypes::Length = value.trim().parse().ok()?;
    let number = length.number as f32;
    let px = match length.unit {
        Unit::None | Unit::Px => number,
        Unit::Em => number * em,
        Unit::Ex => number * em / 2.0,
        Unit::In => number * 96.0,
        Unit::Cm => number * (96.0 / 2.54),
        Unit::Mm => number * (96.0 / 25.4),
        Unit::Pt => number * (96.0 / 72.0),
        Unit::Pc => number * 16.0,
        Unit::Percent => return None,
    };
    (px.is_finite() && px >= 0.0).then_some(px)
}

/// Whether a `viewBox` value counts as specified: four numbers whose width and
/// height are not negative. SVG 2 #ViewBoxAttribute treats a negative size as
/// an error ("as if it had not been specified"); zero disables rendering.
fn view_box_specified(value: &str) -> bool {
    let values: Result<Vec<f32>, _> = value
        .split(|c: char| c == ',' || c.is_ascii_whitespace())
        .filter(|v| !v.is_empty())
        .map(str::parse)
        .collect();
    values.is_ok_and(|v| v.len() == 4 && v[2] >= 0.0 && v[3] >= 0.0)
}

pub(crate) fn view_box_ratio(value: &str) -> Option<f32> {
    let values: Vec<f32> = value
        .split(|c: char| c == ',' || c.is_ascii_whitespace())
        .filter(|v| !v.is_empty())
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    if values.len() != 4 || values[2] <= 0.0 || values[3] <= 0.0 {
        return None;
    }
    let ratio = values[2] / values[3];
    ratio.is_finite().then_some(ratio)
}

/// SVG 2 #SizingSVGInCSS. Absence differs from an explicit zero, and
/// the concrete viewport used for rasterization supplies no intrinsic
/// dimensions or aspect ratio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SvgIntrinsic {
    width: Option<f32>,
    height: Option<f32>,
    pub(crate) ratio: Option<f32>,
}
impl SvgIntrinsic {
    pub(crate) fn ratio_only(self) -> Option<f32> {
        self.ratio
            .filter(|_| self.width.is_none() && self.height.is_none())
    }

    /// HTML #density-corrected-natural-width-and-height. Divide just
    /// the lengths the resource supplies *before* CSS Images 3
    /// #default-sizing, whose 300px by 150px default is in CSS pixels.
    pub(crate) fn corrected(self, density: f64) -> (f32, f32) {
        if density == f64::INFINITY {
            return (0., 0.);
        }
        let density = if density > 0. { density } else { 1. };
        default_object_size(
            self.width.map(|w| (f64::from(w) / density) as f32),
            self.height.map(|h| (f64::from(h) / density) as f32),
            self.ratio,
        )
    }
}

fn svg_bytes_intrinsic(bytes: &[u8]) -> Option<SvgIntrinsic> {
    if !looks_like_svg(bytes) {
        return None;
    }
    let data = bounded_svg_data(bytes).ok()?;
    let text = std::str::from_utf8(&data).ok()?;
    let text = svg_without_doctype(text).ok()?;
    let doc = resvg::usvg::roxmltree::Document::parse(text.as_ref()).ok()?;
    let root = doc.root_element();
    if root.tag_name().name() != "svg" {
        return None;
    }
    Some(svg_root_style(root, &doc).1)
}

#[cfg(test)]
fn svg_bytes_ratio_only(bytes: &[u8]) -> Option<f32> {
    svg_bytes_intrinsic(bytes)?.ratio_only()
}

/// A data URL can provide SVG dimensions synchronously, before the
/// asynchronous decode. Reuse the metadata for a known source.
pub(crate) fn svg_url_intrinsic(src: &str) -> Option<SvgIntrinsic> {
    let src = src.trim();
    if !is_svg_data_url(src) {
        return None;
    }
    #[cfg(test)]
    SVG_URL_RATIO_READS.set(SVG_URL_RATIO_READS.get() + 1);
    svg_intrinsic_get(src).or_else(|| svg_bytes_intrinsic(&decode_data_url(src)?))
}

pub(crate) fn svg_url_ratio_only(src: &str) -> Option<f32> {
    svg_url_intrinsic(src)?.ratio_only()
}

#[cfg(test)]
thread_local! {
    pub(crate) static SVG_URL_RATIO_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Bounded resource metadata for replaced sizing, including external
/// images whose markup is unavailable to layout. Avoid retaining large
/// data URL payloads. Revalidation can change these inputs without
/// changing the pixel dimensions, so retained layout needs a revision.
struct CachedSvgSize {
    size: SvgIntrinsic,
    // A long URL is hashed in the table, so keep this with the value.
    embedded: bool,
}
type SvgSizes = std::collections::HashMap<String, CachedSvgSize>;
static SVG_SIZES: std::sync::LazyLock<std::sync::Mutex<SvgSizes>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(SvgSizes::new()));
// A data URL never changes its bytes. While all SVG data URLs are
// correctly labelled, a common embedded raster can bypass both the
// map lock and hashing its entire base64 payload, even after SVG loads.
static UNLABELLED_DATA_SVG: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
fn is_svg_data_url(url: &str) -> bool {
    url.get(..14)
        .is_some_and(|s| s.eq_ignore_ascii_case("data:image/svg"))
}
fn other_data_url(url: &str) -> bool {
    url.get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("data:"))
        && !is_svg_data_url(url)
}
static HAS_SVG_SIZES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static SVG_INTRINSIC_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(crate) fn resource_key(url: &str) -> Cow<'_, str> {
    if url.len() <= 2048 {
        return Cow::Borrowed(url);
    }
    use sha2::{Digest, Sha256};
    Cow::Owned(format!(
        "\0{}",
        base64_encode(&Sha256::digest(url.as_bytes()))
    ))
}

pub(crate) fn svg_intrinsic_epoch() -> u64 {
    SVG_INTRINSIC_EPOCH.load(std::sync::atomic::Ordering::Acquire)
}

/// Refresh the external-resource metadata after a successful decode. A URL
/// can be revalidated to different bytes, so a now-dimensioned SVG or raster
/// image must also clear an older ratio-only entry for the same URL.
pub(crate) fn record_svg_intrinsic_metadata(url: &str, bytes: &[u8]) {
    record_svg_size(url, svg_bytes_intrinsic(bytes))
}

/// HTML #img-load. Do not parse XML or run the SVG root style cascade
/// twice to publish the metadata used for layout.
pub(crate) fn probe_source_size(url: &str, bytes: &[u8]) -> Option<NaturalImageSize> {
    let size = natural_image_size(bytes).ok()?;
    record_svg_size(url, size.svg);
    Some(size)
}

fn record_svg_size(url: &str, dimensions: Option<SvgIntrinsic>) {
    use std::sync::atomic::Ordering;
    if other_data_url(url) {
        if dimensions.is_none() && !UNLABELLED_DATA_SVG.load(Ordering::Acquire) {
            return;
        }
        if dimensions.is_some() {
            UNLABELLED_DATA_SVG.store(true, Ordering::Release);
        }
    }
    if dimensions.is_none() && !HAS_SVG_SIZES.load(Ordering::Acquire) {
        return;
    }
    #[cfg(test)]
    if svg_intrinsic_get(url) == dimensions {
        return;
    }
    #[cfg(test)]
    let _inputs = crate::layout2::global_layout_input_change();
    let key = resource_key(url);
    let embedded = url.starts_with("data:") && is_svg_data_url(url);
    let mut sizes = SVG_SIZES.lock().unwrap();
    let changed = update_svg_size(&mut sizes, key, embedded, dimensions, 1024);
    HAS_SVG_SIZES.store(!sizes.is_empty(), Ordering::Release);
    if changed {
        SVG_INTRINSIC_EPOCH.fetch_add(1, Ordering::Release);
    }
}

/// Does the update change what layout can observe? For a labelled data
/// URL, svg_url_intrinsic already reads the exact same bytes on a miss.
/// Caching that answer or evicting it cannot change the result. External
/// and unlabelled resources depend on the table even after eviction.
fn update_svg_size(
    sizes: &mut SvgSizes,
    key: Cow<'_, str>,
    embedded: bool,
    dimensions: Option<SvgIntrinsic>,
    limit: usize,
) -> bool {
    let old = sizes.get(key.as_ref()).map(|entry| entry.size);
    if old == dimensions {
        return false;
    }
    let Some(size) = dimensions else {
        sizes.remove(key.as_ref());
        return true;
    };
    let mut changed = !embedded || old.is_some();
    if old.is_none()
        && sizes.len() >= limit
        && let Some(victim) = sizes.keys().next().cloned()
    {
        changed |= !sizes.remove(&victim).unwrap().embedded;
    }
    sizes.insert(key.into_owned(), CachedSvgSize { size, embedded });
    changed
}

pub(crate) fn svg_intrinsic_get(url: &str) -> Option<SvgIntrinsic> {
    if !UNLABELLED_DATA_SVG.load(std::sync::atomic::Ordering::Acquire) && other_data_url(url) {
        return None;
    }
    if !HAS_SVG_SIZES.load(std::sync::atomic::Ordering::Acquire) {
        return None;
    }
    let key = resource_key(url);
    SVG_SIZES
        .lock()
        .unwrap()
        .get(key.as_ref())
        .map(|entry| entry.size)
}

pub(crate) fn svg_ratio_only_get(url: &str) -> Option<f32> {
    svg_intrinsic_get(url)?.ratio_only()
}

fn default_object_size(width: Option<f32>, height: Option<f32>, ratio: Option<f32>) -> (f32, f32) {
    match (width, height, ratio.filter(|r| *r > 0.0)) {
        (Some(w), Some(h), _) => (w, h),
        (Some(w), None, Some(r)) => (w, w / r),
        (None, Some(h), Some(r)) => (h * r, h),
        (Some(w), None, None) => (w, 150.0),
        (None, Some(h), None) => (300.0, h),
        (None, None, ratio) => contain_viewport(300., 150., ratio),
    }
}

fn contain_viewport(w: f32, h: f32, ratio: Option<f32>) -> (f32, f32) {
    match ratio.filter(|r| r.is_finite() && *r > 0.) {
        Some(r) if r >= w / h => (w, w / r),
        Some(r) => (h * r, h),
        None => (w, h),
    }
}

fn concrete_object_size(
    width: Option<f32>,
    height: Option<f32>,
    ratio: Option<f32>,
) -> Result<(f32, f32), String> {
    let (width, height) = default_object_size(width, height, ratio);
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return Err(String::from("invalid SVG intrinsic size"));
    }
    Ok((width, height))
}

fn secure_svg_options() -> resvg::usvg::Options<'static> {
    let mut options = resvg::usvg::Options::default();
    options.basic_clip_resolver = Some(crate::layout2::clip_path::svg_basic_clip);
    // The HTML/SVG default object size when an image has no intrinsic width or
    // height. usvg's tool-oriented default is 100x100, so set the browser value.
    options.default_size = resvg::usvg::Size::from_wh(300.0, 150.0).unwrap();
    options.font_size = 16.0;
    options.resources_dir = None;
    options.fontdb = crate::font_system::svg_fontdb();
    options.font_resolver = crate::font_system::svg_font_resolver();
    options.image_href_resolver = resvg::usvg::ImageHrefResolver {
        resolve_data: Box::new(|mime, data, options| {
            if data.len() > MAX_SVG_BYTES {
                return None;
            }
            let nested_svg =
                mime == SVG_MIME || (mime == "text/plain" && looks_like_svg(data.as_slice()));
            if nested_svg {
                // Apply the same SVGZ expansion cap recursively to data: SVGs.
                let xml = bounded_svg_data(data.as_slice()).ok()?.into_owned();
                return (resvg::usvg::ImageHrefResolver::default_data_resolver())(
                    SVG_MIME,
                    Arc::new(xml),
                    options,
                );
            }
            (resvg::usvg::ImageHrefResolver::default_data_resolver())(mime, data, options)
        }),
        // The usvg default treats arbitrary strings as local paths. Browser
        // image resources must not read files or fetch external subresources.
        resolve_string: Box::new(|_, _| None),
    };
    options
}

fn bounded_svg_data(bytes: &[u8]) -> Result<Cow<'_, [u8]>, String> {
    bounded_svg_data_with_limit(bytes, MAX_SVG_BYTES)
}

fn bounded_svg_data_with_limit(bytes: &[u8], limit: usize) -> Result<Cow<'_, [u8]>, String> {
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let decoder = flate2::read::GzDecoder::new(bytes);
        let mut limited = decoder.take((limit + 1) as u64);
        let mut out = Vec::new();
        limited
            .read_to_end(&mut out)
            .map_err(|e| format!("svgz decode: {e}"))?;
        if out.len() > limit {
            return Err(format!("svgz expands beyond {limit} bytes"));
        }
        Ok(Cow::Owned(out))
    } else if bytes.len() > limit {
        Err(format!("svg exceeds {limit} bytes"))
    } else {
        Ok(Cow::Borrowed(bytes))
    }
}

pub(crate) fn looks_like_svg(bytes: &[u8]) -> bool {
    if bytes.starts_with(&[0x1f, 0x8b]) {
        // Only inflate enough to inspect the XML prologue. Full decoding, when
        // selected, uses bounded_svg_data and its stricter expanded-size cap.
        let decoder = flate2::read::GzDecoder::new(bytes);
        let mut limited = decoder.take(64 * 1024);
        let mut prefix = Vec::new();
        return limited.read_to_end(&mut prefix).is_ok() && looks_like_svg_xml(&prefix);
    }
    looks_like_svg_xml(bytes)
}

fn looks_like_svg_xml(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut rest = text.strip_prefix('\u{feff}').unwrap_or(text).trim_start();

    loop {
        if rest.starts_with("<?") {
            let Some(end) = rest.find("?>") else {
                return false;
            };
            rest = rest[end + 2..].trim_start();
        } else if rest.starts_with("<!--") {
            let Some(end) = rest.find("-->") else {
                return false;
            };
            rest = rest[end + 3..].trim_start();
        } else if rest.starts_with("<!") {
            let Some(end) = rest.find('>') else {
                return false;
            };
            rest = rest[end + 1..].trim_start();
        } else {
            break;
        }
    }

    let Some(after) = rest.strip_prefix('<') else {
        return false;
    };
    let name = after
        .split(|c: char| c.is_ascii_whitespace() || matches!(c, '/' | '>'))
        .next()
        .unwrap_or("");
    name.rsplit(':').next() == Some("svg")
}

fn css_pixels(value: f32) -> u32 {
    value.ceil().max(1.0) as u32
}

fn bounded_svg_size(width: u32, height: u32) -> (u32, u32) {
    let (width, height) = (width.max(1) as f64, height.max(1) as f64);
    let dimension_scale = (MAX_DIMENSION as f64 / width)
        .min(MAX_DIMENSION as f64 / height)
        .min(1.0);
    let pixel_scale = ((MAX_SVG_PIXELS as f64 / (width * height)).sqrt()).min(1.0);
    let scale = dimension_scale.min(pixel_scale);
    (
        (width * scale).round().max(1.0) as u32,
        (height * scale).round().max(1.0) as u32,
    )
}

/// SVG 2 coordinates and CSS Images 3 object negotiation: the CSS viewport
/// and device raster size are distinct. Translation does not invalidate pixels.
/// Local snapshots: svgwg c403ca46ad04, csswg-drafts 81c27f686901.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SvgRasterSize {
    css_width: f32,
    css_height: f32,
    pub width: u32,
    pub height: u32,
}

impl SvgRasterSize {
    /// Exact cache identity includes the CSS viewport as well as pixel size:
    /// fractional CSS sizes can round to the same raster but resolve SVG
    /// percentages differently. `new` normalizes both floats to finite,
    /// strictly positive values, so their bits are a canonical key.
    pub(crate) fn cache_key(self) -> [u32; 4] {
        [
            self.css_width.to_bits(),
            self.css_height.to_bits(),
            self.width,
            self.height,
        ]
    }

    pub(crate) fn new(
        natural_width: u32,
        natural_height: u32,
        rect: crate::render::CssRect,
        fit: crate::render::ImageFit,
        transform: [f64; 6],
    ) -> Self {
        use crate::render::ImageFit;
        let iw = natural_width.max(1) as f32;
        let ih = natural_height.max(1) as f32;
        let sx = rect.width / iw;
        let sy = rect.height / ih;
        let scale = match fit {
            ImageFit::Fill => None,
            ImageFit::Contain => Some(sx.min(sy)),
            ImageFit::Cover => Some(sx.max(sy)),
            ImageFit::None => Some(1.0),
            ImageFit::ScaleDown => Some(1.0f32.min(sx.min(sy))),
        };
        let (css_width, css_height) = scale.map_or((rect.width, rect.height), |s| (iw * s, ih * s));
        let css_width = if css_width.is_finite() {
            css_width.max(0.001)
        } else {
            1.0
        };
        let css_height = if css_height.is_finite() {
            css_height.max(0.001)
        } else {
            1.0
        };
        let (width, height) = bounded_svg_size(
            (f64::from(css_width) * transform[0].hypot(transform[1]))
                .ceil()
                .max(1.0) as u32,
            (f64::from(css_height) * transform[2].hypot(transform[3]))
                .ceil()
                .max(1.0) as u32,
        );
        Self {
            css_width,
            css_height,
            width,
            height,
        }
    }

    pub(crate) fn rasterize(self, source: &[u8]) -> Result<crate::render::ImageResource, String> {
        self.rasterize_with(source, false)
    }

    /// [`Self::rasterize`] for an SVG `image` element (or `feImage`): the
    /// embedded root's `preserveAspectRatio` is treated as `none`, since the
    /// referencing element's own fitting produced this size.
    pub(crate) fn rasterize_stretched(
        self,
        source: &[u8],
    ) -> Result<crate::render::ImageResource, String> {
        self.rasterize_with(source, true)
    }

    fn rasterize_with(
        self,
        source: &[u8],
        stretch: bool,
    ) -> Result<crate::render::ImageResource, String> {
        let svg = parse_svg_at_size_with(source, Some((self.css_width, self.css_height)), stretch)?;
        let mut pixmap = tiny_skia::Pixmap::new(self.width, self.height)
            .ok_or_else(|| String::from("svg target is too large"))?;
        let transform = tiny_skia::Transform::from_scale(
            self.width as f32 / self.css_width,
            self.height as f32 / self.css_height,
        );
        resvg::render(&svg.tree, transform, &mut pixmap.as_mut());
        let rgba = pixmap.take_demultiplied();
        let has_alpha = rgba.as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 255);
        Ok(crate::render::ImageResource {
            svg_source: None,
            width: self.width,
            height: self.height,
            rgba: Arc::from(rgba),
            has_alpha,
        })
    }
}

fn rasterize_svg(
    tree: &resvg::usvg::Tree,
    target_width: u32,
    target_height: u32,
    crop: bool,
) -> Result<DynamicImage, String> {
    let (width, height) = bounded_svg_size(target_width, target_height);
    let mut pixmap = tiny_skia::Pixmap::new(width, height)
        .ok_or_else(|| String::from("svg target is too large"))?;
    let source = tree.size();
    let sx = width as f32 / source.width();
    let sy = height as f32 / source.height();
    let scale = if crop { sx.max(sy) } else { sx.min(sy) };
    let tx = (width as f32 - source.width() * scale) / 2.0;
    let ty = (height as f32 - source.height() * scale) / 2.0;
    let transform = tiny_skia::Transform::from_row(scale, 0.0, 0.0, scale, tx, ty);
    resvg::render(tree, transform, &mut pixmap.as_mut());

    let pixels = pixmap.take_demultiplied();
    let image = image::RgbaImage::from_raw(width, height, pixels)
        .ok_or_else(|| String::from("invalid SVG raster buffer"))?;
    Ok(DynamicImage::ImageRgba8(image))
}

fn decode_for_box(
    bytes: &[u8],
    picker: &Picker,
    size: Size,
    crop: bool,
    tint: Option<SvgTint>,
) -> Result<(DynamicImage, ImageInfo, bool), String> {
    if let Some((width, height, has_alpha, pixels)) = canvas_frame_parts(bytes) {
        let image = image::RgbaImage::from_raw(width, height, pixels.to_vec())
            .ok_or_else(|| String::from("malformed canvas frame"))?;
        let info = ImageInfo {
            width,
            height,
            mime: CANVAS_FRAME_MIME,
            has_alpha,
        };
        return Ok((DynamicImage::ImageRgba8(image), info, false));
    }
    if raster_format(bytes).is_some() {
        let (image, mime) = decode_raster(bytes)?;
        let info = ImageInfo {
            width: image.width(),
            height: image.height(),
            mime,
            has_alpha: image_has_alpha(&image),
        };
        return Ok((image, info, false));
    }

    let svg = parse_svg(bytes)?;
    let font = picker.font_size();
    let width = u32::from(size.width.max(1)) * u32::from(font.width.max(1));
    let height = u32::from(size.height.max(1)) * u32::from(font.height.max(1));
    let image = rasterize_svg(&svg.tree, width, height, crop)?;
    // Recolor to the UI palette (silhouette), unless a caller asked for the
    // raw render. Raster images never reach here with a tint that matters.
    let image = match tint {
        Some(t) => apply_silhouette(image, t),
        None => image,
    };
    Ok((image, svg.info, true))
}

/// Decode and encode an image for a fixed terminal-cell box. SVG is rendered
/// directly into that box, preserving vector quality at every viewer resize.
pub fn encode_bytes(
    picker: &Picker,
    bytes: &[u8],
    size: Size,
    crop: bool,
    tint: Option<SvgTint>,
) -> Result<(Protocol, ImageInfo), String> {
    let (image, info, svg_fitted) = decode_for_box(bytes, picker, size, crop, tint)?;
    encode(picker, image, size, crop && !svg_fitted).map(|protocol| (protocol, info))
}

/// Decode and encode an inline image once for its scroll-independent cell box.
pub fn encode_sliced_bytes(
    picker: &Picker,
    bytes: &[u8],
    size: Size,
    crop: bool,
    pixelated: bool,
    tint: Option<SvgTint>,
    clip: Option<crate::layout2::ImageClip>,
) -> Result<(SlicedProtocol, ImageInfo), String> {
    let source_size = clip.map_or(size, |clip| {
        Size::new(clip.source_width, clip.source_height)
    });
    if !pixelated && let Some((width, height, has_alpha, pixels)) = canvas_frame_parts(bytes) {
        // A canvas is a replaced element whose initial object-fit is fill
        // (CSS Images 3 §5.5), or cover where the item crops. Scale only the
        // visible part of its box, exactly, so the slicer neither rescales
        // nor pads it.
        let font = picker.font_size();
        let (cw, ch) = (u32::from(font.width.max(1)), u32::from(font.height.max(1)));
        let full = (
            u32::from(source_size.width.max(1)) * cw,
            u32::from(source_size.height.max(1)) * ch,
        );
        let region = clip.map_or((0, 0, full.0, full.1), |clip| {
            (
                u32::from(clip.col) * cw,
                u32::from(clip.row) * ch,
                u32::from(clip.width) * cw,
                u32::from(clip.height) * ch,
            )
        });
        if region.2 == 0
            || region.3 == 0
            || region.0 + region.2 > full.0
            || region.1 + region.3 > full.1
        {
            return Err("Invalid visible image rectangle".into());
        }
        let fitted = fit_canvas_frame((pixels, width, height), full, crop, region);
        let info = ImageInfo {
            width,
            height,
            mime: CANVAS_FRAME_MIME,
            has_alpha,
        };
        return SlicedProtocol::new_with_resize(
            picker,
            DynamicImage::ImageRgba8(fitted),
            size,
            Resize::Fit(None),
        )
        .map(|protocol| (protocol, info))
        .map_err(|error| error.to_string());
    }
    let (image, info, svg_fitted) = decode_for_box(bytes, picker, source_size, crop, tint)?;
    let live_canvas = info.mime == CANVAS_FRAME_MIME;
    let filter = scaling_filter(pixelated, live_canvas);
    if let Some(clip) = clip {
        let font = picker.font_size();
        let fitted = if crop && !svg_fitted {
            image.resize_to_fill(
                u32::from(source_size.width) * u32::from(font.width),
                u32::from(source_size.height) * u32::from(font.height),
                filter,
            )
        } else {
            Resize::Scale(Some(filter)).resize(&image, font, source_size, None)
        };
        let clipped = clip_cell_image(picker, fitted, clip)?;
        return SlicedProtocol::new_with_resize(picker, clipped, size, Resize::Fit(None))
            .map(|protocol| (protocol, info))
            .map_err(|error| error.to_string());
    }
    encode_sliced_with(picker, image, size, crop && !svg_fitted, filter)
        .map(|protocol| (protocol, info))
}

/// The `region` (x, y, width, height) of a canvas frame fitted to a `full`
/// pixel box: stretched over it (`object-fit: fill`), or, with `cover`,
/// scaled to cover it and cropped about its center.
fn fit_canvas_frame(
    (pixels, width, height): (&[u8], u32, u32),
    full: (u32, u32),
    cover: bool,
    (x, y, w, h): (u32, u32, u32, u32),
) -> image::RgbaImage {
    if !cover || width == 0 || height == 0 {
        return resample_rgba((pixels, width, height), full, (x, y, w, h));
    }
    let scale = (f64::from(full.0) / f64::from(width)).max(f64::from(full.1) / f64::from(height));
    let scaled = (
        ((f64::from(width) * scale).ceil() as u32).max(full.0),
        ((f64::from(height) * scale).ceil() as u32).max(full.1),
    );
    let (dx, dy) = ((scaled.0 - full.0) / 2, (scaled.1 - full.1) / 2);
    resample_rgba((pixels, width, height), scaled, (x + dx, y + dy, w, h))
}

/// Scales straight-alpha RGBA8 to `size` with a separable triangle filter in
/// fixed point (bilinear when enlarging; area-weighted when shrinking, the
/// filter widening with the reduction), like `image`'s `Triangle` but
/// specialized for RGBA8, so a canvas presenting at animation rates can be
/// scaled each frame. Only the output `region` (x, y, width, height) is
/// computed, exactly as a full scale cropped to it.
fn resample_rgba(
    (source, src_width, src_height): (&[u8], u32, u32),
    size: (u32, u32),
    (x, y, width, height): (u32, u32, u32, u32),
) -> image::RgbaImage {
    const ONE: i32 = 1 << 14;
    if width == 0 || height == 0 || src_width == 0 || src_height == 0 {
        return image::RgbaImage::new(width, height);
    }
    // Per output coordinate in `range`: the first source index and
    // fixed-point weights summing to ONE.
    fn taps(src_len: u32, dst_len: u32, range: std::ops::Range<u32>) -> Vec<(usize, Vec<i32>)> {
        let ratio = f64::from(src_len) / f64::from(dst_len);
        let support = ratio.max(1.0);
        range
            .map(|i| {
                let center = (f64::from(i) + 0.5) * ratio;
                let low = ((center - support).floor().max(0.0) as usize).min(src_len as usize - 1);
                let high = ((center + support).ceil() as usize).clamp(low + 1, src_len as usize);
                let weights: Vec<f64> = (low..high)
                    .map(|j| (1.0 - ((j as f64 + 0.5) - center).abs() / support).max(0.0))
                    .collect();
                let sum: f64 = weights.iter().sum::<f64>().max(f64::MIN_POSITIVE);
                let mut fixed: Vec<i32> = weights
                    .iter()
                    .map(|w| (w / sum * f64::from(ONE)).round() as i32)
                    .collect();
                // Absorb rounding into the largest weight so flat areas stay flat.
                if let Some(largest) = (0..fixed.len()).max_by_key(|&k| fixed[k]) {
                    fixed[largest] += ONE - fixed.iter().sum::<i32>();
                }
                (low, fixed)
            })
            .collect()
    }
    let finish = |acc: i32| ((acc + ONE / 2) >> 14).clamp(0, 255) as u8;
    let src_row = src_width as usize * 4;
    let dst_row = width as usize * 4;
    let columns = taps(src_width, size.0, x..x + width);
    let rows = taps(src_height, size.1, y..y + height);
    // The source rows the region's output rows read.
    let first = rows.first().map_or(0, |(start, _)| *start);
    let last = rows
        .iter()
        .map(|(start, w)| start + w.len())
        .max()
        .unwrap_or(first);
    // Horizontal pass of those rows into the region's columns.
    let mut wide = vec![0u8; dst_row * (last - first)];
    for (input, output) in source[first * src_row..last * src_row]
        .chunks_exact(src_row)
        .zip(wide.chunks_exact_mut(dst_row))
    {
        for ((start, weights), pixel) in columns.iter().zip(output.as_chunks_mut::<4>().0) {
            let mut acc = [0i32; 4];
            for (k, weight) in weights.iter().enumerate() {
                let at = (start + k) * 4;
                for c in 0..4 {
                    acc[c] += weight * i32::from(input[at + c]);
                }
            }
            for c in 0..4 {
                pixel[c] = finish(acc[c]);
            }
        }
    }
    // Vertical pass, one output row at a time over whole input rows.
    let mut out = vec![0u8; dst_row * height as usize];
    let mut acc = vec![0i32; dst_row];
    for ((start, weights), output) in rows.iter().zip(out.chunks_exact_mut(dst_row)) {
        acc.fill(0);
        for (k, weight) in weights.iter().enumerate() {
            let row = start + k - first;
            for (sum, value) in acc
                .iter_mut()
                .zip(&wide[row * dst_row..(row + 1) * dst_row])
            {
                *sum += weight * i32::from(*value);
            }
        }
        for (value, sum) in output.iter_mut().zip(&acc) {
            *value = finish(*sum);
        }
    }
    image::RgbaImage::from_raw(width, height, out)
        .unwrap_or_else(|| image::RgbaImage::new(width, height))
}

/// CSS Images 3 §5.4 `image-rendering`: `pixelated` scales with nearest
/// neighbor so upscaled blocks stay hard-edged (Steam's 41px QR GIF must stay
/// machine-scannable). For `auto` the algorithm is the user agent's: smooth
/// Lanczos for images, and bilinear for a live canvas, which presents a new
/// frame at animation rates.
fn scaling_filter(pixelated: bool, live_canvas: bool) -> FilterType {
    if pixelated {
        FilterType::Nearest
    } else if live_canvas {
        FilterType::Triangle
    } else {
        FilterType::Lanczos3
    }
}

/// Encode an image to fill a panel of `size` cells. `crop` selects the CSS
/// `object-fit` behaviour: `false` → `Resize::Fit` (contain — scale to fit,
/// preserving aspect, letterboxing); `true` → `Resize::Crop` (cover — fill the
/// box, clipping overflow). The result is a fixed `Protocol` for the stateless
/// `Image` widget; re-encode when the panel size, crop mode, or protocol type
/// changes.
pub fn encode(
    picker: &Picker,
    image: DynamicImage,
    size: Size,
    crop: bool,
) -> Result<Protocol, String> {
    let resize = if crop {
        Resize::Crop(None)
    } else {
        Resize::Fit(Some(FilterType::Lanczos3))
    };
    picker
        .new_protocol(image, size, resize)
        .map_err(|e| e.to_string())
}

/// Encode an image ONCE into a `SlicedProtocol` for a `size`-cell box. The
/// returned protocol is scroll-independent: the renderer (`ratatui_image::sliced
/// ::SlicedImage`) clips it to any vertical slice at draw time — for sixel it
/// strips the format's six-pixel "bands", so scrolling a tall inline image past
/// the viewport edge never re-encodes it (the old per-slice `encode_slice` did,
/// which both re-decoded per line and made a partly-visible image render at a
/// different scale than a fully-visible one). `crop` selects the CSS
/// `object-fit`: `false` → contain (scale to the box preserving aspect,
/// UPSCALING included, transparent letterbox); `true` → cover (fill the box
/// preserving aspect, cropping the overflow). Re-encode only when the cell box
/// or crop mode changes. Unlike the standalone VIEWER (which deliberately
/// never upscales past natural size — `encode` above), an inline image's box
/// is its CSS USED size: a page that sizes a small image up (Steam's 41px QR
/// GIF at `width:100%` of a 160px frame, `image-rendering:pixelated`) gets the
/// scaled render a browser gives it, not a natural-size thumbnail lost in a
/// big reserved box.
pub fn encode_sliced(
    picker: &Picker,
    image: DynamicImage,
    size: Size,
    crop: bool,
    pixelated: bool,
) -> Result<SlicedProtocol, String> {
    encode_sliced_with(picker, image, size, crop, scaling_filter(pixelated, false))
}

fn encode_sliced_with(
    picker: &Picker,
    image: DynamicImage,
    size: Size,
    crop: bool,
    filter: FilterType,
) -> Result<SlicedProtocol, String> {
    if crop {
        // object-fit: cover — scale to fill the box preserving aspect and crop
        // the overflow, then slice 1:1 (the image already matches the box, so
        // `Resize::Fit(None)` neither rescales nor pads).
        let f = picker.font_size();
        let (fw, fh) = (
            u32::from(size.width).max(1) * u32::from(f.width).max(1),
            u32::from(size.height).max(1) * u32::from(f.height).max(1),
        );
        let filled = image.resize_to_fill(fw, fh, filter);
        SlicedProtocol::new_with_resize(picker, filled, size, Resize::Fit(None))
            .map_err(|e| e.to_string())
    } else {
        // object-fit: contain — scale to the box preserving aspect (UP or
        // down: `Resize::Scale`, vs `Fit` which never upscales), slack padded
        // transparently.
        SlicedProtocol::new_with_resize(picker, image, size, Resize::Scale(Some(filter)))
            .map_err(|e| e.to_string())
    }
}

/// One layer of an alpha-composite overlap group (layout2 architecture P8):
/// its source bytes, used cell box, cell offset within the union, and its
/// `object-fit`/`image-rendering`. `encode_composite` decodes+fits each and
/// alpha-blends them in order.
pub struct CompositeInput<'a> {
    pub bytes: &'a [u8],
    /// The layer's own cell box (used size).
    pub box_cells: Size,
    /// The layer's `(col, row)` offset within the union box, in cells.
    pub off_cells: (u16, u16),
    pub crop: bool,
    pub pixelated: bool,
    /// The layer's visible part of a larger object box (css-images-3
    /// #the-object-fit): fit to the clip's source box, then crop.
    pub clip: Option<crate::layout2::ImageClip>,
}

/// Alpha-composite an overlap group into ONE `SlicedProtocol` (P8): allocate a
/// transparent union-sized RGBA canvas (union cells × the terminal font box),
/// decode+fit each layer to its own box exactly as `encode_sliced` would
/// (`object-fit` contain/cover, `image-rendering` filter, SVG silhouette-tinted
/// via `tint`), and `imageops::overlay` (source-over) it at its cell offset in
/// PAINT ORDER (bottom first) — so a lower image shows through an upper image's
/// transparent pixels. The composed canvas is already union-pixel-sized, so the
/// final encode neither rescales nor pads (`Resize::Fit(None)`). This is the one
/// place a terminal honors image-over-image alpha: it must happen before encode,
/// since two already-encoded opaque cell protocols cannot be blended at draw.
pub fn encode_composite(
    picker: &Picker,
    union: Size,
    layers: &[CompositeInput<'_>],
    tint: Option<SvgTint>,
    clip: Option<crate::layout2::ImageClip>,
) -> Result<SlicedProtocol, String> {
    let source = clip.map_or(union, |clip| {
        Size::new(clip.source_width, clip.source_height)
    });
    let canvas = DynamicImage::ImageRgba8(composite_canvas(picker, source, layers, tint)?);
    let canvas = if let Some(clip) = clip {
        clip_cell_image(picker, canvas, clip)?
    } else {
        canvas
    };
    // The canvas is already union-pixel-sized, so the encode neither rescales
    // nor pads (`Resize::Fit(None)`); transparent gaps ride into the terminal.
    SlicedProtocol::new_with_resize(picker, canvas, union, Resize::Fit(None))
        .map_err(|e| e.to_string())
}

/// CSS 2 Appendix E: crop only after fitting to the original replaced-content
/// box. Horizontal terminal slices must be encoded separately: SlicedImage
/// only supports skipping rows, so moving its left edge would repeat pixels.
fn clip_cell_image(
    picker: &Picker,
    image: DynamicImage,
    clip: crate::layout2::ImageClip,
) -> Result<DynamicImage, String> {
    let font = picker.font_size();
    let x = u32::from(clip.col) * u32::from(font.width);
    let y = u32::from(clip.row) * u32::from(font.height);
    let width = u32::from(clip.width) * u32::from(font.width);
    let height = u32::from(clip.height) * u32::from(font.height);
    if width == 0 || height == 0 || x + width > image.width() || y + height > image.height() {
        return Err("Invalid visible image rectangle".into());
    }
    Ok(image.crop_imm(x, y, width, height))
}

/// Build the composited union canvas (the alpha-blend core of
/// `encode_composite`, split out so the blend/offset math is unit-testable).
fn composite_canvas(
    picker: &Picker,
    union: Size,
    layers: &[CompositeInput<'_>],
    tint: Option<SvgTint>,
) -> Result<image::RgbaImage, String> {
    let font = picker.font_size();
    let (cw, ch) = (u32::from(font.width.max(1)), u32::from(font.height.max(1)));
    let uw = u32::from(union.width.max(1)) * cw;
    let uh = u32::from(union.height.max(1)) * ch;
    let mut canvas = image::RgbaImage::from_pixel(uw, uh, image::Rgba([0, 0, 0, 0]));
    for layer in layers {
        // SVG rasterizes to the box already (`svg_fitted`); a raster decodes at
        // natural size and is fit to its box below. A layer showing part of a
        // larger object is fit to that object's box, then cropped.
        let fit_box = layer.clip.map_or(layer.box_cells, |clip| {
            Size::new(clip.source_width, clip.source_height)
        });
        let (image, info, svg_fitted) =
            decode_for_box(layer.bytes, picker, fit_box, layer.crop, tint)?;
        let lw = u32::from(fit_box.width.max(1)) * cw;
        let lh = u32::from(fit_box.height.max(1)) * ch;
        let live_canvas = info.mime == CANVAS_FRAME_MIME;
        let filter = scaling_filter(layer.pixelated, live_canvas);
        let placed: image::RgbaImage = if live_canvas && !layer.pixelated {
            // A canvas fills its box (initial object-fit) or covers it.
            let frame = image.to_rgba8();
            let source = (frame.as_raw().as_slice(), frame.width(), frame.height());
            fit_canvas_frame(source, (lw, lh), layer.crop, (0, 0, lw, lh))
        } else if svg_fitted {
            image.to_rgba8()
        } else if layer.crop {
            // object-fit: cover — fill the box, cropping the overflow.
            image.resize_to_fill(lw, lh, filter).to_rgba8()
        } else {
            // object-fit: contain — scale preserving aspect, centered in a
            // transparent tile so the letterbox slack reveals lower layers.
            let scaled = image.resize(lw, lh, filter).to_rgba8();
            let mut tile = image::RgbaImage::from_pixel(lw, lh, image::Rgba([0, 0, 0, 0]));
            let dx = i64::from(lw.saturating_sub(scaled.width()) / 2);
            let dy = i64::from(lh.saturating_sub(scaled.height()) / 2);
            image::imageops::overlay(&mut tile, &scaled, dx, dy);
            tile
        };
        let placed = match layer.clip {
            Some(clip) => {
                clip_cell_image(picker, DynamicImage::ImageRgba8(placed), clip)?.to_rgba8()
            }
            None => placed,
        };
        let ox = i64::from(u32::from(layer.off_cells.0) * cw);
        let oy = i64::from(u32::from(layer.off_cells.1) * ch);
        image::imageops::overlay(&mut canvas, &placed, ox, oy);
    }
    Ok(canvas)
}

/// A `w×h` RGBA PNG filled with one color+alpha (composite-blend test fixture).
#[cfg(test)]
fn rgba_png(w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(w, h, image::Rgba(color));
    let mut bytes = Vec::new();
    DynamicImage::ImageRgba8(img)
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
    bytes
}

/// A tiny PNG made with the same crate that decodes it (test fixture,
/// also used by the app-level viewer tests).
#[cfg(test)]
pub(crate) fn red_png() -> Vec<u8> {
    let pixels = image::RgbImage::from_pixel(4, 4, image::Rgb([255, 0, 0]));
    let mut bytes = Vec::new();
    DynamicImage::ImageRgb8(pixels)
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
    bytes
}

#[cfg(test)]
mod tests {
    #[test]
    fn svg_text_transform_keeps_context_and_original_position_indices() {
        let cases = [
            (
                r#"<text y="35" style="text-transform:uppercase" x="10 40 100">aßb</text>"#,
                r#"<text y="35"><tspan x="10">A</tspan><tspan x="40">SS</tspan><tspan x="100">B</tspan></text>"#,
            ),
            (
                r#"<text y="35" style="text-transform:capitalize">he<tspan>llo</tspan> ijssel</text>"#,
                r#"<text y="35">He<tspan>llo</tspan> Ijssel</text>"#,
            ),
            (
                r#"<text y="35" xml:lang="nl" style="text-transform:capitalize">i<tspan>jssel</tspan></text>"#,
                r#"<text y="35">I<tspan>Jssel</tspan></text>"#,
            ),
            (
                r#"<text y="35" style="text-transform:lowercase">Ο<tspan>Σ</tspan>Α</text>"#,
                r#"<text y="35">ο<tspan>σ</tspan>α</text>"#,
            ),
            (
                r#"<text y="35" xml:space="preserve" style="text-transform:uppercase full-width">a b</text>"#,
                r#"<text y="35" xml:space="preserve">Ａ　Ｂ</text>"#,
            ),
            (
                r#"<text y="35" textLength="80" lengthAdjust="spacingAndGlyphs" style="text-transform:uppercase">ß</text>"#,
                r#"<text y="35" textLength="80" lengthAdjust="spacingAndGlyphs">SS</text>"#,
            ),
            (
                r#"<g style="text-transform:uppercase"><text y="35"><tspan style="text-transform:INHERIT">abc</tspan><tspan style="text-transform:UNSET">def</tspan><tspan style="text-transform:initial">ghi</tspan></text></g>"#,
                r#"<text y="35"><tspan>ABC</tspan><tspan>DEF</tspan><tspan>ghi</tspan></text>"#,
            ),
            (
                r#"<text y="35">A<tspan font-family="DejaVu Serif" style="text-transform:uppercase">ß</tspan>B</text>"#,
                r#"<text y="35">A<tspan font-family="DejaVu Serif">SS</tspan>B</text>"#,
            ),
            (
                r#"<text y="35" style="text-transform:math-auto">h</text>"#,
                r#"<text y="35">ℎ</text>"#,
            ),
        ];
        for (source, reference) in cases {
            let raster = |body| {
                let svg = format!(
                    r#"<svg xmlns="http://www.w3.org/2000/svg" width="220" height="50" font-size="24" font-family="DejaVu Sans">{body}</svg>"#
                );
                decode_graphical(svg.as_bytes()).unwrap().rgba
            };
            assert!(raster(source) == raster(reference), "{source}");
        }
    }

    #[test]
    fn canvas_frames_round_trip_and_reject_foreign_bytes() {
        let frame = canvas_frame(2, 1, true, &[1, 2, 3, 4, 5, 6, 7, 128]);
        let parsed = info(&frame).unwrap();
        assert_eq!(
            (parsed.width, parsed.height, parsed.mime, parsed.has_alpha),
            (2, 1, CANVAS_FRAME_MIME, true)
        );
        // The same container without this process's key is not a frame.
        let mut foreign = frame.to_vec();
        foreign[8] ^= 1;
        assert!(canvas_frame_parts(&foreign).is_none());
        assert!(info(&foreign).is_err());
        // Nor is a frame whose pixels do not match its dimensions.
        assert!(canvas_frame_parts(&frame[..frame.len() - 1]).is_none());
    }

    #[test]
    fn canvas_frame_keys_resolve_to_the_newest_frame() {
        let handle = u64::MAX - 7;
        let first = register_canvas_frame(handle, 3, || canvas_frame(1, 1, false, &[1, 1, 1, 255]));
        let second =
            register_canvas_frame(handle, 4, || canvas_frame(1, 1, false, &[2, 2, 2, 255]));
        let stale =
            register_canvas_frame(handle, 2, || unreachable!("an older frame is not stored"));
        assert_eq!(first, format!("canvas:{handle:x}/3"));
        for key in [&first, &second, &stale] {
            let frame = registered_canvas_frame(key).unwrap();
            assert_eq!(canvas_frame_parts(&frame).unwrap().3, [2, 2, 2, 255]);
        }
        assert!(registered_canvas_frame("canvas:zz/1").is_none());
    }

    #[test]
    fn canvas_frames_resample_smoothly_to_the_cell_box() {
        let flat = image::RgbaImage::from_pixel(64, 48, image::Rgba([10, 200, 30, 255]));
        let source = (flat.as_raw().as_slice(), 64, 48);
        for (w, h) in [(16, 12), (100, 37), (64, 48), (1, 1)] {
            let scaled = resample_rgba(source, (w, h), (0, 0, w, h));
            assert_eq!(scaled.dimensions(), (w, h));
            assert!(
                scaled.pixels().all(|p| p.0 == [10, 200, 30, 255]),
                "{w}x{h}"
            );
        }
        // Shrinking averages the covered source pixels.
        let ramp = image::RgbaImage::from_fn(8, 1, |x, _| image::Rgba([(x * 32) as u8, 0, 0, 255]));
        let halved = resample_rgba((ramp.as_raw(), 8, 1), (4, 1), (0, 0, 4, 1));
        let reds: Vec<u8> = halved.pixels().map(|p| p.0[0]).collect();
        assert!(reds.windows(2).all(|w| w[0] < w[1]), "{reds:?}");
        // A region is exactly the crop of the full scale, for each piece.
        let noise = image::RgbaImage::from_fn(37, 29, |x, y| {
            image::Rgba([(x * 7 + y * 3) as u8, (x * y) as u8, (x ^ y) as u8, 255])
        });
        let noise = (noise.as_raw().as_slice(), 37, 29);
        let full = resample_rgba(noise, (90, 50), (0, 0, 90, 50));
        for (x, y, w, h) in [(0, 0, 90, 1), (13, 7, 40, 20), (89, 49, 1, 1)] {
            let piece = resample_rgba(noise, (90, 50), (x, y, w, h));
            assert_eq!(
                piece,
                image::imageops::crop_imm(&full, x, y, w, h).to_image()
            );
        }
        // Fill stretches; cover scales up and crops to the same box.
        let square = image::RgbaImage::from_pixel(10, 10, image::Rgba([1, 2, 3, 255]));
        let square = (square.as_raw().as_slice(), 10, 10);
        assert_eq!(
            fit_canvas_frame(square, (30, 12), false, (0, 0, 30, 12)).dimensions(),
            (30, 12)
        );
        assert_eq!(
            fit_canvas_frame(square, (30, 12), true, (0, 0, 30, 12)).dimensions(),
            (30, 12)
        );
    }

    #[test]
    fn damaged_png_data_decodes_the_rows_before_the_damage() {
        // HTML #img-error: only an image whose dimensions cannot be obtained
        // is broken. A PNG whose image data is truncated or fails its checksum
        // still decodes to its declared size, keeping the rows that decoded.
        let mut image = image::RgbImage::new(8, 64);
        for (_, y, pixel) in image.enumerate_pixels_mut() {
            *pixel = image::Rgb([200, (y * 4) as u8, 50]);
        }
        let mut encoded = Vec::new();
        let mut encoder = png::Encoder::new(&mut encoded, 8, 64);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_compression(png::Compression::NoCompression);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(image.as_raw())
            .unwrap();
        let truncated = &encoded[..encoded.len() * 3 / 5];
        let (decoded, mime) = decode_raster(truncated).expect("dimensions are known");
        let decoded = decoded.to_rgba8();
        assert_eq!((mime, decoded.dimensions()), ("image/png", (8, 64)));
        assert_eq!(
            decoded.get_pixel(3, 0).0,
            [200, 0, 50, 255],
            "rows before the damage"
        );
        assert_eq!(
            decoded.get_pixel(3, 63).0,
            [0, 0, 0, 0],
            "transparent remainder"
        );
        // The decoder streams IDAT data and checks the chunk's CRC at its end,
        // so rows decoded before the mismatch is detected are presented.
        let mut corrupt = encoded.clone();
        let idat = corrupt
            .windows(4)
            .position(|window| window == b"IDAT")
            .unwrap();
        corrupt[idat + 200] ^= 0xFF;
        let (decoded, _) = decode_raster(&corrupt).expect("dimensions are known");
        assert_eq!(decoded.dimensions(), (8, 64));
        assert_eq!(decoded.to_rgba8().get_pixel(3, 0).0, [200, 0, 50, 255]);
        // Without readable dimensions the image is broken.
        assert!(decode_raster(&encoded[..20]).is_err());
        let mut jpeg = Vec::new();
        image::DynamicImage::ImageRgb8(image.clone())
            .write_to(
                &mut std::io::Cursor::new(&mut jpeg),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        let mut gif = Vec::new();
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut std::io::Cursor::new(&mut gif), image::ImageFormat::Gif)
            .unwrap();
        let (decoded, mime) = decode_raster(&gif[..gif.len() * 3 / 5]).expect("GIF header decodes");
        let decoded = decoded.to_rgba8();
        assert_eq!((mime, decoded.dimensions()), ("image/gif", (8, 64)));
        assert_eq!(
            decoded.get_pixel(3, 0).0[3],
            255,
            "GIF rows before the damage"
        );
        assert_eq!(
            decoded.get_pixel(3, 63).0,
            [0, 0, 0, 0],
            "GIF transparent remainder"
        );
        // Cut inside the entropy-coded data, after the start-of-scan header.
        let scan = jpeg
            .windows(2)
            .position(|marker| marker == [0xFF, 0xDA])
            .unwrap();
        let (decoded, _) = decode_raster(&jpeg[..scan + 20]).expect("JPEG header decodes");
        assert_eq!(decoded.dimensions(), (8, 64));
        // The tolerant JPEG decoder presents what the truncated scan decoded.
        assert_eq!(decoded.to_rgba8().get_pixel(3, 0).0[3], 255);
        // A cut inside the header tables leaves no dimensions: broken.
        assert!(decode_raster(&jpeg[..scan / 2]).is_err());
    }

    use super::*;
    use image::GenericImageView as _;

    /// A 4×2 PNG, red on the left and blue on the right, carrying an eXIf
    /// chunk (PNG 3 §11.3.5) with EXIF orientation `exif` before its IDAT.
    fn oriented_png(exif: u8) -> Vec<u8> {
        let mut pixels = image::RgbaImage::from_pixel(4, 2, image::Rgba([255, 0, 0, 255]));
        for y in 0..2 {
            for x in 2..4 {
                pixels.put_pixel(x, y, image::Rgba([0, 0, 255, 255]));
            }
        }
        let mut png = Vec::new();
        DynamicImage::ImageRgba8(pixels)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        // Big-endian TIFF: one IFD entry, Orientation (0x0112) SHORT.
        let data = [
            b'M', b'M', 0, 42, 0, 0, 0, 8, 0, 1, 0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, exif, 0, 0, 0, 0,
            0, 0,
        ];
        let mut chunk = Vec::new();
        chunk.extend((data.len() as u32).to_be_bytes());
        let mut crc = flate2::Crc::new();
        crc.update(b"eXIf");
        crc.update(&data);
        chunk.extend(b"eXIf");
        chunk.extend(data);
        chunk.extend(crc.sum().to_be_bytes());
        // After the signature (8) and IHDR (25).
        png.splice(33..33, chunk);
        png
    }

    /// CSS Images 3 #the-image-orientation: `from-image` (the initial value)
    /// rotates by the image's EXIF orientation, and the natural dimensions
    /// are the rotated image's.
    #[test]
    fn exif_orientation_rotates_images_and_their_natural_size() {
        let red = [255, 0, 0, 255];
        let blue = [0, 0, 255, 255];
        // 6: rotate 90° clockwise, so the left (red) columns become the top.
        let png = oriented_png(6);
        assert_eq!(natural_size(&png).unwrap(), (2, 4));
        let (image, _) = decode(&png).unwrap();
        let image = image.into_rgba8();
        assert_eq!(image.dimensions(), (2, 4));
        assert_eq!(image.get_pixel(0, 0).0, red);
        assert_eq!(image.get_pixel(1, 3).0, blue);
        let graphical = decode_graphical(&png).unwrap();
        assert_eq!((graphical.width, graphical.height), (2, 4));
        // 3: rotate 180°, keeping the dimensions.
        let png = oriented_png(3);
        assert_eq!(natural_size(&png).unwrap(), (4, 2));
        let image = decode(&png).unwrap().0.into_rgba8();
        assert_eq!(image.get_pixel(0, 0).0, blue);
        // 1 and invalid values leave the image as encoded.
        for exif in [1, 0, 9] {
            let png = oriented_png(exif);
            assert_eq!(natural_size(&png).unwrap(), (4, 2), "{exif}");
            assert_eq!(decode(&png).unwrap().0.into_rgba8().get_pixel(0, 0).0, red);
        }
    }

    fn gif_frames(repeat: Option<image::codecs::gif::Repeat>, frame_count: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new_with_speed(&mut bytes, 30);
            if let Some(repeat) = repeat {
                encoder.set_repeat(repeat).unwrap();
            }
            for index in 0..frame_count {
                let color = if index % 2 == 0 {
                    [255, 0, 0, 255]
                } else {
                    [0, 0, 255, 255]
                };
                encoder
                    .encode_frame(image::Frame::from_parts(
                        image::RgbaImage::from_pixel(2, 1, image::Rgba(color)),
                        0,
                        0,
                        image::Delay::from_numer_denom_ms(20 + index as u32 * 10, 1),
                    ))
                    .unwrap();
            }
        }
        bytes
    }

    fn push_riff_chunk(bytes: &mut Vec<u8>, name: &[u8; 4], payload: &[u8]) {
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        bytes.extend_from_slice(payload);
        if !payload.len().is_multiple_of(2) {
            bytes.push(0);
        }
    }

    fn push_u24_le(bytes: &mut Vec<u8>, value: u32) {
        bytes.extend_from_slice(&value.to_le_bytes()[..3]);
    }

    /// Assemble two independently encoded VP8L frames using the WebP
    /// Container Specification's VP8X/ANIM/ANMF layout. Keeping the fixture
    /// generated makes every asserted timing/loop byte visible in this test.
    fn animated_webp() -> Vec<u8> {
        fn still(color: [u8; 4]) -> Vec<u8> {
            let mut bytes = Vec::new();
            DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(2, 1, image::Rgba(color)))
                .write_to(
                    &mut std::io::Cursor::new(&mut bytes),
                    image::ImageFormat::WebP,
                )
                .unwrap();
            bytes
        }

        let mut body = b"WEBP".to_vec();
        let mut vp8x = vec![0x02, 0, 0, 0]; // animation flag + reserved bytes
        push_u24_le(&mut vp8x, 1); // canvas width minus one
        push_u24_le(&mut vp8x, 0); // canvas height minus one
        push_riff_chunk(&mut body, b"VP8X", &vp8x);
        let mut anim = vec![0, 0, 0, 0]; // transparent-black BGRA hint
        anim.extend_from_slice(&2u16.to_le_bytes());
        push_riff_chunk(&mut body, b"ANIM", &anim);
        for (color, delay) in [([255, 0, 0, 255], 15), ([0, 0, 255, 255], 25)] {
            let frame = still(color);
            let mut anmf = Vec::new();
            push_u24_le(&mut anmf, 0); // x / 2
            push_u24_le(&mut anmf, 0); // y / 2
            push_u24_le(&mut anmf, 1); // width minus one
            push_u24_le(&mut anmf, 0); // height minus one
            push_u24_le(&mut anmf, delay);
            anmf.push(0); // alpha blend, retain canvas
            anmf.extend_from_slice(&frame[12..]);
            push_riff_chunk(&mut body, b"ANMF", &anmf);
        }
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&body);
        bytes
    }

    fn png_crc(name: &[u8; 4], payload: &[u8]) -> u32 {
        let mut crc = u32::MAX;
        for byte in name.iter().chain(payload) {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
            }
        }
        !crc
    }

    fn push_png_chunk(bytes: &mut Vec<u8>, name: &[u8; 4], payload: &[u8]) {
        bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(payload);
        bytes.extend_from_slice(&png_crc(name, payload).to_be_bytes());
    }

    /// Minimal two-frame RGBA APNG following PNG 3 §11.3.6. The first frame
    /// is the default image and both frames cover the complete 2×1 canvas.
    fn animated_png() -> Vec<u8> {
        use std::io::Write as _;

        fn compressed_scanline(color: [u8; 4]) -> Vec<u8> {
            let mut encoder =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(&[0]).unwrap(); // PNG filter type None
            encoder.write_all(&color).unwrap();
            encoder.write_all(&color).unwrap();
            encoder.finish().unwrap()
        }

        fn frame_control(sequence: u32, delay: u16) -> Vec<u8> {
            let mut control = Vec::new();
            control.extend_from_slice(&sequence.to_be_bytes());
            control.extend_from_slice(&2u32.to_be_bytes());
            control.extend_from_slice(&1u32.to_be_bytes());
            control.extend_from_slice(&0u32.to_be_bytes());
            control.extend_from_slice(&0u32.to_be_bytes());
            control.extend_from_slice(&delay.to_be_bytes());
            control.extend_from_slice(&100u16.to_be_bytes());
            control.push(0); // APNG_DISPOSE_OP_NONE
            control.push(0); // APNG_BLEND_OP_SOURCE
            control
        }

        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&1u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // RGBA8
        push_png_chunk(&mut bytes, b"IHDR", &ihdr);
        let mut actl = Vec::new();
        actl.extend_from_slice(&2u32.to_be_bytes());
        actl.extend_from_slice(&2u32.to_be_bytes());
        push_png_chunk(&mut bytes, b"acTL", &actl);
        push_png_chunk(&mut bytes, b"fcTL", &frame_control(0, 2));
        push_png_chunk(&mut bytes, b"IDAT", &compressed_scanline([255, 0, 0, 255]));
        push_png_chunk(&mut bytes, b"fcTL", &frame_control(1, 3));
        let mut fdat = 2u32.to_be_bytes().to_vec();
        fdat.extend_from_slice(&compressed_scanline([0, 0, 255, 255]));
        push_png_chunk(&mut bytes, b"fdAT", &fdat);
        push_png_chunk(&mut bytes, b"IEND", &[]);
        bytes
    }

    fn sample_svg() -> Vec<u8> {
        br##"<?xml version="1.0"?>
            <svg xmlns="http://www.w3.org/2000/svg"
                 width="80" height="32" viewBox="0 0 80 32"
                 onload="this.setAttribute('width','1')">
              <script>document.documentElement.setAttribute('height', '1')</script>
              <rect width="80" height="32" fill="#ff0000"/>
            </svg>"##
            .to_vec()
    }

    /// Every emitted sixel sequence (the sliced inline-image path AND the
    /// viewer's plain protocol) is wrapped DECSC … DECRC + CUF1, so after the
    /// terminal processes the anchor cell's "symbol" the cursor sits at
    /// anchor+1 — the position the ratatui backend ASSUMES when it elides the
    /// MoveTo for a horizontally adjacent next cell. Without the wrap, sixel
    /// scrolling mode leaves the cursor below the graphic, and a changed cell
    /// right of a 1-cell-wide icon (the scrollbar thumb beside a vote arrow)
    /// printed in the same run landed at a stray position while its real cell
    /// kept stale pixels — a persistent visual break in the scrollbar.
    #[test]
    fn sixel_sequences_normalize_the_cursor_to_anchor_plus_one() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use ratatui::widgets::Widget;
        let mut picker = Picker::halfblocks();
        picker.set_protocol_type(ratatui_image::picker::ProtocolType::Sixel);
        let png = red_png();
        let area = Rect::new(0, 0, 12, 6);

        // The sliced path (inline page images; cached sequence).
        let (proto, _) =
            encode_sliced_bytes(&picker, &png, Size::new(2, 1), false, false, None, None).unwrap();
        let mut buf = Buffer::empty(area);
        ratatui_image::sliced::SlicedImage::new(&proto, (0, 0).into()).render(area, &mut buf);
        let sym = buf.cell((0, 0)).expect("anchor cell").symbol();
        assert!(sym.starts_with("\x1b7"), "sliced: DECSC prefix");
        assert!(sym.ends_with("\x1b8\x1b[1C"), "sliced: DECRC+CUF1 suffix");
        assert!(sym.contains("\x1bP"), "sliced: still carries the DCS");

        // The plain path (the full-panel viewer).
        let (proto, _) = encode_bytes(&picker, &png, Size::new(4, 2), false, None).unwrap();
        let mut buf = Buffer::empty(area);
        ratatui_image::Image::new(&proto).render(area, &mut buf);
        let sym = buf.cell((0, 0)).expect("anchor cell").symbol();
        assert!(sym.starts_with("\x1b7"), "plain: DECSC prefix");
        assert!(sym.ends_with("\x1b8\x1b[1C"), "plain: DECRC+CUF1 suffix");
        assert!(sym.contains("\x1bP"), "plain: still carries the DCS");
    }

    /// Regression for the sliced-sixels parser after the encoder stopped
    /// emitting a trailing Graphics New Line. The DCS String Terminator ends
    /// the payload; it is not necessary for a `-` to precede it. Discarding the
    /// final split element in that form removes six real pixel rows and leaves
    /// the terminal's old bitmap/text damage visible while scrolling.
    #[test]
    fn sliced_sixel_retains_final_band_before_string_terminator() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use ratatui::widgets::Widget;
        use ratatui_image::picker::ProtocolType;
        use ratatui_image::sliced::{SignedPosition, SlicedImage};

        let mut picker = Picker::halfblocks();
        picker.set_protocol_type(ProtocolType::Sixel);
        let font = picker.font_size();
        let size = Size::new(2, 3);
        let image = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            u32::from(size.width) * u32::from(font.width),
            u32::from(size.height) * u32::from(font.height),
            image::Rgb([0x24, 0x91, 0xff]),
        ));
        let protocol = encode_sliced(&picker, image, size, false, false).unwrap();
        let area = Rect::new(0, 0, size.width, size.height);
        let mut buf = Buffer::empty(area);
        SlicedImage::new(&protocol, SignedPosition::from((0, 0))).render(area, &mut buf);

        let sequence = buf[(0, 0)].symbol();
        let dcs_start = sequence.find("\x1bP").expect("sixel DCS");
        let dcs_end = dcs_start
            + sequence[dcs_start..]
                .find("\x1b\\")
                .expect("sixel String Terminator")
            + 2;
        let dcs = &sequence[dcs_start..dcs_end - 2];
        let payload = dcs.split_once('q').expect("sixel data introducer").1;
        let bands = payload.matches('-').count() + usize::from(!payload.is_empty());

        assert_eq!(
            bands * 6,
            usize::from(size.height) * usize::from(font.height),
            "the final sixel band immediately before ST must not be discarded"
        );
    }

    #[test]
    fn image_bitmap_svg_ratio_only_uses_requested_grid_before_cropping() {
        let source = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
            <rect width="10" height="20" fill="red"/>
            <rect x="10" width="10" height="20" fill="lime"/></svg>"#;
        let svg = BitmapSvg::parse(source, Some((20, 20))).unwrap();
        let (image, _) = svg.rasterize((5, 5, 10, 10), (20, 20)).unwrap();
        assert_eq!(image.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(image.get_pixel(19, 0).0, [0, 255, 0, 255]);
        for (size, expected) in [
            (None, (150, 150)),
            (Some((40, 20)), (20, 20)),
            (Some((12, 48)), (12, 12)),
        ] {
            assert_eq!(BitmapSvg::parse(source, size).unwrap().size(), expected);
        }
        let fixed = br#"<svg xmlns="http://www.w3.org/2000/svg" width="40" viewBox="0 0 20 10"/>"#;
        assert_eq!(
            BitmapSvg::parse(fixed, Some((6, 9))).unwrap().size(),
            (40, 20)
        );
    }

    #[test]
    fn svg_paint_size_preserves_viewbox_alignment_and_percentage_geometry() {
        use crate::render::{CssRect, ImageFit};
        let identity = [1., 0., 0., 1., 0., 0.];
        // The image's concrete viewport, not its default bitmap, determines
        // SVG preserveAspectRatio and percentage lengths (SVG 2 §8).
        for (aspect, expected) in [("xMidYMid meet", [0, 0, 0, 0]), ("none", [255, 0, 0, 255])] {
            let source = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10" viewBox="0 0 10 10" preserveAspectRatio="{aspect}" style="width:10px;height:10px"><rect width="10" height="10" fill="red"/></svg>"#
            );
            let image = decode_graphical(source.as_bytes()).unwrap();
            assert_eq!((image.width, image.height), (10, 10));
            let size = SvgRasterSize::new(
                image.width,
                image.height,
                CssRect::new(0., 0., 80., 40.),
                ImageFit::Fill,
                identity,
            );
            let raster = size.rasterize(image.svg_source.as_ref().unwrap()).unwrap();
            assert_eq!(&raster.rgba[(20 * 80 + 5) * 4..][..4], &expected);
            assert_eq!(&raster.rgba[(20 * 80 + 40) * 4..][..4], &[255, 0, 0, 255]);
        }
        let source = br#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="50%" height="100%" fill="red"/></svg>"#;
        let size = SvgRasterSize::new(
            300,
            150,
            CssRect::new(0., 0., 80., 40.),
            ImageFit::Fill,
            identity,
        );
        let raster = size.rasterize(source).unwrap();
        assert_eq!(&raster.rgba[(20 * 80 + 30) * 4..][..4], &[255, 0, 0, 255]);
        assert_eq!(&raster.rgba[(20 * 80 + 50) * 4..][..4], &[0, 0, 0, 0]);
    }

    #[test]
    fn svg_images_without_a_viewbox_scale_to_the_concrete_object_size() {
        use crate::render::{CssRect, ImageFit};
        let identity = [1., 0., 0., 1., 0., 0.];
        let pixel = |raster: &crate::render::ImageResource, x: usize, y: usize| {
            raster.rgba[(y * raster.width as usize + x) * 4..][..4].to_vec()
        };
        // Natural 512x512, no viewBox: the bottom-right quadrant is red. Drawn
        // into a 160x160 box it scales (a synthesized viewBox="0 0 512 512")
        // instead of painting at natural scale and clipping to the top-left.
        let rasterize = |view_box: &str| {
            let source = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="512" height="512"{view_box}><rect x="256" y="256" width="256" height="256" fill="red"/></svg>"#
            );
            SvgRasterSize::new(
                512,
                512,
                CssRect::new(0., 0., 160., 160.),
                ImageFit::Contain,
                identity,
            )
            .rasterize(source.as_bytes())
            .unwrap()
        };
        for view_box in ["", r#" viewBox="0 0 -1 512""#, r#" viewBox="junk""#] {
            let raster = rasterize(view_box);
            assert_eq!(pixel(&raster, 120, 120), [255, 0, 0, 255], "{view_box:?}");
            assert_eq!(pixel(&raster, 40, 40), [0, 0, 0, 0], "{view_box:?}");
        }
        // A specified viewBox is kept, and a zero-sized one disables rendering.
        let raster = rasterize(r#" viewBox="256 256 256 256""#);
        assert_eq!(pixel(&raster, 40, 40), [255, 0, 0, 255]);
        let raster = rasterize(r#" viewBox="0 0 0 512""#);
        assert_eq!(pixel(&raster, 120, 120), [0, 0, 0, 0]);
    }

    #[test]
    fn svg_paint_size_obeys_object_fit_device_transforms_and_limits() {
        use crate::render::{CssRect, ImageFit};
        let rect = CssRect::new(0., 0., 80., 40.);
        for (fit, expected) in [
            (ImageFit::Fill, (160, 120)),
            (ImageFit::Contain, (80, 120)),
            (ImageFit::Cover, (160, 240)),
            (ImageFit::None, (20, 30)),
            (ImageFit::ScaleDown, (20, 30)),
        ] {
            // Rotated, nonuniform device scaling; translation is irrelevant.
            let size = SvgRasterSize::new(10, 10, rect, fit, [0., 2., -3., 0., 17., 19.]);
            assert_eq!((size.width, size.height), expected, "{fit:?}");
        }
        let huge = SvgRasterSize::new(
            10,
            10,
            CssRect::new(0., 0., 1e20, 1e20),
            ImageFit::Fill,
            [100., 0., 0., 100., 0., 0.],
        );
        assert!(u64::from(huge.width) * u64::from(huge.height) <= MAX_SVG_PIXELS);
        assert!(huge.width <= MAX_DIMENSION && huge.height <= MAX_DIMENSION);
    }

    #[test]
    fn static_svg_is_sniffed_sized_and_rasterized_for_the_terminal_box() {
        let svg = sample_svg();
        assert_eq!(sniff(&svg), Some(SVG_MIME));
        let metadata = info(&svg).unwrap();
        assert_eq!(
            metadata,
            ImageInfo {
                width: 80,
                height: 32,
                mime: SVG_MIME,
                has_alpha: false,
            }
        );

        // Script and event attributes are inert in usvg's static tree: the red
        // shape renders at the declared viewport rather than either scripted 1px
        // mutation taking effect.
        let (intrinsic, mime) = decode(&svg).unwrap();
        assert_eq!(mime, SVG_MIME);
        assert_eq!(intrinsic.dimensions(), (80, 32));
        assert_eq!(intrinsic.to_rgba8().get_pixel(40, 16).0, [255, 0, 0, 255]);

        // Unlike the intrinsic fallback, production renders SVG at the actual
        // terminal box so a tiny vector remains sharp when CSS/viewer size grows.
        let picker = Picker::halfblocks();
        let cells = Size::new(20, 4);
        let (scaled, scaled_info, svg_fitted) =
            decode_for_box(&svg, &picker, cells, false, None).unwrap();
        let font = picker.font_size();
        assert!(svg_fitted);
        assert_eq!(scaled_info, metadata);
        assert_eq!(
            scaled.dimensions(),
            (
                u32::from(cells.width) * u32::from(font.width),
                u32::from(cells.height) * u32::from(font.height)
            )
        );
        let (protocol, protocol_info) = encode_bytes(&picker, &svg, cells, false, None).unwrap();
        assert_eq!(protocol_info, metadata);
        assert!(protocol.size().width <= cells.width);
        assert!(protocol.size().height <= cells.height);
    }

    #[test]
    fn svg_text_uses_the_shared_caseless_font_catalog() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="90" height="30">
            <text x="2" y="22" font-family="dEjAvU sAnS" font-size="20" fill="white">TRust</text>
        </svg>"#;
        let (image, mime) = decode(svg).unwrap();
        assert_eq!(mime, SVG_MIME);
        assert!(
            image.to_rgba8().pixels().any(|pixel| pixel[3] != 0),
            "font selection must leave visible SVG text outlines"
        );
    }

    #[test]
    fn external_svg_doctype_is_accepted_without_loading_the_external_subset() {
        // XML 1.0 permits the external identifier, but a non-validating image
        // processor need not fetch it. This is the prologue used by several
        // long-lived SVG 1.1 authoring tools and website logos.
        let svg = br##"<?xml version="1.0" encoding="UTF-8"?>
<!-- a DOCTYPE-looking token in a comment must not confuse the prologue scan -->
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN"
  "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg xmlns="http://www.w3.org/2000/svg" width="12px" height="7px"
     viewBox="0 0 12 7"><rect width="12" height="7" fill="#369"/></svg>"##;

        assert_eq!(info(svg).unwrap().width, 12);
        assert_eq!(info(svg).unwrap().height, 7);
        assert_eq!(decode_graphical(svg).unwrap().rgba.len(), 12 * 7 * 4);
    }

    #[test]
    fn svg_internal_dtd_subset_entities_render() {
        // XML 1.0 §4.4.2/§5.1: internal entities are included, as in
        // Illustrator exports that declare their namespaces as entities.
        let svg = br#"<?xml version="1.0" encoding="utf-8"?>
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd" [
	<!ENTITY ns_svg "http://www.w3.org/2000/svg">
	<!ENTITY st0 "fill:#FF0000;">
]>
<svg xmlns="&ns_svg;" width="4" height="4">
  <rect width="4" height="4" style="&st0;"/>
</svg>"#;
        assert_eq!(info(svg).unwrap().width, 4);
        let image = decode_graphical(svg).unwrap();
        assert_eq!(&image.rgba[..4], &[255, 0, 0, 255]);
        // Expansion bombs fail like any other malformed SVG.
        let mut bomb = String::from("<!DOCTYPE svg [<!ENTITY a0 \"lol\">");
        for level in 1..12 {
            bomb.push_str(&format!(
                "<!ENTITY a{level} \"{}\">",
                format!("&a{};", level - 1).repeat(10)
            ));
        }
        bomb.push_str("]><svg xmlns=\"http://www.w3.org/2000/svg\"><text>&a11;</text></svg>");
        assert!(info(bomb.as_bytes()).unwrap_err().contains("document type"));
    }

    #[test]
    fn svg_silhouette_recolors_to_the_tint_over_the_background() {
        // A red rect SVG, tinted with a cyan-on-near-black silhouette: the
        // covered pixels become the tint fg (NOT the source red), transparent
        // ones become the bg, and the result is fully opaque.
        let svg = sample_svg();
        let picker = Picker::halfblocks();
        let cells = Size::new(20, 8);
        let tint = SvgTint {
            fg: [0x00, 0xff, 0xf9],
            bg: [0x0b, 0x02, 0x21],
        };
        let (image, _, fitted) = decode_for_box(&svg, &picker, cells, false, Some(tint)).unwrap();
        assert!(fitted);
        let rgba = image.to_rgba8();
        // Center is inside the (letterboxed) rect → fully-covered → tint fg.
        let (cx, cy) = (rgba.width() / 2, rgba.height() / 2);
        assert_eq!(rgba.get_pixel(cx, cy).0, [0x00, 0xff, 0xf9, 0xff]);
        // The raw render keeps the source red — proving the recolor is the tint,
        // not a coincidence.
        let (raw, _, _) = decode_for_box(&svg, &picker, cells, false, None).unwrap();
        assert_eq!(raw.to_rgba8().get_pixel(cx, cy).0[0], 0xff); // red channel hot
        assert_eq!(raw.to_rgba8().get_pixel(cx, cy).0[1], 0x00); // green cold
    }

    #[test]
    fn base64_and_data_urls_round_trip() {
        for sample in [
            &b""[..],
            b"f",
            b"fo",
            b"foo",
            b"foob",
            b"hello, world",
            &[0u8, 255, 1, 254, 127, 128],
        ] {
            assert_eq!(
                decode_data_url(&format!("data:;base64,{}", base64_encode(sample))).unwrap(),
                sample
            );
        }
        // An inline-SVG data URL decodes back to the exact markup, and a
        // percent-encoded (non-base64) data URL is handled too.
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg"><path d="M0 0h4v4z"/></svg>"#;
        let url = svg_data_url(svg);
        assert!(url.starts_with("data:image/svg+xml;base64,"));
        assert_eq!(decode_data_url(&url).unwrap(), svg.as_bytes());
        assert_eq!(
            decode_data_url("data:image/svg+xml,%3Csvg%3E%3C/svg%3E").unwrap(),
            b"<svg></svg>"
        );
    }

    #[test]
    fn svg_intrinsic_sizing_preserves_zero_and_scales_only_present_lengths() {
        // SVG 2 #SizingSVGInCSS and HTML #density-corrected-natural-width-and-height.
        let image = |attrs: &str| format!("<svg xmlns='http://www.w3.org/2000/svg' {attrs}/>");
        for (attrs, expected) in [
            ("", (300., 150.)),
            ("width='0'", (0., 150.)),
            ("width='0' height='60'", (0., 30.)),
            ("width='60' height='100%'", (30., 150.)),
            ("width='-20' height='60'", (300., 30.)),
            ("width='300' height='150'", (150., 75.)),
            ("width='300' height='auto'", (150., 150.)),
            ("viewBox='0 0 600 200'", (300., 100.)),
            ("viewBox='0 0 600 200' width='60'", (30., 10.)),
            ("viewBox='0 0 600 200' height='0'", (0., 0.)),
            ("viewBox='0 0 0 200' height='60'", (300., 30.)),
            ("viewBox='0 0 600 200' height='60' width='20'", (10., 30.)),
            ("style='width:2em;font-size:16px' width='300'", (16., 150.)),
        ] {
            let data = image(attrs);
            let intrinsic = svg_bytes_intrinsic(data.as_bytes()).unwrap();
            assert_eq!(intrinsic.corrected(2.), expected, "{attrs}");
            assert_eq!(
                intrinsic.ratio_only().is_some(),
                attrs == "viewBox='0 0 600 200'"
            );
        }
        let styled = br#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="60"
             style="width:72px;height:50%"><style>svg { width:4em!important;font-size:12px }</style></svg>"#;
        let intrinsic = svg_bytes_intrinsic(styled).unwrap();
        assert_eq!(intrinsic.corrected(2.), (24., 150.));
        assert_eq!(intrinsic.ratio, None);
        let url = format!("https://example.test/vector?{}", "x".repeat(10000));
        assert!(resource_key(&url).len() < 100);
        record_svg_intrinsic_metadata(&url, styled);
        let first = probe_source_size(&url, styled).unwrap();
        assert_eq!(svg_intrinsic_get(&url), Some(intrinsic));
        record_svg_intrinsic_metadata(&url, image("width='0'").as_bytes());
        assert_eq!(svg_intrinsic_get(&url).unwrap().corrected(2.), (0., 150.));
        assert!(probe_source_size(&url, &red_png()).unwrap().svg.is_none());
        assert_eq!(svg_intrinsic_get(&url), None);
        assert_eq!(first.svg, Some(intrinsic));
    }

    #[test]
    fn ratio_only_svg_detection() {
        // A `viewBox` with no intrinsic width/height → rule-3 ratio.
        let vb = br#"<svg viewBox="0 0 300 150" xmlns="http://www.w3.org/2000/svg"/>"#;
        assert_eq!(svg_bytes_ratio_only(vb), Some(2.0));
        // A definite width/height IS an intrinsic size → NOT rule 3.
        assert_eq!(svg_bytes_ratio_only(&sample_svg()), None);
        // Only one dimension present is still an intrinsic size → NOT rule 3.
        let one = br#"<svg width="40" viewBox="0 0 300 150" xmlns="http://www.w3.org/2000/svg"/>"#;
        assert_eq!(svg_bytes_ratio_only(one), None);
        // No viewBox and no dimensions → no ratio.
        let none = br#"<svg xmlns="http://www.w3.org/2000/svg"/>"#;
        assert_eq!(svg_bytes_ratio_only(none), None);
        // Non-SVG bytes → None (the loader calls this on every decoded image).
        assert_eq!(svg_bytes_ratio_only(b"\x89PNG\r\n\x1a\n"), None);
        // The `data:` URL wrapper reads the same markup.
        let url = "data:image/svg+xml,%3csvg%20viewBox='0%200%20300%20300'%3e%3c/svg%3e";
        assert_eq!(svg_url_ratio_only(url), Some(1.0));
        assert_eq!(svg_url_ratio_only("data:image/png;base64,iVBOR"), None);
    }

    #[test]
    fn caching_an_inline_svg_preserves_layout_unless_external_metadata_is_evicted() {
        let mut sizes = SvgSizes::new();
        let mut record = |url: &str, size| {
            update_svg_size(&mut sizes, resource_key(url), is_svg_data_url(url), size, 1)
        };
        let a = svg_data_url("<svg viewBox='0 0 100 50'/>");
        let b = svg_data_url(&format!("<svg width='20'>{}</svg>", " ".repeat(4096)));
        let size = svg_url_intrinsic(&a).unwrap();
        assert!(!record(&a, Some(size)));
        assert!(!record(&b, Some(svg_url_intrinsic(&b).unwrap())));
        let external = "https://images.example/icon.svg";
        assert!(record(external, Some(size)));
        assert!(!record(external, Some(size)));
        assert!(record(&a, Some(size)));
        assert!(record("data:,%3Csvg/%3E", Some(size)));
    }

    #[test]
    fn graphical_source_decode_records_and_refreshes_svg_intrinsic_metadata() {
        let source = "https://images.example/ratio-only-regression.svg";
        let ratio_only = br#"<svg viewBox="0 0 300 150" xmlns="http://www.w3.org/2000/svg"/>"#;
        let decoded = decode_graphical_for_source(source, ratio_only).unwrap();
        assert_eq!((decoded.width, decoded.height), (300, 150));
        assert_eq!(svg_ratio_only_get(source), Some(2.0));

        // Revalidation may change the resource at a stable URL. Definite root
        // dimensions are real SVG intrinsic dimensions and must remove the
        // old ratio-only classification.
        decode_graphical_for_source(source, &sample_svg()).unwrap();
        assert_eq!(svg_ratio_only_get(source), None);
        record_svg_intrinsic_metadata(source, ratio_only);
        assert_eq!(svg_ratio_only_get(source), Some(2.0));
        record_svg_intrinsic_metadata(source, &red_png());
        assert_eq!(svg_ratio_only_get(source), None);
    }

    #[test]
    fn secure_static_mode_blocks_external_references_but_keeps_data_images() {
        let options = secure_svg_options();
        assert!(
            (options.image_href_resolver.resolve_string)("Cargo.toml", &options).is_none(),
            "relative paths must never reach usvg's file resolver"
        );
        assert!(
            (options.image_href_resolver.resolve_string)(
                "https://example.com/tracker.png",
                &options
            )
            .is_none(),
            "SVG image rendering must not start its own network fetches"
        );
        assert!(
            (options.image_href_resolver.resolve_data)("image/png", Arc::new(red_png()), &options)
                .is_some(),
            "embedded data: images are permitted in secure static mode"
        );
    }

    #[test]
    fn svgz_and_default_object_size_are_supported_with_an_expansion_cap() {
        use std::io::Write as _;

        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&sample_svg()).unwrap();
        let svgz = encoder.finish().unwrap();
        assert_eq!(sniff(&svgz), Some(SVG_MIME));
        assert_eq!(info(&svgz).unwrap().width, 80);

        let defaulted =
            br#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="1" height="1"/></svg>"#;
        let defaulted = info(defaulted).unwrap();
        assert_eq!((defaulted.width, defaulted.height), (300, 150));

        let expanded = vec![b'x'; 257];
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&expanded).unwrap();
        let oversized_svgz = encoder.finish().unwrap();
        assert!(bounded_svg_data_with_limit(&oversized_svgz, 256).is_err());
        assert!(bounded_svg_data_with_limit(&expanded, 256).is_err());
    }

    #[test]
    fn decodes_sniffed_images_and_rejects_garbage() {
        let (image, mime) = decode(&red_png()).unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!((image.width(), image.height()), (4, 4));

        assert!(sniff(b"<html>not pixels</html>").is_none());
        assert!(decode(b"<html>not pixels</html>").is_err());
    }

    #[test]
    fn graphical_gif_animation_streams_composited_frames_and_exact_delays() {
        let bytes = gif_frames(Some(image::codecs::gif::Repeat::Infinite), 2);
        let decoded = decode_graphical_image_for_source("https://e.test/a.gif", bytes.clone())
            .expect("animated GIF");
        assert_eq!((decoded.image.width, decoded.image.height), (2, 1));
        assert!(decoded.image.rgba[0] > 250 && decoded.image.rgba[2] < 5);

        let animation = decoded.animation.expect("two frames are animated");
        assert_eq!(animation.encoded_len(), bytes.len());
        let mut frames = animation.decoder().unwrap();
        assert_eq!(frames.loop_count(), AnimationLoopCount::Infinite);
        let first = frames.next_frame().unwrap().unwrap();
        let second = frames.next_frame().unwrap().unwrap();
        assert_eq!(first.delay, Duration::from_millis(20));
        assert_eq!(second.delay, Duration::from_millis(30));
        assert_eq!(&first.image.rgba[..4], &[255, 0, 0, 255]);
        assert!(second.image.rgba[2] > 250 && second.image.rgba[0] < 5);
        assert!(frames.next_frame().unwrap().is_none());
    }

    #[test]
    fn cur_cursor_decodes_pixels_and_retains_directory_hotspot() {
        let png = {
            let image = image::RgbaImage::from_pixel(2, 2, image::Rgba([20, 40, 60, 255]));
            let mut bytes = Vec::new();
            DynamicImage::ImageRgba8(image)
                .write_to(
                    &mut std::io::Cursor::new(&mut bytes),
                    image::ImageFormat::Png,
                )
                .unwrap();
            bytes
        };
        let mut cur = vec![0, 0, 2, 0, 1, 0, 2, 2, 0, 0];
        cur.extend_from_slice(&1u16.to_le_bytes());
        cur.extend_from_slice(&1u16.to_le_bytes());
        cur.extend_from_slice(&(png.len() as u32).to_le_bytes());
        cur.extend_from_slice(&22u32.to_le_bytes());
        cur.extend_from_slice(&png);

        let decoded = decode_graphical_image_for_source("https://e.test/cursor.cur", cur).unwrap();
        assert_eq!((decoded.image.width, decoded.image.height), (2, 2));
        assert_eq!(decoded.cursor_hotspot, Some((1, 1)));
        assert_eq!(&decoded.image.rgba[..4], &[20, 40, 60, 255]);
    }

    #[test]
    fn gif_without_loop_extension_plays_once_and_one_frame_gif_stays_static() {
        let decoded =
            decode_graphical_image_for_source("https://e.test/once.gif", gif_frames(None, 2))
                .unwrap();
        assert_eq!(
            decoded.animation.unwrap().decoder().unwrap().loop_count(),
            AnimationLoopCount::Finite(1),
            "GIF89a's Trailer ends the stream when no application loop extension exists"
        );

        let still = decode_graphical_image_for_source(
            "https://e.test/still.gif",
            gif_frames(Some(image::codecs::gif::Repeat::Infinite), 1),
        )
        .unwrap();
        assert!(still.animation.is_none());
        assert_eq!(&still.image.rgba[..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn graphical_webp_animation_honors_container_loop_and_millisecond_delays() {
        let decoded =
            decode_graphical_image_for_source("https://e.test/a.webp", animated_webp()).unwrap();
        assert!(decoded.image.rgba[0] > 250 && decoded.image.rgba[2] < 5);
        let mut frames = decoded.animation.unwrap().decoder().unwrap();
        assert_eq!(frames.loop_count(), AnimationLoopCount::Finite(2));
        let first = frames.next_frame().unwrap().unwrap();
        let second = frames.next_frame().unwrap().unwrap();
        assert_eq!(first.delay, Duration::from_millis(15));
        assert_eq!(second.delay, Duration::from_millis(25));
        assert!(second.image.rgba[2] > 250 && second.image.rgba[0] < 5);
    }

    #[test]
    fn graphical_apng_animation_honors_num_plays_and_fractional_delays() {
        let decoded =
            decode_graphical_image_for_source("https://e.test/a.png", animated_png()).unwrap();
        assert_eq!(&decoded.image.rgba[..4], &[255, 0, 0, 255]);
        let mut frames = decoded.animation.unwrap().decoder().unwrap();
        assert_eq!(frames.loop_count(), AnimationLoopCount::Finite(2));
        let first = frames.next_frame().unwrap().unwrap();
        let second = frames.next_frame().unwrap().unwrap();
        assert_eq!(first.delay, Duration::from_millis(20));
        assert_eq!(second.delay, Duration::from_millis(30));
        assert_eq!(&second.image.rgba[..4], &[0, 0, 255, 255]);
    }

    #[test]
    fn image_has_alpha_scans_only_real_transparency() {
        // An opaque RGB PNG has no alpha channel → false without a scan.
        assert!(!image_has_alpha(&decode(&red_png()).unwrap().0));
        // An RGBA PNG that happens to be fully opaque → false (scanned).
        let opaque_rgba = decode(&rgba_png(4, 4, [10, 20, 30, 255])).unwrap().0;
        assert!(!image_has_alpha(&opaque_rgba));
        // An RGBA PNG with a transparent pixel → true.
        let transparent = decode(&rgba_png(4, 4, [10, 20, 30, 0])).unwrap().0;
        assert!(image_has_alpha(&transparent));
    }

    #[test]
    fn composite_canvas_alpha_blends_layers_bottom_first() {
        // P8: the bottom layer shows through an upper layer's transparent pixels,
        // and an opaque upper layer covers it — the alpha-composite core.
        let picker = Picker::halfblocks();
        let font = picker.font_size();
        let (cw, ch) = (u32::from(font.width.max(1)), u32::from(font.height.max(1)));
        let cell = Size::new(1, 1);
        fn input(bytes: &[u8], cell: Size) -> CompositeInput<'_> {
            CompositeInput {
                bytes,
                box_cells: cell,
                off_cells: (0, 0),
                crop: false,
                pixelated: false,
                clip: None,
            }
        }
        let base = rgba_png(cw, ch, [255, 0, 0, 255]); // opaque red base
        // A fully-transparent overlay: the base shows through.
        let clear = rgba_png(cw, ch, [0, 0, 255, 0]);
        let canvas = composite_canvas(
            &picker,
            cell,
            &[input(&base, cell), input(&clear, cell)],
            None,
        )
        .unwrap();
        assert_eq!(
            canvas.get_pixel(0, 0).0,
            [255, 0, 0, 255],
            "a transparent overlay lets the base show through"
        );
        // A fully-opaque overlay covers the base.
        let solid = rgba_png(cw, ch, [0, 0, 255, 255]);
        let canvas = composite_canvas(
            &picker,
            cell,
            &[input(&base, cell), input(&solid, cell)],
            None,
        )
        .unwrap();
        assert_eq!(
            canvas.get_pixel(0, 0).0,
            [0, 0, 255, 255],
            "an opaque overlay covers the base"
        );
    }

    /// css-images-3 #the-object-fit: a composite layer showing part of an
    /// object larger than its box is fit to the object box, then cropped.
    #[test]
    fn composite_layers_crop_their_part_of_an_oversized_object() {
        let picker = Picker::halfblocks();
        let font = picker.font_size();
        let (cw, ch) = (u32::from(font.width.max(1)), u32::from(font.height.max(1)));
        // A 2×1-cell object: red on the left, blue on the right.
        let mut object = image::RgbaImage::from_pixel(2 * cw, ch, image::Rgba([255, 0, 0, 255]));
        for y in 0..ch {
            for x in cw..2 * cw {
                object.put_pixel(x, y, image::Rgba([0, 0, 255, 255]));
            }
        }
        let mut bytes = Vec::new();
        DynamicImage::ImageRgba8(object)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        let cell = Size::new(1, 1);
        let canvas = composite_canvas(
            &picker,
            cell,
            &[CompositeInput {
                bytes: &bytes,
                box_cells: cell,
                off_cells: (0, 0),
                crop: true,
                pixelated: true,
                clip: Some(crate::layout2::ImageClip {
                    source_width: 2,
                    source_height: 1,
                    col: 1,
                    row: 0,
                    width: 1,
                    height: 1,
                }),
            }],
            None,
        )
        .unwrap();
        assert_eq!(canvas.dimensions(), (cw, ch));
        assert_eq!(canvas.get_pixel(0, 0).0, [0, 0, 255, 255]);
    }

    #[test]
    fn encodes_to_fit_with_halfblocks() {
        let (image, _) = decode(&red_png()).unwrap();
        let picker = Picker::halfblocks();
        let protocol = encode(&picker, image, Size::new(20, 10), false).unwrap();
        let size = protocol.size();
        assert!(size.width > 0 && size.width <= 20);
        assert!(size.height > 0 && size.height <= 10);
    }

    #[test]
    fn encode_sliced_encodes_once_for_the_whole_box() {
        // One scroll-independent encode for the whole box; the renderer slices
        // it at draw time (so partial visibility never re-encodes or rescales).
        let (image, _) = decode(&red_png()).unwrap();
        let picker = Picker::halfblocks();
        let proto = encode_sliced(&picker, image, Size::new(20, 10), false, false).unwrap();
        let size = proto.size();
        assert!(size.width > 0 && size.width <= 20);
        assert!(size.height > 0 && size.height <= 10);
    }

    /// The per-image sixel sequence cache (vendored ratatui-image): redrawing an
    /// unchanged on-screen image reuses its built byte-string instead of
    /// rebuilding it (`bands().join()` — the dominant at-rest sixel cost). This
    /// exercises the real `SlicedProtocol::Sixel` render path: at rest a redraw is
    /// a cache HIT, a scroll changes the slice key and rebuilds, the cached bytes
    /// are byte-identical to a fresh build, and an encode-thread `prewarm` makes a
    /// newly-appearing image's first draw a hit (the build moved off the render
    /// thread).
    ///
    /// The counters are process-global atomics, but this is the only non-ignored
    /// test that renders a Sixel `SlicedImage`, so keeping every assertion in one
    /// test keeps the deltas deterministic under the parallel test runner.
    #[test]
    fn sixel_sequence_cache_hits_rebuilds_on_scroll_and_prewarms() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use ratatui::widgets::Widget;
        use ratatui_image::picker::ProtocolType;
        use ratatui_image::sliced::{
            SIXEL_SEQ_BUILDS, SIXEL_SEQ_HITS, SIXEL_SEQ_PREWARMS, SignedPosition, SlicedImage,
        };
        use std::sync::atomic::Ordering::Relaxed;

        let mut picker = Picker::halfblocks();
        picker.set_protocol_type(ProtocolType::Sixel);
        let f = picker.font_size();
        // A box taller than the viewport so a scroll yields a different slice.
        let cols: u16 = 20;
        let rows: u16 = 30;
        let vh: u16 = 10;
        let (iw, ih) = (
            u32::from(cols) * u32::from(f.width),
            u32::from(rows) * u32::from(f.height),
        );
        let (image, _) = decode(&tall_png(iw, ih)).unwrap();
        let sliced = encode_sliced(&picker, image, Size::new(cols, rows), false, false).unwrap();
        let area = Rect::new(0, 0, cols, vh);
        let render = |pos_y: i16, buf: &mut Buffer| {
            SlicedImage::new(&sliced, SignedPosition::from((0, pos_y))).render(area, buf);
        };

        // Cold draw at rest: a miss builds the sequence once.
        SIXEL_SEQ_BUILDS.store(0, Relaxed);
        SIXEL_SEQ_HITS.store(0, Relaxed);
        let mut buf0 = Buffer::empty(area);
        render(0, &mut buf0);
        assert_eq!(SIXEL_SEQ_BUILDS.load(Relaxed), 1, "cold draw builds once");
        assert_eq!(SIXEL_SEQ_HITS.load(Relaxed), 0, "no hit on the cold draw");

        // Redraw, same slice: a hit, no rebuild — and identical output.
        let mut buf1 = Buffer::empty(area);
        render(0, &mut buf1);
        assert_eq!(
            SIXEL_SEQ_BUILDS.load(Relaxed),
            1,
            "at-rest redraw does not rebuild"
        );
        assert_eq!(
            SIXEL_SEQ_HITS.load(Relaxed),
            1,
            "at-rest redraw is a cache hit"
        );
        assert_eq!(buf0, buf1, "the cached sequence renders identical bytes");

        // Scrolling changes skip/drop -> the 1-entry memo misses and rebuilds.
        let mut buf2 = Buffer::empty(area);
        render(-5, &mut buf2);
        assert_eq!(
            SIXEL_SEQ_BUILDS.load(Relaxed),
            2,
            "a scroll rebuilds (new slice key)"
        );
        assert_eq!(
            SIXEL_SEQ_HITS.load(Relaxed),
            1,
            "the scrolled draw is not a hit"
        );

        // Holding at the scrolled position hits again (no rebuild).
        let mut buf3 = Buffer::empty(area);
        render(-5, &mut buf3);
        assert_eq!(
            SIXEL_SEQ_BUILDS.load(Relaxed),
            2,
            "holding the scroll does not rebuild"
        );
        assert_eq!(SIXEL_SEQ_HITS.load(Relaxed), 2, "holding the scroll hits");

        // Prewarm: building the at-rest slice off-thread (on the encode thread)
        // makes a freshly-appearing image's FIRST on-screen draw a hit, not a
        // render-thread build. A fresh protocol, prewarmed, then drawn fully
        // visible (an area that fits the whole image, so skip = drop = 0):
        let (image2, _) = decode(&tall_png(iw, ih)).unwrap();
        let warm = encode_sliced(&picker, image2, Size::new(cols, rows), false, false).unwrap();
        warm.prewarm_sixel_cache();
        let wsize = warm.size();
        let warea = Rect::new(0, 0, wsize.width, wsize.height);
        SIXEL_SEQ_BUILDS.store(0, Relaxed);
        SIXEL_SEQ_HITS.store(0, Relaxed);
        SIXEL_SEQ_PREWARMS.store(0, Relaxed);
        let mut wbuf = Buffer::empty(warea);
        SlicedImage::new(&warm, SignedPosition::from((0, 0))).render(warea, &mut wbuf);
        assert_eq!(
            SIXEL_SEQ_BUILDS.load(Relaxed),
            0,
            "a prewarmed first draw does not build on the render thread"
        );
        assert_eq!(
            SIXEL_SEQ_HITS.load(Relaxed),
            1,
            "a prewarmed first draw is a hit"
        );
    }

    /// Tall photographic-ish test image: a gradient plus per-pixel variation so
    /// the sixel payload is dense (a flat fill compresses to almost nothing and
    /// would understate the cost).
    #[cfg(test)]
    fn tall_png(w: u32, h: u32) -> Vec<u8> {
        let mut img = image::RgbImage::new(w, h);
        // Smooth two-axis gradient (banner/screenshot-like), no high-frequency
        // noise — a realistic lower bound on sixel density.
        for (x, y, px) in img.enumerate_pixels_mut() {
            let r = ((x * 255) / w) as u8;
            let g = ((y * 255) / h) as u8;
            let b = (((x + y) * 255) / (w + h)) as u8;
            *px = image::Rgb([r, g, b]);
        }
        let mut bytes = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        bytes
    }

    /// Manual: `cargo test --release image_scroll_bench -- --ignored --nocapture`.
    /// Compares the per-frame *main-thread draw cost* of scrolling a tall inline
    /// image three ways, all forced to sixel (foot's protocol):
    ///   A. current `SlicedImage` (encode once, slice the cached sixel per frame),
    ///   B. old static `Image` blit (render the whole pre-encoded protocol — the
    ///      pre-partial "only draw when fully visible" path),
    ///   C. a #2-style per-scroll re-encode (crop the visible pixel rect + encode
    ///      a fresh sixel each frame — the hand-rolled slice decoder).
    /// Reports one-time encode cost, per-frame draw cost, and emitted sixel bytes.
    #[test]
    #[ignore = "manual perf measurement; run with --release --nocapture"]
    fn image_scroll_bench() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use ratatui::widgets::Widget;
        use ratatui_image::picker::ProtocolType;
        use ratatui_image::sliced::{SignedPosition, SlicedImage};
        use std::time::Instant;

        let mut picker = Picker::halfblocks();
        picker.set_protocol_type(ProtocolType::Sixel);
        let f = picker.font_size();
        // A tall banner: full terminal width, several screens tall.
        let cols: u16 = 60;
        let rows: u16 = 150;
        let vh: u16 = 40; // viewport height in cells
        let (iw, ih) = (
            u32::from(cols) * u32::from(f.width),
            u32::from(rows) * u32::from(f.height),
        );
        let png = tall_png(iw, ih);
        let (image, _) = decode(&png).unwrap();
        let box_size = Size::new(cols, rows);
        eprintln!(
            "image {iw}x{ih}px -> {cols}x{rows} cells, font {}x{}, viewport {vh} rows",
            f.width, f.height
        );

        // --- one-time encode costs ---
        let t = Instant::now();
        let sliced = encode_sliced(&picker, image.clone(), box_size, false, false).unwrap();
        eprintln!("A encode_sliced (once): {:?}", t.elapsed());

        let t = Instant::now();
        let proto = encode(&picker, image.clone(), box_size, false).unwrap();
        eprintln!("B encode (once):        {:?}", t.elapsed());

        let scrolls: Vec<i16> = (0..=(rows - vh) as i16).collect();
        let reps = 20;
        let area = Rect::new(0, 0, cols, vh);

        // --- A: current SlicedImage, per-frame slice of the cached sixel ---
        let mut payload_a = 0usize;
        let t = Instant::now();
        for _ in 0..reps {
            for &s in &scrolls {
                let mut buf = Buffer::empty(area);
                let pos = SignedPosition::from((0, -s));
                SlicedImage::new(&sliced, pos).render(area, &mut buf);
                payload_a = buf[(0, 0)].symbol().len().max(payload_a);
            }
        }
        let a_total = t.elapsed();
        let a_frames = reps * scrolls.len();
        eprintln!(
            "A SlicedImage draw:  {:>8.3} ms/frame  (peak {payload_a} sixel bytes/frame)",
            a_total.as_secs_f64() * 1000.0 / a_frames as f64
        );

        // --- B: old static blit of the whole pre-encoded protocol ---
        // The pre-partial path only drew a fully-visible image; per scroll it
        // re-blits the whole protocol string into the buffer (no slicing).
        let full = Rect::new(0, 0, cols, rows);
        let t = Instant::now();
        for _ in 0..reps {
            for _ in &scrolls {
                let mut buf = Buffer::empty(full);
                ratatui_image::Image::new(&proto).render(full, &mut buf);
            }
        }
        let b_total = t.elapsed();
        eprintln!(
            "B static Image blit: {:>8.3} ms/frame",
            b_total.as_secs_f64() * 1000.0 / (reps * scrolls.len()) as f64
        );

        // --- C: #2-style per-scroll re-encode of the visible pixel slice ---
        let fh = u32::from(f.height);
        let mut payload_c = 0usize;
        let t = Instant::now();
        for &s in &scrolls {
            let y0 = (s.max(0) as u32) * fh;
            let slice_h = u32::from(vh) * fh;
            let cropped = image.crop_imm(
                0,
                y0.min(ih.saturating_sub(1)),
                iw,
                slice_h.min(ih - y0.min(ih - 1)),
            );
            let p = encode(&picker, cropped, Size::new(cols, vh), false).unwrap();
            let mut buf = Buffer::empty(area);
            ratatui_image::Image::new(&p).render(area, &mut buf);
            payload_c = buf[(0, 0)].symbol().len().max(payload_c);
        }
        let c_total = t.elapsed();
        eprintln!(
            "C #2 re-encode/frame: {:>8.3} ms/frame  (peak {payload_c} sixel bytes/frame)",
            c_total.as_secs_f64() * 1000.0 / scrolls.len() as f64
        );
    }

    #[test]
    fn encodes_with_crop_to_cover() {
        // object-fit: cover crops to fill the box (here a wide box from a
        // square source) rather than letterboxing.
        let (image, _) = decode(&red_png()).unwrap();
        let picker = Picker::halfblocks();
        let protocol = encode(&picker, image, Size::new(20, 4), true).unwrap();
        let size = protocol.size();
        assert!(size.width > 0 && size.height > 0);
    }

    /// A Display P3 ICC profile (matrix/TRC), as moxcms writes it.
    fn display_p3_profile() -> Vec<u8> {
        moxcms::ColorProfile::new_display_p3().encode().unwrap()
    }

    /// The colour an sRGB display should show for `color` tagged as P3.
    fn p3_to_srgb(color: [u8; 4]) -> [u8; 4] {
        let conversion =
            color::conversion(&color::Tag::Icc(Arc::from(display_p3_profile()))).unwrap();
        let mut pixel = color;
        conversion.apply_rgba8(&mut pixel, 1);
        pixel
    }

    fn encode_tagged(format: image::ImageFormat, color: [u8; 4], icc: Option<Vec<u8>>) -> Vec<u8> {
        use image::ImageEncoder as _;
        let pixels = image::RgbaImage::from_pixel(4, 4, image::Rgba(color));
        let rgb = DynamicImage::ImageRgba8(pixels.clone()).to_rgb8();
        let mut bytes = Vec::new();
        match format {
            image::ImageFormat::Png => {
                let mut encoder = image::codecs::png::PngEncoder::new(&mut bytes);
                if let Some(icc) = icc {
                    encoder.set_icc_profile(icc).unwrap();
                }
                encoder
                    .write_image(&pixels, 4, 4, image::ExtendedColorType::Rgba8)
                    .unwrap();
            }
            image::ImageFormat::Jpeg => {
                let mut encoder =
                    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 95);
                if let Some(icc) = icc {
                    encoder.set_icc_profile(icc).unwrap();
                }
                encoder
                    .write_image(&rgb, 4, 4, image::ExtendedColorType::Rgb8)
                    .unwrap();
            }
            image::ImageFormat::WebP => {
                let mut encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut bytes);
                if let Some(icc) = icc {
                    encoder.set_icc_profile(icc).unwrap();
                }
                encoder
                    .write_image(&pixels, 4, 4, image::ExtendedColorType::Rgba8)
                    .unwrap();
            }
            other => panic!("{other:?}"),
        }
        bytes
    }

    #[test]
    fn embedded_icc_profiles_convert_to_srgb() {
        // CSS Color 4 #tagged-images: a valid profile places the samples in
        // its colour space; TRust presents in sRGB.
        let color = [40, 160, 220, 255];
        let expected = p3_to_srgb(color);
        assert!(
            expected.iter().zip(color).any(|(a, b)| a.abs_diff(b) >= 5),
            "P3 differs from sRGB: {expected:?}"
        );
        for format in [
            image::ImageFormat::Png,
            image::ImageFormat::Jpeg,
            image::ImageFormat::WebP,
        ] {
            let tagged =
                decode_graphical(&encode_tagged(format, color, Some(display_p3_profile())))
                    .unwrap();
            let untagged = decode_graphical(&encode_tagged(format, color, None)).unwrap();
            // The same coded samples, then the profile's conversion.
            let mut converted: [u8; 4] = untagged.rgba[..4].try_into().unwrap();
            converted = p3_to_srgb(converted);
            assert!(
                tagged.rgba[..4]
                    .iter()
                    .zip(converted)
                    .all(|(a, b)| a.abs_diff(b) <= 1),
                "{format:?}: {:?} vs {converted:?}",
                &tagged.rgba[..4]
            );
        }
        // An invalid profile leaves the image untagged.
        let bogus = decode_graphical(&encode_tagged(
            image::ImageFormat::Png,
            color,
            Some(b"not an ICC profile".to_vec()),
        ))
        .unwrap();
        assert_eq!(&bogus.rgba[..4], &color);
    }

    /// Insert an `ICCRGBG1` application extension (the GIF ICC convention
    /// image's GIF decoder reads) after the logical screen.
    fn gif_with_profile(mut gif: Vec<u8>, profile: &[u8]) -> Vec<u8> {
        let packed = gif[10];
        let table = if packed & 0x80 != 0 {
            3usize << (usize::from(packed & 0x07) + 1)
        } else {
            0
        };
        let mut extension = vec![0x21, 0xff, 11];
        extension.extend_from_slice(b"ICCRGBG1012");
        for block in profile.chunks(255) {
            extension.push(block.len() as u8);
            extension.extend_from_slice(block);
        }
        extension.push(0);
        let at = 13 + table;
        gif.splice(at..at, extension);
        gif
    }

    #[test]
    fn gif_icc_profiles_convert_still_and_animated_frames() {
        let profile = display_p3_profile();
        let still = gif_with_profile(gif_frames(None, 1), &profile);
        let (image, _) = decode(&still).unwrap();
        assert_eq!(
            &image.to_rgba8().as_raw()[..4],
            &p3_to_srgb([255, 0, 0, 255])
        );
        let animated = gif_with_profile(
            gif_frames(Some(image::codecs::gif::Repeat::Infinite), 2),
            &profile,
        );
        let decoded = decode_graphical_image_for_source("https://e.test/p3.gif", animated).unwrap();
        assert_eq!(&decoded.image.rgba[..4], &p3_to_srgb([255, 0, 0, 255]));
        let mut frames = decoded.animation.unwrap().decoder().unwrap();
        frames.next_frame().unwrap();
        let second = frames.next_frame().unwrap().unwrap();
        assert_eq!(&second.image.rgba[..4], &p3_to_srgb([0, 0, 255, 255]));
    }

    /// A 2×1 RGBA PNG with `chunks` placed after IHDR.
    fn png_with_chunks(color: [u8; 4], chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let base = rgba_png(2, 1, color);
        let after_ihdr = 8 + 25;
        let mut bytes = base[..after_ihdr].to_vec();
        for (name, payload) in chunks {
            push_png_chunk(&mut bytes, name, payload);
        }
        bytes.extend_from_slice(&base[after_ihdr..]);
        bytes
    }

    #[test]
    fn png_colour_chunks_follow_their_png3_priority() {
        use std::io::Write as _;
        let linear_gamma = 100_000u32.to_be_bytes().to_vec();
        // gAMA: samples are intensity^gamma; linear mid-grey shows as ~188.
        let linear = decode_graphical(&png_with_chunks(
            [128, 128, 128, 255],
            &[(b"gAMA", linear_gamma.clone())],
        ))
        .unwrap();
        assert!(linear.rgba[0].abs_diff(188) <= 2, "{:?}", &linear.rgba[..4]);
        // sRGB (priority 3) outranks gAMA (priority 4).
        let srgb = decode_graphical(&png_with_chunks(
            [128, 128, 128, 255],
            &[(b"sRGB", vec![0]), (b"gAMA", linear_gamma)],
        ))
        .unwrap();
        assert_eq!(&srgb.rgba[..4], &[128, 128, 128, 255]);
        // cICP Display P3 (12/13/0/1) converts like a P3 profile.
        let color = [40, 160, 220, 255];
        let cicp =
            decode_graphical(&png_with_chunks(color, &[(b"cICP", vec![12, 13, 0, 1])])).unwrap();
        let expected = p3_to_srgb(color);
        assert!(
            cicp.rgba[..4]
                .iter()
                .zip(expected)
                .all(|(a, b)| a.abs_diff(b) <= 2),
            "{:?} vs {expected:?}",
            &cicp.rgba[..4]
        );
        // cICP (priority 1) outranks an iCCP profile.
        let mut iccp = b"Display P3\0\0".to_vec();
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&display_p3_profile()).unwrap();
        iccp.extend_from_slice(&encoder.finish().unwrap());
        let both = decode_graphical(&png_with_chunks(
            color,
            &[(b"cICP", vec![1, 13, 0, 1]), (b"iCCP", iccp.clone())],
        ))
        .unwrap();
        assert_eq!(&both.rgba[..4], &color);
        let profile_only = decode_graphical(&png_with_chunks(color, &[(b"iCCP", iccp)])).unwrap();
        assert_eq!(&profile_only.rgba[..4], &expected);
        // BT.2100 PQ: HDR reference white (code value 0.58) is tone-mapped
        // near SDR white rather than shown as dim grey.
        let pq = decode_graphical(&png_with_chunks(
            [148, 148, 148, 255],
            &[(b"cICP", vec![9, 16, 0, 1])],
        ))
        .unwrap();
        assert!(
            pq.rgba[..3].iter().all(|v| *v >= 230),
            "{:?}",
            &pq.rgba[..4]
        );
    }

    #[test]
    fn animated_avif_sequences_use_the_animation_pipeline() {
        let path = format!(
            "{}/src/img/fixtures/avif/anim-loop2.avif",
            env!("CARGO_MANIFEST_DIR")
        );
        let bytes = std::fs::read(path).unwrap();
        let decoded = decode_graphical_image_for_source("https://e.test/a.avif", bytes).unwrap();
        assert_eq!((decoded.image.width, decoded.image.height), (16, 16));
        assert!(decoded.image.rgba[0] > 245 && decoded.image.rgba[2] < 10);
        let animation = decoded.animation.expect("a three-sample sequence animates");
        let mut frames = animation.decoder().unwrap();
        assert_eq!(frames.loop_count(), AnimationLoopCount::Finite(2));
        let delays: Vec<_> = std::iter::from_fn(|| frames.next_frame().unwrap())
            .map(|frame| frame.delay)
            .collect();
        assert_eq!(delays, vec![Duration::from_millis(250); 3]);
        assert!(animation.decoder_working_set_bytes() >= 16 * 16 * 4 * 6);
    }

    #[test]
    fn svg_image_root_em_and_ex_use_the_roots_own_font_size() {
        // CSS Values 4 #font-relative-lengths: `em` on the root's width and
        // height is its computed font-size, from the initial 16px of a
        // separate image document; `ex` is half of it (#ex's fallback).
        let size = |svg: &str| {
            let info = info(svg.as_bytes()).unwrap();
            (info.width, info.height)
        };
        let ns = r#"xmlns="http://www.w3.org/2000/svg""#;
        assert_eq!(
            size(&format!(r#"<svg {ns} width="2em" height="3ex"/>"#)),
            (32, 24)
        );
        assert_eq!(
            size(&format!(
                r#"<svg {ns} width="2em" height="1em" font-size="10"/>"#
            )),
            (20, 10)
        );
        assert_eq!(
            size(&format!(
                r#"<svg {ns} width="2em" height="2ex" font-size="10" style="font-size:24px"/>"#
            )),
            (48, 24)
        );
        assert_eq!(
            size(&format!(
                r#"<svg {ns} width="3em" height="3em"><style>svg {{ font-size: 5px }}</style></svg>"#
            )),
            (15, 15)
        );
        assert_eq!(
            size(&format!(
                r#"<svg {ns} width="2em" height="2em" font-size="large"/>"#
            )),
            (36, 36)
        );
        // In-document `em` agrees with the root: a 1em square fills the
        // left half of a 2em-wide image.
        let svg = format!(
            r#"<svg {ns} width="2em" height="1em" font-size="10"><rect width="1em" height="1em" fill="red"/></svg>"#
        );
        let image = decode_graphical(svg.as_bytes()).unwrap();
        assert_eq!((image.width, image.height), (20, 10));
        let pixel = |x: usize| &image.rgba[(5 * 20 + x) * 4..(5 * 20 + x) * 4 + 4];
        assert_eq!(pixel(8), &[255, 0, 0, 255]);
        assert_eq!(pixel(12)[3], 0);
    }

    #[test]
    fn inline_svg_em_lengths_use_the_elements_computed_font_size() {
        // An inline SVG's `em` is its element's computed font-size, which the
        // serialized resource carries to the image document.
        let dom = crate::dom::Dom::parse_document(
            r#"<body style="font-size:20px"><svg id=s width="40" height="20" viewBox="0 0 40 20"><rect width="1em" height="1em" fill="red"/></svg>
               <div style="font-size:8px"><svg id=t font-size="200%" width="40" height="20" viewBox="0 0 40 20"><rect width="1em" height="1em" fill="red"/></svg></div></body>"#,
        );
        for (id, edge) in [("s", 20), ("t", 16)] {
            let svg = dom.get_by_id(id).unwrap();
            let (source, _) = dom.svg_image_data(svg, None).expect("paintable SVG");
            let bytes = decode_data_url(&source).unwrap();
            let image = decode_graphical(&bytes).unwrap();
            assert_eq!((image.width, image.height), (40, 20));
            let alpha = |x: usize| image.rgba[(2 * 40 + x) * 4 + 3];
            assert_eq!(alpha(edge - 2), 255, "{id}: inside 1em");
            assert_eq!(alpha(edge + 2), 0, "{id}: outside 1em");
        }
    }
}
