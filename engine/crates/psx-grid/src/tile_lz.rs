//! LZ compression of far-panel tiles.
//!
//! A tile is one atlas slot of [`TILE_BYTES`] bytes (63 rows of 64 4-bit texels and the
//! palette row). The disc holds it as an LZ4 block: a token whose high nibble is the literal
//! count and low nibble the match length minus four (15 in either nibble is continued by
//! bytes that add up until one is below 255), the literals, then a 16-bit little-endian
//! offset back into the output. The last sequence has literals only. A tile that does not
//! shrink is stored as it is, so a block of [`TILE_BYTES`] bytes is a plain copy.
//!
//! The guest decodes with [`decode_tile`] into the upload's staging row buffer; the cook
//! encodes with [`encode_tile`].

/// Bytes of a decoded tile.
pub const TILE_BYTES: usize = 2048;

/// Why a block did not decode.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TileLzError {
    /// The block ended inside a sequence.
    Truncated,
    /// A match reached before the start of the output.
    BadOffset,
    /// The block would write past the end of the tile.
    Overrun,
    /// The block ended before the tile was full.
    Short,
}

/// Bytes past the tile a decoding buffer needs: a copy writes whole words, so it may write up to
/// three bytes past the end of what it was asked for.
pub const OUT_SLACK: usize = 4;

/// Copy `n` (more than 0) bytes from `src` to `dst` a word at a time, so up to three bytes more
/// are read and written. The R3000 has `lwl`/`lwr` and `swl`/`swr`, so an unaligned word costs a
/// few cycles; a byte loop costs six a byte, and the tail of one a sequence cost as much as the
/// body of a short run.
///
/// With `dst` after `src` the copy may overlap, as a match does, provided `dst - src >= 4`: each
/// word then reads only bytes that were already written.
///
/// # Safety
/// `src` must be valid for `n` rounded up to four reads and `dst` for as many writes.
#[inline(always)]
unsafe fn copy_words(dst: *mut u8, src: *const u8, n: usize) {
    let mut i = 0;
    loop {
        // SAFETY: `i < n` rounded up to four, within both ranges (the caller's contract).
        unsafe {
            dst.add(i)
                .cast::<u32>()
                .write_unaligned(src.add(i).cast::<u32>().read_unaligned());
        }
        i += 4;
        if i >= n {
            break;
        }
    }
}

/// Write `n` copies of `byte` at `dst` a word at a time (up to three more bytes are written).
///
/// # Safety
/// `dst` must be valid for `n` rounded up to four writes.
#[inline(always)]
unsafe fn fill_words(dst: *mut u8, byte: u8, n: usize) {
    let word = u32::from(byte) * 0x0101_0101;
    let mut i = 0;
    while i < n {
        // SAFETY: `i < n`, within the range (the caller's contract).
        unsafe { dst.add(i).cast::<u32>().write_unaligned(word) };
        i += 4;
    }
}

/// Decode the block `src` into `out`, which has [`OUT_SLACK`] bytes after the tile for the
/// copies that run past its end (their contents are not defined afterwards).
///
/// A block of exactly [`TILE_BYTES`] bytes is a stored tile and is copied.
pub fn decode_tile_slack(
    src: &[u8],
    out: &mut [u8; TILE_BYTES + OUT_SLACK],
) -> Result<(), TileLzError> {
    if src.len() == TILE_BYTES {
        out[..TILE_BYTES].copy_from_slice(src);
        return Ok(());
    }
    let (mut i, mut o) = (0usize, 0usize);
    let (input, output) = (src.as_ptr(), out.as_mut_ptr());
    loop {
        let token = *src.get(i).ok_or(TileLzError::Truncated)?;
        i += 1;
        let mut literals = usize::from(token >> 4);
        if literals == 15 {
            loop {
                let b = *src.get(i).ok_or(TileLzError::Truncated)?;
                i += 1;
                literals += usize::from(b);
                if b != 255 {
                    break;
                }
            }
        }
        if literals > src.len() - i {
            return Err(TileLzError::Truncated);
        }
        if literals > TILE_BYTES - o {
            return Err(TileLzError::Overrun);
        }
        if literals > 0 {
            // SAFETY: the checks above leave `literals` bytes to read at `i` and to write at
            // `o`; a word copy reads up to three bytes more, which exist when the block goes
            // on (an offset follows) and are copied exactly otherwise, and writes up to three
            // more into the buffer's slack or the bytes the sequences after this one fill.
            unsafe {
                if i + literals + 3 <= src.len() {
                    copy_words(output.add(o), input.add(i), literals);
                } else {
                    core::ptr::copy_nonoverlapping(input.add(i), output.add(o), literals);
                }
            }
        }
        i += literals;
        o += literals;
        if i == src.len() {
            break;
        }
        let offset = match src.get(i..i + 2) {
            Some(&[lo, hi]) => usize::from(lo) | usize::from(hi) << 8,
            _ => return Err(TileLzError::Truncated),
        };
        i += 2;
        let mut length = usize::from(token & 15) + 4;
        if token & 15 == 15 {
            loop {
                let b = *src.get(i).ok_or(TileLzError::Truncated)?;
                i += 1;
                length += usize::from(b);
                if b != 255 {
                    break;
                }
            }
        }
        if offset == 0 || offset > o {
            return Err(TileLzError::BadOffset);
        }
        if length > TILE_BYTES - o {
            return Err(TileLzError::Overrun);
        }
        // SAFETY: `offset <= o` puts the source inside what was written, and `length` bytes
        // fit after `o` (a word copy runs at most three past, into the slack). With an offset
        // of four or more each word reads only bytes already written; a run of one byte is a
        // fill; two and three go a byte at a time.
        unsafe {
            let at = output.add(o);
            if offset >= 4 {
                copy_words(at, at.sub(offset), length);
            } else if offset == 1 {
                fill_words(at, *at.sub(1), length);
            } else {
                for k in 0..length {
                    *at.add(k) = *at.add(k).sub(offset);
                }
            }
        }
        o += length;
    }
    if o == TILE_BYTES {
        Ok(())
    } else {
        Err(TileLzError::Short)
    }
}

/// Decode the block `src` into `out`. The guest uses [`decode_tile_slack`], which is faster for
/// having room to copy whole words.
pub fn decode_tile(src: &[u8], out: &mut [u8; TILE_BYTES]) -> Result<(), TileLzError> {
    let mut wide = [0u8; TILE_BYTES + OUT_SLACK];
    decode_tile_slack(src, &mut wide)?;
    out.copy_from_slice(&wide[..TILE_BYTES]);
    Ok(())
}

pub use encode::encode_tile;

/// The host-side encoder; the guest never calls it, so the linker drops it.
mod encode {
    use super::TILE_BYTES;
    use alloc::vec;
    use alloc::vec::Vec;

    /// Shortest match worth a sequence.
    const MIN_MATCH: usize = 4;
    /// Longest offset (16 bits).
    const WINDOW: usize = 65535;

    /// Bytes the length `n` adds past its nibble.
    fn extra(n: usize) -> usize {
        if n >= 15 {
            1 + (n - 15) / 255
        } else {
            0
        }
    }

    /// The longest match at every position of `data`, as `(length, offset)` with the nearest
    /// offset among equally long ones; `(0, 0)` where nothing of [`MIN_MATCH`] matches.
    ///
    /// One backward pass per offset: the match at `pos` for offset `d` is one longer than at
    /// `pos + 1` when `data[pos] == data[pos - d]`, so the whole table costs one compare per
    /// (position, offset). Measuring each match byte by byte from every position instead is
    /// cubic on runs and repeated rows, where most offsets match long, and a far-panel cook
    /// spent minutes there.
    ///
    /// Only the longest match matters to the parse: its cost depends on the length alone, and
    /// a shorter candidate at the same position reaches only ends the longest already reached
    /// at the same cost.
    fn longest_matches(data: &[u8]) -> Vec<(usize, usize)> {
        let n = data.len();
        let mut longest = vec![(0usize, 0usize); n];
        for offset in 1..n.min(WINDOW + 1) {
            let mut length = 0;
            for pos in (offset..n).rev() {
                length = if data[pos] == data[pos - offset] {
                    length + 1
                } else {
                    0
                };
                // Offsets come nearest first, so only a strictly longer match replaces one.
                if length >= MIN_MATCH && length > longest[pos].0 {
                    longest[pos] = (length, offset);
                }
            }
        }
        longest
    }

    /// Encode a tile as the smallest block this parser finds, or the tile itself when no
    /// block is smaller.
    ///
    /// # Panics
    /// If `tile` is not [`TILE_BYTES`] long.
    pub fn encode_tile(tile: &[u8]) -> Vec<u8> {
        assert_eq!(tile.len(), TILE_BYTES, "a tile is {TILE_BYTES} bytes");
        let n = tile.len();
        // best[p]: fewest bytes to encode tile[..p] as sequences whose last one ends a match at
        // p, counting a literal as one byte and a sequence's token and offset as three.
        // `via[p]`: the sequence that gets there, as (start of the literals, match length,
        // offset).
        let inf = usize::MAX / 2;
        let mut best = vec![inf; n + 1];
        let mut via: Vec<(usize, usize, usize)> = vec![(0, 0, 0); n + 1];
        best[0] = 0;
        let longest = longest_matches(tile);
        for p in 0..n {
            if best[p] == inf {
                continue;
            }
            let (length, offset) = longest[p];
            // Every shorter length is as good a candidate at its own end.
            for l in MIN_MATCH..=length {
                let cost = best[p] + 3 + extra(l - 4);
                if cost < best[p + l] {
                    best[p + l] = cost;
                    via[p + l] = (p, l, offset);
                }
            }
            // Literals carry on from here: a boundary at p + 1 costs one more byte; modelled as
            // a literal "match" of length 1.
            let cost = best[p] + 1;
            if cost < best[p + 1] {
                best[p + 1] = cost;
                via[p + 1] = (p, 0, 0);
            }
        }
        // Walk back from the end collecting the matches (end, length, offset); the bytes
        // between two are literals.
        let mut seqs: Vec<(usize, usize, usize)> = Vec::new();
        let mut p = n;
        while p > 0 {
            let (from, l, offset) = via[p];
            if l != 0 {
                seqs.push((p, l, offset));
            }
            p = from;
        }
        seqs.reverse();
        let mut out = Vec::with_capacity(n);
        let mut cursor = 0usize;
        for &(end, l, offset) in &seqs {
            let start = end - l;
            let literals = start - cursor;
            let token_l = literals.min(15) as u8;
            let token_m = (l - 4).min(15) as u8;
            out.push(token_l << 4 | token_m);
            if literals >= 15 {
                let mut rest = literals - 15;
                while rest >= 255 {
                    out.push(255);
                    rest -= 255;
                }
                out.push(rest as u8);
            }
            out.extend_from_slice(&tile[cursor..start]);
            out.push(offset as u8);
            out.push((offset >> 8) as u8);
            if l - 4 >= 15 {
                let mut rest = l - 4 - 15;
                while rest >= 255 {
                    out.push(255);
                    rest -= 255;
                }
                out.push(rest as u8);
            }
            cursor = end;
        }
        let literals = n - cursor;
        out.push((literals.min(15) as u8) << 4);
        if literals >= 15 {
            let mut rest = literals - 15;
            while rest >= 255 {
                out.push(255);
                rest -= 255;
            }
            out.push(rest as u8);
        }
        out.extend_from_slice(&tile[cursor..]);
        if out.len() >= TILE_BYTES {
            tile.to_vec()
        } else {
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    fn roundtrip(tile: &[u8]) -> usize {
        let block = encode_tile(tile);
        let mut out = [0u8; TILE_BYTES];
        decode_tile(&block, &mut out).expect("decodes");
        assert_eq!(&out[..], tile);
        block.len()
    }

    fn noise(seed: u32) -> Vec<u8> {
        let mut x = seed;
        (0..TILE_BYTES)
            .map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                (x >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn an_empty_tile_shrinks_to_a_few_bytes() {
        assert!(roundtrip(&[0u8; TILE_BYTES]) < 24);
    }

    #[test]
    fn a_tile_that_does_not_shrink_is_stored_whole() {
        assert_eq!(roundtrip(&noise(7)), TILE_BYTES);
    }

    #[test]
    fn patterns_and_runs_round_trip() {
        let mut tile = std::vec![0u8; TILE_BYTES];
        for (k, byte) in tile.iter_mut().enumerate() {
            *byte = if k % 97 < 40 { 0x11 } else { (k / 32) as u8 };
        }
        assert!(roundtrip(&tile) < TILE_BYTES / 2);
        let mut halves = noise(3);
        halves[1024..].copy_from_slice(&noise(3)[..1024]);
        assert!(roundtrip(&halves) < 1100);
    }

    #[test]
    fn short_offsets_repeat_bytes_as_they_are_written() {
        // A hand-made block: literal "ab", then a match of 10 at offset 2, then fill the rest
        // with zero bytes through an offset-1 match.
        let mut block = Vec::new();
        block.extend_from_slice(&[0x26, b'a', b'b', 2, 0]);
        // 2 + 10 = 12 bytes so far; one literal, then offset 1 for the remaining 2035.
        let rest = TILE_BYTES - 12 - 1;
        block.push(0x1f);
        block.push(b'z');
        block.extend_from_slice(&[1, 0]);
        let mut ext = rest - 4 - 15;
        while ext >= 255 {
            block.push(255);
            ext -= 255;
        }
        block.push(ext as u8);
        block.push(0x00);
        let mut out = [0u8; TILE_BYTES];
        decode_tile(&block, &mut out).expect("decodes");
        assert_eq!(&out[..12], b"ababababababab"[..12].as_ref());
        assert_eq!(out[12], b'z');
        assert!(out[13..].iter().all(|&b| b == b'z'));
    }

    #[test]
    fn corrupt_blocks_are_refused_without_panicking() {
        let good = encode_tile(&[5u8; TILE_BYTES]);
        let mut out = [0u8; TILE_BYTES];
        for cut in 0..good.len() {
            let _ = decode_tile(&good[..cut], &mut out);
        }
        assert_eq!(decode_tile(&[], &mut out), Err(TileLzError::Truncated));
        // Offset past the start.
        assert_eq!(
            decode_tile(&[0x10, 7, 9, 0, 0x00], &mut out),
            Err(TileLzError::BadOffset)
        );
        // Ends early.
        assert_eq!(decode_tile(&[0x10, 7], &mut out), Err(TileLzError::Short));
        for seed in 0..64 {
            let junk = noise(seed);
            let _ = decode_tile(&junk[..300 + usize::from(seed as u8)], &mut out);
        }
    }

    #[test]
    fn tiles_of_every_texture_round_trip() {
        // Runs of zeros, repeated rows, short repeats at every distance, and noise, mixed.
        let mut x = 12345u32;
        let mut next = move || {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            x >> 16
        };
        for round in 0..200 {
            let mut tile = std::vec![0u8; TILE_BYTES];
            let mut at = 0;
            while at < TILE_BYTES {
                let len = (next() as usize % 90 + 1).min(TILE_BYTES - at);
                match next() % 5 {
                    0 => {}
                    1 => tile[at..at + len].fill((next() & 15) as u8 * 0x11),
                    2 => {
                        for k in 0..len {
                            tile[at + k] = (next() & 0xff) as u8;
                        }
                    }
                    3 if at >= 32 => {
                        let back = [1usize, 2, 3, 4, 5, 7, 32][next() as usize % 7].min(at);
                        for k in 0..len {
                            tile[at + k] = tile[at + k - back];
                        }
                    }
                    _ => {
                        for k in 0..len {
                            tile[at + k] = if k % 7 < 3 { 0 } else { (next() & 3) as u8 };
                        }
                    }
                }
                at += len;
            }
            let block = encode_tile(&tile);
            let mut out = [0u8; TILE_BYTES];
            decode_tile(&block, &mut out).unwrap_or_else(|e| panic!("round {round}: {e:?}"));
            assert_eq!(&out[..], &tile[..], "round {round}");
        }
    }

    /// The parse as it was first written: every candidate offset measured byte by byte from
    /// every position, the 16 longest kept. [`encode_tile`] must write the same bytes.
    fn encode_tile_by_scan(tile: &[u8]) -> Vec<u8> {
        let n = tile.len();
        let extra = |n: usize| if n >= 15 { 1 + (n - 15) / 255 } else { 0 };
        let matches = |pos: usize| {
            let mut found: Vec<(usize, usize)> = Vec::new();
            for from in (0..pos).rev() {
                let mut length = 0;
                while pos + length < n && tile[from + length] == tile[pos + length] {
                    length += 1;
                }
                if length >= 4 {
                    found.push((length, pos - from));
                }
            }
            found.sort_by_key(|found| core::cmp::Reverse(found.0));
            found.truncate(16);
            found
        };
        let inf = usize::MAX / 2;
        let mut best = std::vec![inf; n + 1];
        let mut via = std::vec![(0, 0, 0); n + 1];
        best[0] = 0;
        for p in 0..n {
            for (length, offset) in matches(p) {
                for l in 4..=length {
                    let cost = best[p] + 3 + extra(l - 4);
                    if cost < best[p + l] {
                        best[p + l] = cost;
                        via[p + l] = (p, l, offset);
                    }
                }
            }
            if best[p] + 1 < best[p + 1] {
                best[p + 1] = best[p] + 1;
                via[p + 1] = (p, 0, 0);
            }
        }
        let mut seqs = Vec::new();
        let mut p = n;
        while p > 0 {
            let (from, l, offset) = via[p];
            if l != 0 {
                seqs.push((p, l, offset));
            }
            p = from;
        }
        seqs.reverse();
        let push_len = |out: &mut Vec<u8>, mut rest: usize| {
            while rest >= 255 {
                out.push(255);
                rest -= 255;
            }
            out.push(rest as u8);
        };
        let mut out = Vec::new();
        let mut cursor = 0;
        for (end, l, offset) in seqs {
            let start = end - l;
            let literals = start - cursor;
            out.push((literals.min(15) as u8) << 4 | (l - 4).min(15) as u8);
            if literals >= 15 {
                push_len(&mut out, literals - 15);
            }
            out.extend_from_slice(&tile[cursor..start]);
            out.extend_from_slice(&[offset as u8, (offset >> 8) as u8]);
            if l - 4 >= 15 {
                push_len(&mut out, l - 4 - 15);
            }
            cursor = end;
        }
        let literals = n - cursor;
        out.push((literals.min(15) as u8) << 4);
        if literals >= 15 {
            push_len(&mut out, literals - 15);
        }
        out.extend_from_slice(&tile[cursor..]);
        if out.len() >= TILE_BYTES {
            tile.to_vec()
        } else {
            out
        }
    }

    #[test]
    fn the_encoder_writes_what_the_byte_by_byte_parse_wrote() {
        // The reference is cubic on runs: a run of a few hundred bytes covers the case without
        // making this test slow.
        let mut run = noise(11);
        run[100..700].fill(0x33);
        let mut tiles: Vec<Vec<u8>> = std::vec![run, noise(11)];
        // Repeated rows of 32 bytes (a 64-texel 4-bit row), some rows changed.
        let row = noise(5);
        let mut rows = std::vec![0u8; TILE_BYTES];
        for (k, byte) in rows.iter_mut().enumerate() {
            *byte = if (k / 32) % 9 == 4 {
                (k * 7) as u8
            } else {
                row[k % 32]
            };
        }
        tiles.push(rows);
        // Short periods, runs and noise in stretches, as the round-trip test mixes them.
        let mut x = 777u32;
        let mut next = move || {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            x >> 16
        };
        for _ in 0..4 {
            let mut tile = std::vec![0u8; TILE_BYTES];
            let mut at = 0;
            while at < TILE_BYTES {
                let len = (next() as usize % 300 + 1).min(TILE_BYTES - at);
                match next() % 4 {
                    0 => tile[at..at + len].fill((next() & 15) as u8 * 0x11),
                    1 => tile[at..at + len]
                        .iter_mut()
                        .for_each(|b| *b = next() as u8),
                    2 if at >= 64 => {
                        let back = [1usize, 2, 3, 5, 32, 64][next() as usize % 6];
                        for k in 0..len {
                            tile[at + k] = tile[at + k - back];
                        }
                    }
                    _ => {}
                }
                at += len;
            }
            tiles.push(tile);
        }
        for (k, tile) in tiles.iter().enumerate() {
            assert_eq!(encode_tile(tile), encode_tile_by_scan(tile), "tile {k}");
        }
    }
}
