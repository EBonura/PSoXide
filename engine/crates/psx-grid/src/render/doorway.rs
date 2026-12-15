//! Conservative row spans for enclosed rooms with openings on their end walls.
//! Only use this for sealed architecture. Outdoor levels may see over a wall.
use crate::Portal;

/// Can a sealed room's end wall hide a whole object outside the room?
/// All coordinates are local to the camera room. Side exits, incomplete
/// portal data and objects crossing the wall must keep drawing.
#[must_use]
pub fn end_wall_hides_box(
    eye: [i32; 3],
    depth: i32,
    portals: &[Portal],
    min: [i32; 3],
    max: [i32; 3],
) -> bool {
    end_wall_hides_box_with(eye, depth, portals, min, max, None)
}

/// As [`end_wall_hides_box`], allowing fully opaque shutters to close individual
/// openings. Pass the current opaque slab bounds in camera-room coordinates.
#[inline(never)]
#[must_use]
pub fn end_wall_hides_box_with(
    eye: [i32; 3],
    depth: i32,
    portals: &[Portal],
    min: [i32; 3],
    max: [i32; 3],
    shutter: Option<([i32; 3], [i32; 3])>,
) -> bool {
    if portals.is_empty() || !(0..=depth).contains(&eye[2]) || depth > 32767 || min[2] > max[2] {
        return false;
    }
    let (wall, near, far) = if min[2] > depth {
        (depth, min[2] - eye[2], max[2] - eye[2])
    } else if max[2] < 0 && min[2] >= -32767 {
        (0, eye[2] - max[2], eye[2] - min[2])
    } else {
        return false;
    };
    let distance = (eye[2] - wall).abs();
    if distance < 4 || far > 32767 || near > far {
        return false;
    }
    let mut found = false;
    for portal in portals {
        let plane = i32::from(portal.v[0][2]);
        if (plane != 0 && plane != depth) || portal.v.iter().any(|v| i32::from(v[2]) != plane) {
            return false;
        }
        if plane != wall {
            continue;
        }
        found = true;
        if let Some((lo, hi)) = shutter {
            if !(lo[2]..=hi[2]).contains(&eye[2])
                && portal
                    .v
                    .iter()
                    .all(|v| (0..3).all(|a| (lo[a]..=hi[a]).contains(&i32::from(v[a]))))
            {
                continue;
            }
        }
        // For each opening, separation on either axis rules out all
        // rays to the box. Cross-multiply at both depths to avoid rounding.
        let mut separated = false;
        for axis in 0..2 {
            if [eye[axis], min[axis], max[axis]]
                .iter()
                .any(|v| v.unsigned_abs() > 32767)
                || min[axis] > max[axis]
            {
                return false;
            }
            let mut lo = i32::MAX;
            let mut hi = i32::MIN;
            for v in portal.v {
                lo = lo.min(i32::from(v[axis]));
                hi = hi.max(i32::from(v[axis]));
            }
            let left = lo - eye[axis] - 4;
            let right = hi - eye[axis] + 4;
            if left < -65535 || right > 65535 {
                return false;
            }
            if (max[axis] - eye[axis]) * distance < (left * near).min(left * far)
                || (min[axis] - eye[axis]) * distance > (right * near).max(right * far)
            {
                separated = true;
                break;
            }
        }
        if !separated {
            return false;
        }
    }
    found
}

/// For disjoint sealed rooms, a ray to the distant room must pass both
/// the camera room's exit and the distant room's facing entrance.
/// `offset` is the distant origin relative to the camera room origin.
#[must_use]
pub fn entrances_hidden(
    eye: [i32; 3],
    depth: i32,
    exits: &[Portal],
    offset: [i32; 3],
    other_depth: i32,
    entrances: &[Portal],
) -> bool {
    if !(1..=32767).contains(&other_depth) || offset.iter().any(|v| v.unsigned_abs() > 32767) {
        return false;
    }
    let edge = if offset[2] > depth {
        0
    } else if offset[2] + other_depth < 0 {
        other_depth
    } else {
        return false;
    };
    let mut found = false;
    for p in entrances {
        let plane = i32::from(p.v[0][2]);
        if (plane != 0 && plane != other_depth) || p.v.iter().any(|v| i32::from(v[2]) != plane) {
            return false;
        }
        if plane != edge {
            continue;
        }
        found = true;
        let mut lo = [i32::MAX; 3];
        let mut hi = [i32::MIN; 3];
        for v in p.v {
            for axis in 0..3 {
                let n = offset[axis] + i32::from(v[axis]);
                lo[axis] = lo[axis].min(n - 4);
                hi[axis] = hi[axis].max(n + 4);
            }
        }
        if !end_wall_hides_box(eye, depth, exits, lo, hi) {
            return false;
        }
    }
    found
}

#[derive(Clone, Copy)]
pub(super) struct Doorway {
    x: i32,
    z: i32,
    left: i32,
    right: i32,
    gap: Option<(i32, i32)>,
}

impl Doorway {
    pub(super) fn new(eye: [i32; 3], depth: i32, portals: &[Portal]) -> Option<Self> {
        let [x, _, z] = eye;
        let edge = if z < 0 { 0 } else { depth };
        let distance = (z - edge).abs();
        // Fall back to the full frustum at the threshold, inside the room,
        // or outside the fixed-point envelope for the projection below.
        if (0..=depth).contains(&z) || distance < 32 || distance + depth > 32767 {
            return None;
        }
        let mut min = i32::MAX;
        let mut max = i32::MIN;
        for portal in portals {
            let plane = i32::from(portal.v[0][2]);
            if (plane != 0 && plane != depth) || portal.v.iter().any(|v| i32::from(v[2]) != plane) {
                return None;
            }
            if plane == edge {
                for v in portal.v {
                    min = min.min(i32::from(v[0]));
                    max = max.max(i32::from(v[0]));
                }
            }
        }
        if min > max || x.unsigned_abs() > 32767 {
            return None;
        }
        // Q8 slopes rounded outwards, including a small seam allowance.
        let left = ((min - x - 3) << 8) / distance - 1;
        let right = ((max - x + 3) << 8) / distance + 1;
        if left < -65535 || right > 65535 {
            return None;
        }
        // Split at the middle of the combined opening. Bound each group
        // independently, including overlapping and unordered portal pieces.
        // A portal crossing the split closes the gap conservatively.
        let mid = (min + max) >> 1;
        let (mut end, mut start) = (min, max);
        for p in portals {
            if i32::from(p.v[0][2]) != edge {
                continue;
            }
            let (mut l, mut r) = (max, min);
            for v in p.v {
                l = l.min(i32::from(v[0]));
                r = r.max(i32::from(v[0]));
            }
            if r <= mid {
                end = end.max(r);
            } else if l >= mid {
                start = start.min(l);
            } else {
                end = max;
                break;
            }
        }
        let gap = (start - end > 6).then(|| {
            (
                ((end - x + 3) << 8) / distance + 1,
                ((start - x - 3) << 8) / distance - 1,
            )
        });
        Some(Self {
            x,
            z,
            left,
            right,
            gap,
        })
    }

    /// Open interval between the two projected cones over the entire row.
    pub(super) fn gap(self, z0: i32, z1: i32) -> Option<(i32, i32)> {
        let (end, start) = self.gap?;
        let (a, b) = Self {
            left: start,
            right: end,
            ..self
        }
        .span(z0, z1);
        (b < a).then_some((b, a))
    }

    pub(super) fn span(self, z0: i32, z1: i32) -> (i32, i32) {
        let a = (z0 - self.z).abs();
        let b = (z1 - self.z).abs();
        let lo = self.left * if self.left < 0 { a.max(b) } else { a.min(b) };
        let hi = self.right * if self.right > 0 { a.max(b) } else { a.min(b) };
        (self.x + (lo >> 8) - 2, self.x + (hi >> 8) + 3)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn door(x: i16, z: i16) -> Portal {
        Portal {
            v: [[x, 0, z], [x + 80, 0, z], [x + 80, 120, z], [x, 120, z]],
            ..Portal::default()
        }
    }
    #[test]
    fn distant_entrances_must_align_through_both_walls() {
        for (wall, offset, edge) in [(800, 1600, 0), (0, -1600, 800)] {
            let exits = [door(160, wall), door(640, wall)];
            let hidden = |doors: &[Portal], y| {
                entrances_hidden([400, 60, 400], 800, &exits, [0, y, offset], 800, doors)
            };
            assert!(hidden(&[door(360, edge)], 0));
            // At three times the distance, x=1120 grazes the right jamb.
            assert!(!hidden(&[door(360, edge), door(1120, edge)], 0));
            assert!(hidden(&[door(1120, edge)], 500));
            assert!(!hidden(&[], 0));
            assert!(!hidden(&[door(360, 400)], 0));
            assert!(!hidden(&[door(360, 800 - edge)], 0));
        }
    }

    #[test]
    fn both_approaches_cover_every_ray_through_separate_openings() {
        for (z, edge) in [(-400, 0), (1200, 800)] {
            for x in [-500, 280, 1240] {
                let wedge =
                    Doorway::new([x, 90, z], 800, &[door(80, edge), door(320, edge)]).unwrap();
                for row in (0..800).step_by(80) {
                    let (lo, hi) = wedge.span(row, row + 80);
                    for end in [row, row + 80] {
                        for jamb in [80, 160, 320, 400] {
                            let at = x + (jamb - x) * (end - z).abs() / 400;
                            assert!((lo..=hi).contains(&at));
                            if let Some((l, r)) = wedge.gap(row, row + 80) {
                                assert!(at <= l || at >= r);
                            }
                        }
                    }
                    assert!(hi - lo < 1600);
                }
            }
        }
    }
    #[test]
    fn overlapping_or_contiguous_panels_leave_no_gap() {
        for start in [100, 160] {
            let d = Doorway::new([120, 0, -160], 800, &[door(start, 0), door(80, 0)]).unwrap();
            assert_eq!(d.gap(0, 80), None);
        }
        let d = Doorway::new([240, 0, -160], 800, &[door(320, 0), door(80, 0)]).unwrap();
        let (l, r) = d.gap(0, 80).unwrap();
        assert!(l < 200 && r > 280);
    }
    #[test]
    fn inside_or_side_opening_keeps_full_frustum() {
        assert!(Doorway::new([0, 0, 50], 800, &[door(0, 0)]).is_none());
        assert!(Doorway::new([0, 0, -40], 800, &[door(0, 0), door(0, 100)]).is_none());
        assert!(Doorway::new([0, 0, -40], 800, &[door(0, 800)]).is_none());
    }
}

/// In a sealed interior, every ray out of the camera room crosses an exit.
/// If all exits share one end wall and an entire slice of the sight cone
/// crosses absent sectors, that bend conceals everything beyond the room.
/// Unknown occupancy, side exits and cameras outside the room fail open.
#[must_use]
pub fn exits_hidden(
    eye: [i32; 3],
    sector: i32,
    width: usize,
    index: &[u16],
    portals: &[Portal],
) -> bool {
    if index.is_empty()
        || width == 0
        || width > 65535
        || sector <= 0
        || sector > 32767
        || index.len() / width > 65535
        || portals.is_empty()
    {
        return false;
    }
    let depth = index.len() / width;
    let wall = i32::from(portals[0].v[0][2]);
    let [x, _, z] = eye;
    if (wall != 0 && wall != depth as i32 * sector)
        || z < 0
        || z >= depth as i32 * sector
        || x < 0
        || x >= width as i32 * sector
        || x > 32767
        || z > 32767
    {
        return false;
    }
    let mut left = i32::MAX;
    let mut right = i32::MIN;
    for p in portals {
        for v in p.v {
            if i32::from(v[2]) != wall || v[0] < 0 {
                return false;
            }
            left = left.min(i32::from(v[0]));
            right = right.max(i32::from(v[0]));
        }
    }
    // Keep a single angular interval through every intervening row.
    // A different line through each row is insufficient at a dogleg.
    // Use exact ratios to avoid divides, and grow the opening on both
    // sides for snapped corners. Treat all subcell blocks as occupied.
    if !index.len().is_multiple_of(width)
        || width as i32 * sector > 32767
        || depth as i32 * sector > 32767
    {
        return false;
    }
    let d = (wall - z).abs();
    let (mut lo, mut hi) = ((left - x - 3, d), (right - x + 3, d));
    let mut offset = 0;
    while offset + sector < d {
        let row = if wall == 0 {
            offset
        } else {
            wall - offset - sector
        };
        let base = (row / sector) as usize * width;
        let cells = &index[base..base + width];
        let Some(first) = cells.iter().position(|&i| i != crate::NO_LEAF) else {
            return true;
        };
        let last = cells
            .iter()
            .rposition(|&i| i != crate::NO_LEAF)
            .unwrap_or(first);
        let l = first as i32 * sector - x - 3;
        let r = (last as i32 + 1) * sector - x + 3;
        // Both faces of the row must be traversable. The tighter face
        // depends on which side of the eye the bound lies.
        let far = d - offset;
        let near = far - sector;
        let dl = if l > 0 { near } else { far };
        let dr = if r < 0 { near } else { far };
        if l * lo.1 > lo.0 * dl {
            lo = (l, dl);
        }
        if r * hi.1 < hi.0 * dr {
            hi = (r, dr);
        }
        if lo.0 * hi.1 > hi.0 * lo.1 {
            return true;
        }
        offset += sector;
    }
    false
}
#[cfg(test)]
mod bend_tests {
    use super::*;
    #[test]
    fn shutter_only_blocks_fully_covered_openings_outside_the_eye() {
        for z in [0, 480] {
            let door = |x: i16| Portal {
                v: [[x, 0, z], [x + 80, 0, z], [x + 80, 160, z], [x, 160, z]],
                ..Portal::default()
            };
            let portals = [door(0), door(160)];
            let wall = i32::from(z);
            let beyond = if wall == 0 { -120 } else { 600 };
            let hidden = |x, eye_z, y| {
                end_wall_hides_box_with(
                    [x, 80, eye_z],
                    480,
                    &portals,
                    [x - 5, 75, beyond - 5],
                    [x + 5, 85, beyond + 5],
                    Some(([0, y, wall - 12], [80, y + 160, wall + 12])),
                )
            };
            assert!(hidden(40, 240, 0));
            assert!(!hidden(200, 240, 0));
            assert!(!hidden(40, 240, 1));
            assert!(!hidden(40, if wall == 0 { 12 } else { 468 }, 0));
        }
    }

    #[test]
    fn projected_boxes_keep_every_open_ray_through_either_exit() {
        for wall in [0, 480] {
            let direction = if wall == 0 { -1 } else { 1 };
            let eye = [100, 140, 240];
            let door = |x: i16| Portal {
                v: [
                    [x, 60, wall],
                    [x + 80, 60, wall],
                    [x + 80, 200, wall],
                    [x, 200, wall],
                ],
                ..Portal::default()
            };
            let portals = [door(40), door(320)];
            let hidden = |x, y, d, doors: &[Portal]| {
                let z = eye[2] + direction * d;
                end_wall_hides_box(
                    eye,
                    480,
                    doors,
                    [x - 20, y - 20, z - 20],
                    [x + 20, y + 20, z + 20],
                )
            };
            assert!(hidden(360, 160, 720, &portals));
            assert!(hidden(100, 620, 720, &portals));
            assert!(!hidden(360, 160, 250, &portals));
            assert!(!hidden(360, 160, 720, &[]));
            let mut mixed = portals;
            mixed[1].v[0][2] += 1;
            assert!(!hidden(360, 160, 720, &mixed));
            for d in [480, 720, 1440, 2400] {
                for x in [40, 80, 120, 320, 360, 400] {
                    for y in [60, 130, 200] {
                        let px = eye[0] + (x - eye[0]) * (d + 20) / 240;
                        let py = eye[1] + (y - eye[1]) * (d + 20) / 240;
                        // Only the far corner need be visible.
                        assert!(!hidden(px + 20, py + 20, d, &portals));
                    }
                }
            }
        }
    }
    #[test]
    fn sight_cone_requires_a_complete_gap_in_both_directions() {
        for wall in [0, 480] {
            let eye = [200, 80, if wall == 0 { 440 } else { 40 }];
            let exit = Portal {
                v: [
                    [80, 0, wall],
                    [320, 0, wall],
                    [320, 200, wall],
                    [80, 200, wall],
                ],
                ..Portal::default()
            };
            let hidden = |cells: &[u16], ports: &[Portal]| exits_hidden(eye, 80, 5, cells, ports);
            let mut cells = [0; 30];
            assert!(!hidden(&cells, &[exit]));
            cells[10..15].fill(crate::NO_LEAF);
            assert!(hidden(&cells, &[exit]));
            cells[12] = crate::INDEX_SUB;
            assert!(!hidden(&cells, &[exit]));
            cells[12] = crate::NO_LEAF;
            let mut side = exit;
            side.v[1][2] = 240;
            assert!(!hidden(&cells, &[exit, side]));
            assert!(!hidden(&[], &[exit]));
        }
    }
    #[test]
    fn offset_corridors_require_one_continuous_ray() {
        for wall in [0, 640] {
            let exit = Portal {
                v: [
                    [0, 0, wall],
                    [240, 0, wall],
                    [240, 120, wall],
                    [0, 120, wall],
                ],
                ..Portal::default()
            };
            let mut cells = [crate::NO_LEAF; 80];
            for i in 0..8 {
                let row = if wall == 0 { i } else { 7 - i };
                let range = match i {
                    0..=2 => 0..3,
                    3..=4 => 0..10,
                    _ => 5..10,
                };
                cells[row * 10 + range.start..row * 10 + range.end].fill(0);
            }
            let at = |x| {
                exits_hidden(
                    [x, 90, if wall == 0 { 600 } else { 40 }],
                    80,
                    10,
                    &cells,
                    &[exit],
                )
            };
            assert!(at(560));
            assert!(!at(600));
        }
    }

    #[test]
    fn narrow_clear_rays_survive_in_both_directions() {
        // Construct a room around a known visible line, varying its angle,
        // camera offset, exit end and distance from the last row boundary.
        for north in [true, false] {
            for x in (1..800).step_by(41) {
                for target in (1..800).step_by(53) {
                    for travel in [561, 600, 639] {
                        let wall = if north { 0 } else { 640 };
                        let eye = [x, 80, if north { travel } else { 640 - travel }];
                        let t = target as i16;
                        let exit = Portal {
                            v: [
                                [t - 1, 0, wall],
                                [t + 1, 0, wall],
                                [t + 1, 160, wall],
                                [t - 1, 160, wall],
                            ],
                            ..Portal::default()
                        };
                        let mut cells = [crate::NO_LEAF; 80];
                        for i in 0..8 {
                            let at = |d: i32| {
                                ((target * travel + (x - target) * d.min(travel)) / (80 * travel))
                                    as usize
                            };
                            let a = at(i * 80);
                            let b = at((i + 1) * 80);
                            let row = if north { i } else { 7 - i } as usize;
                            cells[10 * row + a.min(b)..=10 * row + a.max(b)].fill(crate::INDEX_SUB);
                        }
                        assert!(
                            !exits_hidden(eye, 80, 10, &cells, &[exit]),
                            "eye={eye:?}, exit={target}"
                        );
                    }
                }
            }
        }
    }
}

/// Reusable wall runs for a single resident set. Entries are invalidated by
/// its epoch, including when the pool reuses an address for a different room.
/// Three direct-mapped slots cover an interior and its two neighbours.
#[derive(Default)]
pub struct WallCache {
    entries: [WallEntry; 3],
}

struct WallEntry {
    key: Option<(u32, usize, u8, u8)>,
    // Allow for fragmented bays where adjacent rows cannot be skipped.
    runs: [u16; 48],
    len: usize,
}

impl Default for WallEntry {
    fn default() -> Self {
        Self {
            key: None,
            runs: [0; 48],
            len: 0,
        }
    }
}

// The three coordinates fit five bits apiece. Store the last inclusive
// sector so a partition can reach the far edge of a 32-sector room.
fn visit_walls(width: usize, depth: usize, index: &[u16], mut visit: impl FnMut(u16)) {
    for (r, row) in index.chunks_exact(width).enumerate() {
        // Ignore boundary voids: nothing lies beyond them in this row.
        let mut i = 0;
        while i < width {
            if row[i] != crate::NO_LEAF {
                i += 1;
                continue;
            }
            let begin = i;
            while i < width && row[i] == crate::NO_LEAF {
                i += 1;
            }
            // A narrow longitudinal partition can hide most of the neighbouring
            // aisle even if no transverse row spans two solid cells. Visit each
            // partition once, at its first solid cell.
            for c in begin.max(1)..i.min(width - 1) {
                if r > 0 && index[(r - 1) * width + c] == crate::NO_LEAF {
                    continue;
                }
                let mut end = r + 1;
                while end < depth && index[end * width + c] == crate::NO_LEAF {
                    end += 1;
                }
                if end - r >= 3 {
                    visit(0x8000 | (c | (r << 5) | ((end - 1) << 10)) as u16);
                }
            }
            if begin != 0 && i < width && i - begin >= 2 {
                // Skip interior rows only. Removing a caster can reduce
                // occlusion but cannot hide an additional cell.
                let solid = |z: usize| {
                    index[z * width + begin..z * width + i]
                        .iter()
                        .all(|&v| v == crate::NO_LEAF)
                };
                if r > 0 && r + 1 < depth && solid(r - 1) && solid(r + 1) {
                    continue;
                }
                visit((r | (begin << 5) | ((i - 1) << 10)) as u16);
            }
        }
    }
}
/// A row of solid columns blocks a range of horizontal directions. Shadows
/// are conservative: only entire cells behind the wall may be dropped. A
/// half-sector opening, even a single open subcell, invalidates a column.
/// This is valid only in sealed rooms with no portals through their sides.
#[allow(clippy::too_many_arguments)]
pub(super) fn wall_shadows_cached(
    masks: &mut [u32; 32],
    eye: [i32; 3],
    sector: i32,
    width: usize,
    depth: usize,
    index: &[u16],
    cache: Option<(&mut WallCache, u32, usize)>,
) {
    if !(8..=32).contains(&width)
        || !(8..=32).contains(&depth)
        || index.len() != width * depth
        || !(32..=512).contains(&sector)
        || eye[0] < 0
        || eye[0] >= width as i32 * sector
        || eye[2].unsigned_abs() > 32767
    {
        return;
    }
    let [x, _, z] = eye;
    let mut project = |run: u16| {
        let r = usize::from(run & 31);
        let begin = usize::from((run >> 5) & 31);
        let i = usize::from((run >> 10) & 31) + 1;
        if run & 0x8000 != 0 {
            partition_shadow(masks, x, z, sector, width, depth, r, begin, i);
            return;
        }
        let dz = r as i32 * sector + sector / 2 - z;
        if dz.abs() < sector * 2 {
            return;
        }
        let step = dz.signum();
        // The extreme rays touch opposite corners of the inset
        // rectangle when the eye is beside it. In Q8 a slope is
        // also the change in grid coordinates per row.
        let far = if step > 0 {
            (r as i32 + 1) * sector - z
        } else {
            z - r as i32 * sector
        };
        let near = far - sector;
        let l = begin as i32 * sector - x + 4;
        let h = i as i32 * sector - x - 4;
        let left = (l << 8) / if l < 0 { near + 4 } else { far - 4 } + 1;
        let right = (h << 8) / if h > 0 { near + 4 } else { far - 4 } - 1;
        // Include a two-unit expansion around all four corners of
        // every tested cell. Round the resulting interval inwards.
        let mut lo = (((x + 2) << 8) + left * if left < 0 { far - 2 } else { far + sector + 2 })
            / sector
            + 1;
        let mut hi = (((x - 2) << 8) + right * if right > 0 { far - 2 } else { far + sector + 2 })
            / sector
            - 1;
        let mut target = r as i32 + step;
        while (target as usize) < depth {
            let a = ((lo + 255) >> 8).max(0);
            let b = (hi >> 8).min(width as i32);
            if a < b {
                masks[target as usize] |= (u32::MAX << a) & (u32::MAX >> (32 - b));
            }
            lo += left;
            hi += right;
            target += step;
        }
    };
    if let Some((cache, epoch, room)) = cache {
        let slot = &mut cache.entries[room % 3];
        let key = Some((epoch, room, width as u8, depth as u8));
        if slot.key != key {
            slot.len = 0;
            visit_walls(width, depth, index, |run| {
                if let Some(dst) = slot.runs.get_mut(slot.len) {
                    *dst = run;
                }
                slot.len += 1;
            });
            slot.key = key;
        }
        // An unusually fragmented room must still cast every shadow.
        if let Some(runs) = slot.runs.get(..slot.len) {
            for &run in runs {
                project(run);
            }
            return;
        }
    }
    visit_walls(width, depth, index, project);
}
#[cfg(test)]
fn wall_shadows(
    masks: &mut [u32; 32],
    eye: [i32; 3],
    sector: i32,
    width: usize,
    depth: usize,
    index: &[u16],
) {
    wall_shadows_cached(masks, eye, sector, width, depth, index, None);
}

/// Project a vertical run of empty sectors from a plane just inside its
/// nearer face. Both extreme rays must cross that plane inside the run,
/// even with a two-unit expansion of the tested cell. In cross products
/// the two row boundaries advance monotonically, so no division is needed.
fn partition_shadow(
    masks: &mut [u32; 32],
    x: i32,
    z: i32,
    s: i32,
    width: usize,
    depth: usize,
    col: usize,
    begin: usize,
    end: usize,
) {
    let start_x = col as i32 * s;
    let (dir, u) = if x < start_x {
        (1, start_x + 4 - x)
    } else if x > start_x + s {
        (-1, x - start_x - s + 4)
    } else {
        return;
    };
    let a = begin as i32 * s + 4 - z;
    let b = end as i32 * s - 4 - z;
    let stride = s * u;
    let mut first = begin;
    let mut last = end;
    let mut low = (begin as i32 * s - 2 - z) * u;
    let mut high = (end as i32 * s + 2 - z) * u;
    let mut c = col as i32 + dir;
    let mut near = u + s - 6;
    while (c as usize) < width {
        let far = near + s + 4;
        let l = a * if a < 0 { near } else { far };
        let h = b * if b > 0 { near } else { far };
        while first > 0 && low - stride >= l {
            first -= 1;
            low -= stride;
        }
        while first < depth && low < l {
            first += 1;
            low += stride;
        }
        while last < depth && high + stride <= h {
            last += 1;
            high += stride;
        }
        while last > 0 && high > h {
            last -= 1;
            high -= stride;
        }
        for mask in masks.iter_mut().take(last).skip(first) {
            *mask |= 1 << c;
        }
        c += dir;
        near += s;
    }
}

#[cfg(test)]
mod wall_tests {
    use super::wall_shadows;
    use crate::{INDEX_SUB, NO_LEAF};
    #[test]
    fn cached_walls_follow_pool_reuse_and_camera_motion() {
        let mut cache = super::WallCache::default();
        let mut grid = [0; 32 * 32];
        for (epoch, room) in [(1, 1), (1, 4), (2, 4), (3, 4), (4, 4)] {
            grid.fill(0);
            match (epoch, room) {
                (1, 1) => grid[324..340].fill(NO_LEAF),
                (1, 4) => {
                    for z in 5..32 {
                        grid[z * 32 + 12] = NO_LEAF;
                    }
                }
                (2, _) => {
                    for row in grid.chunks_exact_mut(32).step_by(2) {
                        for x in (1..30).step_by(4) {
                            row[x..x + 2].fill(NO_LEAF);
                        }
                    }
                }
                (4, _) => {
                    // Two parallel banks, each with 12 rows and six columns.
                    for row in grid.chunks_exact_mut(32).skip(6).take(12) {
                        row[4..10].fill(NO_LEAF);
                        row[20..26].fill(NO_LEAF);
                    }
                }
                _ => {}
            }
            let mut any = false;
            for x in (0..2560).step_by(137) {
                for z in (-500..3000).step_by(211) {
                    let mut expected = [0; 32];
                    let mut actual = [0; 32];
                    let eye = [x, 0, z];
                    wall_shadows(&mut expected, eye, 80, 32, 32, &grid);
                    super::wall_shadows_cached(
                        &mut actual,
                        eye,
                        80,
                        32,
                        32,
                        &grid,
                        Some((&mut cache, epoch, room)),
                    );
                    assert_eq!(actual, expected);
                    any |= actual.iter().any(|&row| row != 0);
                }
            }
            assert_eq!(any, epoch != 3);
            let slot = &cache.entries[room % 3];
            if epoch == 2 {
                assert!(slot.len > slot.runs.len());
            } else if epoch == 4 {
                assert_eq!(slot.len, 16);
                assert!(slot.len <= slot.runs.len());
            }
        }
    }

    #[test]
    fn transverse_runs_keep_both_sides_of_a_partial_opening() {
        let mut grid = [0; 8 * 8];
        for row in grid.chunks_exact_mut(8) {
            row[2..6].fill(NO_LEAF);
        }
        grid[3 * 8 + 3] = INDEX_SUB;
        let mut rows = [0u8; 8];
        super::visit_walls(8, 8, &grid, |run| {
            if run & 0x8000 == 0 {
                rows[usize::from(run & 31)] += 1;
            }
        });
        // The shorter span on row 3 is itself sandwiched between solids.
        assert_eq!(rows, [1, 0, 1, 0, 1, 0, 0, 1]);
    }

    #[test]
    fn thick_walls_cover_all_expanded_corners_from_both_axes() {
        // Exact segment vs rectangle using a separating axis test. Bounding
        // boxes overlap on X and Z, and the wall straddles the line of sight.
        let mut grid = [0; 21 * 22];
        for row in grid.chunks_exact_mut(21).skip(5).take(7) {
            row[6..9].fill(NO_LEAF);
        }
        let mut runs = 0;
        super::visit_walls(21, 22, &grid, |_| runs += 1);
        assert_eq!(runs, 5);
        for s in [32, 79, 80, 512] {
            let (l, r, t, b) = (6 * s + 4, 9 * s - 4, 5 * s + 4, 12 * s - 4);
            for x in (0..21 * s).step_by((s / 2) as usize) {
                for z in (-4 * s..27 * s)
                    .step_by((s / 2) as usize)
                    .chain([-32767, 32767])
                {
                    let mut masks = [0; 32];
                    wall_shadows(&mut masks, [x, 0, z], s, 21, 22, &grid);
                    for (row, mut mask) in masks.into_iter().enumerate() {
                        while mask != 0 {
                            let col = mask.trailing_zeros() as i32;
                            mask &= mask - 1;
                            assert!(row < 22 && col < 21);
                            for px in [col * s - 2, (col + 1) * s + 2] {
                                for pz in [row as i32 * s - 2, (row as i32 + 1) * s + 2] {
                                    assert!(
                                        px.max(x) >= l
                                            && px.min(x) <= r
                                            && pz.max(z) >= t
                                            && pz.min(z) <= b
                                    );
                                    let dx = i64::from(px - x);
                                    let dz = i64::from(pz - z);
                                    let cross = dx * i64::from(t + b - 2 * z)
                                        - dz * i64::from(l + r - 2 * x);
                                    assert!(
                                        cross.abs()
                                            <= dx.abs() * i64::from(b - t)
                                                + dz.abs() * i64::from(r - l),
                                        "eye ({x},{z}), point ({px},{pz}), size {s}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn every_rejected_corner_is_behind_the_inset_wall() {
        let mut grid = [0; 21 * 22];
        let row = 11;
        grid[row * 21 + 6..row * 21 + 8].fill(NO_LEAF);
        let mut hits = [0; 2];
        for s in [32, 79, 80, 128, 511] {
            for x in (0..21 * s).step_by((s / 2) as usize) {
                for z in (-4 * s..26 * s).step_by((s / 2) as usize) {
                    let mut masks = [0; 32];
                    wall_shadows(&mut masks, [x, 0, z], s, 21, 22, &grid);
                    let plane = row as i32 * s + s / 2;
                    for (r, &mask) in masks.iter().enumerate() {
                        if mask == 0 {
                            continue;
                        }
                        hits[usize::from(plane > z)] += 1;
                        for c in 0..21 {
                            if mask & (1 << c) == 0 {
                                continue;
                            }
                            for px in [c * s - 2, (c + 1) * s + 2] {
                                for pz in [r as i32 * s - 2, (r as i32 + 1) * s + 2] {
                                    assert!((pz - plane).signum() == (plane - z).signum());
                                    let d = (pz - z).abs();
                                    let a = x * d + (px - x) * (row as i32 * s - z).abs();
                                    let b = x * d + (px - x) * ((row as i32 + 1) * s - z).abs();
                                    assert!(a.min(b) < 8 * s * d && a.max(b) > 6 * s * d);
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(hits.iter().all(|&n| n > 0));
    }

    #[test]
    fn partition_masks_match_direct_corner_projection() {
        for s in [32i32, 79, 512] {
            for w in 8..=32 {
                let d = 40 - w;
                for (col, begin, end) in [(1, 0, d), (w / 2, 2, 5), (w - 2, d - 4, d)] {
                    let left = col * s;
                    for x in [0, left - 1, left + s + 1, w * s - 1] {
                        let plane = if x < left { left + 4 } else { left + s - 4 };
                        let u = (plane - x).abs();
                        for z in [-32767, begin * s + 4, d * s / 2, end * s - 4, 32767] {
                            let mut actual = [0; 32];
                            super::partition_shadow(
                                &mut actual,
                                x,
                                z,
                                s,
                                w as usize,
                                d as usize,
                                col as usize,
                                begin as usize,
                                end as usize,
                            );
                            let mut expected = [0; 32];
                            for c in 0..w {
                                if (x < left && c <= col) || (x > left && c >= col) {
                                    continue;
                                }
                                for r in 0..d {
                                    if [c * s - 2, (c + 1) * s + 2].iter().all(|px| {
                                        let dist = (px - x).abs();
                                        (r * s - 2 - z) * u >= (begin * s + 4 - z) * dist
                                            && ((r + 1) * s + 2 - z) * u <= (end * s - 4 - z) * dist
                                    }) {
                                        expected[r as usize] |= 1 << c;
                                    }
                                }
                            }
                            assert_eq!(actual, expected);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn thin_partitions_hide_only_cells_wholly_behind_the_wall() {
        let mut grid = [0; 21 * 22];
        for row in 15..22 {
            grid[row * 21 + 15] = NO_LEAF;
        }
        let mut hits = [0; 2];
        for s in [32, 79, 80, 512] {
            for x in (0..21 * s).step_by((s / 2) as usize) {
                for z in (-4 * s..27 * s).step_by((s / 2) as usize) {
                    let mut masks = [0; 32];
                    wall_shadows(&mut masks, [x, 0, z], s, 21, 22, &grid);
                    let plane = if x < 15 * s { 15 * s + 4 } else { 16 * s - 4 };
                    for (r, &mask) in masks.iter().enumerate() {
                        let mut bits = mask;
                        while bits != 0 {
                            let c = bits.trailing_zeros() as i32;
                            bits &= bits - 1;
                            assert!(r < 22 && c < 21);
                            hits[usize::from(plane > x)] += 1;
                            for px in [c * s - 2, (c + 1) * s + 2] {
                                assert_eq!((px - plane).signum(), (plane - x).signum());
                                for pz in [r as i32 * s - 2, (r as i32 + 1) * s + 2] {
                                    let d = (px - x).abs();
                                    let at = z * d + (pz - z) * (plane - x).abs();
                                    assert!(((15 * s + 4) * d..=(22 * s - 4) * d).contains(&at));
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(hits.iter().all(|&n| n > 0));
        grid[17 * 21 + 15] = INDEX_SUB;
        grid[20 * 21 + 15] = INDEX_SUB;
        let mut masks = [0; 32];
        wall_shadows(&mut masks, [1400, 0, 1620], 80, 21, 22, &grid);
        assert_eq!(masks, [0; 32]);
    }

    #[test]
    fn small_openings_and_missing_indexes_do_not_occlude() {
        let mut grid = [0; 21 * 22];
        grid[6] = NO_LEAF;
        grid[7] = INDEX_SUB;
        let mut m = [0; 32];
        for index in [grid.as_slice(), &[], &grid[..461]] {
            wall_shadows(&mut m, [550, 0, -200], 80, 21, 22, index);
            assert_eq!(m, [0; 32]);
        }
        grid[7] = NO_LEAF;
        wall_shadows(&mut m, [550, 0, -200], 80, 21, 22, &grid);
        assert_ne!(m, [0; 32]);
    }
}
