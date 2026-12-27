// SPDX-License-Identifier: GPL-2.0-or-later
//! Studio models: bone matrices, baked frames and how far they are from the original motion, the
//! packed vertex, normal and clip forms, and a mesh cut down to the guest's limit.

use std::collections::BTreeMap;

/// A rotation in rows, and a translation.
pub type Mat34 = ([[f32; 3]; 3], [f32; 3]);

/// Default (viewmodel) vertex precision. Enemies/NPCs cook at a coarser scale
/// (see ENEMY_VERTEX_LOCAL_SCALE) since they are viewed at distance: lower scale
/// shrinks i8 deltas + the base, halving model RAM with no visible loss.
pub const MDL_VERTEX_LOCAL_SCALE: i32 = 8;

/// The Q12 factor from a model's vertex units to world units.
#[must_use]
pub fn mdl_local_to_world_q12(vertex_scale: i32) -> u16 {
    (4096 / vertex_scale.max(1)) as u16
}

/// ClipRec keeps its original four bytes. Actor cooks never use more than 16
/// baked poses per clip, so the high byte of frame_count stores the low eight
/// bits of the source duration in 100 ms monster-think quanta. The unused high
/// bit of first_frame stores duration bit 8, extending the range to 51.1 s for
/// long set-piece clips such as loader/rampwalk without growing resident data.
pub const MDL_CLIP_FRAME_COUNT_MASK: u16 = 0x00ff;

/// The bits of a clip's first word that hold its first frame.
pub const MDL_CLIP_FIRST_FRAME_MASK: u16 = 0x7fff;

/// The bit of a clip's first word that holds the ninth bit of its hold time.
pub const MDL_CLIP_DURATION_EXT_BIT: u16 = 0x8000;

/// Longest hold time a clip can state.
pub const MDL_CLIP_MAX_HOLD_QUANTA: u16 = 0x01ff;

/// Affine map from the controller-free mouth bone to its full-open transform,
/// expressed in cooked model coordinates ([HL x,z,y], scaled vertex units).
#[must_use]
pub fn mdl_mouth_relative_xform(closed: &Mat34, open: &Mat34, vertex_scale: i32) -> Mat34 {
    // Studio bone matrices contain rotations only, so inverse(closed.R) is its
    // transpose. A = open.R * closed.R^-1; t = open.t - A * closed.t.
    let mut a = [[0.0f32; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            a[r][c] = open.0[r][0] * closed.0[c][0]
                + open.0[r][1] * closed.0[c][1]
                + open.0[r][2] * closed.0[c][2];
        }
    }
    let t = [
        open.1[0] - (a[0][0] * closed.1[0] + a[0][1] * closed.1[1] + a[0][2] * closed.1[2]),
        open.1[1] - (a[1][0] * closed.1[0] + a[1][1] * closed.1[1] + a[1][2] * closed.1[2]),
        open.1[2] - (a[2][0] * closed.1[0] + a[2][1] * closed.1[1] + a[2][2] * closed.1[2]),
    ];
    let p = [0usize, 2, 1];
    let mut cooked_a = [[0.0f32; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            cooked_a[r][c] = a[p[r]][p[c]];
        }
    }
    (
        cooked_a,
        [
            t[0] * vertex_scale as f32,
            t[2] * vertex_scale as f32,
            t[1] * vertex_scale as f32,
        ],
    )
}

/// A bone matrix for a model moved up by `shift`.
pub fn mdl_adjust_xform_for_floor_shift(xform: &mut Mat34, shift: i16) {
    // floor_anchor maps p -> p+s, s=(0,-shift,0). For p'=p+s the same
    // controller is A*p' + (t+s-A*s).
    let s = [0.0f32, -(shift as f32), 0.0f32];
    for r in 0..3 {
        let as_r = xform.0[r][0] * s[0] + xform.0[r][1] * s[1] + xform.0[r][2] * s[2];
        xform.1[r] += s[r] - as_r;
    }
}

/// Writes the mouth's matrix: nine Q12 cells and a translation.
pub fn append_mouth_xform(out: &mut Vec<u8>, xform: &Mat34) {
    for row in xform.0 {
        for value in row {
            let q12 = (value * 4096.0)
                .round()
                .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
            out.extend_from_slice(&q12.to_le_bytes());
        }
    }
    for value in xform.1 {
        let q = value.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        out.extend_from_slice(&q.to_le_bytes());
    }
}

/// A vertex in its bone's space, in world axes.
#[must_use]
pub fn mdl_bone_local_vertex(vertex: [f32; 3], scale: i32) -> [i16; 3] {
    [
        quantize_mdl_coord(vertex[0], scale),
        quantize_mdl_coord(vertex[2], scale),
        quantize_mdl_coord(vertex[1], scale),
    ]
}

/// Convert an already hierarchy-composed GoldSrc bone matrix into cooked PS1
/// coordinates. `floor_shift` is in cooked coordinates and matches the exact
/// translation removed from the corresponding reference vertex frame.
fn hmd8_q11_code(value: i16) -> i16 {
    let value = value as i32;
    let rounded = if value >= 0 {
        (value + 1) / 2
    } else {
        (value - 1) / 2
    }
    .clamp(-2048, 2046);
    if (4096 - value).abs() < (rounded * 2 - value).abs() {
        2047
    } else {
        rounded as i16
    }
}

/// A 12-bit rotation cell back in Q12.
#[must_use]
pub fn hmd8_q11_decode(code: i16) -> i16 {
    if code == 2047 {
        4096
    } else {
        code << 1
    }
}

/// Writes a bone's matrix in twenty bytes: nine 12-bit cells and a translation.
pub fn append_hmd8_bone_xform(out: &mut Vec<u8>, xform: &Mat34, scale: i32, floor_shift: i16) {
    let permutation = [0usize, 2, 1];
    let mut rotation = [0u16; 9];
    for row in 0..3 {
        for column in 0..3 {
            let q12 = (xform.0[permutation[row]][permutation[column]] * 4096.0)
                .round()
                .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
            rotation[row * 3 + column] = hmd8_q11_code(q12) as u16 & 0x0fff;
        }
    }
    for pair in 0..4 {
        let a = rotation[pair * 2];
        let b = rotation[pair * 2 + 1];
        out.push(a as u8);
        out.push(((a >> 8) as u8 & 0x0f) | ((b as u8 & 0x0f) << 4));
        out.push((b >> 4) as u8);
    }
    out.push(rotation[8] as u8);
    out.push((rotation[8] >> 8) as u8 & 0x0f);
    let translation = [
        quantize_mdl_coord(xform.1[0], scale),
        (quantize_mdl_coord(xform.1[2], scale) as i32 - floor_shift as i32)
            .clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        quantize_mdl_coord(xform.1[1], scale),
    ];
    for value in translation {
        out.extend_from_slice(&value.to_le_bytes());
    }
}

/// How many frames of a sequence are baked.
#[must_use]
pub fn mdl_baked_frame_count(
    animindex: usize,
    numframes: usize,
    max_frames: usize,
    looping: bool,
) -> usize {
    if animindex == 0 {
        return 1;
    }
    // GoldSrc loop sequences include a duplicate terminal pose. It must not
    // consume a second baked slot when the whole cycle fits under the cap.
    let distinct = if looping {
        numframes.saturating_sub(1).max(1)
    } else {
        numframes.max(1)
    };
    distinct.min(max_frames).max(1)
}

/// Score one source pose against the piecewise-linear reconstruction produced
/// by the currently retained frames. Root translation is removed exactly as in
/// the audit metric, so selection spends scarce palettes on silhouette/limb
/// motion rather than authored travel that belongs to the entity path.
fn mdl_pose_frame_error_score(
    source: &[Vec<[i16; 3]>],
    sample_frames: &[usize],
    looping: bool,
    frame: usize,
) -> (i64, i64) {
    if source.is_empty() || sample_frames.is_empty() || source[0].is_empty() {
        return (0, 0);
    }
    let cycle_len = if looping && source.len() > 1 {
        source.len() - 1
    } else {
        source.len()
    };
    if frame >= cycle_len || cycle_len == 0 {
        return (0, 0);
    }
    let (left_sample, right_sample, left_pos, right_pos, frame_pos) = if sample_frames.len() == 1 {
        (0, 0, sample_frames[0], sample_frames[0], frame)
    } else if looping {
        let mut left = sample_frames.len() - 1;
        for (index, &position) in sample_frames.iter().enumerate() {
            if position <= frame {
                left = index;
            } else {
                break;
            }
        }
        let right = (left + 1) % sample_frames.len();
        let left_pos = sample_frames[left];
        let right_pos = if right == 0 {
            sample_frames[0] + cycle_len
        } else {
            sample_frames[right]
        };
        let frame_pos = if frame < left_pos {
            frame + cycle_len
        } else {
            frame
        };
        (left, right, left_pos, right_pos, frame_pos)
    } else {
        let mut left = 0usize;
        while left + 1 < sample_frames.len() && sample_frames[left + 1] <= frame {
            left += 1;
        }
        let right = (left + 1).min(sample_frames.len() - 1);
        (
            left,
            right,
            sample_frames[left],
            sample_frames[right],
            frame,
        )
    };
    let denominator = right_pos.saturating_sub(left_pos).max(1);
    let frac16 = frame_pos.saturating_sub(left_pos).saturating_mul(16) / denominator;
    let a = &source[sample_frames[left_sample].min(source.len() - 1)];
    let b = &source[sample_frames[right_sample].min(source.len() - 1)];
    let exact = &source[frame];
    let count = exact.len().min(a.len()).min(b.len());
    if count == 0 {
        return (0, 0);
    }
    let mut mean = [0i64; 3];
    for vertex in 0..count {
        for axis in 0..3 {
            let reconstructed = a[vertex][axis] as i32
                + (((b[vertex][axis] as i32 - a[vertex][axis] as i32) * frac16 as i32) >> 4);
            mean[axis] += exact[vertex][axis] as i64 - reconstructed as i64;
        }
    }
    for axis in &mut mean {
        *axis /= count as i64;
    }
    let mut squared_sum = 0i64;
    let mut max_squared = 0i64;
    for vertex in 0..count {
        let mut vertex_squared = 0i64;
        for axis in 0..3 {
            let reconstructed = a[vertex][axis] as i32
                + (((b[vertex][axis] as i32 - a[vertex][axis] as i32) * frac16 as i32) >> 4);
            let error = exact[vertex][axis] as i64 - reconstructed as i64 - mean[axis];
            vertex_squared += error * error;
        }
        squared_sum += vertex_squared;
        max_squared = max_squared.max(vertex_squared);
    }
    (max_squared, squared_sum)
}

/// Greedily retain the source pose that the current reconstruction misses by
/// the most. Endpoints are mandatory for one-shots; loops retain pose zero and
/// close cyclically. When a clip is exactly linear, the widest temporal gap is
/// split so selection remains well distributed and deterministic.
#[must_use]
pub fn mdl_motion_sample_frames(
    source: &[Vec<[i16; 3]>],
    budget: usize,
    looping: bool,
) -> Vec<usize> {
    let distinct = if looping {
        source.len().saturating_sub(1).max(1)
    } else {
        source.len().max(1)
    };
    let budget = budget.clamp(1, distinct);
    let mut samples = vec![0usize];
    if !looping && budget > 1 && distinct > 1 {
        samples.push(distinct - 1);
    }
    while samples.len() < budget {
        samples.sort_unstable();
        let mut best = None::<(i64, i64, usize, usize)>;
        for candidate in 0..distinct {
            if samples.binary_search(&candidate).is_ok() {
                continue;
            }
            let (max_squared, squared_sum) =
                mdl_pose_frame_error_score(source, &samples, looping, candidate);
            let gap = samples
                .iter()
                .map(|&sample| {
                    let direct = candidate.abs_diff(sample);
                    if looping {
                        direct.min(distinct - direct)
                    } else {
                        direct
                    }
                })
                .min()
                .unwrap_or(0);
            let score = (max_squared, squared_sum, gap, usize::MAX - candidate);
            if best.is_none_or(|current| score > current) {
                best = Some(score);
            }
        }
        let Some((_, _, _, reverse_candidate)) = best else {
            break;
        };
        samples.push(usize::MAX - reverse_candidate);
    }
    samples.sort_unstable();
    samples
}

/// Where in its sequence a source frame is, 0 to 255.
#[must_use]
pub fn mdl_source_phase(source_frame: usize, numframes: usize, looping: bool) -> u8 {
    if numframes <= 1 {
        return 0;
    }
    if looping {
        let cycle = numframes - 1;
        (source_frame.saturating_mul(256) / cycle.max(1)).min(255) as u8
    } else {
        (source_frame.saturating_mul(255) / (numframes - 1)).min(255) as u8
    }
}

/// Translation-invariant vertex error for the exact uniform reconstruction
/// the PS1 can perform between retained poses. Global root motion/floor
/// anchoring is removed per source pose so the score measures limb/silhouette
/// loss rather than authored travel.
#[must_use]
pub fn mdl_pose_reconstruction_error(
    source: &[Vec<[i16; 3]>],
    sample_frames: &[usize],
    looping: bool,
    vertex_scale: i32,
) -> (f64, f64) {
    if source.is_empty() || sample_frames.is_empty() || source[0].is_empty() {
        return (0.0, 0.0);
    }
    let cycle_len = if looping && source.len() > 1 {
        source.len() - 1
    } else {
        source.len()
    };
    if cycle_len == 0 {
        return (0.0, 0.0);
    }
    let mut squared_sum = 0f64;
    let mut component_count = 0usize;
    let mut max_squared = 0i64;
    for frame in 0..cycle_len {
        let (left_sample, right_sample, left_pos, right_pos) = if sample_frames.len() == 1 {
            (0, 0, sample_frames[0], sample_frames[0])
        } else if looping {
            let mut left = sample_frames.len() - 1;
            for (index, &position) in sample_frames.iter().enumerate() {
                if position <= frame {
                    left = index;
                } else {
                    break;
                }
            }
            let right = (left + 1) % sample_frames.len();
            let left_pos = sample_frames[left];
            let right_pos = if right == 0 {
                sample_frames[0] + cycle_len
            } else {
                sample_frames[right]
            };
            let frame_pos = if frame < left_pos {
                frame + cycle_len
            } else {
                frame
            };
            (left, right, left_pos, right_pos.max(frame_pos))
        } else {
            let mut left = 0usize;
            while left + 1 < sample_frames.len() && sample_frames[left + 1] <= frame {
                left += 1;
            }
            let right = (left + 1).min(sample_frames.len() - 1);
            (left, right, sample_frames[left], sample_frames[right])
        };
        let frame_pos = if looping && frame < left_pos {
            frame + cycle_len
        } else {
            frame
        };
        let denominator = right_pos.saturating_sub(left_pos).max(1);
        let frac16 = frame_pos.saturating_sub(left_pos).saturating_mul(16) / denominator;
        let a = &source[sample_frames[left_sample].min(source.len() - 1)];
        let b = &source[sample_frames[right_sample].min(source.len() - 1)];
        let exact = &source[frame];
        let count = exact.len().min(a.len()).min(b.len());
        if count == 0 {
            continue;
        }
        let mut mean = [0i64; 3];
        for vertex in 0..count {
            for axis in 0..3 {
                let reconstructed = a[vertex][axis] as i32
                    + (((b[vertex][axis] as i32 - a[vertex][axis] as i32) * frac16 as i32) >> 4);
                mean[axis] += exact[vertex][axis] as i64 - reconstructed as i64;
            }
        }
        for axis in &mut mean {
            *axis /= count as i64;
        }
        for vertex in 0..count {
            let mut vertex_squared = 0i64;
            for axis in 0..3 {
                let reconstructed = a[vertex][axis] as i32
                    + (((b[vertex][axis] as i32 - a[vertex][axis] as i32) * frac16 as i32) >> 4);
                let error = exact[vertex][axis] as i64 - reconstructed as i64 - mean[axis];
                vertex_squared += error * error;
                squared_sum += (error * error) as f64;
                component_count += 1;
            }
            max_squared = max_squared.max(vertex_squared);
        }
    }
    let scale = vertex_scale.max(1) as f64;
    (
        (squared_sum / component_count.max(1) as f64).sqrt() / scale,
        (max_squared as f64).sqrt() / scale,
    )
}

/// A clip's two words: first frame, frame count and hold time.
#[must_use]
pub fn mdl_pack_clip(first_frame: u16, frame_count: u16, hold_quanta: u16) -> (u16, u16) {
    debug_assert_eq!(first_frame & !MDL_CLIP_FIRST_FRAME_MASK, 0);
    debug_assert!(frame_count > 0 && frame_count <= MDL_CLIP_FRAME_COUNT_MASK);
    debug_assert!(hold_quanta <= MDL_CLIP_MAX_HOLD_QUANTA);
    let packed_first = (first_frame & MDL_CLIP_FIRST_FRAME_MASK)
        | if hold_quanta & 0x0100 != 0 {
            MDL_CLIP_DURATION_EXT_BIT
        } else {
            0
        };
    let packed_count = (frame_count & MDL_CLIP_FRAME_COUNT_MASK) | ((hold_quanta & 0x00ff) << 8);
    (packed_first, packed_count)
}

/// A coordinate in vertex units.
#[must_use]
pub fn quantize_mdl_coord(v: f32, scale: i32) -> i16 {
    (v * scale as f32)
        .round()
        .clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

/// A triangle's normal, 127 long; zero when it has no area.
#[must_use]
pub fn mdl_face_normal_i8(base: &[[i16; 3]], a: u16, b: u16, c: u16) -> [i8; 3] {
    let Some(va) = base.get(a as usize).copied() else {
        return [0; 3];
    };
    let Some(vb) = base.get(b as usize).copied() else {
        return [0; 3];
    };
    let Some(vc) = base.get(c as usize).copied() else {
        return [0; 3];
    };
    let ux = vb[0] as f64 - va[0] as f64;
    let uy = vb[1] as f64 - va[1] as f64;
    let uz = vb[2] as f64 - va[2] as f64;
    let vx = vc[0] as f64 - va[0] as f64;
    let vy = vc[1] as f64 - va[1] as f64;
    let vz = vc[2] as f64 - va[2] as f64;
    let nx = uy * vz - uz * vy;
    let ny = uz * vx - ux * vz;
    let nz = ux * vy - uy * vx;
    let len = (nx * nx + ny * ny + nz * nz).sqrt();
    if len <= 0.0001 {
        return [0; 3];
    }
    [
        (nx * 127.0 / len).round().clamp(-127.0, 127.0) as i8,
        (ny * 127.0 / len).round().clamp(-127.0, 127.0) as i8,
        (nz * 127.0 / len).round().clamp(-127.0, 127.0) as i8,
    ]
}

/// Signed 5:5:5 unit normal for the HMD8 triangle pad. Viewmodels never use
/// body masks, so preserving a direction here is free in both disc and RAM.
/// Fifteen levels per hemisphere are enough for flat PS1 lighting while the
/// HMD8 full-normal flag keeps i8 normals for actors that request them.
#[must_use]
pub fn mdl_pack_normal_555(n: [i8; 3]) -> u16 {
    let q5 = |v: i8| -> u16 {
        let scaled = v as i32 * 15;
        let rounded = (scaled + if scaled < 0 { -63 } else { 63 }) / 127;
        (rounded.clamp(-15, 15) as i16 as u16) & 0x1f
    };
    q5(n[0]) | (q5(n[1]) << 5) | (q5(n[2]) << 10)
}

/// A mesh with fewer vertices than the one it came from, and the same triangles in the same order.
#[non_exhaustive]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SimplifiedMdlMesh {
    /// Vertices of every frame.
    pub frames: Vec<Vec<[i16; 3]>>,
    /// The new vertex of each old one.
    pub remap: Vec<usize>,
    /// The bone of each vertex.
    pub bones: Vec<usize>,
    /// Three vertices a triangle.
    pub tri_idx: Vec<u16>,
    /// The texture of each triangle.
    pub tri_tex: Vec<u16>,
    /// Three texel pairs a triangle.
    pub tri_uv: Vec<u8>,
    /// The normal of each triangle.
    pub tri_norm: Vec<[i8; 3]>,
    /// The grid the vertices were merged on, 0 for none.
    pub grid_size: u32,
}

fn rounded_i16_mean(sum: i64, count: i64) -> i16 {
    debug_assert!(count > 0);
    let mean = if sum < 0 {
        -((-sum + count / 2) / count)
    } else {
        (sum + count / 2) / count
    };
    mean.clamp(i16::MIN as i64, i16::MAX as i64) as i16
}

fn mdl_triangle_is_degenerate(frame: &[[i16; 3]], idx: [u16; 3]) -> bool {
    if idx[0] == idx[1] || idx[1] == idx[2] || idx[2] == idx[0] {
        return true;
    }
    let (Some(a), Some(b), Some(c)) = (
        frame.get(idx[0] as usize),
        frame.get(idx[1] as usize),
        frame.get(idx[2] as usize),
    ) else {
        return true;
    };
    let u = [
        b[0] as i64 - a[0] as i64,
        b[1] as i64 - a[1] as i64,
        b[2] as i64 - a[2] as i64,
    ];
    let v = [
        c[0] as i64 - a[0] as i64,
        c[1] as i64 - a[1] as i64,
        c[2] as i64 - a[2] as i64,
    ];
    let cross = [
        u[1] * v[2] - u[2] * v[1],
        u[2] * v[0] - u[0] * v[2],
        u[0] * v[1] - u[1] * v[0],
    ];
    cross == [0; 3]
}

/// `VM_BASE` scaled by `VM_SCALE`: the held model's view rotation maps a model
/// (x,y,z) to view (-z,-y,x) and is the same every frame. `VM_VIEW_SHIFT` is in
/// world units and reaches the runtime multiplied by the model's local scale.
/// Keep these three in step with `game/src/main.rs`; the eye margin below is
/// what makes a drift there harmless rather than a hole in the weapon.
const VM_VIEW_SCALE: i64 = 5;

const VM_VIEW_SHIFT_WORLD: [i64; 3] = [30, 30, 40];

/// How far the cull assumes the eye could move relative to the authored
/// placement, in local units. `viewmodel_offset` is a screen-space draw offset
/// rather than a camera move, so nothing at runtime consumes this today: it
/// exists so retuning VM_SCALE or VM_VIEW_SHIFT cannot silently uncover a
/// triangle the cook already deleted. It costs about three points of yield.
const VM_CULL_EYE_MARGIN: i64 = 64;

/// A viewmodel is camera-locked, so whether a triangle faces the camera is a
/// property of the baked pose alone. Report the triangles that face away in
/// every pose: the runtime's per-triangle cross product rejects those before it
/// builds a packet, so they are pure RAM and load cost. Triangle 0's texture is
/// the two-sided sleeve the runtime never culls, which is why `tri_tex` is
/// consulted here.
///
/// This deliberately answers only "could this ever be front-facing", not "could
/// this ever be visible". The larger prize is triangles that face the camera and
/// are then covered by the weapon itself, but deciding that needs the engine's
/// exact projection and fill rule; a host reimplementation that is subtly wrong
/// punches holes through the model.
#[must_use]
pub fn viewmodel_never_front_facing(
    frames: &[Vec<[i16; 3]>],
    tri_idx: &[u16],
    tri_tex: &[u16],
    vertex_scale: i32,
) -> Vec<bool> {
    let n_tris = tri_idx.len() / 3;
    let shift = VM_VIEW_SHIFT_WORLD.map(|axis| axis * vertex_scale.max(1) as i64);
    // The margin is authored in scale-8 units; keep its world size.
    let margin = VM_CULL_EYE_MARGIN * vertex_scale.max(1) as i64 / MDL_VERTEX_LOCAL_SCALE as i64;
    let mut never = vec![true; n_tris];
    for frame in frames {
        for tri in 0..n_tris {
            if !never[tri] || tri_tex.get(tri) == Some(&0) {
                never[tri] = false;
                continue;
            }
            let corner = |k: usize| -> Option<[i64; 3]> {
                let v = *frame.get(tri_idx[tri * 3 + k] as usize)?;
                Some([v[0] as i64, v[1] as i64, v[2] as i64])
            };
            let (Some(a), Some(b), Some(c)) = (corner(0), corner(1), corner(2)) else {
                never[tri] = false;
                continue;
            };
            for dx in [-margin, 0, margin] {
                for dy in [-margin, 0, margin] {
                    for dz in [-margin, 0, margin] {
                        let eye = [shift[0] + dx, shift[1] + dy, shift[2] + dz];
                        let view = |p: [i64; 3]| {
                            [
                                -p[2] * VM_VIEW_SCALE + eye[0],
                                -p[1] * VM_VIEW_SCALE + eye[1],
                                p[0] * VM_VIEW_SCALE + eye[2],
                            ]
                        };
                        let (va, vb, vc) = (view(a), view(b), view(c));
                        let u = [vb[0] - va[0], vb[1] - va[1], vb[2] - va[2]];
                        let w = [vc[0] - va[0], vc[1] - va[1], vc[2] - va[2]];
                        let normal = [
                            u[1] * w[2] - u[2] * w[1],
                            u[2] * w[0] - u[0] * w[2],
                            u[0] * w[1] - u[1] * w[0],
                        ];
                        if normal[0] * va[0] + normal[1] * va[1] + normal[2] * va[2] < 0 {
                            never[tri] = false;
                        }
                    }
                }
            }
        }
    }
    never
}

/// Reduce an oversized baked studio mesh without mixing vertices controlled by
/// different bones. The smallest integer cell size that meets `target` is
/// selected from frame zero. Cells are relative to the model minimum so a cell
/// larger than its span deterministically converges to one cluster per bone.
///
/// The stable original-vertex walk assigns cluster indices, then the same map
/// averages every baked frame. Triangle corner metadata remains per-corner;
/// triangles collapsed by welding are removed and normals are regenerated from
/// the simplified base frame. Inputs at or below `target` are exact no-ops.
///
/// # Panics
///
/// There is no frame, a frame does not hold every vertex, or `target` is zero.
#[must_use]
pub fn simplify_mdl_animated_mesh(
    frames: &[Vec<[i16; 3]>],
    vbone: &[usize],
    tri_idx: &[u16],
    tri_tex: &[u16],
    tri_uv: &[u8],
    tri_norm: &[[i8; 3]],
    target: usize,
) -> SimplifiedMdlMesh {
    assert!(target > 0 && target <= u16::MAX as usize);
    let nverts = vbone.len();
    assert!(!frames.is_empty(), "studio model has no baked frames");
    for frame in frames {
        assert_eq!(frame.len(), nverts, "studio frame vertex count changed");
    }
    assert_eq!(tri_idx.len() % 3, 0, "studio triangle index tail");
    let ntris = tri_idx.len() / 3;
    assert_eq!(tri_tex.len(), ntris, "studio texture metadata drift");
    assert_eq!(tri_uv.len(), ntris * 6, "studio UV metadata drift");
    assert_eq!(tri_norm.len(), ntris, "studio normal metadata drift");

    if nverts <= target {
        return SimplifiedMdlMesh {
            frames: frames.to_vec(),
            remap: (0..nverts).collect(),
            bones: vbone.to_vec(),
            tri_idx: tri_idx.to_vec(),
            tri_tex: tri_tex.to_vec(),
            tri_uv: tri_uv.to_vec(),
            tri_norm: tri_norm.to_vec(),
            grid_size: 0,
        };
    }

    let mut used_bones = vbone.to_vec();
    used_bones.sort_unstable();
    used_bones.dedup();
    assert!(
        used_bones.len() <= target,
        "bone-safe studio target is smaller than the used bone count"
    );

    let base = &frames[0];
    let mut mins = [i16::MAX; 3];
    for v in base {
        for axis in 0..3 {
            mins[axis] = mins[axis].min(v[axis]);
        }
    }

    let mut grid_size = 1u32;
    let (remap, nclusters) = loop {
        let mut cluster_for_key: BTreeMap<(usize, u32, u32, u32), usize> = BTreeMap::new();
        let mut remap = Vec::with_capacity(nverts);
        for (vi, v) in base.iter().enumerate() {
            let key = (
                vbone[vi],
                (v[0] as i32 - mins[0] as i32) as u32 / grid_size,
                (v[1] as i32 - mins[1] as i32) as u32 / grid_size,
                (v[2] as i32 - mins[2] as i32) as u32 / grid_size,
            );
            let next = cluster_for_key.len();
            let cluster = *cluster_for_key.entry(key).or_insert(next);
            remap.push(cluster);
        }
        if cluster_for_key.len() <= target {
            break (remap, cluster_for_key.len());
        }
        // Oversized studio meshes are rare and small enough that testing each
        // integer grid is cheap at cook time. Doubling here made the loader
        // jump from 1,114 vertices straight down to 553 even though a grid of
        // 37 reaches the 960-vertex target with nearly twice the detail.
        grid_size = grid_size
            .checked_add(1)
            .expect("studio simplification grid overflow");
    };
    assert!(nclusters <= target);

    let mut counts = vec![0i64; nclusters];
    for &cluster in &remap {
        counts[cluster] += 1;
    }
    let mut simplified_frames = Vec::with_capacity(frames.len());
    for frame in frames {
        let mut sums = vec![[0i64; 3]; nclusters];
        for (vi, v) in frame.iter().enumerate() {
            let sum = &mut sums[remap[vi]];
            for axis in 0..3 {
                sum[axis] += v[axis] as i64;
            }
        }
        let mut simplified = Vec::with_capacity(nclusters);
        for (cluster, sum) in sums.iter().enumerate() {
            simplified.push([
                rounded_i16_mean(sum[0], counts[cluster]),
                rounded_i16_mean(sum[1], counts[cluster]),
                rounded_i16_mean(sum[2], counts[cluster]),
            ]);
        }
        simplified_frames.push(simplified);
    }

    let mut simplified_idx = Vec::with_capacity(tri_idx.len());
    let mut simplified_tex = Vec::with_capacity(tri_tex.len());
    let mut simplified_uv = Vec::with_capacity(tri_uv.len());
    let mut simplified_norm = Vec::with_capacity(tri_norm.len());
    for tri in 0..ntris {
        let old = [
            tri_idx[tri * 3] as usize,
            tri_idx[tri * 3 + 1] as usize,
            tri_idx[tri * 3 + 2] as usize,
        ];
        assert!(old.iter().all(|&vi| vi < nverts));
        let mapped = [
            remap[old[0]] as u16,
            remap[old[1]] as u16,
            remap[old[2]] as u16,
        ];
        if mdl_triangle_is_degenerate(&simplified_frames[0], mapped) {
            continue;
        }
        simplified_idx.extend_from_slice(&mapped);
        simplified_tex.push(tri_tex[tri]);
        simplified_uv.extend_from_slice(&tri_uv[tri * 6..tri * 6 + 6]);
        simplified_norm.push(mdl_face_normal_i8(
            &simplified_frames[0],
            mapped[0],
            mapped[1],
            mapped[2],
        ));
    }

    let mut simplified_bones = vec![usize::MAX; nclusters];
    for (old, &cluster) in remap.iter().enumerate() {
        if simplified_bones[cluster] == usize::MAX {
            simplified_bones[cluster] = vbone[old];
        } else {
            debug_assert_eq!(simplified_bones[cluster], vbone[old]);
        }
    }
    SimplifiedMdlMesh {
        frames: simplified_frames,
        remap,
        bones: simplified_bones,
        tri_idx: simplified_idx,
        tri_tex: simplified_tex,
        tri_uv: simplified_uv,
        tri_norm: simplified_norm,
        grid_size,
    }
}

/// Anchor baked frames to the floor. The 5 canonical clips (idle/walk/attack/
/// pain/death) anchor PER FRAME (min_y -> 0) so feet stay planted. Named
/// script clips (sit1, ...) instead shift by the CONSTANT baseline taken from
/// clip 0 frame 0: a seated pose keeps its authored root offset, so feet dip
/// BELOW the script mark (mark = chair seat, feet = floor) instead of the
/// whole body being lifted until its lowest vertex touches the mark -- the
/// "sitting guy floats above the desk" bug.
pub fn floor_anchor_mdl_frames(
    frames: &mut [Vec<[i16; 3]>],
    clips: &[(u16, u16)],
    canonical: usize,
) -> Vec<i16> {
    let base_shift: i32 = clips
        .first()
        .map(|&(f, _)| f as usize)
        .and_then(|f0| frames.get(f0))
        .and_then(|fv| fv.iter().map(|v| v[1] as i32).min())
        .unwrap_or(0);
    let mut script_frames = vec![false; frames.len()];
    for (ci, &(first, count)) in clips.iter().enumerate() {
        if ci < canonical {
            continue;
        }
        for f in first as usize..(first as usize + count as usize).min(frames.len()) {
            script_frames[f] = true;
        }
    }
    let mut shifts = vec![0i16; frames.len()];
    for (fi, fv) in frames.iter_mut().enumerate() {
        let shift = if script_frames.get(fi).copied().unwrap_or(false) {
            base_shift
        } else {
            match fv.iter().map(|v| v[1] as i32).min() {
                Some(m) => m,
                None => continue,
            }
        };
        shifts[fi] = shift.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        if shift == 0 {
            continue;
        }
        for v in fv {
            v[1] = (v[1] as i32 - shift).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        }
    }
    shifts
}

/// The quaternion of studio angles (radians).
#[must_use]
pub fn angle_quat(a: [f32; 3]) -> [f32; 4] {
    let (sr, cr) = ((a[0] * 0.5).sin(), (a[0] * 0.5).cos());
    let (sp, cp) = ((a[1] * 0.5).sin(), (a[1] * 0.5).cos());
    let (sy, cy) = ((a[2] * 0.5).sin(), (a[2] * 0.5).cos());
    [
        sr * cp * cy - cr * sp * sy,
        cr * sp * cy + sr * cp * sy,
        cr * cp * sy - sr * sp * cy,
        cr * cp * cy + sr * sp * sy,
    ]
}

/// The rotation of a quaternion.
#[must_use]
pub fn quat_mat(q: [f32; 4]) -> [[f32; 3]; 3] {
    let (x, y, z, w) = (q[0], q[1], q[2], q[3]);
    [
        [
            1.0 - 2.0 * (y * y + z * z),
            2.0 * (x * y - w * z),
            2.0 * (x * z + w * y),
        ],
        [
            2.0 * (x * y + w * z),
            1.0 - 2.0 * (x * x + z * z),
            2.0 * (y * z - w * x),
        ],
        [
            2.0 * (x * z - w * y),
            2.0 * (y * z + w * x),
            1.0 - 2.0 * (x * x + y * y),
        ],
    ]
}

/// `p ∘ c` (apply c then p).
#[must_use]
pub fn concat(p: &Mat34, c: &Mat34) -> Mat34 {
    let mut r = [[0.0f32; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            r[i][j] = p.0[i][0] * c.0[0][j] + p.0[i][1] * c.0[1][j] + p.0[i][2] * c.0[2][j];
        }
    }
    let t = [
        p.0[0][0] * c.1[0] + p.0[0][1] * c.1[1] + p.0[0][2] * c.1[2] + p.1[0],
        p.0[1][0] * c.1[0] + p.0[1][1] * c.1[1] + p.0[1][2] * c.1[2] + p.1[1],
        p.0[2][0] * c.1[0] + p.0[2][1] * c.1[1] + p.0[2][2] * c.1[2] + p.1[2],
    ];
    (r, t)
}

/// A point through a matrix.
#[must_use]
pub fn apply(m: &Mat34, v: [f32; 3]) -> [f32; 3] {
    [
        m.0[0][0] * v[0] + m.0[0][1] * v[1] + m.0[0][2] * v[2] + m.1[0],
        m.0[1][0] * v[0] + m.0[1][1] * v[1] + m.0[1][2] * v[2] + m.1[1],
        m.0[2][0] * v[0] + m.0[2][1] * v[1] + m.0[2][2] * v[2] + m.1[2],
    ]
}

/// Decode one studio RLE animation channel value at `frame`. `base` is the byte
/// offset of the `mstudioanimvalue_t` array (`animindex + bone*12 + offset[dof]`).
/// Format: `[valid:u8][total:u8]` then `valid` i16 values, repeated per span.
#[must_use]
pub fn anim_value(b: &[u8], base: usize, frame: usize) -> i16 {
    let mut p = base;
    let mut k = frame as i32;
    loop {
        if p + 1 >= b.len() {
            return 0;
        }
        let valid = b[p] as i32;
        let total = b[p + 1] as i32;
        if total > k {
            let idx = if valid > k {
                (k + 1) as usize
            } else {
                valid as usize
            };
            let o = p + idx * 2;
            return if o + 1 < b.len() {
                i16::from_le_bytes([b[o], b[o + 1]])
            } else {
                0
            };
        }
        k -= total;
        p += (valid as usize + 1) * 2;
    }
}

/// Texel coordinates of a chrome face from its normal.
#[must_use]
pub fn chrome_uv(n: [f32; 3], fw: f32, fh: f32) -> (u8, u8) {
    // GoldSrc maps a chrome dot product from [-1,+1] across the full 64-pixel
    // source texture: (dot + 1) * 32. The old 0.25 factor sampled only the
    // middle half, pinning shotgun barrel faces into barrel_chrome's white
    // centre stripe. Viewmodels are camera-locked, so this static axis
    // approximation keeps the cheap baked-UV format while restoring the
    // source renderer's full reflection range.
    let u = (0.5 + n[0].clamp(-1.0, 1.0) * 0.5) * (fw - 1.0).max(1.0);
    let v = (0.5 - n[2].clamp(-1.0, 1.0) * 0.5) * (fh - 1.0).max(1.0);
    (
        u.round().clamp(0.0, 255.0) as u8,
        v.round().clamp(0.0, 255.0) as u8,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_scale_round_trips_through_q12() {
        let q12 = mdl_local_to_world_q12(MDL_VERTEX_LOCAL_SCALE);
        let runtime_s = (4096 / q12 as i32).max(1);
        assert_eq!(runtime_s, MDL_VERTEX_LOCAL_SCALE);
        assert!(quantize_mdl_coord(1.0, MDL_VERTEX_LOCAL_SCALE) == MDL_VERTEX_LOCAL_SCALE as i16);
        // ×s before rounding
    }

    #[test]
    fn packed_viewmodel_normal_uses_the_hmd7_triangle_pad() {
        let packed = mdl_pack_normal_555([127, -127, 0]);
        assert_eq!(packed & 0x1f, 15);
        assert_eq!((packed >> 5) & 0x1f, 17); // signed five-bit -15
        assert_eq!((packed >> 10) & 0x1f, 0);
        assert_eq!(mdl_pack_normal_555([0; 3]), 0);
    }

    #[test]
    fn chrome_uv_uses_goldsrcs_full_reflection_range() {
        assert_eq!(chrome_uv([-1.0, 0.0, 1.0], 64.0, 64.0), (0, 0));
        assert_eq!(chrome_uv([1.0, 0.0, -1.0], 64.0, 64.0), (63, 63));
    }

    #[test]
    fn only_one_winding_of_a_facing_pair_survives_the_viewmodel_cull() {
        // Same three points, opposite windings: exactly one of them has to be
        // the back face from any single eye, whichever way the sign convention
        // falls out of VM_BASE's reflection.
        let frames = vec![vec![[100, 0, 0], [100, 20, 0], [100, 0, 20]]];
        let tri_idx = [0u16, 1, 2, 0, 2, 1];
        let never = viewmodel_never_front_facing(&frames, &tri_idx, &[1, 1], 8);
        assert_eq!(never.iter().filter(|&&drop| drop).count(), 1);

        // Texture 0 is the two-sided sleeve; the runtime never culls it, so the
        // cook must never delete it either.
        let sleeve = viewmodel_never_front_facing(&frames, &tri_idx, &[0, 0], 8);
        assert_eq!(sleeve, vec![false, false]);
    }

    #[test]
    fn mdl_simplification_is_deterministic() {
        let frame: Vec<[i16; 3]> = (0..33)
            .map(|i| [(i * 3) as i16, (i % 5) as i16, (i % 3) as i16])
            .collect();
        let frames = vec![frame];
        let bones = vec![0usize; 33];
        let a = simplify_mdl_animated_mesh(&frames, &bones, &[], &[], &[], &[], 12);
        let b = simplify_mdl_animated_mesh(&frames, &bones, &[], &[], &[], &[], 12);

        assert_eq!(a, b);
        assert!(a.grid_size > 0);
    }

    #[test]
    fn mdl_simplification_keeps_triangle_metadata_aligned() {
        let frames = vec![vec![
            [0, 0, 0],
            [0, 0, 0],
            [10, 0, 0],
            [10, 10, 0],
            [0, 10, 0],
            [20, 20, 5],
        ]];
        let simplified = simplify_mdl_animated_mesh(
            &frames,
            &[0; 6],
            &[0, 1, 2, 2, 3, 4],
            &[7, 9],
            &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
            &[[1, 2, 3], [4, 5, 6]],
            5,
        );

        assert_eq!(simplified.tri_idx, [1, 2, 3]);
        assert_eq!(simplified.tri_tex, [9]);
        assert_eq!(simplified.tri_uv, [6, 7, 8, 9, 10, 11]);
        assert_eq!(simplified.tri_norm, [[0, 0, 127]]);
    }

    #[test]
    fn mdl_simplification_averages_every_baked_frame() {
        let frames = vec![
            vec![[0, 0, 0], [0, 0, 0], [10, 0, 0], [20, 0, 0]],
            vec![[1, -2, 0], [4, -3, 0], [12, 1, 0], [24, 2, 0]],
        ];
        let simplified = simplify_mdl_animated_mesh(&frames, &[0; 4], &[], &[], &[], &[], 3);

        assert_eq!(simplified.frames[0], [[0, 0, 0], [10, 0, 0], [20, 0, 0]]);
        assert_eq!(simplified.frames[1], [[3, -3, 0], [12, 1, 0], [24, 2, 0]]);
    }

    #[test]
    fn mdl_simplification_is_exact_noop_at_target() {
        let frames = vec![vec![[0, 0, 0], [8, 0, 0], [0, 8, 0]]];
        let simplified = simplify_mdl_animated_mesh(
            &frames,
            &[0; 3],
            &[0, 1, 2],
            &[4],
            &[1, 2, 3, 4, 5, 6],
            &[[7, 8, 9]],
            3,
        );

        assert_eq!(simplified.frames, frames);
        assert_eq!(simplified.tri_idx, [0, 1, 2]);
        assert_eq!(simplified.tri_tex, [4]);
        assert_eq!(simplified.tri_uv, [1, 2, 3, 4, 5, 6]);
        assert_eq!(simplified.tri_norm, [[7, 8, 9]]);
        assert_eq!(simplified.grid_size, 0);
    }

    #[test]
    fn looped_model_sampling_does_not_bake_the_duplicate_endpoint() {
        assert_eq!(mdl_baked_frame_count(64, 4, 4, true), 3);
        assert_eq!(mdl_baked_frame_count(64, 4, 4, false), 4);
        let frames = vec![
            vec![[0, 0, 0], [8, 0, 0]],
            vec![[0, 0, 0], [8, 8, 0]],
            vec![[0, 0, 0], [8, -8, 0]],
            vec![[0, 0, 0], [8, 0, 0]], // duplicate GoldSrc loop endpoint
        ];
        let samples = mdl_motion_sample_frames(&frames, 3, true);
        assert_eq!(samples.len(), 3);
        assert!(samples.iter().all(|&frame| frame < 3));
    }

    #[test]
    fn model_pose_error_is_zero_for_linear_motion_and_ignores_root_travel() {
        let frames = vec![
            vec![[0, 0, 0], [8, 0, 0]],
            vec![[4, 4, 0], [12, 4, 0]],
            vec![[8, 8, 0], [16, 8, 0]],
        ];
        let (rms, max) = mdl_pose_reconstruction_error(&frames, &[0, 2], false, 4);
        assert_eq!(rms, 0.0);
        assert_eq!(max, 0.0);
    }

    #[test]
    fn model_pose_error_detects_lost_midcycle_limb_motion() {
        let frames = vec![
            vec![[0, 0, 0], [8, 0, 0]],
            vec![[0, 0, 0], [8, 8, 0]],
            vec![[0, 0, 0], [8, 0, 0]],
        ];
        let (rms, max) = mdl_pose_reconstruction_error(&frames, &[0, 2], false, 4);
        assert!(rms > 0.0);
        assert!(max >= 1.0);
    }

    #[test]
    fn motion_sampling_keeps_a_brief_limb_extreme_and_authored_endpoints() {
        let mut frames = vec![vec![[0, 0, 0], [8, 0, 0]]; 9];
        frames[6][1][1] = 32;
        assert_eq!(mdl_motion_sample_frames(&frames, 3, false), [0, 6, 8]);
        assert_eq!(mdl_source_phase(0, 9, false), 0);
        assert_eq!(mdl_source_phase(6, 9, false), 191);
        assert_eq!(mdl_source_phase(8, 9, false), 255);
    }

    #[test]
    fn motion_sampling_splits_widest_gap_when_curve_is_linear() {
        let frames = (0..9)
            .map(|frame| vec![[frame * 4, 0, 0], [frame * 4 + 8, 0, 0]])
            .map(|vertices| {
                vertices
                    .into_iter()
                    .map(|vertex| [vertex[0] as i16, vertex[1] as i16, vertex[2] as i16])
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        assert_eq!(mdl_motion_sample_frames(&frames, 3, false), [0, 4, 8]);
    }

    #[test]
    fn mouth_relative_transform_uses_cooked_axis_order_and_scale() {
        let identity = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        let closed = (identity, [10.0, 20.0, 30.0]);
        let open = (identity, [11.0, 22.0, 33.0]);
        let xform = mdl_mouth_relative_xform(&closed, &open, 4);

        assert_eq!(xform.0, identity);
        assert_eq!(xform.1, [4.0, 12.0, 8.0], "HL xyz becomes cooked xzy");
    }
}
