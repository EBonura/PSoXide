//! A lamp passes under the Bonnie Studios mark in a dark pool.
//! The first drop lights the mark. The last drop dissolves it.

use crate::art::{ART_LEFT, ART_RIGHT};
use crate::data::{LAMP, LIT, POINTS, RAY, REACH, SHAFTS, STROKES};
use crate::list::{rgb, smooth, span, xy, List, ADD, F4_BLEND, G4, G4_BLEND, GT4_BLEND, PLAIN};
use crate::timing::{
    Drop, BEND_HALF, BEND_MOST, DISSOLVES, FAINT, FALL_FIRST, FALL_LAST, FIRST, FRAMES, LAMP_OUT,
    LAST, LIGHTS, REST, RING_FIRST, RING_LAST, RIPPLES_OUT,
};

const CELL: i32 = 10;
const COLS: usize = 32;
const ROWS: usize = 24;
const W: usize = COLS + 3;
const H: usize = ROWS + 3;

/// How a drop dents the water, by squared distance in cells: wide and soft, or the rings would be
/// too steep for the grid.
const DENT: [i32; 37] = [
    256, 231, 208, 188, 169, 153, 138, 124, 112, 101, 91, 82, 74, 67, 60, 54, 49, 44, 40, 36, 32,
    29, 26, 24, 21, 19, 17, 16, 14, 13, 12, 10, 9, 8, 8, 7, 6,
];
/// Heights are kept 8 times finer than slopes are read.
const FINE: i32 = 8;
/// Farther than this (squared, / 128) the lamp does not light a name.
const NEAR: usize = 112;

type Grid<T> = [T; W * H];

/// The scene's memory. All zero is a valid start; [`Scene::setup`] fills it.
#[repr(C)]
pub struct Scene {
    /// The pool now and one step ago, in turn.
    pool: [Grid<i32>; 2],
    /// Per corner: the surface's colour, how far the picture under it is moved, the light the
    /// names keep, that light now, and the texel seen.
    surface: Grid<u32>,
    moved: Grid<(i8, i8)>,
    kept: Grid<u8>,
    shone: Grid<u32>,
    seen: Grid<u32>,
    /// When the first ring and the last one reach a corner.
    arrives: Grid<[u16; 2]>,
    /// First and last column of each row that has a colour.
    busy: [(u8, u8); ROWS + 2],
    /// The corners beside a name (which, and where on the screen) and the cells that show one
    /// (first corner, whether it reads the right page, and where on the screen), and how many.
    corners: Grid<(u16, i16, i16)>,
    cells: [(u16, u16, u32); COLS * ROWS],
    counts: (usize, usize),
    /// Fixed tables: the surface by its tip, the move by slope, the shafts' colour by
    /// strength.
    sheen: [u32; 129],
    bend: [i8; 257],
    amber: [u32; 256],
    /// Tables of the picture, by squared distance from the lamp / 128: a shaft's strength and
    /// reach, the lamp's light on a name, and how much of it the name keeps.
    strength: [u16; 256],
    length: [u8; 256],
    glow: [u32; NEAR],
    keep: [u8; NEAR],
    /// The lamp's light and fan those were made for.
    was: (i32, i32),
}

impl Scene {
    /// Fill the tables. The memory is all zero.
    #[cfg_attr(
        target_arch = "mips",
        link_section = ".text.boot_inner.psx_intro.scene.setup"
    )]
    pub fn setup(&mut self) {
        let Self {
            arrives,
            sheen,
            corners,
            cells,
            bend,
            amber,
            counts,
            ..
        } = self;
        for y in 0..H {
            for x in 0..W {
                let mut when = [0; 2];
                for (out, ((at, cx, cy, _), pace)) in when
                    .iter_mut()
                    .zip([(FIRST, RING_FIRST), (LAST, RING_LAST)])
                {
                    let dx = (x as i32 - 1) * CELL - cx;
                    let dy = (y as i32 - 1) * CELL - cy;
                    let far = psx_math::int32::isqrt_i32((dx * dx + dy * dy) * 256 / (CELL * CELL));
                    *out = (at + 2 + ((far * pace) >> 8)) as u16;
                }
                arrives[y * W + x] = when;
            }
        }
        // Ripples facing the lamp take its amber. The far side picks up a little cyan.
        // Still water is black, and is not drawn.
        for (i, out) in sheen.iter_mut().enumerate() {
            let tip = (i as i32 - 64) * 4;
            let (warm, cool) = ((tip - 18).clamp(0, 255), (-tip - 18).clamp(0, 255));
            let hot = (warm * warm) >> 8;
            let colour = rgb(
                ((hot * 190 + warm * 72 + cool * 6) >> 8).min(255),
                (hot * 156 + warm * 34 + cool * 44) >> 8,
                (hot * 104 + warm * 12 + cool * 78) >> 8,
            );
            // Too dark to see is black.
            *out = if colour & 0xf8_f8f8 == 0 { 0 } else { colour };
        }
        bends(bend, 256);
        for (q, entry) in amber.iter_mut().enumerate() {
            *entry = rgb(q as i32, (q as i32 * 176) >> 8, (q as i32 * 104) >> 8);
        }
        let mut filled = [0u32; ROWS];
        for &(first, count, _) in &STROKES {
            for i in usize::from(first)..usize::from(first) + usize::from(count) - 1 {
                let (a, b) = (POINTS[i].read(), POINTS[i + 1].read());
                // Bent light can bring a name a cell away from where it lies.
                let range = |p: i16, q: i16, half: i32, last: i32| {
                    let (lo, hi) = (i32::from(p.min(q)) >> 3, i32::from(p.max(q)) >> 3);
                    (
                        ((lo + half - 13) / CELL).clamp(0, last),
                        ((hi + half + 13) / CELL).clamp(0, last),
                    )
                };
                let (x0, x1) = range(a.0, b.0, 160, COLS as i32 - 1);
                let (y0, y1) = range(a.1, b.1, 120, ROWS as i32 - 1);
                for y in y0..=y1 {
                    for x in x0..=x1 {
                        filled[y as usize] |= 1 << x;
                    }
                }
            }
        }
        let (mut n, mut m) = (0, 0);
        #[allow(clippy::needless_range_loop)]
        for y in 0..ROWS {
            for x in 0..COLS {
                if filled[y] >> x & 1 != 0 {
                    let i = (y + 1) * W + x + 1;
                    cells[m] = (
                        i as u16,
                        u16::from(x >= 18),
                        xy(x as i32 * CELL, y as i32 * CELL),
                    );
                    m += 1;
                }
            }
        }
        let has = |x: i32, y: i32| {
            (0..COLS as i32).contains(&x)
                && (0..ROWS as i32).contains(&y)
                && filled[y as usize] >> x & 1 != 0
        };
        for y in 0..=ROWS as i32 {
            for x in 0..=COLS as i32 {
                if has(x - 1, y - 1) || has(x, y - 1) || has(x - 1, y) || has(x, y) {
                    let i = (y as usize + 1) * W + x as usize + 1;
                    corners[n] = (i as u16, (x * CELL) as i16, (y * CELL) as i16);
                    n += 1;
                }
            }
        }
        *counts = (n, m);
    }
}

/// How many pixels the water moves what is seen through it, by slope: levelling off, so that the
/// picture never folds over itself, and `share` (of 256) of it.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.scene.bends"
)]
fn bends(bend: &mut [i8; 257], share: i32) {
    for (i, out) in bend.iter_mut().enumerate() {
        let s = (i as i32 - 128) * 4;
        let steep = (s.abs() - 14).max(0);
        let half = steep + BEND_HALF;
        let far = (BEND_MOST * share * steep / half + 128) >> 8;
        *out = if s < 0 { -far } else { far } as i8;
    }
}

/// One step of the wave equation: `old` becomes what follows `now`. The pull of all eight
/// neighbours (4 for a side, 1 for a corner) keeps the rings round.
/// The first ring runs 0.6 cells a picture; the last, `SLOW`, 0.4, and dies away later.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.scene.step"
)]
fn step<const SLOW: bool>(now: &[i32; W * H], old: &mut [i32; W * H]) {
    for y in 1..H - 1 {
        // SAFETY: rows 1 to H - 2 and columns 1 to W - 2 have all eight neighbours inside.
        unsafe {
            let mut here = now.as_ptr().add(y * W + 1);
            let mut out = old.as_mut_ptr().add(y * W + 1);
            let end = out.add(W - 2);
            let (mut left, mut mid) = (*here.sub(1), *here);
            let mut left_two = *here.sub(1 + W) + *here.sub(1).add(W);
            let mut mid_two = *here.sub(W) + *here.add(W);
            while out != end {
                let right = *here.add(1);
                let right_two = *here.add(1).sub(W) + *here.add(1 + W);
                let pull = ((left + right + mid_two - mid * 5) << 2) + left_two + right_two;
                let v = mid - *out;
                *out = if SLOW {
                    let v = v + ((pull - (pull >> 3)) >> 5);
                    mid + v - (v >> 6)
                } else {
                    let v = v + (pull >> 4);
                    mid + v - (v >> 5)
                };
                (left, mid) = (mid, right);
                (left_two, mid_two) = (mid_two, right_two);
                here = here.add(1);
                out = out.add(1);
            }
        }
    }
}

/// The grid's edge follows what comes to it, so that rings leave the picture and do not come back.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.scene.edges"
)]
fn edges(now: &Grid<i32>, new: &mut Grid<i32>, share: i32) {
    let mut follow = |edge: usize, inside: usize| {
        new[edge] = now[edge] + (((now[inside] - now[edge]) * share) >> 8);
    };
    for x in 0..W {
        follow(x, x + W);
        follow((H - 1) * W + x, (H - 2) * W + x);
    }
    for y in 1..H - 1 {
        follow(y * W, y * W + 1);
        follow(y * W + W - 1, y * W + W - 2);
    }
}

/// A drop lands: dent the pool.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.scene.dent"
)]
fn dent(now: &mut Grid<i32>, old: &mut Grid<i32>, (_, cx, cy, force): Drop) {
    for y in 0..=ROWS {
        for x in 0..=COLS {
            let (dx, dy) = (x as i32 * CELL - cx, y as i32 * CELL - cy);
            let unit = CELL * CELL;
            let radius_sq = (dx * dx + dy * dy + unit / 2) / unit;
            if let Some(&d) = DENT.get(radius_sq as usize) {
                let i = (y + 1) * W + x + 1;
                let deep = (force * FINE * d) >> 8;
                now[i] -= deep;
                old[i] -= deep;
            }
        }
    }
}

/// Build picture `f`.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.scene.frame"
)]
pub fn frame(scene: &mut Scene, list: &mut List<'_>, f: i32) {
    let at = (f as usize).min(LAMP.len() - 1);
    let (lx, ly) = (i32::from(LAMP[at].0), i32::from(LAMP[at].1));
    let fan = i32::from(SHAFTS[at]);
    // On at once, lower from the first drop on, out behind the last.
    let power = ((span(f, -3, 5) - ((smooth(f, FIRST.0, FIRST.0 + 16) * 84) >> 8))
        * (256 - smooth(f, LAMP_OUT.0, LAMP_OUT.1)))
        >> 8;

    let wet = f >= FIRST.0;
    let closing = f >= LAST.0;
    let calm = !closing && f > REST.1;
    if wet {
        // The names come to rest before the water does.
        if f == LAST.0 {
            bends(&mut scene.bend, 256);
        } else if (REST.0..=REST.1).contains(&f) {
            bends(&mut scene.bend, 256 - smooth(f, REST.0, REST.1));
        }
        let [even, odd] = &mut scene.pool;
        let (now, old) = if f & 1 == 0 { (even, odd) } else { (odd, even) };
        for drop in [FIRST, LAST].into_iter().chain(FAINT) {
            if f == drop.0 {
                dent(now, old, drop);
            }
        }
        if closing {
            step::<true>(now, old);
            edges(now, old, 104);
        } else {
            step::<false>(now, old);
            edges(now, old, 156);
        }
        waves(scene, f & 1 == 0, lx, ly, f);
    }
    by_distance(scene, power, fan);
    names(scene, f, lx, ly);
    letters(scene, list);
    if wet {
        let ring = if closing { LAST } else { FIRST };
        // Only the choice of triangle diagonal snaps to the nearest grid line.
        let line = |v: i32| ((v + CELL / 2) / CELL) as usize;
        ripples(scene, list, line(ring.1), line(ring.2));
    }
    list.add(7, [PLAIN]);
    list.add(5, [ADD]);
    shafts(scene, list, lx, ly, wet, wet && !calm);
    // The haze right over the lamp.
    round(
        list,
        4,
        (lx + 160, ly + 120),
        70,
        rgb((64 * power) >> 8, (38 * power) >> 8, (20 * power) >> 8),
    );
    falling(list, f, FIRST, FALL_FIRST);
    glint(list, f);
    falling(list, f, LAST, FALL_LAST);
}

/// The tables of this picture.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.scene.by_distance"
)]
fn by_distance(scene: &mut Scene, power: i32, fan: i32) {
    let Scene {
        strength,
        length,
        glow,
        keep,
        was,
        ..
    } = scene;
    // The lamp is steady most of the time.
    if was.1 != fan {
        for i in 0..256 {
            length[i] = ((i32::from(REACH[i]) * fan) >> 7) as u8;
        }
    }
    if was.0 != power {
        for i in 0..256 {
            strength[i] = ((i32::from(RAY[i]) * power) >> 5) as u16;
        }
        for i in 0..NEAR {
            let now = (i32::from(LIT[i]) * power) >> 8;
            keep[i] = ((now * 104) >> 8) as u8;
            // With the 124 a name keeps at most, no channel goes over.
            let hot = now.min(131);
            glow[i] = rgb(hot, (hot * 230) >> 8, (hot * 190) >> 8);
        }
    }
    *was = (power, fan);
}

/// Colour the surface and find how far it moves the picture, at every corner in view.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.scene.waves"
)]
fn waves(scene: &mut Scene, odd: bool, lx: i32, ly: i32, f: i32) {
    let Scene {
        pool,
        surface,
        moved,
        busy,
        sheen,
        bend,
        ..
    } = scene;
    let now = &pool[usize::from(odd)];
    // The lamp's light on the ripples goes with the lamp: gone by the end.
    let bright = 256 - smooth(f, RIPPLES_OUT.0, RIPPLES_OUT.1);
    #[allow(clippy::needless_range_loop)]
    for y in 1..=ROWS + 1 {
        let ty = ly + 120 - (y as i32 - 1) * CELL;
        let mut tx = lx + 160;
        let (mut first, mut final_) = (255, 0);
        // SAFETY: every corner in view is a row and a column inside the grid's edge.
        unsafe {
            let mut p = now.as_ptr().add(y * W + 1);
            let mut out = surface.as_mut_ptr().add(y * W + 1);
            let mut to = moved.as_mut_ptr().add(y * W + 1);
            let (mut left, mut mid) = (*p.sub(1), *p);
            for x in 1..=COLS as u8 + 1 {
                let right = *p.add(1);
                let gx = (right - left) >> 4;
                let gy = (*p.add(W) - *p.sub(W)) >> 4;
                (left, mid) = (mid, right);
                let mut colour = 0;
                if ((gx + 3) | (gy + 3)) as u32 > 7 {
                    let mut tip = -(gx * tx + gy * ty) >> 9;
                    if bright < 256 {
                        tip = (tip * bright) >> 8;
                    }
                    colour = *sheen.get_unchecked((tip.clamp(-64, 64) + 64) as usize);
                    let at =
                        |g: i32| *bend.get_unchecked(((g >> 2).clamp(-128, 128) + 128) as usize);
                    *to = (at(gx), at(gy));
                    if colour != 0 {
                        final_ = x;
                        first = first.min(x);
                    }
                } else {
                    *to = (0, 0);
                }
                *out = colour;
                p = p.add(1);
                out = out.add(1);
                to = to.add(1);
                tx -= CELL;
            }
        }
        busy[y] = (first, final_);
    }
}

/// Layer 6, the surface where it is not still.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.scene.ripples"
)]
fn ripples(scene: &Scene, list: &mut List<'_>, cx: usize, cy: usize) {
    let Scene { surface, busy, .. } = scene;
    for row in 0..ROWS {
        let (a, b) = (busy[row + 1], busy[row + 2]);
        // Columns of cells beside a corner with a colour.
        let from = usize::from(a.0.min(b.0)).max(2) - 2;
        let to = usize::from(a.1.max(b.1)).min(COLS);
        if from >= to {
            continue;
        }
        let mut p = xy(from as i32 * CELL, row as i32 * CELL);
        let i = (row + 1) * W + 1;
        let (mut a, mut c) = (surface[i + from], surface[i + W + from]);
        for col in from..to {
            let (b, d) = (surface[i + col + 1], surface[i + W + col + 1]);
            if a | b | c | d != 0 {
                if let Some(w) = list.room(6, 8) {
                    let (q, r, s) = (p + 10, p + (10 << 16), p + 10 + (10 << 16));
                    // The GPU cuts the cell between its second and third corner: along the ring.
                    // SAFETY: room for eight words.
                    unsafe {
                        if (col < cx) == (row < cy) {
                            *w = G4 | a;
                            *w.add(1) = p;
                            *w.add(2) = b;
                            *w.add(3) = q;
                            *w.add(4) = c;
                            *w.add(5) = r;
                            *w.add(6) = d;
                            *w.add(7) = s;
                        } else {
                            *w = G4 | b;
                            *w.add(1) = q;
                            *w.add(2) = a;
                            *w.add(3) = p;
                            *w.add(4) = d;
                            *w.add(5) = s;
                            *w.add(6) = c;
                            *w.add(7) = r;
                        }
                    }
                }
            }
            (a, c) = (b, d);
            p += 10;
        }
    }
}

/// The light on the names at every corner beside one: what the lamp shows as it goes by, then what
/// the first ring leaves lit, then what the last one takes.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.scene.names"
)]
fn names(scene: &mut Scene, f: i32, lx: i32, ly: i32) {
    let Scene {
        moved,
        kept,
        shone,
        seen,
        arrives,
        corners,
        counts,
        glow,
        keep: keeps,
        ..
    } = scene;
    let last = span(FRAMES - 2 - f, 0, 8);
    for &(i, px, py) in &corners[..counts.0] {
        let i = usize::from(i);
        let (px, py) = (i32::from(px), i32::from(py));
        let (dx, dy) = (px - 160 - lx, py - 120 - ly);
        let far = ((dx * dx + dy * dy) >> 7) as usize;
        // SAFETY: a corner of the grid, and `far` is looked at first.
        unsafe {
            let (hot, now) = if far < NEAR {
                (
                    *glow.get_unchecked(far),
                    i32::from(*keeps.get_unchecked(far)),
                )
            } else {
                (0, 0)
            };
            let when = arrives.get_unchecked(i);
            let mut keep = i32::from(*kept.get_unchecked(i)).max(now);
            if f >= i32::from(when[0]) && f < LAST.0 {
                keep = (keep + LIGHTS).min(124);
            }
            let (u, v) = *moved.get_unchecked(i);
            let (u, v) = (i32::from(u), i32::from(v));
            let mut still = keep;
            // Waves gather the light: names flare where the water is steep.
            if u | v != 0 {
                still = (keep + ((keep * (u.abs() + v.abs())) >> 5)).min(124);
            }
            let mut colour = hot + still as u32 * 0x01_0101;
            if f >= LAST.0 {
                if f >= i32::from(when[1]) {
                    keep = (keep - DISSOLVES).max(0);
                }
                let part = (keep * 2 * last) >> 8;
                let channel = |shift: u32| (((colour >> shift & 255) as i32 * part) >> 8) as u32;
                colour = channel(0) | channel(8) << 8 | channel(16) << 16;
            }
            *kept.get_unchecked_mut(i) = keep as u8;
            *shone.get_unchecked_mut(i) = colour;
            *seen.get_unchecked_mut(i) = (px + u) as u32 | ((py + v).clamp(0, 239) as u32) << 16;
        }
    }
}

/// Layer 2, the names.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.scene.letters"
)]
fn letters(scene: &Scene, list: &mut List<'_>) {
    let Scene {
        shone,
        seen,
        cells,
        counts,
        ..
    } = scene;
    for &(i, right, p) in &cells[..counts.1] {
        let i = usize::from(i);
        // SAFETY: a cell's four corners are in the grid, and the packet has twelve words.
        unsafe {
            let (a, b, c, d) = (
                *shone.get_unchecked(i),
                *shone.get_unchecked(i + 1),
                *shone.get_unchecked(i + W),
                *shone.get_unchecked(i + W + 1),
            );
            if (a | b | c | d) & 0xfc_fcfc == 0 {
                continue;
            }
            let (page, from) = if right != 0 {
                (ART_RIGHT << 16, 128)
            } else {
                (ART_LEFT << 16, 0)
            };
            let uv = |i: usize| {
                let at = *seen.get_unchecked(i);
                ((at & 0xffff) as i32 - from).clamp(0, 255) as u32 | at >> 8 & 0xff00
            };
            let Some(w) = list.room(2, 12) else {
                return;
            };
            *w = GT4_BLEND | a;
            *w.add(1) = p;
            *w.add(2) = uv(i);
            *w.add(3) = b;
            *w.add(4) = p + 10;
            *w.add(5) = uv(i + 1) | page;
            *w.add(6) = c;
            *w.add(7) = p + (10 << 16);
            *w.add(8) = uv(i + W);
            *w.add(9) = d;
            *w.add(10) = p + 10 + (10 << 16);
            *w.add(11) = uv(i + W + 1);
        }
    }
}

/// Layer 3, the shafts. Under water, every other point; while it is
/// `rough`, every third, in two lengths, bent.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.scene.shafts"
)]
fn shafts(scene: &Scene, list: &mut List<'_>, lx: i32, ly: i32, wet: bool, rough: bool) {
    let Scene {
        strength,
        length,
        amber,
        moved,
        ..
    } = scene;
    let thin = if rough {
        40
    } else if wet {
        30
    } else {
        15
    };
    // Where the water shows what lies at a place.
    let through = |x: i32, y: i32| {
        let (cx, cy) = (
            ((x * 205) >> 11).clamp(0, 32),
            ((y * 205) >> 11).clamp(0, 24),
        );
        // SAFETY: held to the corners in view.
        let (u, v) = unsafe { *moved.get_unchecked((cy + 1) as usize * W + cx as usize + 1) };
        xy(x - i32::from(u), y - i32::from(v))
    };
    for &(first, count, _) in &STROKES {
        let table = amber;
        // Strength, colour, half-way colour, the near end, middle and far end
        // of the shaft before, and whether its middle is bent.
        let mut before = (0i32, 0u32, 0u32, 0u32, 0u32, 0u32, false);
        let points = &POINTS[usize::from(first)..usize::from(first) + usize::from(count)];
        let every = if rough {
            3
        } else if wet {
            2
        } else {
            1
        };
        let mut n = 0;
        while n < points.len() {
            let (x, y, w) = points[n].read();
            n = if n + 1 < points.len() {
                (n + every).min(points.len() - 1)
            } else {
                points.len()
            };
            let (x, y) = (i32::from(x) >> 3, i32::from(y) >> 3);
            let (dx, dy) = (x - lx, y - ly);
            let near = ((dx * dx + dy * dy) >> 7) as usize;
            if near > 255 {
                before.0 = 0;
                continue;
            }
            // SAFETY: `near` was looked at, and the strengths are held to the tables.
            let now = unsafe {
                let q = ((i32::from(*strength.get_unchecked(near)) * i32::from(w)) >> 8).min(255);
                if q * 2 < thin - 8 {
                    before.0 = 0;
                    continue;
                }
                let reach = i32::from(*length.get_unchecked(near));
                let (mx, my) = ((dx * reach) >> 6, (dy * reach) >> 6);
                let (x, y) = (x + 160, y + 120);
                let colour = *table.get_unchecked(q as usize);
                if rough {
                    let (hx, hy) = (x + ((mx * 3) >> 3), y + ((my * 3) >> 3));
                    let half = through(hx, hy);
                    (
                        q,
                        colour,
                        *table.get_unchecked(((q * 5) >> 3) as usize),
                        through(x, y),
                        half,
                        through(x + mx, y + my),
                        half != xy(hx, hy),
                    )
                } else {
                    (q, colour, 0, xy(x, y), 0, xy(x + mx, y + my), false)
                }
            };
            if before.0 != 0 && before.0 + now.0 >= thin {
                let (a, b) = (&before, &now);
                // Where the water is still, one length does.
                let bent = a.6 || b.6;
                let middle = if bent {
                    (a.2, a.4, b.2, b.4)
                } else {
                    (0, a.5, 0, b.5)
                };
                // SAFETY: room for eight words each.
                unsafe {
                    if let Some(w) = list.room(3, 8) {
                        *w = G4_BLEND | a.1;
                        *w.add(1) = a.3;
                        *w.add(2) = b.1;
                        *w.add(3) = b.3;
                        *w.add(4) = middle.0;
                        *w.add(5) = middle.1;
                        *w.add(6) = middle.2;
                        *w.add(7) = middle.3;
                    }
                    if bent {
                        if let Some(w) = list.room(3, 8) {
                            *w = G4_BLEND | a.2;
                            *w.add(1) = a.4;
                            *w.add(2) = b.2;
                            *w.add(3) = b.4;
                            *w.add(4) = 0;
                            *w.add(5) = a.5;
                            *w.add(6) = 0;
                            *w.add(7) = b.5;
                        }
                    }
                }
            }
            before = now;
        }
    }
}

/// A soft disc of light, `c` in the middle and nothing at the edge.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.scene.round"
)]
fn round(list: &mut List<'_>, layer: usize, (x, y): (i32, i32), r: i32, c: u32) {
    if c == 0 {
        return;
    }
    let k = (r * 181) >> 8;
    let points = [
        (r, 0),
        (k, k),
        (0, r),
        (-k, k),
        (-r, 0),
        (-k, -k),
        (0, -r),
        (k, -k),
        (r, 0),
    ];
    for j in (0..8).step_by(2) {
        let at = |n: usize| xy(x + points[n].0, y + points[n].1);
        list.add(
            layer,
            [G4_BLEND, at(j), c, xy(x, y), 0, at(j + 1), 0, at(j + 2)],
        );
    }
}

/// Follow the outside stroke to the knot. The last point belongs to the crossing
/// strokes, just beyond the end of the curve. All coordinates come from the mark.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.scene.braid"
)]
#[inline(never)]
fn braid(t: i32) -> (i32, i32) {
    let (start, count, _) = STROKES[3];
    let point = |i: i32| {
        if i >= i32::from(count) {
            (LAST.1 * 8, LAST.2 * 8)
        } else {
            let (x, y, _) = POINTS[usize::from(start) + i as usize].read();
            (1280 + i32::from(x), 960 + i32::from(y))
        }
    };
    let t = t.clamp(0, 256) * i32::from(count);
    let (ax, ay) = point(t >> 8);
    let (bx, by) = point((t >> 8) + 1);
    let mix = |a, b| ((a << 8) + (b - a) * (t & 255) + 1024) >> 11;
    (mix(ax, bx), mix(ay, by))
}

/// A pair of tapered rays. The two lit corners meet at the centre of the glint.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.scene.streak"
)]
fn streak(list: &mut List<'_>, (x, y): (i32, i32), (dx, dy): (i32, i32), c: u32) {
    let (u, v) = (-dy.signum(), dx.signum());
    list.add(
        1,
        [
            G4_BLEND,
            xy(x - dx, y - dy),
            c,
            xy(x - u, y - v),
            c,
            xy(x + u, y + v),
            0,
            xy(x + dx, y + dy),
        ],
    );
}

/// A bead of light follows the curve and collects at the tip. Its reflection
/// opens into a four-point star just as the last drop strikes the water.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.scene.glint"
)]
fn glint(list: &mut List<'_>, f: i32) {
    let t = f - LAST.0;
    if !(-57..8).contains(&t) {
        return;
    }
    let glow = smooth(t, -57, -46) - smooth(t, 0, 8);
    let flash = smooth(t, -9, -1) - smooth(t, 0, 7);
    let path = |frame| braid(span(frame, -54, -9));
    let head = path(t);
    // A short, warm wake and a cool edge pick up the two colours of the water.
    for back in [9, 6, 3] {
        let a = ((12 - back) * (glow - flash)) >> 5;
        round(list, 1, path(t - back), 7, rgb(a, a >> 1, a >> 3));
    }
    let warm = (glow * 88 + flash * 40) >> 8;
    round(
        list,
        1,
        head,
        14 + (flash >> 4),
        rgb(warm, (warm * 5) >> 3, warm >> 2),
    );
    let hot = (glow * 236) >> 8;
    round(
        list,
        1,
        head,
        5 + (flash >> 6),
        rgb(hot, hot, (hot * 7) >> 3),
    );
    let r = 8 + (flash >> 3);
    streak(list, head, (r, 0), rgb(hot, (hot * 7) >> 3, (hot * 5) >> 3));
    streak(
        list,
        head,
        (0, 6 + (r >> 1)),
        rgb((hot * 5) >> 3, (hot * 7) >> 3, hot),
    );
    if flash > 32 {
        let q = 1 + (flash >> 5);
        let pale = rgb(flash >> 2, flash >> 1, (flash * 3) >> 2);
        streak(list, head, (q, q), pale);
        streak(list, head, (-q, q), pale);
    }
}

/// A drop on its way down, seen from above, and the beads it throws up, in the lamp's colours.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.scene.falling"
)]
fn falling(list: &mut List<'_>, f: i32, (when, x, y, _): Drop, seen: i32) {
    let left = when - f;
    if (0..seen).contains(&left) {
        // Large and faint near the eye, small and bright at the water.
        let part = left * 256 / seen;
        let glow = 255 - ((part * 170) >> 8);
        let size = 4 + ((part * 34) >> 8);
        let light = rgb(glow, (glow * 236) >> 8, (glow * 200) >> 8);
        round(list, 1, (x, y), size, light);
        round(list, 1, (x, y), size * 2, rgb(92, 60, 34));
    }
    let t = f - when;
    if (1..22).contains(&t) {
        const WAYS: [(i32, i32); 10] = [
            (9, -7),
            (-8, -9),
            (12, 2),
            (-12, 1),
            (4, -13),
            (-3, -11),
            (7, 9),
            (-8, 8),
            (1, 12),
            (-13, -5),
        ];
        let fade = 255 - t * 11;
        for (n, (dx, dy)) in WAYS.into_iter().enumerate() {
            let reach = t * (30 - t);
            let (bx, by) = (x + ((dx * reach) >> 5), y + ((dy * reach) >> 5));
            let r = 1 + (n as i32 & 1) + i32::from(t < 12);
            let c = if n % 3 == 0 {
                rgb((fade * 100) >> 8, (fade * 225) >> 8, fade)
            } else {
                rgb(fade, (fade * 205) >> 8, (fade * 140) >> 8)
            };
            list.add(
                1,
                [
                    F4_BLEND | c,
                    xy(bx - r, by),
                    xy(bx, by - r),
                    xy(bx, by + r),
                    xy(bx + r, by),
                ],
            );
        }
    }
}
