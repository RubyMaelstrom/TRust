//! Incremental content-coding decoding for response bodies that Fetch reads
//! as they arrive.
//!
//! Fetch (local whatwg/fetch@394d20d) #concept-http-network-fetch hands each
//! group of transmitted message-body bytes to #handle-content-codings before
//! appending them to the response body's buffer; the result is a failure when
//! decoding fails. RFC 9110 §8.4.1 lists codings in the order they were
//! applied, so they are undone right to left. When any listed coding is not
//! supported, #handle-content-codings returns the bytes unchanged.
//!
//! `gzip`, `deflate` and `br` use the same strict incremental decoders as
//! `DecompressionStream` (`compression_host`); `zstd` (RFC 8878, RFC 9659)
//! shares the RFC 8878 frame and block decoder with complete resources.

use crate::compression_host::Decompressor;

mod zstd;
use zstd::Zstd;
pub(super) use zstd::decode_whole as decode_whole_zstd;

/// The HTTP `deflate` coding is a zlib stream (RFC 9110 §8.4.1.2), but many
/// servers send raw DEFLATE. Like the whole-body decoder, accept both: the
/// first two bytes decide.
enum Deflate {
    Sniffing(Vec<u8>),
    Decoding(Decompressor),
}

enum Stage {
    Decompress(Decompressor),
    Deflate(Deflate),
    Zstd(Box<Zstd>),
}

impl Stage {
    fn write(&mut self, input: &[u8], finish: bool) -> Result<Vec<u8>, ()> {
        match self {
            Self::Decompress(decoder) => lenient(decoder, input, finish),
            Self::Deflate(state) => {
                if let Deflate::Sniffing(head) = state {
                    head.extend_from_slice(input);
                    if head.len() < 2 && !finish {
                        return Ok(Vec::new());
                    }
                    // RFC 1950 §2.2: CM 8 and a CMF/FLG pair divisible by 31.
                    let zlib = head.len() >= 2
                        && head[0] & 0x0f == 8
                        && (u16::from(head[0]) << 8 | u16::from(head[1])) % 31 == 0;
                    let head = std::mem::take(head);
                    let format = if zlib { "deflate" } else { "deflate-raw" };
                    let Some(decoder) = Decompressor::new(format) else {
                        return Err(());
                    };
                    *state = Deflate::Decoding(decoder);
                    let Deflate::Decoding(decoder) = state else {
                        unreachable!()
                    };
                    return lenient(decoder, &head, finish);
                }
                let Deflate::Decoding(decoder) = state else {
                    unreachable!()
                };
                lenient(decoder, input, finish)
            }
            Self::Zstd(decoder) => decoder.write(input),
        }
    }
}

/// Decode with the whole-body path's tolerance: after the end of the
/// compressed data further input is ignored, and the end of the body need
/// not complete the compressed data. Corrupt data is a failure.
fn lenient(decoder: &mut Decompressor, input: &[u8], finish: bool) -> Result<Vec<u8>, ()> {
    if decoder.finished() {
        return Ok(Vec::new());
    }
    let output = decoder.write(input, false);
    if output.failed && !decoder.finished() {
        return Err(());
    }
    if finish && !decoder.finished() {
        // An incomplete stream at the end of the body keeps what decoded.
        let _ = decoder.write(&[], true);
    }
    Ok(output.bytes)
}

/// RFC 9110 §§5.6.1.2 and 8.4. The ordered list may span several
/// header lines. Empty members do not count. Iterate over the combined
/// field without allocating a Vec or lowercasing an untrusted string.
pub(super) fn codings(headers: &super::Headers) -> impl DoubleEndedIterator<Item = &str> + Clone {
    headers
        .get("content-encoding")
        .map_or("", String::as_str)
        .split(',')
        .map(|s| s.trim_matches([' ', '\t']))
        .filter(|s| !s.is_empty())
}

pub(super) fn supported(name: &str) -> Option<&'static str> {
    ["gzip", "x-gzip", "deflate", "br", "zstd"]
        .into_iter()
        .find(|coding| name.eq_ignore_ascii_case(coding))
}

/// Fetch #concept-http-network-fetch, filteredCoding. Only supported
/// registry entries can escape as individual names. In particular the
/// identity token is reserved for Accept-Encoding, not a response coding.
pub(super) fn timing_encoding(headers: &super::Headers) -> &'static str {
    let mut result = "";
    for name in codings(headers) {
        if !name.bytes().all(super::is_http_token) {
            // Fetch #extract-header-list-values fails for invalid ABNF.
            return "";
        }
        result = if result.is_empty() {
            supported(name).unwrap_or("@unknown")
        } else {
            "multiple"
        };
    }
    result
}

/// The decoding pipeline for one response's `Content-Encoding`.
pub(crate) struct ContentDecoder {
    /// Applied in order to the transmitted bytes: the last listed coding first.
    stages: Vec<Stage>,
    failed: bool,
}

impl ContentDecoder {
    pub(crate) fn new(headers: &super::Headers) -> Self {
        let mut stages = Vec::new();
        for coding in codings(headers).rev() {
            let stage = match supported(coding) {
                None if coding.eq_ignore_ascii_case("identity") => continue,
                Some("gzip" | "x-gzip") => Decompressor::new("gzip").map(Stage::Decompress),
                Some("br") => Decompressor::new("brotli").map(Stage::Decompress),
                Some("deflate") => Some(Stage::Deflate(Deflate::Sniffing(Vec::new()))),
                Some("zstd") => Some(Stage::Zstd(Box::new(Zstd::new()))),
                _ => None,
            };
            let Some(stage) = stage else {
                // #handle-content-codings: unsupported codings leave the
                // bytes as transmitted.
                stages.clear();
                break;
            };
            stages.push(stage);
        }
        Self {
            stages,
            failed: false,
        }
    }

    fn run(&mut self, input: &[u8], finish: bool) -> Result<Vec<u8>, String> {
        if self.failed {
            return Err(String::from("content decoding failed"));
        }
        let mut bytes = input.to_vec();
        for stage in &mut self.stages {
            match stage.write(&bytes, finish) {
                Ok(output) => bytes = output,
                Err(()) => {
                    self.failed = true;
                    return Err(String::from("content decoding failed"));
                }
            }
        }
        Ok(bytes)
    }

    /// Decode the next transmitted bytes; the result may be empty.
    pub(crate) fn decode(&mut self, input: &[u8]) -> Result<Vec<u8>, String> {
        self.run(input, false)
    }

    /// The end of the transmitted bytes: anything the decoders still hold.
    pub(crate) fn finish(&mut self) -> Result<Vec<u8>, String> {
        self.run(&[], true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn headers(coding: &str) -> super::super::Headers {
        let mut headers = super::super::Headers::new();
        headers.insert(String::from("content-encoding"), coding.to_string());
        headers
    }

    fn decode_in_pieces(coding: &str, encoded: &[u8], piece: usize) -> Result<Vec<u8>, String> {
        let mut decoder = ContentDecoder::new(&headers(coding));
        let mut out = Vec::new();
        for chunk in encoded.chunks(piece.max(1)) {
            out.extend(decoder.decode(chunk)?);
        }
        out.extend(decoder.finish()?);
        Ok(out)
    }

    fn sample() -> Vec<u8> {
        (0..20_000u32)
            .flat_map(|i| format!("{{\"line\":{i},\"text\":\"Hello! 👋\"}}\n").into_bytes())
            .collect()
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn every_supported_coding_decodes_in_any_piece_size() {
        let data = sample();
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        zlib.write_all(&data).unwrap();
        let zlib = zlib.finish().unwrap();
        let mut raw = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        raw.write_all(&data).unwrap();
        let raw = raw.finish().unwrap();
        let mut brotli = Vec::new();
        {
            let mut writer = brotli::CompressorWriter::new(&mut brotli, 4096, 5, 22);
            writer.write_all(&data).unwrap();
        }
        let zstd = ruzstd::encoding::compress_to_vec(
            data.as_slice(),
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        for piece in [1, 7, 1024, 65_536, usize::MAX] {
            assert_eq!(decode_in_pieces("gzip", &gzip(&data), piece).unwrap(), data);
            assert_eq!(
                decode_in_pieces("x-gzip", &gzip(&data), piece).unwrap(),
                data
            );
            assert_eq!(decode_in_pieces("deflate", &zlib, piece).unwrap(), data);
            assert_eq!(decode_in_pieces("deflate", &raw, piece).unwrap(), data);
            assert_eq!(decode_in_pieces("br", &brotli, piece).unwrap(), data);
            assert_eq!(decode_in_pieces("zstd", &zstd, piece).unwrap(), data);
            assert_eq!(decode_in_pieces("identity", &data, piece).unwrap(), data);
        }
        // RFC 9110 §8.4.1: codings are undone in the reverse of their order.
        let twice = gzip(&zstd);
        assert_eq!(decode_in_pieces("zstd, gzip", &twice, 333).unwrap(), data);
    }

    #[test]
    fn decoded_output_is_produced_before_the_end_of_the_body() {
        // A streamed response must not wait for the end of its body: the
        // first compressed piece already yields its decoded bytes.
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(b"{\"type\":\"first\"}\n").unwrap();
        encoder.flush().unwrap();
        let first = encoder.get_ref().clone();
        let mut decoder = ContentDecoder::new(&headers("gzip"));
        assert_eq!(decoder.decode(&first).unwrap(), b"{\"type\":\"first\"}\n");
    }

    #[test]
    fn resource_timing_filters_content_coding_names_and_lists() {
        for (name, expected) in [
            ("", ""),
            ("GZip", "gzip"),
            (" \tX-gZip  ", "x-gzip"),
            ("BR", "br"),
            ("dEfLaTE", "deflate"),
            ("zstd", "zstd"),
            ("identity", "@unknown"),
            ("private-value", "@unknown"),
            ("gzip, br", "multiple"),
            ("gzip,foo", "multiple"),
            ("gzip, \t,,", "gzip"),
            ("not a token", ""),
            ("gzip, br, bad?", ""),
        ] {
            assert_eq!(timing_encoding(&headers(name)), expected, "{name:?}");
        }
        let mut fields = headers("gzip");
        fields.append("content-encoding".into(), "br".into());
        assert_eq!(timing_encoding(&fields), "multiple");
    }

    #[test]
    fn unsupported_codings_leave_the_bytes_unchanged() {
        let data = gzip(b"payload");
        assert_eq!(decode_in_pieces("compress, gzip", &data, 3).unwrap(), data);
        assert_eq!(
            super::super::decode_content_encoding(&headers("compress, gzip"), data.clone()),
            data
        );
        assert_eq!(decode_in_pieces("x-unknown", b"raw", 1).unwrap(), b"raw");
    }

    #[test]
    fn corrupt_data_fails_while_truncation_and_trailing_bytes_are_tolerated() {
        let data = sample();
        let encoded = gzip(&data);
        assert!(decode_in_pieces("gzip", b"definitely not gzip", 4).is_err());
        assert!(decode_in_pieces("br", &[0xff; 64], 8).is_err());
        let truncated = decode_in_pieces("gzip", &encoded[..encoded.len() / 2], 512).unwrap();
        assert!(!truncated.is_empty() && data.starts_with(&truncated));
        let mut trailing = encoded.clone();
        trailing.extend_from_slice(b"garbage");
        assert_eq!(decode_in_pieces("gzip", &trailing, 100).unwrap(), data);
    }
}
