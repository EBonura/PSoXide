//! Packet writing: the straight-line fast path and the shared near-plane path.

use super::cut::{bend_edges, cut_quad, Writer};
use super::*;

#[inline(always)]
fn depth_code(point: &GridScreen) -> u32 {
    #[cfg(target_endian = "little")]
    {
        const {
            assert!(core::mem::align_of::<GridScreen>() >= 4);
            assert!(core::mem::offset_of!(GridScreen, sz) == 4);
            assert!(core::mem::offset_of!(GridScreen, code) == 6);
        }
        // SAFETY: adjacent initialized u16 fields in this repr(C) record
        // form one aligned word, with depth in the low half on little endian.
        unsafe { core::ptr::from_ref(point).cast::<u32>().add(1).read() }
    }
    #[cfg(target_endian = "big")]
    {
        u32::from(point.sz) | (u32::from(point.code) << 16)
    }
}

// Quad indices and UVs are adjacent halfwords in an aligned room record.
// Read a pair per bus transaction. The caller chooses the field, so no
// overread of a standalone two-byte-aligned array is possible.
#[inline(always)]
fn corner_pairs<const UV: bool>(quad: &Quad) -> [u32; 2] {
    const {
        assert!(core::mem::align_of::<Quad>() >= 4);
        assert!(core::mem::offset_of!(Quad, v) % 4 == 0);
        assert!(core::mem::offset_of!(Quad, uv) % 4 == 0);
    }
    let field = if UV { &quad.uv } else { &quad.v };
    // SAFETY: both fields span eight initialized bytes at a word boundary.
    let words = unsafe { core::ptr::from_ref(field).cast::<[u32; 2]>().read() };
    if cfg!(target_endian = "big") {
        words.map(|w| w.rotate_left(16))
    } else {
        words
    }
}

impl GridRenderer {
    /// Write the queued quads as one packet stream into `out`.
    ///
    /// Forward (`reverse` false) the stream starts at `out[0]`. Reverse it
    /// ends at the end of `out`, written back to front, so a descending
    /// arena takes it in place instead of sliding it against the frame's
    /// packets; `GridFrame::packet_words` says how much of the tail is used.
    /// Either way the stream holds the quads in queue order.
    pub(super) fn emit(
        &mut self,
        room: &RoomView<'_>,
        eye: &RoomCamera<'_>,
        materials: &[GridMaterial],
        out: &mut [u32],
        frame: &mut GridFrame,
        reverse: bool,
    ) {
        if reverse {
            self.emit_dir::<true>(room, eye, materials, out, frame);
        } else {
            self.emit_dir::<false>(room, eye, materials, out, frame);
        }
    }

    #[inline(never)]
    fn emit_dir<const REVERSE: bool>(
        &mut self,
        room: &RoomView<'_>,
        eye: &RoomCamera<'_>,
        materials: &[GridMaterial],
        out: &mut [u32],
        frame: &mut GridFrame,
    ) {
        let start = out.as_mut_ptr();
        // SAFETY: one past the end of the slice.
        let end = unsafe { start.add(out.len()) };
        // Forward: the next word to write. Reverse: the first word written.
        let mut next = if REVERSE { end } else { start };
        let mut packets = 0u32;
        let mut robust_quads = 0u16;
        let mut robust_packets = 0u32;
        let quad_total = room.render.quads.len();
        let this = &*self;
        let count = this.quads.len();
        let mut position = 0;
        // The loop over the quads runs with its stack in the scratchpad (see
        // `PhaseStack`) up to a quad that needs the near-plane path, whose
        // call tree is too deep for it: that one is drawn here, on the RAM
        // stack, and the loop goes on after it. The packets keep queue order.
        while let Some(stop) = {
            // SAFETY: see `PhaseStack`; the fast loop's own tree is shallow.
            unsafe {
                PhaseStack::run(|| {
                    this.emit_straight::<REVERSE>(
                        room,
                        materials,
                        frame,
                        (start, end),
                        &mut next,
                        &mut packets,
                        position,
                    )
                })
            }
        } {
            let (at, bends) = stop;
            position = at + 1;
            // Reverse walks the queue backwards so the stream keeps its order.
            let q = usize::from(if REVERSE {
                this.quads[count - 1 - at]
            } else {
                this.quads[at]
            });
            // SAFETY: queued from valid quad indices (cell quads below
            // `quad_total`, merged quads after).
            let quad = unsafe {
                if q >= quad_total {
                    room.render.lod_quads.get_unchecked(q - quad_total)
                } else {
                    room.render.quads.get_unchecked(q)
                }
            };
            // Its material passed the checks of the loop that sent it here.
            let Some(material) = materials.get(usize::from(quad.material)) else {
                continue;
            };
            // Near-plane, oversize and saturated quads share one path, and so
            // do quads whose texture would bend: the room has to hold the
            // worst case of the longer one.
            // SAFETY: both pointers lie in the packet storage.
            let room_left = unsafe {
                if REVERSE {
                    next.offset_from(start)
                } else {
                    end.offset_from(next)
                }
            };
            if room_left < ROBUST_WORST_WORDS as isize {
                frame.overflowed = true;
                break;
            }
            if bends != 0 {
                let Some((origin, window)) = material.addressing(quad, TextureWindow::NONE.word())
                else {
                    continue;
                };
                // SAFETY: validation proved every corner index is in range.
                let corners = unsafe {
                    [0, 1, 2, 3].map(|k| &*this.screen.as_ptr().add(usize::from(quad.v[k])))
                };
                let mut write = Writer {
                    material,
                    origin,
                    window,
                    packets: 0,
                };
                // SAFETY: room for the worst case was just checked; in
                // reverse the pieces are built at the low end of the free
                // space and moved up against the stream, as below.
                unsafe {
                    if REVERSE {
                        let built = cut_quad(start, room, quad, corners, bends, &mut write);
                        let words = built.offset_from(start) as usize;
                        core::ptr::copy(start, next.sub(words), words);
                        next = next.sub(words);
                    } else {
                        next = cut_quad(next, room, quad, corners, bends, &mut write);
                    }
                }
                packets += write.packets;
                continue;
            }
            robust_quads += 1;
            let before = packets;
            // SAFETY: room for the worst case was just checked. In reverse
            // the packets are built at the low end of the free space and then
            // moved up against the stream written so far.
            unsafe {
                if REVERSE {
                    let built = robust_quad(start, next, room, eye, quad, material, &mut packets);
                    let words = built.offset_from(start) as usize;
                    core::ptr::copy(start, next.sub(words), words);
                    next = next.sub(words);
                } else {
                    next = robust_quad(next, end, room, eye, quad, material, &mut packets);
                }
            }
            robust_packets += packets - before;
        }
        frame.robust_quads = robust_quads;
        frame.robust_packets = robust_packets.min(u32::from(u16::MAX)) as u16;
        frame.packets = packets;
        // SAFETY: both pointers lie in the packet storage.
        frame.packet_words = unsafe {
            if REVERSE {
                end.offset_from(next)
            } else {
                next.offset_from(start)
            }
        } as usize;
    }

    /// The straight-line part of the emit loop: from queue `position` on,
    /// write the quads the GPU draws as they are. Returns the queue position
    /// of the first quad that needs the near-plane path (with the bits of its
    /// bending edges when it is the cutter's instead), or `None` when the
    /// queue is done or the packet storage ran out.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn emit_straight<const REVERSE: bool>(
        &self,
        room: &RoomView<'_>,
        materials: &[GridMaterial],
        frame: &mut GridFrame,
        (start, end): (*mut u32, *mut u32),
        next_word: &mut *mut u32,
        packets_written: &mut u32,
        from: usize,
    ) -> Option<(usize, u8)> {
        let mut next = *next_word;
        let mut packets = *packets_written;
        let cache = self.screen.as_ptr();
        let window_reset = TextureWindow::NONE.word();
        let quad_total = room.render.quads.len();
        let queue = self.quads.as_slice();
        let count = queue.len();
        let mut stop = None;
        for position in from..count {
            // Reverse walks the queue backwards so the stream keeps its order.
            let q = usize::from(if REVERSE {
                queue[count - 1 - position]
            } else {
                queue[position]
            });
            let merged = q >= quad_total;
            // SAFETY: queued from valid quad indices (cell quads below
            // `quad_total`, merged quads after).
            let quad = unsafe {
                if merged {
                    room.render.lod_quads.get_unchecked(q - quad_total)
                } else {
                    room.render.quads.get_unchecked(q)
                }
            };
            // SAFETY: validation proved every corner index is in range. A
            // triangle repeats its third corner, so the fourth lookup is
            // harmless.
            let [ab, cd] = corner_pairs::<false>(quad);
            let (s0, s1, s2, s3) = unsafe {
                (
                    &*cache.add(usize::from(ab as u16)),
                    &*cache.add(usize::from((ab >> 16) as u16)),
                    &*cache.add(usize::from(cd as u16)),
                    &*cache.add(usize::from((cd >> 16) as u16)),
                )
            };
            // Each outcode shares a word with its depth. Keep both in
            // registers so the depth sum needs no second trip to main RAM.
            let [a, b, c, d] = [s0, s1, s2, s3].map(depth_code);
            if (a & b & c & d) >> 16 & u32::from(OFF_ANY) != 0 {
                frame.screen_culled += 1;
                continue;
            }
            let Some(material) = materials.get(usize::from(quad.material)) else {
                frame.material_missing += 1;
                continue;
            };
            if !material.resident {
                frame.material_missing += 1;
                continue;
            }
            let Some((origin, window)) = material.addressing(quad, window_reset) else {
                frame.material_missing += 1;
                continue;
            };
            let any = ((a | b | c | d) >> 16) as u16;
            let triangle = quad.flags & QUAD_TRI != 0;
            // Projection certifies the common case once per shared vertex.
            let fast =
                any & (NEAR | CHECK_SPAN) == 0 || (any & NEAR == 0 && gpu_safe(&[s0, s1, s2, s3]));
            // A quad the GPU draws as given, but whose texture would bend
            // visibly, is cut where it bends (see `cut`). Only a repeating
            // quad is tested: it carries up to four tiles of texture, so its
            // texture bends four times as far in texels as a plain quad's of
            // the same shape, and the walls that show the worst bending (tall
            // pillars seen at a slant) are all of this kind. Testing every
            // quad took more of the frame than the plain ones gained.
            let bends = if fast && !triangle && quad.flags2 & QUAD2_REPEAT != 0 {
                bend_edges(&[s0, s1, s2, s3])
            } else {
                0
            };
            if !fast || bends != 0 {
                stop = Some((position, bends));
                break;
            }
            let sum = (a & 0xffff) + (b & 0xffff) + (c & 0xffff);
            let otz = if triangle {
                (sum * 0x155) >> 12
            } else {
                (sum + (d & 0xffff)) >> 4
            };
            if otz == 0 || otz >= 2048 {
                frame.depth_skipped += 1;
                continue;
            }
            let words = if triangle {
                QUAD_PACKET_WORDS - 3
            } else {
                QUAD_PACKET_WORDS
            };
            // SAFETY: both pointers lie in the packet storage.
            let room_left = unsafe {
                if REVERSE {
                    next.offset_from(start)
                } else {
                    end.offset_from(next)
                }
            };
            if room_left < words as isize {
                frame.overflowed = true;
                break;
            }
            // SAFETY: room for `words` was just checked.
            unsafe {
                if REVERSE {
                    next = next.sub(words);
                }
                let after = if triangle {
                    write_triangle(next, quad, material, [s0, s1, s2], otz, origin, window)
                } else {
                    write_quad(next, quad, material, [s0, s1, s2, s3], otz, origin, window)
                };
                if !REVERSE {
                    next = after;
                }
            }
            packets += 1;
        }
        *next_word = next;
        *packets_written = packets;
        stop
    }
}

/// Whether the GPU draws a quad with these screen corners as given: every
/// corner inside its 11-bit coordinates and the polygon under the 1024 by 512
/// span limit.
#[inline(always)]
fn gpu_safe(corners: &[&GridScreen; 4]) -> bool {
    // A triangle repeats its third corner in the fourth, so four corners
    // always give its extent.
    let x = |k: usize| i32::from(corners[k].sxy as u16 as i16);
    let y = |k: usize| i32::from((corners[k].sxy >> 16) as u16 as i16);
    let (left, right) = (
        x(0).min(x(1)).min(x(2)).min(x(3)),
        x(0).max(x(1)).max(x(2)).max(x(3)),
    );
    let (top, bottom) = (
        y(0).min(y(1)).min(y(2)).min(y(3)),
        y(0).max(y(1)).max(y(2)).max(y(3)),
    );
    left > -1000
        && right < 1000
        && top > -1000
        && bottom < 1000
        && right - left <= 1023
        && bottom - top <= 511
}

/// Write one textured Gouraud quad packet; returns the next free word.
/// `origin` is the UV offset added to every corner and `window` the GP0(E2)
/// word the packet carries (see [`GridMaterial::addressing`]).
///
/// The GPU splits a quad `(a, b, c, d)` along `b-c`, so the corners go out as
/// `(1, 0, 2, 3)` to split along the 0-2 diagonal.
///
/// # Safety
/// `next` must have room for [`QUAD_PACKET_WORDS`].
#[inline(always)]
pub(super) unsafe fn write_quad(
    next: *mut u32,
    quad: &Quad,
    material: &GridMaterial,
    s: [&GridScreen; 4],
    otz: u32,
    origin: u32,
    window: u32,
) -> *mut u32 {
    let clut = u32::from(material.clut) << 16;
    let tpage = u32::from(material.tpage) << 16;
    let command = TEXTURED_GOURAUD_COMMAND | 0x0800_0000 | material.command_bits;
    let [ab, cd] = corner_pairs::<true>(quad);
    let uv = |word: u32| word.wrapping_add(origin) & 0xffff;
    // SAFETY: the caller reserved room for the whole packet.
    unsafe {
        next.write((13 << 24) | otz);
        next.add(1).write(window);
        next.add(2).write(command | quad.color[1]);
        next.add(3).write(s[1].sxy);
        next.add(4).write(uv(ab >> 16) | clut);
        next.add(5).write(quad.color[0]);
        next.add(6).write(s[0].sxy);
        next.add(7).write(uv(ab) | tpage);
        next.add(8).write(quad.color[2]);
        next.add(9).write(s[2].sxy);
        next.add(10).write(uv(cd));
        next.add(11).write(quad.color[3]);
        next.add(12).write(s[3].sxy);
        next.add(13).write(uv(cd >> 16));
        next.add(14)
    }
}

/// Write one textured Gouraud triangle packet; returns the next free word.
///
/// # Safety
/// `next` must have room for `QUAD_PACKET_WORDS - 3`.
#[inline(always)]
pub(super) unsafe fn write_triangle(
    next: *mut u32,
    quad: &Quad,
    material: &GridMaterial,
    s: [&GridScreen; 3],
    otz: u32,
    origin: u32,
    window: u32,
) -> *mut u32 {
    let clut = u32::from(material.clut) << 16;
    let tpage = u32::from(material.tpage) << 16;
    let command = TEXTURED_GOURAUD_COMMAND | material.command_bits;
    let uv = |k: usize| (u32::from(quad.uv[k]).wrapping_add(origin)) & 0xffff;
    // SAFETY: the caller reserved room for the whole packet.
    unsafe {
        next.write((10 << 24) | otz);
        next.add(1).write(window);
        next.add(2).write(command | quad.color[0]);
        next.add(3).write(s[0].sxy);
        next.add(4).write(uv(0) | clut);
        next.add(5).write(quad.color[1]);
        next.add(6).write(s[1].sxy);
        next.add(7).write(uv(1) | tpage);
        next.add(8).write(quad.color[2]);
        next.add(9).write(s[2].sxy);
        next.add(10).write(uv(2));
        next.add(11)
    }
}

/// The shared path: clip against the near plane in room space, project the
/// result, and hand it to the depth-band splitter with the exact reprojection
/// and window clip.
///
/// # Safety
/// `next..end` must have room for [`ROBUST_WORST_WORDS`].
#[inline(never)]
unsafe fn robust_quad(
    next: *mut u32,
    end: *mut u32,
    room: &RoomView<'_>,
    eye: &RoomCamera<'_>,
    quad: &Quad,
    material: &GridMaterial,
    packets: &mut u32,
) -> *mut u32 {
    let count = if quad.flags & QUAD_TRI != 0 { 3 } else { 4 };
    // Close corners can have saturated screen positions. Test the original
    // positions against the room's loaded side planes before touching the
    // material, colours, UVs or the splitter's vertex storage.
    let positions = quad.v.map(|index| {
        // SAFETY: validation proved all four indices, including a triangle's
        // repeated last corner, are in range.
        let v = unsafe { room.render.vertices.get_unchecked(usize::from(index)) };
        [v.x, v.y, v.z]
    });
    if eye.frustum.outside_sides(&positions[..count]) {
        return next;
    }
    let Some((origin, window)) = material.addressing(quad, TextureWindow::NONE.word()) else {
        return next;
    };
    let repeat = quad.flags2 & QUAD2_REPEAT != 0;
    let mut source = [AffineVertex::default(); 4];
    // One index walks four parallel tables; the indexed form keeps the loop
    // a counted one on the guest.
    #[allow(clippy::needless_range_loop)]
    for k in 0..count {
        let uv = quad.uv[k].wrapping_add(origin as u16);
        source[k] = AffineVertex {
            position: positions[k],
            uv: [uv as u8, (uv >> 8) as u8],
            color: quad.color[k],
            screen: [0, 0],
            depth: 0,
        };
    }
    // Room for the clipped polygon plus the splitter's scratch vertices.
    let mut clipped = [AffineVertex::default(); 6 + psx_engine::AFFINE_SPLIT_SCRATCH_VERTICES];
    let near = &eye.frustum.planes[0];
    let behind = source[..count]
        .iter()
        .any(|v| FrustumPlanes::distance(near, v.position) < 0);
    let polygon = if behind {
        let n = clip_polygon_plane(near, &source[..count], &mut clipped[..6]);
        if n < 3 {
            return next;
        }
        n
    } else {
        clipped[..count].copy_from_slice(&source[..count]);
        count
    };
    for vertex in clipped[..polygon].iter_mut() {
        let p = scene::project_vertex_scheduled(GteVec3I16::new(
            vertex.position[0],
            vertex.position[1],
            vertex.position[2],
        ));
        vertex.screen = [p.sx, p.sy];
        vertex.depth = u32::from(p.sz);
    }
    let surface = AffineSurface {
        first_vertex: 0,
        vertex_count: polygon as u16,
        tpage: material.tpage,
        clut: material.clut,
        uv_offset: [0; 2],
        // A repeating quad takes the windowed packet shape: its own window
        // word in front and a reset behind, with raw UVs.
        compact: u8::from(!repeat),
        texture_window_word: if repeat { window } else { 0 },
        color_command_word: TEXTURED_GOURAUD_COMMAND | material.command_bits,
    };
    let near_view = NearView {
        rows: eye.view.rotation.m,
        translation: [
            eye.view.translation.x,
            eye.view.translation.y,
            eye.view.translation.z,
        ],
        focal_length: eye.focal_length,
        center: [eye.screen[0] / 2, eye.screen[1] / 2],
    };
    // SAFETY: `clipped` holds `polygon` projected vertices plus the splitter's
    // scratch slots; `next..end` has room per the caller's contract.
    let drawn = unsafe {
        submit_surface_batch_near(
            clipped.as_mut_ptr(),
            polygon,
            &surface,
            1,
            next,
            end,
            GRID_RENDER_PROFILE,
            &near_view,
        )
    };
    *packets += drawn.packets;
    drawn.next_packet
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod packed_tests {
    use super::*;

    #[test]
    fn paired_fields_keep_corner_order_and_do_not_carry_into_packet_words() {
        let material = GridMaterial {
            clut: 0x89ab,
            tpage: 0x7654,
            ..GridMaterial::default()
        };
        let quad = Quad {
            v: [0x4321, 0xffff, 0, 0x8000],
            uv: [0xfffe, 0xffff, 0x1234, 0x8000],
            color: [1, 2, 3, 4],
            ..Quad::default()
        };
        assert_eq!(corner_pairs::<false>(&quad), [0xffff4321, 0x80000000]);
        let points = [0, 1, 2, 3].map(|i| GridScreen {
            sxy: 10 + i,
            sz: quad.v[i as usize],
            code: 1 << i,
        });
        for p in &points {
            assert_eq!(depth_code(p), u32::from(p.sz) | u32::from(p.code) << 16);
        }
        for origin in [0, 1, 0x1234, 0xffff] {
            let mut packet = [0; QUAD_PACKET_WORDS];
            // SAFETY: one full quad packet is available.
            unsafe {
                write_quad(
                    packet.as_mut_ptr(),
                    &quad,
                    &material,
                    points.each_ref(),
                    42,
                    origin,
                    0xe2000000,
                );
            }
            let [a, b, c, d] = quad.uv.map(|uv| u32::from(uv.wrapping_add(origin as u16)));
            assert_eq!(
                packet,
                [
                    0x0d00002a,
                    0xe2000000,
                    0x3c000002,
                    11,
                    0x89ab0000 | b,
                    1,
                    10,
                    0x76540000 | a,
                    3,
                    12,
                    c,
                    4,
                    13,
                    d,
                ]
            );
        }
    }
}
