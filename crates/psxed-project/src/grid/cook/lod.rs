//! Distance LOD for open floors, sloped decks and subdivided ceilings.
//!
//! Open halls cost the same in any representation, the lever is fewer, bigger
//! far quads. For every block of `2^shift` by `2^shift` cells the cook finds
//! maximal rectangles of horizontal quads (same plane, same material, same
//! facing, UVs that continue linearly) and writes one merged quad per
//! rectangle into `LOD_QUADS`. Corners of a merged quad are corners of its
//! cell quads, so they already exist in `VERTICES`, and take their baked
//! colour and texel from the cell that owns the corner: the merge adds no
//! new bake. Every cell quad a merged quad stands in for is flagged
//! `QUAD_LOD_COVERED`; at runtime a block beyond `lod_far_cells` draws the
//! merged quads instead of the covered ones.
//!
//! Floor rectangles span at most two cells (64 texels). The optional split
//! tile pass replaces some rectangles with single-cell patches, retaining
//! the original packet's texture window where present.

use std::collections::HashMap;

use psx_grid::{
    LodBlock, Quad, QUAD2_REPEAT, QUAD_AXIS, QUAD_AXIS_SHIFT, QUAD_DOUBLE, QUAD_LOD_COVERED,
    QUAD_TRI,
};

use super::render::{Tables, TILE_TEXELS};

/// Cells per block edge, as a shift.
pub const LOD_SHIFT: u8 = 2;
/// Most cells a merged quad spans along one edge. Two cells are 64 texels:
/// the span stays inside one texture repeat.
pub const MAX_SPAN: usize = 2;
/// Distance in sectors beyond which a block draws its merged quads.
pub const LOD_FAR_CELLS: u8 = 6;
// The cook tests pass this explicitly; Play leaves LOD off by default.

/// Merged output of one room.
#[derive(Default)]
pub struct Lod {
    pub blocks: Vec<LodBlock>,
    pub quads: Vec<Quad>,
}

/// Which corner of a cell a vertex sits at: 0 NW, 1 NE, 2 SE, 3 SW.
fn corner_of(p: [i16; 3], cell: [i32; 2], s: i32) -> Option<usize> {
    let dx = i32::from(p[0]) - cell[0] * s;
    let dz = i32::from(p[2]) - cell[1] * s;
    match (dx, dz) {
        (0, 0) => Some(0),
        (d, 0) if d == s => Some(1),
        (d, e) if d == s && e == s => Some(2),
        (0, e) if e == s => Some(3),
        _ => None,
    }
}

struct Candidate {
    quad: usize,
    /// For each cell corner [NW, NE, SE, SW], the quad corner index at it.
    at: [usize; 4],
}

/// Reconstruct one planar tile split by a neighbouring half-sector. Operate
/// on the final snapped geometry and packet attributes, including lighting.
/// The entire oriented boundary must match the tile. A shared seam, hole or
/// internal step disqualifies the group.
fn joined_tile(tables: &Tables, ids: &[usize], x: i32, z: i32, size: i32) -> Option<Quad> {
    if !(3..=8).contains(&ids.len()) || size <= 0 {
        return None;
    }
    let mut result = tables.quads[ids[0]];
    result.flags &= !QUAD_TRI;
    if result.flags & (QUAD_DOUBLE | QUAD_LOD_COVERED | psx_grid::QUAD_PLANE) != 0 {
        return None;
    }
    // Row-major 3 x 3 lattice. Even indices on the perimeter are corners.
    let mut points = [None; 9];
    let mut edges = [[0i8; 9]; 9];
    let mut sign = 0;
    for &id in ids {
        let q = &tables.quads[id];
        if (q.flags & !QUAD_TRI, q.flags2, q.material, q.n, q.d)
            != (
                result.flags,
                result.flags2,
                result.material,
                result.n,
                result.d,
            )
        {
            return None;
        }
        let len = if q.flags & QUAD_TRI != 0 { 3 } else { 4 };
        let mut ring = [0; 4];
        for (k, slot) in ring.iter_mut().enumerate().take(len) {
            let v = tables.vertices[usize::from(q.v[k])];
            let coord = |d: i32| {
                (d >= 0 && d <= size && (2 * d) % size == 0).then_some((2 * d / size) as usize)
            };
            *slot = coord(i32::from(v.x) - x)? + 3 * coord(i32::from(v.z) - z)?;
            let point = (q.v[k], i32::from(v.y), q.uv[k], q.color[k]);
            if points[*slot]
                .replace(point)
                .is_some_and(|prev| prev != point)
            {
                return None;
            }
        }
        for k in 0..len {
            let (a, b, c) = (ring[k], ring[(k + 1) % len], ring[(k + 2) % len]);
            let delta = |v: usize, w: usize| {
                (
                    (v % 3) as i32 - (w % 3) as i32,
                    (v / 3) as i32 - (w / 3) as i32,
                )
            };
            let (ax, az) = delta(b, a);
            let (bx, bz) = delta(c, b);
            let turn = (ax * bz - az * bx).signum();
            if turn == 0 || (sign != 0 && sign != turn) {
                return None;
            }
            sign = turn;
            edges[a][b] += 1;
            edges[b][a] -= 1;
        }
    }
    let mut corners = [0, 2, 8, 6];
    if sign < 0 {
        corners.swap(1, 3);
    }
    for k in 0..4 {
        let (a, b) = (corners[k], corners[(k + 1) % 4]);
        let (v, _, uv, color) = points[a]?;
        result.v[k] = v;
        result.uv[k] = uv;
        result.color[k] = color;
        let mid = (a + b) / 2;
        let mut cancel = |i: usize, j: usize| {
            edges[i][j] -= 1;
            edges[j][i] += 1;
        };
        if points[mid].is_some() {
            cancel(a, mid);
            cancel(mid, b);
        } else {
            cancel(a, b);
        }
    }
    if edges.iter().flatten().any(|&e| e != 0) {
        return None;
    }
    let channels = |(_, y, uv, rgb): (u16, i32, u16, u32)| {
        [
            y,
            i32::from(uv & 255),
            i32::from(uv >> 8),
            (rgb & 255) as i32,
            ((rgb >> 8) & 255) as i32,
            ((rgb >> 16) & 255) as i32,
        ]
    };
    let [a, b, c, d] = [points[0]?, points[2]?, points[8]?, points[6]?].map(channels);
    // Planarity is exact. Allow one texel of endpoint rounding, and limit
    // the loss of baked light at removed samples to 24 per channel.
    for (i, point) in points.iter().enumerate() {
        let Some(point) = point else { continue };
        let (u, v) = ((i % 3) as i32, (i / 3) as i32);
        let sample = channels(*point);
        for (j, tolerance) in [0, 1, 1, 24, 24, 24].into_iter().enumerate() {
            let expected = 2 * a[j] + u * (b[j] - a[j]) + v * (d[j] - a[j]);
            if (2 * sample[j] - expected).abs() > 2 * tolerance {
                return None;
            }
            // The packet splits along a-c. The midpoint on that diagonal
            // and the two edges meeting at c use its actual attributes.
            let actual = expected + u.min(v) * (c[j] - b[j] - d[j] + a[j]);
            if (2 * sample[j] - actual).abs() > 2 * tolerance {
                return None;
            }
        }
    }
    Some(result)
}

struct Patch {
    block: usize,
    tile: Quad,
    sources: Vec<usize>,
}

/// When a split tile can save more packets than a floor pair, spend one of
/// the existing far slots on it. Keep the room's original byte budget.
fn prioritize(lod: &mut Lod, mut patches: Vec<Patch>, covered: &mut Vec<usize>, budget: usize) {
    patches.sort_by_key(|p| core::cmp::Reverse(p.sources.len()));
    let mut counts = vec![0u8; lod.blocks.len()];
    patches.retain(|p| {
        let n = &mut counts[p.block];
        if *n == u8::MAX {
            return false;
        }
        *n += 1;
        true
    });
    patches.truncate(budget);
    patches.sort_by_key(|p| p.block);
    lod.quads.clear();
    covered.clear();
    let mut selected = patches.into_iter().peekable();
    for (i, block) in lod.blocks.iter_mut().enumerate() {
        block.first = lod.quads.len() as u16;
        block.count = 0;
        while let Some(p) = selected.next_if(|p| p.block == i) {
            lod.quads.push(p.tile);
            covered.extend(p.sources);
            block.count += 1;
        }
    }
}

/// Whether quad `q` is a mergeable full-cell horizontal quad of `cell`.
fn candidate(tables: &Tables, q: usize, cell: [i32; 2], s: i32) -> Option<Candidate> {
    let quad = &tables.quads[q];
    if quad.flags & QUAD_AXIS == 0
        || (quad.flags >> QUAD_AXIS_SHIFT) & 3 != 1
        || quad.flags & (QUAD_TRI | QUAD_DOUBLE | QUAD_LOD_COVERED) != 0
        || quad.flags2 & QUAD2_REPEAT != 0
    {
        return None;
    }
    let y = tables.vertices[usize::from(quad.v[0])].y;
    let mut at = [usize::MAX; 4];
    for k in 0..4 {
        let v = tables.vertices[usize::from(quad.v[k])];
        if v.y != y {
            return None;
        }
        let corner = corner_of([v.x, v.y, v.z], cell, s)?;
        if at[corner] != usize::MAX {
            return None;
        }
        at[corner] = k;
    }
    Some(Candidate { quad: q, at })
}

/// Build the LOD tables of a room and flag the covered cell quads in place.
pub fn build(width: usize, depth: usize, s: i32, merge_far: bool, tables: &mut Tables) -> Lod {
    build_with_tile_policy(width, depth, s, merge_far, false, None, tables)
}

pub(super) fn build_with_tile_policy(
    width: usize,
    depth: usize,
    s: i32,
    merge_far: bool,
    join_split_tiles: bool,
    repeat: Option<(&[bool; 256], usize)>,
    tables: &mut Tables,
) -> Lod {
    let block = 1usize << LOD_SHIFT;
    let join = merge_far && join_split_tiles;
    // Proxy quads coexist with their originals in room RAM. A tight
    // project can reserve that space for the most profitable patches.
    let min_tiles = std::env::var("PSXED_GRID_LOD_MIN_TILES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(2)
        .clamp(2, block * block);
    let (bw, bd) = (width.div_ceil(block), depth.div_ceil(block));
    let by_position: HashMap<[i16; 3], u16> = tables
        .vertices
        .iter()
        .enumerate()
        .map(|(i, v)| ([v.x, v.y, v.z], i as u16))
        .collect();
    let mut lod = Lod::default();
    let mut covered: Vec<usize> = Vec::new();
    let mut patches = Vec::new();
    for bz in 0..bd {
        for bx in 0..bw {
            let first = lod.quads.len();
            // Candidates per cell of the block, grouped by plane key.
            let mut keys: Vec<(i16, u8, u8)> = Vec::new();
            let mut cells: HashMap<(i16, u8, u8), Vec<Option<Candidate>>> = HashMap::new();
            for dz in 0..block {
                for dx in 0..block {
                    let (cx, cz) = (bx * block + dx, bz * block + dz);
                    if cx >= width || cz >= depth {
                        continue;
                    }
                    let rcell = tables.cells[cz * width + cx];
                    let range = usize::from(rcell.first)
                        ..usize::from(rcell.first) + usize::from(rcell.count);
                    if join {
                        let mut groups: Vec<Vec<usize>> = Vec::new();
                        for q in range.clone() {
                            let key = |i: usize| {
                                let v = &tables.quads[i];
                                (v.flags & !QUAD_TRI, v.flags2, v.material, v.n, v.d)
                            };
                            if let Some(g) = groups.iter_mut().find(|g| key(g[0]) == key(q)) {
                                g.push(q);
                            } else {
                                groups.push(vec![q]);
                            }
                        }
                        for g in groups {
                            if g.len() >= min_tiles {
                                if let Some(tile) =
                                    joined_tile(tables, &g, cx as i32 * s, cz as i32 * s, s)
                                {
                                    patches.push(Patch {
                                        block: lod.blocks.len(),
                                        tile,
                                        sources: g,
                                    });
                                }
                            }
                        }
                    }
                    for q in range.filter(|_| merge_far) {
                        let Some(c) = candidate(tables, q, [cx as i32, cz as i32], s) else {
                            continue;
                        };
                        let quad = &tables.quads[q];
                        let key = (
                            tables.vertices[usize::from(quad.v[0])].y,
                            quad.material,
                            quad.flags & psx_grid::QUAD_AXIS_NEG,
                        );
                        let slot = cells.entry(key).or_insert_with(|| {
                            keys.push(key);
                            (0..block * block).map(|_| None).collect()
                        });
                        slot[dz * block + dx] = Some(c);
                    }
                }
            }
            for key in keys {
                let grid = cells.get_mut(&key).expect("key was inserted");
                let mut claimed = vec![false; block * block];
                for dz in 0..block {
                    for dx in 0..block {
                        if claimed[dz * block + dx] || grid[dz * block + dx].is_none() {
                            continue;
                        }
                        let free =
                            |x: usize, z: usize, claimed: &[bool], grid: &[Option<Candidate>]| {
                                x < block
                                    && z < block
                                    && !claimed[z * block + x]
                                    && grid[z * block + x].is_some()
                            };
                        let mut w = 1;
                        while w < MAX_SPAN && free(dx + w, dz, &claimed, grid) {
                            w += 1;
                        }
                        let mut h = 1;
                        'rows: while h < MAX_SPAN {
                            for x in dx..dx + w {
                                if !free(x, dz + h, &claimed, grid) {
                                    break 'rows;
                                }
                            }
                            h += 1;
                        }
                        // Shrink until the rectangle's UVs are linear.
                        loop {
                            if w * h < min_tiles {
                                break;
                            }
                            let merged = merge(
                                tables,
                                grid,
                                &by_position,
                                (bx * block + dx, bz * block + dz),
                                (w, h),
                                block,
                                dx,
                                dz,
                                s,
                            )
                            .or_else(|| {
                                let start = grid[dz * block + dx].as_ref()?;
                                if !repeat?.0[tables.quads[start.quad].material as usize] {
                                    return None;
                                }
                                repeat_rectangle(tables, w, h, |x, z| {
                                    grid[(dz + z) * block + dx + x].as_ref()
                                })
                            });
                            if let Some(merged) = merged {
                                for z in dz..dz + h {
                                    for x in dx..dx + w {
                                        claimed[z * block + x] = true;
                                        if let Some(c) = &grid[z * block + x] {
                                            covered.push(c.quad);
                                        }
                                    }
                                }
                                if join {
                                    patches.push(Patch {
                                        block: lod.blocks.len(),
                                        tile: merged,
                                        sources: covered[covered.len() - w * h..].to_vec(),
                                    });
                                }
                                lod.quads.push(merged);
                                break;
                            }
                            if h >= w && h > 1 {
                                h -= 1;
                            } else if w > 1 {
                                w -= 1;
                            } else {
                                break;
                            }
                        }
                        claimed[dz * block + dx] = true;
                    }
                }
            }
            let count = lod.quads.len() - first;
            // The block's vertical extent and sky flag come from its cells:
            // the sky test of the renderer uses them.
            let (mut lo, mut hi) = (i16::MAX, i16::MIN);
            let mut flags = 0u8;
            for dz in 0..block {
                for dx in 0..block {
                    let (cx, cz) = (bx * block + dx, bz * block + dz);
                    if cx >= width || cz >= depth {
                        continue;
                    }
                    let cell = tables.cells[cz * width + cx];
                    if cell.count > 0 {
                        lo = lo.min(cell.min_y);
                        hi = hi.max(cell.max_y);
                        if cell.flags & psx_grid::CELL_OPEN_SKY != 0 {
                            flags |= psx_grid::BLOCK_OPEN_SKY;
                        }
                    }
                }
            }
            lod.blocks.push(LodBlock {
                first: first as u16,
                count: count.min(255) as u8,
                flags,
                min_y: if lo > hi { 0 } else { lo },
                max_y: if lo > hi { 0 } else { hi },
            });
        }
    }
    if join {
        // Keep the most useful patches under a tighter room RAM budget.
        // The coverage flags below only reference selected patches.
        let budget = if let Some((_, slots)) = repeat {
            // Split tiles can compete for the spare slots too.
            slots
        } else if let Some(percent) = std::env::var("PSXED_GRID_LOD_PERCENT")
            .ok()
            .and_then(|v| v.trim().parse::<u8>().ok())
            .filter(|n| *n < 100)
        {
            lod.quads.len() * usize::from(percent) / 100
        } else {
            lod.quads.len()
        };
        prioritize(&mut lod, patches, &mut covered, budget);
    }
    for q in covered {
        tables.quads[q].flags |= QUAD_LOD_COVERED;
    }
    // Cells holding a covered quad say so.
    for (index, cell) in tables.cells.iter_mut().enumerate() {
        let _ = index;
        let range = usize::from(cell.first)..usize::from(cell.first) + usize::from(cell.count);
        if tables.quads[range]
            .iter()
            .any(|q| q.flags & QUAD_LOD_COVERED != 0)
        {
            cell.flags |= psx_grid::CELL_HAS_LOD;
        }
    }
    lod
}

/// Merge the `w` by `h` rectangle with top-left block cell `(dx, dz)`.
#[allow(clippy::too_many_arguments)]
fn merge(
    tables: &Tables,
    grid: &[Option<Candidate>],
    by_position: &HashMap<[i16; 3], u16>,
    cell0: (usize, usize),
    (w, h): (usize, usize),
    block: usize,
    dx: usize,
    dz: usize,
    s: i32,
) -> Option<Quad> {
    let at = |x: usize, z: usize| grid[(dz + z) * block + dx + x].as_ref();
    let first = at(0, 0)?;
    let proto = &tables.quads[first.quad];
    // Rectangle corners in cell terms: (x, z, cell corner index).
    let rect = [
        (0usize, 0usize, 0usize),
        (w - 1, 0, 1),
        (w - 1, h - 1, 2),
        (0, h - 1, 3),
    ];
    // Texel and colour at each rectangle corner, from the cell that owns it.
    let mut texel = [[0.0f64; 2]; 4];
    let mut colour = [0u32; 4];
    let mut index = [0u16; 4];
    for (k, &(x, z, corner)) in rect.iter().enumerate() {
        let c = at(x, z)?;
        let q = &tables.quads[c.quad];
        let qc = c.at[corner];
        texel[k] = tables.texels[c.quad][qc];
        colour[k] = q.color[qc];
        let v = tables.vertices[usize::from(q.v[qc])];
        index[k] = *by_position.get(&[v.x, v.y, v.z])?;
    }
    // Linearity: every cell corner's texel must lie on the rectangle's
    // bilinear map of its corner texels.
    let (ww, hh) = (w as f64, h as f64);
    for z in 0..h {
        for x in 0..w {
            let c = at(x, z)?;
            let q = &tables.quads[c.quad];
            for corner in 0..4 {
                let (ox, oz) = match corner {
                    0 => (0.0, 0.0),
                    1 => (1.0, 0.0),
                    2 => (1.0, 1.0),
                    _ => (0.0, 1.0),
                };
                let (u, v) = ((x as f64 + ox) / ww, (z as f64 + oz) / hh);
                let want = |axis: usize| {
                    texel[0][axis] * (1.0 - u) * (1.0 - v)
                        + texel[1][axis] * u * (1.0 - v)
                        + texel[2][axis] * u * v
                        + texel[3][axis] * (1.0 - u) * v
                };
                let have = tables.texels[c.quad][c.at[corner]];
                if (want(0) - have[0]).abs() > 1e-3 || (want(1) - have[1]).abs() > 1e-3 {
                    return None;
                }
            }
            let _ = q;
        }
    }
    // One whole-period shift for the rectangle. The span stays inside one
    // 64 texel repeat (two cells), so merged quads need no texture window and
    // use the same packet as a cell; the far edge clamps to 63 like a cell's.
    let mut uv = [[0u8; 2]; 4];
    for axis in 0..2 {
        let min = texel.iter().map(|t| t[axis]).fold(f64::MAX, f64::min);
        let shift = (min / TILE_TEXELS).floor() * TILE_TEXELS;
        for k in 0..4 {
            let value = (texel[k][axis] - shift).round();
            if !(0.0..=TILE_TEXELS + 0.5).contains(&value) {
                return None;
            }
            uv[k][axis] = value.min(TILE_TEXELS - 1.0) as u8;
        }
    }
    // Ring order of the prototype: the cell quad's corners walk NW,NE,SE,SW
    // in some rotation or reflection; reproduce it on the rectangle.
    let mut merged = Quad {
        d: proto.d,
        n: proto.n,
        material: proto.material,
        flags: proto.flags & !QUAD_LOD_COVERED,
        ..Quad::default()
    };
    for (slot, &quad_corner) in (0..4).zip(first_order(first).iter()) {
        let k = quad_corner;
        merged.v[slot] = index[k];
        merged.color[slot] = colour[k];
        merged.uv[slot] = u16::from(uv[k][0]) | (u16::from(uv[k][1]) << 8);
    }
    let _ = (cell0, s);
    Some(merged)
}

/// For each ring slot of the proto quad, which cell corner (NW, NE, SE, SW)
/// that slot sits at.
fn first_order(c: &Candidate) -> [usize; 4] {
    let mut order = [0usize; 4];
    for (corner, &slot) in c.at.iter().enumerate() {
        order[slot] = corner;
    }
    order
}

/// A whole texture on each sector can share a packet through GP0(E2).
/// Check winding-independent UVs and the lost light samples before doing so.
fn repeat_rectangle<'a>(
    tables: &Tables,
    w: usize,
    h: usize,
    at: impl Fn(usize, usize) -> Option<&'a Candidate>,
) -> Option<Quad> {
    if !(1..=2).contains(&w) || !(1..=2).contains(&h) || w * h == 1 {
        return None;
    }
    let first = at(0, 0)?;
    let mut q = tables.quads[first.quad];
    let uv = first.at.map(|k| q.uv[k]);
    let edge = |a: u16, b: u16| match a ^ b {
        63 => Some(0),
        0x3f00 => Some(8),
        _ => None,
    };
    let x_shift = edge(uv[0], uv[1])?;
    let z_shift = edge(uv[0], uv[3])?;
    if x_shift == z_shift
        || uv[0] ^ uv[2] != 0x3f3f
        || !uv.iter().all(|v| matches!(v, 0 | 63 | 0x3f00 | 0x3f3f))
    {
        return None;
    }
    let mut lights = [0; 4];
    for (corner, (x, z)) in [(0, 0), (w - 1, 0), (w - 1, h - 1), (0, h - 1)]
        .into_iter()
        .enumerate()
    {
        let c = at(x, z)?;
        let src = tables.quads[c.quad];
        let slot = first.at[corner];
        q.v[slot] = src.v[c.at[corner]];
        lights[corner] = src.color[c.at[corner]];
        q.color[slot] = lights[corner];
        let extra = (((w - 1) as u16 * 64) << x_shift) | (((h - 1) as u16 * 64) << z_shift);
        q.uv[slot] = uv[corner] | (extra & (uv[corner] << 1));
    }
    for z in 0..h {
        for x in 0..w {
            let c = at(x, z)?;
            let src = tables.quads[c.quad];
            if c.at.map(|k| src.uv[k]) != uv {
                return None;
            }
            for (i, (u, v)) in [(0, 0), (1, 0), (1, 1), (0, 1)].into_iter().enumerate() {
                let a = (2 * (x + u) / w) as i32;
                let b = (2 * (z + v) / h) as i32;
                for shift in [0, 8, 16] {
                    let channel = |rgb: u32| ((rgb >> shift) & 255u32) as i32;
                    let [nw, ne, se, sw] = lights.map(channel);
                    let expected = 2 * nw + a * (ne - nw) + b * (sw - nw);
                    let actual = 2 * channel(src.color[c.at[i]]);
                    let twist = nw + se - ne - sw;
                    for t in [a.min(b), (a + b - 2).max(0)] {
                        if (expected + t * twist - actual).abs() > 48 {
                            return None;
                        }
                    }
                }
            }
        }
    }
    q.flags2 |= QUAD2_REPEAT;
    Some(q)
}

#[cfg(test)]
mod join_tests {
    use super::*;

    #[test]
    fn repeated_floor_preserves_orientation_and_rejects_light_peaks() {
        let cells = [0, 1, 2, 3].map(|quad| Candidate {
            quad,
            at: [0, 1, 2, 3],
        });
        let mut t = Tables::default();
        for i in 0..4 {
            let v = i * 4;
            t.quads.push(Quad {
                v: [v, v + 1, v + 2, v + 3],
                uv: [0x3f00, 0x3f3f, 0x003f, 0],
                color: [0x404040; 4],
                ..Quad::default()
            });
        }
        let join = |t: &Tables, w, h| repeat_rectangle(t, w, h, |x, z| cells.get(z * 2 + x));
        let sq = join(&t, 2, 2).unwrap();
        assert_eq!(sq.flags2, QUAD2_REPEAT);
        assert_eq!(sq.v, [0, 5, 14, 11]);
        assert_eq!(sq.uv, [0x7f00, 0x7f7f, 0x007f, 0]);
        assert_eq!(join(&t, 2, 1).unwrap().uv, [0x3f00, 0x3f7f, 0x007f, 0]);
        for q in &mut t.quads {
            q.uv.rotate_left(1);
        }
        assert_eq!(join(&t, 2, 1).unwrap().uv, [0x7f3f, 0x003f, 0, 0x7f00]);
        t.quads[3].uv.rotate_left(1);
        assert!(join(&t, 2, 2).is_none());
        t.quads[3].uv.rotate_right(1);
        t.quads[0].color[2] = 0xff4040;
        assert!(join(&t, 2, 2).is_none());
    }

    fn slope() -> Tables {
        let mut tables = Tables::default();
        for (x, z) in [(0, 0), (40, 0), (80, 0), (80, 80), (0, 80)] {
            tables.vertices.push(psx_grid::Vtx {
                x,
                y: 240 - z / 8,
                z,
                pad: 0,
            });
        }
        for v in [[0, 1, 4, 4], [1, 3, 4, 4], [1, 2, 3, 3]] {
            tables.quads.push(Quad {
                flags: QUAD_TRI,
                n: [0, 126, 16],
                d: 236,
                v,
                color: [0x403020; 4],
                uv: v.map(|i| [0, 32, 63, 0x3f3f, 0x3f00][i as usize]),
                ..Quad::default()
            });
        }
        tables
    }

    #[test]
    fn slope_preserves_outer_samples_and_winding() {
        let mut t = slope();
        let join = |t: &Tables| joined_tile(t, &[2, 0, 1], 0, 0, 80).unwrap();
        let q = join(&t);
        assert_eq!(q.v, [0, 2, 3, 4]);
        assert_eq!(q.uv, [0, 63, 0x3f3f, 0x3f00]);
        assert_eq!(q.flags & QUAD_TRI, 0);
        assert_eq!(q.n, t.quads[0].n);
        for face in &mut t.quads {
            face.v.swap(0, 1);
            face.uv.swap(0, 1);
            face.n = [0, -126, -16];
            face.d = -236;
        }
        assert_eq!(join(&t).v, [0, 4, 3, 2]);
    }

    #[test]
    fn split_tiles_keep_holes_steps_material_seams_and_light_peaks() {
        let rejected = |t: &Tables| assert!(joined_tile(t, &[0, 1, 2], 0, 0, 80).is_none());
        let mut t = slope();
        t.quads[2] = t.quads[0];
        rejected(&t);
        let mut t = slope();
        t.vertices[1].y += 1;
        rejected(&t);
        let mut t = slope();
        t.quads[0].material = 1;
        rejected(&t);
        let mut t = slope();
        t.quads[1].uv[0] = 0;
        rejected(&t);
        let mut t = slope();
        for q in &mut t.quads {
            for i in 0..4 {
                if q.v[i] == 1 {
                    q.color[i] = 0x40ff20;
                }
            }
        }
        rejected(&t);
    }

    #[test]
    fn slot_budget_tracks_only_sources_of_retained_patches() {
        let mut lod = Lod {
            blocks: vec![LodBlock::default(); 3],
            quads: vec![Quad::default(); 2],
        };
        let mut covered = vec![1, 2];
        let patch = |block, sources| Patch {
            block,
            sources,
            tile: Quad::default(),
        };
        prioritize(
            &mut lod,
            vec![
                patch(0, vec![1, 2]),
                patch(2, vec![6, 7, 8, 9]),
                patch(1, vec![3, 4, 5]),
            ],
            &mut covered,
            2,
        );
        assert_eq!(covered, [3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(lod.quads.len(), 2);
        assert_eq!(
            lod.blocks
                .iter()
                .map(|b| (b.first, b.count))
                .collect::<Vec<_>>(),
            [(0, 0), (0, 1), (1, 1)]
        );
    }
}
