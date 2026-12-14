//! The grid world renderer.
//!
//! A frame draws each visible room in turn:
//!
//! 1. [`GridRenderer::draw_room`] culls the room's cells by row spans against
//!    the near, left and right planes and tests cell heights against the
//!    vertical planes. Upper faces can be excluded across an entire row.
//! 2. Quads of the surviving cells are tested for facing before any vertex is
//!    projected. Survivors mark queued corners in the screen cache.
//! 3. The queued corners are projected on the GTE, three at a time. Their
//!    screen outcodes replace the queue markers before the cache is read.
//! 4. One textured Gouraud GP0 packet per surviving quad is written from the
//!    cache. A quad with a corner at or behind the near plane, or one the GPU
//!    would drop for its size, takes the shared near-plane path (world-space
//!    clip, exact reprojection, window clip and depth-band subdivision).
//!
//! Vertices are room-local `i16`. The caller sets the GTE translation to the
//! room's (rotated, camera-relative) origin before the call and passes the
//! frustum planes and camera in the same room-local space.

use alloc::vec;
use alloc::vec::Vec;

use psx_engine::{
    submit_surface_batch_near, AffineSurface, AffineVertex, NearView, SurfaceProfile,
    AFFINE_PACKETS_PER_TRIANGLE,
};
use psx_gpu::material::TextureWindow;
use psx_gte::math::Vec3I16 as GteVec3I16;
use psx_gte::scene;

use crate::format::*;
use crate::view::RoomView;

mod cards;
mod clip;
mod cut;
mod doorway;
pub use doorway::{
    end_wall_hides_box, end_wall_hides_box_with, entrances_hidden, exits_hidden, WallCache,
};
mod emit;
mod frustum;
mod panels;
mod projection;
mod select;
mod skin;

pub use cards::{
    draw_cards, draw_cards_marked, horizon_y, outer_bands, second_atlas_slot, slot_clut_word,
    slot_origin, view_keep, view_toward, write_backdrop, Backdrop, Card, CardBand, CardCamera,
    CardTable, LiveSlot, ATLAS_COLUMNS, ATLAS_ROWS, BACKDROP_PACKET_WORDS, CARD_PACKET_WORDS,
    CARD_UNLIMITED, NO_SLOT, NO_VIEW, OUTER_LAYERS, PICTURE_ROWS, PITCH_TAN_Q12,
    SECOND_ATLAS_SLOTS, SLOTS, SLOT_BYTES, SLOT_HALFWORDS, SLOT_ROWS, TEXELS, VIEWS, VIEW_COS_Q12,
    VIEW_SIN_Q12,
};
pub use clip::clip_polygon_plane;
#[cfg(target_arch = "mips")]
pub use frustum::load_gte_clip_planes;
pub use frustum::{FrustumPlanes, CLIP_ALL_PLANES};
pub use panels::{
    depth_byte, depth_units, draw_panel, FadeRole, PanelCamera, PanelFade, PanelRays, PanelRef,
    PanelScratch, CELLS, CELLS_X, CELLS_Y, CELL_EMPTY, CELL_H, CELL_MIXED, CELL_W, CENTRAL_ROWS,
    CENTRE_COLUMN, COLS, DEPTH_SECTOR_SHIFT, DEPTH_STEPS, FADE_DONE, HEADER_DEPTH_BYTES,
    HEADER_ROOMS_AT, HEADINGS, HORIZON_ROW, MESH, MESH_H, MESH_W, NO_TILE_SLOT, ROWS, TILES,
    TILE_EMPTY, TILE_TEXELS,
};
pub use projection::{
    classic_far_depth, load_view_rotation, view_rotation, Camera, ViewProjection, ViewTransform,
    VIEW_SCALE_Q12,
};
pub use skin::{plan_axes, SkinCamera, SkinRenderer, SKIN_PACKET_WORDS};

/// GP0 command byte of a textured Gouraud polygon, before the size and blend
/// bits.
pub const TEXTURED_GOURAUD_COMMAND: u32 = 0x3400_0000;

/// Depth-band profile of the near-plane path. A tile is small, so the warp a
/// near tile shows is bounded by its own size: one split inside 170 depth
/// units and none beyond, against the third-person profile's 340 and 170
/// for big patches.
pub(crate) const GRID_RENDER_PROFILE: SurfaceProfile = SurfaceProfile {
    split_once_below: 170,
    split_twice_below: 0,
    ..SurfaceProfile::THIRD_PERSON
};

/// Affine texture error, in eighths of a pixel (3 pixels), a repeating quad's
/// edge may carry before the renderer cuts the quad (see `psx_engine::tess`).
/// The GPU interpolates texture coordinates in screen space, so the picture on
/// a wall that runs away from the eye bends where the quad's depth changes
/// most.
pub(crate) const WARP_BUDGET_Q3: u16 = 24;

/// A material slot as the runtime resolved it: page words and the texture's
/// page-local origin, or not resident while its texture is not uploaded.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct GridMaterial {
    /// Texture-page word including the blend bits.
    pub tpage: u16,
    pub clut: u16,
    /// Page-local origin of the texture, `u | v << 8`.
    pub uv_origin: u16,
    /// Extra GP0 command bits (the semi-transparency bit for blended
    /// materials), zero for opaque.
    pub command_bits: u32,
    pub resident: bool,
    /// The encoded GP0(E2) texture-window command that repeats this
    /// material's texture, or 0 when the texture has no window placement.
    /// Quads flagged [`QUAD2_REPEAT`] draw through it with raw UVs.
    pub window_word: u32,
    /// This frame's UV scroll of an animated material, `u | v << 8` texels
    /// already reduced to the texture's tile (each byte below its tile
    /// size). Zero for a still material, which is nearly all of them. Only
    /// `REPEAT` quads move; see [`Self::addressing`].
    pub scroll: u16,
}

impl GridMaterial {
    /// The UV origin to add and the GP0(E2) word a packet of `quad` carries.
    ///
    /// An ordinary quad adds the texture's page-local origin and resets the
    /// window. A `REPEAT` quad keeps its UVs raw and selects the material's
    /// window, whose offset puts them back on the texture; `None` when the
    /// material has no window to repeat through.
    ///
    /// A scrolling material (`scroll != 0`) adds its offset to a `REPEAT`
    /// quad's raw UVs. The texture window wraps them, so the picture flows
    /// with no change to the geometry. A plain quad has no window to wrap
    /// through and never moves; the cook marks every quad of a scrolling
    /// material `REPEAT`. The still path pays one compare, on the `REPEAT`
    /// branch only.
    #[inline(always)]
    pub(crate) fn addressing(&self, quad: &Quad, window_reset: u32) -> Option<(u32, u32)> {
        if quad.flags2 & QUAD2_REPEAT == 0 {
            Some((u32::from(self.uv_origin), window_reset))
        } else if self.window_word != 0 {
            if self.scroll == 0 {
                Some((0, self.window_word))
            } else {
                Some((self.scroll_origin(quad), self.window_word))
            }
        } else {
            None
        }
    }

    /// Set the scroll from a texel offset (any `u8` per axis, as the level's
    /// UV motion resolves it): reduced to this material's tile, so a wrapped
    /// offset and its remainder draw the same. A material with no window
    /// (`window_word == 0`) has no tile to wrap in and stays still.
    pub fn set_scroll(&mut self, offset: [u8; 2]) {
        if self.window_word == 0 {
            self.scroll = 0;
            return;
        }
        let tile = [self.window_word & 31, (self.window_word >> 5) & 31];
        let reduce = |c: u8, mask: u32| (u32::from(c) & !(mask << 3) & 255) as u16;
        self.scroll = reduce(offset[0], tile[0]) | (reduce(offset[1], tile[1]) << 8);
    }

    /// The UV offset that scrolls `quad` by this frame's `scroll`, as a value
    /// to add to a packed `u | v << 8` corner (wrapping, so a negative axis
    /// shift borrows nothing: both axes land inside `0..=255`).
    ///
    /// Packet UVs are bytes the GPU interpolates without wrapping, so a
    /// corner may not wrap past 255 or below 0 on its own. The offset is
    /// instead placed per axis: the quad's lowest UV moves to
    /// `(lowest + scroll) mod tile`, the same picture the window shows for
    /// `lowest + scroll`, and the rest follow. That lands the whole range in
    /// `0..=255` as long as the quad spans at most `256 - tile` texels on the
    /// axis, which the cook guarantees for a scrolling material (three
    /// 64 texel tiles at most). A quad that does not fit on an axis stays
    /// still on that axis rather than tearing.
    #[inline(never)]
    fn scroll_origin(&self, quad: &Quad) -> u32 {
        let count = if quad.flags & QUAD_TRI != 0 { 3 } else { 4 };
        let tile = [
            256 - ((self.window_word & 31) << 3) as i32,
            256 - (((self.window_word >> 5) & 31) << 3) as i32,
        ];
        let mut shift = [0i32; 2];
        for axis in 0..2 {
            let (mut lo, mut hi) = (255i32, 0i32);
            for uv in &quad.uv[..count] {
                let c = i32::from((uv >> (8 * axis)) as u8);
                lo = lo.min(c);
                hi = hi.max(c);
            }
            let scroll = i32::from((self.scroll >> (8 * axis)) as u8);
            shift[axis] = scroll_shift(lo, hi, scroll, tile[axis]);
        }
        (shift[0] + (shift[1] << 8)) as u32
    }
}

/// The UV shift of one axis of a scrolled `REPEAT` quad whose corners span
/// `lo..=hi` texels, for a scroll of `scroll` texels in a texture window of
/// `tile` texels (a power of two): the quad's lowest UV lands on
/// `(lo + scroll) mod tile`, which draws what `lo + scroll` would through the
/// window, and the whole span stays in `0..=255`. `0` (no scroll on this
/// axis) when the span is too wide for the shift to fit a byte. The editor
/// preview calls this too, so it moves exactly as the renderer does.
#[inline(always)]
pub fn scroll_shift(lo: i32, hi: i32, scroll: i32, tile: i32) -> i32 {
    let d = ((lo + scroll) & (tile - 1)) - lo;
    if hi + d > 255 {
        0
    } else {
        d
    }
}

/// What one frame produced. Counters add up across rooms.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct GridFrame {
    pub packet_words: usize,
    pub packets: u32,
    /// An open sector is inside the frustum.
    pub sky_visible: bool,
    /// The packet storage ran out; the caller may fence and draw again.
    pub overflowed: bool,
    pub cells_visible: u16,
    pub quads_visible: u16,
    pub vertices_projected: u16,
    pub robust_quads: u16,
    /// Packets the near-plane path produced.
    pub robust_packets: u16,
    pub backface_culled: u16,
    pub screen_culled: u16,
    pub material_missing: u16,
    pub depth_skipped: u16,
    /// Merged far quads queued, and cell quads they replaced.
    pub lod_quads: u16,
    pub lod_replaced: u16,
    /// Rooms not drawn because their tables outgrow the scratch (the core's
    /// maxima disagree with the chunk: a cook or version skew).
    pub rooms_refused: u16,
}

impl GridFrame {
    /// Fold the counters of a later room into this frame.
    pub fn absorb(&mut self, room: &GridFrame) {
        self.packet_words += room.packet_words;
        self.packets += room.packets;
        self.sky_visible |= room.sky_visible;
        self.overflowed |= room.overflowed;
        self.cells_visible = self.cells_visible.saturating_add(room.cells_visible);
        self.quads_visible = self.quads_visible.saturating_add(room.quads_visible);
        self.vertices_projected = self
            .vertices_projected
            .saturating_add(room.vertices_projected);
        self.robust_quads = self.robust_quads.saturating_add(room.robust_quads);
        self.robust_packets = self.robust_packets.saturating_add(room.robust_packets);
        self.backface_culled = self.backface_culled.saturating_add(room.backface_culled);
        self.screen_culled = self.screen_culled.saturating_add(room.screen_culled);
        self.material_missing = self.material_missing.saturating_add(room.material_missing);
        self.depth_skipped = self.depth_skipped.saturating_add(room.depth_skipped);
        self.lod_quads = self.lod_quads.saturating_add(room.lod_quads);
        self.lod_replaced = self.lod_replaced.saturating_add(room.lod_replaced);
        self.rooms_refused = self.rooms_refused.saturating_add(room.rooms_refused);
    }
}

/// The phases of one room draw, for timing marks.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum GridPhase {
    Cells,
    Quads,
    Project,
    Emit,
}

/// Projected corner: packed screen word, GTE depth and an outcode.
#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(crate) struct GridScreen {
    pub sxy: u32,
    pub sz: u16,
    pub code: u16,
}

pub(crate) const OFF_LEFT: u16 = 1;
pub(crate) const OFF_RIGHT: u16 = 2;
pub(crate) const OFF_TOP: u16 = 4;
pub(crate) const OFF_BOTTOM: u16 = 8;
pub(crate) const NEAR: u16 = 16;
pub(crate) const OFF_ANY: u16 = OFF_LEFT | OFF_RIGHT | OFF_TOP | OFF_BOTTOM;

// Bits 8..14 of a projected grid corner identify coordinates beyond
// a 1024 by 512 rectangle around the standard screen centre. Inside,
// every pair fits the GPU's span limits. Outside still needs an exact
// check. Shift the union down one to keep bit 15 free for QUEUED.
const CHECK_SPAN: u16 = 0x7f00;

#[inline(always)]
fn span_code(x: i16, y: i16) -> u16 {
    (((x as u16).wrapping_add(352) & !1023) | ((y as u16).wrapping_add(136) & !511)) >> 1
}

/// Words of the largest fast-path packet: tag, window reset, four corners.
pub(crate) const QUAD_PACKET_WORDS: usize = 14;
/// Worst case for one quad through the shared path (two fan triangles).
pub(crate) const ROBUST_WORST_WORDS: usize = AFFINE_PACKETS_PER_TRIANGLE * 15 * 3;

/// The stack of a room draw's phases. The loops of the four phases hold more
/// live values than the CPU has registers, and on the RAM stack every reload
/// of a spilled one stalls for about six cycles; the scratchpad answers in
/// one. Only where `$sp` points changes, so the packets are the same bytes.
///
/// The grid renderer keeps nothing in the scratchpad, and nothing else is
/// live around a room draw (the model passes and the collision traces that
/// share it run in other phases of the frame), so the stack may take all of
/// it: [`assert_disjoint`](psx_engine::scratchpad::assert_disjoint) records
/// that. `stack-guard` proves the deepest call tree of a phase (the near-plane
/// path of the emit phase) fits, and psx-rt's exception handler leaves `$sp`
/// alone.
type PhaseStack = psx_engine::scratchpad::ScratchpadStack<0, { psx_engine::scratchpad::SIZE }>;
const _: () = psx_engine::scratchpad::assert_disjoint(&[PhaseStack::REGION]);

/// Everything a room draw needs besides the room's data.
pub struct RoomCamera<'a> {
    /// Frustum planes in room-local space.
    pub frustum: &'a FrustumPlanes,
    /// View rotation and the room-local GTE translation.
    pub view: &'a ViewTransform,
    /// The eye in room-local runtime units.
    pub camera: [i32; 3],
    /// Screen size in pixels.
    pub screen: [i32; 2],
    pub focal_length: i32,
    /// Runtime units per sector edge.
    pub sector: i32,
    /// State of the level's visual switches, bit `i` set while slot `i` is
    /// on ([`crate::visual_switch`]). A switched plane or mesh whose slot
    /// says hidden is skipped. Zero with nothing switched.
    pub switches: u32,
}

/// Per-frame working storage, sized for the largest room and reused.
pub struct GridRenderer {
    pub(crate) frame: u16,
    pub(crate) screen: Vec<GridScreen>,
    pub(crate) work: Vec<u16>,
    pub(crate) cells: Vec<u16>,
    /// Parallel to `cells`. Bit 0 selects merged LOD, bits 3..7 skip height bands.
    pub(crate) far: Vec<u8>,
    pub(crate) quads: Vec<u16>,
    /// Frame stamp per LOD block, so each block's merged quads queue once.
    pub(crate) block_stamp: Vec<u16>,
    pub(crate) sky_stamp: Vec<u16>,
    pub(crate) lod_queue: Vec<u16>,
}

impl GridRenderer {
    /// Storage for rooms of up to `max_vertices` vertices, `max_cells` cells
    /// and `max_quads` quads.
    pub fn new(
        max_vertices: usize,
        max_cells: usize,
        max_quads: usize,
        max_blocks: usize,
        max_lod_quads: usize,
    ) -> Self {
        Self {
            frame: 0,
            screen: vec![GridScreen::default(); max_vertices],
            work: Vec::with_capacity(max_vertices),
            cells: Vec::with_capacity(max_cells),
            far: Vec::with_capacity(max_cells),
            quads: Vec::with_capacity(max_quads + max_lod_quads),
            block_stamp: vec![0; max_blocks],
            sky_stamp: vec![0; max_blocks],
            lod_queue: Vec::with_capacity(max_lod_quads),
        }
    }

    /// Storage sized from the scratch maxima the level core carries, so it
    /// is right before any room chunk is resident and for any room that
    /// arrives later.
    pub fn with_maxima(maxima: &RenderMaxima) -> Self {
        Self::new(
            usize::from(maxima.vertices),
            usize::from(maxima.cells),
            usize::from(maxima.quads),
            usize::from(maxima.lod_blocks),
            usize::from(maxima.lod_quads),
        )
    }

    /// Storage sized for the largest room among `rooms`.
    pub fn for_rooms<'a>(rooms: impl Iterator<Item = &'a RoomView<'a>>) -> Self {
        let (mut v, mut c, mut q, mut b, mut l) = (0, 0, 0, 0, 0);
        for room in rooms {
            v = v.max(room.render.vertices.len());
            c = c.max(room.render.cells.len());
            q = q.max(room.render.quads.len());
            b = b.max(room.render.lod_blocks.len());
            l = l.max(room.render.lod_quads.len());
        }
        Self::new(v, c, q, b, l)
    }

    /// Whether the scratch is big enough for `room`. It always is when the
    /// scratch came from the core's maxima and the core matches its chunks.
    #[inline]
    fn fits(&self, room: &RoomView<'_>) -> bool {
        let r = &room.render;
        r.vertices.len() <= self.screen.len()
            && r.lod_blocks.len() <= self.block_stamp.len()
            && r.cells.len() <= self.cells.capacity()
            && r.quads.len() + r.lod_quads.len() <= self.quads.capacity()
            && r.lod_quads.len() <= self.lod_queue.capacity()
    }

    /// Bytes of per-frame working storage this renderer holds.
    pub fn working_bytes(&self) -> usize {
        self.screen.capacity() * core::mem::size_of::<GridScreen>()
            + self.work.capacity() * 2
            + self.cells.capacity() * 3
            + self.quads.capacity() * 2
            + self.block_stamp.capacity() * 4
            + self.lod_queue.capacity() * 2
    }

    /// Draw one room into `out`. The GTE must already hold the view rotation,
    /// the room's translation, screen offset, projection plane and Z weights.
    /// With `reverse` the stream is written against the end of `out`
    /// instead of from its start (see `GridFrame::packet_words`).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_room(
        &mut self,
        room: &RoomView<'_>,
        eye: &RoomCamera<'_>,
        materials: &[GridMaterial],
        out: &mut [u32],
        reverse: bool,
    ) -> GridFrame {
        self.draw_room_with_marks(room, eye, materials, out, reverse, &mut |_, _| {})
    }

    /// Like [`Self::draw_room`], calling `mark(phase, true)` before and
    /// `mark(phase, false)` after each phase so a caller can time them.
    pub fn draw_room_with_marks(
        &mut self,
        room: &RoomView<'_>,
        eye: &RoomCamera<'_>,
        materials: &[GridMaterial],
        out: &mut [u32],
        reverse: bool,
        mark: &mut dyn FnMut(GridPhase, bool),
    ) -> GridFrame {
        self.draw_room_through(room, eye, &[], materials, out, reverse, mark)
    }

    /// Limit selection to the projected openings of a sealed interior.
    /// Pass an empty slice for outdoor rooms or unsealed edges.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_room_through(
        &mut self,
        room: &RoomView<'_>,
        eye: &RoomCamera<'_>,
        portals: &[crate::Portal],
        materials: &[GridMaterial],
        out: &mut [u32],
        reverse: bool,
        mark: &mut dyn FnMut(GridPhase, bool),
    ) -> GridFrame {
        self.draw_room_through_cached(room, eye, portals, materials, out, reverse, mark, None)
    }
    /// Pass a cache belonging to this resident set, its current epoch and
    /// the room index. Discard the cache when loading another level.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_room_through_cached(
        &mut self,
        room: &RoomView<'_>,
        eye: &RoomCamera<'_>,
        portals: &[crate::Portal],
        materials: &[GridMaterial],
        out: &mut [u32],
        reverse: bool,
        mark: &mut dyn FnMut(GridPhase, bool),
        cache: Option<(&mut WallCache, u32, usize)>,
    ) -> GridFrame {
        let mut frame = GridFrame::default();
        if !self.fits(room) {
            frame.rooms_refused = 1;
            return frame;
        }
        self.frame = self.frame.wrapping_add(1);
        if self.frame == 0 {
            self.block_stamp.fill(0);
            self.sky_stamp.fill(0);
            self.frame = 1;
        }
        #[cfg(target_arch = "mips")]
        load_gte_clip_planes(&eye.frustum.planes);

        let doorway = doorway::Doorway::new(
            eye.camera,
            i32::from(room.col.header.depth) * eye.sector,
            portals,
        );
        mark(GridPhase::Cells, true);
        let mut hidden = [0u32; 32];
        let depth = usize::from(room.col.header.depth);
        if !portals.is_empty()
            && portals.iter().all(|p| {
                p.v.iter().all(|v| v[2] == p.v[0][2])
                    && (p.v[0][2] == 0 || i32::from(p.v[0][2]) == depth as i32 * eye.sector)
            })
        {
            doorway::wall_shadows_cached(
                &mut hidden,
                eye.camera,
                eye.sector,
                usize::from(room.col.header.width),
                depth,
                room.col.index,
                cache,
            );
        }
        // SAFETY: see `PhaseStack`.
        unsafe {
            PhaseStack::run(|| {
                self.select_cells(
                    room,
                    eye.frustum,
                    eye.sector,
                    eye.camera,
                    doorway,
                    &hidden,
                    &mut frame,
                )
            })
        };
        mark(GridPhase::Cells, false);
        mark(GridPhase::Quads, true);
        // SAFETY: see `PhaseStack`.
        unsafe {
            PhaseStack::run(|| {
                self.select_quads(
                    room,
                    eye.frustum,
                    eye.sector,
                    eye.camera,
                    eye.switches,
                    &mut frame,
                )
            })
        };
        mark(GridPhase::Quads, false);
        let near_sz = (eye.focal_length / 2 + 2).clamp(1, i32::from(u16::MAX)) as u16;
        mark(GridPhase::Project, true);
        // SAFETY: see `PhaseStack`.
        unsafe { PhaseStack::run(|| self.project_corners(room, eye.screen, near_sz, &mut frame)) };
        mark(GridPhase::Project, false);
        mark(GridPhase::Emit, true);
        // The emit phase puts its straight-line loop on the stack itself.
        self.emit(room, eye, materials, out, &mut frame, reverse);
        mark(GridPhase::Emit, false);
        frame
    }
}
