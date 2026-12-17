//! HTML #concept-canvas-color-space, #concept-canvas-color-type and
//! #premultiplied-alpha (WHATWG c4aab9ee). Keep *one* native backing
//! allocation. The default format can be borrowed by tiny-skia directly.
//! Half-float bytes use the native ordering of Float16Array, including
//! for private ImageBitmap transfers. Presentation converts separately.

use super::{MAX_BITMAP_BYTES, convert, sk};
use half::f16;

pub(crate) type Pixel = [f32; 4];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Format {
    // Private bindings use 0 sRGB, 1 linear sRGB, 2 P3, 3 linear P3.
    pub space: u8,
    pub half: bool,
    pub extended: bool,
}

impl Format {
    pub fn new(space: u8, half: bool) -> Self {
        Self {
            space,
            half,
            extended: false,
        }
    }
    pub fn from_settings(n: &[f64]) -> Self {
        Self {
            space: n.get(1).copied().unwrap_or(0.) as u8,
            half: n.get(2) == Some(&1.),
            extended: n.get(3) == Some(&1.),
        }
    }
    pub fn stride(self) -> usize {
        if self.half { 8 } else { 4 }
    }
    /// A same-format opaque scanline needs no (un)premultiplication.
    /// Check the exact binary16 value of one. Testing only one byte (or
    /// a bitwise intersection) would also admit some out-of-range alphas.
    #[inline]
    pub fn opaque_row(self, data: &[u8]) -> bool {
        if self.half {
            data.as_chunks::<8>().0.iter().fold(0u16, |diff, pixel| {
                diff | (u16::from_ne_bytes([pixel[6], pixel[7]]) ^ f16::ONE.to_bits())
            }) == 0
        } else {
            super::opaque_alpha(data)
        }
    }

    pub fn len(self, width: u32, height: u32) -> Option<usize> {
        (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(self.stride())
            .filter(|len| *len <= MAX_BITMAP_BYTES)
    }
    /// Pixel coordinates are already range-checked and clipped by the
    /// caller. Only colors crossing a format boundary need conversion.
    #[inline]
    pub fn load(self, bytes: &[u8]) -> Pixel {
        if self.half {
            std::array::from_fn(|i| f16::from_ne_bytes([bytes[i * 2], bytes[i * 2 + 1]]).to_f32())
        } else {
            std::array::from_fn(|i| f32::from(bytes[i]) / 255.)
        }
    }
    #[inline]
    pub fn store(self, bytes: &mut [u8], color: Pixel) {
        if self.half {
            for (pair, value) in bytes.as_chunks_mut::<2>().0.iter_mut().zip(color) {
                *pair = f16::from_f32(value).to_ne_bytes();
            }
        } else {
            bytes[..4].copy_from_slice(&color.map(byte));
        }
    }
    #[inline]
    pub fn straight_from(self, source: u8, rgba: Pixel) -> Pixel {
        if self.space == source {
            return rgba;
        }
        let [r, g, b, a] = rgba;
        let [r, g, b] = convert([r, g, b], source, self.space);
        [r, g, b, a]
    }
    #[inline]
    pub fn premul_from(self, source: u8, rgba: Pixel) -> Pixel {
        if self.space == source {
            return rgba;
        }
        premultiply(self.straight_from(source, straight(rgba)))
    }
}

#[inline]
pub(super) fn byte(v: f32) -> u8 {
    (v * 255.).round() as u8
}

#[inline]
pub(super) fn premultiply([r, g, b, a]: Pixel) -> Pixel {
    [r * a, g * a, b * a, a]
}

#[inline]
pub(super) fn straight([r, g, b, a]: Pixel) -> Pixel {
    if a <= 0. {
        [0.; 4]
    } else if a == 1. {
        [r, g, b, 1.]
    } else {
        [r / a, g / a, b / a, a]
    }
}

#[derive(Clone)]
enum Samples {
    Unorm(sk::Pixmap),
    Float {
        width: u32,
        height: u32,
        data: Vec<u8>,
    },
}

#[derive(Clone)]
pub(crate) struct Bitmap {
    pub format: Format,
    samples: Samples,
}

impl From<sk::Pixmap> for Bitmap {
    fn from(image: sk::Pixmap) -> Self {
        Self {
            format: Format::default(),
            samples: Samples::Unorm(image),
        }
    }
}

impl Bitmap {
    pub fn new(w: u32, h: u32, format: Format, alpha: bool) -> Option<Self> {
        let len = format.len(w, h)?;
        if len == 0 {
            return None;
        }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len).ok()?;
        bytes.resize(len, 0);
        let mut b = Self::from_bytes(w, h, format, bytes)?;
        if !alpha {
            b.opaque();
        }
        Some(b)
    }
    pub fn from_bytes(w: u32, h: u32, format: Format, bytes: Vec<u8>) -> Option<Self> {
        if bytes.is_empty() || format.len(w, h)? != bytes.len() || format.space > 3 {
            return None;
        }
        let samples = if format.half {
            Samples::Float {
                width: w,
                height: h,
                data: bytes,
            }
        } else {
            Samples::Unorm(sk::Pixmap::from_vec(bytes, sk::IntSize::from_wh(w, h)?)?)
        };
        Some(Self { format, samples })
    }
    pub fn from_samples(
        w: u32,
        h: u32,
        format: Format,
        mut bytes: Vec<u8>,
        premultiplied: bool,
    ) -> Option<Self> {
        if format.len(w, h)? != bytes.len() {
            return None;
        }
        if !premultiplied {
            if format.half {
                for pixel in bytes.as_chunks_mut::<8>().0 {
                    let mut color = format.load(pixel);
                    color[3] = color[3].clamp(0., 1.);
                    format.store(pixel, premultiply(color));
                }
            } else if !super::opaque_alpha(&bytes) {
                for pixel in bytes.as_chunks_mut::<4>().0 {
                    let a = u32::from(pixel[3]);
                    for c in &mut pixel[..3] {
                        *c = ((u32::from(*c) * a + 127) / 255) as u8;
                    }
                }
            }
        }
        Self::from_bytes(w, h, format, bytes)
    }
    pub fn width(&self) -> u32 {
        match &self.samples {
            Samples::Unorm(p) => p.width(),
            Samples::Float { width, .. } => *width,
        }
    }
    pub fn height(&self) -> u32 {
        match &self.samples {
            Samples::Unorm(p) => p.height(),
            Samples::Float { height, .. } => *height,
        }
    }
    pub fn data(&self) -> &[u8] {
        match &self.samples {
            Samples::Unorm(p) => p.data(),
            Samples::Float { data, .. } => data,
        }
    }
    pub fn data_mut(&mut self) -> &mut [u8] {
        match &mut self.samples {
            Samples::Unorm(p) => p.data_mut(),
            Samples::Float { data, .. } => data,
        }
    }
    pub fn pixmap(&self) -> Option<&sk::Pixmap> {
        match &self.samples {
            Samples::Unorm(p) => Some(p),
            _ => None,
        }
    }
    pub fn pixmap_mut(&mut self) -> Option<&mut sk::Pixmap> {
        match &mut self.samples {
            Samples::Unorm(p) => Some(p),
            _ => None,
        }
    }
    pub fn opaque(&mut self) {
        match &mut self.samples {
            Samples::Unorm(p) => {
                for pixel in p.data_mut().as_chunks_mut::<4>().0 {
                    pixel[3] = 255;
                }
            }
            Samples::Float { data, .. } => {
                for pixel in data.as_chunks_mut::<8>().0 {
                    pixel[6..].copy_from_slice(&f16::ONE.to_ne_bytes());
                }
            }
        }
    }
    #[inline]
    pub fn at(&self, index: usize) -> Pixel {
        self.format
            .load(&self.data()[index * self.format.stride()..])
    }
    #[inline]
    pub fn store(&mut self, index: usize, pixel: Pixel) {
        let format = self.format;
        let offset = index * format.stride();
        format.store(
            &mut self.data_mut()[offset..offset + format.stride()],
            pixel,
        );
    }
    /// Non-premultiplied ImageData over the intersection with the bitmap.
    /// The caller zeroes the output first. Return whether any sample is
    /// translucent (the display-list cache can elide opaque blending).
    pub fn read(&self, rect: (i64, i64, u32, u32), dst: Format, out: &mut [u8]) -> bool {
        let (x, y, w, h) = rect;
        let x0 = x.max(0);
        let x1 = x.saturating_add(i64::from(w)).min(i64::from(self.width()));
        let y0 = y.max(0);
        let y1 = y.saturating_add(i64::from(h)).min(i64::from(self.height()));
        if x0 >= x1 || y0 >= y1 {
            return !out.is_empty();
        }
        let mut transparent = x1 - x0 < i64::from(w) || y1 - y0 < i64::from(h);
        let columns = (x1 - x0) as usize;
        for row in y0..y1 {
            let src = (row * self.width() as i64 + x0) as usize;
            let start = (((row - y) * i64::from(w) + x0 - x) as usize) * dst.stride();
            let target = &mut out[start..start + columns * dst.stride()];
            if dst.space == self.format.space && dst.half == self.format.half {
                let offset = src * dst.stride();
                let bytes = &self.data()[offset..offset + target.len()];
                if dst.opaque_row(bytes) {
                    target.copy_from_slice(bytes);
                    continue;
                }
            }
            for (i, slot) in target.chunks_exact_mut(dst.stride()).enumerate() {
                let rgba = self.at(src + i);
                transparent |= rgba[3] < 1.;
                dst.store(slot, dst.straight_from(self.format.space, straight(rgba)));
            }
        }
        transparent
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::Canvas;

    fn make(format: Format, alpha: bool) -> Canvas {
        let mut c = Canvas::new(0, 0, alpha).unwrap();
        c.format = format;
        c.resize(3, 2).unwrap();
        c
    }

    #[test]
    fn canvas_native_scanlines_clip_and_do_not_confuse_out_of_range_alpha_with_one() {
        let format = Format::new(3, true);
        let mut c = make(format, true);
        let mut pixels = vec![0; 3 * 2 * 8];
        let (samples, remainder) = pixels.as_chunks_mut::<8>();
        assert!(remainder.is_empty());
        for p in samples {
            format.store(p, [1.5, -0.5, 0.33325, 1.]);
        }
        assert!(format.opaque_row(&pixels));
        format.store(&mut pixels[24..], [1.5, -0.5, 0.33325, 2.]);
        format.store(&mut pixels[32..], [1.5, -0.5, 0.33325, 0.5]);
        assert!(!format.opaque_row(&pixels));
        c.put(&pixels, 3, 2, &[1., 0., 0., 0., 3., 2.], true, 3);
        let out = c.get_converted(1, 0, 3, 2, true, 3).unwrap();
        assert_eq!(out[0..16], pixels[0..16]);
        assert_eq!(out[16..24], [0; 8]);
        assert_eq!(out[24..32], pixels[0..8]);
        assert_eq!(out[32..40], pixels[32..40]);
    }

    #[test]
    fn canvas_float16_holds_extended_samples_and_round_trips_p3_without_gamut_clipping() {
        let mut c = make(Format::new(0, true), true);
        c.put(
            &[5, 250, 128, 255],
            1,
            1,
            &[1., 0., 0., 0., 1., 1.],
            false,
            2,
        );
        let color = c.bitmap.as_ref().unwrap().at(1);
        assert_eq!(color, [-0.49902344, 0.9980469, 0.43896484, 1.]);
        assert_eq!(
            c.get_converted(1, 0, 1, 1, false, 2).unwrap(),
            [5, 250, 128, 255]
        );
        // Presentation to TRust's sRGB surface cannot change the backing pixels.
        assert_eq!(&c.image().unwrap().image.rgba[4..8], &[0, 255, 112, 255]);
        assert_eq!(c.bitmap.as_ref().unwrap().at(1), color);
        let mut src = [0; 8];
        c.format.store(&mut src, [1.5, -2., 0.125, 0.5]);
        c.put(&src, 1, 1, &[0., 1., 0., 0., 1., 1.], true, 0);
        assert_eq!(c.bitmap.as_ref().unwrap().at(3), [0.75, -1., 0.0625, 0.5]);
        let out = c.get_converted(-1, 1, 2, 1, true, 0).unwrap();
        assert_eq!(out[..8], [0; 8]);
        assert_eq!(out[8..], src);
        let copy = c.take_bitmap().unwrap().0;
        assert_eq!(copy.format, Format::new(0, true));
        assert_eq!(c.get_converted(0, 1, 1, 1, true, 0).unwrap(), [0; 8]);
    }

    #[test]
    fn canvas_color_format_is_stable_across_context_loss_and_opaque_reset() {
        for space in 0..=3 {
            for half in [false, true] {
                let f = Format::new(space, half);
                let mut c = make(f, false);
                assert_eq!(c.bitmap.as_ref().unwrap().data().len(), f.stride() * 6);
                assert_eq!(c.bitmap.as_ref().unwrap().at(0), [0., 0., 0., 1.]);
                c.put(
                    &[127, 17, 192, 3],
                    1,
                    1,
                    &[0., 0., 0., 0., 1., 1.],
                    false,
                    space,
                );
                assert_eq!(
                    c.get_converted(0, 0, 1, 1, false, space).unwrap(),
                    [127, 17, 192, 255]
                );
                assert!(c.resize(u32::MAX, u32::MAX).is_none());
                assert!(c.lost());
                c.resize(1, 1).unwrap();
                assert_eq!(c.format, f);
                assert!(!c.lost());
                assert_eq!(
                    c.get_converted(0, 0, 1, 1, false, space).unwrap(),
                    [0, 0, 0, 255]
                );
            }
        }
        assert_eq!(Format::new(0, true).len(8192, 4096), Some(MAX_BITMAP_BYTES));
        assert_eq!(Format::new(0, true).len(8192, 4097), None);
    }
}
