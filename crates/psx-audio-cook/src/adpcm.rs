//! SPU-ADPCM: a decoder that matches the SPU, and a trellis encoder.
//!
//! Every 16-byte block holds 28 four-bit residuals, one of five fixed
//! second-order predictors and a shift. The file size depends only on the
//! sample count, so an encoder can only win on quality: which predictor,
//! shift and nibbles reconstruct the signal best *as the SPU decodes it*.
//!
//! The decoder here is the hardware's: the predictor is two floored `>> 6`
//! products, the sum is clamped to 16 bits and the clamped value becomes the
//! history (nocash PSX-SPX; PSoXide's emulator does the same), and shifts
//! 13..15 behave as 9. The encoder evaluates candidates with exactly this
//! model, so what it measures is what the console plays.
//!
//! Encoder, per block:
//! 1. Greedy closed-loop pass over all 5 filters x 13 shifts (nearest nibble
//!    per sample, clamped history). This alone is the classic encoder.
//! 2. Trellis (beam) search over the nibble sequence for the best few
//!    filter/shift pairs: each sample keeps the `beam` lowest-error paths,
//!    trying the nearest nibble and its two neighbours, because the
//!    reconstruction feeds the predictor and the locally nearest nibble is
//!    often not the best one for the rest of the block.
//! 3. Lookahead: the best few candidates are compared by their own error
//!    plus the best greedy error of the *next* block from their end state,
//!    so a block does not leave the predictor in a state the next block
//!    cannot recover from.
//!
//! Loops: the block where a hardware loop re-enters is forced to filter 0,
//! which ignores history, so it decodes identically on the first pass and
//! on every wrap (no click at the seam).

use psx_hw::adpcm::{
    nearest_nibble as nearest, pack_block, predict, reconstruct, try_quantise_block,
};
/// Bytes per ADPCM block, samples per block and the SPU's prediction filters `(s1, s2)` in Q6:
/// the model every encoder shares, in `psx_hw::adpcm` (it is `no_std`, so guest synthesisers use
/// the same table and quantiser).
pub use psx_hw::adpcm::{BLOCK_BYTES, BLOCK_SAMPLES, FILTERS};

/// Block flag: end of sample (jump to the repeat address).
pub const FLAG_END: u8 = 0x01;
/// Block flag: repeat (with END, keep playing from the repeat address).
pub const FLAG_REPEAT: u8 = 0x02;
/// Block flag: loop start (latch this block as the repeat address).
pub const FLAG_LOOP_START: u8 = 0x04;

/// Decode ADPCM blocks exactly as the SPU does (flags are ignored; blocks
/// decode in order). Returns 28 samples per block.
pub fn decode(adpcm: &[u8]) -> Vec<i16> {
    let mut out = Vec::with_capacity(adpcm.len() / BLOCK_BYTES * BLOCK_SAMPLES);
    let (mut s1, mut s2) = (0i32, 0i32);
    for block in adpcm.chunks_exact(BLOCK_BYTES) {
        let f = FILTERS[((block[0] >> 4) as usize).min(4)];
        let raw_shift = block[0] & 0x0f;
        let shift = if raw_shift > 12 { 9 } else { raw_shift } as u32;
        for i in 0..BLOCK_SAMPLES {
            let byte = block[2 + i / 2] as i32;
            let nib = if i & 1 == 0 { byte & 0xf } else { byte >> 4 };
            let raw = (((nib << 28) >> 28) << 12) >> shift;
            let v = (raw + predict(f, s1, s2)).clamp(-0x8000, 0x7fff);
            out.push(v as i16);
            s2 = s1;
            s1 = v;
        }
    }
    out
}

/// Encoder effort.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Effort {
    /// Greedy closed-loop search of all 65 filter/shift pairs per block.
    Greedy,
    /// Greedy search, then a trellis over the best pairs, plus one block of
    /// lookahead. The default for cooking.
    Trellis,
}

/// Encoder settings.
#[derive(Copy, Clone, Debug)]
pub struct EncodeOptions {
    /// Search effort.
    pub effort: Effort,
    /// Paths kept per sample in the trellis.
    pub beam: usize,
    /// Filter/shift pairs refined by the trellis (best by greedy error).
    pub refine: usize,
    /// Candidates compared with one block of lookahead (1 disables it).
    pub lookahead: usize,
    /// Nibbles tried either side of the nearest one in the trellis.
    pub span: i32,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            effort: Effort::Trellis,
            beam: 8,
            refine: 6,
            lookahead: 3,
            span: 1,
        }
    }
}

#[derive(Clone, Copy)]
struct Block {
    header: u8,
    nib: [u8; BLOCK_SAMPLES],
    end: (i32, i32),
    err: i64,
}

impl Block {
    fn bytes(&self, flags: u8) -> [u8; BLOCK_BYTES] {
        pack_block(self.header, flags, &self.nib)
    }
}

fn greedy(
    x: &[i32; BLOCK_SAMPLES],
    state: (i32, i32),
    filter: usize,
    shift: u32,
    limit: i64,
) -> Option<Block> {
    let mut err = 0i64;
    let (nib, end) = try_quantise_block(x, state, filter, shift, |d| {
        err += i64::from(d) * i64::from(d);
        err < limit
    })?;
    Some(Block {
        header: ((filter as u8) << 4) | shift as u8,
        nib,
        end,
        err,
    })
}

#[derive(Clone, Copy)]
struct Path {
    s1: i32,
    s2: i32,
    err: i64,
    nib: [u8; BLOCK_SAMPLES],
}

fn trellis(
    x: &[i32; BLOCK_SAMPLES],
    state: (i32, i32),
    filter: usize,
    shift: u32,
    beam: usize,
    span: i32,
) -> Block {
    let f = FILTERS[filter];
    let mut paths = vec![Path {
        s1: state.0,
        s2: state.1,
        err: 0,
        nib: [0; BLOCK_SAMPLES],
    }];
    let mut next: Vec<Path> = Vec::with_capacity(beam * (2 * span as usize + 1));
    for i in 0..BLOCK_SAMPLES {
        next.clear();
        for p in &paths {
            let pred = predict(f, p.s1, p.s2);
            let q0 = nearest(x[i] - pred, shift);
            for q in (q0 - span)..=(q0 + span) {
                if !(-8..=7).contains(&q) {
                    continue;
                }
                let v = reconstruct(q, shift, pred);
                let d = (x[i] - v) as i64;
                let mut np = *p;
                np.err += d * d;
                np.nib[i] = (q & 0xf) as u8;
                np.s2 = p.s1;
                np.s1 = v;
                next.push(np);
            }
        }
        // Keep the best path per predictor state, then the best `beam`.
        next.sort_unstable_by_key(|p| (p.s1, p.s2, p.err));
        next.dedup_by_key(|p| (p.s1, p.s2));
        next.sort_by_key(|p| (p.err, p.s1, p.s2));
        next.truncate(beam.max(1));
        std::mem::swap(&mut paths, &mut next);
    }
    let best = paths[0];
    Block {
        header: ((filter as u8) << 4) | shift as u8,
        nib: best.nib,
        end: (best.s1, best.s2),
        err: best.err,
    }
}

/// The caller only refines the first `keep` blocks. Visit headers in
/// ascending order so a tie can never displace the current worst score.
fn best_greedy(
    x: &[i32; BLOCK_SAMPLES],
    state: (i32, i32),
    filters: &[usize],
    keep: usize,
    ranked: &mut Vec<Block>,
) {
    ranked.clear();
    let mut limit = i64::MAX;
    for &filter in filters {
        for shift in 0..=12 {
            if let Some(b) = greedy(x, state, filter, shift, limit) {
                let index = ranked.partition_point(|r| r.err <= b.err);
                if ranked.len() == keep {
                    ranked.pop();
                }
                ranked.insert(index, b);
                if ranked.len() == keep {
                    limit = ranked[keep - 1].err;
                    if limit == 0 {
                        return;
                    }
                }
            }
        }
    }
}

fn block_at(samples: &[i32], index: usize) -> [i32; BLOCK_SAMPLES] {
    let mut x = [0i32; BLOCK_SAMPLES];
    let start = index * BLOCK_SAMPLES;
    for (i, v) in x.iter_mut().enumerate() {
        *v = samples.get(start + i).copied().unwrap_or(0);
    }
    x
}

/// Encode 16-bit samples to ADPCM blocks. `loop_block` is the block a
/// hardware loop re-enters (forced to filter 0); flags are written by
/// [`set_flags`], this returns blocks with zero flags.
pub fn encode(samples: &[i16], loop_block: Option<usize>, opts: &EncodeOptions) -> Vec<u8> {
    let x: Vec<i32> = samples.iter().map(|&s| s as i32).collect();
    let blocks = samples.len().div_ceil(BLOCK_SAMPLES).max(1);
    let all_filters = [0usize, 1, 2, 3, 4];
    let mut out = Vec::with_capacity(blocks * BLOCK_BYTES);
    let mut state = (0i32, 0i32);
    let keep = if opts.effort == Effort::Greedy {
        1
    } else {
        opts.refine.clamp(1, all_filters.len() * 13)
    };
    let mut ranked = Vec::with_capacity(keep);
    let mut ahead = Vec::new();
    for b in 0..blocks {
        let target = block_at(&x, b);
        let filters: &[usize] = if Some(b) == loop_block {
            &[0]
        } else {
            &all_filters
        };
        best_greedy(&target, state, filters, keep, &mut ranked);
        let chosen = match opts.effort {
            Effort::Greedy => ranked[0],
            Effort::Trellis => {
                let mut refined: Vec<Block> = ranked
                    .iter()
                    .map(|g| {
                        let t = trellis(
                            &target,
                            state,
                            (g.header >> 4) as usize,
                            (g.header & 0xf) as u32,
                            opts.beam,
                            opts.span,
                        );
                        if t.err <= g.err {
                            t
                        } else {
                            *g
                        }
                    })
                    .collect();
                refined.sort_by_key(|b| (b.err, b.header));
                // The loop entry uses filter zero. Its score is independent
                // of history and adds the same cost to every candidate.
                if opts.lookahead > 1
                    && refined.len() > 1
                    && b + 1 < blocks
                    && Some(b + 1) != loop_block
                {
                    let next = block_at(&x, b + 1);
                    *refined
                        .iter()
                        .take(opts.lookahead)
                        .min_by_key(|c| {
                            best_greedy(&next, c.end, &all_filters, 1, &mut ahead);
                            (c.err + ahead[0].err, c.err, c.header)
                        })
                        .expect("at least one candidate")
                } else {
                    refined[0]
                }
            }
        };
        out.extend_from_slice(&chosen.bytes(0));
        state = chosen.end;
    }
    out
}

/// Write block flags: a one-shot ends with END on its last block; a loop
/// marks `loop_block` LOOP_START and ends with END|REPEAT.
pub fn set_flags(adpcm: &mut [u8], loop_block: Option<usize>) {
    let blocks = adpcm.len() / BLOCK_BYTES;
    for b in 0..blocks {
        adpcm[b * BLOCK_BYTES + 1] = 0;
    }
    if blocks == 0 {
        return;
    }
    let last = (blocks - 1) * BLOCK_BYTES + 1;
    match loop_block {
        Some(l) if l < blocks => {
            adpcm[l * BLOCK_BYTES + 1] |= FLAG_LOOP_START;
            adpcm[last] |= FLAG_END | FLAG_REPEAT;
        }
        _ => adpcm[last] |= FLAG_END,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_ranking_matches_exhaustive_search() {
        let mut ranked = Vec::new();
        for k in 0..80 {
            let x = std::array::from_fn(|i| match k % 5 {
                0 => 0,
                1 => {
                    if i % 2 == 0 {
                        -32768
                    } else {
                        32767
                    }
                }
                _ => ((k * 16381 + i * 7919) % 65536) as i32 - 32768,
            });
            let state = (k as i32 * 277, -(k as i32) * 173);
            for filters in [&[0, 1, 2, 3, 4][..], &[0]] {
                let mut all = Vec::new();
                for &f in filters {
                    for shift in 0..=12 {
                        all.push(greedy(&x, state, f, shift, i64::MAX).unwrap());
                    }
                }
                all.sort_by_key(|b| (b.err, b.header));
                for keep in [1, 3, 6, 13, 65] {
                    best_greedy(&x, state, filters, keep, &mut ranked);
                    assert_eq!(ranked.len(), keep.min(all.len()));
                    for (b, expected) in ranked.iter().zip(&all) {
                        assert_eq!(b.bytes(0), expected.bytes(0));
                        assert_eq!((b.err, b.end), (expected.err, expected.end));
                    }
                }
            }
        }
    }
}
