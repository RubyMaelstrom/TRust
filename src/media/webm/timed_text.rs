//! WebM Container Guidelines, "WebVTT Guidelines", and W3C Sourcing
//! In-band Media Resource Tracks §5. Matroska's S_TEXT/WEBVTT mapping
//! uses a different layout (Matroska Subtitles, "Storage of Cues").
use super::{children, read_uint};
use crate::media::Micros;
use crate::media::timed_text::Cue;

/// A damaged or unsupported text track must not break playable media.
pub(super) const MAX_TRACKS: usize = 64;
pub(super) const MAX_HEADER: usize = 64 * 1024;
const MAX_CUE: usize = 256 * 1024;

#[derive(Clone, Copy, Debug)]
pub(super) struct Layout {
    pub matroska: bool,
    pub scale: f64,
    pub delay: u64,
}

pub(super) fn kind(track_type: u64, codec: &str) -> Option<&'static str> {
    match (track_type, codec) {
        (0x11, "D_WEBVTT/SUBTITLES" | "S_TEXT/WEBVTT") => Some("subtitles"),
        (0x11, "D_WEBVTT/CAPTIONS") => Some("captions"),
        (0x21, "D_WEBVTT/DESCRIPTIONS") => Some("descriptions"),
        (0x21, "D_WEBVTT/METADATA") => Some("metadata"),
        _ => None,
    }
}

// RFC 9559 §5.1.3.5.2. Codec-defined BlockAdditional has BlockAddID 1
// (the default). The ID may occur on either side of the data.
fn codec_addition(additions: &[u8]) -> Option<&[u8]> {
    for more in children(additions) {
        let (id, data) = more.ok()?;
        if id != 0xA6 {
            continue;
        }
        let mut codec = true;
        let mut value = None;
        for field in children(data) {
            match field.ok()? {
                (0xEE, bytes) => codec = read_uint(bytes).ok()? == 1,
                (0xA5, bytes) => value = Some(bytes),
                _ => {}
            }
        }
        if codec {
            return value;
        }
    }
    None
}

/// WebVTT line terminators are LF, CRLF or CR.
fn take_line(input: &str) -> Option<(&str, &str)> {
    let at = input.find(['\r', '\n'])?;
    let rest = &input[at + 1..];
    let rest = if input.as_bytes()[at] == b'\r' {
        rest.strip_prefix('\n').unwrap_or(rest)
    } else {
        rest
    };
    Some((&input[..at], rest))
}

impl Layout {
    pub fn parse(
        self,
        track: u32,
        group: &super::BlockGroup<'_>,
        cluster: i64,
        relative: i16,
        timestamp_scale: u64,
        payload: &[u8],
    ) -> Option<Cue> {
        // RFC 9559 §§11.1–11.3. Both the signed block offset and the
        // duration are track ticks. CodecDelay is in nanoseconds.
        let duration = group.duration?;
        let tick = timestamp_scale as f64;
        let start_ns =
            (cluster as f64 + self.scale * f64::from(relative)) * tick - self.delay as f64;
        let end_ns = start_ns + duration as f64 * self.scale * tick;
        if !start_ns.is_finite()
            || !end_ns.is_finite()
            || end_ns < 0.0
            || end_ns > Micros::MAX as f64 * 1000.0
            || payload.len() > MAX_CUE
        {
            return None;
        }
        let text = std::str::from_utf8(payload).ok()?;
        let (id, settings, text) = if self.matroska {
            if let Some(extra) = group.additions.and_then(codec_addition) {
                if extra.len() > MAX_CUE {
                    return None;
                }
                let (settings, rest) = take_line(std::str::from_utf8(extra).ok()?)?;
                let (id, _) = take_line(rest)?;
                (id, settings, text)
            } else {
                ("", "", text)
            }
        } else {
            let (id, rest) = take_line(text)?;
            let (settings, text) = take_line(rest)?;
            (id, settings, text)
        };
        Some(Cue {
            track,
            offset: group.offset,
            start: (start_ns / 1000.0).round() as Micros,
            end: (end_ns / 1000.0).round() as Micros,
            id: id.replace('\0', "\u{fffd}"),
            settings: settings.replace('\0', "\u{fffd}"),
            text: text
                .replace("\r\n", "\n")
                .replace('\r', "\n")
                .replace('\0', "\u{fffd}"),
            relative: self.matroska,
        })
    }
}
