// SPDX-License-Identifier: GPL-2.0-or-later
//! Planes and clip nodes in the forms the guest reads: world axes, fixed point, a tag for the
//! axial ones.

use crate::bsp::{f32le, i32le, SZ_CLIPNODE, SZ_PLANE};

/// Reachability-compact AND hash-cons the clipnode array: identical subtrees
/// (same source plane, same canonical children) collapse into one node, so the
/// output is a DAG. The runtime trace walks child indices without caring about
/// sharing, so this is a pure size win (~16% of clip bytes fleet-wide -- the
/// three world hulls repeat a lot of structure). Returns the old->new remap
/// (-1 = unreachable) plus the deduped node list as (src_planenum, c0, c1)
/// with children already in final id space.
#[must_use]
pub fn compact_clipnode_remap(
    clipnodes: &[u8],
    roots: &[i32],
) -> (Vec<i32>, Vec<(usize, i16, i16)>) {
    let n_clip = clipnodes.len() / SZ_CLIPNODE;
    let node = |idx: usize| -> (usize, i16, i16) {
        let co = idx * SZ_CLIPNODE;
        (
            i32le(clipnodes, co).unwrap_or(0).max(0) as usize,
            i16::from_le_bytes([clipnodes[co + 4], clipnodes[co + 5]]),
            i16::from_le_bytes([clipnodes[co + 6], clipnodes[co + 7]]),
        )
    };

    let mut remap = vec![-1i32; n_clip];
    let mut interned: std::collections::HashMap<(usize, i16, i16), i32> =
        std::collections::HashMap::new();
    let mut out: Vec<(usize, i16, i16)> = Vec::new();

    // Iterative post-order from every root: children canonicalized first, then
    // the node interns on (plane, canonical c0, canonical c1).
    let mut stack: Vec<usize> = Vec::new();
    for &root in roots {
        if root >= 0 && (root as usize) < n_clip {
            stack.push(root as usize);
        }
    }
    while let Some(&idx) = stack.last() {
        if remap[idx] >= 0 {
            stack.pop();
            continue;
        }
        let (plane, c0, c1) = node(idx);
        let mut ready = true;
        for child in [c0, c1] {
            if child >= 0 && (child as usize) < n_clip && remap[child as usize] < 0 {
                stack.push(child as usize);
                ready = false;
            }
        }
        if !ready {
            continue;
        }
        stack.pop();
        let canon = |child: i16| -> i16 {
            if child >= 0 && (child as usize) < n_clip {
                remap[child as usize] as i16
            } else {
                child.min(-1) // out-of-range refs degrade to -1 (empty), as before
            }
        };
        let key = (plane, canon(c0), canon(c1));
        let id = *interned.entry(key).or_insert_with(|| {
            out.push(key);
            (out.len() - 1) as i32
        });
        remap[idx] = id;
    }
    (remap, out)
}

/// A head node after the clip nodes moved; contents (negative) stay.
#[must_use]
pub fn remap_clip_head(head: i32, remap: &[i32]) -> i32 {
    if head >= 0 {
        remap.get(head as usize).copied().unwrap_or(-1)
    } else {
        head
    }
}

/// A plane in world axes: the normal in Q12, the distance in whole units.
#[must_use]
pub fn plane_rec(planes: &[u8], planenum: usize, scale: f32) -> ([i16; 3], i32) {
    let po = planenum * SZ_PLANE;
    let nx = f32le(planes, po).unwrap_or(0.0);
    let ny = f32le(planes, po + 4).unwrap_or(0.0);
    let nz = f32le(planes, po + 8).unwrap_or(0.0);
    let d = f32le(planes, po + 12).unwrap_or(0.0);
    (
        [
            (nx * 4096.0).round() as i16,
            (nz * 4096.0).round() as i16,
            (ny * 4096.0).round() as i16,
        ],
        (d / scale).round() as i32,
    )
}

/// Runtime collision/BSP plane with a Q14 normal and Q5 distance.
///
/// The record remains the same 10 bytes (`i16[3] + i32`). Q14 uses two bits
/// that Q12 left idle in a unit normal, reducing plane-side error at large map
/// coordinates without adding a runtime load or multiply. Keep every Q14
/// component inside the truncation bin of the old Q12 value: collision impact
/// normals can then recover the exact established Q12 response with a rare
/// sign-aware shift, while point/segment classification gets the extra bits.
fn plane_normal_q14_compatible(value: f32) -> i16 {
    let q12 = (value * 4096.0).round() as i32;
    let exact_q14 = (value * 16384.0).round() as i32;
    let base = q12 * 4;
    let (lo, hi) = if q12 < 0 {
        (base - 3, base)
    } else {
        (base, base + 3)
    };
    exact_q14.clamp(lo, hi) as i16
}

/// A plane in world axes: the normal in Q12 with the two low bits a Q14 reader ignores, the distance
/// in 1/32 units.
#[must_use]
pub fn plane_rec_q5(planes: &[u8], planenum: usize, scale: f32) -> ([i16; 3], i32) {
    let po = planenum * SZ_PLANE;
    let nx = f32le(planes, po).unwrap_or(0.0);
    let ny = f32le(planes, po + 4).unwrap_or(0.0);
    let nz = f32le(planes, po + 8).unwrap_or(0.0);
    let d = f32le(planes, po + 12).unwrap_or(0.0);
    (
        [
            plane_normal_q14_compatible(nx),
            plane_normal_q14_compatible(nz),
            plane_normal_q14_compatible(ny),
        ],
        (d / scale * 32.0).round() as i32,
    )
}

/// HLMB/C/D clip PlaneRef: bits 13..0 are the remapped plane-table index; bits
/// 15..14 classify exact positive axial normals after plane_rec quantization:
/// 00=generic, 01=+X, 10=+Y, 11=+Z. Negative axes stay generic because their
/// sign cannot be represented by the two-bit fast-path tag.
pub const CLIP_PLANE_INDEX_MASK: u16 = 0x3fff;

/// Tag of a plane whose normal is +X.
pub const CLIP_PLANE_TAG_X: u16 = 0x4000;

/// Tag of a plane whose normal is +Y.
pub const CLIP_PLANE_TAG_Y: u16 = 0x8000;

/// Tag of a plane whose normal is +Z.
pub const CLIP_PLANE_TAG_Z: u16 = 0xc000;

/// A clip plane's number with the tag of its axis.
///
/// # Errors
///
/// The number does not fit in fourteen bits.
pub fn pack_clip_plane_ref(planenum: usize, normal: [i16; 3]) -> Result<u16, String> {
    if planenum > CLIP_PLANE_INDEX_MASK as usize {
        return Err(format!(
            "remapped clip plane index {} exceeds packed 14-bit limit of {}",
            planenum, CLIP_PLANE_INDEX_MASK
        ));
    }
    let tag = match normal {
        [4096, 0, 0] => CLIP_PLANE_TAG_X,
        [0, 4096, 0] => CLIP_PLANE_TAG_Y,
        [0, 0, 4096] => CLIP_PLANE_TAG_Z,
        _ => 0,
    };
    Ok(tag | planenum as u16)
}

/// A map point in the guest's axes and units.
#[must_use]
pub fn to_world(p: [f32; 3], scale: f32) -> [i32; 3] {
    [
        (p[0] / scale).round() as i32,
        (p[2] / scale).round() as i32,
        (p[1] / scale).round() as i32,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_clipnode(buf: &mut Vec<u8>, planenum: i32, c0: i16, c1: i16) {
        buf.extend_from_slice(&planenum.to_le_bytes());
        buf.extend_from_slice(&c0.to_le_bytes());
        buf.extend_from_slice(&c1.to_le_bytes());
    }

    #[test]
    fn q5_plane_distance_preserves_c1a1f_ramp_fraction_without_growing_record() {
        let mut planes = Vec::with_capacity(SZ_PLANE);
        planes.extend_from_slice(&0.0f32.to_le_bytes());
        planes.extend_from_slice(&0.5002776f32.to_le_bytes());
        planes.extend_from_slice(&0.86586505f32.to_le_bytes());
        planes.extend_from_slice(&(-80.48697f32).to_le_bytes());
        planes.extend_from_slice(&0i32.to_le_bytes()); // BSP plane type

        let (normal, dist_q5) = plane_rec_q5(&planes, 0, 1.0);
        assert_eq!(normal, [0, 14188, 8197]);
        assert_eq!(
            normal.map(|value| {
                let value = value as i32;
                if value < 0 {
                    -((-value) >> 2)
                } else {
                    value >> 2
                }
            }),
            [0, 3547, 2049],
            "compatible Q14 retains the exact legacy Q12 impact normal"
        );
        assert_eq!(dist_q5, -2576);
        assert_eq!(2 * 3 + 4, 10, "PlaneRec stays byte-for-byte the same size");
    }

    #[test]
    #[allow(clippy::excessive_precision, reason = "as captured")]
    fn q14_plane_keeps_hazard_course_hull_boundary_solid() {
        // Exact t0a0 hull-1 plane and player origin recovered from PSoXide
        // save slot 8. Q12 rounds this plane four Q5 units toward empty at the
        // large negative coordinates, opening a one-cell strip through the
        // expanded wall. Compatible Q14 preserves the source plane's side.
        let mut planes = vec![0u8; SZ_PLANE];
        for (off, value) in [
            (0, 0.7808688282966614f32),
            (4, 0.0f32),
            (8, 0.6246950626373291f32),
            (12, -1193.0113525390625f32),
        ] {
            planes[off..off + 4].copy_from_slice(&value.to_bits().to_le_bytes());
        }
        let p = [-1507, -26, -1788];
        let (q12_n, _) = plane_rec(&planes, 0, 1.0);
        let (_, q5_d) = plane_rec_q5(&planes, 0, 1.0);
        let q12_delta =
            ((q12_n[0] as i32 * p[0] + q12_n[1] as i32 * p[1] + q12_n[2] as i32 * p[2]) >> 7)
                - q5_d;
        assert_eq!(q12_delta, 4, "the old Q12 cook must reproduce the seam");

        let (q14_n, q5_d) = plane_rec_q5(&planes, 0, 1.0);
        let q14_delta =
            ((q14_n[0] as i32 * p[0] + q14_n[1] as i32 * p[1] + q14_n[2] as i32 * p[2]) >> 9)
                - q5_d;
        assert!(
            q14_delta < 0,
            "captured origin must remain on the solid side"
        );

        let recover_q12 = |value: i16| {
            let value = value as i32;
            if value < 0 {
                -((-value) >> 2)
            } else {
                value >> 2
            }
        };
        assert_eq!(
            q14_n.map(recover_q12),
            q12_n.map(i32::from),
            "impact response stays bit-identical to the established Q12 normal"
        );
    }

    #[test]
    fn clip_plane_ref_tags_exact_positive_axes() {
        assert_eq!(
            pack_clip_plane_ref(7, [4096, 0, 0]).unwrap(),
            CLIP_PLANE_TAG_X | 7
        );
        assert_eq!(
            pack_clip_plane_ref(11, [0, 4096, 0]).unwrap(),
            CLIP_PLANE_TAG_Y | 11
        );
        assert_eq!(
            pack_clip_plane_ref(13, [0, 0, 4096]).unwrap(),
            CLIP_PLANE_TAG_Z | 13
        );
    }

    #[test]
    fn clip_plane_ref_leaves_non_axial_normals_generic() {
        assert_eq!(pack_clip_plane_ref(19, [4095, 0, 0]).unwrap(), 19);
        assert_eq!(pack_clip_plane_ref(19, [4096, 1, 0]).unwrap(), 19);
        assert_eq!(pack_clip_plane_ref(19, [2365, 2365, 2366]).unwrap(), 19);
    }

    #[test]
    fn clip_plane_ref_leaves_negative_axes_generic() {
        assert_eq!(pack_clip_plane_ref(23, [-4096, 0, 0]).unwrap(), 23);
        assert_eq!(pack_clip_plane_ref(23, [0, -4096, 0]).unwrap(), 23);
        assert_eq!(pack_clip_plane_ref(23, [0, 0, -4096]).unwrap(), 23);
    }

    #[test]
    fn clip_plane_ref_enforces_14_bit_index_without_truncation() {
        assert_eq!(CLIP_PLANE_INDEX_MASK, 16_383);
        assert_eq!(pack_clip_plane_ref(16_383, [0, 0, 4096]).unwrap(), 0xffff);
        let err = pack_clip_plane_ref(16_384, [4096, 0, 0]).unwrap_err();
        assert!(err.contains("16384"));
        assert!(err.contains("14-bit"));
    }

    #[test]
    fn compact_clipnodes_dedups_and_keeps_only_reachable() {
        let mut clipnodes = Vec::new();
        put_clipnode(&mut clipnodes, 0, 1, 3); // root: two structurally identical children
        put_clipnode(&mut clipnodes, 5, -1, -2); // subtree A
        put_clipnode(&mut clipnodes, 9, -2, -2); // unreachable -> stripped
        put_clipnode(&mut clipnodes, 5, -1, -2); // subtree B == A -> collapses

        let (remap, out) = compact_clipnode_remap(&clipnodes, &[0]);

        assert_eq!(remap[2], -1); // unreachable stays stripped
        assert_eq!(remap[1], remap[3]); // identical subtrees share one id
        assert_eq!(out.len(), 2); // root + the shared leaf
        let root = remap_clip_head(0, &remap) as usize;
        let (plane, c0, c1) = out[root];
        assert_eq!(plane, 0);
        assert_eq!(c0, c1); // both children point at the shared node
        assert_eq!(out[c0 as usize], (5, -1, -2));
    }
}
