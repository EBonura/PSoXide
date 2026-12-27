// SPDX-License-Identifier: GPL-2.0-or-later
use super::{compress_hc, decompress, hlzc_frame};
use crate::{decompress_hlzc_in_place, fnv1a32};
use alloc::vec;
use alloc::vec::Vec;

fn pseudo(n: usize, seed: u32, alphabet: u32) -> Vec<u8> {
    let mut s = seed;
    (0..n)
        .map(|_| {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((s >> 24) % alphabet) as u8
        })
        .collect()
}

fn round_trip(data: &[u8]) -> usize {
    let z = compress_hc(data);
    assert_eq!(
        decompress(&z, data.len()).as_deref(),
        Some(data),
        "len {}",
        data.len()
    );
    z.len()
}

#[test]
fn empty_and_tiny() {
    assert_eq!(compress_hc(&[]), vec![0]);
    for n in 0..40 {
        round_trip(&vec![7u8; n]);
        round_trip(&pseudo(n, n as u32, 256));
    }
}

#[test]
fn repeats_compress() {
    assert!(round_trip(&vec![0u8; 100_000]) < 500);
    let pattern: Vec<u8> = (0..3000).map(|i| (i % 7) as u8).collect();
    assert!(round_trip(&pattern) < 100);
}

#[test]
fn mixed_inputs_round_trip() {
    for (n, seed, alpha) in [
        (70_000, 1, 4),
        (70_000, 2, 256),
        (200_000, 3, 2),
        (1000, 4, 16),
    ] {
        round_trip(&pseudo(n, seed, alpha));
    }
    // Matches beyond the 64 KB window must not be used.
    let mut far = pseudo(1000, 9, 256);
    far.extend(pseudo(70_000, 10, 256));
    far.extend_from_slice(&far.clone()[..1000]);
    round_trip(&far);
}

#[test]
fn rejects_malformed() {
    assert!(decompress(&[], 0).is_none());
    assert!(decompress(&[0x10], 1).is_none());
    let z = compress_hc(&pseudo(500, 5, 3));
    assert!(decompress(&z, 499).is_none());
    assert!(decompress(&z[..z.len() - 1], 500).is_none());
}

/// `pseudo` inputs (length, seed, alphabet) and their block's length and hash.
type Golden = ((usize, u32, u32), (usize, u32));
const GOLDEN: [Golden; 6] = [
    ((0, 1, 2), (1, 0x050c_5d1f)),
    ((13, 1, 2), (14, 0xce63_58e0)),
    ((1000, 4, 16), (998, 0x160e_579b)),
    ((70_000, 1, 4), (28_361, 0x935a_4cbc)),
    ((70_000, 2, 256), (70_276, 0x987d_48ca)),
    ((200_000, 3, 2), (37_944, 0x37b5_8809)),
];
/// The same of the block of [`records`].
const GOLDEN_RECORDS: (usize, u32) = (73_401, 0x2272_87c3);

/// The blocks are the ones Half-Life's `hl-lz4hc` and Hollow Knight's `hk-lz4` wrote before this
/// module replaced them: length and FNV-1a of each, recorded from those two crates.
#[test]
fn blocks_match_the_games_former_encoders() {
    for ((n, seed, alphabet), expected) in GOLDEN {
        let block = compress_hc(&pseudo(n, seed, alphabet));
        assert_eq!(
            (block.len(), fnv1a32(&block)),
            expected,
            "{n} {seed} {alphabet}"
        );
    }
    let block = compress_hc(&records());
    assert_eq!((block.len(), fnv1a32(&block)), GOLDEN_RECORDS);
}

/// Structured data as a cook writes it: 12-byte records that drift, repeat and change type.
fn records() -> Vec<u8> {
    let mut out = Vec::new();
    for i in 0..9000u32 {
        out.extend_from_slice(&((i / 3 * 7) as u16).to_le_bytes());
        out.extend_from_slice(&((i % 97 * 13) as u16).to_le_bytes());
        out.extend_from_slice(&(0x8000_0000 | (i / 64) << 8 | (i & 3)).to_le_bytes());
        out.extend_from_slice(&(i.wrapping_mul(2_654_435_761) >> 27).to_le_bytes());
    }
    out
}

#[test]
fn a_frame_decodes_in_place_on_the_console_side() {
    let raw = records();
    let framed = hlzc_frame(&raw).unwrap();
    let mut arena = vec![0u8; raw.len() + framed.len()];
    arena[..framed.len()].copy_from_slice(&framed);
    assert_eq!(
        decompress_hlzc_in_place(&mut arena, framed.len()),
        Some(raw.len())
    );
    assert_eq!(&arena[..raw.len()], &raw[..]);
}

#[test]
fn data_that_does_not_shrink_has_no_frame() {
    assert!(hlzc_frame(&[]).is_none());
    assert!(hlzc_frame(&pseudo(5000, 3, 256)).is_none());
}
