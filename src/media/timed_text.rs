//! In-band text shared by the demuxer, media player and HTML binding.
//!
//! HTML #sourcing-in-band-text-tracks. A track is declared once per
//! resource. Cues can arrive with the declaration or in subsequent batches.
//! Keep compressed audio and video queues independent of text.

use super::Micros;
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Track {
    pub id: u32,
    pub kind: &'static str,
    pub label: String,
    pub language: String,
    pub dispatch: String,
    /// The global blocks of a Matroska WebVTT track, if present.
    pub header: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Cue {
    pub track: u32,
    /// The byte offset distinguishes duplicate cues authored at the
    /// same time from repeated reads of the same block after a seek.
    #[serde(skip)]
    pub offset: u64,
    pub start: Micros,
    pub end: Micros,
    pub id: String,
    pub settings: String,
    pub text: String,
    /// Matroska stores embedded timestamps relative to the block.
    pub relative: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Batch {
    pub tracks: Vec<Track>,
    pub cues: Vec<Cue>,
}
