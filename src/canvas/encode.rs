//! HTML #a-serialisation-of-the-bitmap-as-a-file. Serialize the backing
//! space rather than the color-corrected screen preview. PNG 3 §§11.3.2,
//! 11.3.5: one profile (sRGB or iCCP) and a 96 dpi pHYs chunk.

use super::bitmap::{byte, straight};
use super::{Bitmap, Canvas};
use image::ImageEncoder;
use moxcms::{
    ColorProfile, LocalizableString, MatrixCoefficients, ProfileText, RenderingIntent,
    ToneReprCurve, TransferCharacteristics,
};
use std::sync::OnceLock;

fn profile(space: u8) -> Option<&'static [u8]> {
    static PROFILES: [OnceLock<Option<Vec<u8>>>; 4] = [const { OnceLock::new() }; 4];
    PROFILES
        .get(usize::from(space))?
        .get_or_init(|| {
            let mut p = if space & 2 == 0 {
                ColorProfile::new_srgb()
            } else {
                ColorProfile::new_display_p3()
            };
            p.rendering_intent = RenderingIntent::RelativeColorimetric;
            if let Some(metadata) = p.cicp.as_mut() {
                metadata.full_range = true;
                metadata.matrix_coefficients = MatrixCoefficients::Identity;
                if space & 1 != 0 {
                    metadata.transfer_characteristics = TransferCharacteristics::Linear;
                }
            }
            if space & 1 != 0 {
                let linear = ToneReprCurve::Parametric(vec![1.]);
                p.red_trc = Some(linear.clone());
                p.green_trc = Some(linear.clone());
                p.blue_trc = Some(linear);
                let name = if space == 1 {
                    "Linear sRGB"
                } else {
                    "Linear Display P3"
                };
                p.description = Some(ProfileText::Localizable(vec![LocalizableString::new(
                    "en".into(),
                    "US".into(),
                    name.into(),
                )]));
            }
            p.encode().ok()
        })
        .as_deref()
}

fn png_header(
    out: &mut Vec<u8>,
    width: u32,
    height: u32,
    space: u8,
    half: bool,
) -> Option<png::Writer<&mut Vec<u8>>> {
    let mut info = png::Info::with_size(width, height);
    if space != 0 {
        info.icc_profile = Some(profile(space)?.into());
    }
    let mut encoder = png::Encoder::with_info(out, info).ok()?;
    encoder.set_depth(if half {
        png::BitDepth::Sixteen
    } else {
        png::BitDepth::Eight
    });
    encoder.set_color(png::ColorType::Rgba);
    if space == 0 {
        encoder.set_source_srgb(png::SrgbRenderingIntent::RelativeColorimetric);
    }
    // 96 / 0.0254 pixels per metre, nearest representable integer.
    encoder.set_pixel_dims(Some(png::PixelDimensions {
        xppu: 3780,
        yppu: 3780,
        unit: png::Unit::Meter,
    }));
    encoder.set_compression(png::Compression::Fast);
    encoder.write_header().ok()
}

pub(crate) fn png8(rgba: &[u8], width: u32, height: u32, space: u8) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut writer = png_header(&mut out, width, height, space, false)?;
    writer.write_image_data(rgba).ok()?;
    writer.finish().ok()?;
    Some(out)
}

fn png16(bitmap: &Bitmap) -> Option<Vec<u8>> {
    use std::io::Write;
    let mut out = Vec::new();
    let format = bitmap.format;
    let width = bitmap.width();
    let mut writer = png_header(&mut out, width, bitmap.height(), format.space, true)?;
    // Stream scanlines in PNG network order. A full-size 16-bit copy
    // would be as large as the underlying canvas, even for a flat fill.
    let mut stream = writer.stream_writer().ok()?;
    let mut row = vec![0; width as usize * 8];
    for source in bitmap.data().chunks_exact(row.len()) {
        for (src, dst) in source
            .as_chunks::<8>()
            .0
            .iter()
            .zip(row.as_chunks_mut::<8>().0)
        {
            let rgba = straight(format.load(src));
            for (pair, v) in dst.as_chunks_mut::<2>().0.iter_mut().zip(rgba) {
                *pair = ((v * 65535.).round() as u16).to_be_bytes();
            }
        }
        stream.write_all(&row).ok()?;
    }
    stream.finish().ok()?;
    writer.finish().ok()?;
    Some(out)
}

impl Canvas {
    pub fn serialize(&self, mime: &str, quality: Option<f64>) -> Option<(&'static str, Vec<u8>)> {
        let bitmap = self.bitmap.as_ref()?;
        let (w, h) = (bitmap.width(), bitmap.height());
        let fmt = bitmap.format;
        if mime.eq_ignore_ascii_case("image/jpeg") {
            // Source-over opaque black is the premultiplied RGB already
            // present, not a conversion through straight 8-bit channels.
            use image::codecs::jpeg::{JpegEncoder, PixelDensity};
            let mut rgb = Vec::with_capacity((w as usize * h as usize) * 3);
            if fmt.half {
                for pixel in bitmap.data().as_chunks::<8>().0 {
                    let [r, g, b, _] = fmt.load(pixel);
                    rgb.extend([r, g, b].map(byte));
                }
            } else {
                for pixel in bitmap.data().as_chunks::<4>().0 {
                    rgb.extend_from_slice(&pixel[..3]);
                }
            }
            let q = quality
                .filter(|q| (0.0..=1.).contains(q))
                .map_or(92, |q| (q * 100.).round().clamp(1., 100.) as u8);
            let mut out = Vec::new();
            let mut encoder = JpegEncoder::new_with_quality(&mut out, q);
            encoder.set_pixel_density(PixelDensity::dpi(96));
            encoder.set_icc_profile(profile(fmt.space)?.to_vec()).ok()?;
            encoder
                .write_image(&rgb, w, h, image::ExtendedColorType::Rgb8)
                .ok()?;
            return Some(("image/jpeg", out));
        }
        let webp = mime.eq_ignore_ascii_case("image/webp");
        if fmt.half && !webp {
            return Some(("image/png", png16(bitmap)?));
        }
        let rgba = self.get_converted(0, 0, w, h, false, fmt.space)?;
        if webp {
            let mut out = Vec::new();
            let mut encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut out);
            encoder.set_icc_profile(profile(fmt.space)?.to_vec()).ok()?;
            encoder
                .write_image(&rgba, w, h, image::ExtendedColorType::Rgba8)
                .ok()?;
            return Some(("image/webp", out));
        }
        Some(("image/png", png8(&rgba, w, h, fmt.space)?))
    }

    pub fn data_url(&mut self) -> String {
        if self.format.space == 0 && !self.format.half {
            // The sRGB8 display-list snapshot shares these samples and
            // already memoizes its PNG encoding for repeated reads.
            return self
                .backing_image()
                .and_then(|image| image.data_url())
                .unwrap_or_else(|| "data:,".into());
        }
        self.serialize("image/png", None).map_or_else(
            || "data:,".into(),
            |(_, png)| format!("data:image/png;base64,{}", crate::img::base64_encode(&png)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::Format;
    use image::ImageDecoder;
    use std::io::Cursor;

    #[test]
    fn canvas_png_exports_native_space_precision_and_density_without_modifying_samples() {
        for space in 0..=3 {
            for half in [false, true] {
                let mut canvas = Canvas::new(0, 0, true).unwrap();
                canvas.format = Format::new(space, half);
                canvas.resize(2, 1).unwrap();
                let mut input = vec![0; canvas.format.stride() * 2];
                canvas.format.store(&mut input, [0.5004883, 1.5, -0.25, 1.]);
                canvas.put(&input, 2, 1, &[0., 0., 0., 0., 2., 1.], half, space);
                let (_, bytes) = canvas.serialize("other", None).unwrap();
                let reader = png::Decoder::new(Cursor::new(&bytes)).read_info().unwrap();
                let info = reader.info();
                assert_eq!(
                    info.bit_depth,
                    if half {
                        png::BitDepth::Sixteen
                    } else {
                        png::BitDepth::Eight
                    }
                );
                assert_eq!(info.pixel_dims.unwrap().xppu, 3780);
                if space == 0 {
                    assert!(info.srgb.is_some());
                } else {
                    assert_eq!(info.icc_profile.as_deref(), profile(space));
                }
                let png = image::load_from_memory(&bytes).unwrap().into_rgba16();
                let red = if half { 32799 } else { 32896 };
                assert!(png.get_pixel(0, 0)[0].abs_diff(red) <= 1);
                assert_eq!(png.get_pixel(0, 0).0[1..], [65535, 0, 65535]);
                assert_eq!(png.get_pixel(1, 0).0, [0; 4]);
                if half {
                    assert_eq!(canvas.bitmap.as_ref().unwrap().at(0)[1], 1.5);
                }
                let url = crate::img::decode_data_url(&canvas.data_url()).unwrap();
                assert_eq!(bytes, url);
            }
        }
    }

    #[test]
    fn canvas_jpeg_composites_over_black_and_webp_keeps_alpha_and_the_profile() {
        let mut canvas = Canvas::new(0, 0, true).unwrap();
        canvas.format = Format::new(2, true);
        canvas.resize(1, 1).unwrap();
        let mut input = [0u8; 8];
        canvas.format.store(&mut input, [1., 0., 0., 0.5]);
        canvas.put(&input, 1, 1, &[0., 0., 0., 0., 1., 1.], true, 2);
        for mime in ["image/webp", "image/jpeg"] {
            let (_, bytes) = canvas.serialize(mime, Some(1.)).unwrap();
            let reader = image::ImageReader::new(Cursor::new(&bytes))
                .with_guessed_format()
                .unwrap();
            let mut decoder = reader.into_decoder().unwrap();
            assert_eq!(decoder.icc_profile().unwrap().as_deref(), profile(2));
            let image = image::DynamicImage::from_decoder(decoder)
                .unwrap()
                .into_rgba8();
            let p = image.get_pixel(0, 0).0;
            if mime == "image/jpeg" {
                assert!(p[0].abs_diff(128) <= 3 && p[3] == 255, "{p:?}");
            } else {
                assert_eq!(p, [255, 0, 0, 128]);
            }
        }
    }
}
