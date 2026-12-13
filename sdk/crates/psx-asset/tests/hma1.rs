//! HMA1 validation check.
//!
//! The decoder reads keys without bounds checks, so `Model::new` must prove
//! every read in bounds for every playback position before it hands out a
//! model. These tests build a small blob by hand, decode it, and confirm that
//! truncation and damaged tables are rejected rather than trusted.

use psx_asset::hma1::{Affine, Model, CLIP_PACKED};

const N_BONES: usize = 2;
/// Segments of the keyed rate-0 track: keys at five source frames.
const SEGMENTS: u16 = 4;

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// Byte offsets of the fields the damage tests poke.
struct Layout {
    parents: usize,
    clip_table: usize,
    flags: usize,
    segments: usize,
    rot_key_bytes: usize,
    /// One past the last byte any position can read.
    last_read: usize,
}

/// Two bones, one clip. Bone 0 is a root with a keyed 8-bit rotation track
/// on rate 0 and the bind translation; bone 1 is its child with a single
/// 8-bit rotation key and a per-clip translation.
fn build_blob() -> (Vec<u8>, Layout) {
    build_blob_keys(false)
}

/// [`build_blob`] with bone 0's rotation keys in the packed form (mode bit 7):
/// the same values, fields of 3, 3, 0 and 0 bits, keys 6 bits apart.
/// `rot_key_bytes` then points at the low byte of its width word, and the
/// clip carries [`CLIP_PACKED`].
fn build_blob_keys(packed: bool) -> (Vec<u8>, Layout) {
    let mut out = Vec::new();
    put_u16(&mut out, N_BONES as u16);
    put_u16(&mut out, 1); // clips
    let parents = out.len();
    out.extend_from_slice(&[0xff, 0]);
    // bind translations, Q2
    for v in [0i16, 0, 0, 4, 8, 12] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    while out.len() % 4 != 0 {
        out.push(0);
    }
    let clip_table = out.len();
    let clip = clip_table + 4;
    out.extend_from_slice(&(clip as u32).to_le_bytes());

    // clip header: n_int, flags, qfmt, seg[7], factor_q15[7]
    put_u16(&mut out, SEGMENTS);
    let flags = out.len();
    out.extend_from_slice(&[if packed { CLIP_PACKED } else { 0 }, 3]);
    let segments = out.len();
    put_u16(&mut out, SEGMENTS);
    for _ in 1..7 {
        put_u16(&mut out, 0);
    }
    for _ in 0..7 {
        put_u16(&mut out, 0x7fff); // ~1.0: one key per source frame
    }
    // modes: rotation rate in bits 0..2 (7 = one key), translation code in
    // bits 3..5 (7 = bind, 6 = one per-clip value), bit 6 = 12-bit keys
    out.extend_from_slice(&[(7 << 3) | if packed { 0x80 } else { 0 }, 7 | (6 << 3)]);
    while out.len() % 2 != 0 {
        out.push(0);
    }

    // bone 0: i8 base, key bytes, pad, then SEGMENTS + 1 two-byte keys
    out.extend_from_slice(&[0, 0, 0, 127]);
    let rot_key_bytes = out.len();
    if packed {
        out.extend_from_slice(&[0x33, 0]);
        let mut bits = 0u64;
        for k in 0..=SEGMENTS as u64 {
            bits |= (k | k << 3) << (6 * k);
        }
        out.extend_from_slice(&bits.to_le_bytes()[..4]);
    } else {
        out.extend_from_slice(&[2, 0]);
        for k in 0..=SEGMENTS {
            out.extend_from_slice(&[k as u8 * 0x11, 0x00]);
        }
    }
    let keyed_end = out.len();
    // bone 1: one 8-bit key (identity), then a per-clip translation
    out.extend_from_slice(&[0, 0, 0, 127]);
    for v in [16i16, 0, -16] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    let last_read = out.len();
    // The last keyed read of bone 0 is a word load at its last key.
    assert!(keyed_end + 2 <= last_read);
    // the cooker pads four readable bytes past the last key
    out.extend_from_slice(&[0; 4]);
    (
        out,
        Layout {
            parents,
            clip_table,
            flags,
            segments,
            rot_key_bytes,
            last_read,
        },
    )
}

fn new(bytes: Vec<u8>) -> Option<Model> {
    // Packed clips require an even base. A byte allocation only guarantees alignment 1.
    Model::new(at_offset(&bytes, 0))
}

#[test]
fn decodes_a_minimal_blob_at_any_position() {
    let model = new(build_blob().0).expect("well-formed blob");
    assert_eq!(model.bone_count(), N_BONES);
    assert_eq!(model.clip_count(), 1);
    assert_eq!(model.clip_intervals(0), SEGMENTS as u32);

    let mut out = [Affine::ZERO; N_BONES];
    // Past the end and past the last clip both clamp instead of reading on.
    for (clip, pos) in [(0, 0), (0, 300), (0, 4 * 256), (0, 100_000), (9, 50)] {
        model.decode(clip, pos, &mut out);
        // The child composes onto the root: its translation is the parent's
        // plus its own rotated offset, never garbage from past the blob.
        assert!(out[1].t.iter().all(|t| t.abs() < 64), "{:?}", out[1].t);
    }

    // A scratch buffer too small for the bones is left alone.
    let mut short = [Affine::ZERO; 1];
    model.decode(0, 0, &mut short);
    assert_eq!(short[0].t, [0; 3]);
}

#[test]
fn rejects_blobs_that_would_read_past_their_end() {
    let (blob, at) = build_blob();
    // Dropping the cooker's padding is fine as long as every read still fits.
    assert!(new(blob[..at.last_read].to_vec()).is_some());
    for cut in [
        at.last_read - 1,
        at.rot_key_bytes + 4,
        at.clip_table + 2,
        3,
        0,
    ] {
        assert!(new(blob[..cut].to_vec()).is_none(), "cut at {cut}");
    }

    // More segments than the track stores keys for.
    let mut long_track = blob.clone();
    long_track[at.segments..at.segments + 2].copy_from_slice(&200u16.to_le_bytes());
    assert!(new(long_track).is_none());

    // Wider keys than the 8-bit format packs.
    let mut wide_keys = blob.clone();
    wide_keys[at.rot_key_bytes] = 9;
    assert!(new(wide_keys).is_none());

    // A clip offset pointing outside the blob.
    let mut bad_clip = blob.clone();
    bad_clip[at.clip_table..at.clip_table + 4].copy_from_slice(&0xffff_fff0u32.to_le_bytes());
    assert!(new(bad_clip).is_none());

    // A child listed before its parent: the decoder composes parents first.
    let mut bad_parent = blob.clone();
    bad_parent[at.parents] = 1;
    assert!(new(bad_parent).is_none());

    // No clips at all.
    let mut no_clips = blob;
    no_clips[2..4].copy_from_slice(&0u16.to_le_bytes());
    assert!(new(no_clips).is_none());
}

#[test]
fn validates_each_clip_and_rejects_extreme_lengths() {
    for packed in [false, true] {
        let (mut blob, at) = build_blob_keys(packed);
        let offset = at.clip_table + 8;
        blob.splice(
            at.clip_table..at.clip_table + 4,
            (offset as u32).to_le_bytes().repeat(2),
        );
        blob[2..4].copy_from_slice(&2u16.to_le_bytes());
        assert!(new(blob.clone()).is_some());
        for bad in [blob.len() as u32 - 1, blob.len() as u32, u32::MAX] {
            let mut damaged = blob.clone();
            damaged[at.clip_table + 4..offset].copy_from_slice(&bad.to_le_bytes());
            assert!(new(damaged).is_none());
        }
        blob[at.segments + 4..at.segments + 6].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(new(blob).is_none());
    }
}

/// Validation itself must never read out of bounds or panic, whatever the
/// bytes: flip every byte of a valid blob through a spread of values.
#[test]
fn validation_survives_arbitrary_damage() {
    let (blob, _) = build_blob();
    for i in 0..blob.len() {
        for v in [0u8, 1, 0x7f, 0x80, 0xfe, 0xff] {
            let mut damaged = blob.clone();
            damaged[i] = v;
            let _ = new(damaged);
        }
    }
}

/// The decoder derives its field width from the key-byte count in the blob
/// (`(1 << (2 * key_bytes)) - 1`), which would overflow its 32-bit shifts for a
/// wide count. Validation must reject every count above four, and a model it
/// accepts must decode cleanly at any realistic position. (The blob here is
/// sized for two-byte keys, so wider counts that fit the shifts are rejected
/// too, for running off its end.)
#[test]
fn every_key_byte_count_is_either_rejected_or_decodes_without_overflow() {
    let (blob, at) = build_blob();
    let mut accepted = 0;
    for key_bytes in 0..=255u8 {
        let mut damaged = blob.clone();
        damaged[at.rot_key_bytes] = key_bytes;
        let Some(model) = new(damaged) else {
            continue;
        };
        assert!(key_bytes <= 4, "{key_bytes} key bytes must be rejected");
        accepted += 1;
        let mut out = [Affine::ZERO; N_BONES];
        for pos in [0, 1, 255, 256, 4 * 256, 100_000, 131_076, 131_077, u32::MAX] {
            model.decode(0, pos, &mut out);
        }
    }
    // The two-byte blob itself is among the accepted counts.
    assert!(accepted >= 1);
}

#[test]
fn both_decoders_hold_the_final_pose_past_the_product_boundary() {
    for packed in [false, true] {
        let model = new(build_blob_keys(packed).0).expect("well-formed blob");
        let mut tail = [Affine::ZERO; N_BONES];
        model.decode(0, (u32::from(SEGMENTS) + 1) * 256, &mut tail);
        for pos in [131_076, 131_077, u32::MAX] {
            let mut out = [Affine::ZERO; N_BONES];
            model.decode(0, pos, &mut out);
            for k in 0..N_BONES {
                assert_eq!(out[k].r, tail[k].r, "packed={packed} pos={pos} bone={k}");
                assert_eq!(out[k].t, tail[k].t, "packed={packed} pos={pos} bone={k}");
            }
        }
    }
}

#[test]
fn packed_keys_decode_like_range_reduced_keys() {
    let plain = new(build_blob().0).expect("well-formed blob");
    let packed = new(build_blob_keys(true).0).expect("well-formed packed blob");
    let (mut a, mut b) = ([Affine::ZERO; N_BONES], [Affine::ZERO; N_BONES]);
    for pos in 0..=(SEGMENTS as u32 + 2) * 256 {
        plain.decode(0, pos, &mut a);
        packed.decode(0, pos, &mut b);
        for k in 0..N_BONES {
            assert_eq!(a[k].r, b[k].r, "pos {pos} bone {k}");
            assert_eq!(a[k].t, b[k].t, "pos {pos} bone {k}");
        }
    }
}

#[test]
fn packed_keys_are_rejected_when_too_wide_or_cut_short() {
    let (blob, at) = build_blob_keys(true);
    assert!(new(blob[..at.last_read].to_vec()).is_some());
    for cut in [at.last_read - 1, at.rot_key_bytes + 4, at.rot_key_bytes + 1] {
        assert!(new(blob[..cut].to_vec()).is_none(), "cut at {cut}");
    }
    // An 8-bit key field wider than 8 bits, and fields past one word.
    for widths in [0x0009u16, 0x8888, 0x0f0f] {
        let mut wide = blob.clone();
        wide[at.rot_key_bytes..at.rot_key_bytes + 2].copy_from_slice(&widths.to_le_bytes());
        assert!(new(wide).is_none(), "widths {widths:#x}");
    }
    for i in 0..blob.len() {
        for v in [0u8, 1, 0x7f, 0x80, 0xfe, 0xff] {
            let mut damaged = blob.clone();
            damaged[i] = v;
            if let Some(model) = new(damaged) {
                let mut out = [Affine::ZERO; N_BONES];
                for pos in [0, 255, 4 * 256, 5 * 256] {
                    model.decode(0, pos, &mut out);
                }
            }
        }
    }
}

#[test]
fn only_a_flagged_clip_may_hold_packed_keys() {
    let (mut blob, at) = build_blob_keys(true);
    blob[at.flags] &= !CLIP_PACKED;
    assert!(new(blob).is_none());
}

#[test]
fn a_flagged_clip_may_not_hold_range_reduced_keys() {
    // The cooker packs every keyed 8-bit rotation of a flagged clip, so the
    // flagged decoder has no range-reduced path and the check refuses one.
    let (mut plain, at) = build_blob();
    plain[at.flags] |= CLIP_PACKED;
    assert!(new(plain).is_none());
}

/// `blob` copied `skip` bytes into a leaked halfword buffer (an even address).
fn at_offset(blob: &[u8], skip: usize) -> &'static [u8] {
    let words: &'static mut [u16] = Box::leak(vec![0u16; blob.len() / 2 + 2].into_boxed_slice());
    // SAFETY: the same memory, viewed as bytes.
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), words.len() * 2)
    };
    bytes[skip..skip + blob.len()].copy_from_slice(blob);
    &bytes[skip..skip + blob.len()]
}

#[test]
fn a_packed_clip_needs_an_even_address() {
    let (blob, _) = build_blob_keys(true);
    assert!(Model::new(at_offset(&blob, 0)).is_some());
    assert!(Model::new(at_offset(&blob, 1)).is_none());
    // An unpacked clip may sit anywhere, as before.
    let (plain, _) = build_blob();
    assert!(Model::new(at_offset(&plain, 1)).is_some());
}
