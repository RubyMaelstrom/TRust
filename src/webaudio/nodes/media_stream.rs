//! Web Audio §MediaStreamAudioDestinationNode, §MediaStreamAudioSourceNode
//! and §MediaStreamTrackAudioSourceNode (local Web Audio 42e974ad6).
use super::{Bus, Params, Processor, Scope};
use crate::media::audio::{
    Format,
    stream::{Feed, Reader},
};

pub(crate) struct StreamDestination {
    feed: Feed,
    samples: Vec<f32>,
}

impl StreamDestination {
    pub(crate) fn new(feed: Feed) -> Self {
        Self {
            feed,
            samples: Vec::new(),
        }
    }
}

impl Processor for StreamDestination {
    fn process(&mut self, scope: &mut Scope, inputs: &[Bus], _: &mut [Bus], _: &Params) -> bool {
        let input = &inputs[0];
        let channels = input.channels();
        self.samples.resize(scope.frames * channels, 0.);
        for channel in 0..channels {
            for (dst, source) in self
                .samples
                .iter_mut()
                .skip(channel)
                .step_by(channels)
                .zip(input.channel(channel))
            {
                *dst = *source;
            }
        }
        self.feed.push(
            Format {
                rate: scope.rate.round() as u32,
                channels: channels as u16,
            },
            &self.samples,
        );
        false
    }
}

pub(crate) struct StreamSource(pub(crate) Reader);

impl Processor for StreamSource {
    fn is_source(&self) -> bool {
        true
    }

    fn process(&mut self, scope: &mut Scope, _: &[Bus], outputs: &mut [Bus], _: &Params) -> bool {
        self.0.render(scope.rate, scope.frames, &mut outputs[0])
    }
}
