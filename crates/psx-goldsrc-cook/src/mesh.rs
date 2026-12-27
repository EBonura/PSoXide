// SPDX-License-Identifier: GPL-2.0-or-later
//! Faces into triangles: fans, loops without collinear points, the UV grid that keeps affine
//! texture error down, quads made of two triangles.

use std::collections::HashMap;

/// Apply the same pair code decoded by game/src/map.rs and return absolute
/// triangle-corner indices in the runtime GT4 layout `[a,b,c,d]`.
#[must_use]
pub fn encoded_quad_pair_corners(t0: usize, t1: usize, code: u8) -> [usize; 4] {
    let (first, second) = if code & 0x10 == 0 { (t0, t1) } else { (t1, t0) };
    let r0 = ((code >> 2) & 3) as usize;
    let r1 = (code & 3) as usize;
    [
        first * 3 + (r0 + 1) % 3,
        first * 3 + r0,
        first * 3 + (r0 + 2) % 3,
        second * 3 + (r1 + 1) % 3,
    ]
}

/// Prove that a cooked face still has the exact fan topology and packed corner
/// continuity required by the 5-byte loop representation. Triangle count
/// alone is insufficient: edge welding/refinement can replace a two-triangle
/// face with a different diagonal while retaining the same count, and a UV or
/// light seam can give one shared index two distinct packed corners. Rebuilding
/// either case as `[anchor, boundary...]` invents a triangle at runtime.
#[must_use]
pub fn face_is_exact_packed_fan(
    first: usize,
    count: usize,
    tri_idx: &[u16],
    tri_tex: &[u16],
    tri_uv: &[u8],
    light_idx: &[u8],
) -> bool {
    if count == 0
        || first + count > tri_tex.len()
        || (first + count) * 3 > tri_idx.len()
        || (first + count) * 6 > tri_uv.len()
        || (first + count) * 3 > light_idx.len()
    {
        return false;
    }
    let same_corner = |a: usize, b: usize| {
        tri_idx[a] == tri_idx[b]
            && tri_uv[a * 2..a * 2 + 2] == tri_uv[b * 2..b * 2 + 2]
            && light_idx[a] == light_idx[b]
    };
    let anchor = first * 3;
    let texture = tri_tex[first];
    for t in first + 1..first + count {
        let corner = t * 3;
        let previous = (t - 1) * 3;
        if tri_tex[t] != texture
            || !same_corner(corner, anchor)
            || !same_corner(corner + 2, previous + 1)
        {
            return false;
        }
    }
    // A convex BSP face visits every perimeter vertex exactly once. UV split
    // support triangles can preserve the fan's corner-to-corner continuity
    // and triangle count while walking back through the anchor internally.
    // Compacting that sequence as a polygon loop creates degenerate/invented
    // children (the c1a0 model-*32 door face decoded with its anchor repeated
    // three times). Keep such topology as the original raw triangles.
    let loop_corner = |i: usize| -> usize {
        match i {
            0 => first * 3,
            1 => first * 3 + 2,
            _ => (first + i - 2) * 3 + 1,
        }
    };
    for i in 0..count + 2 {
        for j in 0..i {
            if tri_idx[loop_corner(i)] == tri_idx[loop_corner(j)] {
                return false;
            }
        }
    }
    true
}

/// Encode the swap and two rotations that map a pair to the runtime's GT4
/// layout `(b,a,c) + (a,d,c)`. Position, UV and palettised light must agree
/// across the shared diagonal, exactly matching the console requirements.
#[must_use]
pub fn quad_pair_code(
    t0: usize,
    t1: usize,
    tri_idx: &[u16],
    tri_tex: &[u16],
    tri_uv: &[u8],
    light_idx: &[u8],
    light_pal: &[(u8, u8, u8)],
) -> Option<u8> {
    if tri_tex[t0] != tri_tex[t1] {
        return None;
    }
    let same_corner = |a: usize, b: usize| {
        tri_idx[a] == tri_idx[b]
            && tri_uv[a * 2..a * 2 + 2] == tri_uv[b * 2..b * 2 + 2]
            // The console pairs resolved RGB corners, not palette indices.
            // Median cut may produce duplicate colours, so two different
            // indices can still be the exact same packed corner at runtime.
            && light_pal[light_idx[a] as usize] == light_pal[light_idx[b] as usize]
    };
    for (swapped, (first, second)) in [(t0, t1), (t1, t0)].into_iter().enumerate() {
        for rotation in 0..3 {
            let b = first * 3 + rotation;
            let a = first * 3 + (rotation + 1) % 3;
            let c = first * 3 + (rotation + 2) % 3;
            if tri_idx[a] == tri_idx[b] || tri_idx[a] == tri_idx[c] || tri_idx[b] == tri_idx[c] {
                continue;
            }
            for second_rotation in 0..3 {
                let second_a = second * 3 + second_rotation;
                let d = second * 3 + (second_rotation + 1) % 3;
                let second_c = second * 3 + (second_rotation + 2) % 3;
                if same_corner(a, second_a)
                    && same_corner(c, second_c)
                    && tri_idx[d] != tri_idx[a]
                    && tri_idx[d] != tri_idx[b]
                    && tri_idx[d] != tri_idx[c]
                {
                    // Six bits fit exactly in the unused high two bits of the
                    // first triangle's three 14-bit vertex indices.
                    return Some(
                        0x20 | ((swapped as u8) << 4)
                            | ((rotation as u8) << 2)
                            | second_rotation as u8,
                    );
                }
            }
        }
    }
    None
}

/// Find the same four-sided positional topology as `quad_pair_code` without
/// requiring UV/light agreement on the shared diagonal. These pairs cannot be
/// collapsed to one GT4, but runtime can subdivide their two GT3s as a unit
/// while preserving each triangle's independently authored attributes.
#[must_use]
pub fn geometry_quad_pair_code(
    t0: usize,
    t1: usize,
    tri_idx: &[u16],
    tri_tex: &[u16],
) -> Option<u8> {
    if tri_tex[t0] != tri_tex[t1] {
        return None;
    }
    for (swapped, (first, second)) in [(t0, t1), (t1, t0)].into_iter().enumerate() {
        for rotation in 0..3 {
            let b = first * 3 + rotation;
            let a = first * 3 + (rotation + 1) % 3;
            let c = first * 3 + (rotation + 2) % 3;
            if tri_idx[a] == tri_idx[b] || tri_idx[a] == tri_idx[c] || tri_idx[b] == tri_idx[c] {
                continue;
            }
            for second_rotation in 0..3 {
                let second_a = second * 3 + second_rotation;
                let d = second * 3 + (second_rotation + 1) % 3;
                let second_c = second * 3 + (second_rotation + 2) % 3;
                if tri_idx[a] == tri_idx[second_a]
                    && tri_idx[c] == tri_idx[second_c]
                    && tri_idx[d] != tri_idx[a]
                    && tri_idx[d] != tri_idx[b]
                    && tri_idx[d] != tri_idx[c]
                {
                    return Some(
                        0x20 | ((swapped as u8) << 4)
                            | ((rotation as u8) << 2)
                            | second_rotation as u8,
                    );
                }
            }
        }
    }
    None
}

/// The corner of a polygon to fan from, so that the widest triangle in texels is as small as it can be.
#[must_use]
pub fn best_fan_anchor(uv: &[(f32, f32)]) -> usize {
    let n = uv.len();
    if n <= 3 {
        return 0;
    }

    let mut best = 0usize;
    let mut best_max = f32::MAX;
    let mut best_sum = f32::MAX;
    for anchor in 0..n {
        let mut max_span = 0.0f32;
        let mut sum_span = 0.0f32;
        for k in 1..n - 1 {
            let a = uv[anchor];
            let b = uv[(anchor + k + 1) % n];
            let c = uv[(anchor + k) % n];
            let min_u = a.0.min(b.0).min(c.0);
            let max_u = a.0.max(b.0).max(c.0);
            let min_v = a.1.min(b.1).min(c.1);
            let max_v = a.1.max(b.1).max(c.1);
            let du = max_u - min_u;
            let dv = max_v - min_v;
            let span = du * du + dv * dv;
            max_span = max_span.max(span);
            sum_span += span;
        }
        if max_span < best_max || (max_span == best_max && sum_span < best_sum) {
            best = anchor;
            best_max = max_span;
            best_sum = sum_span;
        }
    }
    best
}

/// Most vertices a cooked map may have.
pub const MAX_COOK_VERTS: usize = 12288;

/// How often a source triangle may be split.
pub const UV_SPLIT_DEPTH: u8 = 2;

/// Whether two faces are in one plane, whichever way each looks.
#[must_use]
pub fn face_planes_match_unoriented(
    a_normal: [i16; 3],
    a_dist: i32,
    b_normal: [i16; 3],
    b_dist: i32,
) -> bool {
    let same = a_dist == b_dist && a_normal == b_normal;
    let opposite =
        a_dist == -b_dist && (0..3).all(|axis| a_normal[axis] as i32 == -(b_normal[axis] as i32));
    same || opposite
}

/// A corner of a polygon on its way to triangles: the vertex, its place, texel coordinates and light.
#[allow(
    clippy::exhaustive_structs,
    reason = "plain data the games' cooks build"
)]
#[derive(Clone, Copy)]
pub struct CookCorner {
    /// The vertex.
    pub idx: u16,
    /// Where it is.
    pub pos: [i16; 3],
    /// Texel coordinates.
    pub uv: (f32, f32),
    /// Light.
    pub shade: (u8, u8, u8),
}

/// Remove duplicated and exactly collinear boundary points while preserving
/// the BSP's ordered winding. GoldSrc commonly leaves T-junction points in a
/// four-corner brush face; those are topology constraints, not extra polygon
/// corners. The runtime patch midpoint remains on the same projected line.
#[must_use]
pub fn collapse_collinear_loop(
    poly: &[u16],
    verts: &[[i16; 3]],
    original_vertex_count: usize,
) -> Vec<u16> {
    let mut out = poly.to_vec();
    let mut changed = true;
    while changed && out.len() > 3 {
        changed = false;
        let mut i = 0usize;
        while i < out.len() && out.len() > 3 {
            let n = out.len();
            let ia = out[(i + n - 1) % n] as usize;
            let ib = out[i] as usize;
            let ic = out[(i + 1) % n] as usize;
            if ia >= verts.len() || ib >= verts.len() || ic >= verts.len() {
                i += 1;
                continue;
            }
            let (a, b, c) = (verts[ia], verts[ib], verts[ic]);
            let ab = [
                b[0] as i64 - a[0] as i64,
                b[1] as i64 - a[1] as i64,
                b[2] as i64 - a[2] as i64,
            ];
            let bc = [
                c[0] as i64 - b[0] as i64,
                c[1] as i64 - b[1] as i64,
                c[2] as i64 - b[2] as i64,
            ];
            let cross = [
                ab[1] * bc[2] - ab[2] * bc[1],
                ab[2] * bc[0] - ab[0] * bc[2],
                ab[0] * bc[1] - ab[1] * bc[0],
            ];
            let ac = [
                c[0] as i64 - a[0] as i64,
                c[1] as i64 - a[1] as i64,
                c[2] as i64 - a[2] as i64,
            ];
            let ab_dot_ac = ab[0] * ac[0] + ab[1] * ac[1] + ab[2] * ac[2];
            let ac_len2 = ac[0] * ac[0] + ac[1] * ac[1] + ac[2] * ac[2];
            let cross_len2 = cross[0] * cross[0] + cross[1] * cross[1] + cross[2] * cross[2];
            // Edge-split vertices are generated in source float space and then
            // rounded to the PS1 integer grid. A point that was exactly on a
            // GoldSrc edge can consequently land one packed unit off that
            // edge; exact cross==0 then invents a fifth/sixth logical corner
            // and destroys the original quad identity. Only generated points
            // receive this one-unit tolerance. Authored BSP corners still
            // require exact collinearity, so real bevels cannot disappear.
            let rounded_generated_point = ib >= original_vertex_count
                && ac_len2 != 0
                && ab_dot_ac >= 0
                && ab_dot_ac <= ac_len2
                && cross_len2 <= ac_len2;
            if a == b || b == c || cross == [0, 0, 0] || rounded_generated_point {
                out.remove(i);
                changed = true;
            } else {
                i += 1;
            }
        }
    }
    out
}

/// Return the logical quad edges that contained one or more authored boundary
/// points before collinear collapse. Those points are GoldSrc's ownership of a
/// T-junction (or a mandatory shared UV-wrap cut), not decorative polygon
/// corners. A runtime midpoint must never be introduced anywhere on such a
/// span unless every smaller neighbour segment is represented too.
#[must_use]
pub fn collapsed_boundary_spans(poly: &[u16], logical: &[u16]) -> Vec<(u16, u16)> {
    if logical.len() != 4 || poly.len() <= logical.len() {
        return Vec::new();
    }
    let mut positions = [usize::MAX; 4];
    let mut search_from = 0usize;
    for (slot, &corner) in logical.iter().enumerate() {
        let Some(step) =
            (0..poly.len()).find(|&step| poly[(search_from + step) % poly.len()] == corner)
        else {
            return Vec::new();
        };
        positions[slot] = (search_from + step) % poly.len();
        search_from = (positions[slot] + 1) % poly.len();
    }
    let mut spans = Vec::new();
    for edge in 0..4 {
        let a = positions[edge];
        let b = positions[(edge + 1) & 3];
        let steps = (b + poly.len() - a) % poly.len();
        if steps > 1 {
            spans.push((logical[edge], logical[(edge + 1) & 3]));
        }
    }
    spans
}

/// Whether `p` is on the segment from `a` to `b`, ends included.
#[must_use]
pub fn point_on_segment_3d(p: [i16; 3], a: [i16; 3], b: [i16; 3]) -> bool {
    let ab = [
        b[0] as i64 - a[0] as i64,
        b[1] as i64 - a[1] as i64,
        b[2] as i64 - a[2] as i64,
    ];
    let ap = [
        p[0] as i64 - a[0] as i64,
        p[1] as i64 - a[1] as i64,
        p[2] as i64 - a[2] as i64,
    ];
    let cross = [
        ab[1] * ap[2] - ab[2] * ap[1],
        ab[2] * ap[0] - ab[0] * ap[2],
        ab[0] * ap[1] - ab[1] * ap[0],
    ];
    if cross != [0, 0, 0] {
        return false;
    }
    let dot = ap[0] * ab[0] + ap[1] * ab[1] + ap[2] * ab[2];
    let len2 = ab[0] * ab[0] + ab[1] * ab[1] + ab[2] * ab[2];
    dot >= 0 && dot <= len2
}

/// How much a face counts by its distance to the nearest place a player walks: 8 near, 1 far.
#[must_use]
pub fn affine_proximity_boost(
    center: [i16; 3],
    extent: [u16; 3],
    traversal_samples: &[[i32; 3]],
) -> u64 {
    let nearest_distance2 = traversal_samples
        .iter()
        .map(|sample| {
            (0..3)
                .map(|axis| {
                    let outside = (sample[axis] - center[axis] as i32)
                        .unsigned_abs()
                        .saturating_sub(extent[axis] as u32)
                        as u64;
                    outside * outside
                })
                .sum::<u64>()
        })
        .min();
    match nearest_distance2 {
        Some(d2) if d2 <= 256 * 256 => 8,
        Some(d2) if d2 <= 512 * 512 => 6,
        Some(d2) if d2 <= 1024 * 1024 => 4,
        Some(d2) if d2 <= 2048 * 2048 => 2,
        _ => 1,
    }
}

/// What a split is worth per triangle it adds.
#[must_use]
pub fn affine_budget_priority(risk: u64, proximity_boost: u64, added_tris: usize) -> u64 {
    if added_tris == 0 {
        return 0;
    }
    risk.saturating_mul(proximity_boost) / added_tris as u64
}

/// How much a texture counts: 16 for cutouts (`{`), where a wrong texel is a hole, else 1.
#[must_use]
pub fn affine_texture_detail_boost(name: &str) -> u64 {
    // Binary-alpha cutouts such as grates and ladders expose affine error much
    // more harshly than opaque artwork: moving the sample by a single texel
    // can replace a bar with transparent index 0 and make a whole wedge look
    // like missing geometry. Keep the fixed room budget unchanged, but let
    // these surfaces reach the 64-texel UV grid before lower-risk opaque faces.
    if name.trim_start().starts_with('{') {
        16
    } else {
        1
    }
}

/// The squared length of a triangle's cross product: zero when it has no area.
#[must_use]
pub fn grid_cross_len2(verts: &[[i16; 3]], tri: [CookCorner; 3]) -> u64 {
    let a = verts[tri[0].idx as usize];
    let b = verts[tri[1].idx as usize];
    let c = verts[tri[2].idx as usize];
    let ab = [
        b[0] as i64 - a[0] as i64,
        b[1] as i64 - a[1] as i64,
        b[2] as i64 - a[2] as i64,
    ];
    let ac = [
        c[0] as i64 - a[0] as i64,
        c[1] as i64 - a[1] as i64,
        c[2] as i64 - a[2] as i64,
    ];
    let cross = [
        ab[1] * ac[2] - ab[2] * ac[1],
        ab[2] * ac[0] - ab[0] * ac[2],
        ab[0] * ac[1] - ab[1] * ac[0],
    ];
    (cross[0] * cross[0] + cross[1] * cross[1] + cross[2] * cross[2]) as u64
}

fn grid_corner_at_uv_axis(
    a: CookCorner,
    b: CookCorner,
    axis: usize,
    target: f32,
    verts: &mut Vec<[i16; 3]>,
    position_cache: &mut HashMap<[i16; 3], u16>,
) -> Option<CookCorner> {
    let av = uv_axis(&a, axis);
    let bv = uv_axis(&b, axis);
    let den = bv - av;
    if den.abs() < 0.000_01 {
        return None;
    }
    let t = ((target - av) / den).clamp(0.0, 1.0);
    if t <= 0.000_01 {
        return Some(set_uv_axis(a, axis, target));
    }
    if t >= 0.999_99 {
        return Some(set_uv_axis(b, axis, target));
    }
    let lerp_i16 = |x: i16, y: i16| (x as f32 + (y as f32 - x as f32) * t).round() as i16;
    let lerp_u8 = |x: u8, y: u8| {
        (x as f32 + (y as f32 - x as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    let pos = [
        lerp_i16(a.pos[0], b.pos[0]),
        lerp_i16(a.pos[1], b.pos[1]),
        lerp_i16(a.pos[2], b.pos[2]),
    ];
    let idx = if let Some(&idx) = position_cache.get(&pos) {
        idx
    } else {
        if verts.len() >= MAX_COOK_VERTS {
            return None;
        }
        let idx = verts.len() as u16;
        verts.push(pos);
        position_cache.insert(pos, idx);
        idx
    };
    Some(CookCorner {
        idx,
        pos,
        uv: (
            a.uv.0 + (b.uv.0 - a.uv.0) * t,
            a.uv.1 + (b.uv.1 - a.uv.1) * t,
        ),
        shade: (
            lerp_u8(a.shade.0, b.shade.0),
            lerp_u8(a.shade.1, b.shade.1),
            lerp_u8(a.shade.2, b.shade.2),
        ),
    })
}

/// The part of a polygon on one side of a line in texel space (`axis` 0 for u, 1 for v), its new corners
/// added to `verts`. `None` when the vertices run out.
pub fn clip_grid_half_plane(
    input: &[CookCorner],
    axis: usize,
    boundary: f32,
    keep_high: bool,
    verts: &mut Vec<[i16; 3]>,
    position_cache: &mut HashMap<[i16; 3], u16>,
) -> Option<Vec<CookCorner>> {
    if input.is_empty() {
        return Some(Vec::new());
    }
    let inside = |corner: CookCorner| {
        if keep_high {
            uv_axis(&corner, axis) >= boundary - 0.000_1
        } else {
            uv_axis(&corner, axis) <= boundary + 0.000_1
        }
    };
    let mut out = Vec::with_capacity(input.len() + 2);
    for i in 0..input.len() {
        let cur = input[i];
        let prev = input[(i + input.len() - 1) % input.len()];
        let cur_in = inside(cur);
        let prev_in = inside(prev);
        if cur_in != prev_in {
            out.push(grid_corner_at_uv_axis(
                prev,
                cur,
                axis,
                boundary,
                verts,
                position_cache,
            )?);
        }
        if cur_in {
            out.push(cur);
        }
    }
    // Clipping on a line already represented by a source corner can return
    // the same packed position twice. Remove only true consecutive duplicates;
    // non-consecutive boundary cuts must remain for shared-edge conformity.
    let mut clean: Vec<CookCorner> = Vec::with_capacity(out.len());
    for corner in out {
        if clean.last().is_none_or(|last| last.idx != corner.idx) {
            clean.push(corner);
        }
    }
    if clean.len() > 1 && clean[0].idx == clean[clean.len() - 1].idx {
        clean.pop();
    }
    Some(clean)
}

fn grid_uv_byte(value: f32, cell_low: f32, cell_high: f32) -> u8 {
    let high_wrap = cell_high.rem_euclid(256.0).abs() < 0.000_1;
    if high_wrap && (value - cell_high).abs() < 0.000_1 && cell_high > cell_low {
        255
    } else {
        uv_byte(value)
    }
}

#[allow(clippy::too_many_arguments)]
fn push_grid_tri(
    tri: [CookCorner; 3],
    tex_id: u16,
    cell_u: (f32, f32),
    cell_v: (f32, f32),
    verts: &[[i16; 3]],
    tri_idx: &mut Vec<u16>,
    tri_tex: &mut Vec<u16>,
    tri_uv: &mut Vec<u8>,
    tri_rgb: &mut Vec<u8>,
) -> bool {
    if grid_cross_len2(verts, tri) == 0 {
        return false;
    }
    tri_idx.extend_from_slice(&[tri[0].idx, tri[1].idx, tri[2].idx]);
    tri_tex.push(tex_id);
    for corner in tri {
        tri_uv.push(grid_uv_byte(corner.uv.0, cell_u.0, cell_u.1));
        tri_uv.push(grid_uv_byte(corner.uv.1, cell_v.0, cell_v.1));
        tri_rgb.extend_from_slice(&[corner.shade.0, corner.shade.1, corner.shade.2]);
    }
    true
}

/// Triangles for the part of a polygon in one cell of the UV grid. Returns the triangles written and
/// the corners added, `None` when it does not fit.
#[allow(clippy::too_many_arguments)]
pub fn emit_grid_cell(
    poly: &[CookCorner],
    tex_id: u16,
    cell_u: (f32, f32),
    cell_v: (f32, f32),
    verts: &mut [[i16; 3]],
    _position_cache: &mut HashMap<[i16; 3], u16>,
    tri_idx: &mut Vec<u16>,
    tri_tex: &mut Vec<u16>,
    tri_uv: &mut Vec<u8>,
    tri_rgb: &mut Vec<u8>,
) -> Option<(usize, usize)> {
    match poly.len() {
        0..=2 => Some((0, 0)),
        3 => push_grid_tri(
            [poly[0], poly[2], poly[1]],
            tex_id,
            cell_u,
            cell_v,
            verts,
            tri_idx,
            tri_tex,
            tri_uv,
            tri_rgb,
        )
        .then_some((1, 0)),
        4 => {
            let a = [poly[0], poly[2], poly[1]];
            let b = [poly[0], poly[3], poly[2]];
            let c = [poly[1], poly[3], poly[2]];
            let d = [poly[1], poly[0], poly[3]];
            let qa = grid_cross_len2(verts, a).min(grid_cross_len2(verts, b));
            let qb = grid_cross_len2(verts, c).min(grid_cross_len2(verts, d));
            let pair = if qb > qa { [c, d] } else { [a, b] };
            if pair.iter().any(|&tri| grid_cross_len2(verts, tri) == 0) {
                return None;
            }
            for tri in pair {
                push_grid_tri(
                    tri, tex_id, cell_u, cell_v, verts, tri_idx, tri_tex, tri_uv, tri_rgb,
                );
            }
            Some((2, 1))
        }
        _ => {
            // Keep every boundary constraint, but pair a fan rooted at an
            // existing corner instead of inventing a centre vertex and a
            // visible star of tiny triangles.
            let first_tri = tri_tex.len();
            for i in 1..poly.len() - 1 {
                let tri = [poly[0], poly[i + 1], poly[i]];
                if grid_cross_len2(verts, tri) == 0 {
                    return None;
                }
                push_grid_tri(
                    tri, tex_id, cell_u, cell_v, verts, tri_idx, tri_tex, tri_uv, tri_rgb,
                );
            }
            let emitted = tri_tex.len() - first_tri;
            Some((emitted, emitted / 2))
        }
    }
}

fn uv_byte(v: f32) -> u8 {
    (v.round() as i32).rem_euclid(256) as u8
}

fn uv_axis(c: &CookCorner, axis: usize) -> f32 {
    if axis == 0 {
        c.uv.0
    } else {
        c.uv.1
    }
}

fn set_uv_axis(mut c: CookCorner, axis: usize, value: f32) -> CookCorner {
    if axis == 0 {
        c.uv.0 = value;
    } else {
        c.uv.1 = value;
    }
    c
}

/// The multiple of 256 texels a triangle crosses on `axis`, if it does.
#[must_use]
pub fn uv_seam(c: &[CookCorner; 3], axis: usize) -> Option<f32> {
    let min_v = uv_axis(&c[0], axis)
        .min(uv_axis(&c[1], axis))
        .min(uv_axis(&c[2], axis));
    let max_v = uv_axis(&c[0], axis)
        .max(uv_axis(&c[1], axis))
        .max(uv_axis(&c[2], axis));
    let seam = (min_v / 256.0).floor() * 256.0 + 256.0;
    if min_v < seam && max_v >= seam {
        Some(seam)
    } else {
        None
    }
}

fn lerp_corner_at_uv_axis(
    a: CookCorner,
    b: CookCorner,
    axis: usize,
    target: f32,
    verts: &mut Vec<[i16; 3]>,
) -> Option<CookCorner> {
    if verts.len() >= MAX_COOK_VERTS {
        return None;
    }
    let av = uv_axis(&a, axis);
    let bv = uv_axis(&b, axis);
    let den = bv - av;
    let t = if den.abs() < 0.0001 {
        0.0
    } else {
        ((target - av) / den).clamp(0.0, 1.0)
    };
    let lerp_i16 = |x: i16, y: i16| (x as f32 + (y as f32 - x as f32) * t).round() as i16;
    let lerp_u8 = |x: u8, y: u8| {
        (x as f32 + (y as f32 - x as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    let pos = [
        lerp_i16(a.pos[0], b.pos[0]),
        lerp_i16(a.pos[1], b.pos[1]),
        lerp_i16(a.pos[2], b.pos[2]),
    ];
    let idx = verts.len() as u16;
    verts.push(pos);
    Some(CookCorner {
        idx,
        pos,
        uv: (
            a.uv.0 + (b.uv.0 - a.uv.0) * t,
            a.uv.1 + (b.uv.1 - a.uv.1) * t,
        ),
        shade: (
            lerp_u8(a.shade.0, b.shade.0),
            lerp_u8(a.shade.1, b.shade.1),
            lerp_u8(a.shade.2, b.shade.2),
        ),
    })
}

fn clip_uv_side(
    input: &[CookCorner],
    axis: usize,
    seam: f32,
    keep_low: bool,
    boundary_uv: f32,
    verts: &mut Vec<[i16; 3]>,
) -> Option<Vec<CookCorner>> {
    let mut out = Vec::with_capacity(input.len() + 2);
    for i in 0..input.len() {
        let cur = input[i];
        let prev = input[(i + input.len() - 1) % input.len()];
        let cur_in = if keep_low {
            uv_axis(&cur, axis) < seam
        } else {
            uv_axis(&cur, axis) >= seam
        };
        let prev_in = if keep_low {
            uv_axis(&prev, axis) < seam
        } else {
            uv_axis(&prev, axis) >= seam
        };
        if cur_in != prev_in {
            let cut = lerp_corner_at_uv_axis(prev, cur, axis, seam, verts)?;
            out.push(set_uv_axis(cut, axis, boundary_uv));
        }
        if cur_in {
            out.push(cur);
        }
    }
    Some(out)
}

fn emit_cooked_poly(
    poly: &[CookCorner],
    tex_id: u16,
    depth: u8,
    verts: &mut Vec<[i16; 3]>,
    tri_idx: &mut Vec<u16>,
    tri_tex: &mut Vec<u16>,
    tri_uv: &mut Vec<u8>,
    tri_rgb: &mut Vec<u8>,
) {
    if poly.len() < 3 {
        return;
    }
    for i in 1..poly.len() - 1 {
        emit_cooked_tri(
            [poly[0], poly[i], poly[i + 1]],
            tex_id,
            depth,
            verts,
            tri_idx,
            tri_tex,
            tri_uv,
            tri_rgb,
        );
    }
}

/// Writes one triangle, split where it crosses a multiple of 256 texels, at most `depth` times.
pub fn emit_cooked_tri(
    c: [CookCorner; 3],
    tex_id: u16,
    depth: u8,
    verts: &mut Vec<[i16; 3]>,
    tri_idx: &mut Vec<u16>,
    tri_tex: &mut Vec<u16>,
    tri_uv: &mut Vec<u8>,
    tri_rgb: &mut Vec<u8>,
) {
    for axis in 0..2 {
        if let Some(seam) = uv_seam(&c, axis) {
            let input = [c[0], c[1], c[2]];
            let Some(low) = clip_uv_side(&input, axis, seam, true, seam - 1.0, verts) else {
                break;
            };
            let Some(high) = clip_uv_side(&input, axis, seam, false, seam, verts) else {
                break;
            };
            emit_cooked_poly(
                &low, tex_id, depth, verts, tri_idx, tri_tex, tri_uv, tri_rgb,
            );
            emit_cooked_poly(
                &high, tex_id, depth, verts, tri_idx, tri_tex, tri_uv, tri_rgb,
            );
            return;
        }
    }

    tri_idx.extend_from_slice(&[c[0].idx, c[1].idx, c[2].idx]);
    tri_tex.push(tex_id);
    for v in &c {
        tri_uv.push(uv_byte(v.uv.0));
        tri_uv.push(uv_byte(v.uv.1));
    }
    for v in &c {
        tri_rgb.extend_from_slice(&[v.shade.0, v.shade.1, v.shade.2]);
    }
}

/// Writes a face as a fan from `fan_anchor`.
#[allow(clippy::too_many_arguments)]
pub fn emit_source_fan(
    source: &[CookCorner],
    tex_id: u16,
    fan_anchor: usize,
    verts: &mut Vec<[i16; 3]>,
    tri_idx: &mut Vec<u16>,
    tri_tex: &mut Vec<u16>,
    tri_uv: &mut Vec<u8>,
    tri_rgb: &mut Vec<u8>,
) {
    for k in 1..source.len() - 1 {
        let ia = fan_anchor;
        let ib = (fan_anchor + k + 1) % source.len();
        let ic = (fan_anchor + k) % source.len();
        emit_cooked_tri(
            [source[ia], source[ib], source[ic]],
            tex_id,
            UV_SPLIT_DEPTH,
            verts,
            tri_idx,
            tri_tex,
            tri_uv,
            tri_rgb,
        );
    }
}

/// A corner of a finished triangle: the vertex, its texel bytes and light.
#[allow(
    clippy::exhaustive_structs,
    reason = "plain data the games' cooks build"
)]
#[derive(Clone, Copy)]
pub struct RefineCorner {
    /// The vertex.
    pub idx: u16,
    /// Texel coordinates.
    pub uv: [u8; 2],
    /// Light.
    pub rgb: [u8; 3],
}

/// Writes one finished triangle.
pub fn push_refined_tri(
    c: [RefineCorner; 3],
    tex: u16,
    tri_idx: &mut Vec<u16>,
    tri_tex: &mut Vec<u16>,
    tri_uv: &mut Vec<u8>,
    tri_rgb: &mut Vec<u8>,
) {
    for v in c {
        tri_idx.push(v.idx);
        tri_uv.extend_from_slice(&v.uv);
        tri_rgb.extend_from_slice(&v.rgb);
    }
    tri_tex.push(tex);
}

/// Ear-clip a convex triangle boundary after one or more points were inserted
/// on its edges. A fan from a boundary endpoint is invalid here: it creates
/// collinear filler triangles on the endpoint's own edge and leaves the source
/// triangle geometrically unsplit. Removing only strict, winding-preserving
/// ears guarantees every inserted edge vertex participates in real geometry.
pub fn triangulate_refined_boundary(
    boundary: &[RefineCorner],
    verts: &[[i16; 3]],
    tex: u16,
    tri_idx: &mut Vec<u16>,
    tri_tex: &mut Vec<u16>,
    tri_uv: &mut Vec<u8>,
    tri_rgb: &mut Vec<u8>,
    preserve_boundary: bool,
) -> usize {
    if boundary.len() < 3 {
        return 0;
    }
    let output_start = (tri_idx.len(), tri_tex.len(), tri_uv.len(), tri_rgb.len());
    let mut normal = [0i64; 3];
    for i in 0..boundary.len() {
        let a = verts[boundary[i].idx as usize];
        let b = verts[boundary[(i + 1) % boundary.len()].idx as usize];
        normal[0] += (a[1] as i64 - b[1] as i64) * (a[2] as i64 + b[2] as i64);
        normal[1] += (a[2] as i64 - b[2] as i64) * (a[0] as i64 + b[0] as i64);
        normal[2] += (a[0] as i64 - b[0] as i64) * (a[1] as i64 + b[1] as i64);
    }
    let drop_axis = if normal[0].abs() >= normal[1].abs() && normal[0].abs() >= normal[2].abs() {
        0
    } else if normal[1].abs() >= normal[2].abs() {
        1
    } else {
        2
    };
    let project = |p: [i16; 3]| -> (i64, i64) {
        match drop_axis {
            0 => (p[1] as i64, p[2] as i64),
            1 => (p[0] as i64, p[2] as i64),
            _ => (p[0] as i64, p[1] as i64),
        }
    };
    let turn = |a: RefineCorner, b: RefineCorner, c: RefineCorner| -> i64 {
        let (ax, ay) = project(verts[a.idx as usize]);
        let (bx, by) = project(verts[b.idx as usize]);
        let (cx, cy) = project(verts[c.idx as usize]);
        (bx - ax) * (cy - ay) - (by - ay) * (cx - ax)
    };
    let mut winding = 0i64;
    for i in 0..boundary.len() {
        let (ax, ay) = project(verts[boundary[i].idx as usize]);
        let (bx, by) = project(verts[boundary[(i + 1) % boundary.len()].idx as usize]);
        winding += ax * by - ay * bx;
    }
    let sign = if winding < 0 { -1 } else { 1 };
    let mut poly = boundary.to_vec();
    let mut emitted = 0usize;
    while poly.len() > 3 {
        let mut ear = None;
        for i in 0..poly.len() {
            let a = poly[(i + poly.len() - 1) % poly.len()];
            let b = poly[i];
            let c = poly[(i + 1) % poly.len()];
            if turn(a, b, c) * sign > 0 {
                // A strict corner alone is insufficient: its diagonal can
                // skip the inserted points on the opposite edge, emitting the
                // original triangle and leaving a zero-area remainder. Keep
                // every boundary constraint outside the ear, including points
                // exactly on its diagonal.
                let contains_boundary = poly.iter().enumerate().any(|(j, &p)| {
                    j != i
                        && j != (i + poly.len() - 1) % poly.len()
                        && j != (i + 1) % poly.len()
                        && turn(a, b, p) * sign >= 0
                        && turn(b, c, p) * sign >= 0
                        && turn(c, a, p) * sign >= 0
                });
                if !preserve_boundary || !contains_boundary {
                    ear = Some((i, [a, b, c]));
                    break;
                }
            }
        }
        let Some((i, tri)) = ear else {
            break;
        };
        push_refined_tri(tri, tex, tri_idx, tri_tex, tri_uv, tri_rgb);
        emitted += 1;
        poly.remove(i);
    }
    if poly.len() == 3 && turn(poly[0], poly[1], poly[2]) != 0 {
        push_refined_tri(
            [poly[0], poly[1], poly[2]],
            tex,
            tri_idx,
            tri_tex,
            tri_uv,
            tri_rgb,
        );
        emitted += 1;
    }
    if preserve_boundary && emitted + 2 != boundary.len() {
        // Never leave a partially triangulated neighbour in the output. The
        // caller's grid transaction will reject an unmatched required edge.
        tri_idx.truncate(output_start.0);
        tri_tex.truncate(output_start.1);
        tri_uv.truncate(output_start.2);
        tri_rgb.truncate(output_start.3);
        return 0;
    }
    emitted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quad_pair_tag_matches_runtime_resolved_palette_colours() {
        let tri_idx = [0, 4, 2, 4, 1, 2];
        let tri_tex = [7, 7];
        let tri_uv = [10, 10, 40, 40, 20, 20, 40, 40, 11, 11, 20, 20];
        // Shared corners deliberately use different palette indices with the
        // same resolved RGB. This is legal at runtime and must be tagged by
        // the cooker or the fast path would silently miss a GT4 pair.
        let light_idx = [0, 1, 2, 3, 4, 5];
        let light_pal = [
            (10, 10, 10),
            (40, 40, 40),
            (20, 20, 20),
            (40, 40, 40),
            (11, 11, 11),
            (20, 20, 20),
        ];
        assert_eq!(
            quad_pair_code(0, 1, &tri_idx, &tri_tex, &tri_uv, &light_idx, &light_pal,),
            Some(0x20)
        );
    }

    #[test]
    fn geometry_pair_survives_an_authored_diagonal_uv_seam() {
        let tri_idx = [0, 4, 2, 4, 1, 2];
        let tri_tex = [7, 7];
        let tri_uv = [10, 10, 40, 40, 20, 20, 41, 40, 11, 11, 20, 20];
        let light_idx = [0, 1, 2, 1, 3, 2];
        let light_pal = [(10, 10, 10), (40, 40, 40), (20, 20, 20), (11, 11, 11)];
        assert_eq!(
            quad_pair_code(0, 1, &tri_idx, &tri_tex, &tri_uv, &light_idx, &light_pal),
            None
        );
        assert_eq!(
            geometry_quad_pair_code(0, 1, &tri_idx, &tri_tex),
            Some(0x20)
        );
    }

    #[test]
    fn boundary_ears_retain_opposite_edge_junctions_in_every_rotation() {
        let verts = [
            [0, 0, 0],
            [128, 0, 0],
            [96, 32, 0],
            [64, 64, 0],
            [0, 128, 0],
        ];
        for reverse in [false, true] {
            for rotation in 0..verts.len() {
                let mut boundary: Vec<_> = (0..verts.len())
                    .map(|k| RefineCorner {
                        idx: ((k + rotation) % verts.len()) as u16,
                        uv: [0; 2],
                        rgb: [128; 3],
                    })
                    .collect();
                if reverse {
                    boundary.reverse();
                }
                let (mut i, mut t, mut u, mut r) = (vec![], vec![], vec![], vec![]);
                assert_eq!(
                    triangulate_refined_boundary(
                        &boundary, &verts, 0, &mut i, &mut t, &mut u, &mut r, true
                    ),
                    3
                );
                let mut area = 0i64;
                for tri in i.chunks_exact(3) {
                    let [a, b, c] = [
                        verts[tri[0] as usize],
                        verts[tri[1] as usize],
                        verts[tri[2] as usize],
                    ];
                    let cross = (b[0] as i64 - a[0] as i64) * (c[1] as i64 - a[1] as i64)
                        - (b[1] as i64 - a[1] as i64) * (c[0] as i64 - a[0] as i64);
                    assert!(if reverse { cross < 0 } else { cross > 0 });
                    area += cross.abs();
                }
                assert_eq!(area, 128 * 128);
                for k in 0..5 {
                    assert!(i.contains(&k));
                }
            }
        }
    }

    #[test]
    fn affine_budget_prefers_cheap_traversed_faces() {
        let samples = [[0, 0, 0]];
        let near = affine_proximity_boost([200, 0, 0], [16, 16, 16], &samples);
        let far = affine_proximity_boost([4096, 0, 0], [16, 16, 16], &samples);
        assert_eq!(near, 8);
        assert_eq!(far, 1);
        assert_eq!(affine_proximity_boost([0, 0, 0], [16; 3], &[]), 1);

        let cheap_near = affine_budget_priority(1_000, near, 4);
        let expensive_far = affine_budget_priority(8_000, far, 64);
        assert!(cheap_near > expensive_far);
        assert_eq!(affine_budget_priority(1_000, near, 0), 0);
    }

    #[test]
    fn affine_budget_prioritizes_binary_alpha_cutouts() {
        assert_eq!(affine_texture_detail_boost("{grate4a"), 16);
        assert_eq!(affine_texture_detail_boost("  {ladder1"), 16);
        assert_eq!(affine_texture_detail_boost("concrete"), 1);
        let opaque = affine_budget_priority(4_000, 1, 16);
        let cutout = affine_budget_priority(4_000, affine_texture_detail_boost("{grate4a"), 16);
        assert_eq!(cutout, opaque * 16);
    }

    #[test]
    fn coplanar_material_guard_ignores_face_orientation() {
        let normal = [0, 4096, 0];
        assert!(face_planes_match_unoriented(normal, -1408, normal, -1408));
        assert!(face_planes_match_unoriented(
            normal,
            -1408,
            [0, -4096, 0],
            1408
        ));
        assert!(!face_planes_match_unoriented(normal, -1408, normal, -1407));
    }

    #[test]
    fn uv_seam_split_keeps_wrapped_bytes_local() {
        let mut verts = vec![[0, 0, 0], [32, 0, 0], [0, 32, 0]];
        let corners = [
            CookCorner {
                idx: 0,
                pos: verts[0],
                uv: (250.0, 12.0),
                shade: (10, 20, 30),
            },
            CookCorner {
                idx: 1,
                pos: verts[1],
                uv: (270.0, 12.0),
                shade: (30, 40, 50),
            },
            CookCorner {
                idx: 2,
                pos: verts[2],
                uv: (260.0, 44.0),
                shade: (50, 60, 70),
            },
        ];
        let mut tri_idx = Vec::new();
        let mut tri_tex = Vec::new();
        let mut tri_uv = Vec::new();
        let mut tri_rgb = Vec::new();

        emit_cooked_tri(
            corners,
            9,
            UV_SPLIT_DEPTH,
            &mut verts,
            &mut tri_idx,
            &mut tri_tex,
            &mut tri_uv,
            &mut tri_rgb,
        );

        assert!(tri_idx.len() / 3 > 1);
        assert_eq!(tri_tex.len(), tri_idx.len() / 3);
        for uv in tri_uv.chunks_exact(6) {
            let min_u = uv[0].min(uv[2]).min(uv[4]);
            let max_u = uv[0].max(uv[2]).max(uv[4]);
            assert!(
                max_u - min_u <= 24,
                "triangle crosses the 255->0 byte seam: {:?}",
                uv
            );
        }
    }

    #[test]
    fn logical_quad_collapse_recovers_rounded_generated_edge_points_only() {
        let verts = vec![
            [0, 0, 0],
            [16, 0, 0],
            [16, 16, 0],
            [0, 16, 0],
            // A source-space midpoint rounded one packed unit off the edge.
            [8, 1, 0],
            // The same geometry as an authored corner must remain a bevel.
            [8, 1, 0],
        ];
        assert_eq!(
            collapse_collinear_loop(&[0, 4, 1, 2, 3], &verts, 4),
            vec![0, 1, 2, 3]
        );
        assert_eq!(
            collapse_collinear_loop(&[0, 5, 1, 2, 3], &verts, 6),
            vec![0, 5, 1, 2, 3]
        );
    }

    #[test]
    fn irregular_grid_cell_pairs_boundary_fan_without_a_center_star() {
        let mut verts = vec![[0, 0, 0], [8, 0, 0], [16, 8, 0], [8, 16, 0], [0, 8, 0]];
        let source = (0..5)
            .map(|idx| CookCorner {
                idx,
                pos: verts[idx as usize],
                uv: (verts[idx as usize][0] as f32, verts[idx as usize][1] as f32),
                shade: (128, 128, 128),
            })
            .collect::<Vec<_>>();
        let mut cache = HashMap::new();
        let mut tri_idx = Vec::new();
        let mut tri_tex = Vec::new();
        let mut tri_uv = Vec::new();
        let mut tri_rgb = Vec::new();
        let result = emit_grid_cell(
            &source,
            3,
            (0.0, 256.0),
            (0.0, 256.0),
            &mut verts,
            &mut cache,
            &mut tri_idx,
            &mut tri_tex,
            &mut tri_uv,
            &mut tri_rgb,
        );
        assert_eq!(result, Some((3, 1)));
        assert_eq!(verts.len(), 5, "the cell must not invent a centre vertex");
        assert!(tri_idx.iter().all(|&idx| idx < 5));
    }

    #[test]
    fn compact_face_loop_requires_exact_packed_fan_continuity() {
        let tri_idx = [0, 2, 1, 0, 3, 2];
        let tri_tex = [7, 7];
        let tri_uv = [0, 0, 20, 0, 10, 0, 0, 0, 30, 0, 20, 0];
        let light = [4, 5, 6, 4, 7, 5];
        assert!(face_is_exact_packed_fan(
            0,
            tri_tex.len(),
            &tri_idx,
            &tri_tex,
            &tri_uv,
            &light,
        ));

        let mut wrong_diagonal = tri_idx;
        wrong_diagonal[5] = 1;
        assert!(!face_is_exact_packed_fan(
            0,
            tri_tex.len(),
            &wrong_diagonal,
            &tri_tex,
            &tri_uv,
            &light,
        ));

        let mut uv_seam = tri_uv;
        uv_seam[10] = 19;
        assert!(!face_is_exact_packed_fan(
            0,
            tri_tex.len(),
            &tri_idx,
            &tri_tex,
            &uv_seam,
            &light,
        ));

        // UV support topology may still satisfy the shared-corner walk while
        // revisiting the fan anchor internally. It is not a polygon loop.
        let repeated_anchor = [0, 2, 1, 0, 3, 2, 0, 0, 3, 0, 0, 0];
        let repeated_tex = [7; 4];
        let repeated_uv = [0; 24];
        let repeated_light = [0; 12];
        assert!(!face_is_exact_packed_fan(
            0,
            repeated_tex.len(),
            &repeated_anchor,
            &repeated_tex,
            &repeated_uv,
            &repeated_light,
        ));
    }
}
