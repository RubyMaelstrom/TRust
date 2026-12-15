//! CSS Compositing 1 #porterduffcompositingoperators and #blending.
//! Keep Porter-Duff in premultiplied space. Only blend functions see
//! straight channels. The clip interpolates the *result*, including copy.
use super::bitmap::{Pixel, straight};
use crate::render::BlendMode as Blend;
use resvg::tiny_skia::BlendMode;

#[derive(Clone, Copy)]
pub(super) enum Op {
    PorterDuff(BlendMode),
    Mix(Blend),
}

impl From<BlendMode> for Op {
    fn from(mode: BlendMode) -> Self {
        use BlendMode::*;
        Self::Mix(match mode {
            Multiply => Blend::Multiply,
            Screen => Blend::Screen,
            Overlay => Blend::Overlay,
            Darken => Blend::Darken,
            Lighten => Blend::Lighten,
            ColorDodge => Blend::ColorDodge,
            ColorBurn => Blend::ColorBurn,
            HardLight => Blend::HardLight,
            SoftLight => Blend::SoftLight,
            Difference => Blend::Difference,
            Exclusion => Blend::Exclusion,
            Hue => Blend::Hue,
            Saturation => Blend::Saturation,
            Color => Blend::Color,
            Luminosity => Blend::Luminosity,
            _ => return Self::PorterDuff(mode),
        })
    }
}

impl Op {
    #[inline]
    pub fn composite(self, s: Pixel, b: Pixel) -> Pixel {
        use BlendMode::*;
        let (sa, ba) = (s[3], b[3]);
        let m = match self {
            Self::Mix(mode) => {
                let [sr, sg, sb, _] = straight(s);
                let [br, bg, bb, _] = straight(b);
                let mix =
                    crate::render::filter_graph::blend_channels(mode, [br, bg, bb], [sr, sg, sb]);
                let mut out = [0.; 4];
                for i in 0..3 {
                    out[i] = (1. - ba) * s[i] + (1. - sa) * b[i] + sa * ba * mix[i];
                }
                out[3] = sa + ba * (1. - sa);
                return out;
            }
            Self::PorterDuff(m) => m,
        };
        let (a, d) = match m {
            Clear => return [0.; 4],
            Source => return s,
            Destination => return b,
            SourceOver => (1., 1. - sa),
            DestinationOver => (1. - ba, 1.),
            SourceIn => (ba, 0.),
            DestinationIn => (0., sa),
            SourceOut => (1. - ba, 0.),
            DestinationOut => (0., 1. - sa),
            SourceAtop => (ba, 1. - sa),
            DestinationAtop => (1. - ba, sa),
            Xor => (1. - ba, 1. - sa),
            Plus => (1., 1.),
            _ => unreachable!("non Porter-Duff mode"),
        };
        let mut out: Pixel = std::array::from_fn(|i| s[i] * a + b[i] * d);
        out[3] = out[3].clamp(0., 1.);
        out
    }
}

#[inline]
pub(super) fn lerp(a: Pixel, b: Pixel, t: f32) -> Pixel {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canvas_float_composite_handles_translucent_extended_sources_and_blends() {
        let s = [1., -0.5, 0., 0.5];
        let b = [0., 0.25, 0.5, 0.5];
        assert_eq!(
            Op::from(BlendMode::SourceOver).composite(s, b),
            [1., -0.375, 0.25, 0.75]
        );
        assert_eq!(
            Op::from(BlendMode::DestinationIn).composite(s, b),
            [0., 0.125, 0.25, 0.25]
        );
        assert_eq!(
            Op::from(BlendMode::Xor).composite(s, b),
            [0.5, -0.125, 0.25, 0.5]
        );
        let s = [0.5, 0.25, 0., 0.5];
        assert_eq!(
            Op::from(BlendMode::Multiply).composite(s, b),
            [0.25, 0.3125, 0.25, 0.75]
        );
        assert_eq!(
            Op::from(BlendMode::Screen).composite(s, b),
            [0.5, 0.4375, 0.5, 0.75]
        );
    }
}
