//! AA transport framing: `[ch u8][flags u8][len u16 BE]`, plus `[total u32 BE]` on FIRST-without-LAST.
// Ported from aa-proxy-rs mitm.rs/packet_fragment.rs (Copyright (C) Mariusz Białończyk and aa-proxy-rs contributors), GPL-2.0-only.

use std::ops::Range;

pub const FIRST: u8 = 1 << 0;
pub const LAST: u8 = 1 << 1;
pub const MASK: u8 = FIRST | LAST;
/// A control message (e.g. CHANNEL_OPEN) on a service channel; relayed as is, named for the tests.
#[cfg(test)]
pub const CONTROL: u8 = 1 << 2;
pub const ENCRYPTED: u8 = 1 << 3;

/// Plaintext payload per FIRST fragment, as observed in native AA streams.
const FIRST_CHUNK: usize = 16_120;
/// Continuation headers are 4 bytes shorter, so their payload is 4 bytes larger (OpenAuto/aasdk style).
const CONT_CHUNK: usize = FIRST_CHUNK + 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub ch: u8,
    pub flags: u8,
    /// Total plaintext message length; meaningful only when `extended(flags)`.
    pub total: u32,
    /// Header length.
    pub hlen: usize,
    /// Payload length.
    pub len: usize,
}

/// FIRST-without-LAST frames carry the 4-byte total length.
fn extended(flags: u8) -> bool {
    flags & MASK == FIRST
}

fn header_len(flags: u8) -> usize {
    if extended(flags) {
        8
    } else {
        4
    }
}

/// Parses the header of the first frame in `buf`; None until the whole frame is buffered.
pub fn parse(buf: &[u8]) -> Option<Header> {
    let flags = *buf.get(1)?;
    let hlen = header_len(flags);
    let hdr = buf.get(..hlen)?;
    let len = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
    let total = if hlen == 8 {
        u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]])
    } else {
        0
    };
    (buf.len() >= hlen + len).then_some(Header {
        ch: hdr[0],
        flags,
        total,
        hlen,
        len,
    })
}

/// Appends a header with a placeholder length; returns its offset for `end`.
pub fn begin(out: &mut Vec<u8>, ch: u8, flags: u8, total: u32) -> usize {
    let at = out.len();
    out.extend_from_slice(&[ch, flags, 0, 0]);
    if extended(flags) {
        out.extend_from_slice(&total.to_be_bytes());
    }
    at
}

/// Sets the length of the frame started at `at` to everything appended after its header.
pub fn end(out: &mut [u8], at: usize) -> crate::Result<()> {
    let len = out.len() - at - header_len(out[at + 1]);
    let len = u16::try_from(len).map_err(|_| format!("frame payload too large: {len}"))?;
    out[at + 2..at + 4].copy_from_slice(&len.to_be_bytes());
    Ok(())
}

/// Splits a plaintext message of `len` bytes into frames: (FIRST/LAST bits, payload range).
pub fn fragments(len: usize) -> impl Iterator<Item = (u8, Range<usize>)> {
    let mut pos = 0;
    let mut done = false;
    std::iter::from_fn(move || {
        if done {
            return None;
        }
        let first = pos == 0;
        let end = len.min(pos + if first { FIRST_CHUNK } else { CONT_CHUNK });
        done = end == len;
        let kind = if first { FIRST } else { 0 } | if done { LAST } else { 0 };
        let range = pos..end;
        pos = end;
        Some((kind, range))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ch: u8, flags: u8, total: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let at = begin(&mut out, ch, flags, total);
        out.extend_from_slice(payload);
        end(&mut out, at).unwrap();
        out
    }

    #[test]
    fn roundtrip_short_header() {
        let buf = frame(3, ENCRYPTED | FIRST | LAST, 99, &[1, 2, 3]);
        assert_eq!(buf, [3, 0x0b, 0, 3, 1, 2, 3]);
        let h = parse(&buf).unwrap();
        assert_eq!(
            h,
            Header {
                ch: 3,
                flags: 0x0b,
                total: 0,
                hlen: 4,
                len: 3
            }
        );
    }

    #[test]
    fn roundtrip_extended_header() {
        let buf = frame(1, FIRST, 0x0102_0304, &[9; 5]);
        assert_eq!(buf[..8], [1, FIRST, 0, 5, 1, 2, 3, 4]);
        let h = parse(&buf).unwrap();
        assert_eq!(
            h,
            Header {
                ch: 1,
                flags: FIRST,
                total: 0x0102_0304,
                hlen: 8,
                len: 5
            }
        );
    }

    #[test]
    fn parse_waits_for_whole_frame() {
        let buf = frame(1, FIRST, 6, &[0; 6]);
        assert!((0..buf.len()).all(|n| parse(&buf[..n]).is_none()));
        assert_eq!(parse(&[0, LAST, 0, 0]).unwrap().len, 0);
    }

    #[test]
    fn end_rejects_oversized_payload() {
        let mut out = Vec::new();
        let at = begin(&mut out, 0, FIRST | LAST, 0);
        out.resize(out.len() + 65_536, 0);
        assert!(end(&mut out, at).is_err());
    }

    #[test]
    fn fragments_use_openauto_style_sizes() {
        let f: Vec<_> = fragments(55_251).collect();
        assert_eq!(
            f,
            [
                (FIRST, 0..16_120),
                (0, 16_120..32_244),
                (0, 32_244..48_368),
                (LAST, 48_368..55_251)
            ]
        );
    }

    #[test]
    fn small_message_is_single_frame() {
        assert_eq!(fragments(10).collect::<Vec<_>>(), [(FIRST | LAST, 0..10)]);
        assert_eq!(fragments(0).collect::<Vec<_>>(), [(FIRST | LAST, 0..0)]);
        assert_eq!(
            fragments(FIRST_CHUNK).collect::<Vec<_>>(),
            [(FIRST | LAST, 0..FIRST_CHUNK)]
        );
    }
}
