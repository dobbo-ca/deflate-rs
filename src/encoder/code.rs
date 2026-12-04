//! Huffman codes: a port of Go `compress/flate` huffman_code.go (go1.27.4).
//!
//! An `hcode` is a `u32`: the length of the code in bits in the low 8 bits, the code above them.

use std::sync::OnceLock;

/// The number of valid literal/length symbols.
pub(crate) const LITERAL_COUNT: usize = 286;
const MAX_BITS_LIMIT: usize = 16;

pub(crate) fn hlen(h: u32) -> u8 {
    h as u8
}

pub(crate) fn code64(h: u32) -> u64 {
    u64::from(h >> 8)
}

fn newhcode(code: u16, length: u8) -> u32 {
    u32::from(length) | (u32::from(code) << 8)
}

#[derive(Clone, Copy, Default)]
struct LiteralNode {
    literal: u16,
    freq: u16,
}

#[derive(Clone, Copy, Default)]
struct LevelInfo {
    level: i32,
    last_freq: i32,
    next_char_freq: i32,
    next_pair_freq: i32,
    needed: i32,
}

/// Generates Huffman codes from a frequency table, as RFC 1951 3.2.2.
pub(crate) struct HuffmanEncoder {
    pub(crate) codes: Vec<u32>,
    bit_count: [i32; 17],
    /// The longest possible frequency table (`LITERAL_COUNT`) and one more.
    freqcache: [LiteralNode; LITERAL_COUNT + 1],
}

/// The `b`-bit reversal of `x`.
fn reverse_bits(x: u16, b: u8) -> u16 {
    (x << ((16 - b) & 15)).reverse_bits()
}

impl HuffmanEncoder {
    pub(crate) fn new(size: usize) -> Self {
        Self {
            codes: vec![0; size],
            bit_count: [0; 17],
            freqcache: [LiteralNode::default(); LITERAL_COUNT + 1],
        }
    }

    /// The number of bits needed to encode `freq`.
    pub(crate) fn bit_length(&self, freq: &[u16]) -> usize {
        bit_length(&self.codes, freq)
    }

    /// The number of bits needed to encode `b`; a byte without a code counts 1 bit.
    pub(crate) fn bit_length_raw(&self, b: &[u8]) -> usize {
        b.iter()
            .map(|&f| usize::from(hlen(self.codes[usize::from(f)])).max(1))
            .sum()
    }

    /// The number of bits to encode `freq`, `i32::MAX` if it cannot be encoded.
    pub(crate) fn can_encode_len(&self, freq: &[u16]) -> usize {
        let mut total = 0usize;
        for (i, &f) in freq.iter().enumerate() {
            if f != 0 {
                let code = self.codes[i];
                if code == 0 {
                    return i32::MAX as usize;
                }
                total += usize::from(f) * usize::from(hlen(code));
            }
        }
        total
    }

    /// Rewrites the codes to be the Huffman code for the frequencies `freq`, with at most
    /// `max_bits` bits for any literal.
    pub(crate) fn generate(&mut self, freq: &[u16], max_bits: i32) {
        let Self {
            codes,
            bit_count,
            freqcache,
        } = self;
        let list = &mut freqcache[..=freq.len()];
        let codes = &mut codes[..freq.len()];
        // The non-zero literals and their frequencies.
        let mut count = 0;
        for (i, &f) in freq.iter().enumerate() {
            if f != 0 {
                list[count] = LiteralNode {
                    literal: i as u16,
                    freq: f,
                };
                count += 1;
            } else {
                codes[i] = 0;
            }
        }
        list[count] = LiteralNode::default();
        if count <= 2 {
            // With two or fewer literals, everything has bit length 1.
            for (i, node) in list[..count].iter().enumerate() {
                codes[usize::from(node.literal)] = newhcode(i as u16, 1);
            }
            return;
        }
        // Literals fit in 9 bits, so (freq, literal) is a unique key.
        list[..count].sort_unstable_by_key(|a| (u32::from(a.freq) << 10) + u32::from(a.literal));
        let max_bits = bit_counts(bit_count, &mut list[..=count], max_bits);
        assign_encoding_and_size(&bit_count[..=max_bits], &mut list[..count], codes);
    }
}

fn bit_length(codes: &[u32], freq: &[u16]) -> usize {
    let mut total = 0usize;
    for (i, &f) in freq.iter().enumerate() {
        if f != 0 {
            total += usize::from(f) * usize::from(hlen(codes[i]));
        }
    }
    total
}

/// The codes of the fixed literal/length table.
pub(crate) fn fixed_literal() -> &'static [u32] {
    static CODES: OnceLock<Vec<u32>> = OnceLock::new();
    CODES.get_or_init(|| {
        (0..LITERAL_COUNT as u16)
            .map(|ch| {
                let (bits, size) = match ch {
                    // size 8, 000110000 .. 10111111
                    0..=143 => (ch + 48, 8),
                    // size 9, 110010000 .. 111111111
                    144..=255 => (ch + 400 - 144, 9),
                    // size 7, 0000000 .. 0010111
                    256..=279 => (ch - 256, 7),
                    // size 8, 11000000 .. 11000111
                    _ => (ch + 192 - 280, 8),
                };
                newhcode(reverse_bits(bits, size), size)
            })
            .collect()
    })
}

/// The codes of the fixed offset table.
pub(crate) fn fixed_offset() -> &'static [u32] {
    static CODES: OnceLock<Vec<u32>> = OnceLock::new();
    CODES.get_or_init(|| {
        (0..30u16)
            .map(|ch| newhcode(reverse_bits(ch, 5), 5))
            .collect()
    })
}

/// The number of bits needed to encode `freq` with the fixed literal/length codes.
pub(crate) fn fixed_literal_bit_length(freq: &[u16]) -> usize {
    bit_length(fixed_literal(), freq)
}

/// The number of bits needed to encode `freq` with the fixed offset codes.
pub(crate) fn fixed_offset_bit_length(freq: &[u16]) -> usize {
    bit_length(fixed_offset(), freq)
}

/// How many literals are encoded with each number of bits. `list` is the non-zero literals in
/// order of increasing frequency, with one more element after them for a sentinel. Returns the
/// largest number of bits; `bit_count[1..=that]` is the result. Only for three literals or more.
fn bit_counts(bit_count: &mut [i32; 17], list: &mut [LiteralNode], max_bits: i32) -> usize {
    let n = (list.len() - 1) as i32;
    list[n as usize] = LiteralNode {
        literal: u16::MAX,
        freq: u16::MAX,
    };
    // The tree can't have greater depth than n - 1.
    let max_bits = max_bits.min(n - 1) as usize;

    // A bogus level 0, so that levels[1].needed == 0 and its nextPairFreq is never chosen.
    let mut levels = [LevelInfo::default(); MAX_BITS_LIMIT];
    // leaf_counts[i][j] is the number of literals at the left of the level j ancestor of the
    // rightmost node at level i.
    let mut leaf_counts = [[0i32; MAX_BITS_LIMIT]; MAX_BITS_LIMIT];

    for level in 1..=max_bits {
        // For every level, the first two items are the first two characters.
        levels[level] = LevelInfo {
            level: level as i32,
            last_freq: i32::from(list[1].freq),
            next_char_freq: i32::from(list[2].freq),
            next_pair_freq: i32::from(list[0].freq) + i32::from(list[1].freq),
            needed: 0,
        };
        leaf_counts[level][level] = 2;
        if level == 1 {
            levels[level].next_pair_freq = i32::MAX;
        }
    }

    // A total of 2n - 2 items at the top level, and 2 are done.
    levels[max_bits].needed = 2 * n - 4;

    let mut level = max_bits;
    while level < 16 {
        if levels[level].next_pair_freq == i32::MAX && levels[level].next_char_freq == i32::MAX {
            // Out of both leaves and pairs: end all calculations for this level. Never come back
            // to this level or a lower one.
            levels[level].needed = 0;
            levels[level + 1].next_pair_freq = i32::MAX;
            level += 1;
            continue;
        }

        let prev_freq = levels[level].last_freq;
        if levels[level].next_char_freq < levels[level].next_pair_freq {
            // The next item on this row is a leaf node.
            let n = leaf_counts[level][level] + 1;
            levels[level].last_freq = levels[level].next_char_freq;
            // Lower leaf_counts are the same as of the previous node.
            leaf_counts[level][level] = n;
            let e = list[n as usize];
            levels[level].next_char_freq = if e.literal < u16::MAX {
                i32::from(e.freq)
            } else {
                i32::MAX
            };
        } else {
            // The next item on this row is a pair from the previous row. nextPairFreq is not
            // valid until two more values are generated in the level below.
            levels[level].last_freq = levels[level].next_pair_freq;
            // Take the leaf counts from the lower level, except counts[level] remains the same.
            let save = leaf_counts[level][level];
            leaf_counts[level] = leaf_counts[level - 1];
            leaf_counts[level][level] = save;
            levels[level - 1].needed = 2;
        }

        levels[level].needed -= 1;
        if levels[level].needed == 0 {
            // Everything is done for this level: go one level up, and fill in its nextPairFreq
            // with the sum of the two nodes just calculated.
            if levels[level].level == max_bits as i32 {
                break;
            }
            levels[level + 1].next_pair_freq = prev_freq.wrapping_add(levels[level].last_freq);
            level += 1;
        } else {
            // If stolen from below, move down temporarily to replenish it.
            while levels[level - 1].needed > 0 {
                level -= 1;
            }
        }
    }

    let counts = &leaf_counts[max_bits];
    let mut bits = 1;
    for level in (1..=max_bits).rev() {
        // The number of literals requiring at least `bits` bits to encode.
        bit_count[bits] = counts[level] - counts[level - 1];
        bits += 1;
    }
    max_bits
}

/// Assigns the bit counts and the encodings to the leaves, as RFC 1951 3.2.2.
fn assign_encoding_and_size(bit_count: &[i32], list: &mut [LiteralNode], codes: &mut [u32]) {
    let mut code = 0u16;
    let mut end = list.len();
    for (n, &bits) in bit_count.iter().enumerate() {
        code <<= 1;
        if n == 0 || bits == 0 {
            continue;
        }
        // The last `bits` literals of the list are encoded with `n` bits, and get the values
        // code, code + 1, ... in literal order.
        let chunk = &mut list[end - bits as usize..end];
        chunk.sort_unstable_by_key(|a| a.literal);
        for node in chunk.iter() {
            codes[usize::from(node.literal)] = newhcode(reverse_bits(code, n as u8), n as u8);
            code = code.wrapping_add(1);
        }
        end -= bits as usize;
    }
}
