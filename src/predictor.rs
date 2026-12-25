//! TIFF predictor 2 (horizontal differencing) and expansion of 8-bit grey, RGB and RGBA samples
//! to RGBA. Output equals the Go `predictor` package of deflate-go (tests/parity/go/upstream) byte for byte.
//!
//! These write into caller buffers and allocate nothing. The bytes they process are checked
//! against [`Limits::max_output`], and a cancel flag is checked per row. Go panics on a short
//! slice, a bad `spp`, or a size that overflows; here that is [`Error::InvalidArgument`].

use crate::{Error, Limits};
use std::sync::atomic::{AtomicBool, Ordering};

/// Bytes of one row between cancel checks.
const CANCEL_STEP: usize = 1 << 16;

/// Undoes predictor 2 on 8-bit samples and writes `w * h` RGBA pixels (stride `4 * w`, A = 255)
/// to `dst`. `src` is not modified.
///
/// `spp` is 1 (grey: v becomes (v, v, v), or 255 - v when `invert_grey`, after the undo),
/// 3 (RGB) or 4 (RGB, the 4th sample dropped). Only the first `w * h * spp` bytes of `src` and
/// `4 * w * h` bytes of `dst` are used. `4 * w * h` past `limits.max_output` is
/// [`Error::OutputLimit`]; a set `cancel` is [`Error::Cancelled`].
///
/// # Errors
///
/// [`Error::InvalidArgument`] for a short slice, an unsupported `spp` or an overflowing size;
/// [`Error::OutputLimit`] if `4 * w * h` passes `limits.max_output`; [`Error::Cancelled`] if
/// `cancel` is set. Allocates nothing, so `max_alloc` does not apply.
#[allow(clippy::too_many_arguments)] // Go's parameters plus limits and cancel
pub fn undo_expand_rgba(
    dst: &mut [u8],
    src: &[u8],
    w: usize,
    h: usize,
    spp: usize,
    invert_grey: bool,
    limits: &Limits,
    cancel: &AtomicBool,
) -> Result<(), Error> {
    expand(dst, src, w, h, spp, true, invert_grey, limits, cancel)
}

/// [`undo_expand_rgba`] without the predictor (no compression, LZW, Deflate without predictor).
///
/// # Errors
///
/// As [`undo_expand_rgba`]: [`Error::InvalidArgument`], [`Error::OutputLimit`] (`4 * w * h` past
/// `limits.max_output`) and [`Error::Cancelled`].
#[allow(clippy::too_many_arguments)] // Go's parameters plus limits and cancel
pub fn expand_rgba(
    dst: &mut [u8],
    src: &[u8],
    w: usize,
    h: usize,
    spp: usize,
    invert_grey: bool,
    limits: &Limits,
    cancel: &AtomicBool,
) -> Result<(), Error> {
    expand(dst, src, w, h, spp, false, invert_grey, limits, cancel)
}

/// Undoes predictor 2 in place on little-endian samples of `bytes_per_sample` (1 or 2) bytes;
/// only the first `h` rows are touched. Rows past `limits.max_output` bytes are
/// [`Error::OutputLimit`]; a set `cancel` is [`Error::Cancelled`].
///
/// # Errors
///
/// [`Error::InvalidArgument`] for a short `buf`, `spp` 0, a `bytes_per_sample` other than 1 or 2,
/// or an overflowing size; [`Error::OutputLimit`] if `w * h * spp * bytes_per_sample` passes
/// `limits.max_output`; [`Error::Cancelled`] if `cancel` is set. Allocates nothing, so
/// `max_alloc` does not apply.
pub fn undo_horizontal(
    buf: &mut [u8],
    w: usize,
    h: usize,
    spp: usize,
    bytes_per_sample: usize,
    limits: &Limits,
    cancel: &AtomicBool,
) -> Result<(), Error> {
    if spp < 1 || !matches!(bytes_per_sample, 1 | 2) {
        return Err(Error::InvalidArgument);
    }
    // Zero-sized calls are no-ops whatever the other factors (so `w * spp * bps` may overflow).
    if w == 0 || h == 0 {
        return Ok(());
    }
    let rb = size(w, 1, spp, bytes_per_sample)?;
    let n = size(rb, h, 1, 1)?;
    if n > buf.len() {
        return Err(Error::InvalidArgument);
    }
    if n > limits.max_output {
        return Err(Error::OutputLimit);
    }
    // No overflow: rb, a multiple of it, was checked above.
    let p = spp * bytes_per_sample;
    for row in buf.chunks_exact_mut(rb).take(h) {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        // `CANCEL_STEP` bytes at a time (even, so a 16-bit sample never straddles two): one row
        // can be a gigabyte.
        for start in (p..row.len()).step_by(CANCEL_STEP) {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let end = (start + CANCEL_STEP).min(row.len());
            // The usual pixel sizes keep the pixel to the left in registers.
            match (bytes_per_sample, spp) {
                (1, 1) => undo_run::<1>(&mut row[start - p..end]),
                (1, 3) => undo_run::<3>(&mut row[start - p..end]),
                (1, 4) => undo_run::<4>(&mut row[start - p..end]),
                (2, 1) => undo_run16::<1>(&mut row[start - p..end]),
                (2, 3) => undo_run16::<3>(&mut row[start - p..end]),
                (2, 4) => undo_run16::<4>(&mut row[start - p..end]),
                (1, _) => {
                    for i in start..end {
                        row[i] = row[i].wrapping_add(row[i - p]);
                    }
                }
                _ => {
                    for i in (start..end.min(row.len() - 1)).step_by(2) {
                        let v = u16::from_le_bytes([row[i], row[i + 1]])
                            .wrapping_add(u16::from_le_bytes([row[i - p], row[i - p + 1]]));
                        row[i..i + 2].copy_from_slice(&v.to_le_bytes());
                    }
                }
            }
        }
    }
    Ok(())
}

/// Predictor 2 on the 8-bit samples of `buf`, `P` a pixel, after its first pixel.
fn undo_run<const P: usize>(buf: &mut [u8]) {
    let Some((first, run)) = buf.split_first_chunk_mut::<P>() else {
        return;
    };
    let mut left = *first;
    let (pixels, rest) = run.as_chunks_mut::<P>();
    for px in pixels {
        for (l, v) in left.iter_mut().zip(px) {
            *l = l.wrapping_add(*v);
            *v = *l;
        }
    }
    for (l, v) in left.iter().zip(rest) {
        *v = l.wrapping_add(*v);
    }
}

/// [`undo_run`] on little-endian 16-bit samples, `S` a pixel.
fn undo_run16<const S: usize>(buf: &mut [u8]) {
    let samples = buf.as_chunks_mut::<2>().0;
    let Some((first, run)) = samples.split_first_chunk_mut::<S>() else {
        return;
    };
    let mut left = first.map(u16::from_le_bytes);
    let (pixels, rest) = run.as_chunks_mut::<S>();
    for px in pixels {
        for (l, v) in left.iter_mut().zip(px) {
            *l = l.wrapping_add(u16::from_le_bytes(*v));
            *v = l.to_le_bytes();
        }
    }
    for (l, v) in left.iter().zip(rest) {
        *v = l.wrapping_add(u16::from_le_bytes(*v)).to_le_bytes();
    }
}

/// `w * h * a * b`, or an error on overflow.
fn size(w: usize, h: usize, a: usize, b: usize) -> Result<usize, Error> {
    w.checked_mul(h)
        .and_then(|n| n.checked_mul(a))
        .and_then(|n| n.checked_mul(b))
        .ok_or(Error::InvalidArgument)
}

#[allow(clippy::too_many_arguments)] // Go's parameters plus limits and cancel
fn expand(
    dst: &mut [u8],
    src: &[u8],
    w: usize,
    h: usize,
    spp: usize,
    undo: bool,
    inv: bool,
    limits: &Limits,
    cancel: &AtomicBool,
) -> Result<(), Error> {
    if !matches!(spp, 1 | 3 | 4) {
        return Err(Error::InvalidArgument);
    }
    let (sn, dn) = (size(w, h, spp, 1)?, size(w, h, 4, 1)?);
    if src.len() < sn || dst.len() < dn {
        return Err(Error::InvalidArgument);
    }
    if dn > limits.max_output {
        return Err(Error::OutputLimit);
    }
    if sn == 0 {
        return Ok(());
    }
    let rows = src[..sn]
        .chunks_exact(w * spp)
        .zip(dst[..dn].chunks_exact_mut(4 * w));
    for (s, d) in rows {
        expand_row(d, s, spp, undo, inv, cancel)?;
    }
    Ok(())
}

/// One row; with `undo` the sums start at 0 at its left edge. `CANCEL_STEP` bytes of output at a
/// time, with the flag checked before each: one row can be a gigabyte. The sums carry across.
fn expand_row(
    d: &mut [u8],
    s: &[u8],
    spp: usize,
    undo: bool,
    inv: bool,
    cancel: &AtomicBool,
) -> Result<(), Error> {
    const PIXELS: usize = CANCEL_STEP / 4;
    let xor = if inv { 0xff } else { 0 };
    let mut v = 0u8;
    let mut rgb = [0u8; 3];
    for (d, s) in d.chunks_mut(4 * PIXELS).zip(s.chunks(spp * PIXELS)) {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if spp == 1 {
            for (px, &x) in d.as_chunks_mut::<4>().0.iter_mut().zip(s) {
                v = if undo { v.wrapping_add(x) } else { x };
                let o = v ^ xor;
                *px = [o, o, o, 0xff];
            }
        } else if spp == 3 {
            expand_colour::<3>(d, s, undo, &mut rgb);
        } else {
            expand_colour::<4>(d, s, undo, &mut rgb);
        }
    }
    Ok(())
}

/// One run of RGB (`SPP` 3) or RGBA (4) pixels; `rgb` holds the sums so far.
fn expand_colour<const SPP: usize>(d: &mut [u8], s: &[u8], undo: bool, rgb: &mut [u8; 3]) {
    let mut left = *rgb;
    for (px, p) in d
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(s.as_chunks::<SPP>().0)
    {
        for (c, &x) in left.iter_mut().zip(p) {
            *c = if undo { c.wrapping_add(x) } else { x };
        }
        *px = [left[0], left[1], left[2], 0xff];
    }
    *rgb = left;
}
