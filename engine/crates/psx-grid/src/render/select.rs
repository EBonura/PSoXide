//! Cell cull, facing test and corner projection of one room.

/// Height of the lid slab the open columns are bounded by, runtime units.
const SKY_LID: i32 = 9;
/// Runtime units a cell's box is grown by on every side before the vertical
/// frustum test, so a vertex the cook snapped just past the cell edge or its
/// recorded height range still counts as inside.
const CELL_BOX_SLACK: i32 = 2;
use psx_gte::math::Vec3I16 as GteVec3I16;
use psx_gte::scene;

use super::*;

/// Floor of `a / b` for a non-zero `b` of either sign.
fn div_floor_i32(a: i32, b: i32) -> i32 {
    let q = a / b;
    if a % b != 0 && ((a < 0) != (b < 0)) {
        q - 1
    } else {
        q
    }
}

/// Ceiling of `a / b` for a non-zero `b` of either sign.
fn div_ceil_i32(a: i32, b: i32) -> i32 {
    let q = a / b;
    if a % b != 0 && ((a < 0) == (b < 0)) {
        q + 1
    } else {
        q
    }
}

/// The two axis bits and adjacent sign bit index a single scratchpad
/// lookup. Construct this once per room rather than negating per face.
#[inline(always)]
fn signed_axes([x, y, z]: [i32; 3]) -> [i32; 8] {
    const _: () = assert!(QUAD_AXIS_NEG == 4 << QUAD_AXIS_SHIFT);
    [
        x,
        y,
        z,
        0,
        x.wrapping_neg(),
        y.wrapping_neg(),
        z.wrapping_neg(),
        0,
    ]
}

#[inline(always)]
fn axis_front(axes: &[i32; 8], flags: u8, d: i16) -> bool {
    axes[usize::from((flags >> QUAD_AXIS_SHIFT) & 7)] > i32::from(d)
}

// Projection overwrites this marker with the outcode before the next room.
const QUEUED: u16 = 1 << 15;
const _: () = assert!(QUEUED & (NEAR | OFF_ANY | CHECK_SPAN) == 0);

/// Append each previously unseen vertex in ring order. Even adjacent indices
/// may alias (a triangle repeats the last vertex).
///
/// # Safety
/// All four indices must address initialized screen entries. The disjoint
/// work buffer must have room for every still unmarked vertex.
#[inline(always)]
unsafe fn queue_corners(screen: *mut GridScreen, mut next: *mut u16, quad: &Quad) -> *mut u16 {
    let indices = &quad.v;
    #[cfg(not(all(target_arch = "mips", target_endian = "little")))]
    for &v in indices {
        // SAFETY: the marker prevents a second append even within this face.
        unsafe {
            let slot = &mut (*screen.add(usize::from(v))).code;
            if *slot != QUEUED {
                *slot = QUEUED;
                next.write(v);
                next = next.add(1);
            }
        }
    }
    #[cfg(all(target_arch = "mips", target_endian = "little"))]
    {
        const _: () = assert!(core::mem::size_of::<GridScreen>() == 8);
        const _: () = assert!(core::mem::offset_of!(GridScreen, code) == 6);
        const _: () = assert!(core::mem::align_of::<Quad>() >= 4);
        const _: () = assert!(core::mem::offset_of!(Quad, v) % 4 == 0);
        // SAFETY: the two aligned loads span exactly the four indices.
        // Schedule the next index and address during load
        // and branch delays, but never read its marker before the previous
        // store. Each branch skips only the three append instructions.
        unsafe {
            core::arch::asm!(
                ".set push", ".set noreorder",
                "lw {a}, 0({src})",
                "lw {cd}, 4({src})",
                "srl {b}, {a}, 16",
                "andi {a}, {a}, 65535",
                "sll {addr}, {a}, 3",
                "addu {addr}, {addr}, {base}",
                "lhu {code}, 6({addr})",
                "sll {other}, {b}, 3",
                "beq {code}, {mark}, 2f",
                "addu {other}, {other}, {base}",
                "sh {mark}, 6({addr})",
                "sh {a}, 0({next})",
                "addiu {next}, {next}, 2",
                "2:",
                "lhu {code}, 6({other})",
                "andi {a}, {cd}, 65535",
                "beq {code}, {mark}, 3f",
                "sll {addr}, {a}, 3",
                "sh {mark}, 6({other})",
                "sh {b}, 0({next})",
                "addiu {next}, {next}, 2",
                "3:",
                "addu {addr}, {addr}, {base}",
                "srl {b}, {cd}, 16",
                "lhu {code}, 6({addr})",
                "sll {other}, {b}, 3",
                "beq {code}, {mark}, 4f",
                "addu {other}, {other}, {base}",
                "sh {mark}, 6({addr})",
                "sh {a}, 0({next})",
                "addiu {next}, {next}, 2",
                "4:",
                "lhu {code}, 6({other})",
                "nop",
                "beq {code}, {mark}, 5f",
                "nop",
                "sh {mark}, 6({other})",
                "sh {b}, 0({next})",
                "addiu {next}, {next}, 2",
                "5:",
                ".set pop",
                src = in(reg) indices.as_ptr(), base = in(reg) screen,
                mark = in(reg) u32::from(QUEUED), next = inout(reg) next,
                a = out(reg) _, b = out(reg) _, cd = out(reg) _, code = out(reg) _,
                addr = out(reg) _, other = out(reg) _,
                options(nostack),
            );
        }
    }
    next
}

/// Bound the row before visiting any cells. The closest y and z together
/// give the widest possible x span. Expand on each axis for snapped corners.
fn far_span(
    [nx, ny, nz]: [i32; 3],
    limit: i32,
    [y0, y1]: [i32; 2],
    [z0, z1]: [i32; 2],
    end: i32,
) -> Option<(i32, i32)> {
    let closest = |n: i32, lo: i32, hi: i32| {
        n * if n < 0 {
            hi + CELL_BOX_SLACK
        } else {
            lo - CELL_BOX_SLACK
        }
    };
    let remaining = limit.saturating_sub(closest(ny, y0, y1) + closest(nz, z0, z1));
    if remaining < closest(nx, 0, end) {
        return None;
    }
    // Avoid a divide when the whole row fits, including a straight view.
    if remaining >= -closest(-nx, 0, end) {
        return Some((0, end));
    }
    // Keep a cell that only touches the plane at its right edge.
    if nx > 0 {
        Some((0, div_floor_i32(remaining, nx) + CELL_BOX_SLACK))
    } else {
        Some((div_ceil_i32(remaining, nx) - CELL_BOX_SLACK - 1, end))
    }
}

/// Test the most favourable corner of the row at each baked height.
/// Bits 3..7 line up with flags2 bits 2..6 after the LOD bit shifts
/// into place. The last bit is the intermediate height.
#[inline(always)]
fn upper_face_mask(normal: [i32; 3], rest: i32, left: i32, right: i32, heights: &[i32; 5]) -> u8 {
    if normal[1] >= 0 {
        return 0;
    }
    let x = if normal[0] < 0 {
        left - CELL_BOX_SLACK
    } else {
        right + CELL_BOX_SLACK
    };
    let best = rest.wrapping_add(normal[0].wrapping_mul(x));
    let [a, b, c, d, extra] = *heights;
    ((best.wrapping_add(extra) >> 31) as u8 & 128)
        | ((best.wrapping_add(a) >> 31) as u8 & 8)
        | ((best.wrapping_add(b) >> 31) as u8 & 16)
        | ((best.wrapping_add(c) >> 31) as u8 & 32)
        | ((best.wrapping_add(d) >> 31) as u8 & 64)
}

impl GridRenderer {
    /// Frustum cull by row spans. For each grid row, the near, left and right
    /// planes bound an interval of x; the columns inside it are queued. The
    /// vertical planes can reject a whole cell or just its upper faces.
    /// Check the sky separately, even for a rejected cell.
    #[inline(never)]
    pub(super) fn select_cells(
        &mut self,
        room: &RoomView<'_>,
        frustum: &FrustumPlanes,
        size: i32,
        camera: [i32; 3],
        doorway: Option<doorway::Doorway>,
        hidden: &[u32; 32],
        frame: &mut GridFrame,
    ) {
        let head = room.col.header;
        let (grid_w, grid_d) = (usize::from(head.width), usize::from(head.depth));
        let out = self.cells.as_mut_ptr();
        let far_out = self.far.as_mut_ptr();
        let mut count = 0usize;
        let mut sky = 0u8;
        // Distance LOD: blocks whose centre is further than `far_cells`
        // sectors (Chebyshev) from the camera draw merged quads.
        self.lod_queue.clear();
        let shift = u32::from(head.lod_shift);
        let far_cells = i32::from(head.lod_far_cells);
        let lod = far_cells != 0 && !room.render.lod_blocks.is_empty();
        let blocks_w = (grid_w + (1 << shift) - 1) >> shift;
        let (camera_cx, camera_cz) = (
            div_floor_i32(camera[0], size),
            div_floor_i32(camera[2], size),
        );
        let frame_stamp = self.frame;
        // Sky: the first queued open cell whose block column (from the block's
        // lowest geometry up to the room's top plus a lid slab) is inside the
        // whole frustum shows the sky. Each block is tested once.
        let have_blocks = !room.render.lod_blocks.is_empty();
        let mut sky_seen = false;
        let planes = &frustum.planes;
        let (top, bottom) = (planes[3].0, planes[4].0);
        let (y_lo, y_hi) = (i32::from(head.min_y), i32::from(head.max_y));
        let heights =
            face_bands(y_lo, y_hi, head.flags).map(|y| bottom[1].wrapping_mul(y - CELL_BOX_SLACK));
        let width = grid_w as i32;
        let row_end = width * size;
        let row_bits = u32::MAX
            .checked_shr(32u32.saturating_sub(width as u32))
            .unwrap_or(0);
        let top_step = top[0].wrapping_mul(size);
        let bottom_step = bottom[0].wrapping_mul(size);
        for cz in 0..grid_d {
            let mut mask = hidden.get(cz).copied().unwrap_or(0);
            if mask & row_bits == row_bits {
                continue;
            }
            let z0 = (cz as i32) * size;
            let z1 = z0 + size;
            let (mut lo, mut hi) = doorway
                .map(|d| d.span(z0, z1))
                .unwrap_or((-(1 << 20), 1 << 20));
            if let Some(limit) = frustum.far_dot {
                let Some((left, right)) =
                    far_span(planes[0].0, limit, [y_lo, y_hi], [z0, z1], row_end)
                else {
                    continue;
                };
                lo = lo.max(left);
                hi = hi.min(right);
            }
            let mut empty = false;
            for (index, (normal, constant)) in planes.iter().take(3).enumerate() {
                let error = if index == 0 { 0 } else { frustum.side_error };
                // The point of the row slab that maximises the plane distance
                // apart from x.
                let y = if normal[1] > 0 { y_hi } else { y_lo };
                let z = if normal[2] > 0 { z1 } else { z0 };
                let rest = normal[1]
                    .wrapping_mul(y)
                    .wrapping_add(normal[2].wrapping_mul(z))
                    .wrapping_add(*constant)
                    .wrapping_add(error);
                // Visible needs `normal.x * x + rest >= 0`.
                let need = rest.wrapping_neg();
                let nx = normal[0];
                // The room starts at x=0. A positive need can only be
                // met by a positive slope. Otherwise only a falling
                // plane can tighten the span. Both quotients are nonnegative.
                if need > 0 {
                    if nx <= 0 {
                        empty = true;
                        break;
                    }
                    lo = lo.max(1 + (need - 1) / nx);
                } else if nx < 0 {
                    hi = hi.min(need / nx);
                }
            }
            if empty || lo > hi || hi < 0 || lo >= row_end {
                continue;
            }
            // Clip to the room before dividing. A wide cone frequently
            // covers the whole row, and both remaining dividends are positive.
            let first = if lo <= 0 { 0 } else { lo / size };
            let last = if hi >= row_end { width - 1 } else { hi / size };
            // What a cell box adds to the top and bottom planes' distance is
            // its x and y terms; the row fixes the rest, with the rounding
            // band folded in so "outside" is a negative sum.
            let row_rest = |normal: &[i32; 3], constant: i32| {
                let z = if normal[2] < 0 {
                    z0 - CELL_BOX_SLACK
                } else {
                    z1 + CELL_BOX_SLACK
                };
                normal[2]
                    .wrapping_mul(z)
                    .wrapping_add(constant)
                    .wrapping_add(frustum.side_error)
            };
            let top_rest = row_rest(&top, planes[3].1);
            let bottom_rest = row_rest(&bottom, planes[4].1);
            let hide = upper_face_mask(
                bottom,
                bottom_rest,
                first * size,
                (last + 1) * size,
                &heights,
            );
            let row = cz * grid_w;
            if width <= 32 && first < last {
                if let Some((l, r)) =
                    doorway.and_then(|d| d.gap(z0 - CELL_BOX_SLACK, z1 + CELL_BOX_SLACK))
                {
                    // Include cell bounds slack on both sides of the wall.
                    let a = div_ceil_i32(l + CELL_BOX_SLACK + 1, size).max(first);
                    let b = div_floor_i32(r - CELL_BOX_SLACK - 1, size).min(last + 1);
                    if a < b {
                        mask |= (u32::MAX << a) & (u32::MAX >> (32 - b));
                    }
                }
            }
            // The maximizing X corner advances by exactly one sector, even
            // over gaps. Carry the two plane distances through the row.
            let start = |nx: i32, rest: i32| {
                let edge = if nx < 0 {
                    -CELL_BOX_SLACK
                } else {
                    size + CELL_BOX_SLACK
                };
                rest.wrapping_add(nx.wrapping_mul(first * size + edge))
            };
            let mut top_x = start(top[0], top_rest);
            let mut bottom_x = start(bottom[0], bottom_rest);
            for cx in first..=last {
                let t = top_x;
                let b = bottom_x;
                top_x = t.wrapping_add(top_step);
                bottom_x = b.wrapping_add(bottom_step);
                if (mask >> (cx & 31)) & 1 != 0 {
                    continue;
                }
                let index = row + cx as usize;
                // SAFETY: 0 <= cx < width and cz < depth, and the view proved
                // `cells.len() == width * depth`.
                let cell = unsafe { room.render.cells.get_unchecked(index) };
                if cell.count != 0 {
                    let mut far = 0u8;
                    if lod && cell.flags & CELL_HAS_LOD != 0 {
                        let (bx, bz) = (cx >> shift, (cz as i32) >> shift);
                        let half = (1i32 << shift) >> 1;
                        let dx = ((bx << shift) + half - camera_cx).abs();
                        let dz = ((bz << shift) + half - camera_cz).abs();
                        if dx.max(dz) > far_cells {
                            far = 1;
                            let block = bz as usize * blocks_w + bx as usize;
                            // SAFETY: the cook writes one block per
                            // (bw * bd) and the renderer was sized for it.
                            let stamp = unsafe { self.block_stamp.get_unchecked_mut(block) };
                            if *stamp != frame_stamp {
                                *stamp = frame_stamp;
                                // SAFETY: as above.
                                let block = unsafe { room.render.lod_blocks.get_unchecked(block) };
                                let first = usize::from(block.first);
                                for q in first..first + usize::from(block.count) {
                                    self.lod_queue.push(q as u16);
                                }
                            }
                        }
                    }
                    // A cell wholly above or below the view draws nothing, and
                    // the row spans never test those planes. A far cell stays:
                    // its block's merged quads stand in for it. The sky test
                    // below still sees every cell, as before.
                    let above_or_below = far == 0 && {
                        // The box corner farthest along each plane's normal,
                        // against the distance the row's terms already hold.
                        let (y_min, y_max) = (
                            i32::from(cell.min_y) - CELL_BOX_SLACK,
                            i32::from(cell.max_y) + CELL_BOX_SLACK,
                        );
                        let y = |normal: &[i32; 3]| if normal[1] < 0 { y_min } else { y_max };
                        t.wrapping_add(top[1].wrapping_mul(y(&top))) < 0
                            || b.wrapping_add(bottom[1].wrapping_mul(y(&bottom))) < 0
                    };
                    if !above_or_below {
                        // SAFETY: at most one entry per cell, and `cells`
                        // holds capacity for every cell of the largest room.
                        unsafe {
                            *out.add(count) = index as u16;
                            // Parallel to `cells`, same capacity.
                            *far_out.add(count) = far | hide;
                        }
                        count += 1;
                    }
                    if cell.flags & CELL_OPEN_SKY != 0 && !sky_seen {
                        if have_blocks {
                            let (bx, bz) = ((cx >> shift) as usize, cz >> shift);
                            let block = bz * blocks_w + bx;
                            // SAFETY: the cook writes one block per (bw * bd).
                            let stamp = unsafe { self.sky_stamp.get_unchecked_mut(block) };
                            if *stamp != frame_stamp {
                                *stamp = frame_stamp;
                                // SAFETY: as above.
                                let b = unsafe { room.render.lod_blocks.get_unchecked(block) };
                                if b.flags & BLOCK_OPEN_SKY != 0 {
                                    let edge = 1i32 << shift;
                                    let x0 = (bx as i32) * edge * size;
                                    let z0 = (bz as i32) * edge * size;
                                    let x1 = (x0 + edge * size).min(width * size);
                                    let z1 = (z0 + edge * size).min((grid_d as i32) * size);
                                    let c = |v: i32| {
                                        v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
                                    };
                                    let lo = GteVec3I16 {
                                        x: c(x0),
                                        y: b.min_y,
                                        z: c(z0),
                                    };
                                    let hi = GteVec3I16 {
                                        x: c(x1),
                                        y: c(y_hi + SKY_LID),
                                        z: c(z1),
                                    };
                                    sky_seen = frustum.cull_aabb(lo, hi, CLIP_ALL_PLANES).is_some();
                                }
                            }
                        } else {
                            sky_seen = true;
                        }
                    }
                    sky |= cell.flags;
                }
            }
        }
        // SAFETY: `count` never exceeds the capacity.
        unsafe {
            self.cells.set_len(count);
            self.far.set_len(count);
        }
        frame.lod_quads = self.lod_queue.len() as u16;
        frame.cells_visible = count as u16;
        let _ = sky;
        frame.sky_visible = sky_seen;
    }

    /// Drop quads facing away from the camera and queue the corners of the
    /// rest. Cells in a far block skip the quads a merged quad replaces; the
    /// block's merged quads are tested and queued after the cells, as indices
    /// past the cell quads.
    #[inline(never)]
    pub(super) fn select_quads(
        &mut self,
        room: &RoomView<'_>,
        frustum: &FrustumPlanes,
        size: i32,
        camera: [i32; 3],
        switches: u32,
        frame: &mut GridFrame,
    ) {
        let [cx, cy, cz] = camera;
        let axes = signed_axes(camera);
        // Projection consumes the entire work list before emit, replacing
        // each marker with an outcode. No other phase needs the old code.
        // Sharing this slot saves two bytes per vertex without a clear pass.
        let screen = self.screen.as_mut_ptr();
        let quads_out = self.quads.as_mut_ptr();
        let work_out = self.work.as_mut_ptr();
        let mut quad_count = 0usize;
        let mut tested = 0usize;
        let mut replaced = 0usize;
        let mut next_work = work_out;
        let quad_total = room.render.quads.len();
        macro_rules! queue {
            ($quad:expr, $slot:expr, $skip:expr) => {{
                let quad: &Quad = $quad;
                let flags = quad.flags;
                let masked = u16::from_le_bytes([flags, quad.flags2]) & $skip;
                if masked != 0 {
                    replaced += usize::from(masked & u16::from(QUAD_LOD_COVERED) != 0);
                } else {
                    tested += 1;
                    let front = if flags & QUAD_DOUBLE != 0 {
                        true
                    } else if flags & QUAD_AXIS != 0 {
                        axis_front(&axes, flags, quad.d)
                    } else {
                        (i32::from(quad.n[0]) * cx
                            + i32::from(quad.n[1]) * cy
                            + i32::from(quad.n[2]) * cz)
                            >> 7
                            > i32::from(quad.d)
                    };
                    if front {
                        // SAFETY: at most one entry per quad, and `quads`
                        // holds capacity for every quad of the largest room.
                        unsafe {
                            *quads_out.add(quad_count) = $slot as u16;
                        }
                        quad_count += 1;
                        // SAFETY: validation proved every index is below the
                        // vertex count, which sized the screen cache and the
                        // work queue (each vertex is queued at most once).
                        unsafe {
                            next_work = queue_corners(screen, next_work, quad);
                        }
                    }
                }
            }};
        }
        for (i, &cell_index) in self.cells.iter().enumerate() {
            // SAFETY: cell indices were produced from valid grid coordinates.
            let cell = unsafe { room.render.cells.get_unchecked(usize::from(cell_index)) };
            // SAFETY: parallel to `cells`.
            let selection = unsafe { *self.far.get_unchecked(i) };
            // Bit zero tests LOD coverage. The five height bits land in flags2,
            // leaving the repeat and multi-cell flags untouched. A covered
            // face counts as replaced even if its height also excludes it.
            let skip = u16::from(selection) << 7;
            let first = usize::from(cell.first);
            for q in first..first + usize::from(cell.count) {
                // SAFETY: validation proved first + count <= quads.len().
                let quad = unsafe { room.render.quads.get_unchecked(q) };
                queue!(quad, q, skip);
            }
        }
        let no_skip = core::hint::black_box(0u16);
        for &l in &self.lod_queue {
            // SAFETY: queued from valid LOD block ranges.
            let quad = unsafe { room.render.lod_quads.get_unchecked(usize::from(l)) };
            queue!(quad, quad_total + usize::from(l), no_skip);
        }
        // Free planes are not in any cell: each is frustum-tested as a box
        // and its run of quads goes through the same facing test.
        let clamp16 = |v: i32| v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        for plane in room.render.plane_refs {
            // A plane or mesh a logic record switches off is not drawn.
            if !visual_switch::shown(plane.flags, switches) {
                continue;
            }
            let lo = GteVec3I16 {
                x: clamp16(i32::from(plane.x0) * size),
                y: plane.min_y,
                z: clamp16(i32::from(plane.z0) * size),
            };
            let hi = GteVec3I16 {
                x: clamp16((i32::from(plane.x1) + 1) * size),
                y: plane.max_y,
                z: clamp16((i32::from(plane.z1) + 1) * size),
            };
            if frustum.cull_aabb(lo, hi, CLIP_ALL_PLANES).is_none() {
                continue;
            }
            let first = usize::from(plane.quad);
            for q in first..first + usize::from(plane.count) {
                // SAFETY: validation proved quad + count <= quads.len().
                let quad = unsafe { room.render.quads.get_unchecked(q) };
                queue!(quad, q, no_skip);
            }
        }
        // SAFETY: the counts above never exceed the capacities.
        unsafe {
            self.quads.set_len(quad_count);
            self.work.set_len(next_work.offset_from_unsigned(work_out));
        }
        frame.quads_visible = quad_count as u16;
        frame.backface_culled = (tested - quad_count) as u16;
        frame.lod_replaced = replaced as u16;
    }

    /// Project every queued corner, three per GTE command.
    #[inline(never)]
    pub(super) fn project_corners(
        &mut self,
        room: &RoomView<'_>,
        screen: [i32; 2],
        near_sz: u16,
        frame: &mut GridFrame,
    ) {
        let count = self.work.len();
        frame.vertices_projected = count as u16;
        let out = self.screen.as_mut_ptr();
        let work = self.work.as_ptr();
        let vertex = |index: u16| -> GteVec3I16 {
            // SAFETY: queued indices are below the vertex count.
            let v = unsafe { room.render.vertices.get_unchecked(usize::from(index)) };
            GteVec3I16::new(v.x, v.y, v.z)
        };
        let store = |index: u16, p: scene::Projected| {
            let sx = i32::from(p.sx);
            let sy = i32::from(p.sy);
            // A corner at or behind the near plane has no meaningful screen
            // position (the GTE saturates the divide), so it carries only the
            // NEAR bit and the quad takes the clipping path instead of being
            // rejected on garbage coordinates.
            let mut code = span_code(p.sx, p.sy);
            if p.sz < near_sz {
                code = NEAR;
            } else {
                if sx < 0 {
                    code |= OFF_LEFT;
                }
                if sx >= screen[0] {
                    code |= OFF_RIGHT;
                }
                if sy < 0 {
                    code |= OFF_TOP;
                }
                if sy >= screen[1] {
                    code |= OFF_BOTTOM;
                }
            }
            // SAFETY: as above.
            unsafe {
                *out.add(usize::from(index)) = GridScreen {
                    sxy: psx_hw::gpu::pack_vertex(p.sx, p.sy),
                    sz: p.sz,
                    code,
                };
            }
        };
        let mut i = 0;
        while i + 3 <= count {
            // SAFETY: i + 2 < count.
            let (a, b, c) = unsafe { (*work.add(i), *work.add(i + 1), *work.add(i + 2)) };
            let p = scene::project_triangle_scheduled(vertex(a), vertex(b), vertex(c));
            store(a, p[0]);
            store(b, p[1]);
            store(c, p[2]);
            i += 3;
        }
        while i < count {
            // SAFETY: i < count.
            let a = unsafe { *work.add(i) };
            store(a, scene::project_vertex_scheduled(vertex(a)));
            i += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fitted_bounds_keep_every_grazing_face_and_are_safe_for_legacy_readers() {
        for (lo, hi) in [(-15, 640), (0, 1200), (-300, -299), (-32768, 32767)] {
            let old = face_bands(lo, hi, 0);
            for config in 0..=255 {
                let bands = face_bands(lo, hi, (config << 8) | 0x7f);
                let [a, b, c, d, e] = bands;
                assert!(a <= b && b <= e && e <= c && c <= d && d <= hi);
                let heights = bands.map(|y| -4096 * (y - CELL_BOX_SLACK));
                for (index, y) in bands.into_iter().enumerate() {
                    assert!(y >= old[index]);
                    let bit = 8u8 << index;
                    let test = |rest| upper_face_mask([0, -4096, 0], rest, 0, 80, &heights) & bit;
                    assert_eq!(test(-heights[index]), 0);
                    assert_eq!(test(-heights[index] - 1), bit);
                }
            }
        }
    }
    #[test]
    fn intermediate_band_never_rejects_a_visible_corner() {
        for step in 0..=101 {
            let lo = -211;
            let hi = lo + 8 * step + 7;
            let y = lo + step * 3 + (step + 1) / 2;
            for ny in [-15001, -3, -2, -1, 0, 1] {
                let tangent = -ny * (y - CELL_BOX_SLACK);
                let hidden = |rest| {
                    upper_face_mask(
                        [0, ny, 0],
                        rest,
                        0,
                        80,
                        &face_bands(lo, hi, 0).map(|y| ny * (y - CELL_BOX_SLACK)),
                    ) & 128
                        != 0
                };
                assert!(!hidden(tangent));
                assert_eq!(hidden(tangent - 1), ny < 0);
                assert_eq!(hidden(tangent + ny), ny < 0);
            }
        }
    }

    #[test]
    fn upper_face_mask_keeps_grazing_rows_and_handles_both_pan_directions() {
        let (left, right) = (240, 560);
        for nx in [-15000, -1, 0, 1, 15000] {
            for ny in [-11000, -1, 0, 1, 11000] {
                for (lo, hi) in [(-200, 601), (0, 640), (640, 640)] {
                    for k in 2..=5 {
                        let mid = lo + (hi - lo) / 8 * k;
                        let best = [left - 2, right + 2]
                            .into_iter()
                            .map(|x| nx * x + ny * (mid - 2))
                            .max()
                            .unwrap();
                        for offset in [-1, 0, 1] {
                            let mask = upper_face_mask(
                                [nx, ny, 0],
                                offset - best,
                                left,
                                right,
                                &face_bands(lo, hi, 0).map(|y| ny * (y - CELL_BOX_SLACK)),
                            );
                            assert_eq!(mask & (1 << (k + 1)) != 0, ny < 0 && offset < 0);
                            assert_eq!(mask & !(crate::format::QUAD2_HEIGHT << 1), 0);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn far_span_keeps_every_cell_touching_the_plane_including_snap_slack() {
        let size = 80;
        let end = 21 * size;
        for nx in [-12288, -8463, -1, 0, 1, 8463, 12288] {
            for ny in [-2600, 0, 2600] {
                for nz in [-8192, 0, 8192] {
                    let y = [-240, 960];
                    let z = [1360, 1440];
                    let dot = |x: i32| {
                        nx * x
                            + (ny * (y[0] - 2)).min(ny * (y[1] + 2))
                            + (nz * (z[0] - 2)).min(nz * (z[1] + 2))
                    };
                    for x in (0..end).step_by(size as usize) {
                        let nearest = dot(x - 2).min(dot(x + size + 2));
                        for limit in [nearest - 1, nearest, nearest + 1] {
                            let span = far_span([nx, ny, nz], limit, y, z, end);
                            let selected = span.is_some_and(|(lo, hi)| lo < x + size && hi >= x);
                            assert_eq!(selected, nearest <= limit);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn corner_queue_preserves_first_use_across_every_alias_and_marker_pattern() {
        for pattern in 0..256usize {
            let indices = core::array::from_fn(|i| ((pattern >> (2 * i)) & 3) as u16);
            for seen in 0..16usize {
                let mut screen: [GridScreen; 4] = core::array::from_fn(|i| GridScreen {
                    code: if seen & (1 << i) != 0 {
                        QUEUED
                    } else {
                        NEAR | OFF_ANY
                    },
                    ..GridScreen::default()
                });
                let mut expected = [u16::MAX; 4];
                let mut count = 0;
                for &v in &indices {
                    if seen & (1 << v) == 0 && !expected.contains(&v) {
                        expected[count] = v;
                        count += 1;
                    }
                }
                let mut work = [u16::MAX; 4];
                let start = work.as_mut_ptr();
                let quad = Quad {
                    v: indices,
                    ..Quad::default()
                };
                // SAFETY: all indices are below four, with four work slots.
                let end = unsafe { queue_corners(screen.as_mut_ptr(), start, &quad) };
                assert_eq!(end, start.wrapping_add(count));
                assert_eq!(work, expected);
                for (i, slot) in screen.iter().enumerate() {
                    assert_eq!(
                        slot.code == QUEUED,
                        seen & (1 << i) != 0 || indices.contains(&(i as u16))
                    );
                }
            }
        }
    }

    #[test]
    fn signed_lookup_matches_facing_including_coplanar_and_unrelated_flags() {
        for camera in [[-32768, 0, 32767], [10, -30, -8], [-60000, 40000, 65535]] {
            let axes = signed_axes(camera);
            for flags in 0..=u8::MAX {
                let axis = usize::from((flags >> QUAD_AXIS_SHIFT) & 3);
                if flags & QUAD_AXIS == 0 || axis == 3 {
                    continue;
                }
                let c = camera[axis];
                let signed = if flags & QUAD_AXIS_NEG != 0 { -c } else { c };
                for d in [i16::MIN, -30, -10, -8, 0, 8, 10, 30, i16::MAX] {
                    assert_eq!(axis_front(&axes, flags, d), signed > i32::from(d));
                }
            }
        }
    }
}
