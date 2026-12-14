//! Version 6 and 7 `.psxanim` clips: per-joint keyed tracks.
//!
//! The layout is documented on [`psxed_format::animation::tracks`]. A clip holds
//! one rotation track (smallest-three quaternion keys) and one translation track
//! (variable-bit offsets) per joint. Every track is `segments + 1` evenly spaced
//! keys over the clip, with at most seven distinct segment counts per clip, so a
//! sample maps its playback position onto every rate once and each joint then
//! only indexes.
//!
//! Decoding is integer only: Q12 quaternion components, a 513 entry square root
//! table for the omitted component, Q8 interpolation, one renormalising step and
//! the usual quaternion to matrix products. The cooker calls the same functions
//! to prove its error budget, so what it measures is what ships.

use core::ptr;

use psx_gte::math::Vec3I32;
use psxed_format::animation::tracks as fmt;

use crate::{JointPose, ParseError};

/// `round(sqrt(n))` for the table builder.
const fn isqrt_round(n: u32) -> u32 {
    let lo = psx_math::int32::isqrt_u32(n);
    if n - lo * lo > lo {
        lo + 1
    } else {
        lo
    }
}

const fn build_sqrt_table() -> [u16; 514] {
    let mut table = [0u16; 514];
    let mut i = 0usize;
    while i <= 513 {
        table[i] = isqrt_round((i as u32) << 15) as u16;
        i += 1;
    }
    table
}

/// `round(sqrt(index << 15))`: the Q12 square root of a Q24 value sampled every
/// 2^15, one entry past the top so the interpolation of an exact 2^24 (the
/// identity rotation) has a neighbour. The omitted quaternion component is at least one half, so the argument
/// stays far from the steep start of the curve and one linear step is exact to
/// well under a Q12 unit.
pub const SQRT_TABLE: [u16; 514] = build_sqrt_table();

const MUL: [i32; 3] = [
    fmt::component_mul(0),
    fmt::component_mul(1),
    fmt::component_mul(2),
];

const RATE_TABLE_OFFSET: usize = psxed_format::AssetHeader::SIZE + 8;
const DESCRIPTORS_OFFSET: usize = RATE_TABLE_OFFSET + fmt::RATE_TABLE_SIZE;

/// Positions of one playback sample on every rate of a clip.
///
/// Entry [`fmt::RATE_CONSTANT`] is always `(0, 0)`, which is how a constant
/// track reads its only key.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct TrackPos {
    idx: [u16; 8],
    frac: [u16; 8],
}

impl TrackPos {
    /// All tracks at their first key.
    pub const ZERO: Self = Self {
        idx: [0; 8],
        frac: [0; 8],
    };

    /// Key index and Q8 fraction (`0..=256`) of rate `rate`.
    pub fn rate(&self, rate: usize) -> (u16, u16) {
        (self.idx[rate & 7], self.frac[rate & 7])
    }
}

/// A decoded rotation key: Q12 `[x, y, z, w]` and the omitted component index.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RotKey {
    /// Q12 quaternion components, x y z w.
    pub q: [i32; 4],
    /// Index of the component the key omitted.
    pub omitted: u8,
}

/// Validated view of a v6 or v7 payload. Built only by [`validate`], which
/// proves every unchecked read in this module stays inside `blob`.
#[derive(Copy, Clone, Debug)]
pub(crate) struct Tracks {
    blob: *const u8,
    joint_count: u16,
    key_area: usize,
    len: usize,
    translation_shift: u8,
    /// Offset of the v7 pivot table, 0 for a v6 clip.
    pivots: usize,
}

// SAFETY: `Tracks` is only a pointer to immutable cooked data owned by the
// caller's `'a` slice; it is never written through.
unsafe impl Send for Tracks {}
// SAFETY: as above, shared reads of immutable data.
unsafe impl Sync for Tracks {}

/// Check a v6 (`hierarchy` false) or v7 blob completely. On success every key
/// read the decoder can make lies inside `blob`, every v7 parent is a joint of
/// the clip and no parent chain loops.
pub(crate) fn validate(
    blob: &[u8],
    joint_count: u16,
    frame_count: u16,
    translation_shift: u8,
    hierarchy: bool,
) -> Result<Tracks, ParseError> {
    let bad = ParseError::InvalidAnimationLayout;
    if !(2..=fmt::MAX_FRAMES).contains(&frame_count) || translation_shift > 8 {
        return Err(bad);
    }
    let joints = joint_count as usize;
    if hierarchy && joints > fmt::MAX_JOINTS_V7 {
        return Err(bad);
    }
    let pivots = joints
        .checked_mul(fmt::DESCRIPTOR_SIZE)
        .and_then(|d| d.checked_add(DESCRIPTORS_OFFSET))
        .ok_or(ParseError::TableOverflow)?;
    let key_area = if hierarchy {
        pivots + fmt::pivot_table_size(joints)
    } else {
        pivots
    };
    if blob.len() < key_area + fmt::SLACK_BYTES {
        return Err(ParseError::Truncated);
    }
    let area_len = blob.len() - fmt::SLACK_BYTES - key_area;
    if area_len > fmt::MAX_KEY_AREA {
        return Err(bad);
    }
    let rate_count = blob[RATE_TABLE_OFFSET] as usize;
    if rate_count == 0 || rate_count > fmt::MAX_RATES {
        return Err(bad);
    }
    let mut segments = [0usize; 8];
    for (r, slot) in segments.iter_mut().enumerate().take(rate_count) {
        let s = crate::le::read_u16(blob, RATE_TABLE_OFFSET + 2 + r * 2) as usize;
        if s == 0 || s > frame_count as usize - 1 {
            return Err(bad);
        }
        *slot = s;
    }
    let keys_for = |rate: u8| -> Option<usize> {
        if rate == fmt::RATE_CONSTANT {
            Some(1)
        } else if (rate as usize) < rate_count {
            Some(segments[rate as usize] + 1)
        } else {
            None
        }
    };
    // Every read is a u32 at the key start plus a u16 four bytes on.
    let fits = |off: usize, keys: usize, stride: usize| -> bool {
        let last = off + (keys - 1) * stride;
        let end = off + keys * stride;
        end <= area_len && last + 6 <= area_len + fmt::SLACK_BYTES
    };
    for j in 0..joints {
        let d = DESCRIPTORS_OFFSET + j * fmt::DESCRIPTOR_SIZE;
        let rot_ctl = blob[d];
        let trans_ctl = blob[d + 1];
        let axis = crate::le::read_u16(blob, d + 2);
        let rot_off = crate::le::read_u16(blob, d + 4) as usize;
        let trans_off = crate::le::read_u16(blob, d + 6) as usize;
        let key_bytes = blob[d + 14] as usize;
        let size = (rot_ctl >> 3) & 3;
        if rot_ctl >> 5 != 0 || size > 2 || trans_ctl >> 7 != 0 || axis >> 15 != 0 {
            return Err(bad);
        }
        let rot_keys = keys_for(rot_ctl & 7).ok_or(bad)?;
        let trans_keys = keys_for(trans_ctl & 7).ok_or(bad)?;
        let (bx, by, bz) = (
            (axis & 31) as usize,
            ((axis >> 5) & 31) as usize,
            ((axis >> 10) & 31) as usize,
        );
        // The axis extraction needs b0 + b1 < 32 and each field below 32 bits.
        if bx > 15 || by > 15 || bz > 15 || key_bytes != (bx + by + bz).div_ceil(8) {
            return Err(bad);
        }
        if !fits(rot_off, rot_keys, fmt::rotation_key_bytes(size)) {
            return Err(bad);
        }
        if !fits(trans_off, trans_keys, key_bytes) {
            return Err(bad);
        }
        let parent = blob[d + 15] as usize;
        if parent > joints || (!hierarchy && parent != 0) {
            return Err(bad);
        }
    }
    if hierarchy {
        // Every chain must reach an absolute joint within `joints` steps.
        for j in 0..joints {
            let mut k = j;
            let mut steps = 0;
            loop {
                let parent = blob[DESCRIPTORS_OFFSET + k * fmt::DESCRIPTOR_SIZE + 15] as usize;
                if parent == 0 {
                    break;
                }
                k = parent - 1;
                steps += 1;
                if steps >= joints {
                    return Err(bad);
                }
            }
        }
    }
    Ok(Tracks {
        blob: blob.as_ptr(),
        joint_count,
        key_area,
        len: blob.len(),
        translation_shift,
        pivots: if hierarchy { pivots } else { 0 },
    })
}

/// Parent of `joint` in a v7 clip, or `None` when its translation is absolute
/// (every joint of a v6 clip).
///
/// # Safety
/// `tracks` must come from [`validate`] and `joint < joint_count`.
#[inline(always)]
pub(crate) unsafe fn parent(tracks: &Tracks, joint: usize) -> Option<usize> {
    // SAFETY: the descriptor of a validated joint is inside the blob.
    let byte = unsafe {
        *tracks
            .blob
            .add(DESCRIPTORS_OFFSET + joint * fmt::DESCRIPTOR_SIZE + 15)
    };
    if byte == 0 {
        None
    } else {
        Some(byte as usize - 1)
    }
}

/// `true` when `joint` is a joint of a v7 clip whose translation follows its
/// parent (sampling it needs the parent's pose).
#[inline(always)]
pub(crate) fn is_derived(tracks: &Tracks, joint: usize) -> bool {
    // SAFETY: the joint index is checked first.
    has_hierarchy(tracks)
        && joint < tracks.joint_count as usize
        && unsafe { parent(tracks, joint) }.is_some()
}

/// `true` when the clip is v7 (some translations follow their parents).
#[inline(always)]
pub(crate) fn has_hierarchy(tracks: &Tracks) -> bool {
    tracks.pivots != 0
}

/// `(R v) >> 12` per row with `R` applied as the renderer applies a pose
/// matrix (`matrix[col][row]`): what GTE MVMVA with no translation gives.
#[inline(always)]
pub fn rotate_pivot(m: &[[i16; 3]; 3], v: [i32; 3]) -> [i32; 3] {
    let row = |r: usize| {
        (i32::from(m[0][r]) * v[0] + i32::from(m[1][r]) * v[1] + i32::from(m[2][r]) * v[2]) >> 12
    };
    [row(0), row(1), row(2)]
}

/// [`rotate_pivot`] on the GTE on the console (the same integers: an `sf = 0`
/// MVMVA's MAC1..MAC3 are the exact row products, shifted here); it replaces
/// the rotation matrix (RT) the GTE holds. Elsewhere it is [`rotate_pivot`].
#[inline(always)]
fn rotate_pivot_gte(m: &[[i16; 3]; 3], v: [i32; 3]) -> [i32; 3] {
    #[cfg(target_arch = "mips")]
    {
        use psx_gte::math::{Mat3I16, Vec3I16};
        psx_gte::scene::load_rotation(&Mat3I16 {
            m: [
                [m[0][0], m[1][0], m[2][0]],
                [m[0][1], m[1][1], m[2][1]],
                [m[0][2], m[1][2], m[2][2]],
            ],
        });
        let r = psx_gte::scene::rotate_vector_unshifted_scheduled(Vec3I16::new(
            v[0] as i16,
            v[1] as i16,
            v[2] as i16,
        ));
        [r.x >> 12, r.y >> 12, r.z >> 12]
    }
    #[cfg(not(target_arch = "mips"))]
    {
        rotate_pivot(m, v)
    }
}

/// Turn `pose` (joint `joint`'s own rotation and residual) into its full pose
/// given its parent's decoded pose: `t = t_p + R_p p - R p + residual`. With
/// `gte` the products run on the GTE (console only; replaces its RT).
///
/// # Safety
/// `tracks` must come from [`validate`] for a v7 clip and `joint < joint_count`.
#[inline(always)]
pub(crate) unsafe fn derive(
    tracks: &Tracks,
    joint: usize,
    pose: &mut JointPose,
    parent: &JointPose,
    gte: bool,
) {
    // SAFETY: the pivot table of a validated v7 clip holds `joint_count`
    // pivots; `joint < joint_count`.
    let p = unsafe { tracks.blob.add(tracks.pivots + joint * fmt::PIVOT_SIZE) };
    // Shipping clips sit word aligned and the table starts on a word, so every
    // pivot is halfword aligned there; any other slice takes the byte reads.
    let pivot = if p as usize & 1 == 0 {
        // SAFETY: as above, six bytes at `p`, halfword aligned (just checked).
        unsafe {
            [
                i32::from(*p.cast::<i16>()),
                i32::from(*p.add(2).cast::<i16>()),
                i32::from(*p.add(4).cast::<i16>()),
            ]
        }
    } else {
        // SAFETY: as above, six bytes at `p`.
        unsafe {
            [
                i32::from(ptr::read_unaligned(p.cast::<i16>())),
                i32::from(ptr::read_unaligned(p.add(2).cast::<i16>())),
                i32::from(ptr::read_unaligned(p.add(4).cast::<i16>())),
            ]
        }
    };
    let (a, b) = if gte {
        (
            rotate_pivot_gte(&parent.matrix, pivot),
            rotate_pivot_gte(&pose.matrix, pivot),
        )
    } else {
        (
            rotate_pivot(&parent.matrix, pivot),
            rotate_pivot(&pose.matrix, pivot),
        )
    };
    pose.translation = Vec3I32::new(
        parent.translation.x + a[0] - b[0] + pose.translation.x,
        parent.translation.y + a[1] - b[1] + pose.translation.y,
        parent.translation.z + a[2] - b[2] + pose.translation.z,
    );
}

/// Map a playback position (Q8 source frames in `0..(frame_count - 1) << 8`) to
/// a key index and Q8 fraction on every rate.
pub(crate) fn track_pos(blob: &[u8], pos_q8: u32) -> TrackPos {
    let mut out = TrackPos::ZERO;
    let rate_count = blob[RATE_TABLE_OFFSET] as usize;
    let mut r = 0;
    while r < rate_count {
        let seg = u32::from(crate::le::read_u16(blob, RATE_TABLE_OFFSET + 2 + r * 2));
        let factor = u32::from(crate::le::read_u16(blob, RATE_TABLE_OFFSET + 16 + r * 2));
        // pos_q8 < 2^16 and factor <= 2^15 keep the product inside u32.
        let sp = (pos_q8 * factor) >> 15;
        let i = sp >> 8;
        if i >= seg {
            out.idx[r] = (seg - 1) as u16;
            out.frac[r] = 256;
        } else {
            out.idx[r] = i as u16;
            out.frac[r] = (sp & 255) as u16;
        }
        r += 1;
    }
    out
}

#[inline(always)]
unsafe fn read_u32(p: *const u8) -> u32 {
    // SAFETY: the caller keeps `p..p + 4` inside the validated blob.
    u32::from_le(unsafe { ptr::read_unaligned(p.cast::<u32>()) })
}

#[inline(always)]
unsafe fn read_u16(p: *const u8) -> u32 {
    // SAFETY: the caller keeps `p..p + 2` inside the validated blob.
    u32::from(u16::from_le(unsafe {
        ptr::read_unaligned(p.cast::<u16>())
    }))
}

// A size-zero quaternion fits in one word. Map its three unsigned
// fields to signed Q12 directly, including the most negative code.
// Keeping the table in clip-independent storage costs 2 KiB per game.
static COMPONENTS_10: [i16; 1024] = {
    let mut table = [0i16; 1024];
    let mut i = 0;
    while i < table.len() {
        let signed = ((i as i32) << 22) >> 22;
        table[i] = ((signed * MUL[0] + (1 << 13)) >> 14) as i16;
        i += 1;
    }
    table
};

// An outlined call here forces both quaternion samples to spill
// registers even when the whole rotation fits in a word.
#[inline(always)]
fn unpack_components(lo: u32, hi: u32, size: u32) -> (i32, i32, i32) {
    let bits = 10 + 2 * size;
    let mask = (1u32 << bits) - 1;
    let sh1 = 2 + bits;
    let sh2 = 2 + 2 * bits;
    let sign = 32 - bits;
    let c0 = (lo >> 2) & mask;
    let c1 = (lo >> sh1) & mask;
    let c2 = ((lo >> sh2) | (hi << (32 - sh2))) & mask;
    let mul = MUL[size as usize];
    let dq = |c: u32| -> i32 {
        let signed = ((c << sign) as i32) >> sign;
        (signed * mul + (1 << 13)) >> 14
    };
    (dq(c0), dq(c1), dq(c2))
}

/// Decode one rotation key. Needs six readable bytes at `p`.
///
/// # Safety
/// `p..p + 6` must be readable.
#[inline(always)]
unsafe fn decode_rot(p: *const u8, size: u32) -> RotKey {
    // SAFETY: forwarded from the caller. Key streams may be unaligned.
    let lo = unsafe { read_u32(p) };
    let (a, b, c) = if size == 0 {
        let dq = |code: u32| i32::from(COMPONENTS_10[(code & 1023) as usize]);
        (dq(lo >> 2), dq(lo >> 12), dq(lo >> 22))
    } else {
        // SAFETY: the validated key window includes the two trailing bytes.
        let hi = unsafe { read_u16(p.add(4)) };
        unpack_components(lo, hi, size)
    };
    let r = (1i32 << 24) - (a * a + b * b + c * c);
    let r = if r < 0 { 0 } else { r };
    let i = (r >> 15) as usize;
    let t0 = i32::from(SQRT_TABLE[i]);
    let t1 = i32::from(SQRT_TABLE[i + 1]);
    let w = t0 + (((t1 - t0) * (r & 0x7fff)) >> 15);
    let omitted = (lo & 3) as u8;
    let q = match omitted {
        0 => [w, a, b, c],
        1 => [a, w, b, c],
        2 => [a, b, w, c],
        _ => [a, b, c, w],
    };
    RotKey { q, omitted }
}

/// Matrix of the quaternion `a` blended towards `b` by `frac / 256`.
#[inline(always)]
fn rotation_matrix(a: RotKey, b: Option<RotKey>, frac: i32) -> [[i16; 3]; 3] {
    let mut q = a.q;
    let mut renorm = false;
    if let Some(b) = b {
        let mut bq = b.q;
        // Canonical keys keep their largest component positive, so two keys that
        // agree on it can only be on one hemisphere unless they are far apart.
        // When it differs, check the dot product and take the short way round.
        if a.omitted != b.omitted
            && a.q[0] * bq[0] + a.q[1] * bq[1] + a.q[2] * bq[2] + a.q[3] * bq[3] < 0
        {
            bq = [-bq[0], -bq[1], -bq[2], -bq[3]];
        }
        q = [
            a.q[0] + (((bq[0] - a.q[0]) * frac) >> 8),
            a.q[1] + (((bq[1] - a.q[1]) * frac) >> 8),
            a.q[2] + (((bq[2] - a.q[2]) * frac) >> 8),
            a.q[3] + (((bq[3] - a.q[3]) * frac) >> 8),
        ];
        renorm = frac != 0 && frac != 256;
    }
    crate::quat::to_matrix(q, renorm)
}

/// Decode a translation key into three axis codes.
///
/// # Safety
/// `p..p + 6` must be readable.
#[inline(always)]
unsafe fn decode_trans_codes(p: *const u8, axis: u32) -> [i32; 3] {
    // SAFETY: forwarded from the caller.
    let lo = unsafe { read_u32(p) };
    // SAFETY: forwarded from the caller.
    let hi = unsafe { read_u16(p.add(4)) };
    let (b0, b1, b2) = (axis & 31, (axis >> 5) & 31, (axis >> 10) & 31);
    let (m0, m1, m2) = ((1u32 << b0) - 1, (1u32 << b1) - 1, (1u32 << b2) - 1);
    let sh = b0 + b1;
    let c0 = lo & m0;
    let c1 = (lo >> b0) & m1;
    // `<< (31 - sh) << 1` keeps the shift below 32 even when sh == 0.
    let c2 = ((lo >> sh) | ((hi << (31 - sh)) << 1)) & m2;
    [c0 as i32, c1 as i32, c2 as i32]
}

/// Evaluate the pose of joint `joint` at the positions in `pos`.
///
/// # Safety
/// `tracks` must come from [`validate`] and `joint < joint_count`.
#[inline(never)] // One guest decoder saves 4,960 bytes in Gallery.
pub(crate) unsafe fn joint_pose(tracks: &Tracks, joint: usize, pos: &TrackPos) -> JointPose {
    debug_assert!(joint < tracks.joint_count as usize);
    // SAFETY: `joint < joint_count`, so the 16 byte descriptor is inside the
    // blob `validate` measured.
    let d = unsafe {
        tracks
            .blob
            .add(DESCRIPTORS_OFFSET + joint * fmt::DESCRIPTOR_SIZE)
    };
    // SAFETY: the descriptor is 16 readable bytes.
    let w0 = unsafe { read_u32(d) };
    // SAFETY: as above.
    let w1 = unsafe { read_u32(d.add(4)) };
    // SAFETY: as above.
    let w2 = unsafe { read_u32(d.add(8)) };
    // SAFETY: as above.
    let w3 = unsafe { read_u32(d.add(12)) };
    let rot_rate = (w0 & 7) as usize;
    let size = (w0 >> 3) & 3;
    let rot_off = (w1 & 0xffff) as usize;
    // SAFETY: `validate` proved offsets, key counts and strides stay inside the
    // key area plus its slack, for every index `track_pos` can produce.
    let area = unsafe { tracks.blob.add(tracks.key_area) };

    let (ri, rf) = (pos.idx[rot_rate] as usize, i32::from(pos.frac[rot_rate]));
    let stride = fmt::rotation_key_bytes(size as u8);
    // Debug builds (the corruption tests) check every window against the blob.
    debug_assert!(
        tracks.key_area + rot_off + (ri + usize::from(rf != 0)) * stride + 6 <= tracks.len
    );
    // SAFETY: key `ri` of the rotation track starts inside the validated range.
    let ka = unsafe { decode_rot(area.add(rot_off + ri * stride), size) };
    let matrix = if rf == 0 {
        rotation_matrix(ka, None, 0)
    } else {
        // SAFETY: a non zero fraction implies `ri + 1` is a key of the track.
        let kb = unsafe { decode_rot(area.add(rot_off + (ri + 1) * stride), size) };
        rotation_matrix(ka, Some(kb), rf)
    };

    // SAFETY: same validated joint and positions as the rotation sample.
    let translation = unsafe { sample_translation(tracks, pos, w0, w1, w2, w3) };
    JointPose {
        matrix,
        translation,
    }
}

/// Translation shared by full poses and translation-only queries.
///
/// # Safety
/// The four words must describe a validated joint in `tracks` and `pos`
/// must have been computed for this clip.
#[inline(always)]
unsafe fn sample_translation(
    tracks: &Tracks,
    pos: &TrackPos,
    w0: u32,
    w1: u32,
    w2: u32,
    w3: u32,
) -> Vec3I32 {
    let min = [
        (w2 as i16) as i32,
        ((w2 >> 16) as i16) as i32,
        (w3 as i16) as i32,
    ];
    let shift = u32::from(tracks.translation_shift);
    let axis = w0 >> 16;
    // With zero bits on all three axes the codes are always zero, even
    // on a multi-key track. The minima are the complete translation.
    if axis == 0 {
        return Vec3I32::new(min[0] << shift, min[1] << shift, min[2] << shift);
    }
    let trans_rate = ((w0 >> 8) & 7) as usize;
    let step = (w0 >> 11) & 15;
    let trans_off = (w1 >> 16) as usize;
    let key_bytes = (w3 >> 16) & 0xff;
    // SAFETY: validate checked the key area and all descriptor offsets.
    let area = unsafe { tracks.blob.add(tracks.key_area) };
    let (ti, tf) = (
        pos.idx[trans_rate] as usize,
        i32::from(pos.frac[trans_rate]),
    );
    let kb = key_bytes as usize;
    debug_assert!(tracks.key_area + trans_off + (ti + usize::from(tf != 0)) * kb + 6 <= tracks.len);
    // SAFETY: as for the rotation track.
    let ca = unsafe { decode_trans_codes(area.add(trans_off + ti * kb), axis) };
    let mut t = [
        min[0] + (ca[0] << step),
        min[1] + (ca[1] << step),
        min[2] + (ca[2] << step),
    ];
    if tf != 0 {
        // SAFETY: a non zero fraction implies `ti + 1` is a key of the track.
        let cb = unsafe { decode_trans_codes(area.add(trans_off + (ti + 1) * kb), axis) };
        for a in 0..3 {
            let b = min[a] + (cb[a] << step);
            t[a] += ((b - t[a]) * tf) >> 8;
        }
    }
    Vec3I32::new(t[0] << shift, t[1] << shift, t[2] << shift)
}

/// The translation track of joint `joint` at `pos`, model units: what
/// [`joint_pose`] returns as the translation, with no rotation decode. For a
/// derived v7 joint this is its residual, not its translation.
///
/// # Safety
/// `tracks` must come from [`validate`] and `joint < joint_count`.
#[inline]
pub(crate) unsafe fn joint_translation(tracks: &Tracks, joint: usize, pos: &TrackPos) -> Vec3I32 {
    debug_assert!(joint < tracks.joint_count as usize);
    // SAFETY: `joint < joint_count`, so the 16 byte descriptor is inside the
    // blob `validate` measured.
    let d = unsafe {
        tracks
            .blob
            .add(DESCRIPTORS_OFFSET + joint * fmt::DESCRIPTOR_SIZE)
    };
    // SAFETY: the descriptor is 16 readable bytes.
    let w0 = unsafe { read_u32(d) };
    // SAFETY: as above.
    let w1 = unsafe { read_u32(d.add(4)) };
    // SAFETY: as above.
    let w2 = unsafe { read_u32(d.add(8)) };
    // SAFETY: as above.
    let w3 = unsafe { read_u32(d.add(12)) };
    // SAFETY: the descriptor and position satisfy the caller's contract.
    unsafe { sample_translation(tracks, pos, w0, w1, w2, w3) }
}

/// Safe single-key helpers the cooker uses to search and verify tracks with the
/// exact decoder.
pub mod host {
    use super::*;

    /// Decode a rotation key from the first six bytes of `key`.
    pub fn decode_rotation_key(key: &[u8; 6], size_code: u8) -> RotKey {
        // SAFETY: `key` is exactly six readable bytes.
        unsafe { decode_rot(key.as_ptr(), u32::from(size_code.min(2))) }
    }

    /// Matrix of `a` blended towards `b` by `frac / 256` (`0..=256`).
    pub fn blend_rotation(a: RotKey, b: Option<RotKey>, frac: i32) -> [[i16; 3]; 3] {
        rotation_matrix(a, b, frac)
    }

    /// Decode a translation key's three axis codes from six bytes.
    pub fn decode_translation_codes(key: &[u8; 6], axis_bits: u16) -> [i32; 3] {
        // SAFETY: `key` is exactly six readable bytes.
        unsafe { decode_trans_codes(key.as_ptr(), u32::from(axis_bits)) }
    }

    /// Key index and fraction of a playback position, as the sampler computes
    /// them for a clip of `frame_count` frames with `segments` segments.
    pub fn locate(segments: u16, frame_count: u16, pos_q8: u32) -> (u16, u16) {
        let factor = ((u32::from(segments) << 15) + (u32::from(frame_count) - 1) / 2)
            / (u32::from(frame_count) - 1);
        let sp = (pos_q8 * factor) >> 15;
        let i = sp >> 8;
        if i >= u32::from(segments) {
            (segments - 1, 256)
        } else {
            (i as u16, (sp & 255) as u16)
        }
    }

    /// The Q15 factor stored in the rate table for a segment count.
    pub fn rate_factor(segments: u16, frame_count: u16) -> u16 {
        (((u32::from(segments) << 15) + (u32::from(frame_count) - 1) / 2)
            / (u32::from(frame_count) - 1)) as u16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_rotations_match_variable_width_decoder() {
        // Sweep each ten-bit field through all codes, with different
        // neighbours, all omitted slots and all word alignments.
        for code in 0..1024u32 {
            let fields =
                (code << 2) | (((code * 13 + 511) & 1023) << 12) | (((code * 37 + 1) & 1023) << 22);
            for omitted in 0..4 {
                let word = fields | omitted;
                let (x, y, z) = unpack_components(word, 0, 0);
                for pad in 0..4 {
                    let mut bytes = [0xa5; 9];
                    bytes[pad..pad + 4].copy_from_slice(&word.to_le_bytes());
                    let key = host::decode_rotation_key(bytes[pad..pad + 6].try_into().unwrap(), 0);
                    assert_eq!(key.omitted, omitted as u8);
                    let mut stored = [x, y, z].into_iter();
                    for (index, value) in key.q.into_iter().enumerate() {
                        if index != omitted as usize {
                            assert_eq!(Some(value), stored.next());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn translation_uses_axis_widths_independently_of_rate() {
        let keys = DESCRIPTORS_OFFSET + fmt::DESCRIPTOR_SIZE;
        let mut blob = [0u8; DESCRIPTORS_OFFSET + fmt::DESCRIPTOR_SIZE + 16 + fmt::SLACK_BYTES];
        blob[RATE_TABLE_OFFSET] = 1;
        blob[RATE_TABLE_OFFSET + 2] = 1;
        let d = DESCRIPTORS_OFFSET;
        blob[d + 6] = 12;
        blob[d + 8..d + 14].copy_from_slice(&[0xfe, 0xff, 3, 0, 0xfc, 0xff]);
        // A zero-width track may point at nonzero data from another track.
        blob[keys + 12] = 3;
        blob[keys + 13] = 7;
        let mut pos = TrackPos::ZERO;
        pos.frac[0] = 128;
        for (width, expected) in [(0, -8), (3, 12)] {
            blob[d + 2] = width;
            blob[d + 14] = u8::from(width != 0);
            let tracks = validate(&blob, 1, 2, 2, false).unwrap();
            // SAFETY: joint zero exists and rate zero has two keys.
            let (full, translation) = unsafe {
                (
                    joint_pose(&tracks, 0, &pos),
                    joint_translation(&tracks, 0, &pos),
                )
            };
            assert_eq!(translation, Vec3I32::new(expected, 12, -16));
            assert_eq!(full.translation, translation);
        }
    }
}
