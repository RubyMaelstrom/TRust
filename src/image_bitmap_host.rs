//! HTML #dom-createImageBitmap / #cropped-to-the-source-rectangle-with-formatting.
//! Local WHATWG snapshot e5071a20 (2026-09-06). Bitmap bytes stay in privately
//! rooted JS typed arrays, so closing or collecting a bitmap releases its storage.
use super::{Ctx, Value, host_arg_string};
use crate::canvas::Format;
use crate::page_images::FetchedImage;
use image::{ImageDecoder, RgbaImage, imageops::FilterType};
use std::sync::{Arc, Mutex, Weak};

const MAX_BYTES: usize = 256 * 1024 * 1024;

fn byte_len(width: u32, height: u32) -> Option<usize> {
    let size = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    (width != 0 && height != 0 && size <= MAX_BYTES).then_some(size)
}

fn decode(bytes: &[u8], from_image: bool, ignore_profile: bool) -> Option<Pixels> {
    // A CUR uses the ICO directory format with a different signature.
    // It is the extra raster format recognized by the page image loader.
    if crate::img::cur_hotspot(bytes).is_some() {
        let (image, _) = crate::img::decode_cur(bytes).ok()?;
        byte_len(image.width(), image.height())?;
        return Some(Pixels::rgba((image.into_rgba8(), false), Format::default()));
    }
    // AVIF's transformative properties (clap, irot, imir) are part of
    // producing its image, not EXIF-style orientation metadata, so they apply
    // whatever `imageOrientation` says.
    if let Some(image) = crate::img::decode_avif_rgba(bytes, MAX_BYTES as u64) {
        let image = image.ok()?;
        byte_len(image.width(), image.height())?;
        return Some(Pixels::rgba((image, false), Format::default()));
    }
    if let Some(result) = crate::img::decode_canvas_svg(bytes) {
        let (image, space) = result.ok()?;
        byte_len(image.width(), image.height())?;
        return Some(Pixels::rgba((image, false), Format::new(space, false)));
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let jpeg = reader.format() == Some(image::ImageFormat::Jpeg);
    let png = reader.format() == Some(image::ImageFormat::Png);
    let mut limits = crate::img::raster_limits();
    limits.max_alloc = Some(MAX_BYTES as u64);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    let (width, height) = decoder.dimensions();
    byte_len(width, height)?;
    let orientation = if from_image {
        decoder.orientation().ok()?
    } else {
        image::metadata::Orientation::NoTransforms
    };
    // CSS Color 4 #tagged-images. Keep out-of-gamut components when
    // decoding a canvas source. The page's sRGB display preview has
    // already been projected to the narrower display gamut.
    let tag = if ignore_profile {
        None
    } else if png {
        crate::img::color::png_tag(bytes)
    } else {
        crate::img::color::icc_tag(decoder.icc_profile().ok().flatten())
    };
    // JPEG decoders normally discard K in their fallback RGB projection.
    // Transform the original device values into the widest 2D output space
    // before the narrower presentation path can clip the cyan primary.
    if jpeg
        && matches!(&tag, Some(crate::img::color::Tag::Icc(profile)) if crate::img::color::is_cmyk_profile(profile))
        && let Some(image) =
            crate::img::jpeg_cmyk::decode(bytes, crate::img::MAX_DIMENSION, MAX_BYTES as u64, true)
    {
        let mut image = image::DynamicImage::ImageRgb8(image);
        image.apply_orientation(orientation);
        return Some(Pixels::rgba(
            (image.into_rgba8(), false),
            Format::new(2, false),
        ));
    }
    let conversion = tag.as_ref().and_then(crate::img::color::conversion);
    let mut image = image::DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    let (width, height) = (image.width(), image.height());
    let matrix = conversion.as_ref().and_then(|cms| cms.linear_rgb());
    if matrix.is_none()
        && let Some(cms) = conversion
    {
        image = cms.apply_image(image);
    }
    if matrix.is_some() || image.color().bytes_per_pixel() > image.color().channel_count() {
        let format = Format::new(u8::from(matrix.is_some()), true);
        let len = format.len(width, height)?;
        let mut bytes = Vec::with_capacity(len);
        for p in image.into_rgba16().into_raw().as_chunks::<4>().0 {
            let [r, g, b, a] = p.map(|v| f32::from(v) / 65535.);
            let rgb = [r, g, b];
            let [r, g, b] = matrix.as_ref().map_or(rgb, |m| m.apply(rgb));
            for value in [r, g, b, a] {
                bytes.extend_from_slice(&half::f16::from_f32(value).to_ne_bytes());
            }
        }
        return Some(Pixels {
            width,
            height,
            format,
            bytes,
            pre: false,
        });
    }
    Some(Pixels::rgba((image.into_rgba8(), false), Format::default()))
}

/// HTML #imagesources / #dom-createimagebitmap. Snapshot the presented frame,
/// without the player's controls, poster, subtitles or CSS transforms. The
/// field dimensions include any sample-aspect-ratio correction.
pub(super) fn video(
    frame: &crate::media::frame::VideoFrame,
    raw: bool,
) -> Option<crate::canvas::Bitmap> {
    use crate::img::color::{Tag, conversion};
    let (w, h) = (frame.width, frame.height);
    let (width, height) = (frame.display_width, frame.display_height);
    byte_len(w, h)?;
    byte_len(width, height)?;
    if !frame.valid() {
        return None;
    }
    // H.273 (2024) §§8.1-8.3. The Y'CbCr matrix already expands the
    // quantization range, so the RGB input to the transfer curve is full.
    let display = if raw {
        None
    } else {
        crate::img::color::SdrVideo::new(frame.color.primaries, frame.color.transfer)
    };
    let cms = if raw || display.is_some() {
        None
    } else {
        conversion(&Tag::Cicp {
            primaries: frame.color.primaries,
            transfer: frame.color.transfer,
            full_range: true,
            peak: None,
        })
    };
    let mut source = if let Some(display) = display {
        let format = Format::new(1, true);
        let mut bytes = vec![0; format.len(w, h)?];
        let matrix = frame.rgb_rows();
        for (y, row) in bytes.chunks_exact_mut(w as usize * 8).enumerate() {
            for (x, pixel) in row.as_chunks_mut::<8>().0.iter_mut().enumerate() {
                let (l, u, v) = frame.sample(x, y);
                let rgb = matrix.map(|[a, b, c, d]| l as f32 * a + u as f32 * b + v as f32 * c + d);
                let [r, g, b] = display.linear_rgb(rgb);
                format.store(pixel, [r, g, b, 1.]);
            }
        }
        Pixels {
            width: w,
            height: h,
            bytes,
            format,
            pre: true,
        }
    } else if frame.bit_depth == 8 && cms.is_none() {
        let (rgba, _, _) = frame.to_rgba(1)?;
        Pixels {
            width: w,
            height: h,
            bytes: rgba,
            format: Format::default(),
            pre: true,
        }
    } else {
        let matrix = cms.as_ref().and_then(|profile| profile.linear_rgb());
        let format = Format::new(u8::from(matrix.is_some()), true);
        let mut bytes = vec![0; format.len(w, h)?];
        let rows = frame.rgb_rows();
        let mut line = vec![0.; w as usize * 3];
        for (y, row) in bytes.chunks_exact_mut(w as usize * 8).enumerate() {
            for (x, rgb) in line.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let (l, u, v) = frame.sample(x, y);
                *rgb = rows.map(|[a, b, c, d]| {
                    (l as f32 * a + u as f32 * b + v as f32 * c + d).clamp(0., 1.)
                });
            }
            if matrix.is_none()
                && let Some(cms) = &cms
            {
                cms.apply_rgb_f32(&mut line);
            }
            for (pixel, &rgb) in row
                .as_chunks_mut::<8>()
                .0
                .iter_mut()
                .zip(line.as_chunks::<3>().0)
            {
                let [r, g, b] = matrix.as_ref().map_or(rgb, |m| m.apply(rgb));
                format.store(pixel, [r, g, b, 1.]);
            }
        }
        Pixels {
            width: w,
            height: h,
            bytes,
            format,
            pre: true,
        }
    };
    if (w, h) != (width, height) {
        source = source.formatted(&[
            0.,
            0.,
            f64::NAN,
            f64::NAN,
            width.into(),
            height.into(),
            0.,
            -1.,
            1.,
        ])?;
    }
    crate::canvas::Bitmap::from_bytes(width, height, source.format, source.bytes)
}

/// HTML image records keep compressed data until the first pixel consumer.
/// Reuse the result of a preceding decode() with matching options.
pub(super) fn loaded<'s>(
    ctx: &mut Ctx<'s>,
    image: &Arc<FetchedImage>,
    ignore_profile: bool,
    flip: bool,
) -> Option<Value<'s>> {
    // HTML #img-good. A corrupt image with a decodable header can
    // still present partial rows. Such a fallback is never a successful
    // decode for drawing APIs, even if every missing row is transparent.
    let prepared = if ignore_profile || flip {
        None
    } else {
        ctx.host::<super::HostState>()
            .and_then(|s| s.image_decodes.as_ref()?.get(image))
    };
    let pixels = match prepared {
        Some(cached) => cached?,
        None => Arc::new(decode(&image.body, !flip, ignore_profile)?),
    };
    let samples = ctx.make_uint8array(&pixels.bytes).ok()?;
    Some(ctx.make_array(vec![
        samples,
        Value::Num(f64::from(pixels.format.space)),
        Value::Bool(pixels.format.half),
    ]))
}

/// HTML #dom-img-decode. Keep explicitly prepared pixels available for
/// subsequent consumers, without copying them all into the script heap.
/// Cache by shared response identity so neither URL reuse nor a redirect
/// grants access to another request. No lock spans actual decoding.
#[derive(Default)]
pub(super) struct ImageDecodes(Mutex<PreparedImages>);

#[derive(Default)]
struct PreparedImages {
    bytes: usize,
    entries: std::collections::VecDeque<PreparedImage>,
}

struct PreparedImage {
    response: Weak<FetchedImage>,
    pixels: Option<Arc<Pixels>>,
}

impl ImageDecodes {
    pub(super) fn bytes(&self) -> usize {
        let cache = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.bytes + cache.entries.capacity() * std::mem::size_of::<PreparedImage>()
    }

    fn get(&self, image: &Arc<FetchedImage>) -> Option<Option<Arc<Pixels>>> {
        let key = Arc::downgrade(image);
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .iter()
            .rev()
            .find(|entry| Weak::ptr_eq(&entry.response, &key))
            .map(|entry| entry.pixels.clone())
    }

    pub(super) fn known_result(&self, image: &Arc<FetchedImage>) -> Option<bool> {
        self.get(image).map(|pixels| pixels.is_some())
    }

    pub(super) fn prepare(&self, image: &Arc<FetchedImage>) -> bool {
        if let Some(pixels) = self.get(image) {
            return pixels.is_some();
        }
        let pixels = decode(&image.body, true, false).map(Arc::new);
        let success = pixels.is_some();
        const MAX_CACHE_BYTES: usize = 32 * 1024 * 1024;
        const MAX_CACHE_ENTRIES: usize = 32;
        let size = pixels.as_ref().map_or(0, |p| p.bytes.capacity());
        if size > MAX_CACHE_BYTES {
            return success;
        }
        let response = Arc::downgrade(image);
        let mut cache = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let PreparedImages { entries, bytes } = &mut *cache;
        entries.retain(|entry| {
            if entry.response.strong_count() == 0 || Weak::ptr_eq(&response, &entry.response) {
                *bytes -= entry.pixels.as_ref().map_or(0, |p| p.bytes.capacity());
                false
            } else {
                true
            }
        });
        while entries.len() >= MAX_CACHE_ENTRIES || *bytes + size > MAX_CACHE_BYTES {
            let Some(evicted) = entries.pop_front() else {
                break;
            };
            *bytes -= evicted.pixels.as_ref().map_or(0, |p| p.bytes.capacity());
        }
        *bytes += size;
        entries.push_back(PreparedImage { response, pixels });
        success
    }
}

/// HTML #cropped-to-the-source-rectangle-with-formatting. Resolve the
/// signed rectangle and output dimensions once for both sample formats.
struct Plan {
    x: i64,
    y: i64,
    width: u32,
    height: u32,
    out_width: u32,
    out_height: u32,
    premultiplied: bool,
}

fn plan(size: (u32, u32), format: Format, input_premultiplied: bool, n: &[f64]) -> Option<Plan> {
    if n.len() != 9 {
        return None;
    }
    let (x, y, width, height) = if n[2].is_nan() {
        (0, 0, size.0, size.1)
    } else {
        let (sx, sy, w, h) = (n[0] as i64, n[1] as i64, n[2] as i64, n[3] as i64);
        (
            sx.checked_add(w.min(0))?,
            sy.checked_add(h.min(0))?,
            u32::try_from(w.unsigned_abs()).ok()?,
            u32::try_from(h.unsigned_abs()).ok()?,
        )
    };
    if format.len(width, height)? == 0 {
        return None;
    }
    let dimension = |v: f64, other: f64, d: u32, o: u32| {
        if !v.is_nan() {
            Some(v as u32)
        } else if other.is_nan() {
            Some(d)
        } else {
            u32::try_from((u64::from(d) * u64::from(other as u32)).div_ceil(u64::from(o))).ok()
        }
    };
    let out_width = dimension(n[4], n[5], width, height)?;
    let out_height = dimension(n[5], n[4], height, width)?;
    if format.len(out_width, out_height)? == 0 {
        return None;
    }
    let premultiplied = if n[7] < 0. {
        input_premultiplied
    } else {
        n[7] != 0.
    };
    Some(Plan {
        x,
        y,
        width,
        height,
        out_width,
        out_height,
        premultiplied,
    })
}

struct Pixels {
    width: u32,
    height: u32,
    bytes: Vec<u8>,
    format: Format,
    pre: bool,
}

impl Pixels {
    fn rgba((image, pre): (RgbaImage, bool), format: Format) -> Self {
        Self {
            width: image.width(),
            height: image.height(),
            bytes: image.into_raw(),
            format,
            pre,
        }
    }

    fn formatted(self, n: &[f64]) -> Option<Self> {
        let f = self.format;
        if !f.half {
            let image = RgbaImage::from_raw(self.width, self.height, self.bytes)?;
            return Some(Self::rgba(format(image, self.pre, n)?, f));
        }
        let Plan {
            x,
            y,
            width,
            height,
            out_width,
            out_height,
            premultiplied,
        } = plan((self.width, self.height), f, self.pre, n)?;
        let flip = n[6] != 0.;
        let resize = width != out_width || height != out_height;
        if !resize
            && !flip
            && x == 0
            && y == 0
            && width == self.width
            && height == self.height
            && self.pre == premultiplied
        {
            return Some(self);
        }
        // The byte image resizer would discard negative and HDR channels.
        // Read the crop (transparent outside the source) without allocating
        // a second potentially enormous intermediate surface.
        let mut bytes = vec![0; f.len(out_width, out_height)?];
        let get = |i: i64, j: i64| {
            let col = x.saturating_add(i.clamp(0, i64::from(width) - 1));
            let row = y.saturating_add(j.clamp(0, i64::from(height) - 1));
            if col < 0 || col >= i64::from(self.width) || row < 0 || row >= i64::from(self.height) {
                return [0.; 4];
            }
            let start = 8 * (row as usize * self.width as usize + col as usize);
            f.load(&self.bytes[start..start + 8])
        };
        let sw = f64::from(width) / f64::from(out_width);
        let sh = f64::from(height) / f64::from(out_height);
        for row in 0..out_height {
            let sy = (f64::from(if flip { out_height - 1 - row } else { row }) + 0.5) * sh;
            for col in 0..out_width {
                let sx = (f64::from(col) + 0.5) * sw;
                let mut color = if !resize || n[8] == 0. {
                    get(sx as i64, sy as i64)
                } else {
                    let lerp = |a: [f32; 4], b: [f32; 4], t: f32| -> [f32; 4] {
                        std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
                    };
                    let (u, v) = ((sx - 0.5).floor() as i64, (sy - 0.5).floor() as i64);
                    let line = |j| lerp(get(u, j), get(u + 1, j), (sx - 0.5 - u as f64) as f32);
                    lerp(line(v), line(v + 1), (sy - 0.5 - v as f64) as f32)
                };
                if premultiplied != self.pre {
                    let a = color[3];
                    for c in &mut color[..3] {
                        *c = if premultiplied {
                            *c * a
                        } else if a == 0. {
                            0.
                        } else {
                            *c / a
                        };
                    }
                }
                let start = 8 * (row as usize * out_width as usize + col as usize);
                f.store(&mut bytes[start..start + 8], color);
            }
        }
        Some(Self {
            width: out_width,
            height: out_height,
            bytes,
            format: f,
            pre: premultiplied,
        })
    }
}

/// `[sx, sy, sw, sh, resizeWidth, resizeHeight, flipY, alpha, quality]`.
/// A missing rectangle/dimension is represented only by the private binding's NaN.
fn format(mut input: RgbaImage, input_premultiplied: bool, n: &[f64]) -> Option<(RgbaImage, bool)> {
    let Plan {
        x,
        y,
        width,
        height,
        out_width,
        out_height,
        premultiplied,
    } = plan(
        input.dimensions(),
        Format::default(),
        input_premultiplied,
        n,
    )?;
    if x != 0 || y != 0 || width != input.width() || height != input.height() {
        let mut cropped = RgbaImage::new(width, height);
        // Intersect before iterating: a distant crop is transparent, without a
        // loop over an attacker-selected off-image coordinate range.
        let left = x.max(0);
        let top = y.max(0);
        let right = (x + width as i64).min(input.width() as i64);
        let bottom = (y + height as i64).min(input.height() as i64);
        for row in top..bottom {
            for col in left..right {
                cropped.put_pixel(
                    (col - x) as u32,
                    (row - y) as u32,
                    *input.get_pixel(col as u32, row as u32),
                );
            }
        }
        input = cropped;
    }
    if input.width() != out_width || input.height() != out_height {
        let quality = match n[8] as u8 {
            0 => FilterType::Nearest,
            2 => FilterType::CatmullRom,
            3 => FilterType::Lanczos3,
            _ => FilterType::Triangle,
        };
        input = image::imageops::resize(&input, out_width, out_height, quality);
    }
    if n[6] != 0. {
        image::imageops::flip_vertical_in_place(&mut input);
    }
    // Preserve the source representation for default. Explicit alpha options
    // are applied once, including when the source is another ImageBitmap.
    if premultiplied != input_premultiplied {
        for pixel in input.pixels_mut() {
            let alpha = pixel[3] as u32;
            for channel in 0..3 {
                pixel[channel] = if premultiplied {
                    ((pixel[channel] as u32 * alpha + 127) / 255) as u8
                } else {
                    (pixel[channel] as u32 * 255 + alpha / 2)
                        .checked_div(alpha)
                        .unwrap_or(0)
                        .min(255) as u8
                };
            }
        }
    }
    Some((input, premultiplied))
}

/// HTML #dom-createImageBitmap, vector sources. Select a concrete
/// viewport for an element with no natural dimensions. A Blob must
/// supply its own. Resolve the crop before allocating a target raster.
fn vector_bitmap(bytes: &[u8], element: bool, n: &[f64]) -> Option<Pixels> {
    let viewport = if element && !n[4].is_nan() && !n[5].is_nan() {
        let size = (n[4] as u32, n[5] as u32);
        byte_len(size.0, size.1)?;
        Some(size)
    } else {
        None
    };
    let svg = crate::img::BitmapSvg::parse(bytes, viewport)?;
    let p = plan(svg.size(), Format::default(), false, n)?;
    let (image, space) =
        svg.rasterize((p.x, p.y, p.width, p.height), (p.out_width, p.out_height))?;
    // A very large output can exceed the SVG decoder's raster budget.
    // The ordinary formatter applies the remaining scale, alpha and flip.
    let result = format(
        image,
        false,
        &[
            0.,
            0.,
            f64::NAN,
            f64::NAN,
            f64::from(p.out_width),
            f64::from(p.out_height),
            n[6],
            n[7],
            n[8],
        ],
    )?;
    Some(Pixels::rgba(result, Format::new(space, false)))
}

pub(super) fn call<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    let op = host_arg_string(ctx, args, 0);
    if op == "slots" {
        let candidate = args.get(1).cloned().unwrap_or(Value::Undefined);
        return Ok(super::shared_slot(
            ctx,
            |state| &mut state.image_bitmap_slots,
            candidate,
        ));
    }
    let Some(numbers) = args.get(1) else {
        return Ok(Value::Null);
    };
    let length = ctx
        .member_get(numbers, "length")?
        .as_num_opt()
        .unwrap_or(0.) as usize;
    if length > 16 {
        return Ok(Value::Null);
    }
    let mut n = Vec::with_capacity(length);
    for index in 0..length {
        n.push(
            ctx.member_get(numbers, &index.to_string())?
                .as_num_opt()
                .unwrap_or(f64::NAN),
        );
    }
    if op == "vector" && n.len() == 9 {
        let Some(bytes) = args
            .get(2)
            .and_then(Value::as_num_opt)
            .and_then(|token| super::image_host::payload_bytes(ctx, token as u64))
        else {
            return Ok(Value::Null);
        };
        return record(ctx, vector_bitmap(&bytes, true, &n));
    }
    let Some(bytes) = args.get(2).and_then(|v| ctx.typed_array_bytes(v)) else {
        return Ok(Value::Null);
    };
    let result = if op == "decode" && n.len() == 10 {
        if crate::img::looks_like_svg(&bytes) {
            vector_bitmap(&bytes, false, &n[..9])
        } else {
            decode(&bytes, n[6] == 0., n[9] != 0.).and_then(|img| img.formatted(&n[..9]))
        }
    } else if (op == "raw" && n.len() == 14) || (op == "bitmap" && n.len() == 15) {
        let (width, height) = (n[0] as u32, n[1] as u32);
        let mut input = Format::new(n[3] as u8, n[2] != 0.);
        if input.len(width, height) != Some(bytes.len()) || input.space > 3 {
            return Ok(Value::Null);
        }
        let pre = n[4] != 0.;
        if op == "bitmap" {
            input.extended = n[5] != 0.;
            Pixels {
                width,
                height,
                bytes,
                format: input,
                pre,
            }
            .formatted(&n[6..])
        } else {
            // WebGL's byte upload bridge consumes sRGB. Resolve extended
            // channels at this boundary, never during createImageBitmap.
            let rgba = if !input.half && input.space == 0 {
                bytes
            } else {
                let mut rgba = Vec::with_capacity(byte_len(width, height).unwrap_or(0));
                for p in bytes.chunks_exact(input.stride()) {
                    let mut v = input.load(p);
                    let a = v[3].clamp(0., 1.);
                    if pre && a > 0. {
                        for c in &mut v[..3] {
                            *c /= a;
                        }
                    }
                    let mut output = Format::default().straight_from(input.space, v);
                    if pre {
                        for c in &mut output[..3] {
                            *c = c.clamp(0., 1.) * a;
                        }
                    }
                    rgba.extend(output.map(|v| (v * 255.).round() as u8));
                }
                rgba
            };
            RgbaImage::from_raw(width, height, rgba)
                .and_then(|img| format(img, pre, &n[5..]))
                .map(|r| Pixels::rgba(r, Format::default()))
        }
    } else {
        None
    };
    record(ctx, result)
}

fn record<'s>(ctx: &mut Ctx<'s>, result: Option<Pixels>) -> Result<Value<'s>, Value<'s>> {
    let Some(image) = result else {
        return Ok(Value::Null);
    };
    let pixels = ctx.make_uint8array(&image.bytes)?;
    // Do not let inherited setters/thenables expose opaque source pixels.
    let record = ctx.new_object_with_proto(&Value::Null);
    for (i, value) in [
        Value::Num(image.width as f64),
        Value::Num(image.height as f64),
        pixels,
        Value::Bool(true),
        Value::Num(1.),
        Value::Bool(image.pre),
        Value::Undefined,
        Value::Num(f64::from(image.format.space)),
        Value::Bool(image.format.half),
        Value::Bool(image.format.extended),
    ]
    .into_iter()
    .enumerate()
    {
        ctx.member_set(&record, &i.to_string(), value)?;
    }
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn options() -> [f64; 9] {
        [0., 0., f64::NAN, f64::NAN, f64::NAN, f64::NAN, 0., -1., 0.]
    }
    #[test]
    fn image_decode_cache_retains_recent_responses_without_owning_requests() {
        let cache = ImageDecodes::default();
        let response = || {
            Arc::new(FetchedImage::new(
                200,
                Arc::from(crate::img::red_png()),
                vec![],
                None,
            ))
        };
        let mut images = Vec::new();
        for _ in 0..40 {
            let image = response();
            assert_eq!(cache.known_result(&image), None);
            assert!(cache.prepare(&image));
            images.push(image);
        }
        assert!(cache.get(&images[0]).is_none());
        let last = images.pop().unwrap();
        let pixels = cache.get(&last).unwrap().unwrap();
        assert!(cache.prepare(&last));
        assert!(Arc::ptr_eq(&pixels, &cache.get(&last).unwrap().unwrap()));
        assert_eq!(Arc::strong_count(&last), 1);
        drop(images);
        let invalid = Arc::new(FetchedImage::new(200, Arc::from([1, 2, 3]), vec![], None));
        assert!(!cache.prepare(&invalid));
        assert_eq!(cache.known_result(&invalid), Some(false));
        assert_eq!(cache.0.lock().unwrap().entries.len(), 2);
    }

    #[test]
    fn video_bitmap_uses_display_light_for_standard_dynamic_range() {
        use crate::media::{
            frame::{Layout, Plane, VideoFrame},
            track::ColorInfo,
        };
        let mut frame = VideoFrame {
            width: 4,
            height: 1,
            display_width: 4,
            display_height: 1,
            pts: 0,
            duration: 1,
            bit_depth: 8,
            layout: Layout::Planar {
                chroma_shift: (1, 1),
            },
            color: ColorInfo {
                matrix: 6,
                transfer: 6,
                primaries: 6,
                full_range: false,
            },
            planes: vec![
                Plane::u8(vec![16, 25, 126, 235], 4, 4, 1),
                Plane::u8(vec![128; 2], 2, 2, 1),
                Plane::u8(vec![128; 2], 2, 2, 1),
            ],
        };
        for transfer in [1, 6, 14, 15] {
            frame.color.transfer = transfer;
            let image = video(&frame, false).unwrap();
            let raw = video(&frame, true).unwrap();
            for (i, y) in [16., 25., 126., 235.].into_iter().enumerate() {
                let v: f32 = (y - 16.) / 219.;
                let linear = Format::new(1, true).premul_from(image.format.space, image.at(i));
                for component in &linear[..3] {
                    assert!((v.powf(2.4) - component).abs() < 0.0004, "{i}: {linear:?}");
                }
                assert!((raw.at(i)[0] - v).abs() <= 1. / 255.);
            }
        }
        frame.color.transfer = 13;
        let srgb = video(&frame, false).unwrap();
        let encoded = Format::default().premul_from(srgb.format.space, srgb.at(2));
        assert!((encoded[0] - 110. / 219.).abs() < 0.01);
    }

    #[test]
    fn video_bitmap_uses_native_samples_and_display_dimensions() {
        use crate::media::{
            frame::{Layout, Plane, VideoFrame},
            track::ColorInfo,
        };
        let mut frame = VideoFrame {
            width: 2,
            height: 1,
            display_width: 4,
            display_height: 1,
            pts: 0,
            duration: 1,
            bit_depth: 10,
            layout: Layout::Planar {
                chroma_shift: (1, 1),
            },
            color: ColorInfo {
                matrix: 9,
                transfer: 14,
                primaries: 9,
                full_range: false,
            },
            planes: vec![
                Plane::u16(vec![294, 294], 2, 2, 1),
                Plane::u16(vec![387], 1, 1, 1),
                Plane::u16(vec![960], 1, 1, 1),
            ],
        };
        let image = video(&frame, false).unwrap();
        assert_eq!((image.width(), image.height()), (4, 1));
        assert!(image.format.half);
        let [r, g, b, a] = Format::new(1, true).premul_from(image.format.space, image.at(3));
        assert!(r > 1.5 && g < 0. && b < 0. && a == 1., "{r} {g} {b} {a}");
        let raw = video(&frame, true).unwrap();
        assert_eq!(raw.format.space, 0);
        assert!(raw.at(0)[0] <= 1.);
        frame.display_width = u32::MAX;
        assert!(video(&frame, false).is_none());
    }

    #[test]
    fn image_bitmap_color_manages_four_component_jpegs_before_rgb_conversion() {
        for bytes in [
            &include_bytes!("img/fixtures/cmyk/cmyk-adobe.jpg")[..],
            &include_bytes!("img/fixtures/cmyk/ycck-adobe.jpg")[..],
        ] {
            let image = decode(bytes, true, false).unwrap();
            assert_eq!(image.format.space, 2);
            let i = (4 * 32 + 20) * 4;
            let pixel = image.format.load(&image.bytes[i..i + 4]);
            let [r, g, b, a] = Format::default().straight_from(2, pixel);
            assert!(
                r < 0.03
                    && (g * 255. - 173.).abs() <= 5.
                    && (b * 255. - 239.).abs() <= 5.
                    && a == 1.,
                "{pixel:?} -> {r} {g} {b} {a}"
            );
            let raw = decode(bytes, true, true).unwrap();
            assert_eq!(raw.format.space, 0);
            assert_ne!(image.bytes, raw.bytes);
        }
    }

    #[test]
    fn crop_padding_negative_extents_flip_and_aspect_resize() {
        let image = RgbaImage::from_raw(
            2,
            2,
            vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
            ],
        )
        .unwrap();
        let mut n = options();
        n[..4].copy_from_slice(&[1., 2., -2., -2.]);
        n[6] = 1.;
        let (cropped, _) = format(image.clone(), false, &n).unwrap();
        assert_eq!(
            cropped.into_raw(),
            [0, 0, 0, 0, 0, 0, 255, 255, 0, 0, 0, 0, 255, 0, 0, 255]
        );
        let mut n = options();
        n[..4].copy_from_slice(&[0., 0., 2., 1.]);
        n[5] = 3.;
        assert_eq!(format(image, false, &n).unwrap().0.dimensions(), (6, 3));
    }
    #[test]
    fn alpha_is_converted_once_and_allocations_are_bounded() {
        let image = RgbaImage::from_raw(1, 1, vec![200, 100, 50, 128]).unwrap();
        let mut n = options();
        n[7] = 1.;
        let (image, premultiplied) = format(image, false, &n).unwrap();
        assert!(premultiplied);
        assert_eq!(image.as_raw(), &[100, 50, 25, 128]);
        let (again, _) = format(image.clone(), true, &n).unwrap();
        assert_eq!(again, image);
        n[4] = u32::MAX as f64;
        assert!(format(image, true, &n).is_none());
    }
}
