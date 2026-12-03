//! HTTP Zstandard frame and block delivery (RFC 8878 §§3.1–3.1.2).

use ruzstd::decoding::FrameDecoder;

use crate::http::MAX_BODY;

const DATA_FRAME: u32 = 0xfd2f_b528;
const SKIPPABLE_FRAMES: std::ops::RangeInclusive<u32> = 0x184d_2a50..=0x184d_2a5f;
const MAX_BLOCK: usize = 128 * 1024;
const INPUT_PIECE: usize = 64 * 1024;
// RFC 9659 §3 requires HTTP decoders to accept windows through 8 MiB.
const HTTP_WINDOW: u64 = 8 * 1024 * 1024;
// Preserve the whole-body decoder's wider compatibility limit when the
// library's default changes.
const WHOLE_BODY_WINDOW: u64 = 100 * 1024 * 1024;

enum Part {
    FrameHeader,
    Block,
    Checksum,
    Skip(usize),
    TrailingBytes,
}

pub(super) struct Zstd {
    decoder: FrameDecoder,
    pending: Vec<u8>,
    next: Part,
    saw_frame: bool,
}

impl Zstd {
    pub(super) fn new() -> Self {
        Self::with_window_limit(HTTP_WINDOW)
    }

    fn with_window_limit(limit: u64) -> Self {
        let mut decoder = FrameDecoder::new();
        decoder.set_max_window_size(limit);
        Self {
            decoder,
            pending: Vec::new(),
            next: Part::FrameHeader,
            saw_frame: false,
        }
    }

    pub(super) fn write(&mut self, bytes: &[u8]) -> Result<Vec<u8>, ()> {
        let mut out = Vec::new();
        self.write_into(bytes, &mut out)?;
        Ok(out)
    }

    fn write_into(&mut self, bytes: &[u8], out: &mut Vec<u8>) -> Result<(), ()> {
        // A complete block and a limited piece of input at most are staged.
        // Skippable payloads can be any size, so discard them as they arrive.
        for input in bytes.chunks(INPUT_PIECE) {
            if matches!(self.next, Part::TrailingBytes) {
                break;
            }
            self.write_piece(input, out)?;
        }
        Ok(())
    }

    fn write_piece(&mut self, input: &[u8], out: &mut Vec<u8>) -> Result<(), ()> {
        let Self {
            decoder,
            pending,
            next,
            saw_frame,
        } = self;
        pending.extend_from_slice(input);
        let mut remaining = pending.as_slice();
        while !remaining.is_empty() {
            match *next {
                Part::FrameHeader => {
                    let Some(&magic) = remaining.first_chunk::<4>() else {
                        break;
                    };
                    match u32::from_le_bytes(magic) {
                        DATA_FRAME => {
                            let Some(descriptor) = remaining.get(4) else {
                                break;
                            };
                            let Some(header) = remaining.get(..header_length(*descriptor)) else {
                                break;
                            };
                            decoder.reset(header).map_err(|_| ())?;
                            remaining = &remaining[header.len()..];
                            *next = Part::Block;
                        }
                        magic if SKIPPABLE_FRAMES.contains(&magic) => {
                            let Some(&size) = remaining.get(4..).and_then(<[u8]>::first_chunk::<4>)
                            else {
                                break;
                            };
                            remaining = &remaining[8..];
                            *next = Part::Skip(u32::from_le_bytes(size) as usize);
                        }
                        // Preserve the HTTP decoder's tolerance for bytes
                        // trailing an otherwise decodable representation.
                        _ if *saw_frame => {
                            remaining = &[];
                            *next = Part::TrailingBytes;
                        }
                        _ => return Err(()),
                    }
                    *saw_frame = true;
                }
                Part::Block => {
                    let Some((block, last)) = complete_block(remaining)? else {
                        break;
                    };
                    let (first, second) = decoder.buffered_output();
                    let retained = first.len() + second.len();
                    let (read, _) = decoder.decode_from_to(block, &mut []).map_err(|_| ())?;
                    if read != block.len() {
                        return Err(());
                    }
                    append_new_block(decoder, retained, out)?;
                    remaining = &remaining[read..];
                    if last {
                        *next = if decoder.is_finished() {
                            Part::FrameHeader
                        } else {
                            Part::Checksum
                        };
                    }
                }
                Part::Checksum => {
                    let Some(checksum) = remaining.first_chunk::<4>() else {
                        break;
                    };
                    // The frame decoder can consume the optional checksum
                    // separately after the last block (RFC 8878 §3.1.1).
                    let (read, _) = decoder.decode_from_to(checksum, &mut []).map_err(|_| ())?;
                    if read != checksum.len() || !decoder.is_finished() {
                        return Err(());
                    }
                    decoder.collect_to_writer(std::io::sink()).map_err(|_| ())?;
                    remaining = &remaining[read..];
                    *next = Part::FrameHeader;
                }
                Part::Skip(count) => {
                    let skipped = count.min(remaining.len());
                    remaining = &remaining[skipped..];
                    *next = if skipped == count {
                        Part::FrameHeader
                    } else {
                        Part::Skip(count - skipped)
                    };
                }
                Part::TrailingBytes => break,
            }
        }
        let consumed = pending.len() - remaining.len();
        pending.drain(..consumed);
        Ok(())
    }
}

/// Keep the whole-body route's existing wider window limit and partial output.
/// An invalid or missing initial header leaves the original body in place.
pub(in crate::http) fn decode_whole(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut decoder = Zstd::with_window_limit(WHOLE_BODY_WINDOW);
    let mut output = Vec::new();
    let _ = decoder.write_into(bytes, &mut output);
    decoder.saw_frame.then_some(output)
}

/// Length of the magic and frame header from the layout in RFC 8878 §3.1.1.1.
fn header_length(descriptor: u8) -> usize {
    let single_segment = descriptor & 0x20 != 0;
    let dictionary = [0, 1, 2, 4][usize::from(descriptor & 3)];
    let content_size = match descriptor >> 6 {
        0 if single_segment => 1,
        0 => 0,
        1 => 2,
        2 => 4,
        _ => 8,
    };
    5 + usize::from(!single_segment) + dictionary + content_size
}

/// Wait for one complete block, with its header (RFC 8878 §3.1.1.2).
fn complete_block(bytes: &[u8]) -> Result<Option<(&[u8], bool)>, ()> {
    let Some(&[a, b, c]) = bytes.first_chunk::<3>() else {
        return Ok(None);
    };
    let header = u32::from_le_bytes([a, b, c, 0]);
    let size = (header >> 3) as usize;
    if size > MAX_BLOCK {
        return Err(());
    }
    let payload = match (header >> 1) & 3 {
        0 | 2 => size,
        1 => 1, // An RLE block stores a single byte; size is the output length.
        _ => return Err(()),
    };
    Ok(bytes
        .get(..3 + payload)
        .map(|block| (block, header & 1 != 0)))
}

fn append_new_block(decoder: &mut FrameDecoder, old: usize, out: &mut Vec<u8>) -> Result<(), ()> {
    // Old retained data is needed for backreferences. Copy only this block's
    // suffix to the consumer, then discard bytes outside the window.
    let (first, second) = decoder.buffered_output();
    let start = old.min(first.len());
    for bytes in [&first[start..], &second[old - start..]] {
        let length = bytes.len().min(MAX_BODY - out.len());
        out.extend_from_slice(&bytes[..length]);
        if length < bytes.len() {
            return Err(());
        }
    }
    decoder.collect_to_writer(std::io::sink()).map_err(|_| ())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compress(bytes: &[u8]) -> Vec<u8> {
        ruzstd::encoding::compress_to_vec(bytes, ruzstd::encoding::CompressionLevel::Fastest)
    }

    fn skip(magic: u32, payload: &[u8], out: &mut Vec<u8>) {
        out.extend_from_slice(&magic.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
    }

    #[test]
    fn zstd_joins_data_frames_through_split_skippable_frames() {
        let mut source = Vec::new();
        skip(*SKIPPABLE_FRAMES.start(), b"leading metadata", &mut source);
        source.extend(compress(b"alpha"));
        skip(*SKIPPABLE_FRAMES.end(), &vec![42; 150_000], &mut source);
        source.extend(compress(b"-beta"));
        source.extend(compress(b""));
        source.extend(compress(b"-gamma"));
        skip(*SKIPPABLE_FRAMES.start(), b"", &mut source);
        for piece in [1, 2, 3, 4, 5, 8, 17, 65_536, usize::MAX] {
            let mut decoder = Zstd::new();
            let mut out = Vec::new();
            for input in source.chunks(piece) {
                decoder.write_into(input, &mut out).unwrap();
                assert!(decoder.pending.len() <= MAX_BLOCK + 3);
            }
            assert!(decoder.pending.is_empty());
            assert_eq!(out, b"alpha-beta-gamma", "input piece {piece}");
        }
        assert_eq!(decode_whole(&source).unwrap(), b"alpha-beta-gamma");
    }

    #[test]
    fn zstd_delivers_each_flushed_block_without_losing_backreferences() {
        // libzstd 1.6.0, compression_level=5, window_log=10, checksum_flag=1.
        // FLUSH_BLOCK after each of 48 equal pieces, then FLUSH_FRAME after `final`.
        // The tiny compressed blocks refer back to earlier input in the 1 KiB
        // window. The decoded size exceeds three windows and wraps the ring.
        let data = b"!31-bit random transcript, replace gracefully. * Punctuation & more?";
        let mut first = b"\x28\xb5\x2f\xfd\x04\x00\x20\x02\x00".to_vec();
        first.extend_from_slice(data);
        let second = b"\x3c\x00\x00\x00\x01\x00\x71\xa0\x01\x08";
        let repeated = b"\x3c\x00\x00\x08\x21\x01\x00\x80\x02\x21";
        let long_reference = b"\x44\x00\x00\x10\x21\x33\x01\x00\x97\x00\x16";
        let mut decoder = Zstd::new();
        let mut wrapped = false;
        for index in 0..48 {
            let input: &[u8] = match index {
                0 => &first,
                1 => second,
                16 | 32 => long_reference,
                _ => repeated,
            };
            let (partial, completion) = input.split_at(input.len() - 1);
            assert!(decoder.write(partial).unwrap().is_empty());
            assert_eq!(decoder.write(completion).unwrap(), data, "block {index}");
            let (first, second) = decoder.decoder.buffered_output();
            assert!(first.len() + second.len() <= 1024);
            wrapped |= !second.is_empty();
        }
        assert!(wrapped);
        assert_eq!(decoder.write(b"\x29\x00\x00final").unwrap(), b"final");
        assert!(!decoder.decoder.is_finished());
        for byte in b"\xbc\x9d\x5c\x00" {
            assert!(decoder.write(&[*byte]).unwrap().is_empty());
        }
        assert!(decoder.decoder.is_finished());
        assert_eq!(
            decoder.decoder.get_checksum_from_data(),
            decoder.decoder.get_calculated_checksum(),
        );
        assert_eq!(
            decoder.write(&compress(b"new frame")).unwrap(),
            b"new frame"
        );
    }

    #[test]
    fn zstd_keeps_http_window_and_compatibility_boundaries() {
        // A raw last block with a declared 8 MiB window, then 9 MiB.
        let mut frame = *b"\x28\xb5\x2f\xfd\x00\x68\x19\x00\x00abc";
        assert_eq!(Zstd::new().write(&frame).unwrap(), b"abc");
        frame[5] = 0x69;
        assert!(Zstd::new().write(&frame).is_err());
        assert_eq!(decode_whole(&frame).unwrap(), b"abc");
        // 104 MiB fits the new library default, but exceeds our limit.
        assert_eq!(
            decode_whole(b"\x28\xb5\x2f\xfd\x00\x85\x19\x00\x00abc"),
            None
        );
        assert_eq!(decode_whole(b"unencoded"), None);

        let mut source = compress(b"first");
        source.extend_from_slice(&frame[..3]);
        assert_eq!(Zstd::new().write(&source).unwrap(), b"first");
        source.extend_from_slice(b"trailing bytes");
        assert_eq!(Zstd::new().write(&source).unwrap(), b"first");
        assert_eq!(decode_whole(&source).unwrap(), b"first");

        let mut source = compress(b"first");
        // The next frame has a reserved block type.
        source.extend_from_slice(b"\x28\xb5\x2f\xfd\x00\x00\x07\x00\x00");
        assert!(Zstd::new().write(&source).is_err());
        assert_eq!(decode_whole(&source).unwrap(), b"first");
    }
}
