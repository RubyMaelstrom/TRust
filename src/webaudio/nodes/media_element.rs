//! MediaElementAudioSourceNode (#MediaElementAudioSourceNode): the media
//! element's audio, pulled from its player through a tap
//! (`media::audio::Tap`) and resampled to the context's rate. It is
//! actively processing while the element plays; a CORS-cross-origin
//! resource is heard as silence.

use super::{Bus, Params, Processor, Scope};
use crate::media::audio::Tap;
use crate::webaudio::resample::Stream;

pub struct MediaElementSource {
    tap: Tap,
    stream: Option<(u64, Stream)>,
    pulled: Vec<f32>,
}

impl MediaElementSource {
    pub fn new(tap: Tap) -> Self {
        Self {
            tap,
            stream: None,
            pulled: Vec::new(),
        }
    }
}

impl Processor for MediaElementSource {
    fn is_source(&self) -> bool {
        true
    }

    fn process(
        &mut self,
        scope: &mut Scope,
        _inputs: &[Bus],
        outputs: &mut [Bus],
        _params: &Params,
    ) -> bool {
        let frames = scope.frames;
        let output = &mut outputs[0];
        let rate = scope.rate;
        self.pulled.clear();
        let Some((format, opaque)) = self.tap.pull_for(
            |format, serial| {
                if format.rate as f32 == rate {
                    self.stream = None;
                    return frames;
                }
                // Each player output has its own resampling history. Never
                // carry the tail of the previous resource into the new one.
                if self.stream.as_ref().is_none_or(|(id, _)| *id != serial) {
                    self.stream = Some((
                        serial,
                        Stream::new(
                            f64::from(format.rate),
                            f64::from(rate),
                            usize::from(format.channels.max(1)),
                        ),
                    ));
                }
                self.stream.as_ref().unwrap().1.needed(frames)
            },
            &mut self.pulled,
        ) else {
            output.reset(1, frames);
            return false;
        };
        let channels = usize::from(format.channels.max(1));
        output.reset(channels, frames);
        if let Some((_, stream)) = self.stream.as_mut() {
            stream.push(&self.pulled);
            stream.produce(output);
            // #MediaElementAudioSourceOptions-security applies to the
            // entire quantum, including the resampler's filter history.
            if opaque {
                output.reset(channels, frames);
            }
        } else {
            for (index, sample) in self.pulled.iter().enumerate() {
                output.channel_mut(index % channels)[index / channels] = *sample;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::audio::{Format, Output, Render};
    use std::sync::Arc;

    struct Constant(f32);

    impl Render for Constant {
        fn render(&self, out: &mut [f32]) -> usize {
            out.fill(self.0);
            out.len()
        }
    }

    #[test]
    fn replacement_and_cors_changes_do_not_publish_old_resampler_samples() {
        let tap = Tap::new();
        let mut node = MediaElementSource::new(tap.clone());
        let mut notices = Vec::new();
        let mut scope = Scope {
            worklet: None,
            inputs_active_each: &[],
            frame: 0,
            rate: 48_000.0,
            frames: 128,
            node: 1,
            inputs_active: false,
            connected: true,
            notices: &mut notices,
        };
        let mut out = [Bus::default()];
        let params = Params {
            slab: &[],
            ids: &[],
        };
        let attach = |rate, channels, sample| {
            let output = Output::tap(
                Format { rate, channels },
                Arc::new(Constant(sample)),
                &tap,
                0,
            );
            output.set_paused(false);
            output
        };
        tap.set_opaque(false);
        let first = attach(44_100, 1, 0.5);
        assert!(node.process(&mut scope, &[], &mut out, &params));
        assert_eq!(out[0].channels(), 1);
        assert!(out[0].channel(0)[127] > 0.4);
        tap.set_opaque(true);
        assert!(node.process(&mut scope, &[], &mut out, &params));
        assert!(out[0].is_silent());
        tap.set_opaque(false);
        assert!(node.process(&mut scope, &[], &mut out, &params));
        assert!(!out[0].is_silent());

        // A second resource can have the same format and a fresh
        // renderer, then switch to a different native channel count.
        let second = attach(44_100, 1, 0.);
        drop(first);
        assert!(node.process(&mut scope, &[], &mut out, &params));
        assert!(out[0].is_silent());
        let stereo = attach(48_000, 2, 0.25);
        drop(second);
        assert!(node.process(&mut scope, &[], &mut out, &params));
        assert_eq!(out[0].channels(), 2);
        assert_eq!(out[0].channel(1), &[0.25; 128]);
        assert!(node.stream.is_none());
        stereo.set_paused(true);
        assert!(!node.process(&mut scope, &[], &mut out, &params));
        assert!(out[0].is_silent());
    }
}
