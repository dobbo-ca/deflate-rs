//! The encoders of levels 1 to 6: a port of Go `compress/flate` deflatefast.go and level1.go to
//! level6.go (go1.27.4).
//!
//! Level 1: a single small table, 5 byte hashes, sparse indexing. Level 2: a single big table, 5
//! byte hashes, indexing about every 2 bytes. Level 3: a single medium table, 5 byte hashes, 2
//! candidates per table entry. Level 4: two tables, 4 and 7 byte hashes, 1 candidate per entry.
//! Level 5: two tables, 4 and 7 byte hashes, 2 candidates per 7 byte entry. Level 6: two tables,
//! 4 and 7 byte hashes, full indexing, a check of repeats.
//!
//! An offset in a table is the position in the history plus `cur`, so that the offsets of an
//! earlier history are out of reach; 0 is no entry. All positions are `i32`, as in Go; indexing
//! with a negative one panics, as in Go (the reach checks come first).

use super::token::{Tokens, emit_literals};

/// The number of bits used in the hash table.
const TABLE_BITS: u32 = 15;
const TABLE_SIZE: usize = 1 << TABLE_BITS;
/// The number of bytes used for the long table hashes.
const HASH_LONG_BYTES: u32 = 7;
const BASE_MATCH_OFFSET: i32 = 1;
/// The largest match offset.
const MAX_MATCH_OFFSET: i32 = 1 << 15;
const MAX_MATCH_LENGTH: i32 = 258;
const MAX_STORE_BLOCK_SIZE: usize = 65535;
/// The size to preallocate for the history.
const ALLOC_HISTORY: usize = MAX_STORE_BLOCK_SIZE * 5;
/// The buffer offset at which the history is reset.
const BUFFER_RESET: i32 = i32::MAX - (ALLOC_HISTORY + MAX_STORE_BLOCK_SIZE) as i32;
const INPUT_MARGIN: i32 = 12 - 1;
const MIN_NON_LITERAL_BLOCK_SIZE: usize = 1 + 1 + INPUT_MARGIN as usize;
const L2_TABLE_BITS: u32 = 17;
const L3_TABLE_BITS: u32 = 16;

pub(crate) const PRIME4_BYTES: u32 = 2_654_435_761;
const PRIME5_BYTES: u64 = 889_523_592_379;
const PRIME7_BYTES: u64 = 58_295_818_150_454_627;

/// An encoder of levels 1 to 6.
pub(crate) trait FastEnc {
    /// Encodes `src` into `dst`.
    fn encode(&mut self, dst: &mut Tokens, src: &[u8]);
    /// Resets the encoder so that matches are not made with previous data.
    fn reset(&mut self);
}

/// The encoder of `level` (1 to 6).
pub(crate) fn new_fast_enc(level: i32) -> Box<dyn FastEnc> {
    match level {
        1 => Box::new(L1::new()),
        2 => Box::new(L2::new()),
        3 => Box::new(L3::new()),
        4 => Box::new(L4::new()),
        5 => Box::new(L5::new()),
        _ => Box::new(L6::new()),
    }
}

/// The history of the encoders, and where its first byte is in the offsets of the tables.
struct FastGen {
    hist: Vec<u8>,
    /// Go's `cap(hist)`: 0 or `ALLOC_HISTORY`.
    hist_cap: usize,
    cur: i32,
}

impl FastGen {
    fn new() -> Self {
        Self {
            hist: Vec::new(),
            hist_cap: 0,
            cur: MAX_STORE_BLOCK_SIZE as i32,
        }
    }

    /// Appends `src` to the history and returns where it starts in it.
    fn add_block(&mut self, src: &[u8]) -> i32 {
        // Is there space?
        if self.hist.len() + src.len() > self.hist_cap {
            if self.hist_cap == 0 {
                self.hist = Vec::with_capacity(ALLOC_HISTORY);
                self.hist_cap = ALLOC_HISTORY;
            } else {
                // Move down.
                let offset = self.hist.len() - MAX_MATCH_OFFSET as usize;
                self.hist
                    .copy_within(offset..offset + MAX_MATCH_OFFSET as usize, 0);
                self.cur += offset as i32;
                self.hist.truncate(MAX_MATCH_OFFSET as usize);
            }
        }
        let s = self.hist.len() as i32;
        self.hist.extend_from_slice(src);
        s
    }

    fn reset(&mut self) {
        if self.hist_cap < ALLOC_HISTORY {
            self.hist = Vec::with_capacity(ALLOC_HISTORY);
            self.hist_cap = ALLOC_HISTORY;
        }
        // Offset the current position, so that everything is out of reach. If it is above the
        // buffer reset, the tables are cleared anyway, since the history is empty.
        if self.cur <= BUFFER_RESET {
            self.cur += MAX_MATCH_OFFSET + self.hist.len() as i32;
        }
        self.hist.clear();
    }
}

/// The two offsets of a hash entry, the current and the previous.
#[derive(Clone, Copy, Default)]
struct EntryPrev {
    cur: i32,
    prev: i32,
}

impl EntryPrev {
    fn push(&mut self, offset: i32) {
        self.prev = self.cur;
        self.cur = offset;
    }
}

/// The table offset `v` after the history moved: `cur` becomes `MAX_MATCH_OFFSET`.
fn rebase(v: i32, min_off: i32, cur: i32) -> i32 {
    if v <= min_off {
        0
    } else {
        v - cur + MAX_MATCH_OFFSET
    }
}

/// `rebase` of an entry of two offsets, as levels 5 and 6.
fn rebase_prev(v: &mut EntryPrev, min_off: i32, cur: i32) {
    if v.cur <= min_off {
        v.cur = 0;
        v.prev = 0;
    } else {
        v.cur = v.cur - cur + MAX_MATCH_OFFSET;
        v.prev = rebase(v.prev, min_off, cur);
    }
}

fn ld32(b: &[u8], i: i32) -> u32 {
    let i = i as usize;
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

fn ld64(b: &[u8], i: i32) -> u64 {
    le64(&b[i as usize..])
}

fn le64(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

/// A hash of the first `n` bytes (4, 5 or 7) of `u`, with `b` bits.
fn hash_len(u: u64, b: u32, n: u32) -> usize {
    (match n {
        5 => ((u << (64 - 40)).wrapping_mul(PRIME5_BYTES) >> (64 - b)) as u32,
        7 => ((u << (64 - 56)).wrapping_mul(PRIME7_BYTES) >> (64 - b)) as u32,
        _ => (u as u32).wrapping_mul(PRIME4_BYTES) >> (32 - b),
    }) as usize
}

/// The length of the common prefix of `a` and `b`; `a` is the shorter.
pub(crate) fn match_len(a: &[u8], b: &[u8]) -> usize {
    let l = a.len().min(b.len());
    let (a, b) = (&a[..l], &b[..l]);
    let mut n = 0;
    while n + 8 <= l {
        let diff = le64(&a[n..]) ^ le64(&b[n..]);
        if diff != 0 {
            return n + (diff.trailing_zeros() >> 3) as usize;
        }
        n += 8;
    }
    while n < l && a[n] == b[n] {
        n += 1;
    }
    n
}

/// The match length between `s` and `t` in `src`, at most `MAX_MATCH_LENGTH - 4`. `s > t >= 0`.
fn match_len_limited(src: &[u8], s: i32, t: i32) -> i32 {
    let s = s as usize;
    let a = &src[s..(s + (MAX_MATCH_LENGTH - 4) as usize).min(src.len())];
    match_len(a, &src[t as usize..]) as i32
}

/// The match length between `s` and `t` in `src`. `s > t >= 0`.
fn match_len_long(src: &[u8], s: i32, t: i32) -> i32 {
    match_len(&src[s as usize..], &src[t as usize..]) as i32
}

/// Extends a match at `s`, `t` backwards as far as the literals not emitted allow.
fn extend_back(src: &[u8], s: &mut i32, t: &mut i32, l: &mut i32, next_emit: i32) {
    while *t > 0 && *s > next_emit && src[(*t - 1) as usize] == src[(*s - 1) as usize] {
        *s -= 1;
        *t -= 1;
        *l += 1;
    }
}

/// Emits the literals not yet emitted, then the match of `l` bytes at `s`, `t`.
fn emit_match(dst: &mut Tokens, src: &[u8], next_emit: i32, s: i32, t: i32, l: i32) {
    if next_emit < s {
        emit_literals(dst, &src[next_emit as usize..s as usize]);
    }
    dst.add_match_long(l, (s - t - BASE_MATCH_OFFSET) as u32);
}

/// The end of every encode: the literals that remain, unless nothing was added.
fn emit_remainder(dst: &mut Tokens, src: &[u8], next_emit: i32) {
    if (next_emit as usize) < src.len() {
        // If nothing was added, don't encode literals.
        if dst.n == 0 {
            return;
        }
        emit_literals(dst, &src[next_emit as usize..]);
    }
}

// ---------------------------------------------------------------------------------------------
// Level 1.

struct L1 {
    g: FastGen,
    table: Vec<i32>,
}

impl L1 {
    fn new() -> Self {
        Self {
            g: FastGen::new(),
            table: vec![0; TABLE_SIZE],
        }
    }
}

impl FastEnc for L1 {
    fn reset(&mut self) {
        self.g.reset();
    }

    fn encode(&mut self, dst: &mut Tokens, src: &[u8]) {
        const HASH_BYTES: u32 = 5;
        // Protect against the wraparound of cur.
        while self.g.cur >= BUFFER_RESET {
            if self.g.hist.is_empty() {
                self.table.fill(0);
                self.g.cur = MAX_MATCH_OFFSET;
                break;
            }
            // Shift down everything in the table that isn't already too far away.
            let min_off = self.g.cur + self.g.hist.len() as i32 - MAX_MATCH_OFFSET;
            for v in self.table.iter_mut() {
                *v = rebase(*v, min_off, self.g.cur);
            }
            self.g.cur = MAX_MATCH_OFFSET;
        }

        let s0 = self.g.add_block(src);
        if src.len() < MIN_NON_LITERAL_BLOCK_SIZE {
            // The token table is not filled; the caller picks this up.
            dst.n = src.len() as u16;
            return;
        }
        let cur = self.g.cur;
        let src = &self.g.hist[..];
        let mut s = s0;
        // Where the next emit of literals starts.
        let mut next_emit = s0;
        // Where to stop looking for matches: the input margin is for the literals.
        let s_limit = src.len() as i32 - INPUT_MARGIN;
        let mut cv = ld64(src, s);

        'outer: loop {
            const SKIP_LOG: u32 = 5;
            const DO_EVERY: i32 = 2;

            let mut next_s: i32;
            let mut t: i32;
            loop {
                let mut next_hash = hash_len(cv, TABLE_BITS, HASH_BYTES);
                let candidate = self.table[next_hash];
                next_s = s + DO_EVERY + ((s - next_emit) >> SKIP_LOG);
                if next_s > s_limit {
                    break 'outer;
                }

                let mut now = ld64(src, next_s);
                self.table[next_hash] = s + cur;
                next_hash = hash_len(now, TABLE_BITS, HASH_BYTES);
                t = candidate - cur;
                if s - t < MAX_MATCH_OFFSET && cv as u32 == ld32(src, t) {
                    self.table[next_hash] = next_s + cur;
                    break;
                }

                // Do one right away.
                cv = now;
                s = next_s;
                next_s += 1;
                let candidate = self.table[next_hash];
                now >>= 8;
                self.table[next_hash] = s + cur;

                t = candidate - cur;
                if s - t < MAX_MATCH_OFFSET && cv as u32 == ld32(src, t) {
                    self.table[next_hash] = next_s + cur;
                    break;
                }
                cv = now;
                s = next_s;
            }

            // A 4-byte match has been found; the bytes before it are literals.
            loop {
                // Invariant: a 4-byte match at s, and no literal bytes to emit before s.
                // Extend the 4-byte match as long as possible, and backwards.
                let mut l = match_len_long(src, s + 4, t + 4) + 4;
                extend_back(src, &mut s, &mut t, &mut l, next_emit);
                emit_match(dst, src, next_emit, s, t, l);
                s += l;
                next_emit = s;
                if next_s >= s {
                    s = next_s + 1;
                }
                if s >= s_limit {
                    // Index the first pair after the match end.
                    if ((s + l + 8) as usize) < src.len() {
                        let v = ld64(src, s);
                        self.table[hash_len(v, TABLE_BITS, HASH_BYTES)] = s + cur;
                    }
                    break 'outer;
                }

                // Update the hash table at s-2 and at s, and calculate the hash at s+1 if
                // another match is not next.
                let mut x = ld64(src, s - 2);
                let o = cur + s - 2;
                let prev_hash = hash_len(x, TABLE_BITS, HASH_BYTES);
                self.table[prev_hash] = o;
                x >>= 16;
                let curr_hash = hash_len(x, TABLE_BITS, HASH_BYTES);
                let candidate = self.table[curr_hash];
                self.table[curr_hash] = o + 2;

                t = candidate - cur;
                if s - t > MAX_MATCH_OFFSET || x as u32 != ld32(src, t) {
                    cv = x >> 8;
                    s += 1;
                    break;
                }
            }
        }

        emit_remainder(dst, src, next_emit);
    }
}

// ---------------------------------------------------------------------------------------------
// Level 2.

struct L2 {
    g: FastGen,
    table: Vec<i32>,
}

impl L2 {
    fn new() -> Self {
        Self {
            g: FastGen::new(),
            table: vec![0; 1 << L2_TABLE_BITS],
        }
    }
}

impl FastEnc for L2 {
    fn reset(&mut self) {
        self.g.reset();
    }

    fn encode(&mut self, dst: &mut Tokens, src: &[u8]) {
        const HASH_BYTES: u32 = 5;
        while self.g.cur >= BUFFER_RESET {
            if self.g.hist.is_empty() {
                self.table.fill(0);
                self.g.cur = MAX_MATCH_OFFSET;
                break;
            }
            let min_off = self.g.cur + self.g.hist.len() as i32 - MAX_MATCH_OFFSET;
            for v in self.table.iter_mut() {
                *v = rebase(*v, min_off, self.g.cur);
            }
            self.g.cur = MAX_MATCH_OFFSET;
        }

        let s0 = self.g.add_block(src);
        if src.len() < MIN_NON_LITERAL_BLOCK_SIZE {
            dst.n = src.len() as u16;
            return;
        }
        let cur = self.g.cur;
        let src = &self.g.hist[..];
        let mut s = s0;
        let mut next_emit = s0;
        let s_limit = src.len() as i32 - INPUT_MARGIN;
        let mut cv = ld64(src, s);

        'outer: loop {
            // When to start skipping if there are no matches for a long while.
            const SKIP_LOG: u32 = 5;
            const DO_EVERY: i32 = 2;

            let mut next_s = s;
            let mut candidate: i32;
            loop {
                let mut next_hash = hash_len(cv, L2_TABLE_BITS, HASH_BYTES);
                s = next_s;
                next_s = s + DO_EVERY + ((s - next_emit) >> SKIP_LOG);
                if next_s > s_limit {
                    break 'outer;
                }
                candidate = self.table[next_hash];
                let mut now = ld64(src, next_s);
                self.table[next_hash] = s + cur;
                next_hash = hash_len(now, L2_TABLE_BITS, HASH_BYTES);

                let offset = s - (candidate - cur);
                if offset < MAX_MATCH_OFFSET && cv as u32 == ld32(src, candidate - cur) {
                    self.table[next_hash] = next_s + cur;
                    break;
                }

                // Do one right away.
                cv = now;
                s = next_s;
                next_s += 1;
                candidate = self.table[next_hash];
                now >>= 8;
                self.table[next_hash] = s + cur;

                let offset = s - (candidate - cur);
                if offset < MAX_MATCH_OFFSET && cv as u32 == ld32(src, candidate - cur) {
                    break;
                }
                cv = now;
            }

            // A 4-byte match has been found.
            loop {
                let mut t = candidate - cur;
                let mut l = match_len_long(src, s + 4, t + 4) + 4;
                extend_back(src, &mut s, &mut t, &mut l, next_emit);
                emit_match(dst, src, next_emit, s, t, l);
                s += l;
                next_emit = s;
                if next_s >= s {
                    s = next_s + 1;
                }

                if s >= s_limit {
                    // Index the first pair after the match end.
                    if ((s + l + 8) as usize) < src.len() {
                        let v = ld64(src, s);
                        self.table[hash_len(v, L2_TABLE_BITS, HASH_BYTES)] = s + cur;
                    }
                    break 'outer;
                }

                // Store every second hash in-between, but offset by 1.
                let mut i = s - l + 2;
                while i < s - 5 {
                    let mut x = ld64(src, i);
                    self.table[hash_len(x, L2_TABLE_BITS, HASH_BYTES)] = cur + i;
                    // Skip one.
                    x >>= 16;
                    self.table[hash_len(x, L2_TABLE_BITS, HASH_BYTES)] = cur + i + 2;
                    // Skip one.
                    x >>= 16;
                    self.table[hash_len(x, L2_TABLE_BITS, HASH_BYTES)] = cur + i + 4;
                    i += 7;
                }

                // Update the hash table at s-2 to s, and calculate the hash at s+1 if another
                // match is not next.
                let x = ld64(src, s - 2);
                let o = cur + s - 2;
                let prev_hash = hash_len(x, L2_TABLE_BITS, HASH_BYTES);
                let prev_hash2 = hash_len(x >> 8, L2_TABLE_BITS, HASH_BYTES);
                self.table[prev_hash] = o;
                self.table[prev_hash2] = o + 1;
                let curr_hash = hash_len(x >> 16, L2_TABLE_BITS, HASH_BYTES);
                candidate = self.table[curr_hash];
                self.table[curr_hash] = o + 2;

                let offset = s - (candidate - cur);
                if offset > MAX_MATCH_OFFSET || (x >> 16) as u32 != ld32(src, candidate - cur) {
                    cv = x >> 24;
                    s += 1;
                    break;
                }
            }
        }

        emit_remainder(dst, src, next_emit);
    }
}

// ---------------------------------------------------------------------------------------------
// Level 3.

struct L3 {
    g: FastGen,
    table: Vec<EntryPrev>,
}

impl L3 {
    fn new() -> Self {
        Self {
            g: FastGen::new(),
            table: vec![EntryPrev::default(); 1 << L3_TABLE_BITS],
        }
    }
}

impl FastEnc for L3 {
    fn reset(&mut self) {
        self.g.reset();
    }

    fn encode(&mut self, dst: &mut Tokens, src: &[u8]) {
        const HASH_BYTES: u32 = 5;
        while self.g.cur >= BUFFER_RESET {
            if self.g.hist.is_empty() {
                self.table.fill(EntryPrev::default());
                self.g.cur = MAX_MATCH_OFFSET;
                break;
            }
            let min_off = self.g.cur + self.g.hist.len() as i32 - MAX_MATCH_OFFSET;
            for v in self.table.iter_mut() {
                v.cur = rebase(v.cur, min_off, self.g.cur);
                v.prev = rebase(v.prev, min_off, self.g.cur);
            }
            self.g.cur = MAX_MATCH_OFFSET;
        }

        let s0 = self.g.add_block(src);
        if src.len() < MIN_NON_LITERAL_BLOCK_SIZE {
            dst.n = src.len() as u16;
            return;
        }
        let cur = self.g.cur;
        let src = &self.g.hist[..];
        let mut s = s0;
        let mut next_emit = s0;
        let s_limit = src.len() as i32 - INPUT_MARGIN;
        let mut cv = ld64(src, s);

        'outer: loop {
            const SKIP_LOG: u32 = 7;

            let mut next_s = s;
            let mut candidate: i32;
            loop {
                let next_hash = hash_len(cv, L3_TABLE_BITS, HASH_BYTES);
                s = next_s;
                next_s = s + 1 + ((s - next_emit) >> SKIP_LOG);
                if next_s > s_limit {
                    break 'outer;
                }
                let candidates = self.table[next_hash];
                let now = ld64(src, next_s);

                // The safe offset distance until s + 4.
                let min_offset = cur + s - (MAX_MATCH_OFFSET - 4);
                self.table[next_hash].push(s + cur);

                // Check both candidates.
                candidate = candidates.cur;
                if candidate < min_offset {
                    cv = now;
                    // The previous will also be invalid: there is nothing.
                    continue;
                }

                if cv as u32 == ld32(src, candidate - cur) {
                    if candidates.prev < min_offset || cv as u32 != ld32(src, candidates.prev - cur)
                    {
                        break;
                    }
                    // Both match and are valid: pick the longest.
                    let offset = s - (candidate - cur);
                    let o2 = s - (candidates.prev - cur);
                    let l1 = match_len(&src[(s + 4) as usize..], &src[(s - offset + 4) as usize..]);
                    let l2 = match_len(&src[(s + 4) as usize..], &src[(s - o2 + 4) as usize..]);
                    if l2 > l1 {
                        candidate = candidates.prev;
                    }
                    break;
                }
                // Only check the previous if the value mismatches: the offset is invalid in
                // other cases.
                candidate = candidates.prev;
                if candidate > min_offset && cv as u32 == ld32(src, candidate - cur) {
                    break;
                }
                cv = now;
            }

            loop {
                // Extend the 4-byte match as long as possible, and backwards.
                let mut t = candidate - cur;
                let mut l = match_len_long(src, s + 4, t + 4) + 4;
                extend_back(src, &mut s, &mut t, &mut l, next_emit);
                emit_match(dst, src, next_emit, s, t, l);
                s += l;
                next_emit = s;
                if next_s >= s {
                    s = next_s + 1;
                }

                if s >= s_limit {
                    t += l;
                    // Index the first pair after the match end.
                    if ((t + 8) as usize) < src.len() && t > 0 {
                        let v = ld64(src, t);
                        self.table[hash_len(v, L3_TABLE_BITS, HASH_BYTES)].push(cur + t);
                    }
                    break 'outer;
                }

                // Store every 5th hash in-between.
                let mut i = s - l + 2;
                while i < s - 5 {
                    let next_hash = hash_len(ld64(src, i), L3_TABLE_BITS, HASH_BYTES);
                    self.table[next_hash].push(cur + i);
                    i += 6;
                }
                // Update the hash table at s-2 to s.
                let mut x = ld64(src, s - 2);
                let mut prev_hash = hash_len(x, L3_TABLE_BITS, HASH_BYTES);
                self.table[prev_hash].push(cur + s - 2);
                x >>= 8;
                prev_hash = hash_len(x, L3_TABLE_BITS, HASH_BYTES);
                self.table[prev_hash].push(cur + s - 1);
                x >>= 8;
                let curr_hash = hash_len(x, L3_TABLE_BITS, HASH_BYTES);
                let candidates = self.table[curr_hash];
                cv = x;
                self.table[curr_hash].push(s + cur);

                // Check both candidates.
                candidate = candidates.cur;
                let min_offset = cur + s - (MAX_MATCH_OFFSET - 4);

                if candidate > min_offset {
                    if cv as u32 == ld32(src, candidate - cur) {
                        // A match.
                        continue;
                    }
                    candidate = candidates.prev;
                    if candidate > min_offset && cv as u32 == ld32(src, candidate - cur) {
                        // A match at the previous.
                        continue;
                    }
                }
                cv = x >> 8;
                s += 1;
                break;
            }
        }

        emit_remainder(dst, src, next_emit);
    }
}

// ---------------------------------------------------------------------------------------------
// Level 4.

struct L4 {
    g: FastGen,
    table: Vec<i32>,
    b_table: Vec<i32>,
}

impl L4 {
    fn new() -> Self {
        Self {
            g: FastGen::new(),
            table: vec![0; TABLE_SIZE],
            b_table: vec![0; TABLE_SIZE],
        }
    }
}

impl FastEnc for L4 {
    fn reset(&mut self) {
        self.g.reset();
    }

    fn encode(&mut self, dst: &mut Tokens, src: &[u8]) {
        const HASH_SHORT_BYTES: u32 = 4;
        while self.g.cur >= BUFFER_RESET {
            if self.g.hist.is_empty() {
                self.table.fill(0);
                self.b_table.fill(0);
                self.g.cur = MAX_MATCH_OFFSET;
                break;
            }
            let min_off = self.g.cur + self.g.hist.len() as i32 - MAX_MATCH_OFFSET;
            for v in self.table.iter_mut().chain(self.b_table.iter_mut()) {
                *v = rebase(*v, min_off, self.g.cur);
            }
            self.g.cur = MAX_MATCH_OFFSET;
        }

        let s0 = self.g.add_block(src);
        if src.len() < MIN_NON_LITERAL_BLOCK_SIZE {
            dst.n = src.len() as u16;
            return;
        }
        let cur = self.g.cur;
        let src = &self.g.hist[..];
        let mut s = s0;
        let mut next_emit = s0;
        let s_limit = src.len() as i32 - INPUT_MARGIN;
        let mut cv = ld64(src, s);

        'outer: loop {
            const SKIP_LOG: u32 = 6;
            const DO_EVERY: i32 = 1;

            let mut next_s = s;
            let mut t: i32;
            loop {
                let next_hash_s = hash_len(cv, TABLE_BITS, HASH_SHORT_BYTES);
                let next_hash_l = hash_len(cv, TABLE_BITS, HASH_LONG_BYTES);

                s = next_s;
                next_s = s + DO_EVERY + ((s - next_emit) >> SKIP_LOG);
                if next_s > s_limit {
                    break 'outer;
                }
                // Fetch a short and a long candidate.
                let s_candidate = self.table[next_hash_s];
                let l_candidate = self.b_table[next_hash_l];
                let next = ld64(src, next_s);
                let entry = s + cur;
                self.table[next_hash_s] = entry;
                self.b_table[next_hash_l] = entry;

                t = l_candidate - cur;
                if s - t < MAX_MATCH_OFFSET && cv as u32 == ld32(src, t) {
                    // A long match: use that.
                    break;
                }

                t = s_candidate - cur;
                if s - t < MAX_MATCH_OFFSET && cv as u32 == ld32(src, t) {
                    // A 4 byte match.
                    let l_candidate = self.b_table[hash_len(next, TABLE_BITS, HASH_LONG_BYTES)];

                    // If the next long is a candidate, check whether to use that instead.
                    let l_off = l_candidate - cur;
                    if next_s - l_off < MAX_MATCH_OFFSET && ld32(src, l_off) == next as u32 {
                        let l1 = match_len(&src[(s + 4) as usize..], &src[(t + 4) as usize..]);
                        // Go indexes the second with the distance (nextS-lOff), not lOff.
                        let l2 = match_len(
                            &src[(next_s + 4) as usize..],
                            &src[(next_s - l_off + 4) as usize..],
                        );
                        if l2 > l1 {
                            s = next_s;
                            t = l_candidate - cur;
                        }
                    }
                    break;
                }
                cv = next;
            }

            // A 4-byte match has been found: extend it as long as possible, and backwards.
            let mut l = match_len_long(src, s + 4, t + 4) + 4;
            extend_back(src, &mut s, &mut t, &mut l, next_emit);
            emit_match(dst, src, next_emit, s, t, l);
            s += l;
            next_emit = s;
            if next_s >= s {
                s = next_s + 1;
            }

            if s >= s_limit {
                // Index the first pair after the match end.
                if ((s + 8) as usize) < src.len() {
                    let v = ld64(src, s);
                    self.table[hash_len(v, TABLE_BITS, HASH_SHORT_BYTES)] = s + cur;
                    self.b_table[hash_len(v, TABLE_BITS, HASH_LONG_BYTES)] = s + cur;
                }
                break 'outer;
            }

            // Store every 3rd hash in-between.
            let mut i = next_s;
            while i < s - 1 {
                let v = ld64(src, i);
                let t1 = i + cur;
                let t2 = t1 + 1;
                self.b_table[hash_len(v, TABLE_BITS, HASH_LONG_BYTES)] = t1;
                self.b_table[hash_len(v >> 8, TABLE_BITS, HASH_LONG_BYTES)] = t2;
                self.table[hash_len(v >> 8, TABLE_BITS, HASH_SHORT_BYTES)] = t2;
                i += 3;
            }

            // Update the hash table at s-1 and at s.
            let x = ld64(src, s - 1);
            let o = cur + s - 1;
            self.table[hash_len(x, TABLE_BITS, HASH_SHORT_BYTES)] = o;
            self.b_table[hash_len(x, TABLE_BITS, HASH_LONG_BYTES)] = o;
            cv = x >> 8;
        }

        emit_remainder(dst, src, next_emit);
    }
}

// ---------------------------------------------------------------------------------------------
// Level 5.

struct L5 {
    g: FastGen,
    table: Vec<i32>,
    b_table: Vec<EntryPrev>,
}

impl L5 {
    fn new() -> Self {
        Self {
            g: FastGen::new(),
            table: vec![0; TABLE_SIZE],
            b_table: vec![EntryPrev::default(); TABLE_SIZE],
        }
    }
}

impl FastEnc for L5 {
    fn reset(&mut self) {
        self.g.reset();
    }

    fn encode(&mut self, dst: &mut Tokens, src: &[u8]) {
        const HASH_SHORT_BYTES: u32 = 4;
        while self.g.cur >= BUFFER_RESET {
            if self.g.hist.is_empty() {
                self.table.fill(0);
                self.b_table.fill(EntryPrev::default());
                self.g.cur = MAX_MATCH_OFFSET;
                break;
            }
            let min_off = self.g.cur + self.g.hist.len() as i32 - MAX_MATCH_OFFSET;
            for v in self.table.iter_mut() {
                *v = rebase(*v, min_off, self.g.cur);
            }
            for v in self.b_table.iter_mut() {
                rebase_prev(v, min_off, self.g.cur);
            }
            self.g.cur = MAX_MATCH_OFFSET;
        }

        let s0 = self.g.add_block(src);
        if src.len() < MIN_NON_LITERAL_BLOCK_SIZE {
            dst.n = src.len() as u16;
            return;
        }
        let cur = self.g.cur;
        let src = &self.g.hist[..];
        let mut s = s0;
        let mut next_emit = s0;
        let s_limit = src.len() as i32 - INPUT_MARGIN;
        let mut cv = ld64(src, s);

        'outer: loop {
            const SKIP_LOG: u32 = 6;
            const DO_EVERY: i32 = 1;

            let mut next_s = s;
            let mut l = 0i32;
            let mut t: i32;
            loop {
                let next_hash_s = hash_len(cv, TABLE_BITS, HASH_SHORT_BYTES);
                let next_hash_l = hash_len(cv, TABLE_BITS, HASH_LONG_BYTES);

                s = next_s;
                next_s = s + DO_EVERY + ((s - next_emit) >> SKIP_LOG);
                if next_s > s_limit {
                    break 'outer;
                }
                // Fetch a short and a long candidate.
                let s_candidate = self.table[next_hash_s];
                let l_candidate = self.b_table[next_hash_l];
                let next = ld64(src, next_s);
                let entry = s + cur;
                self.table[next_hash_s] = entry;
                self.b_table[next_hash_l].push(entry);

                let next_hash_s = hash_len(next, TABLE_BITS, HASH_SHORT_BYTES);
                let next_hash_l = hash_len(next, TABLE_BITS, HASH_LONG_BYTES);

                t = l_candidate.cur - cur;
                if s - t < MAX_MATCH_OFFSET {
                    if cv as u32 == ld32(src, t) {
                        // Store the next match.
                        self.table[next_hash_s] = next_s + cur;
                        self.b_table[next_hash_l].push(next_s + cur);

                        let t2 = l_candidate.prev - cur;
                        if s - t2 < MAX_MATCH_OFFSET && cv as u32 == ld32(src, t2) {
                            l = match_len_limited(src, s + 4, t + 4) + 4;
                            let ml1 = match_len_limited(src, s + 4, t2 + 4) + 4;
                            if ml1 > l {
                                t = t2;
                                l = ml1;
                                break;
                            }
                        }
                        break;
                    }
                    t = l_candidate.prev - cur;
                    if s - t < MAX_MATCH_OFFSET && cv as u32 == ld32(src, t) {
                        // Store the next match.
                        self.table[next_hash_s] = next_s + cur;
                        self.b_table[next_hash_l].push(next_s + cur);
                        break;
                    }
                }

                t = s_candidate - cur;
                if s - t < MAX_MATCH_OFFSET && cv as u32 == ld32(src, t) {
                    // A 4 byte match.
                    l = match_len_limited(src, s + 4, t + 4) + 4;
                    let l_candidate = self.b_table[next_hash_l];
                    // Store the next match.
                    self.table[next_hash_s] = next_s + cur;
                    self.b_table[next_hash_l].push(next_s + cur);

                    // If the next long is a candidate, use that.
                    let mut t2 = l_candidate.cur - cur;
                    if next_s - t2 < MAX_MATCH_OFFSET {
                        if ld32(src, t2) == next as u32 {
                            let ml = match_len_limited(src, next_s + 4, t2 + 4) + 4;
                            if ml > l {
                                t = t2;
                                s = next_s;
                                l = ml;
                                break;
                            }
                        }
                        // If the previous long is a candidate, use that.
                        t2 = l_candidate.prev - cur;
                        if next_s - t2 < MAX_MATCH_OFFSET && ld32(src, t2) == next as u32 {
                            let ml = match_len_limited(src, next_s + 4, t2 + 4) + 4;
                            if ml > l {
                                t = t2;
                                s = next_s;
                                l = ml;
                                break;
                            }
                        }
                    }
                    break;
                }
                cv = next;
            }

            if l == 0 {
                // Extend the 4-byte match as long as possible.
                l = match_len_long(src, s + 4, t + 4) + 4;
            } else if l == MAX_MATCH_LENGTH {
                l += match_len_long(src, s + l, t + l);
            }

            // Try to find a better match by checking the end of the best match.
            let s_at = s + l;
            if l < 30 && s_at < s_limit {
                // Allow some bytes at the beginning to mismatch. The skipped bytes are tested in
                // the extension backwards, and are part of the match if they match.
                const SKIP_BEGINNING: i32 = 2;
                let e_long =
                    self.b_table[hash_len(ld64(src, s_at), TABLE_BITS, HASH_LONG_BYTES)].cur;
                let t2 = e_long - cur - l + SKIP_BEGINNING;
                let s2 = s + SKIP_BEGINNING;
                let off = s2 - t2;
                if t2 >= 0 && off < MAX_MATCH_OFFSET && off > 0 {
                    let l2 = match_len_long(src, s2, t2);
                    if l2 > l {
                        t = t2;
                        l = l2;
                        s = s2;
                    }
                }
            }

            extend_back(src, &mut s, &mut t, &mut l, next_emit);
            emit_match(dst, src, next_emit, s, t, l);
            s += l;
            next_emit = s;
            if next_s >= s {
                s = next_s + 1;
            }

            if s >= s_limit {
                break 'outer;
            }

            // Store every 3rd hash in-between.
            let mut i = s - l + 1;
            if i < s - 1 {
                let mut v = ld64(src, i);
                let mut e = i + cur;
                self.table[hash_len(v, TABLE_BITS, HASH_SHORT_BYTES)] = e;
                self.b_table[hash_len(v, TABLE_BITS, HASH_LONG_BYTES)].push(e);

                // A long at i+1.
                v >>= 8;
                e += 1;
                self.b_table[hash_len(v, TABLE_BITS, HASH_LONG_BYTES)].push(e);

                // Only a short entry at i+2.
                v >>= 8;
                e += 1;
                self.table[hash_len(v, TABLE_BITS, HASH_SHORT_BYTES)] = e;

                // Skip one: otherwise s may be hit.
                i += 4;
                while i < s - 1 {
                    let v = ld64(src, i);
                    let e1 = i + cur;
                    self.b_table[hash_len(v, TABLE_BITS, HASH_LONG_BYTES)].push(e1);
                    self.table[hash_len(v >> 8, TABLE_BITS, HASH_SHORT_BYTES)] = e1 + 1;
                    i += 3;
                }
            }

            // Update the hash table at s-1 and at s.
            let x = ld64(src, s - 1);
            let o = cur + s - 1;
            self.table[hash_len(x, TABLE_BITS, HASH_SHORT_BYTES)] = o;
            self.b_table[hash_len(x, TABLE_BITS, HASH_LONG_BYTES)].push(o);
            cv = x >> 8;
        }

        emit_remainder(dst, src, next_emit);
    }
}

// ---------------------------------------------------------------------------------------------
// Level 6.

struct L6 {
    g: FastGen,
    table: Vec<i32>,
    b_table: Vec<EntryPrev>,
}

impl L6 {
    fn new() -> Self {
        Self {
            g: FastGen::new(),
            table: vec![0; TABLE_SIZE],
            b_table: vec![EntryPrev::default(); TABLE_SIZE],
        }
    }
}

impl FastEnc for L6 {
    fn reset(&mut self) {
        self.g.reset();
    }

    fn encode(&mut self, dst: &mut Tokens, src: &[u8]) {
        const HASH_SHORT_BYTES: u32 = 4;
        while self.g.cur >= BUFFER_RESET {
            if self.g.hist.is_empty() {
                self.table.fill(0);
                self.b_table.fill(EntryPrev::default());
                self.g.cur = MAX_MATCH_OFFSET;
                break;
            }
            let min_off = self.g.cur + self.g.hist.len() as i32 - MAX_MATCH_OFFSET;
            for v in self.table.iter_mut() {
                *v = rebase(*v, min_off, self.g.cur);
            }
            for v in self.b_table.iter_mut() {
                rebase_prev(v, min_off, self.g.cur);
            }
            self.g.cur = MAX_MATCH_OFFSET;
        }

        let s0 = self.g.add_block(src);
        if src.len() < MIN_NON_LITERAL_BLOCK_SIZE {
            dst.n = src.len() as u16;
            return;
        }
        let cur = self.g.cur;
        let src = &self.g.hist[..];
        let mut s = s0;
        let mut next_emit = s0;
        let s_limit = src.len() as i32 - INPUT_MARGIN;
        let mut cv = ld64(src, s);
        // The repeat offset: it must be more than 1 and within range.
        let mut repeat = 1i32;

        'outer: loop {
            const SKIP_LOG: u32 = 7;
            const DO_EVERY: i32 = 1;

            let mut next_s = s;
            let mut l = 0i32;
            let mut t: i32;
            loop {
                let next_hash_s = hash_len(cv, TABLE_BITS, HASH_SHORT_BYTES);
                let next_hash_l = hash_len(cv, TABLE_BITS, HASH_LONG_BYTES);
                s = next_s;
                next_s = s + DO_EVERY + ((s - next_emit) >> SKIP_LOG);
                if next_s > s_limit {
                    break 'outer;
                }
                // Fetch a short and a long candidate.
                let s_candidate = self.table[next_hash_s];
                let l_candidate = self.b_table[next_hash_l];
                let next = ld64(src, next_s);
                let entry = s + cur;
                self.table[next_hash_s] = entry;
                self.b_table[next_hash_l].push(entry);

                // The hashes of next.
                let next_hash_s = hash_len(next, TABLE_BITS, HASH_SHORT_BYTES);
                let next_hash_l = hash_len(next, TABLE_BITS, HASH_LONG_BYTES);

                t = l_candidate.cur - cur;
                if s - t < MAX_MATCH_OFFSET {
                    if cv as u32 == ld32(src, t) {
                        // The long candidate matches at least 4 bytes. Store the next match.
                        self.table[next_hash_s] = next_s + cur;
                        self.b_table[next_hash_l].push(next_s + cur);

                        // Check the previous long candidate as well.
                        let t2 = l_candidate.prev - cur;
                        if s - t2 < MAX_MATCH_OFFSET && cv as u32 == ld32(src, t2) {
                            l = match_len_limited(src, s + 4, t + 4) + 4;
                            let ml1 = match_len_limited(src, s + 4, t2 + 4) + 4;
                            if ml1 > l {
                                t = t2;
                                l = ml1;
                                break;
                            }
                        }
                        break;
                    }
                    // The current value did not match: check the previous long value.
                    t = l_candidate.prev - cur;
                    if s - t < MAX_MATCH_OFFSET && cv as u32 == ld32(src, t) {
                        // Store the next match.
                        self.table[next_hash_s] = next_s + cur;
                        self.b_table[next_hash_l].push(next_s + cur);
                        break;
                    }
                }

                t = s_candidate - cur;
                if s - t < MAX_MATCH_OFFSET && cv as u32 == ld32(src, t) {
                    // A 4 byte match.
                    l = match_len_limited(src, s + 4, t + 4) + 4;

                    // Look up the next long candidate (at next_s).
                    let l_candidate = self.b_table[next_hash_l];

                    // Store the next match.
                    self.table[next_hash_s] = next_s + cur;
                    self.b_table[next_hash_l].push(next_s + cur);

                    // Check the repeat at s + REP_OFF.
                    const REP_OFF: i32 = 1;
                    let mut t2 = s - repeat + REP_OFF;
                    if ld32(src, t2) == (cv >> (8 * REP_OFF)) as u32 {
                        let ml = match_len_limited(src, s + 4 + REP_OFF, t2 + 4) + 4;
                        if ml > l {
                            t = t2;
                            l = ml;
                            s += REP_OFF;
                            // Not worth checking more.
                            break;
                        }
                    }

                    // If the next long is a candidate, use that.
                    t2 = l_candidate.cur - cur;
                    if next_s - t2 < MAX_MATCH_OFFSET {
                        if ld32(src, t2) == next as u32 {
                            let ml = match_len_limited(src, next_s + 4, t2 + 4) + 4;
                            if ml > l {
                                t = t2;
                                s = next_s;
                                l = ml;
                                // This is ok, but check the previous as well.
                            }
                        }
                        // If the previous long is a candidate, use that.
                        t2 = l_candidate.prev - cur;
                        if next_s - t2 < MAX_MATCH_OFFSET && ld32(src, t2) == next as u32 {
                            let ml = match_len_limited(src, next_s + 4, t2 + 4) + 4;
                            if ml > l {
                                t = t2;
                                s = next_s;
                                l = ml;
                                break;
                            }
                        }
                    }
                    break;
                }
                cv = next;
            }

            // Extend the 4-byte match as long as possible.
            if l == 0 {
                l = match_len_long(src, s + 4, t + 4) + 4;
            } else if l == MAX_MATCH_LENGTH {
                l += match_len_long(src, s + l, t + l);
            }

            // Try to find a better match by checking the end of the match.
            let s_at = s + l;
            if s_at < s_limit {
                // Allow some bytes at the beginning to mismatch: see level 5.
                const SKIP_BEGINNING: i32 = 2;
                let e_long = self.b_table[hash_len(ld64(src, s_at), TABLE_BITS, HASH_LONG_BYTES)];
                // Test the current.
                let t2 = e_long.cur - cur - l + SKIP_BEGINNING;
                let s2 = s + SKIP_BEGINNING;
                let off = s2 - t2;
                if off < MAX_MATCH_OFFSET {
                    if off > 0 && t2 >= 0 {
                        let l2 = match_len_long(src, s2, t2);
                        if l2 > l {
                            t = t2;
                            l = l2;
                            s = s2;
                        }
                    }
                    // Test the previous entry.
                    let t2 = e_long.prev - cur - l + SKIP_BEGINNING;
                    let off = s2 - t2;
                    if off > 0 && off < MAX_MATCH_OFFSET && t2 >= 0 {
                        let l2 = match_len_long(src, s2, t2);
                        if l2 > l {
                            t = t2;
                            l = l2;
                            s = s2;
                        }
                    }
                }
            }

            extend_back(src, &mut s, &mut t, &mut l, next_emit);
            emit_match(dst, src, next_emit, s, t, l);
            repeat = s - t;
            s += l;
            next_emit = s;
            if next_s >= s {
                s = next_s + 1;
            }

            if s >= s_limit {
                // Index after the match end.
                let mut i = next_s + 1;
                while i < src.len() as i32 - 8 {
                    let v = ld64(src, i);
                    self.table[hash_len(v, TABLE_BITS, HASH_SHORT_BYTES)] = i + cur;
                    self.b_table[hash_len(v, TABLE_BITS, HASH_LONG_BYTES)].push(i + cur);
                    i += 2;
                }
                break 'outer;
            }

            // Store every long hash in-between and every second short.
            let mut i = next_s + 1;
            while i < s - 1 {
                let v = ld64(src, i);
                let e = i + cur;
                self.table[hash_len(v, TABLE_BITS, HASH_SHORT_BYTES)] = e;
                self.b_table[hash_len(v, TABLE_BITS, HASH_LONG_BYTES)].push(e);
                self.b_table[hash_len(v >> 8, TABLE_BITS, HASH_LONG_BYTES)].push(e + 1);
                i += 2;
            }
            cv = ld64(src, s);
        }

        emit_remainder(dst, src, next_emit);
    }
}
