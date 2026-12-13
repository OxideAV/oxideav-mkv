//! EBML (Extensible Binary Meta Language) primitives.
//!
//! Reference: <https://www.rfc-editor.org/rfc/rfc8794.html>
//!
//! - **Variable-length integers (VINTs)** encode an unsigned value with a
//!   leading-zeros prefix that signals the byte width. The first byte's MSB
//!   determines width: `1xxxxxxx` is 1 byte, `01xxxxxx ...` is 2 bytes, etc.,
//!   up to 8 bytes (`00000001 ...`). Element IDs use the same encoding but
//!   keep the marker bits as part of the ID; element sizes strip the marker.
//! - **Element**: a `(id, size, data)` triple. Master elements contain other
//!   elements concatenated.

use std::io::{Read, Seek, SeekFrom};

use oxideav_core::{Error, Result};

/// "Unknown size" marker used in streamable Segment headers (all payload bits 1).
pub const VINT_UNKNOWN_SIZE: u64 = u64::MAX;

/// Read an EBML VINT from `r`. Returns the parsed value and the number of
/// bytes consumed. If `keep_marker` is true, the leading 1 bit of the size
/// prefix is preserved (used for element IDs); otherwise it's stripped.
pub fn read_vint(r: &mut dyn Read, keep_marker: bool) -> Result<(u64, usize)> {
    let mut first = [0u8; 1];
    r.read_exact(&mut first)?;
    let b0 = first[0];
    if b0 == 0 {
        return Err(Error::invalid("EBML VINT: invalid leading byte 0x00"));
    }
    let len = (b0.leading_zeros() + 1) as usize;
    if len > 8 {
        return Err(Error::invalid("EBML VINT: width > 8 bytes"));
    }
    let mut value: u64 = if keep_marker {
        b0 as u64
    } else {
        (b0 & ((1u8 << (8 - len)) - 1)) as u64
    };
    let mut buf = [0u8; 8];
    let extra = len - 1;
    if extra > 0 {
        r.read_exact(&mut buf[..extra])?;
        for &b in &buf[..extra] {
            value = (value << 8) | (b as u64);
        }
    }
    // Detect the "unknown size" sentinel: all-payload-ones value.
    if !keep_marker && len <= 8 {
        let payload_bits = (8 - len) as u32 + 8 * extra as u32;
        let all_ones = if payload_bits >= 64 {
            u64::MAX
        } else {
            (1u64 << payload_bits) - 1
        };
        if value == all_ones {
            return Ok((VINT_UNKNOWN_SIZE, len));
        }
    }
    Ok((value, len))
}

/// Encode `value` as a VINT, choosing the smallest valid width if `min_width`
/// is 0, or padding to at least `min_width` bytes otherwise. Returns the
/// encoded bytes.
pub fn write_vint(value: u64, min_width: u8) -> Vec<u8> {
    if value == VINT_UNKNOWN_SIZE {
        // 0xFF encodes "unknown size" in 1 byte.
        return vec![0xFF];
    }
    let mut width = min_width.max(1);
    loop {
        let payload_bits = (8 - width as u32) + 8 * (width as u32 - 1);
        let all_ones = if payload_bits >= 64 {
            u64::MAX
        } else {
            (1u64 << payload_bits) - 1
        };
        // Reject the all-ones case (that's the unknown-size sentinel).
        if value < all_ones {
            break;
        }
        width += 1;
        if width > 8 {
            panic!("EBML VINT value too large to encode");
        }
    }
    let mut out = vec![0u8; width as usize];
    // Set marker bit at top of byte 0.
    out[0] = 1u8 << (8 - width);
    let mut v = value;
    for i in (0..width as usize).rev() {
        out[i] |= (v & 0xFF) as u8;
        v >>= 8;
    }
    out
}

/// Encode an element ID with its marker preserved (IDs are stored with the
/// marker bit included). Width is inferred from the ID's high byte.
pub fn write_element_id(id: u32) -> Vec<u8> {
    // ID layout: 1, 2, 3, or 4 bytes. The width equals the position of the
    // top set bit divided by 8 + 1, but specifically determined by leading zeros.
    let bytes = if id < 0x100 {
        1
    } else if id < 0x10000 {
        2
    } else if id < 0x1000000 {
        3
    } else {
        4
    };
    let mut out = Vec::with_capacity(bytes);
    for i in (0..bytes).rev() {
        out.push(((id >> (i * 8)) & 0xFF) as u8);
    }
    out
}

/// Header of an EBML element, fully read.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct ElementHeader {
    pub id: u32,
    /// Payload size; `VINT_UNKNOWN_SIZE` means "until parent ends".
    pub size: u64,
    /// Total bytes consumed for the header (id + size).
    pub header_len: usize,
}

/// Read an element header — VINT id (with marker) followed by VINT size (no marker).
pub fn read_element_header(r: &mut dyn Read) -> Result<ElementHeader> {
    let (id, id_len) = read_vint(r, true)?;
    if id > u32::MAX as u64 {
        return Err(Error::invalid("EBML: element id exceeds 32 bits"));
    }
    let (size, size_len) = read_vint(r, false)?;
    Ok(ElementHeader {
        id: id as u32,
        size,
        header_len: id_len + size_len,
    })
}

/// Read `n` bytes as a big-endian unsigned integer (1..=8 bytes).
pub fn read_uint(r: &mut dyn Read, n: usize) -> Result<u64> {
    if n > 8 {
        return Err(Error::invalid("EBML uint > 8 bytes"));
    }
    if n == 0 {
        return Ok(0);
    }
    let mut buf = [0u8; 8];
    r.read_exact(&mut buf[..n])?;
    let mut v = 0u64;
    for &b in &buf[..n] {
        v = (v << 8) | (b as u64);
    }
    Ok(v)
}

pub fn read_int(r: &mut dyn Read, n: usize) -> Result<i64> {
    if n == 0 {
        return Ok(0);
    }
    let raw = read_uint(r, n)?;
    let shift = 64 - 8 * n as u32;
    Ok(((raw << shift) as i64) >> shift)
}

pub fn read_float(r: &mut dyn Read, n: usize) -> Result<f64> {
    match n {
        0 => Ok(0.0),
        4 => {
            let mut buf = [0u8; 4];
            r.read_exact(&mut buf)?;
            Ok(f32::from_be_bytes(buf) as f64)
        }
        8 => {
            let mut buf = [0u8; 8];
            r.read_exact(&mut buf)?;
            Ok(f64::from_be_bytes(buf))
        }
        _ => Err(Error::invalid(format!(
            "EBML float must be 4 or 8 bytes (got {n})"
        ))),
    }
}

pub fn read_string(r: &mut dyn Read, n: usize) -> Result<String> {
    let mut buf = read_bytes(r, n)?;
    // Trim trailing NULs (common in MKV strings).
    while buf.last() == Some(&0) {
        buf.pop();
    }
    String::from_utf8(buf).map_err(|e| Error::invalid(format!("EBML string not UTF-8: {e}")))
}

/// Read exactly `n` bytes from `r`, with allocation bounded by the
/// reader's remaining input rather than by `n` itself.
///
/// EBML size VINTs can reach 2^56 - 2, all attacker-controlled. A naive
/// `vec![0u8; n]` would attempt to allocate gigabytes (then panic /
/// abort) before the truncated read ever fails. We instead use
/// `Read::take(n).read_to_end()`, which grows the buffer incrementally
/// as bytes actually arrive — so a torn or oversize length pre-allocates
/// at most the bytes the reader can produce. The trailing length check
/// preserves the original "exact `n` bytes required" contract: a short
/// read returns `Error::Eof` (mapped from the I/O error) so the demuxer
/// can decide whether to bail.
pub fn read_bytes(r: &mut dyn Read, n: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let read = r.take(n as u64).read_to_end(&mut buf)?;
    if read != n {
        return Err(Error::from(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("EBML: short read ({read} of {n} bytes)"),
        )));
    }
    Ok(buf)
}

/// Skip `n` bytes from a seekable reader.
///
/// Implemented via [`SeekFrom::Start`] rather than [`SeekFrom::Current`] to
/// stay safe under attacker-controlled sizes. EBML `Size` VINTs reach
/// `2^56 - 2` and an attacker can plant any value up to that ceiling on
/// an element body; the unknown-size sentinel ([`VINT_UNKNOWN_SIZE`]) is
/// `u64::MAX` itself. Casting either of those to `i64` for
/// `SeekFrom::Current` would wrap negative and seek the reader
/// *backwards* — a forged element could then loop a walker indefinitely
/// or stall the demuxer.
///
/// We instead read the current absolute position, add `n` saturating at
/// `u64::MAX`, and seek to that absolute offset. Off-the-end seeks are
/// fine on `Cursor` / `File` — they succeed without I/O, and the next
/// `read_exact` returns `UnexpectedEof`, which the demuxer's outer loop
/// surfaces as `Error::Eof`.
pub fn skip<R: Seek + ?Sized>(r: &mut R, n: u64) -> Result<()> {
    if n > 0 {
        let cur = r.stream_position()?;
        let target = cur.saturating_add(n);
        r.seek(SeekFrom::Start(target))?;
    }
    Ok(())
}

/// Compute the IEEE CRC-32 of `data`, as required by the EBML `CRC-32`
/// element (RFC 8794 §11.3.1).
///
/// The spec mandates "the IEEE-CRC-32 algorithm as used in the \[ISO3309\]
/// standard and in Section 8.1.1.6.2 of [ITU.V42], with initial value of
/// 0xFFFFFFFF" and that "the CRC value MUST be computed on a little-endian
/// bytestream and MUST use little-endian storage." That is the reflected
/// CRC-32 with reversed polynomial `0xEDB88320`, initial register all-ones,
/// and a final ones-complement — the same parameterisation PNG/zlib use.
/// Callers store / compare the result via [`u32::to_le_bytes`] to satisfy
/// the little-endian-storage requirement.
///
/// The table is built once on first call rather than stored as a literal,
/// so no numeric table is transcribed into source.
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = Crc32::new();
    crc.update(data);
    crc.finish()
}

/// The same CRC-32, fed in pieces — so an element body can be checked
/// while it is read, without holding it in memory.
pub(crate) struct Crc32 {
    /// The shift register (before the final complement).
    register: u32,
}

impl Crc32 {
    pub(crate) fn new() -> Self {
        Self {
            register: 0xFFFF_FFFF,
        }
    }

    pub(crate) fn update(&mut self, data: &[u8]) {
        let t = crc_tables();
        let mut crc = self.register;
        // Sixteen input bytes per step: the register is folded into the
        // first four, and each of the sixteen bytes then contributes the
        // register it would leave behind after the bytes that follow it
        // in the group — which is what `t[k]` tabulates. The lookups of
        // one step do not depend on each other, so the processor runs
        // them side by side; only the fold is serial, once per sixteen
        // bytes.
        let (groups, rest) = data.as_chunks::<16>();
        for g in groups {
            let lo = crc ^ u32::from_le_bytes([g[0], g[1], g[2], g[3]]);
            crc = t[15][(lo & 0xFF) as usize]
                ^ t[14][((lo >> 8) & 0xFF) as usize]
                ^ t[13][((lo >> 16) & 0xFF) as usize]
                ^ t[12][(lo >> 24) as usize]
                ^ t[11][g[4] as usize]
                ^ t[10][g[5] as usize]
                ^ t[9][g[6] as usize]
                ^ t[8][g[7] as usize]
                ^ t[7][g[8] as usize]
                ^ t[6][g[9] as usize]
                ^ t[5][g[10] as usize]
                ^ t[4][g[11] as usize]
                ^ t[3][g[12] as usize]
                ^ t[2][g[13] as usize]
                ^ t[1][g[14] as usize]
                ^ t[0][g[15] as usize];
        }
        for &b in rest {
            crc = t[0][((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
        }
        self.register = crc;
    }

    pub(crate) fn finish(self) -> u32 {
        self.register ^ 0xFFFF_FFFF
    }
}

/// `t[k][n]`: the register left by the byte `n` followed by `k` zero
/// bytes, starting from a zero register. `t[0]` is the usual
/// byte-at-a-time table; each further one is the previous advanced by
/// one zero byte. Built on first use from the polynomial alone.
fn crc_tables() -> &'static [[u32; 256]; 16] {
    use std::sync::OnceLock;
    static TABLES: OnceLock<[[u32; 256]; 16]> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut t = [[0u32; 256]; 16];
        for (n, slot) in t[0].iter_mut().enumerate() {
            let mut c = n as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *slot = c;
        }
        for k in 1..16 {
            for n in 0..256 {
                let prev = t[k - 1][n];
                t[k][n] = t[0][(prev & 0xFF) as usize] ^ (prev >> 8);
            }
        }
        t
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn crc32_in_pieces_matches_the_bitwise_definition() {
        // The definition, one bit at a time.
        fn bitwise(data: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for &b in data {
                crc ^= b as u32;
                for _ in 0..8 {
                    crc = if crc & 1 != 0 {
                        0xEDB8_8320 ^ (crc >> 1)
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }
        // The check value every description of this CRC quotes.
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        let data: Vec<u8> = (0..5000u32).map(|i| (i * 7 + (i >> 3)) as u8).collect();
        for len in [0usize, 1, 7, 8, 9, 15, 16, 17, 63, 64, 1000, 5000] {
            assert_eq!(crc32_ieee(&data[..len]), bitwise(&data[..len]), "len {len}");
        }
        // Any split into pieces gives the same value.
        for cut in [0usize, 1, 3, 8, 13, 4096, 4999] {
            let mut c = Crc32::new();
            c.update(&data[..cut]);
            c.update(&data[cut..cut.max(2500)]);
            c.update(&data[cut.max(2500)..]);
            assert_eq!(c.finish(), bitwise(&data), "cut {cut}");
        }
    }

    #[test]
    fn vint_round_trip_small() {
        for v in [
            0u64,
            1,
            126,
            127,
            128,
            255,
            16_000,
            1_000_000,
            1_234_567_890,
        ]
        .iter()
        {
            let bytes = write_vint(*v, 0);
            let mut c = Cursor::new(&bytes);
            let (got, len) = read_vint(&mut c, false).unwrap();
            assert_eq!(got, *v, "v={v}");
            assert_eq!(len, bytes.len());
        }
    }

    #[test]
    fn vint_known_widths() {
        // 1-byte:  v=0   → 0x80
        assert_eq!(write_vint(0, 0), vec![0x80]);
        // 1-byte: v=126 → 0xFE  (127 is the all-ones unknown-size sentinel)
        assert_eq!(write_vint(126, 0), vec![0xFE]);
        // 2-byte: v=127 → 0x40 0x7F  (must spill into 2 bytes to avoid sentinel)
        assert_eq!(write_vint(127, 0), vec![0x40, 0x7F]);
    }

    #[test]
    fn id_round_trip() {
        // EBML root ID = 0x1A45DFA3 → 4 bytes preserving marker.
        let bytes = write_element_id(0x1A45DFA3);
        assert_eq!(bytes, vec![0x1A, 0x45, 0xDF, 0xA3]);
        let mut c = Cursor::new(&bytes);
        let (got, len) = read_vint(&mut c, true).unwrap();
        assert_eq!(got as u32, 0x1A45DFA3);
        assert_eq!(len, 4);
    }

    #[test]
    fn unknown_size_sentinel() {
        let mut c = Cursor::new(&[0xFFu8]);
        let (v, _) = read_vint(&mut c, false).unwrap();
        assert_eq!(v, VINT_UNKNOWN_SIZE);
    }

    #[test]
    fn crc32_check_value() {
        // The canonical IEEE CRC-32 "check" value: the CRC of the ASCII
        // string "123456789" is 0xCBF43926. This pins the polynomial,
        // init value, reflection, and final XOR all at once.
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn crc32_empty_is_zero() {
        // With init 0xFFFFFFFF and final ones-complement, the CRC of the
        // empty string is 0x00000000.
        assert_eq!(crc32_ieee(b""), 0);
    }

    #[test]
    fn crc32_little_endian_storage() {
        // RFC 8794 §11.3.1: the value is stored little-endian. The CRC-32
        // element body for "123456789" is therefore 26 39 F4 CB.
        let crc = crc32_ieee(b"123456789");
        assert_eq!(crc.to_le_bytes(), [0x26, 0x39, 0xF4, 0xCB]);
    }
}
