//! The still picture of both names in VRAM: what the water shows of them.

use psx_gpu::prim::FillRect;
use psx_gpu::Gpu;

use crate::data::{NORMALS, POINTS, STROKES};
use crate::list::{rgb, xy, ADD, F4_BLEND};

/// The picture, 15 bits a pixel, right of the frame buffers.
pub const ART_X: u16 = 320;
/// Its texture pages (15 bits a texel, additive), from x 0 and from x 128 of the picture.
pub const ART_LEFT: u32 = (ART_X as u32 / 64) | 1 << 5 | 2 << 7;
pub const ART_RIGHT: u32 = ((ART_X as u32 + 128) / 64) | 1 << 5 | 2 << 7;

/// Black where the picture was: what follows finds nothing of it.
pub fn discard(gpu: &mut Gpu) {
    gpu.draw(&FillRect::new((ART_X, 0), (320, 240), (0, 0, 0)));
    gpu.wait_idle();
}

/// Corners of the stroke at point `i`: the middle and half the width across it, 1/8 pixel.
#[inline(always)]
fn sides(i: usize) -> (i32, i32, i32, i32) {
    let (x, y, w) = POINTS[i];
    let (nx, ny) = NORMALS[i];
    let w = i32::from(w);
    (
        i32::from(x),
        i32::from(y),
        i32::from(nx) * w / 254,
        i32::from(ny) * w / 254,
    )
}

/// Draw both names into VRAM at [`ART_X`], smooth at the edges: four passes of a quarter of the
/// light, each a fraction of a pixel aside, added up.
pub fn draw_art(gpu: &mut Gpu) {
    gpu.draw(&FillRect::new((ART_X, 0), (320, 240), (0, 0, 0)));
    gpu.set_draw_area((ART_X, 0), (ART_X + 319, 239));
    gpu.set_draw_offset((ART_X as i16, 0));
    psx_io::gpu::write_command(ADD);
    // Every texel drawn carries the bit that lets it blend when the picture is drawn from.
    psx_io::gpu::write_command(0xe600_0001);
    for (jx, jy) in [(1, 3), (3, 7), (5, 1), (7, 5)] {
        for &(first, count, group) in &STROKES {
            let colour = match group {
                3 => rgb(18, 54, 64),
                1 => rgb(56, 62, 64),
                _ => rgb(64, 64, 60),
            };
            for i in usize::from(first)..usize::from(first) + usize::from(count) - 1 {
                let (ax, ay, au, av) = sides(i);
                let (bx, by, bu, bv) = sides(i + 1);
                let p = |x: i32, y: i32| xy((x + jx + 1280) >> 3, (y + jy + 960) >> 3);
                // The X's second bar stops either side of the first: light laid on light would
                // leave a bright square where they cross.
                let cut = group == 3 && i + 2 == POINTS.len();
                let at = |t: i32| (ax + ((bx - ax) * t >> 8), ay + ((by - ay) * t >> 8));
                let pieces = if cut {
                    [(at(0), at(105)), (at(151), at(256))]
                } else {
                    [((ax, ay), (bx, by)), ((0, 0), (0, 0))]
                };
                for ((ax, ay), (bx, by)) in pieces.into_iter().take(1 + usize::from(cut)) {
                    psx_io::gpu::wait_command_ready();
                    for w in [
                        F4_BLEND | colour,
                        p(ax + au, ay + av),
                        p(bx + bu, by + bv),
                        p(ax - au, ay - av),
                        p(bx - bu, by - bv),
                    ] {
                        psx_io::gpu::write_command(w);
                    }
                }
            }
        }
    }
    psx_io::gpu::wait_command_ready();
    psx_io::gpu::write_command(0xe600_0000);
    gpu.wait_idle();
}
