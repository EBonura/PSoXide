// SPDX-License-Identifier: GPL-2.0-or-later
//! Where a map without a usable start puts the player: the candidate that sees the most.

use crate::bsp::{
    i32le, point_contents_raw, point_leaf, u16le, CONTENTS_SOLID, SZ_CLIPNODE, SZ_LEAF,
    SZ_LEAF_MARK0, SZ_LEAF_VISOFS, SZ_MARKSURFACE,
};
use crate::planes::to_world;

fn dot12_i16(row: [i16; 3], p: [i32; 3]) -> i32 {
    ((row[0] as i32 * p[0]) + (row[1] as i32 * p[1]) + (row[2] as i32 * p[2])) >> 12
}

fn view_rotation_yaw_rows(yaw_q12: i32) -> [[i16; 3]; 3] {
    let view_yaw = (-(yaw_q12 >> 4)) as f32 * std::f32::consts::TAU / 256.0;
    let (s, c) = view_yaw.sin_cos();
    let q = |v: f32| (v * 4096.0).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
    [[q(-c), 0, q(-s)], [0, -4096, 0], [q(-s), 0, q(c)]]
}

fn box_visible_offline(
    center: [i16; 3],
    ext: [u16; 3],
    rot: [[i16; 3]; 3],
    base_t: [i32; 3],
) -> bool {
    const WORLD_BOUNDS_PAD: i32 = 256;
    let c = [center[0] as i32, center[1] as i32, center[2] as i32];
    let e = [ext[0] as i32, ext[1] as i32, ext[2] as i32];
    let abs_dot12 = |row: [i16; 3]| -> i32 {
        ((row[0].abs() as i32 * e[0]) + (row[1].abs() as i32 * e[1]) + (row[2].abs() as i32 * e[2]))
            >> 12
    };
    let vz = dot12_i16(rot[2], c) + base_t[2];
    let zmax = vz + abs_dot12(rot[2]);
    if zmax < 2 {
        return false;
    }
    let vx = dot12_i16(rot[0], c) + base_t[0];
    let ex = abs_dot12(rot[0]);
    if (vx - ex) * 2 > zmax * 2 + WORLD_BOUNDS_PAD || (-vx - ex) * 2 > zmax * 2 + WORLD_BOUNDS_PAD {
        return false;
    }
    let vy = dot12_i16(rot[1], c) + base_t[1];
    let ey = abs_dot12(rot[1]);
    (vy - ey) * 4 <= zmax * 3 + WORLD_BOUNDS_PAD && (-vy - ey) * 4 <= zmax * 3 + WORLD_BOUNDS_PAD
}

/// What a view from a place and yaw is worth: the faces in sight, near ones more.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn score_spawn_yaw(
    origin_hl: [f32; 3],
    yaw_q12: i32,
    scale: f32,
    nodes: &[u8],
    planes: &[u8],
    leaves: &[u8],
    n_visleaves: usize,
    marks: &[u8],
    vis: &[u8],
    face_ntri: &[u16],
    face_norm: &[[i16; 3]],
    face_dist: &[i32],
    face_center: &[[i16; 3]],
    face_extent: &[[u16; 3]],
) -> i32 {
    const VIEW_HEIGHT: i32 = 28;
    let n_leaves = leaves.len() / SZ_LEAF;
    let n_marks = marks.len() / SZ_MARKSURFACE;
    if n_leaves <= 1 || n_visleaves == 0 {
        return 0;
    }
    let eye_hl = [
        origin_hl[0],
        origin_hl[1],
        origin_hl[2] + VIEW_HEIGHT as f32 * scale,
    ];
    let leaf = point_leaf(eye_hl, nodes, planes);
    if leaf <= 0 || leaf as usize > n_visleaves {
        return 0;
    }
    let lo = leaf as usize * SZ_LEAF;
    let visofs = i32le(leaves, lo + SZ_LEAF_VISOFS).unwrap_or(-1);
    let row = n_visleaves.div_ceil(8);
    let mut bits = vec![0u8; row];
    if visofs < 0 {
        bits.fill(0xff);
    } else {
        let mut v = visofs as usize;
        let mut c = 0usize;
        while c < row && v < vis.len() {
            if vis[v] != 0 {
                bits[c] = vis[v];
                v += 1;
                c += 1;
            } else {
                v += 1;
                if v >= vis.len() {
                    break;
                }
                c = (c + vis[v] as usize).min(row);
                v += 1;
            }
        }
    }

    let eye = to_world(origin_hl, scale);
    let eye = [eye[0], eye[1] + VIEW_HEIGHT, eye[2]];
    let rot = view_rotation_yaw_rows(yaw_q12);
    let base_t = [
        -dot12_i16(rot[0], eye),
        -dot12_i16(rot[1], eye),
        -dot12_i16(rot[2], eye),
    ];
    let mut seen = vec![false; face_ntri.len()];
    let mut score = 0i32;
    for bit in 0..n_visleaves.min(bits.len() * 8) {
        if bits[bit >> 3] & (1u8 << (bit & 7)) == 0 {
            continue;
        }
        let li = bit + 1;
        let lo = li * SZ_LEAF;
        let m0 = u16le(leaves, lo + SZ_LEAF_MARK0).unwrap_or(0) as usize;
        let mc = u16le(leaves, lo + SZ_LEAF_MARK0 + 2).unwrap_or(0) as usize;
        for mj in m0..m0 + mc {
            if mj >= n_marks {
                break;
            }
            let face = u16le(marks, mj * SZ_MARKSURFACE).unwrap_or(0) as usize;
            if face >= face_ntri.len() || seen[face] || face_ntri[face] == 0 {
                continue;
            }
            seen[face] = true;
            if dot12_i16(face_norm[face], eye) <= face_dist[face] {
                continue;
            }
            if !box_visible_offline(face_center[face], face_extent[face], rot, base_t) {
                continue;
            }
            score += face_ntri[face] as i32;
        }
    }
    score
}

/// The contents of the leaf at a point; solid outside the map.
#[must_use]
pub fn spawn_leaf_contents(origin_hl: [f32; 3], nodes: &[u8], planes: &[u8], leaves: &[u8]) -> i32 {
    let leaf = point_leaf(origin_hl, nodes, planes);
    let lo = leaf as usize * SZ_LEAF;
    if leaf <= 0 || lo + 4 > leaves.len() {
        return CONTENTS_SOLID as i32;
    }
    i32le(leaves, lo).unwrap_or(CONTENTS_SOLID as i32)
}

/// Whether a player fits at a point.
#[must_use]
pub fn spawn_candidate_clear(
    origin_hl: [f32; 3],
    nodes: &[u8],
    planes: &[u8],
    leaves: &[u8],
    clipnodes: &[u8],
    hull1_head: i32,
) -> bool {
    if spawn_leaf_contents(origin_hl, nodes, planes, leaves) == CONTENTS_SOLID as i32 {
        return false;
    }
    if hull1_head < 0 || hull1_head as usize >= clipnodes.len() / SZ_CLIPNODE {
        return true;
    }
    point_contents_raw(clipnodes, planes, hull1_head as i16, origin_hl) != CONTENTS_SOLID
}

/// Fallback spawn for chapter-select when every entity spawn sits in a tiny
/// visibility pocket. HL's `info_player_start` is only a fresh-game start;
/// in normal play you arrive elsewhere via a changelevel landmark. So a map
/// like c1a1 spawns you in a 227-face dead pocket and the level reads as black.
/// This picks the leaf that can see the most of the map and spawns at its
/// centre (gravity drops the player to the floor at runtime), so the level is
/// actually visible. Returns `(origin_hl, yaw_q12, score)`.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn best_visibility_spawn(
    scale: f32,
    nodes: &[u8],
    planes: &[u8],
    leaves: &[u8],
    n_visleaves: usize,
    clipnodes: &[u8],
    hull1_head: i32,
    marks: &[u8],
    vis: &[u8],
    face_ntri: &[u16],
    face_norm: &[[i16; 3]],
    face_dist: &[i32],
    face_center: &[[i16; 3]],
    face_extent: &[[u16; 3]],
    face_bright: &[u8],
) -> Option<([f32; 3], i32, i32)> {
    let n_leaves = leaves.len() / SZ_LEAF;
    let n_marks = marks.len() / SZ_MARKSURFACE;
    if n_leaves <= 1 || n_visleaves == 0 {
        return None;
    }
    let row = n_visleaves.div_ceil(8);
    let mut bits = vec![0u8; row];
    // Rank leaves by how many leaves they can see. This is a cheap proxy for an
    // open view; ranking by raw face count would favour leaves whose PVS blows
    // the render arena, whereas the most-connected leaves give a full, in-budget
    // view.
    let mut ranked: Vec<(u32, usize)> = Vec::new();
    for l in 1..=n_visleaves {
        let visofs = i32le(leaves, l * SZ_LEAF + SZ_LEAF_VISOFS).unwrap_or(-1);
        if visofs < 0 {
            continue; // degenerate "sees everything" leaf (outside/solid)
        }
        bits.fill(0);
        let mut v = visofs as usize;
        let mut c = 0usize;
        while c < row && v < vis.len() {
            if vis[v] != 0 {
                bits[c] = vis[v];
                v += 1;
                c += 1;
            } else {
                v += 1;
                if v >= vis.len() {
                    break;
                }
                c = (c + vis[v] as usize).min(row);
                v += 1;
            }
        }
        let seen: u32 = bits.iter().map(|b| b.count_ones()).sum();
        ranked.push((seen, l));
    }
    ranked.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    // Take the most-visible leaf whose centre is actually clear (not solid, not
    // mid-wall). The centroid of a convex BSP leaf's boundary faces lands inside
    // it; runtime gravity settles the player onto the floor.
    // Among the most-visible clear leaves, prefer the BRIGHTEST one -- a well-lit
    // open leaf, not a dark visible pocket (c4a3's chapter-select spawn landed in
    // a near-black room). Brightness = mean of the leaf faces' lightmap levels.
    let mut best_pick: Option<([f32; 3], i32, i32, i64)> = None;
    for (_, l) in ranked.into_iter().take(16) {
        let lo = l * SZ_LEAF;
        let m0 = u16le(leaves, lo + SZ_LEAF_MARK0).unwrap_or(0) as usize;
        let mc = u16le(leaves, lo + SZ_LEAF_MARK0 + 2).unwrap_or(0) as usize;
        let (mut sx, mut sy, mut sz, mut sb, mut n) = (0i64, 0i64, 0i64, 0i64, 0i64);
        for mj in m0..m0 + mc {
            if mj >= n_marks {
                break;
            }
            let f = u16le(marks, mj * SZ_MARKSURFACE).unwrap_or(0) as usize;
            if f >= face_center.len() {
                continue;
            }
            let c = face_center[f];
            sx += c[0] as i64;
            sy += c[1] as i64;
            sz += c[2] as i64;
            sb += *face_bright.get(f).unwrap_or(&128) as i64;
            n += 1;
        }
        if n == 0 {
            continue;
        }
        let (wx, wy, wz) = ((sx / n) as f32, (sy / n) as f32, (sz / n) as f32);
        // World centroid -> HL origin: world = (hl_x/scale, hl_z/scale, hl_y/scale).
        let origin_hl = [wx * scale, wz * scale, wy * scale];
        if !spawn_candidate_clear(origin_hl, nodes, planes, leaves, clipnodes, hull1_head) {
            continue;
        }
        let brightness = sb / n;
        let mut best_yaw = 0;
        let mut best_score = i32::MIN;
        for i in 0..8 {
            let yaw = (i * 512) & 0xfff;
            let score = score_spawn_yaw(
                origin_hl,
                yaw,
                scale,
                nodes,
                planes,
                leaves,
                n_visleaves,
                marks,
                vis,
                face_ntri,
                face_norm,
                face_dist,
                face_center,
                face_extent,
            );
            if score > best_score {
                best_score = score;
                best_yaw = yaw;
            }
        }
        if best_pick.is_none_or(|(_, _, _, b)| brightness > b) {
            best_pick = Some((origin_hl, best_yaw, best_score, brightness));
        }
    }
    best_pick.map(|(o, y, s, _)| (o, y, s))
}
