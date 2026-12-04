//! Tokens of a block: a port of Go `compress/flate` token.go (go1.27.4).
//!
//! A token is a compound value: bits 0-15 xoffset (offset - 1) or the literal, bits 16-21 the
//! offset code, bits 22-29 xlength (length - 3), bits 30-31 the type (0 literal, 2 match).

use super::tables::{LENGTH_CODES1, OFFSET_CODES, OFFSET_CODES14};

pub(crate) const LENGTH_SHIFT: u32 = 22;
pub(crate) const OFFSET_MASK: u32 = (1 << LENGTH_SHIFT) - 1;
pub(crate) const MATCH_TYPE: u32 = 1 << 30;
pub(crate) const MATCH_OFFSET_ONLY_MASK: u32 = 0xffff;
/// The smallest match length per RFC 1951 3.2.5.
const BASE_MATCH_LENGTH: i32 = 3;

/// The tokens of a block and the histograms of their symbols.
pub(crate) struct Tokens {
    /// Length codes: index 0 is the end of block, 1.. the codes (lengthCodes1).
    pub(crate) extra_hist: [u16; 32],
    pub(crate) off_hist: [u16; 32],
    pub(crate) lit_hist: [u16; 256],
    /// Go has a uint16 here that wraps: it holds up to `maxStoreBlockSize` tokens.
    pub(crate) n: u16,
    /// 65536 entries.
    pub(crate) tokens: Vec<u32>,
}

impl Tokens {
    pub(crate) fn new() -> Self {
        Self {
            extra_hist: [0; 32],
            off_hist: [0; 32],
            lit_hist: [0; 256],
            n: 0,
            tokens: vec![0; 1 << 16],
        }
    }

    pub(crate) fn reset(&mut self) {
        if self.n == 0 {
            return;
        }
        self.n = 0;
        self.lit_hist = [0; 256];
        self.extra_hist = [0; 32];
        self.off_hist = [0; 32];
    }

    fn push(&mut self, t: u32) {
        self.tokens[usize::from(self.n)] = t;
        self.n = self.n.wrapping_add(1);
    }

    pub(crate) fn add_literal(&mut self, lit: u8) {
        let h = &mut self.lit_hist[usize::from(lit)];
        *h = h.wrapping_add(1);
        self.push(u32::from(lit));
    }

    /// Adds a match; `xlength` is the length - 3, `xoffset` the offset - 1.
    pub(crate) fn add_match(&mut self, xlength: u32, xoffset: u32) {
        let o_code = offset_code(xoffset);
        let xoffset = xoffset | (o_code << 16);
        let h = &mut self.extra_hist[usize::from(LENGTH_CODES1[(xlength & 255) as usize])];
        *h = h.wrapping_add(1);
        let h = &mut self.off_hist[(o_code & 31) as usize];
        *h = h.wrapping_add(1);
        self.push(MATCH_TYPE | (xlength << LENGTH_SHIFT) | xoffset);
    }

    /// Adds a match that can be longer than the longest one; `xlength` is the length itself,
    /// `xoffset` the offset - 1.
    pub(crate) fn add_match_long(&mut self, mut xlength: i32, xoffset: u32) {
        let oc = offset_code(xoffset);
        let xoffset = xoffset | (oc << 16);
        while xlength > 0 {
            let mut xl = xlength;
            if xl > 258 {
                // At least BASE_MATCH_LENGTH must be left over for the next one.
                xl = if xl > 258 + BASE_MATCH_LENGTH {
                    258
                } else {
                    258 - BASE_MATCH_LENGTH
                };
            }
            xlength -= xl;
            xl -= BASE_MATCH_LENGTH;
            let h = &mut self.extra_hist[usize::from(LENGTH_CODES1[(xl & 255) as usize])];
            *h = h.wrapping_add(1);
            let h = &mut self.off_hist[(oc & 31) as usize];
            *h = h.wrapping_add(1);
            self.push(MATCH_TYPE | ((xl as u32) << LENGTH_SHIFT) | xoffset);
        }
    }

    pub(crate) fn add_eob(&mut self) {
        self.push(256);
        let h = &mut self.extra_hist[0];
        *h = h.wrapping_add(1);
    }

    pub(crate) fn slice(&self) -> &[u32] {
        &self.tokens[..usize::from(self.n)]
    }

    /// An estimate of the size in bits of the optimal compression of the tokens (Go
    /// `EstimatedBits`): at least 1 bit and at most 15 per symbol.
    pub(crate) fn estimated_bits(&self) -> usize {
        let mut shannon = 0f32;
        let mut bits = 0usize;
        let mut n_matches = 0usize;
        let total = usize::from(self.n);
        if total > 0 {
            let inv_total = 1.0 / total as f32;
            for &v in &self.lit_hist {
                if v > 0 {
                    let n = f32::from(v);
                    shannon += (-m_fast_log2(n * inv_total)).clamp(1.0, 15.0) * n;
                }
            }
            // Just add 15 for EOB.
            shannon += 15.0;
            for (i, &v) in self.extra_hist[1..30].iter().enumerate() {
                if v > 0 {
                    let n = f32::from(v);
                    shannon += (-m_fast_log2(n * inv_total)).clamp(1.0, 15.0) * n;
                    bits += usize::from(super::bits::LENGTH_EXTRA_BITS[i & 31]) * usize::from(v);
                    n_matches += usize::from(v);
                }
            }
        }
        if n_matches > 0 {
            let inv_total = 1.0 / n_matches as f32;
            for (i, &v) in self.off_hist[..30].iter().enumerate() {
                if v > 0 {
                    let n = f32::from(v);
                    shannon += (-m_fast_log2(n * inv_total)).clamp(1.0, 15.0) * n;
                    bits += usize::from(super::bits::OFFSET_EXTRA_BITS[i & 31]) * usize::from(v);
                }
            }
        }
        shannon as usize + bits
    }
}

/// A fast approximation of log2(val), from https://stackoverflow.com/a/28730362.
#[allow(clippy::excessive_precision)]
fn m_fast_log2(val: f32) -> f32 {
    let mut ux = val.to_bits() as i32;
    let mut log2 = (((ux >> 23) & 255) - 128) as f32;
    ux &= -0x7f80_0001;
    ux += 127 << 23;
    let uval = f32::from_bits(ux as u32);
    log2 += ((-0.344_848_43 * uval + 2.024_665_78) * uval) - 0.674_877_59;
    log2
}

/// The offset code of `off` (the offset - 1).
pub(crate) fn offset_code(off: u32) -> u32 {
    if off < 256 {
        OFFSET_CODES[off as usize]
    } else {
        OFFSET_CODES14[((off >> 7) & 255) as usize]
    }
}

/// Writes literals into the tokens.
pub(crate) fn emit_literals(dst: &mut Tokens, lit: &[u8]) {
    for &v in lit {
        dst.add_literal(v);
    }
}
