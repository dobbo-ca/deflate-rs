//! The DEFLATE encoder: a port of Go `compress/flate` deflate.go (go1.27.4) and its helpers in
//! this directory. For the same input and level the output bytes equal Go's.
//!
//! Levels 1 to 6 use the encoders of `levels.rs`, 7 to 9 the lazy matcher with hash chains of
//! `deflate_lazy`, 0 stores, and -2 (Huffman only) skips the match search. A stream is a series of
//! blocks, each written as a dynamic, fixed or stored block, whichever is smallest.

mod bits;
mod code;
mod levels;
mod tables;
mod token;

use crate::Error;
use bits::BitWriter;
use code::HuffmanEncoder;
use levels::{FastEnc, PRIME4_BYTES, match_len, new_fast_enc};
use std::io::{self, Write};
use token::Tokens;

/// The level that stores: only the DEFLATE framing is added.
pub const NO_COMPRESSION: i32 = 0;
/// The fastest level.
pub const BEST_SPEED: i32 = 1;
/// The smallest output.
pub const BEST_COMPRESSION: i32 = 9;
/// Level 6.
pub const DEFAULT_COMPRESSION: i32 = -1;
/// No match search, only Huffman coding: for data that an LZ coder has compressed already.
pub const HUFFMAN_ONLY: i32 = -2;

const WINDOW_SIZE: i32 = 1 << 15;
const WINDOW_MASK: i32 = WINDOW_SIZE - 1;
/// The smallest match that the compressor looks for.
const MIN_MATCH_LENGTH: i32 = 4;
/// The longest match.
const MAX_MATCH_LENGTH: i32 = 258;
/// The shortest offset that makes any sense.
const MIN_OFFSET_SIZE: i32 = 1;
/// The most tokens of a block of levels 7 to 9.
const MAX_FLATE_BLOCK_TOKENS: u16 = 1 << 15;
const MAX_STORE_BLOCK_SIZE: i32 = 65535;
const HASH_BITS: u32 = 17;
const HASH_SIZE: usize = 1 << HASH_BITS;
const HASH_MASK: u32 = (1 << HASH_BITS) - 1;
const MAX_HASH_OFFSET: i32 = 1 << 28;

/// The state of levels 7 to 9.
struct AdvancedState {
    length: i32,
    offset: i32,
    max_insert_index: i32,
    chain_head: i32,
    hash_offset: i32,
    /// The consecutive literals; it wraps, to reset after 64 KiB.
    literal_counter: u16,
    /// The unprocessed data is `window[index..window_end]`.
    index: i32,
    hash_match: [u32; (MAX_MATCH_LENGTH + MIN_MATCH_LENGTH) as usize],
    /// `hash_head[hash]` is the largest input index with the hash; if it is within the window,
    /// `hash_prev[hash_head[hash] & WINDOW_MASK]` is the previous index with the same hash.
    hash_head: Vec<i32>,
    hash_prev: Vec<i32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Store,
    Huff,
    Fast,
    Lazy,
}

struct Compressor<W: Write> {
    // The parameters of levels 7 to 9.
    lazy: i32,
    nice: i32,
    chain: i32,

    /// The literal Huffman encoder to estimate the cost of a literal.
    h: Option<HuffmanEncoder>,
    /// The writer of blocks.
    w: BitWriter<W>,

    mode: Mode,
    /// The window; its size depends on the level.
    window: Vec<u8>,
    /// The bytes of the window that are filled.
    window_end: i32,
    /// The window index where the tokens start.
    block_start: i32,
    err: Option<io::ErrorKind>,

    /// The tokens of a block.
    tokens: Tokens,
    /// The encoder of levels 1 to 6.
    fast: Option<Box<dyn FastEnc>>,
    st: AdvancedState,

    /// A flush is requested.
    sync: bool,
    /// Whether `window[index - 1]` still has to be processed.
    byte_available: bool,
}

/// A hash of the first 4 bytes of `b`.
fn hash4(b: &[u8]) -> usize {
    hash4u(u32::from_le_bytes([b[0], b[1], b[2], b[3]])) as usize
}

fn hash4u(u: u32) -> u32 {
    u.wrapping_mul(PRIME4_BYTES) >> (32 - HASH_BITS)
}

/// Sets `dst[i]` to the hash of `b[i..i + 4]` for all i <= len(b) - 4.
fn bulk_hash4(b: &[u8], dst: &mut [u32]) {
    if b.len() < 4 {
        return;
    }
    let mut hb = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    dst[0] = hash4u(hb);
    for (d, &byte) in dst[1..b.len() - 3].iter_mut().zip(&b[4..]) {
        hb = (hb >> 8) | (u32::from(byte) << 24);
        *d = hash4u(hb);
    }
}

impl<W: Write> Compressor<W> {
    fn new(w: W, level: i32) -> Result<Self, Error> {
        let mut d = Self {
            lazy: 0,
            nice: 0,
            chain: 0,
            h: None,
            w: BitWriter::new(w),
            mode: Mode::Store,
            window: Vec::new(),
            window_end: 0,
            block_start: 0,
            err: None,
            tokens: Tokens::new(),
            fast: None,
            st: AdvancedState {
                length: 0,
                offset: 0,
                max_insert_index: 0,
                chain_head: 0,
                hash_offset: 0,
                literal_counter: 0,
                index: 0,
                hash_match: [0; (MAX_MATCH_LENGTH + MIN_MATCH_LENGTH) as usize],
                hash_head: Vec::new(),
                hash_prev: Vec::new(),
            },
            sync: false,
            byte_available: false,
        };
        match level {
            NO_COMPRESSION => {
                d.window = vec![0; MAX_STORE_BLOCK_SIZE as usize];
                d.mode = Mode::Store;
            }
            HUFFMAN_ONLY => {
                d.w.log_new_table_penalty = 10;
                d.window = vec![0; 32 << 10];
                d.mode = Mode::Huff;
            }
            DEFAULT_COMPRESSION | 1..=6 => {
                d.w.log_new_table_penalty = 7;
                d.fast = Some(new_fast_enc(if level == DEFAULT_COMPRESSION {
                    6
                } else {
                    level
                }));
                d.window = vec![0; MAX_STORE_BLOCK_SIZE as usize];
                d.mode = Mode::Fast;
            }
            7..=9 => {
                d.w.log_new_table_penalty = 8;
                // Levels 7 to 9 use increasingly more lazy matching and increasingly stringent
                // conditions for "good enough".
                (d.lazy, d.nice, d.chain) = match level {
                    7 => (12, 16, 24),
                    8 => (30, 40, 64),
                    _ => (258, 258, 1024),
                };
                d.st.hash_head = vec![0; HASH_SIZE];
                d.st.hash_prev = vec![0; WINDOW_SIZE as usize];
                d.window = vec![0; 2 * WINDOW_SIZE as usize];
                d.byte_available = false;
                d.st.index = 0;
                d.st.hash_offset = 1;
                d.st.length = MIN_MATCH_LENGTH - 1;
                d.st.offset = 0;
                d.st.chain_head = -1;
                d.mode = Mode::Lazy;
            }
            _ => return Err(Error::InvalidLevel),
        }
        Ok(d)
    }

    /// Copies `b` to the window of levels 7 to 9; returns the bytes copied.
    fn fill_deflate(&mut self, b: &[u8]) -> usize {
        if self.st.index >= 2 * WINDOW_SIZE - (MIN_MATCH_LENGTH + MAX_MATCH_LENGTH) {
            // Shift the window by WINDOW_SIZE.
            self.window
                .copy_within(WINDOW_SIZE as usize..2 * WINDOW_SIZE as usize, 0);
            self.st.index -= WINDOW_SIZE;
            self.window_end -= WINDOW_SIZE;
            if self.block_start >= WINDOW_SIZE {
                self.block_start -= WINDOW_SIZE;
            } else {
                self.block_start = i32::MAX;
            }
            self.st.hash_offset += WINDOW_SIZE;
            if self.st.hash_offset > MAX_HASH_OFFSET {
                let delta = self.st.hash_offset - 1;
                self.st.hash_offset -= delta;
                self.st.chain_head -= delta;
                for v in self
                    .st
                    .hash_prev
                    .iter_mut()
                    .chain(self.st.hash_head.iter_mut())
                {
                    *v = (*v - delta).max(0);
                }
            }
        }
        self.fill_block(b)
    }

    /// Copies `b` to the window, as far as it fits; returns the bytes copied.
    fn fill_block(&mut self, b: &[u8]) -> usize {
        let at = self.window_end as usize;
        let n = b.len().min(self.window.len() - at);
        self.window[at..at + n].copy_from_slice(&b[..n]);
        self.window_end += n as i32;
        n
    }

    /// Writes the tokens as a block, which starts at `block_start` of the window and ends at
    /// `index`.
    fn write_block(&mut self, index: i32, eof: bool) {
        if index > 0 || eof {
            let window = if self.block_start <= index {
                Some(&self.window[self.block_start as usize..index as usize])
            } else {
                None
            };
            self.block_start = index;
            self.w
                .write_block_dynamic(&mut self.tokens, eof, window, self.sync);
            self.err = self.w.err;
        } else {
            self.err = None;
        }
    }

    /// Writes the tokens as a block if they are full; returns whether the writer has failed.
    fn flush_full_block(&mut self) -> bool {
        if self.tokens.n == MAX_FLATE_BLOCK_TOKENS {
            self.write_block(self.st.index, false);
            if self.err.is_some() {
                return true;
            }
            self.tokens.reset();
        }
        false
    }

    /// Inserts `index` in the hash chains, if there are 4 bytes from it.
    fn insert_at_index(&mut self) {
        if self.st.index < self.st.max_insert_index {
            let h = hash4(&self.window[self.st.index as usize..]);
            let ch = self.st.hash_head[h];
            self.st.chain_head = ch;
            self.st.hash_prev[(self.st.index & WINDOW_MASK) as usize] = ch;
            self.st.hash_head[h] = self.st.index + self.st.hash_offset;
        }
    }

    /// Finds the longest match at `pos` in the hash chain from `prev_head`, searching at most
    /// `chain` entries: its length, its offset, and whether there is one.
    fn find_match(&self, pos: i32, prev_head: i32, lookahead: i32) -> (i32, i32, bool) {
        let min_match_look = lookahead.min(MAX_MATCH_LENGTH);

        let win = &self.window[..(pos + min_match_look) as usize];

        // Quit when a match is at least nice long.
        let nice = self.nice.min(win.len() as i32 - pos);

        let mut tries = self.chain;
        let mut length = MIN_MATCH_LENGTH - 1;

        let mut w_end = win[(pos + length) as usize];
        let w_pos = &win[pos as usize..];
        let min_index = (pos - WINDOW_SIZE).max(0);
        let mut offset = 0;
        let mut ok = false;

        // The minimum gain to accept a match.
        let mut c_gain = 4i64;

        // Some like it higher (CSV), some like it lower (JSON). A match is 4 bytes at an
        // additional cost; matches must be better than this.
        const BASE_COST: i64 = 3;

        let mut i = prev_head;
        while tries > 0 {
            if w_end == win[(i + length) as usize] {
                let n = match_len(&win[i as usize..(i + min_match_look) as usize], w_pos) as i32;
                if n > length {
                    let mut accept = true;
                    if self.chain >= 100 {
                        // The gain estimates the gain of the new match over literals.
                        let raw = self
                            .h
                            .as_ref()
                            .map_or(0, |h| h.bit_length_raw(&w_pos[..n as usize]));
                        let new_gain = raw as i64
                            - i64::from(
                                bits::OFFSET_EXTRA_BITS
                                    [token::offset_code((pos - i) as u32) as usize],
                            )
                            - BASE_COST
                            - i64::from(
                                bits::LENGTH_EXTRA_BITS
                                    [usize::from(tables::LENGTH_CODES[((n - 3) & 255) as usize])],
                            );
                        if new_gain <= c_gain {
                            accept = false;
                        } else {
                            c_gain = new_gain;
                        }
                    }
                    if accept {
                        length = n;
                        offset = pos - i;
                        ok = true;
                        if n >= nice {
                            // The match is good enough: don't try to find a better one.
                            break;
                        }
                        w_end = win[(pos + n) as usize];
                    }
                }
            }
            if i <= min_index {
                // hash_prev[i & WINDOW_MASK] has already been overwritten: stop.
                break;
            }
            i = self.st.hash_prev[(i & WINDOW_MASK) as usize] - self.st.hash_offset;
            if i < min_index {
                break;
            }
            tries -= 1;
        }
        (length, offset, ok)
    }

    /// Checks whether a better match exists at the end of the previous match, and if so, emits
    /// the skipped literals and adjusts the match. Returns the length and offset of the match.
    fn try_better_match_at_end(
        &mut self,
        mut prev_length: i32,
        mut prev_offset: i32,
        lookahead: i32,
    ) -> (i32, i32) {
        // Start checking at CHECK_OFF from the current match position. This allows up to two
        // more literals, which a higher quality match can compensate. If the match looks better,
        // extend backwards.
        const CHECK_OFF: i32 = 2;

        if prev_length >= MAX_MATCH_LENGTH - CHECK_OFF {
            return (prev_length, prev_offset);
        }
        let prev_index = self.st.index - 1;
        if prev_index + prev_length >= self.st.max_insert_index {
            return (prev_length, prev_offset);
        }

        let end = lookahead.min(MAX_MATCH_LENGTH + CHECK_OFF) + prev_index;
        let min_index = (self.st.index - WINDOW_SIZE).max(0);

        let h = hash4(&self.window[(prev_index + prev_length) as usize..]);
        let ch2 = self.st.hash_head[h] - self.st.hash_offset - prev_length;
        if prev_index - ch2 == prev_offset || ch2 <= min_index + CHECK_OFF {
            return (prev_length, prev_offset);
        }

        let length = match_len(
            &self.window[(prev_index + CHECK_OFF) as usize..end as usize],
            &self.window[(ch2 + CHECK_OFF) as usize..],
        ) as i32;
        if length <= prev_length {
            return (prev_length, prev_offset);
        }

        prev_length = length;
        prev_offset = prev_index - ch2;

        let mut i = CHECK_OFF - 1;
        while i >= 0 {
            if prev_length >= MAX_MATCH_LENGTH
                || self.window[(prev_index + i) as usize] != self.window[(ch2 + i) as usize]
            {
                for j in 0..=i {
                    self.tokens
                        .add_literal(self.window[(prev_index + j) as usize]);
                    if self.flush_full_block() {
                        return (prev_length, prev_offset);
                    }
                    self.st.index += 1;
                    self.insert_at_index();
                }
                break;
            }
            prev_length += 1;
            i -= 1;
        }
        (prev_length, prev_offset)
    }

    /// Emits extra literal bytes during long runs of incompressible data, skipping ahead to
    /// avoid futile match searches. Returns false on a write error.
    fn skip_literals(&mut self) -> bool {
        let n = i32::from(self.st.literal_counter) - self.chain;
        if n <= 0 {
            return true;
        }
        let n = 1 + (n >> 6);
        for _ in 0..n {
            if self.st.index >= self.window_end - 1 {
                break;
            }
            self.tokens
                .add_literal(self.window[(self.st.index - 1) as usize]);
            if self.flush_full_block() {
                return false;
            }
            self.insert_at_index();
            self.st.index += 1;
        }
        self.tokens
            .add_literal(self.window[(self.st.index - 1) as usize]);
        self.byte_available = false;
        !self.flush_full_block()
    }

    /// Encodes the current window of levels 7 to 9 with lazy matching: a match is deferred to
    /// see if the next position yields a better one. More than 2 matches are potentially
    /// checked until a good or nice one is found.
    fn deflate_lazy(&mut self) {
        if self.window_end - self.st.index < MIN_MATCH_LENGTH + MAX_MATCH_LENGTH && !self.sync {
            return;
        }
        if self.window_end != self.st.index && self.chain > 100 {
            // The literal Huffman coder estimates the cost of a literal.
            let mut tmp = [0u16; 256];
            let to_index = &self.window[self.st.index as usize..self.window_end as usize];
            let to_index = &to_index[..to_index.len().min(usize::from(MAX_FLATE_BLOCK_TOKENS))];
            for &v in to_index {
                tmp[usize::from(v)] += 1;
            }
            self.h
                .get_or_insert_with(|| HuffmanEncoder::new(256))
                .generate(&tmp, 15);
        }

        self.st.max_insert_index = self.window_end - (MIN_MATCH_LENGTH - 1);

        loop {
            let lookahead = self.window_end - self.st.index;
            if lookahead < MIN_MATCH_LENGTH + MAX_MATCH_LENGTH {
                if !self.sync {
                    return;
                }
                if lookahead == 0 {
                    // Flush the current output block, if any.
                    if self.byte_available {
                        // One pending token still needs to be flushed.
                        self.tokens
                            .add_literal(self.window[(self.st.index - 1) as usize]);
                        self.byte_available = false;
                    }
                    if self.tokens.n > 0 {
                        self.write_block(self.st.index, false);
                        if self.err.is_some() {
                            return;
                        }
                        self.tokens.reset();
                    }
                    return;
                }
            }
            self.insert_at_index();
            let mut prev_length = self.st.length;
            let mut prev_offset = self.st.offset;
            self.st.length = MIN_MATCH_LENGTH - 1;
            self.st.offset = 0;
            let min_index = (self.st.index - WINDOW_SIZE).max(0);

            if self.st.chain_head - self.st.hash_offset >= min_index
                && lookahead > prev_length
                && prev_length < self.lazy
            {
                let (length, offset, ok) = self.find_match(
                    self.st.index,
                    self.st.chain_head - self.st.hash_offset,
                    lookahead,
                );
                if ok {
                    self.st.length = length;
                    self.st.offset = offset;
                }
            }

            if prev_length >= MIN_MATCH_LENGTH && self.st.length <= prev_length {
                (prev_length, prev_offset) =
                    self.try_better_match_at_end(prev_length, prev_offset, lookahead);
                if self.err.is_some() {
                    return;
                }

                // There was a match at the previous step, and the current match is not better:
                // output the previous match.
                self.tokens.add_match(
                    (prev_length - 3) as u32,
                    (prev_offset - MIN_OFFSET_SIZE) as u32,
                );

                // Insert in the hash table all strings up to the end of the match. index and
                // index-1 are already inserted. If there is not enough lookahead, the last two
                // strings are not inserted.
                let new_index = self.st.index + prev_length - 1;
                let end = new_index.min(self.st.max_insert_index) + (MIN_MATCH_LENGTH - 1);
                let start_index = (self.st.index + 1).min(self.st.max_insert_index);
                let tocheck = &self.window[start_index as usize..end as usize];
                let dst_size = tocheck.len() as i32 - MIN_MATCH_LENGTH + 1;
                if dst_size > 0 {
                    let dst = &mut self.st.hash_match[..dst_size as usize];
                    bulk_hash4(tocheck, dst);
                    for (i, &val) in dst.iter().enumerate() {
                        let di = i as i32 + start_index;
                        let new_h = (val & HASH_MASK) as usize;
                        self.st.hash_prev[(di & WINDOW_MASK) as usize] = self.st.hash_head[new_h];
                        self.st.hash_head[new_h] = di + self.st.hash_offset;
                    }
                }

                self.st.index = new_index;
                self.byte_available = false;
                self.st.length = MIN_MATCH_LENGTH - 1;
                if self.flush_full_block() {
                    return;
                }
                self.st.literal_counter = 0;
                continue;
            }
            if self.st.length >= MIN_MATCH_LENGTH {
                self.st.literal_counter = 0;
            }
            if self.byte_available {
                self.st.literal_counter = self.st.literal_counter.wrapping_add(1);
                self.tokens
                    .add_literal(self.window[(self.st.index - 1) as usize]);
                if self.flush_full_block() {
                    return;
                }
                self.st.index += 1;
                if !self.skip_literals() {
                    return;
                }
            } else {
                self.st.index += 1;
                self.byte_available = true;
            }
        }
    }

    /// Stores the current window if it has filled or if in sync.
    fn store(&mut self) {
        if self.window_end > 0 && (self.window_end == MAX_STORE_BLOCK_SIZE || self.sync) {
            self.w
                .write_stored_block(&self.window[..self.window_end as usize], false);
            self.err = self.w.err;
            self.window_end = 0;
        }
    }

    /// Compresses and stores the current window if it has filled or if in sync, with Huffman
    /// coding only.
    fn deflate_huff(&mut self) {
        if (self.window_end as usize) < self.window.len() && !self.sync || self.window_end == 0 {
            return;
        }
        self.w
            .write_block_huff(false, &self.window[..self.window_end as usize], self.sync);
        self.err = self.w.err;
        self.window_end = 0;
    }

    /// Encodes the current window with the encoder of levels 1 to 6 if it has filled or if in
    /// sync.
    fn deflate_fast(&mut self) {
        // Compress only with MAX_STORE_BLOCK_SIZE.
        if (self.window_end as usize) < self.window.len() {
            if !self.sync {
                return;
            }
            // Handle extremely small sizes.
            if self.window_end < 128 {
                if self.window_end == 0 {
                    return;
                }
                let window = &self.window[..self.window_end as usize];
                if self.window_end <= 32 {
                    self.w.write_stored_block(window, false);
                } else {
                    self.w.write_block_huff(false, window, true);
                }
                self.err = self.w.err;
                self.tokens.reset();
                self.window_end = 0;
                if let Some(f) = self.fast.as_mut() {
                    f.reset();
                }
                return;
            }
        }

        let window = &self.window[..self.window_end as usize];
        if let Some(f) = self.fast.as_mut() {
            f.encode(&mut self.tokens, window);
        }
        if self.tokens.n == 0 {
            // No matches: store the block as it is.
            self.w.write_stored_block(window, false);
        } else if i32::from(self.tokens.n) > self.window_end - (self.window_end >> 4) {
            // If less than 1/16th was removed, Huffman compress the block.
            self.w.write_block_huff(false, window, self.sync);
        } else {
            self.w
                .write_block_dynamic(&mut self.tokens, false, Some(window), self.sync);
        }
        self.err = self.w.err;
        self.tokens.reset();
        self.window_end = 0;
    }

    fn step(&mut self) {
        match self.mode {
            Mode::Store => self.store(),
            Mode::Huff => self.deflate_huff(),
            Mode::Fast => self.deflate_fast(),
            Mode::Lazy => self.deflate_lazy(),
        }
    }

    fn fill(&mut self, b: &[u8]) -> usize {
        match self.mode {
            Mode::Lazy => self.fill_deflate(b),
            _ => self.fill_block(b),
        }
    }

    /// Adds `b` to the compressor.
    fn write(&mut self, mut b: &[u8]) -> Result<(), io::ErrorKind> {
        if let Some(e) = self.err {
            return Err(e);
        }
        while !b.is_empty() {
            if self.window_end as usize == self.window.len() || self.sync {
                self.step();
            }
            b = &b[self.fill(b)..];
            if let Some(e) = self.err {
                return Err(e);
            }
        }
        Ok(())
    }

    /// Writes the remaining window and a stored block, to byte-align the output.
    fn sync_flush(&mut self) -> Result<(), io::ErrorKind> {
        if let Some(e) = self.err {
            return Err(e);
        }
        self.sync = true;
        self.step();
        if self.err.is_none() {
            self.w.write_stored_header(0, false);
            self.w.flush();
            self.err = self.w.err;
        }
        self.sync = false;
        self.err.map_or(Ok(()), Err)
    }

    /// Writes the remaining data and the final block.
    fn close(&mut self) -> Result<(), io::ErrorKind> {
        if let Some(e) = self.err {
            return Err(e);
        }
        self.sync = true;
        self.step();
        if let Some(e) = self.err {
            return Err(e);
        }
        self.w.write_stored_header(0, true);
        self.w.flush();
        self.w.err.map_or(Ok(()), Err)
    }
}

/// Compresses what is written to it, and writes the DEFLATE stream (RFC 1951) to `W`.
///
/// Equals Go `compress/flate`'s `Writer`, byte for byte, at the same level. The output does not
/// depend on how the input is split into writes. Call [`Writer::finish`] to write the end of the
/// stream: dropping the writer leaves it unfinished.
pub struct Writer<W: Write> {
    d: Compressor<W>,
}

impl<W: Write> Writer<W> {
    /// A writer at `level`: 1 ([`BEST_SPEED`]) to 9 ([`BEST_COMPRESSION`]), 0
    /// ([`NO_COMPRESSION`]), -1 ([`DEFAULT_COMPRESSION`], level 6) or -2 ([`HUFFMAN_ONLY`]).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidLevel`] for another level.
    pub fn new(w: W, level: i32) -> Result<Self, Error> {
        Ok(Self {
            d: Compressor::new(w, level)?,
        })
    }

    /// The underlying writer: what has been written to it so far.
    pub fn get_ref(&self) -> &W {
        &self.d.w.writer
    }

    /// Writes the end of the stream and returns the underlying writer.
    ///
    /// # Errors
    ///
    /// The error of the underlying writer, if any write to it failed.
    pub fn finish(mut self) -> io::Result<W> {
        self.close()?;
        Ok(self.d.w.writer)
    }

    /// Writes the end of the stream, as [`Writer::finish`] but keeping the writer.
    pub(crate) fn close(&mut self) -> io::Result<()> {
        self.d.close().map_err(io::Error::from)
    }

    /// The underlying writer, for the zlib framing around the stream.
    pub(crate) fn get_mut(&mut self) -> &mut W {
        &mut self.d.w.writer
    }

    pub(crate) fn into_inner(self) -> W {
        self.d.w.writer
    }
}

impl<W: Write> Write for Writer<W> {
    /// Compresses `buf`. It accepts all of it, or fails.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.d.write(buf).map_err(io::Error::from)?;
        Ok(buf.len())
    }

    /// Writes the pending data and a sync marker of at least 4 bytes, so that a reader can
    /// decode everything written so far: Go's `Flush`, zlib's `Z_SYNC_FLUSH`. Then it flushes the
    /// underlying writer, which Go does not. An error of that last step is returned but is not
    /// final, as no write failed: a later flush can succeed.
    fn flush(&mut self) -> io::Result<()> {
        self.d.sync_flush().map_err(io::Error::from)?;
        self.get_mut().flush()
    }
}

/// Compresses `src` to a DEFLATE stream at `level`, as [`Writer`].
///
/// # Errors
///
/// [`Error::InvalidLevel`] for a level other than -2 to 9.
pub fn encode(src: &[u8], level: i32) -> Result<Vec<u8>, Error> {
    let mut w = Writer::new(Vec::new(), level)?;
    w.write_all(src)?;
    Ok(w.finish()?)
}
