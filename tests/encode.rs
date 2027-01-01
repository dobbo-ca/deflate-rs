//! The encoder (a port of Go `compress/flate` and `compress/zlib`): round trips through the
//! decoder at every level, streaming against the one-shot functions, flushes and errors. That its
//! bytes equal Go's is the `encode-parity` job (`tests/parity/go/oracle/encode.go`).

mod common;
use common::*;
use deflate::{Error, Limits, Writer, zlib};
use std::io::{self, Write};

const LEVELS: std::ops::RangeInclusive<i32> = -2..=9;

/// Test data of `kind` and `n` bytes, deterministic.
fn data(kind: usize, n: usize) -> Vec<u8> {
    const WORDS: [&str; 12] = [
        "the", "quick", "brown", "fox", "jumps", "over", "lazy", "dog", "and", "then", "some",
        "more",
    ];
    let mut r = Rng::new(kind as u64 * 1_000_003 + n as u64);
    let mut v = Vec::with_capacity(n + 512);
    match kind {
        // Text.
        0 => {
            while v.len() < n {
                v.extend_from_slice(WORDS[r.below(WORDS.len())].as_bytes());
                v.push(b' ');
            }
        }
        // One byte.
        1 => v.resize(n, 0),
        // Incompressible.
        2 => v = rand_bytes(n as u64 + 1, n),
        // Runs of random lengths.
        3 => {
            while v.len() < n {
                let b = r.next_u64() as u8;
                v.resize(v.len() + 1 + r.below(300), b);
            }
        }
        // A period that is not a power of two.
        4 => v.extend((0..n).map(|i| (i % 251) as u8)),
        // Rows of a gradient with a little noise, as an image.
        5 => {
            for i in 0..n {
                let (x, y) = (i % 300, i / 300);
                let noise = if r.below(8) == 0 { r.below(4) } else { 0 };
                v.push((x / 3 + y + noise) as u8);
            }
        }
        // Blocks of the others.
        _ => {
            while v.len() < n {
                let len = 1 + r.below(40_000);
                v.extend(data(r.below(6), len));
            }
        }
    }
    v.truncate(n);
    v
}

const KINDS: usize = 7;
const SIZES: [usize; 14] = [
    0, 1, 2, 3, 13, 100, 1000, 32767, 32768, 32769, 65535, 65536, 65537, 100_000,
];

fn encode(src: &[u8], level: i32) -> Vec<u8> {
    deflate::encode(src, level).unwrap()
}

#[test]
fn round_trip_all_levels() {
    for level in LEVELS {
        for kind in 0..KINDS {
            for n in SIZES {
                let src = data(kind, n);
                let z = encode(&src, level);
                let back = inflate(&z).unwrap();
                assert!(back == src, "level {level}, kind {kind}, {n} bytes");
                // Not stored, not Huffman only: runs shrink.
                if level > 0 && n >= 1000 && (kind == 1 || kind == 3) {
                    assert!(z.len() < n / 4, "level {level}, kind {kind}: {}", z.len());
                }
                // Never much larger than the input.
                assert!(
                    z.len() < n + n / 1000 + 32,
                    "level {level}, kind {kind}, {n}"
                );
            }
        }
    }
}

#[test]
fn round_trip_more_than_a_window() {
    for level in LEVELS {
        for kind in [0, 2, 6] {
            let src = data(kind, 300_000);
            let z = encode(&src, level);
            assert!(inflate(&z).unwrap() == src, "level {level}, kind {kind}");
            if kind == 2 {
                // Incompressible: stored blocks, a few bytes each.
                assert!(z.len() < src.len() + src.len() / 1000 + 32, "level {level}");
            }
        }
    }
}

#[test]
fn zlib_round_trip_all_levels() {
    for level in LEVELS {
        for kind in 0..KINDS {
            for n in [0, 1, 100, 32768, 70_000] {
                let src = data(kind, n);
                let z = zlib::encode(&src, level).unwrap();
                assert!(
                    unzlib(&z).unwrap() == src,
                    "level {level}, kind {kind}, {n} bytes"
                );
                // The streaming reader too.
                let back = read_zlib(&z, &[], 0, 4096).unwrap();
                assert!(back == src, "reader: level {level}, kind {kind}, {n} bytes");
            }
        }
    }
}

#[test]
fn empty_and_tiny_streams() {
    // An empty fixed block, as zlib writes it.
    assert_eq!(encode(&[], 6), [0x03, 0x00]);
    assert_eq!(
        zlib::encode(&[], 6).unwrap(),
        [0x78, 0x9c, 3, 0, 0, 0, 0, 1]
    );
    // One byte: a stored block (up to 32 bytes are stored), then the end.
    assert_eq!(encode(b"a", 6), [0, 1, 0, 0xfe, 0xff, b'a', 3, 0]);
}

#[test]
fn zlib_header_by_level() {
    let want = [
        (-2, 0x01),
        (-1, 0x9c),
        (0, 0x01),
        (1, 0x01),
        (2, 0x5e),
        (5, 0x5e),
        (6, 0x9c),
        (7, 0xda),
        (9, 0xda),
    ];
    for (level, flg) in want {
        let z = zlib::encode(b"x", level).unwrap();
        assert_eq!(z[..2], [0x78, flg], "level {level}");
        // The trailer is the Adler-32 of "x".
        assert_eq!(
            z[z.len() - 4..],
            0x0079_0079u32.to_be_bytes(),
            "level {level}"
        );
    }
}

#[test]
fn invalid_levels() {
    for level in [-3, 10, i32::MIN, i32::MAX] {
        assert_eq!(deflate::encode(b"x", level), Err(Error::InvalidLevel));
        assert_eq!(zlib::encode(b"x", level), Err(Error::InvalidLevel));
        assert!(Writer::new(Vec::new(), level).is_err());
    }
}

/// `Writer` over `src` in writes of `chunk` bytes.
fn chunked(src: &[u8], level: i32, chunk: usize) -> Vec<u8> {
    let mut w = Writer::new(Vec::new(), level).unwrap();
    for c in src.chunks(chunk) {
        w.write_all(c).unwrap();
    }
    w.finish().unwrap()
}

#[test]
fn streaming_equals_one_shot() {
    for level in LEVELS {
        for (kind, n) in [(0, 20_000), (6, 150_000), (2, 70_000), (5, 70_000)] {
            let src = data(kind, n);
            let one = encode(&src, level);
            let sizes: &[usize] = if n == 20_000 {
                &[1, 7, 100]
            } else {
                &[4096, 32768, 40_000, 65_536]
            };
            for &chunk in sizes {
                assert!(
                    chunked(&src, level, chunk) == one,
                    "level {level}, kind {kind}, chunks of {chunk}"
                );
            }
        }
    }
}

#[test]
fn zlib_streaming_equals_one_shot() {
    for level in LEVELS {
        let src = data(6, 150_000);
        let one = zlib::encode(&src, level).unwrap();
        for chunk in [1000, 65_536] {
            let mut w = zlib::Writer::new(Vec::new(), level).unwrap();
            for c in src.chunks(chunk) {
                w.write_all(c).unwrap();
            }
            assert!(
                w.finish().unwrap() == one,
                "level {level}, chunks of {chunk}"
            );
        }
    }
}

#[test]
fn flush_makes_the_data_decodable() {
    let l = Limits::default();
    for level in LEVELS {
        let src = data(0, 50_000);
        let mut w = Writer::new(Vec::new(), level).unwrap();
        w.write_all(&src[..20_000]).unwrap();
        w.flush().unwrap();
        // Everything so far decodes; the stream is not ended.
        let mut out = Vec::new();
        let r = deflate::decode_into(w.get_ref(), &mut out, &l, &NO_CANCEL);
        assert_eq!(r, Err(Error::UnexpectedEof), "level {level}");
        assert!(out == src[..20_000], "level {level}");
        // A flush with nothing pending adds a sync marker, and the stream goes on.
        w.flush().unwrap();
        w.write_all(&src[20_000..]).unwrap();
        let z = w.finish().unwrap();
        assert!(inflate(&z).unwrap() == src, "level {level}");
    }
}

#[test]
fn zlib_flush_makes_the_data_decodable() {
    let l = Limits::default();
    let src = data(6, 90_000);
    for level in [1, 6, 9] {
        let mut w = zlib::Writer::new(Vec::new(), level).unwrap();
        w.write_all(&src[..30_000]).unwrap();
        w.flush().unwrap();
        let mut out = Vec::new();
        let r = zlib::decode_into(w.get_ref(), &mut out, &l, &NO_CANCEL);
        assert_eq!(r, Err(Error::UnexpectedEof), "level {level}");
        assert!(out == src[..30_000], "level {level}");
        w.write_all(&src[30_000..]).unwrap();
        let z = w.finish().unwrap();
        assert!(unzlib(&z).unwrap() == src, "level {level}");
    }
}

/// A writer that fails after `left` bytes.
struct Failing {
    left: usize,
}

impl Write for Failing {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.left < buf.len() {
            return Err(io::Error::other("full"));
        }
        self.left -= buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_failing_writer_fails_the_stream() {
    for level in LEVELS {
        let src = data(2, 200_000);
        let mut w = Writer::new(Failing { left: 1000 }, level).unwrap();
        let wrote = w.write_all(&src);
        assert!(wrote.is_err() || w.finish().is_err(), "level {level}");
        let mut w = zlib::Writer::new(Failing { left: 1000 }, level).unwrap();
        let wrote = w.write_all(&src);
        assert!(wrote.is_err() || w.finish().is_err(), "zlib, level {level}");
    }
}

/// `flush` reaches the destination of a writer that buffers, so its reader can decode everything
/// written so far, and returns an error that only that flush reports.
#[test]
fn flush_flushes_the_inner_writer() {
    let src = data(0, 1000);
    let mut w = Writer::new(io::BufWriter::new(Vec::new()), 6).unwrap();
    w.write_all(&src).unwrap();
    w.flush().unwrap();
    let sent = w.get_ref().get_ref().len();
    let mut w = zlib::Writer::new(io::BufWriter::new(Vec::new()), 6).unwrap();
    w.write_all(&src).unwrap();
    w.flush().unwrap();
    let zsent = w.get_ref().get_ref().len();
    assert!(sent > 0 && zsent > 0, "sent {sent}, zlib {zsent} bytes");

    let full: &mut [u8] = &mut [];
    let mut w = Writer::new(io::BufWriter::new(full), 6).unwrap();
    w.write_all(&src).unwrap();
    assert!(w.flush().is_err());
}
