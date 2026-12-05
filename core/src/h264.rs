//! H.264 Annex-B helpers for the overlay transcoder.
//! SPDX-License-Identifier: GPL-2.0-only
//! Default bitstream_restriction values follow aa-proxy-rs (src/overlay.rs, write_zero_latency_vui).

pub const NAL_IDR: u8 = 5;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;

const SC: [u8; 4] = [0, 0, 0, 1];

/// NAL units of an Annex-B buffer, start codes stripped (3- and 4-byte start codes; zero bytes
/// right before a start code are not part of the preceding NAL). Bytes before the first start code are ignored.
pub fn nals(buf: &[u8]) -> impl Iterator<Item = &[u8]> {
    let sc = |b: &[u8]| b.windows(3).position(|w| w == [0, 0, 1]);
    let mut rest = sc(buf).map(|i| &buf[i + 3..]);
    std::iter::from_fn(move || {
        let b = rest?;
        let (nal, next) = match sc(b) {
            Some(i) => (&b[..i], Some(&b[i + 3..])),
            None => (b, None),
        };
        rest = next;
        Some(
            nal.iter()
                .rposition(|&x| x != 0)
                .map_or(&nal[..0], |i| &nal[..=i]),
        )
    })
}

/// nal_unit_type (first byte & 0x1f); 0 for an empty NAL.
pub fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map_or(0, |b| b & 0x1f)
}

/// True if `buf` (Annex-B, may be truncated mid-NAL) contains an IDR slice NAL.
/// Reads only NAL header bytes, up to the first slice: all slices of a picture share its type.
pub fn has_idr(mut buf: &[u8]) -> bool {
    while let Some(i) = buf.windows(3).position(|w| w == [0, 0, 1]) {
        buf = &buf[i + 3..];
        if let Some(t @ 1..=5) = buf.first().map(|b| b & 0x1f) {
            return t == NAL_IDR;
        }
    }
    false
}

/// All SPS and PPS NALs of `buf`, re-emitted as Annex-B with 4-byte start codes, in order; empty if none.
pub fn params(buf: &[u8]) -> Vec<u8> {
    nals(buf)
        .filter(|n| matches!(nal_type(n), NAL_SPS | NAL_PPS))
        .flat_map(|n| SC.iter().chain(n))
        .copied()
        .collect()
}

/// Cropped (displayed) frame size from an SPS NAL (header byte included, start code stripped, still escaped).
pub fn sps_size(sps: &[u8]) -> Option<(u32, u32)> {
    parse(&unescape(sps)).map(|s| s.size)
}

/// Appends `buf` to `out` with every SPS rewritten for zero-latency decoder output and its level_idc
/// lowered to at most `level`.
/// No SPS in `buf`: appended unchanged (one extend_from_slice, start codes preserved).
/// Otherwise every NAL is re-emitted with a 4-byte start code; an SPS that fails to parse is copied unchanged.
pub fn zero_latency(buf: &[u8], out: &mut Vec<u8>, level: u8) {
    if !nals(buf).any(|n| nal_type(n) == NAL_SPS) {
        out.extend_from_slice(buf);
        return;
    }
    for n in nals(buf) {
        out.extend_from_slice(&SC);
        let at = out.len();
        if nal_type(n) != NAL_SPS {
            out.extend_from_slice(n);
            continue;
        }
        out.extend_from_slice(&patch(n).unwrap_or_else(|| n.to_vec()));
        // level_idc follows the fixed profile and constraint bytes, never escaped.
        if let Some(l) = out.get_mut(at + 3) {
            *l = (*l).min(level);
        }
    }
}

/// Rewritten SPS NAL (escaped): VUI with bitstream_restriction forcing no reordering.
fn patch(nal: &[u8]) -> Option<Vec<u8>> {
    let raw = unescape(nal);
    let s = parse(&raw)?;
    let mut w = W::default();
    w.copy(&raw, 0, s.vui);
    if raw[1] == 66 {
        w.d[2] |= 0xc0;
    }
    w.put(1, 1);
    match s.br_at {
        Some(at) => w.copy(&raw, s.vui + 1, at),
        None => w.put(0, 8),
    }
    // Absent: the values the spec infers (E.2.1).
    let [mv, bytes, bits, h, v] =
        s.br.map_or([1, 2, 1, 15, 15], |b| [b[0], b[1], b[2], b[3], b[4]]);
    w.put(1, 1);
    w.put(mv.into(), 1);
    [bytes, bits, h, v, 0, s.refs.max(1)]
        .into_iter()
        .for_each(|x| w.ue(x));
    w.put(1, 1);
    while !w.n.is_multiple_of(8) {
        w.put(0, 1);
    }
    let mut out = Vec::with_capacity(w.d.len() + 4);
    let mut zeros = 0;
    for b in w.d {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    Some(out)
}

fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut zeros = 0;
    nal.iter()
        .copied()
        .filter(|&b| {
            let keep = zeros < 2 || b != 3;
            zeros = if b == 0 && keep { zeros + 1 } else { 0 };
            keep
        })
        .collect()
}

struct Sps {
    size: (u32, u32),
    refs: u32,
    /// Bit position of vui_parameters_present_flag.
    vui: usize,
    /// Bit position of bitstream_restriction_flag, if a VUI is present.
    br_at: Option<usize>,
    /// motion_vectors_over_pic_boundaries_flag, max_bytes_per_pic_denom, max_bits_per_mb_denom,
    /// log2_max_mv_length_horizontal/vertical, max_num_reorder_frames, max_dec_frame_buffering.
    br: Option<[u32; 7]>,
}

/// Full SPS syntax (7.3.2.1.1, E.1.1) of an unescaped NAL including its header byte.
fn parse(raw: &[u8]) -> Option<Sps> {
    let mut r = R { d: raw, p: 8 };
    let profile = r.bits(8)?;
    r.bits(16)?;
    r.ue()?;
    let mut chroma = 1;
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let idc = r.ue()?;
        chroma = idc;
        if idc == 3 && r.bit()? == 1 {
            chroma = 0; // separate_colour_plane: ChromaArrayType 0
        }
        r.ue()?;
        r.ue()?;
        r.bit()?;
        if r.bit()? == 1 {
            for i in 0..if idc == 3 { 12 } else { 8 } {
                if r.bit()? == 1 {
                    let (mut last, mut next) = (8, 8);
                    for _ in 0..if i < 6 { 16 } else { 64 } {
                        if next != 0 {
                            next = (last + r.se()?).rem_euclid(256);
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    r.ue()?;
    match r.ue()? {
        0 => {
            r.ue()?;
        }
        1 => {
            r.bit()?;
            r.se()?;
            r.se()?;
            for _ in 0..r.ue()? {
                r.se()?;
            }
        }
        2 => {}
        _ => return None,
    }
    let refs = r.ue()?;
    r.bit()?;
    let w = u64::from(r.ue()?) + 1;
    let h = u64::from(r.ue()?) + 1;
    let frame = u64::from(r.bit()?);
    if frame == 0 {
        r.bit()?;
    }
    r.bit()?;
    let mut crop = [0; 4];
    if r.bit()? == 1 {
        for c in &mut crop {
            *c = u64::from(r.ue()?);
        }
    }
    let (cx, cy) = match chroma {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let cy = cy * (2 - frame);
    let size = (
        u32::try_from((w * 16).checked_sub(cx * (crop[0] + crop[1]))?).ok()?,
        u32::try_from((h * 16 * (2 - frame)).checked_sub(cy * (crop[2] + crop[3]))?).ok()?,
    );
    let vui = r.p;
    let (mut br_at, mut br) = (None, None);
    if r.bit()? == 1 {
        if r.bit()? == 1 && r.bits(8)? == 255 {
            r.bits(32)?;
        }
        if r.bit()? == 1 {
            r.bit()?;
        }
        if r.bit()? == 1 {
            r.bits(4)?;
            if r.bit()? == 1 {
                r.bits(24)?;
            }
        }
        if r.bit()? == 1 {
            r.ue()?;
            r.ue()?;
        }
        if r.bit()? == 1 {
            r.bits(32)?;
            r.bits(32)?;
            r.bit()?;
        }
        let mut hrd = false;
        for _ in 0..2 {
            if r.bit()? == 1 {
                hrd = true;
                let n = r.ue()?;
                r.bits(8)?;
                for _ in 0..=n {
                    r.ue()?;
                    r.ue()?;
                    r.bit()?;
                }
                r.bits(20)?;
            }
        }
        if hrd {
            r.bit()?;
        }
        r.bit()?;
        br_at = Some(r.p);
        if r.bit()? == 1 {
            br = Some([
                r.bit()?,
                r.ue()?,
                r.ue()?,
                r.ue()?,
                r.ue()?,
                r.ue()?,
                r.ue()?,
            ]);
        }
    }
    Some(Sps {
        size,
        refs,
        vui,
        br_at,
        br,
    })
}

struct R<'a> {
    d: &'a [u8],
    p: usize,
}

impl R<'_> {
    fn bit(&mut self) -> Option<u32> {
        let b = self.d.get(self.p / 8)? >> (7 - self.p % 8) & 1;
        self.p += 1;
        Some(b.into())
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        (0..n).try_fold(0, |v, _| Some(v << 1 | self.bit()?))
    }

    fn ue(&mut self) -> Option<u32> {
        let mut z = 0;
        while self.bit()? == 0 {
            z += 1;
            if z > 31 {
                return None;
            }
        }
        Some((1u32 << z) - 1 + self.bits(z)?)
    }

    fn se(&mut self) -> Option<i32> {
        let k = self.ue()?;
        Some(if k & 1 == 1 {
            k.div_ceil(2) as i32
        } else {
            -((k / 2) as i32)
        })
    }
}

#[derive(Default)]
struct W {
    d: Vec<u8>,
    n: usize,
}

impl W {
    fn put(&mut self, v: u64, n: u32) {
        for i in (0..n).rev() {
            if self.n.is_multiple_of(8) {
                self.d.push(0);
            }
            if v >> i & 1 == 1 {
                *self.d.last_mut().unwrap() |= 0x80 >> (self.n % 8);
            }
            self.n += 1;
        }
    }

    fn ue(&mut self, v: u32) {
        let x = u64::from(v) + 1;
        let len = 64 - x.leading_zeros();
        self.put(0, len - 1);
        self.put(x, len);
    }

    fn copy(&mut self, src: &[u8], from: usize, to: usize) {
        (from..to).for_each(|p| self.put((src[p / 8] >> (7 - p % 8) & 1).into(), 1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Baseline 1920x1080 SPS from x264 with VUI stripped / bitstream_restriction stripped
    // (timing 1/60, contains emulation prevention), and a High SPS with reorder 2.
    const NOVUI: &[u8] = &[
        0x67, 0x42, 0xc0, 0x28, 0xd9, 0x00, 0x78, 0x02, 0x27, 0xe5, 0x40,
    ];
    const NOBR: &[u8] = &[
        0x67, 0x42, 0xc0, 0x28, 0xd9, 0x00, 0x78, 0x02, 0x27, 0xe5, 0xc0, 0x44, 0x00, 0x00, 0x03,
        0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xf0, 0x10,
    ];
    const HIGH: &[u8] = &[
        0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0xc0, 0x44, 0x00, 0x00,
        0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xf0, 0x3c, 0x60, 0xc6, 0x58,
    ];

    /// Patches `sps`, checks invariants and returns the output's bitstream_restriction values.
    fn check(sps: &[u8]) -> [u32; 7] {
        let mut out = vec![];
        zero_latency(&[&[0, 0, 1], sps].concat(), &mut out, u8::MAX);
        assert_eq!(out[..4], SC);
        let (src, dst) = (unescape(sps), unescape(&out[4..]));
        let (a, b) = (parse(&src).unwrap(), parse(&dst).unwrap());
        assert_eq!(b.size, (1920, 1080));
        assert_eq!(sps_size(&out[4..]), sps_size(sps));
        let keep = a.br_at.unwrap_or(a.vui) / 8;
        assert_eq!(src[..keep], dst[..keep]);
        let br = b.br.unwrap();
        assert_eq!(br[5..], [0, a.refs.max(1)]);
        br
    }

    #[test]
    fn split() {
        let buf = [
            9, 0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 0, 0, 1, 0x65, 3, 0, 0,
        ];
        let v: Vec<_> = nals(&buf).collect();
        assert_eq!(v, [&[0x67, 1][..], &[0x68, 2], &[0x65, 3]]);
        assert_eq!(nal_type(&[]), 0);
        assert!(has_idr(&buf[..19]));
        assert!(!has_idr(&buf[..17]));
        // Stops at the first slice.
        assert!(!has_idr(&[0, 0, 1, 0x41, 0, 0, 1, 0x65]));
        assert_eq!(params(&buf), [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2]);
        assert!(params(&buf[12..]).is_empty());
    }

    #[test]
    fn size() {
        assert_eq!(sps_size(HIGH), Some((1920, 1080)));
        assert_eq!(sps_size(NOVUI), Some((1920, 1080)));
        assert_eq!(sps_size(&HIGH[..5]), None);
    }

    #[test]
    fn no_vui() {
        assert_eq!(check(NOVUI)[..5], [1, 2, 1, 15, 15]);
    }

    #[test]
    fn vui_without_restriction() {
        assert_eq!(check(NOBR)[..5], [1, 2, 1, 15, 15]);
    }

    #[test]
    fn restriction_reorder() {
        assert_eq!(parse(&unescape(HIGH)).unwrap().br.unwrap()[5..], [2, 4]);
        assert_eq!(check(HIGH), [1, 0, 0, 11, 11, 0, 4]);
    }

    #[test]
    fn constrained_baseline() {
        let mut sps = NOVUI.to_vec();
        sps[2] = 0;
        let mut out = vec![];
        zero_latency(&[&SC, &sps[..]].concat(), &mut out, u8::MAX);
        assert_eq!(out[6], 0xc0);
        let mut out = vec![];
        zero_latency(&[&SC, HIGH].concat(), &mut out, u8::MAX);
        assert_eq!(out[6], 0);
    }

    #[test]
    fn level_is_clamped() {
        for (max, level) in [(0x1f, 0x1f), (0x33, 0x28)] {
            let mut out = vec![];
            zero_latency(&[&SC, HIGH].concat(), &mut out, max);
            assert_eq!(out[7], level);
        }
    }

    #[test]
    fn fast_path() {
        let buf = [0, 0, 1, 0x65, 1, 2, 0, 0, 0, 1, 0x41, 3];
        let mut out = vec![7];
        zero_latency(&buf, &mut out, u8::MAX);
        assert_eq!(out[1..], buf);
    }

    #[test]
    fn escape() {
        assert_eq!(unescape(&[0, 0, 3, 0, 0, 3, 3, 1]), [0, 0, 0, 0, 3, 1]);
        let mut out = vec![];
        zero_latency(&[&SC, NOBR].concat(), &mut out, u8::MAX);
        assert!(out[4..].windows(3).all(|w| w[..2] != [0, 0] || w[2] == 3));
        assert!(out[4..].windows(3).any(|w| w == [0, 0, 3]));
    }

    #[test]
    fn malformed() {
        let bad = [0x67, 0x42, 0xc0, 0x28, 0x00, 0x00];
        let buf = [&[0, 0, 1][..], &bad[..4], &SC, &[0x65, 1]].concat();
        let mut out = vec![];
        zero_latency(&buf, &mut out, u8::MAX);
        assert_eq!(out, [&SC, &bad[..4], &SC, &[0x65, 1]].concat());
        assert_eq!(patch(&bad), None);
        assert_eq!(patch(&HIGH[..12]), None);
    }
}
