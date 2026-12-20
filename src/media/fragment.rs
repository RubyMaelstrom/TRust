//! Media Fragments URI 1.0 (basic) §§4.2.1, 5.1, 6.1–6.3.
//! Parse a temporal selection from an already serialized URL. A query
//! identifies a different resource and is handled by the server.

use percent_encoding::percent_decode_str;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Temporal {
    pub start: f64,
    pub end: Option<f64>,
}

pub(crate) fn temporal(url: &str) -> Option<Temporal> {
    let (_, fragment) = url.split_once('#')?;
    // §5.1.2: the last *valid* occurrence wins. Split first, before
    // decoding. An invalid percent escape leaves a literal '%' behind,
    // which is rejected by both ASCII grammars. '+' is not a space.
    fragment.rsplit('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        if !matches!(name, "t" | "%74") {
            return None;
        }
        let value = percent_decode_str(value).decode_utf8().ok()?;
        let time = value.strip_prefix("npt:").unwrap_or(&value);
        let Some((a, b)) = time.split_once(',') else {
            return Some(Temporal {
                start: npt(time)?,
                end: None,
            });
        };
        let start = if a.is_empty() { 0. } else { npt(a)? };
        let end = npt(b)?;
        (end > start).then_some(Temporal {
            start,
            end: Some(end),
        })
    })
}

fn npt(time: &str) -> Option<f64> {
    let digits = |v: &str| v.as_bytes().iter().all(u8::is_ascii_digit);
    let (clock, fraction) = time.split_once('.').unwrap_or((time, ""));
    if !digits(fraction) {
        return None;
    }
    let mut components = clock.rsplit(':');
    let seconds = components.next()?;
    if seconds.is_empty() || !digits(seconds) {
        return None;
    }
    let Some(minutes) = components.next() else {
        return time.parse::<f64>().ok().map(|t| t.min(f64::MAX));
    };
    // Unlike decimal seconds, both fields of mm:ss are exactly two
    // digits. The optional hours part can have any positive digit count.
    let component = |s: &str| {
        if s.len() != 2 || !digits(s) {
            return None;
        }
        s.parse::<u8>().ok().filter(|n| *n < 60)
    };
    let minutes = component(minutes)?;
    component(seconds)?;
    let hours = if let Some(h) = components.next() {
        if h.is_empty() || !digits(h) || components.next().is_some() {
            return None;
        }
        h.parse::<f64>().ok()?
    } else {
        0.
    };
    let seconds = time[clock.len() - 2..].parse::<f64>().ok()?;
    Some((hours * 3600.0 + f64::from(minutes) * 60.0 + seconds).min(f64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporal_clips_accept_normal_play_time_and_split_before_decoding() {
        for (raw, start, end) in [
            ("t=4", 4., None),
            ("junk=3&t=npt:00:02:00,02:01.5", 120., Some(121.5)),
            ("%74=%6ept%3A%310%2c20", 10., Some(20.)),
            ("t=,59.25", 0., Some(59.25)),
            ("t=9&t=3.&t=2,1", 3., None),
            ("t=0:00:01.25&t=4%26t=1", 1.25, None),
            ("t=31:59:59.5", 115199.5, None),
            ("t=2&%74=3&t=%fe&t=%xy", 3., None),
        ] {
            assert_eq!(
                temporal(&format!("https://media.test/file?t=6#{raw}")),
                Some(Temporal { start, end }),
                "{raw}"
            );
        }
    }

    #[test]
    fn temporal_clips_reject_empty_backwards_and_malformed_components() {
        assert_eq!(temporal("https://media.test/file?t=12"), None);
        for raw in [
            "",
            "t",
            "t=0,0",
            "t=,0",
            "t=1,",
            "t=-1",
            "t=+2",
            "t=.5",
            "t=0x11",
            "t=1e2",
            "T=2",
            "t=NPT:1",
            "t=5;id=1",
            "t=1,2,3",
            "t=1:1",
            "t=1:00",
            "t=:00:01",
            "t=00:60",
            "t=00:60:00",
            "t=1:00:01:01",
            "t=5%20",
            "t=%ZZ",
            "t=%2574=1",
            "t=10,9",
            "t=1..2",
            "t=00:12.:30",
            "t=npt:now",
            "t=%C0%80",
            "t=１",
        ] {
            assert_eq!(
                temporal(&format!("https://media.test/file#{raw}")),
                None,
                "{raw}"
            );
        }
    }
}
