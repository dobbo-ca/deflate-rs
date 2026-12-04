//! The Huffman bit writer: a port of Go `compress/flate` huffman_bit_writer.go (go1.27.4), minus
//! its `writeBlock` (the Go compressor never calls it).
//!
//! It encodes tokens and values to a stream, and reuses a Huffman table for the next block if
//! that is smaller than writing a new one.

use super::code::{
    HuffmanEncoder, LITERAL_COUNT, code64, fixed_literal, fixed_literal_bit_length, fixed_offset,
    fixed_offset_bit_length, hlen,
};
use super::token::{LENGTH_SHIFT, MATCH_OFFSET_ONLY_MASK, OFFSET_MASK, Tokens};
use std::io::{self, Write};

use super::tables::LENGTH_CODES;

/// The largest offset code.
const OFFSET_CODE_COUNT: usize = 30;
/// The code that ends a block.
pub(crate) const END_BLOCK_MARKER: usize = 256;
/// The first length code.
const LENGTH_CODES_START: usize = 257;
const CODEGEN_CODE_COUNT: usize = 19;
const BAD_CODE: u8 = 255;
/// The most tokens for which the fixed size is tried.
const MAX_PREDEFINED_TOKENS: u16 = 250;
/// The bytes after which the buffer is flushed to the writer: a multiple of 6.
const BUFFER_FLUSH_SIZE: usize = 246;
const MAX_STORE_BLOCK_SIZE: usize = 65535;

/// The first length code that has extra bits.
const LENGTH_EXTRA_BITS_MIN_CODE: usize = 8;

/// The number of extra bits of length code i + 257.
pub(crate) static LENGTH_EXTRA_BITS: [u8; 32] = [
    /* 257 */ 0, 0, 0, /* 260 */ 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, /* 270 */ 2, 2, 2, 3,
    3, 3, 3, 4, 4, 4, /* 280 */ 4, 5, 5, 5, 5, 0, 0, 0, 0,
];

/// The length that length code i + 257 indicates.
static LENGTH_BASE: [u8; 32] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 20, 24, 28, 32, 40, 48, 56, 64, 80, 96, 112, 128,
    160, 192, 224, 255, 0, 0, 0,
];

/// The first offset code that has extra bits.
const OFFSET_EXTRA_BITS_MIN_CODE: usize = 4;

/// The number of extra bits of offset code i.
pub(crate) static OFFSET_EXTRA_BITS: [u8; 32] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13, /* extended window */ 14, 14,
];

/// The extra bits and the base of an offset code in one: `base << 8 | extra bits`.
static OFFSET_COMBINED: [u32; 32] = [
    0x0, 0x0, 0x0, 0x0, 0x401, 0x601, 0x802, 0xc02, 0x1003, 0x1803, 0x2004, 0x3004, 0x4005, 0x6005,
    0x8006, 0xc006, 0x10007, 0x18007, 0x20008, 0x30008, 0x40009, 0x60009, 0x8000a, 0xc000a,
    0x10000b, 0x18000b, 0x20000c, 0x30000c, 0x40000d, 0x60000d, 0x0, 0x0,
];

/// The order in which the codegen code sizes are written.
const CODEGEN_ORDER: [u8; CODEGEN_CODE_COUNT] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// The codes of the offset table of the Huffman-only encoding: the only code, 0, has 1 bit.
static HUFF_OFFSET: [u32; OFFSET_CODE_COUNT] = {
    let mut codes = [0; OFFSET_CODE_COUNT];
    codes[0] = 1;
    codes
};

/// The size in bits of `input` as one stored block, and whether it fits in one.
fn stored_size(input: Option<&[u8]>) -> (usize, bool) {
    match input {
        Some(b) if b.len() <= MAX_STORE_BLOCK_SIZE => ((b.len() + 5) * 8, true),
        _ => (0, false),
    }
}

/// Writes `b` unless the writer has failed; the first error stays.
fn emit<W: Write>(writer: &mut W, err: &mut Option<io::ErrorKind>, b: &[u8]) {
    if err.is_none()
        && let Err(e) = writer.write_all(b)
    {
        *err = Some(e.kind());
    }
}

/// Run-length encodes the literal and offset code lengths (RFC 1951 3.2.7) into `codegen`, and
/// counts the codes in `freq`. Codes 0-15 are single byte codes, 16-18 are followed by one more
/// byte; `BAD_CODE` ends it.
fn generate_codegen(
    codegen: &mut [u8; LITERAL_COUNT + OFFSET_CODE_COUNT + 1],
    freq: &mut [u16; CODEGEN_CODE_COUNT],
    num_literals: usize,
    num_offsets: usize,
    lit_codes: &[u32],
    off_codes: &[u32],
) {
    *freq = [0; CODEGEN_CODE_COUNT];
    // The code sizes of both, then a marker. The output is always shorter than the input used so
    // far, so codegen is both the copy and the result.
    for (c, &code) in codegen[..num_literals].iter_mut().zip(lit_codes) {
        *c = hlen(code);
    }
    for (c, &code) in codegen[num_literals..num_literals + num_offsets]
        .iter_mut()
        .zip(off_codes)
    {
        *c = hlen(code);
    }
    codegen[num_literals + num_offsets] = BAD_CODE;

    let mut size = codegen[0];
    let mut count = 1i32;
    let mut out_index = 0;
    let mut in_index = 1;
    while size != BAD_CODE {
        // `count` copies of `size` have been seen without output.
        let next_size = codegen[in_index];
        in_index += 1;
        if next_size == size {
            count += 1;
            continue;
        }
        if size != 0 {
            codegen[out_index] = size;
            out_index += 1;
            freq[usize::from(size)] += 1;
            count -= 1;
            while count >= 3 {
                let n = count.min(6);
                codegen[out_index] = 16;
                out_index += 1;
                codegen[out_index] = (n - 3) as u8;
                out_index += 1;
                freq[16] += 1;
                count -= n;
            }
        } else {
            while count >= 11 {
                let n = count.min(138);
                codegen[out_index] = 18;
                out_index += 1;
                codegen[out_index] = (n - 11) as u8;
                out_index += 1;
                freq[18] += 1;
                count -= n;
            }
            if count >= 3 {
                // count >= 3 && count <= 10
                codegen[out_index] = 17;
                out_index += 1;
                codegen[out_index] = (count - 3) as u8;
                out_index += 1;
                freq[17] += 1;
                count = 0;
            }
        }
        count -= 1;
        while count >= 0 {
            codegen[out_index] = size;
            out_index += 1;
            freq[usize::from(size)] += 1;
            count -= 1;
        }
        size = next_size;
        count = 1;
    }
    codegen[out_index] = BAD_CODE;
}

pub(crate) struct BitWriter<W: Write> {
    pub(crate) writer: W,
    /// The bytes waiting to be written are `bytes[..nbytes]` and then the low `nbits` of `bits`.
    bits: u64,
    nbits: u8,
    nbytes: usize,
    /// A table for only literals has been written; the offsets are invalid.
    wrote_huffman: bool,
    literal_encoding: HuffmanEncoder,
    tmp_lit_encoding: HuffmanEncoder,
    offset_encoding: HuffmanEncoder,
    codegen_encoding: HuffmanEncoder,
    /// The first error of the writer; no more is written after it.
    pub(crate) err: Option<io::ErrorKind>,
    /// If it is more than 0, the Huffman table can be reused, and an end of block is owed.
    prev_header: usize,
    /// The log2 of the penalty reduction for new tables: 1 cuts the penalty in half.
    pub(crate) log_new_table_penalty: u32,
    bytes: [u8; 256 + 8],
    literal_freq: [u16; LENGTH_CODES_START + 32],
    offset_freq: [u16; 32],
    codegen_freq: [u16; CODEGEN_CODE_COUNT],
    /// The codegen has an extra place for the final symbol.
    codegen: [u8; LITERAL_COUNT + OFFSET_CODE_COUNT + 1],
}

impl<W: Write> BitWriter<W> {
    pub(crate) fn new(writer: W) -> Self {
        Self {
            writer,
            bits: 0,
            nbits: 0,
            nbytes: 0,
            wrote_huffman: false,
            literal_encoding: HuffmanEncoder::new(LITERAL_COUNT),
            tmp_lit_encoding: HuffmanEncoder::new(LITERAL_COUNT),
            offset_encoding: HuffmanEncoder::new(OFFSET_CODE_COUNT),
            codegen_encoding: HuffmanEncoder::new(CODEGEN_CODE_COUNT),
            err: None,
            prev_header: 0,
            log_new_table_penalty: 0,
            bytes: [0; 256 + 8],
            literal_freq: [0; LENGTH_CODES_START + 32],
            offset_freq: [0; 32],
            codegen_freq: [0; CODEGEN_CODE_COUNT],
            codegen: [0; LITERAL_COUNT + OFFSET_CODE_COUNT + 1],
        }
    }

    /// Writes the end of block that is owed, if any.
    fn write_owed_eob(&mut self) {
        if self.prev_header > 0 {
            self.write_code(self.literal_encoding.codes[END_BLOCK_MARKER]);
            self.prev_header = 0;
        }
    }

    /// Whether the current tables can encode the tokens.
    fn can_reuse(&self, t: &Tokens) -> bool {
        let covers = |hist: &[u16], codes: &[u32]| {
            hist.iter()
                .zip(codes)
                .all(|(&v, &code)| v == 0 || code != 0)
        };
        covers(
            &t.off_hist[..OFFSET_CODE_COUNT],
            &self.offset_encoding.codes,
        ) && covers(
            &t.extra_hist[..LITERAL_COUNT - 256],
            &self.literal_encoding.codes[256..LITERAL_COUNT],
        ) && covers(&t.lit_hist, &self.literal_encoding.codes[..256])
    }

    /// Writes the pending bits and an owed end of block, and byte-aligns the output.
    pub(crate) fn flush(&mut self) {
        if self.err.is_some() {
            self.nbits = 0;
            return;
        }
        self.write_owed_eob();
        let mut n = self.nbytes;
        while self.nbits != 0 {
            self.bytes[n] = self.bits as u8;
            self.bits >>= 8;
            // Avoid underflow.
            self.nbits = self.nbits.saturating_sub(8);
            n += 1;
        }
        self.bits = 0;
        if n > 0 {
            emit(&mut self.writer, &mut self.err, &self.bytes[..n]);
        }
        self.nbytes = 0;
    }

    /// Writes the low `nb` bits of `b`.
    fn write_bits(&mut self, b: i32, nb: u8) {
        self.bits |= (b as u64) << (self.nbits & 63);
        self.nbits += nb;
        if self.nbits >= 48 {
            self.flush_bits();
        }
    }

    /// Writes `bytes` to the stream, which must be at a byte boundary.
    fn write_bytes(&mut self, bytes: &[u8]) {
        if self.err.is_some() {
            return;
        }
        let mut n = self.nbytes;
        while self.nbits != 0 {
            self.bytes[n] = self.bits as u8;
            self.bits >>= 8;
            self.nbits -= 8;
            n += 1;
        }
        if n != 0 {
            emit(&mut self.writer, &mut self.err, &self.bytes[..n]);
        }
        self.nbytes = 0;
        emit(&mut self.writer, &mut self.err, bytes);
    }

    fn write_code(&mut self, c: u32) {
        self.bits |= code64(c) << (self.nbits & 63);
        self.nbits += hlen(c);
        if self.nbits >= 48 {
            self.flush_bits();
        }
    }

    /// Moves 48 accumulated bits to the byte buffer.
    fn flush_bits(&mut self) {
        let bits = self.bits;
        self.bits >>= 48;
        self.nbits -= 48;
        let n = self.nbytes;
        self.bytes[n..n + 8].copy_from_slice(&bits.to_le_bytes());
        let n = n + 6;
        if n >= BUFFER_FLUSH_SIZE {
            emit(&mut self.writer, &mut self.err, &self.bytes[..n]);
            self.nbytes = 0;
        } else {
            self.nbytes = n;
        }
    }

    /// The size in bits of the header with the current encodings, and the number of codegens.
    fn header_size(&self) -> (usize, usize) {
        let mut num_codegens = self.codegen_freq.len();
        while num_codegens > 4
            && self.codegen_freq[usize::from(CODEGEN_ORDER[num_codegens - 1])] == 0
        {
            num_codegens -= 1;
        }
        (
            3 + 5
                + 5
                + 4
                + (3 * num_codegens)
                + self.codegen_encoding.bit_length(&self.codegen_freq)
                + usize::from(self.codegen_freq[16]) * 2
                + usize::from(self.codegen_freq[17]) * 3
                + usize::from(self.codegen_freq[18]) * 7,
            num_codegens,
        )
    }

    /// The size of the data in bits with the current tables.
    fn dynamic_reuse_size(&self) -> usize {
        self.literal_encoding.bit_length(&self.literal_freq)
            + self.offset_encoding.bit_length(&self.offset_freq)
    }

    /// The size of a dynamic block in bits, and its number of codegens.
    fn dynamic_size(&self, extra_bits: usize) -> (usize, usize) {
        let (header, num_codegens) = self.header_size();
        (
            header + self.dynamic_reuse_size() + extra_bits,
            num_codegens,
        )
    }

    /// The number of bits that the matches write as extra bits.
    fn extra_bit_size(&self) -> usize {
        let mut total = 0;
        for (i, &n) in self.literal_freq[LENGTH_CODES_START..LITERAL_COUNT]
            .iter()
            .enumerate()
        {
            total += usize::from(n) * usize::from(LENGTH_EXTRA_BITS[i & 31]);
        }
        for (i, &n) in self.offset_freq[..OFFSET_CODE_COUNT].iter().enumerate() {
            total += usize::from(n) * usize::from(OFFSET_EXTRA_BITS[i & 31]);
        }
        total
    }

    /// The size of a fixed block in bits.
    fn fixed_size(&self, extra_bits: usize) -> usize {
        3 + fixed_literal_bit_length(&self.literal_freq)
            + fixed_offset_bit_length(&self.offset_freq)
            + extra_bits
    }

    /// Writes the header of a dynamic Huffman block.
    fn write_dynamic_header(
        &mut self,
        num_literals: usize,
        num_offsets: usize,
        num_codegens: usize,
        is_eof: bool,
    ) {
        if self.err.is_some() {
            return;
        }
        self.write_bits(if is_eof { 5 } else { 4 }, 3);
        self.write_bits(num_literals as i32 - 257, 5);
        self.write_bits(num_offsets as i32 - 1, 5);
        self.write_bits(num_codegens as i32 - 4, 4);

        for &o in &CODEGEN_ORDER[..num_codegens] {
            let value = hlen(self.codegen_encoding.codes[usize::from(o)]);
            self.write_bits(i32::from(value), 3);
        }

        let mut i = 0;
        loop {
            let code_word = self.codegen[i];
            i += 1;
            if code_word == BAD_CODE {
                break;
            }
            self.write_code(self.codegen_encoding.codes[usize::from(code_word)]);
            match code_word {
                16 => {
                    self.write_bits(i32::from(self.codegen[i]), 2);
                    i += 1;
                }
                17 => {
                    self.write_bits(i32::from(self.codegen[i]), 3);
                    i += 1;
                }
                18 => {
                    self.write_bits(i32::from(self.codegen[i]), 7);
                    i += 1;
                }
                _ => {}
            }
        }
    }

    /// Writes a stored header. A stored block that is only the end of the stream is replaced with
    /// an empty fixed block.
    pub(crate) fn write_stored_header(&mut self, length: usize, is_eof: bool) {
        if self.err.is_some() {
            return;
        }
        self.write_owed_eob();
        // To write the end, use a fixed block: 10 bits instead of 5 bytes.
        if length == 0 && is_eof {
            self.write_fixed_header(is_eof);
            // The end of block: 7 bits, value 0.
            self.write_bits(0, 7);
            self.flush();
            return;
        }
        self.write_bits(i32::from(is_eof), 3);
        self.flush();
        self.write_bits(length as i32, 16);
        self.write_bits(i32::from(!(length as u16)), 16);
    }

    /// A stored block of all of `input`.
    pub(crate) fn write_stored_block(&mut self, input: &[u8], is_eof: bool) {
        self.write_stored_header(input.len(), is_eof);
        self.write_bytes(input);
    }

    /// Writes the header of a fixed Huffman block.
    fn write_fixed_header(&mut self, is_eof: bool) {
        if self.err.is_some() {
            return;
        }
        self.write_owed_eob();
        self.write_bits(if is_eof { 3 } else { 2 }, 3);
    }

    /// Writes a block of tokens with a dynamic table, a fixed one, or the tokens' own input as a
    /// stored block, whichever is smallest; the previous dynamic table is reused if that is
    /// smaller. `sync` ends the block with its end of block marker.
    pub(crate) fn write_block_dynamic(
        &mut self,
        tokens: &mut Tokens,
        eof: bool,
        input: Option<&[u8]>,
        sync: bool,
    ) {
        if self.err.is_some() {
            return;
        }
        let sync = sync || eof;
        if sync {
            tokens.add_eob();
        } else {
            // Ensure the end of block can always be written.
            tokens.extra_hist[0] = 1;
        }

        // A pure Huffman table cannot be reused, and the stream must end.
        if (self.wrote_huffman || eof) && self.prev_header > 0 {
            self.write_owed_eob();
            self.wrote_huffman = false;
        }
        if self.prev_header > 0 && !self.can_reuse(tokens) {
            self.write_owed_eob();
        }

        let (num_literals, num_offsets) = self.index_tokens(tokens);
        let (ssize, storable) = stored_size(input);
        let stored = input.unwrap_or_default();
        let mut extra_bits = 0;
        if storable || self.prev_header > 0 {
            extra_bits = self.extra_bit_size();
        }

        // Whether to reuse the previous table.
        if self.prev_header > 0 {
            // The size of a new table: the previous header size is the best estimate, and the
            // estimate is of an optimal table, so add a penalty to reuse a bit more.
            let mut new_size = self.prev_header + tokens.estimated_bits();
            new_size += usize::from(hlen(self.literal_encoding.codes[END_BLOCK_MARKER]))
                + (new_size >> self.log_new_table_penalty);
            let reuse_size = self.dynamic_reuse_size() + extra_bits;

            let size = if new_size < reuse_size {
                // Write the end of block that is owed.
                self.write_code(self.literal_encoding.codes[END_BLOCK_MARKER]);
                self.prev_header = 0;
                new_size
            } else {
                reuse_size
            };

            // Small blocks can be more efficient with fixed encoding.
            if tokens.n < MAX_PREDEFINED_TOKENS && self.fixed_size(extra_bits) + 7 < size {
                if storable && ssize <= size {
                    self.write_stored_block(stored, eof);
                    return;
                }
                self.write_fixed_block(tokens, eof, sync);
                return;
            }

            if storable && ssize <= size {
                self.write_stored_block(stored, eof);
                return;
            }
        }

        // A new block and table.
        if self.prev_header == 0 {
            self.literal_freq[END_BLOCK_MARKER] = 1;
            self.generate();
            // The codegen and its frequencies say how to encode the two encodings.
            generate_codegen(
                &mut self.codegen,
                &mut self.codegen_freq,
                num_literals,
                num_offsets,
                &self.literal_encoding.codes,
                &self.offset_encoding.codes,
            );
            self.codegen_encoding.generate(&self.codegen_freq, 7);
            let (size, num_codegens) = self.dynamic_size(extra_bits);

            // A fixed block or a stored one, if the table is not a reasonable gain.
            if tokens.n < MAX_PREDEFINED_TOKENS {
                let pre_size = self.fixed_size(extra_bits);
                if pre_size <= size {
                    if storable && ssize <= pre_size {
                        self.write_stored_block(stored, eof);
                        return;
                    }
                    self.write_fixed_block(tokens, eof, sync);
                    return;
                }
            }

            if storable && ssize <= size {
                self.write_stored_block(stored, eof);
                return;
            }

            self.write_dynamic_header(num_literals, num_offsets, num_codegens, eof);
            if !sync {
                self.prev_header = self.header_size().0;
            }
            self.wrote_huffman = false;
        }

        if sync {
            self.prev_header = 0;
        }
        self.write_tokens_dynamic(tokens.slice());
    }

    /// The tokens as a fixed block.
    fn write_fixed_block(&mut self, tokens: &mut Tokens, eof: bool, sync: bool) {
        self.write_fixed_header(eof);
        if !sync {
            tokens.add_eob();
        }
        self.write_tokens(tokens.slice(), fixed_literal(), fixed_offset());
    }

    /// Sets the frequencies of the literals and offsets from the histograms of `t`, and returns
    /// the number of literal and offset symbols.
    fn index_tokens(&mut self, t: &Tokens) -> (usize, usize) {
        self.literal_freq[..256].copy_from_slice(&t.lit_hist);
        self.literal_freq[256..288].copy_from_slice(&t.extra_hist);
        self.offset_freq = t.off_hist;

        if t.n == 0 {
            return (0, 0);
        }
        let mut num_literals = self.literal_freq.len();
        while self.literal_freq[num_literals - 1] == 0 {
            num_literals -= 1;
        }
        let mut num_offsets = self.offset_freq.len();
        while num_offsets > 0 && self.offset_freq[num_offsets - 1] == 0 {
            num_offsets -= 1;
        }
        if num_offsets == 0 {
            // Not one match. With a dynamic encoding, count at least one offset, so that the
            // offset tree can be encoded.
            self.offset_freq[0] = 1;
            num_offsets = 1;
        }
        (num_literals, num_offsets)
    }

    /// Generates the literal and offset encodings from their frequencies.
    fn generate(&mut self) {
        self.literal_encoding
            .generate(&self.literal_freq[..LITERAL_COUNT], 15);
        self.offset_encoding
            .generate(&self.offset_freq[..OFFSET_CODE_COUNT], 15);
    }

    /// Writes the tokens with the encodings of the writer.
    fn write_tokens_dynamic(&mut self, tokens: &[u32]) {
        let lit = std::mem::take(&mut self.literal_encoding.codes);
        let off = std::mem::take(&mut self.offset_encoding.codes);
        self.write_tokens(tokens, &lit, &off);
        self.literal_encoding.codes = lit;
        self.offset_encoding.codes = off;
    }

    /// Writes the tokens with the given literal and offset codes. If the last token is the end of
    /// block, it is written last.
    fn write_tokens(&mut self, tokens: &[u32], lit_codes: &[u32], off_codes: &[u32]) {
        if self.err.is_some() {
            return;
        }
        let Some((&last, rest)) = tokens.split_last() else {
            return;
        };
        let (tokens, defer_eob) = if last == END_BLOCK_MARKER as u32 {
            (rest, true)
        } else {
            (tokens, false)
        };

        for &t in tokens {
            if t < 256 {
                self.write_code(lit_codes[t as usize]);
                continue;
            }

            // The length.
            let length = (t >> LENGTH_SHIFT) as u8;
            let len_code = usize::from(LENGTH_CODES[usize::from(length)] & 31);
            self.write_code(lit_codes[LENGTH_CODES_START + len_code]);
            if len_code >= LENGTH_EXTRA_BITS_MIN_CODE {
                let extra_length = i32::from(length.wrapping_sub(LENGTH_BASE[len_code]));
                self.write_bits(extra_length, LENGTH_EXTRA_BITS[len_code]);
            }

            // The offset.
            let offset = t & OFFSET_MASK;
            let off_code = ((offset >> 16) & 31) as usize;
            self.write_code(off_codes[off_code]);
            if off_code >= OFFSET_EXTRA_BITS_MIN_CODE {
                let comb = OFFSET_COMBINED[off_code];
                let extra = offset.wrapping_sub(comb >> 8) & MATCH_OFFSET_ONLY_MASK;
                self.write_bits(extra as i32, comb as u8);
            }
        }

        if defer_eob {
            self.write_code(lit_codes[END_BLOCK_MARKER]);
        }
    }

    /// Encodes a block of bytes as Huffman-encoded literals, or as a stored block if that gains
    /// very little.
    pub(crate) fn write_block_huff(&mut self, eof: bool, input: &[u8], sync: bool) {
        if self.err.is_some() {
            return;
        }

        // Clear the histogram.
        self.literal_freq.fill(0);
        if !self.wrote_huffman {
            self.offset_freq.fill(0);
        }

        const NUM_LITERALS: usize = END_BLOCK_MARKER + 1;
        const NUM_OFFSETS: usize = 1;
        // The size of the header, as 70 bytes; see https://stackoverflow.com/a/25454430.
        const GUESS_HEADER_SIZE_BITS: usize = 70 * 8;

        for &b in input {
            let h = &mut self.literal_freq[usize::from(b)];
            *h = h.wrapping_add(1);
        }
        let (ssize, storable) = stored_size(Some(input));
        if storable && input.len() > 1024 {
            // A quick check for incompressible content: whether all frequencies are close to the
            // average. If so, store the data. This is typically only random data; most other
            // data exits after a few iterations.
            let mut abs = 0f64;
            let avg = input.len() as f64 / 256.0;
            let max = (input.len() * 2) as f64;
            for &v in &self.literal_freq[..256] {
                let diff = f64::from(v) - avg;
                abs += diff * diff;
                if abs >= max {
                    break;
                }
            }
            if abs < max {
                // No chance to compress this.
                self.write_stored_block(input, eof);
                return;
            }
        }
        self.literal_freq[END_BLOCK_MARKER] = 1;
        self.tmp_lit_encoding
            .generate(&self.literal_freq[..NUM_LITERALS], 15);
        let mut est_bits = self
            .tmp_lit_encoding
            .can_encode_len(&self.literal_freq[..NUM_LITERALS]);
        if est_bits < i32::MAX as usize {
            est_bits += self.prev_header;
            if self.prev_header == 0 {
                est_bits += GUESS_HEADER_SIZE_BITS;
            }
            est_bits += est_bits >> self.log_new_table_penalty;
        }

        // Store the bytes, if there is no reasonable improvement.
        if storable && ssize <= est_bits {
            self.write_stored_block(input, eof);
            return;
        }

        if self.prev_header > 0 {
            let reuse_size = self
                .literal_encoding
                .can_encode_len(&self.literal_freq[..256]);
            if est_bits < reuse_size {
                // The end of block that is owed.
                self.write_owed_eob();
            }
        }

        if self.prev_header == 0 {
            // Use the temporary encoding, so swap.
            std::mem::swap(&mut self.literal_encoding, &mut self.tmp_lit_encoding);
            generate_codegen(
                &mut self.codegen,
                &mut self.codegen_freq,
                NUM_LITERALS,
                NUM_OFFSETS,
                &self.literal_encoding.codes,
                &HUFF_OFFSET,
            );
            self.codegen_encoding.generate(&self.codegen_freq, 7);
            let (_, num_codegens) = self.header_size();

            self.write_dynamic_header(NUM_LITERALS, NUM_OFFSETS, num_codegens, eof);
            self.wrote_huffman = true;
            self.prev_header = self.header_size().0;
        }

        for &t in input {
            self.write_code(self.literal_encoding.codes[usize::from(t)]);
        }

        if eof || sync {
            self.write_code(self.literal_encoding.codes[END_BLOCK_MARKER]);
            self.prev_header = 0;
            self.wrote_huffman = false;
        }
    }
}
