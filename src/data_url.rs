//! Fetch #data-url-processor. These callers have a serialized URL. Keep
//! the query and strip the fragment before separating metadata and body.
//! Image decoders can skip allocating and parsing the MIME type.

const DEFAULT_TYPE: &str = "text/plain;charset=US-ASCII";

struct Parts<'a> {
    metadata: &'a str,
    base64: bool,
    payload: &'a str,
}

fn parts(url: &str) -> Option<Parts<'_>> {
    let input = url.strip_prefix("data:")?;
    let input = input.split_once('#').map_or(input, |(s, _)| s);
    let (metadata, payload) = input.split_once(',')?;
    let metadata = metadata.trim_ascii();
    let (metadata, base64) = match metadata.rsplit_once(';') {
        Some((prefix, suffix))
            if suffix
                .trim_start_matches(' ')
                .eq_ignore_ascii_case("base64") =>
        {
            (prefix, true)
        }
        _ => (metadata, false),
    };
    Some(Parts {
        metadata,
        base64,
        payload,
    })
}

impl Parts<'_> {
    fn content_type(&self) -> String {
        let metadata = self.metadata;
        let mut mime = if metadata.starts_with(';') {
            format!("text/plain{metadata}")
        } else {
            metadata.to_owned()
        };
        if crate::document_encoding::parse_mime_type(&mime).is_none() {
            mime = DEFAULT_TYPE.into();
        }
        mime
    }

    fn decode(&self) -> Option<Vec<u8>> {
        // URL #percent-decode preserves '+' and incomplete escapes. Feed
        // the bytes directly to Infra, including percent-encoded padding.
        let decoded = percent_encoding::percent_decode_str(self.payload);
        if !self.base64 {
            return Some(decoded.collect());
        }
        base64_bytes(decoded, self.payload.len())
    }
}

pub(crate) fn data_url_content_type(url: &str) -> String {
    parts(url).map_or_else(|| DEFAULT_TYPE.into(), |p| p.content_type())
}

pub(crate) fn decode_data_url(url: &str) -> Option<Vec<u8>> {
    parts(url)?.decode()
}

pub(crate) fn process(url: &str) -> Option<(String, Vec<u8>)> {
    let p = parts(url)?;
    let bytes = p.decode()?;
    Some((p.content_type(), bytes))
}

pub(crate) fn base64_bytes(bytes: impl Iterator<Item = u8>, capacity: usize) -> Option<Vec<u8>> {
    let mut body = Vec::with_capacity(capacity / 4 * 3);
    forgiving_base64_decode(bytes, |b| body.push(b)).then_some(body)
}

/// Infra #forgiving-base64. The caller discards partial output on error.
pub(crate) fn forgiving_base64_decode(
    bytes: impl Iterator<Item = u8>,
    mut emit: impl FnMut(u8),
) -> bool {
    // Decode in one pass without a second copy of the input. Padding
    // is only valid at the end of a complete quartet after skipping
    // Infra ASCII whitespace. Vertical tab is not ASCII whitespace.
    let (mut buffer, mut bits, mut padding) = (0u32, 0, 0);
    for byte in bytes {
        if matches!(byte, b'\t' | b'\n' | b'\x0c' | b'\r' | b' ') {
            continue;
        }
        if byte == b'=' && padding < 2 {
            padding += 1;
            continue;
        }
        if padding != 0 {
            return false;
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return false,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            emit((buffer >> bits) as u8);
        }
    }
    // 0, 2 or 3 digits modulo four leave 0, 4 or 2 bits.
    // A single digit can never encode an octet.
    if !matches!((bits, padding), (0, 0) | (4, 0 | 2) | (2, 0 | 1)) {
        return false;
    }
    // Infra deliberately discards non-zero trailing bits (YR decodes to a).
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_url_processor_uses_the_final_marker_and_excludes_fragments() {
        assert_eq!(
            process("data:text/css;  BaSe64 ,YQ%3D%3d#z"),
            Some(("text/css".into(), b"a".to_vec()))
        );
        assert_eq!(
            process("data:BAD,foo+%2B%23%xx?bar#baz"),
            Some((DEFAULT_TYPE.into(), b"foo++#%xx?bar".to_vec()))
        );
        assert_eq!(
            decode_data_url("data:text/css;base64;p=foo,YQ==").unwrap(),
            b"YQ=="
        );
        assert_eq!(decode_data_url("data:;base64,Y%0cR").unwrap(), b"a");
        for bad in [
            "data:text/css",
            "data:#z,",
            "data:;base64,=",
            "data:;base64,Y",
            "data:;base64,AA=A",
            "data:;base64,Y%0BR",
        ] {
            assert!(process(bad).is_none(), "{bad}");
        }
    }
}
