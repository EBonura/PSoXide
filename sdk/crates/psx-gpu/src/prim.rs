//! Primitive packet types for DMA-based GPU submission.
//!
//! Each struct is `#[repr(C)]` with the tag word first -- that's the
//! shape the DMA linked-list walker expects. The field names match
//! the on-wire GP0 word order so a reader can cross-reference
//! PSX-SPX without redundant decoding.
//!
//! Builders (`new` constructors) zero the tag; [`crate::frame::OtFrame::add`]
//! fills it in during insertion with `(words_after_tag << 24) | next`.

use crate::material::{
    BlendMode, TextureMaterial, TexturedGouraudPacketMaterial, TexturedPacketMaterial,
};
use psx_hw::gpu::packet::{self, SEMI_TRANSPARENT};
use psx_hw::gpu::{gp0, pack_color, pack_texcoord, pack_vertex, pack_xy};

pub mod window;
pub use window::{
    TextureWindowPacket, WindowScopedQuadTextured, WindowScopedQuadTexturedGouraud,
    WindowScopedTriTextured, WindowScopedTriTexturedGouraud,
};

/// Flat-shaded triangle. 5 words (tag + 4 data).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
pub struct TriFlat {
    /// DMA / OT linkage word. Written by the OT at insert time.
    pub tag: u32,
    /// `0x20000000 | rgb24` header.
    pub color_cmd: u32,
    /// Vertex 0 packed via [`pack_vertex`].
    pub v0: u32,
    /// Vertex 1.
    pub v1: u32,
    /// Vertex 2.
    pub v2: u32,
}

impl TriFlat {
    /// Data-word count after the tag. Passed to `ot::add`.
    pub const WORDS: u8 = 4;

    /// Build a flat triangle ready for OT insertion.
    pub const fn new(verts: [(i16, i16); 3], r: u8, g: u8, b: u8) -> Self {
        Self {
            tag: 0,
            color_cmd: gp0::polygon_opcode(false, false, false, false, false) | pack_color(r, g, b),
            v0: pack_vertex(verts[0].0, verts[0].1),
            v1: pack_vertex(verts[1].0, verts[1].1),
            v2: pack_vertex(verts[2].0, verts[2].1),
        }
    }

    /// The same triangle drawn with the semi-transparency equation set by the
    /// last GP0(E1h) ([`crate::Gpu::set_draw_mode`]).
    pub const fn translucent(mut self) -> Self {
        self.color_cmd |= SEMI_TRANSPARENT;
        self
    }
}

/// Gouraud-shaded triangle. 7 words (tag + 6 data).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
pub struct TriGouraud {
    /// OT linkage.
    pub tag: u32,
    /// Vertex 0: `opcode | color0`.
    pub color0_cmd: u32,
    /// Vertex 0 position.
    pub v0: u32,
    /// Vertex 1 color.
    pub color1: u32,
    /// Vertex 1 position.
    pub v1: u32,
    /// Vertex 2 color.
    pub color2: u32,
    /// Vertex 2 position.
    pub v2: u32,
}

impl TriGouraud {
    /// Data-word count after the tag.
    pub const WORDS: u8 = 6;

    /// Build a Gouraud-shaded triangle.
    pub const fn new(verts: [(i16, i16); 3], colors: [(u8, u8, u8); 3]) -> Self {
        let (r0, g0, b0) = colors[0];
        let (r1, g1, b1) = colors[1];
        let (r2, g2, b2) = colors[2];
        Self {
            tag: 0,
            color0_cmd: gp0::polygon_opcode(true, false, false, false, false)
                | pack_color(r0, g0, b0),
            v0: pack_vertex(verts[0].0, verts[0].1),
            color1: pack_color(r1, g1, b1),
            v1: pack_vertex(verts[1].0, verts[1].1),
            color2: pack_color(r2, g2, b2),
            v2: pack_vertex(verts[2].0, verts[2].1),
        }
    }

    /// The same triangle drawn with the semi-transparency equation set by the
    /// last GP0(E1h) ([`crate::Gpu::set_draw_mode`]).
    pub const fn translucent(mut self) -> Self {
        self.color0_cmd |= SEMI_TRANSPARENT;
        self
    }
}

/// Flat-shaded quad. 6 words (tag + 5 data).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
pub struct QuadFlat {
    /// OT linkage.
    pub tag: u32,
    /// `opcode | color`.
    pub color_cmd: u32,
    /// Vertex 0.
    pub v0: u32,
    /// Vertex 1.
    pub v1: u32,
    /// Vertex 2.
    pub v2: u32,
    /// Vertex 3.
    pub v3: u32,
}

impl QuadFlat {
    /// Data-word count.
    pub const WORDS: u8 = 5;

    /// Build a flat quad.
    pub const fn new(verts: [(i16, i16); 4], r: u8, g: u8, b: u8) -> Self {
        Self {
            tag: 0,
            color_cmd: gp0::polygon_opcode(false, true, false, false, false) | pack_color(r, g, b),
            v0: pack_vertex(verts[0].0, verts[0].1),
            v1: pack_vertex(verts[1].0, verts[1].1),
            v2: pack_vertex(verts[2].0, verts[2].1),
            v3: pack_vertex(verts[3].0, verts[3].1),
        }
    }

    /// The same quad drawn with the semi-transparency equation set by the
    /// last GP0(E1h) ([`crate::Gpu::set_draw_mode`]).
    pub const fn translucent(mut self) -> Self {
        self.color_cmd |= SEMI_TRANSPARENT;
        self
    }

    /// An axis-aligned rectangle: `size` pixels from `origin`, in `color`.
    ///
    /// Unlike [`FillRect`] it goes through the rasteriser, so it clips to
    /// the draw area and follows the draw offset: the right shape for UI
    /// panels and HUD backgrounds.
    pub const fn rect(origin: (i16, i16), size: (u16, u16), color: (u8, u8, u8)) -> Self {
        let (x0, y0) = origin;
        let x1 = x0.wrapping_add(size.0 as i16);
        let y1 = y0.wrapping_add(size.1 as i16);
        Self::new(
            [(x0, y0), (x1, y0), (x0, y1), (x1, y1)],
            color.0,
            color.1,
            color.2,
        )
    }
}

/// Untextured variable-size rectangle. 4 words (tag + 3 data).
/// Ignores draw-area clip on some GPU revisions; prefer `QuadFlat`
/// when you need clipping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
pub struct RectFlat {
    /// OT linkage.
    pub tag: u32,
    /// `0x60000000 | color` (monochrome rect opcode).
    pub color_cmd: u32,
    /// Top-left `xy`.
    pub xy: u32,
    /// Size `wh`.
    pub wh: u32,
}

impl RectFlat {
    /// Data-word count.
    pub const WORDS: u8 = 3;

    /// Build a rect.
    pub const fn new(x: i16, y: i16, w: u16, h: u16, r: u8, g: u8, b: u8) -> Self {
        Self {
            tag: 0,
            color_cmd: packet::FLAT_RECT | pack_color(r, g, b),
            xy: pack_vertex(x, y),
            wh: pack_xy(w, h),
        }
    }

    /// The same rectangle drawn with the semi-transparency equation set by
    /// the last GP0(E1h) ([`crate::Gpu::set_draw_mode`]): GP0 62h.
    #[must_use]
    pub const fn translucent(mut self) -> Self {
        self.color_cmd |= SEMI_TRANSPARENT;
        self
    }
}

/// VRAM fill (GP0 02h). 4 words (tag + 3 data).
///
/// Writes VRAM directly: it ignores the draw area, the draw offset and the
/// mask bits, and the GPU rounds the X range to 16-pixel steps (psx-spx,
/// GP0(02h)). Use it to clear a buffer; use [`QuadFlat::rect`] for a
/// panel that should clip and follow the draw offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
pub struct FillRect {
    /// OT linkage.
    pub tag: u32,
    /// `0x02000000 | color`.
    pub color_command: u32,
    /// Top-left corner in VRAM.
    pub origin: u32,
    /// Width and height.
    pub size: u32,
}

impl FillRect {
    /// Data-word count.
    pub const WORDS: u8 = 3;

    /// Fill `size` pixels of VRAM at `origin` with `color`.
    pub const fn new(origin: (u16, u16), size: (u16, u16), color: (u8, u8, u8)) -> Self {
        Self {
            tag: 0,
            color_command: gp0::fill_rect(color.0, color.1, color.2),
            origin: pack_xy(origin.0, origin.1),
            size: pack_xy(size.0, size.1),
        }
    }
}

/// Gouraud-shaded quad. 9 words (tag + 8 data).
///
/// Same vertex order as [`QuadFlat`] (V0=TL, V1=TR, V2=BL, V3=BR
/// by convention, though the GPU actually draws (V0,V1,V2) then
/// (V1,V2,V3)). Each vertex carries its own RGB; the GPU
/// gouraud-interpolates across the primitive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
pub struct QuadGouraud {
    /// OT linkage.
    pub tag: u32,
    /// Vertex 0 colour + polygon opcode.
    pub color0_cmd: u32,
    /// Vertex 0 position.
    pub v0: u32,
    /// Vertex 1 colour.
    pub color1: u32,
    /// Vertex 1 position.
    pub v1: u32,
    /// Vertex 2 colour.
    pub color2: u32,
    /// Vertex 2 position.
    pub v2: u32,
    /// Vertex 3 colour.
    pub color3: u32,
    /// Vertex 3 position.
    pub v3: u32,
}

impl QuadGouraud {
    /// Data-word count after the tag.
    pub const WORDS: u8 = 8;

    /// Build a Gouraud quad. `colors[i]` corresponds to `verts[i]`.
    pub const fn new(verts: [(i16, i16); 4], colors: [(u8, u8, u8); 4]) -> Self {
        let (r0, g0, b0) = colors[0];
        let (r1, g1, b1) = colors[1];
        let (r2, g2, b2) = colors[2];
        let (r3, g3, b3) = colors[3];
        Self {
            tag: 0,
            color0_cmd: gp0::polygon_opcode(true, true, false, false, false)
                | pack_color(r0, g0, b0),
            v0: pack_vertex(verts[0].0, verts[0].1),
            color1: pack_color(r1, g1, b1),
            v1: pack_vertex(verts[1].0, verts[1].1),
            color2: pack_color(r2, g2, b2),
            v2: pack_vertex(verts[2].0, verts[2].1),
            color3: pack_color(r3, g3, b3),
            v3: pack_vertex(verts[3].0, verts[3].1),
        }
    }

    /// The same quad drawn with the semi-transparency equation set by the
    /// last GP0(E1h) ([`crate::Gpu::set_draw_mode`]).
    pub const fn translucent(mut self) -> Self {
        self.color0_cmd |= SEMI_TRANSPARENT;
        self
    }
}

/// Semi-transparent Gouraud quad with its GP0(E1) blend state embedded in
/// the same DMA packet.
///
/// Untextured translucent polygons do not carry blend bits of their own: they
/// read them from the current draw mode. Keeping the state word and polygon in
/// one OT packet makes the result independent of whichever textured surface
/// happened to draw immediately before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
pub struct QuadGouraudBlended {
    /// OT linkage.
    pub tag: u32,
    /// GP0(E1) draw mode selecting the native semi-transparency equation.
    pub draw_mode: u32,
    /// Vertex 0 colour + semi-transparent Gouraud-quad opcode.
    pub color0_cmd: u32,
    /// Vertex 0 position.
    pub v0: u32,
    /// Vertex 1 colour.
    pub color1: u32,
    /// Vertex 1 position.
    pub v1: u32,
    /// Vertex 2 colour.
    pub color2: u32,
    /// Vertex 2 position.
    pub v2: u32,
    /// Vertex 3 colour.
    pub color3: u32,
    /// Vertex 3 position.
    pub v3: u32,
}

impl QuadGouraudBlended {
    /// Data-word count after the tag.
    pub const WORDS: u8 = 9;

    /// Build a native semi-transparent Gouraud ribbon segment.
    pub const fn new(
        verts: [(i16, i16); 4],
        colors: [(u8, u8, u8); 4],
        blend_mode: BlendMode,
    ) -> Self {
        let (r0, g0, b0) = colors[0];
        let (r1, g1, b1) = colors[1];
        let (r2, g2, b2) = colors[2];
        let (r3, g3, b3) = colors[3];
        Self {
            tag: 0,
            draw_mode: TextureMaterial::blended(0, 0, (0, 0, 0), blend_mode).draw_mode_word(),
            color0_cmd: gp0::polygon_opcode(true, true, false, true, false)
                | pack_color(r0, g0, b0),
            v0: pack_vertex(verts[0].0, verts[0].1),
            color1: pack_color(r1, g1, b1),
            v1: pack_vertex(verts[1].0, verts[1].1),
            color2: pack_color(r2, g2, b2),
            v2: pack_vertex(verts[2].0, verts[2].1),
            color3: pack_color(r3, g3, b3),
            v3: pack_vertex(verts[3].0, verts[3].1),
        }
    }
}

/// Semi-transparent flat triangle with its GP0(E1) blend state embedded in
/// the same DMA packet; see [`QuadGouraudBlended`] for why the state travels
/// with the polygon. 6 words (tag + 5 data), GP0 22h.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
#[non_exhaustive]
pub struct TriFlatBlended {
    /// OT linkage.
    pub tag: u32,
    /// GP0(E1) draw mode selecting the native semi-transparency equation.
    pub draw_mode: u32,
    /// `0x22000000 | rgb24`.
    pub color_cmd: u32,
    /// Vertex 0.
    pub v0: u32,
    /// Vertex 1.
    pub v1: u32,
    /// Vertex 2.
    pub v2: u32,
}

impl TriFlatBlended {
    /// Data-word count after the tag.
    pub const WORDS: u8 = 5;

    /// Build a blended flat triangle.
    #[must_use]
    pub const fn new(verts: [(i16, i16); 3], color: (u8, u8, u8), blend_mode: BlendMode) -> Self {
        Self {
            tag: 0,
            draw_mode: TextureMaterial::blended(0, 0, (0, 0, 0), blend_mode).draw_mode_word(),
            color_cmd: gp0::polygon_opcode(false, false, false, true, false)
                | pack_color(color.0, color.1, color.2),
            v0: pack_vertex(verts[0].0, verts[0].1),
            v1: pack_vertex(verts[1].0, verts[1].1),
            v2: pack_vertex(verts[2].0, verts[2].1),
        }
    }
}

/// Semi-transparent flat quad with its GP0(E1) blend state embedded in the
/// same DMA packet. 7 words (tag + 6 data), GP0 2Ah.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
#[non_exhaustive]
pub struct QuadFlatBlended {
    /// OT linkage.
    pub tag: u32,
    /// GP0(E1) draw mode selecting the native semi-transparency equation.
    pub draw_mode: u32,
    /// `0x2A000000 | rgb24`.
    pub color_cmd: u32,
    /// Vertex 0.
    pub v0: u32,
    /// Vertex 1.
    pub v1: u32,
    /// Vertex 2.
    pub v2: u32,
    /// Vertex 3.
    pub v3: u32,
}

impl QuadFlatBlended {
    /// Data-word count after the tag.
    pub const WORDS: u8 = 6;

    /// Build a blended flat quad.
    #[must_use]
    pub const fn new(verts: [(i16, i16); 4], color: (u8, u8, u8), blend_mode: BlendMode) -> Self {
        Self {
            tag: 0,
            draw_mode: TextureMaterial::blended(0, 0, (0, 0, 0), blend_mode).draw_mode_word(),
            color_cmd: gp0::polygon_opcode(false, true, false, true, false)
                | pack_color(color.0, color.1, color.2),
            v0: pack_vertex(verts[0].0, verts[0].1),
            v1: pack_vertex(verts[1].0, verts[1].1),
            v2: pack_vertex(verts[2].0, verts[2].1),
            v3: pack_vertex(verts[3].0, verts[3].1),
        }
    }
}

/// Semi-transparent Gouraud triangle with its GP0(E1) blend state embedded in
/// the same DMA packet. 8 words (tag + 7 data), GP0 32h.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
#[non_exhaustive]
pub struct TriGouraudBlended {
    /// OT linkage.
    pub tag: u32,
    /// GP0(E1) draw mode selecting the native semi-transparency equation.
    pub draw_mode: u32,
    /// Vertex 0 colour + semi-transparent Gouraud-triangle opcode.
    pub color0_cmd: u32,
    /// Vertex 0 position.
    pub v0: u32,
    /// Vertex 1 colour.
    pub color1: u32,
    /// Vertex 1 position.
    pub v1: u32,
    /// Vertex 2 colour.
    pub color2: u32,
    /// Vertex 2 position.
    pub v2: u32,
}

impl TriGouraudBlended {
    /// Data-word count after the tag.
    pub const WORDS: u8 = 7;

    /// Build a blended Gouraud triangle.
    #[must_use]
    pub const fn new(
        verts: [(i16, i16); 3],
        colors: [(u8, u8, u8); 3],
        blend_mode: BlendMode,
    ) -> Self {
        let (r0, g0, b0) = colors[0];
        let (r1, g1, b1) = colors[1];
        let (r2, g2, b2) = colors[2];
        Self {
            tag: 0,
            draw_mode: TextureMaterial::blended(0, 0, (0, 0, 0), blend_mode).draw_mode_word(),
            color0_cmd: gp0::polygon_opcode(true, false, false, true, false)
                | pack_color(r0, g0, b0),
            v0: pack_vertex(verts[0].0, verts[0].1),
            color1: pack_color(r1, g1, b1),
            v1: pack_vertex(verts[1].0, verts[1].1),
            color2: pack_color(r2, g2, b2),
            v2: pack_vertex(verts[2].0, verts[2].1),
        }
    }
}

/// Draw area (GP0 E3h and E4h) as an ordering-table packet: a scissor set
/// from inside its own table, so the GPU switches between views in command
/// order while the CPU builds the next. 3 words (tag + 2 data).
///
/// Build with [`DrawArea::new`] when the rectangle is known, or start from
/// [`DrawArea::EMPTY`] in a `static` and [`set`](Self::set) it when the table
/// is kicked and the buffer it lands in is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
#[non_exhaustive]
pub struct DrawArea {
    /// OT linkage.
    pub tag: u32,
    /// GP0(E3h): top-left corner, inclusive.
    pub top_left: u32,
    /// GP0(E4h): bottom-right corner, inclusive.
    pub bottom_right: u32,
}

impl DrawArea {
    /// Data-word count after the tag.
    pub const WORDS: u8 = 2;

    /// Both corners at (0, 0): a valid packet that scissors to one pixel.
    pub const EMPTY: Self = Self::new((0, 0), (0, 0));

    /// Scissor to the inclusive rectangle `top_left`..=`bottom_right`, in
    /// VRAM coordinates (X up to 1023, Y up to 511).
    #[must_use]
    pub const fn new(top_left: (u32, u32), bottom_right: (u32, u32)) -> Self {
        Self {
            tag: 0,
            top_left: gp0::draw_area_top_left(top_left.0, top_left.1),
            bottom_right: gp0::draw_area_bottom_right(bottom_right.0, bottom_right.1),
        }
    }

    /// [`new`](Self::new) for corners already known to be inside VRAM: no masks, so runtime
    /// corners cost what the literal words do ([`gp0::draw_area_top_left_in_range`]).
    #[must_use]
    pub const fn new_in_range(top_left: (u32, u32), bottom_right: (u32, u32)) -> Self {
        Self {
            tag: 0,
            top_left: gp0::draw_area_top_left_in_range(top_left.0, top_left.1),
            bottom_right: gp0::draw_area_bottom_right_in_range(bottom_right.0, bottom_right.1),
        }
    }

    /// [`set`](Self::set) for corners already known to be inside VRAM.
    pub const fn set_in_range(&mut self, top_left: (u32, u32), bottom_right: (u32, u32)) {
        self.top_left = gp0::draw_area_top_left_in_range(top_left.0, top_left.1);
        self.bottom_right = gp0::draw_area_bottom_right_in_range(bottom_right.0, bottom_right.1);
    }

    /// Re-aim the packet; the OT linkage is left as it is.
    pub const fn set(&mut self, top_left: (u32, u32), bottom_right: (u32, u32)) {
        self.top_left = gp0::draw_area_top_left(top_left.0, top_left.1);
        self.bottom_right = gp0::draw_area_bottom_right(bottom_right.0, bottom_right.1);
    }
}

/// One sixteen-entry CLUT row uploaded from inside the ordering table:
/// GP0(A0h) with its sixteen 15-bit colours inline, then GP0(01h) so no
/// cached copy of the old row outlives it. 12 words (tag + 11 data), which
/// is inside the 16 words a node may hold on silicon.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
#[non_exhaustive]
pub struct ClutLoad16 {
    /// OT linkage.
    pub tag: u32,
    /// `GP0(A0h)`: CPU to VRAM transfer.
    pub cmd: u32,
    /// Destination `x` and `y` in VRAM.
    pub xy: u32,
    /// Size: 16 wide, 1 high.
    pub wh: u32,
    /// The sixteen colours, two per word, entry 0 in the low half.
    pub data: [u32; 8],
    /// `GP0(01h)`: clear the texture cache.
    pub flush: u32,
}

impl ClutLoad16 {
    /// Data-word count after the tag.
    pub const WORDS: u8 = 12;

    /// A row at VRAM `(x, y)` with every colour zero.
    #[must_use]
    pub const fn empty(x: u16, y: u16) -> Self {
        Self {
            tag: 0,
            cmd: gp0::COPY_CPU_TO_VRAM,
            xy: pack_xy(x, y),
            wh: pack_xy(16, 1),
            data: [0; 8],
            flush: gp0::CLEAR_CACHE,
        }
    }

    /// A row at VRAM `(x, y)` holding `colors`.
    #[must_use]
    pub const fn new(x: u16, y: u16, colors: [u16; 16]) -> Self {
        let mut row = Self::empty(x, y);
        row.set_colors(colors);
        row
    }

    /// Replace the sixteen colours.
    pub const fn set_colors(&mut self, colors: [u16; 16]) {
        let mut i = 0;
        while i < 8 {
            self.data[i] = colors[2 * i] as u32 | (colors[2 * i + 1] as u32) << 16;
            i += 1;
        }
    }
}

/// Monochrome single line. 4 words (tag + 3 data). GP0 0x40 -- the
/// real diagonal-capable line rasteriser (unlike `RectFlat`, which
/// the GPU snaps to 16-pixel X boundaries in its GP0 0x02 fill).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
pub struct LineMono {
    /// OT linkage.
    pub tag: u32,
    /// `0x40000000 | color` header.
    pub color_cmd: u32,
    /// First endpoint.
    pub v0: u32,
    /// Second endpoint.
    pub v1: u32,
}

impl LineMono {
    /// Data-word count.
    pub const WORDS: u8 = 3;

    /// Build a mono line.
    pub const fn new(x0: i16, y0: i16, x1: i16, y1: i16, r: u8, g: u8, b: u8) -> Self {
        Self {
            tag: 0,
            color_cmd: packet::FLAT_LINE | pack_color(r, g, b),
            v0: pack_vertex(x0, y0),
            v1: pack_vertex(x1, y1),
        }
    }

    /// The same line drawn with the semi-transparency equation set by the
    /// last GP0(E1h) ([`crate::Gpu::set_draw_mode`]).
    pub const fn translucent(mut self) -> Self {
        self.color_cmd |= SEMI_TRANSPARENT;
        self
    }
}

/// Gouraud-shaded single line (GP0 50h). 5 words (tag + 4 data).
///
/// The GPU interpolates the colour from one endpoint to the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
pub struct LineGouraud {
    /// OT linkage.
    pub tag: u32,
    /// `0x50000000 | start color`.
    pub color0_command: u32,
    /// Start point.
    pub v0: u32,
    /// End color.
    pub color1: u32,
    /// End point.
    pub v1: u32,
}

impl LineGouraud {
    /// Data-word count.
    pub const WORDS: u8 = 4;

    /// A line from `from` to `to`, shaded from `from_color` to `to_color`.
    pub const fn new(
        from: (i16, i16),
        from_color: (u8, u8, u8),
        to: (i16, i16),
        to_color: (u8, u8, u8),
    ) -> Self {
        Self {
            tag: 0,
            color0_command: packet::SHADED_LINE
                | pack_color(from_color.0, from_color.1, from_color.2),
            v0: pack_vertex(from.0, from.1),
            color1: pack_color(to_color.0, to_color.1, to_color.2),
            v1: pack_vertex(to.0, to.1),
        }
    }

    /// The same line drawn with the semi-transparency equation set by the
    /// last GP0(E1h) ([`crate::Gpu::set_draw_mode`]).
    pub const fn translucent(mut self) -> Self {
        self.color0_command |= SEMI_TRANSPARENT;
        self
    }
}

/// Textured triangle with a single flat tint. 9 words (tag + 8 data).
///
/// The first data word is GP0(E2) texture-window state, followed by
/// vertex + UV pairs; CLUT rides in vertex 0's UV high word, tpage in
/// vertex 1's UV high word (PSX-SPX convention for GP0 0x24). Emitting
/// E2 per triangle keeps windowed world materials from leaking state to
/// model triangles when the ordering table interleaves both.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
pub struct TriTextured {
    /// OT linkage.
    pub tag: u32,
    /// GP0(E2) texture-window command.
    pub tex_window: u32,
    /// `0x24000000 | tint` header.
    pub color_cmd: u32,
    /// Vertex 0 position.
    pub v0: u32,
    /// `(u0, v0, clut)` packed.
    pub uv0_clut: u32,
    /// Vertex 1 position.
    pub v1: u32,
    /// `(u1, v1, tpage)` packed.
    pub uv1_tpage: u32,
    /// Vertex 2 position.
    pub v2: u32,
    /// `(u2, v2, 0)` packed.
    pub uv2: u32,
}

impl TriTextured {
    /// Data-word count.
    pub const WORDS: u8 = 8;

    /// Build a textured triangle. `tint = (128, 128, 128)` leaves
    /// texels unmodulated.
    pub const fn new(
        verts: [(i16, i16); 3],
        uvs: [(u8, u8); 3],
        clut: u16,
        tpage: u16,
        tint: (u8, u8, u8),
    ) -> Self {
        Self::with_material(verts, uvs, TextureMaterial::opaque(clut, tpage, tint))
    }

    /// Build a textured triangle using a [`TextureMaterial`].
    pub const fn with_material(
        verts: [(i16, i16); 3],
        uvs: [(u8, u8); 3],
        material: TextureMaterial,
    ) -> Self {
        let (u0, v0) = uvs[0];
        let (u1, v1) = uvs[1];
        let (u2, v2) = uvs[2];
        let clut = material.clut_word();
        let tpage = material.texture_page_word();
        Self {
            tag: 0,
            tex_window: material.texture_window_word(),
            color_cmd: material.flat_textured_polygon_header(false),
            v0: pack_vertex(verts[0].0, verts[0].1),
            uv0_clut: pack_texcoord(u0, v0, clut),
            v1: pack_vertex(verts[1].0, verts[1].1),
            uv1_tpage: pack_texcoord(u1, v1, tpage),
            v2: pack_vertex(verts[2].0, verts[2].1),
            uv2: pack_texcoord(u2, v2, 0),
        }
    }

    /// Build a textured triangle from UV words that already contain
    /// the low `(u, v)` bytes in packet layout. The material still
    /// supplies CLUT, tpage, tint, blend, and texture-window state.
    pub const fn with_material_packed_uv_words(
        verts: [(i16, i16); 3],
        uv_words: [u16; 3],
        material: TextureMaterial,
    ) -> Self {
        let clut = material.clut_word();
        let tpage = material.texture_page_word();
        Self {
            tag: 0,
            tex_window: material.texture_window_word(),
            color_cmd: material.flat_textured_polygon_header(false),
            v0: pack_vertex(verts[0].0, verts[0].1),
            uv0_clut: (uv_words[0] as u32) | ((clut as u32) << 16),
            v1: pack_vertex(verts[1].0, verts[1].1),
            uv1_tpage: (uv_words[1] as u32) | ((tpage as u32) << 16),
            v2: pack_vertex(verts[2].0, verts[2].1),
            uv2: uv_words[2] as u32,
        }
    }

    /// Build a textured triangle from UV words and prepacked material words.
    pub const fn with_packet_material_packed_uv_words(
        verts: [(i16, i16); 3],
        uv_words: [u16; 3],
        material: TexturedPacketMaterial,
    ) -> Self {
        Self {
            tag: 0,
            tex_window: material.tex_window_word,
            color_cmd: material.color_command_word,
            v0: pack_vertex(verts[0].0, verts[0].1),
            uv0_clut: (uv_words[0] as u32) | material.clut_high_word,
            v1: pack_vertex(verts[1].0, verts[1].1),
            uv1_tpage: (uv_words[1] as u32) | material.tpage_high_word,
            v2: pack_vertex(verts[2].0, verts[2].1),
            uv2: uv_words[2] as u32,
        }
    }
}

/// Classic flat-tinted textured triangle without an inline GP0(E2)
/// texture-window command. Renderers that keep one texture-window state for
/// the whole pass can use this compact GP0(24h) packet. 8 words (tag + 7
/// data).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
pub struct ClassicTriTextured {
    /// Staged OT tag or final DMA linkage.
    pub tag: u32,
    /// GP0(24h) plus the flat tint.
    pub color_cmd: u32,
    /// Vertex-zero screen coordinate.
    pub v0: u32,
    /// Vertex-zero UV and CLUT.
    pub uv0_clut: u32,
    /// Vertex-one screen coordinate.
    pub v1: u32,
    /// Vertex-one UV and tpage.
    pub uv1_tpage: u32,
    /// Vertex-two screen coordinate.
    pub v2: u32,
    /// Vertex-two UV.
    pub uv2: u32,
}

impl ClassicTriTextured {
    /// Data-word count after the tag.
    pub const WORDS: u8 = 7;

    /// Build a compact packet whose tag temporarily carries `ot_slot` for a
    /// later tagged-stream OT linking pass.
    pub const fn with_staged_slot(
        verts: [(i16, i16); 3],
        uv_words: [u16; 3],
        tint: u32,
        clut: u16,
        tpage: u16,
        ot_slot: u16,
    ) -> Self {
        Self {
            tag: ((Self::WORDS as u32) << 24) | ot_slot as u32,
            color_cmd: packet::FLAT_TEXTURED_TRIANGLE | (tint & 0x00ff_ffff),
            v0: pack_vertex(verts[0].0, verts[0].1),
            uv0_clut: uv_words[0] as u32 | ((clut as u32) << 16),
            v1: pack_vertex(verts[1].0, verts[1].1),
            uv1_tpage: uv_words[1] as u32 | ((tpage as u32) << 16),
            v2: pack_vertex(verts[2].0, verts[2].1),
            uv2: uv_words[2] as u32,
        }
    }
}

/// Textured **Gouraud-shaded** triangle. 11 words (tag + 10 data).
///
/// Per-vertex tint: the GPU multiplies each texel by the
/// interpolated vertex colour, so GTE-lit-and-fogged per-vertex
/// colours drive the final shade smoothly across the triangle.
/// The first data word is GP0(E2) texture-window state, matching
/// [`TriTextured`] so windowed/tiled world materials do not leak
/// state across ordering-table interleaving. CLUT rides in v0's
/// UV high word, tpage in v1's UV high word (PSX-SPX convention
/// for GP0 0x34).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
pub struct TriTexturedGouraud {
    /// OT linkage.
    pub tag: u32,
    /// GP0(E2) texture-window command.
    pub tex_window: u32,
    /// `0x34000000 | color0` header -- v0's RGB is packed into the
    /// same word as the polygon opcode.
    pub color0_cmd: u32,
    /// Vertex 0 position.
    pub v0: u32,
    /// `(u0, v0, clut)` packed.
    pub uv0_clut: u32,
    /// Vertex 1 colour (RGB in low 24 bits; top byte ignored).
    pub color1: u32,
    /// Vertex 1 position.
    pub v1: u32,
    /// `(u1, v1, tpage)` packed.
    pub uv1_tpage: u32,
    /// Vertex 2 colour.
    pub color2: u32,
    /// Vertex 2 position.
    pub v2: u32,
    /// `(u2, v2, 0)` packed.
    pub uv2: u32,
}

impl TriTexturedGouraud {
    /// Data-word count.
    pub const WORDS: u8 = 10;

    /// Build a textured Gouraud triangle. Each vertex carries its
    /// own RGB (the NCDT-lit-and-fogged colour in the typical
    /// commercial-game path) which modulates the sampled texel.
    pub const fn new(
        verts: [(i16, i16); 3],
        uvs: [(u8, u8); 3],
        colors: [(u8, u8, u8); 3],
        clut: u16,
        tpage: u16,
    ) -> Self {
        Self::with_material(verts, uvs, colors, TextureMaterial::new(clut, tpage))
    }

    /// Build a textured Gouraud triangle using a [`TextureMaterial`].
    pub const fn with_material(
        verts: [(i16, i16); 3],
        uvs: [(u8, u8); 3],
        colors: [(u8, u8, u8); 3],
        material: TextureMaterial,
    ) -> Self {
        let (r0, g0, b0) = colors[0];
        let (r1, g1, b1) = colors[1];
        let (r2, g2, b2) = colors[2];
        let (u0, v0) = uvs[0];
        let (u1, v1) = uvs[1];
        let (u2, v2) = uvs[2];
        let clut = material.clut_word();
        let tpage = material.texture_page_word();
        Self {
            tag: 0,
            tex_window: material.texture_window_word(),
            color0_cmd: material.textured_polygon_command(true, false) | pack_color(r0, g0, b0),
            v0: pack_vertex(verts[0].0, verts[0].1),
            uv0_clut: pack_texcoord(u0, v0, clut),
            color1: pack_color(r1, g1, b1),
            v1: pack_vertex(verts[1].0, verts[1].1),
            uv1_tpage: pack_texcoord(u1, v1, tpage),
            color2: pack_color(r2, g2, b2),
            v2: pack_vertex(verts[2].0, verts[2].1),
            uv2: pack_texcoord(u2, v2, 0),
        }
    }

    /// Build a textured Gouraud triangle from UV words that already
    /// contain the low `(u, v)` packet bytes.
    pub const fn with_material_packed_uv_words(
        verts: [(i16, i16); 3],
        uv_words: [u16; 3],
        colors: [(u8, u8, u8); 3],
        material: TextureMaterial,
    ) -> Self {
        let (r0, g0, b0) = colors[0];
        let (r1, g1, b1) = colors[1];
        let (r2, g2, b2) = colors[2];
        let clut = material.clut_word();
        let tpage = material.texture_page_word();
        Self {
            tag: 0,
            tex_window: material.texture_window_word(),
            color0_cmd: material.textured_polygon_command(true, false) | pack_color(r0, g0, b0),
            v0: pack_vertex(verts[0].0, verts[0].1),
            uv0_clut: (uv_words[0] as u32) | ((clut as u32) << 16),
            color1: pack_color(r1, g1, b1),
            v1: pack_vertex(verts[1].0, verts[1].1),
            uv1_tpage: (uv_words[1] as u32) | ((tpage as u32) << 16),
            color2: pack_color(r2, g2, b2),
            v2: pack_vertex(verts[2].0, verts[2].1),
            uv2: uv_words[2] as u32,
        }
    }

    /// Build a textured Gouraud triangle from UV words and material
    /// packet words that were precomputed once for a hot material.
    pub const fn with_packet_material_packed_uv_words(
        verts: [(i16, i16); 3],
        uv_words: [u16; 3],
        colors: [(u8, u8, u8); 3],
        material: TexturedGouraudPacketMaterial,
    ) -> Self {
        let (r0, g0, b0) = colors[0];
        let (r1, g1, b1) = colors[1];
        let (r2, g2, b2) = colors[2];
        Self {
            tag: 0,
            tex_window: material.tex_window_word,
            color0_cmd: material.color0_command_word | pack_color(r0, g0, b0),
            v0: pack_vertex(verts[0].0, verts[0].1),
            uv0_clut: (uv_words[0] as u32) | material.clut_high_word,
            color1: pack_color(r1, g1, b1),
            v1: pack_vertex(verts[1].0, verts[1].1),
            uv1_tpage: (uv_words[1] as u32) | material.tpage_high_word,
            color2: pack_color(r2, g2, b2),
            v2: pack_vertex(verts[2].0, verts[2].1),
            uv2: uv_words[2] as u32,
        }
    }

    /// Build a self-contained texture-window packet whose tag temporarily
    /// carries `ot_slot` for a later tagged-stream OT linking pass.
    ///
    /// This is the windowed counterpart to
    /// [`ClassicTriTexturedGouraud::with_staged_slot_prepacked_colors`].
    /// It is intended for classic affine renderers whose tiled materials can
    /// interleave in the ordering table, so every polygon restores its own
    /// GP0(E2) state instead of relying on a global draw-mode side effect.
    ///
    /// Every color word must have its high byte clear, and `clut_high_word`
    /// and `tpage_high_word` must hold only their high halfwords; debug builds
    /// assert both. A word that breaks this changes what the GPU draws, not
    /// memory, so the constructor is safe.
    pub const fn with_staged_slot_prepacked_colors(
        verts: [(i16, i16); 3],
        uv_words: [u16; 3],
        colors: [u32; 3],
        clut_high_word: u32,
        tpage_high_word: u32,
        texture_window_word: u32,
        ot_slot: u16,
    ) -> Self {
        debug_assert!((colors[0] | colors[1] | colors[2]) >> 24 == 0);
        debug_assert!((clut_high_word | tpage_high_word) & 0xffff == 0);
        Self {
            tag: ((Self::WORDS as u32) << 24) | ot_slot as u32,
            tex_window: texture_window_word,
            color0_cmd: packet::SHADED_TEXTURED_TRIANGLE | colors[0],
            v0: pack_vertex(verts[0].0, verts[0].1),
            uv0_clut: uv_words[0] as u32 | clut_high_word,
            color1: colors[1],
            v1: pack_vertex(verts[1].0, verts[1].1),
            uv1_tpage: uv_words[1] as u32 | tpage_high_word,
            color2: colors[2],
            v2: pack_vertex(verts[2].0, verts[2].1),
            uv2: uv_words[2] as u32,
        }
    }

    /// Zeroed packet for static prebuilt-pool initialisation. Real
    /// content is written before the packet is ever linked into an
    /// ordering table.
    pub const EMPTY: Self = Self {
        tag: 0,
        tex_window: 0,
        color0_cmd: 0,
        v0: 0,
        uv0_clut: 0,
        color1: 0,
        v1: 0,
        uv1_tpage: 0,
        color2: 0,
        v2: 0,
        uv2: 0,
    };

    /// Rewrite the three vertex words of a prebuilt packet, leaving
    /// material, UV, and colour words untouched.
    #[inline(always)]
    pub fn set_positions(&mut self, verts: [(i16, i16); 3]) {
        self.v0 = pack_vertex(verts[0].0, verts[0].1);
        self.v1 = pack_vertex(verts[1].0, verts[1].1);
        self.v2 = pack_vertex(verts[2].0, verts[2].1);
    }

    /// Copy every packet word except the OT tag from a prebuilt
    /// skeleton. The destination can then patch positions and link
    /// into an ordering table without inheriting a stale DMA link.
    #[inline(always)]
    pub fn copy_payload_from(&mut self, source: &Self) {
        self.tex_window = source.tex_window;
        self.color0_cmd = source.color0_cmd;
        self.v0 = source.v0;
        self.uv0_clut = source.uv0_clut;
        self.color1 = source.color1;
        self.v1 = source.v1;
        self.uv1_tpage = source.uv1_tpage;
        self.color2 = source.color2;
        self.v2 = source.v2;
        self.uv2 = source.uv2;
    }

    /// Rewrite the three colour words of a prebuilt packet, preserving
    /// the opcode byte that shares v0's colour word.
    #[inline(always)]
    pub fn set_colors(&mut self, colors: [(u8, u8, u8); 3]) {
        let (r0, g0, b0) = colors[0];
        let (r1, g1, b1) = colors[1];
        let (r2, g2, b2) = colors[2];
        self.color0_cmd = (self.color0_cmd & 0xff00_0000) | pack_color(r0, g0, b0);
        self.color1 = pack_color(r1, g1, b1);
        self.color2 = pack_color(r2, g2, b2);
    }
}

/// Classic textured Gouraud triangle without an inline GP0(E2) texture-window
/// command. This is the compact GP0(34h) packet used by renderers that keep a
/// single texture-window state for the whole pass. 10 words (tag + 9 data).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
pub struct ClassicTriTexturedGouraud {
    /// Staged OT tag or final DMA linkage.
    pub tag: u32,
    /// GP0(34h) plus vertex-zero RGB.
    pub color0_cmd: u32,
    /// Vertex-zero screen coordinate.
    pub v0: u32,
    /// Vertex-zero UV and CLUT.
    pub uv0_clut: u32,
    /// Vertex-one RGB.
    pub color1: u32,
    /// Vertex-one screen coordinate.
    pub v1: u32,
    /// Vertex-one UV and tpage.
    pub uv1_tpage: u32,
    /// Vertex-two RGB.
    pub color2: u32,
    /// Vertex-two screen coordinate.
    pub v2: u32,
    /// Vertex-two UV.
    pub uv2: u32,
}

impl ClassicTriTexturedGouraud {
    /// Data-word count after the tag.
    pub const WORDS: u8 = 9;

    /// Build a compact packet whose tag temporarily carries `ot_slot` for a
    /// later [`crate::ot::OrderingTable::insert_tagged_packet_stream_unchecked`]
    /// pass.
    pub const fn with_staged_slot(
        verts: [(i16, i16); 3],
        uv_words: [u16; 3],
        colors: [u32; 3],
        clut: u16,
        tpage: u16,
        ot_slot: u16,
    ) -> Self {
        Self::with_staged_slot_prepacked_material(
            verts,
            uv_words,
            colors,
            (clut as u32) << 16,
            (tpage as u32) << 16,
            ot_slot,
        )
    }

    /// Build a staged compact packet from CLUT and tpage words that have
    /// already been shifted into their GP0 high-halfword positions.
    pub const fn with_staged_slot_prepacked_material(
        verts: [(i16, i16); 3],
        uv_words: [u16; 3],
        colors: [u32; 3],
        clut_high_word: u32,
        tpage_high_word: u32,
        ot_slot: u16,
    ) -> Self {
        Self {
            tag: ((Self::WORDS as u32) << 24) | ot_slot as u32,
            color0_cmd: packet::SHADED_TEXTURED_TRIANGLE | (colors[0] & 0x00ff_ffff),
            v0: pack_vertex(verts[0].0, verts[0].1),
            uv0_clut: uv_words[0] as u32 | clut_high_word,
            color1: colors[1] & 0x00ff_ffff,
            v1: pack_vertex(verts[1].0, verts[1].1),
            uv1_tpage: uv_words[1] as u32 | tpage_high_word,
            color2: colors[2] & 0x00ff_ffff,
            v2: pack_vertex(verts[2].0, verts[2].1),
            uv2: uv_words[2] as u32,
        }
    }

    /// Build a staged packet without masking the supplied packet RGB words.
    ///
    /// Every color word must have its high byte clear, and `clut_high_word`
    /// and `tpage_high_word` must hold only their high halfwords; debug builds
    /// assert both. A word that breaks this changes what the GPU draws, not
    /// memory, so the constructor is safe.
    pub const fn with_staged_slot_prepacked_colors(
        verts: [(i16, i16); 3],
        uv_words: [u16; 3],
        colors: [u32; 3],
        clut_high_word: u32,
        tpage_high_word: u32,
        ot_slot: u16,
    ) -> Self {
        debug_assert!((colors[0] | colors[1] | colors[2]) >> 24 == 0);
        debug_assert!((clut_high_word | tpage_high_word) & 0xffff == 0);
        Self {
            tag: ((Self::WORDS as u32) << 24) | ot_slot as u32,
            color0_cmd: packet::SHADED_TEXTURED_TRIANGLE | colors[0],
            v0: pack_vertex(verts[0].0, verts[0].1),
            uv0_clut: uv_words[0] as u32 | clut_high_word,
            color1: colors[1],
            v1: pack_vertex(verts[1].0, verts[1].1),
            uv1_tpage: uv_words[1] as u32 | tpage_high_word,
            color2: colors[2],
            v2: pack_vertex(verts[2].0, verts[2].1),
            uv2: uv_words[2] as u32,
        }
    }
}

/// Classic textured Gouraud quad without inline texture-window state. This
/// is the compact GP0(3Ch) packet paired with
/// [`ClassicTriTexturedGouraud`]. 13 words (tag + 12 data).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
pub struct ClassicQuadTexturedGouraud {
    /// Staged OT tag or final DMA linkage.
    pub tag: u32,
    /// GP0(3Ch) plus vertex-zero RGB.
    pub color0_cmd: u32,
    /// Vertex-zero screen coordinate.
    pub v0: u32,
    /// Vertex-zero UV and CLUT.
    pub uv0_clut: u32,
    /// Vertex-one RGB.
    pub color1: u32,
    /// Vertex-one screen coordinate.
    pub v1: u32,
    /// Vertex-one UV and tpage.
    pub uv1_tpage: u32,
    /// Vertex-two RGB.
    pub color2: u32,
    /// Vertex-two screen coordinate.
    pub v2: u32,
    /// Vertex-two UV.
    pub uv2: u32,
    /// Vertex-three RGB.
    pub color3: u32,
    /// Vertex-three screen coordinate.
    pub v3: u32,
    /// Vertex-three UV.
    pub uv3: u32,
}

impl ClassicQuadTexturedGouraud {
    /// Data-word count after the tag.
    pub const WORDS: u8 = 12;

    /// Build a compact packet with a staged OT slot.
    pub const fn with_staged_slot(
        verts: [(i16, i16); 4],
        uv_words: [u16; 4],
        colors: [u32; 4],
        clut: u16,
        tpage: u16,
        ot_slot: u16,
    ) -> Self {
        Self::with_staged_slot_prepacked_material(
            verts,
            uv_words,
            colors,
            (clut as u32) << 16,
            (tpage as u32) << 16,
            ot_slot,
        )
    }

    /// Build a staged compact packet from CLUT and tpage words that have
    /// already been shifted into their GP0 high-halfword positions.
    pub const fn with_staged_slot_prepacked_material(
        verts: [(i16, i16); 4],
        uv_words: [u16; 4],
        colors: [u32; 4],
        clut_high_word: u32,
        tpage_high_word: u32,
        ot_slot: u16,
    ) -> Self {
        Self {
            tag: ((Self::WORDS as u32) << 24) | ot_slot as u32,
            color0_cmd: packet::SHADED_TEXTURED_QUAD | (colors[0] & 0x00ff_ffff),
            v0: pack_vertex(verts[0].0, verts[0].1),
            uv0_clut: uv_words[0] as u32 | clut_high_word,
            color1: colors[1] & 0x00ff_ffff,
            v1: pack_vertex(verts[1].0, verts[1].1),
            uv1_tpage: uv_words[1] as u32 | tpage_high_word,
            color2: colors[2] & 0x00ff_ffff,
            v2: pack_vertex(verts[2].0, verts[2].1),
            uv2: uv_words[2] as u32,
            color3: colors[3] & 0x00ff_ffff,
            v3: pack_vertex(verts[3].0, verts[3].1),
            uv3: uv_words[3] as u32,
        }
    }

    /// Build a staged packet without masking the supplied packet RGB words.
    ///
    /// Every color word must have its high byte clear, and `clut_high_word`
    /// and `tpage_high_word` must hold only their high halfwords; debug builds
    /// assert both. A word that breaks this changes what the GPU draws, not
    /// memory, so the constructor is safe.
    pub const fn with_staged_slot_prepacked_colors(
        verts: [(i16, i16); 4],
        uv_words: [u16; 4],
        colors: [u32; 4],
        clut_high_word: u32,
        tpage_high_word: u32,
        ot_slot: u16,
    ) -> Self {
        debug_assert!((colors[0] | colors[1] | colors[2] | colors[3]) >> 24 == 0);
        debug_assert!((clut_high_word | tpage_high_word) & 0xffff == 0);
        Self {
            tag: ((Self::WORDS as u32) << 24) | ot_slot as u32,
            color0_cmd: packet::SHADED_TEXTURED_QUAD | colors[0],
            v0: pack_vertex(verts[0].0, verts[0].1),
            uv0_clut: uv_words[0] as u32 | clut_high_word,
            color1: colors[1],
            v1: pack_vertex(verts[1].0, verts[1].1),
            uv1_tpage: uv_words[1] as u32 | tpage_high_word,
            color2: colors[2],
            v2: pack_vertex(verts[2].0, verts[2].1),
            uv2: uv_words[2] as u32,
            color3: colors[3],
            v3: pack_vertex(verts[3].0, verts[3].1),
            uv3: uv_words[3] as u32,
        }
    }
}

/// Textured Gouraud quad with inline texture-window state. Mirrors
/// [`TriTexturedGouraud`] extended to four vertices: GP0(E2)
/// texture-window state immediately followed by the GP0(3Ch)
/// Gouraud-textured-quad command. Per-vertex RGB modulates the sampled
/// texel exactly like the triangle. 14 words (tag + 13 data).
///
/// The PS1 GPU rasterizes this quad as the two triangles `(v0,v1,v2)`
/// and `(v1,v2,v3)` -- the `1`-`2` diagonal. A caller whose engine
/// splits quads on the `0`-`2` diagonal as `tri(a,b,c)+tri(a,c,d)` must
/// reorder its perimeter `[a,b,c,d]` to `[b,a,c,d]` before building the
/// packet so the hardware split lands on the same edge; that yields
/// pixel-identical output (proved by
/// `textured_gouraud_quad_matches_two_triangle_split_bitexact` in the
/// emulator GPU tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
pub struct QuadTexturedGouraud {
    /// OT linkage.
    pub tag: u32,
    /// GP0(E2) texture-window command.
    pub tex_window: u32,
    /// `0x3C000000 | color0` header -- v0's RGB shares the opcode word.
    pub color0_cmd: u32,
    /// Vertex 0 position.
    pub v0: u32,
    /// `(u0, v0, clut)` packed.
    pub uv0_clut: u32,
    /// Vertex 1 colour.
    pub color1: u32,
    /// Vertex 1 position.
    pub v1: u32,
    /// `(u1, v1, tpage)` packed.
    pub uv1_tpage: u32,
    /// Vertex 2 colour.
    pub color2: u32,
    /// Vertex 2 position.
    pub v2: u32,
    /// `(u2, v2, 0)` packed.
    pub uv2: u32,
    /// Vertex 3 colour.
    pub color3: u32,
    /// Vertex 3 position.
    pub v3: u32,
    /// `(u3, v3, 0)` packed.
    pub uv3: u32,
}

impl QuadTexturedGouraud {
    /// Data-word count (tag excluded).
    pub const WORDS: u8 = 13;

    /// Opcode bit promoting the Gouraud-textured-triangle header
    /// (`0x34`) to the Gouraud-textured-quad header (`0x3C`).
    const QUAD_OPCODE_BIT: u32 = packet::QUAD;

    /// Build a textured Gouraud quad from per-vertex UVs and a
    /// [`TextureMaterial`]. Vertex order is TL, TR, BL, BR; each colour
    /// tints its vertex (`(128, 128, 128)` leaves texels unmodulated).
    pub const fn with_material(
        verts: [(i16, i16); 4],
        uvs: [(u8, u8); 4],
        colors: [(u8, u8, u8); 4],
        material: TextureMaterial,
    ) -> Self {
        let mut uv_words = [0u16; 4];
        let mut i = 0;
        while i < 4 {
            uv_words[i] = uvs[i].0 as u16 | (uvs[i].1 as u16) << 8;
            i += 1;
        }
        Self::with_packet_material_packed_uv_words(
            verts,
            uv_words,
            colors,
            material.textured_gouraud_packet_material(),
        )
    }

    /// Build a textured Gouraud quad from UV words and a packet material
    /// precomputed for a hot material, mirroring
    /// [`TriTexturedGouraud::with_packet_material_packed_uv_words`].
    pub const fn with_packet_material_packed_uv_words(
        verts: [(i16, i16); 4],
        uv_words: [u16; 4],
        colors: [(u8, u8, u8); 4],
        material: TexturedGouraudPacketMaterial,
    ) -> Self {
        let (r0, g0, b0) = colors[0];
        let (r1, g1, b1) = colors[1];
        let (r2, g2, b2) = colors[2];
        let (r3, g3, b3) = colors[3];
        Self {
            tag: 0,
            tex_window: material.tex_window_word,
            color0_cmd: (material.color0_command_word | Self::QUAD_OPCODE_BIT)
                | pack_color(r0, g0, b0),
            v0: pack_vertex(verts[0].0, verts[0].1),
            uv0_clut: (uv_words[0] as u32) | material.clut_high_word,
            color1: pack_color(r1, g1, b1),
            v1: pack_vertex(verts[1].0, verts[1].1),
            uv1_tpage: (uv_words[1] as u32) | material.tpage_high_word,
            color2: pack_color(r2, g2, b2),
            v2: pack_vertex(verts[2].0, verts[2].1),
            uv2: uv_words[2] as u32,
            color3: pack_color(r3, g3, b3),
            v3: pack_vertex(verts[3].0, verts[3].1),
            uv3: uv_words[3] as u32,
        }
    }

    /// Build a self-contained texture-window packet whose tag temporarily
    /// carries `ot_slot` for a later tagged-stream OT linking pass.
    ///
    /// Every color word must have its high byte clear, and `clut_high_word`
    /// and `tpage_high_word` must hold only their high halfwords; debug builds
    /// assert both. A word that breaks this changes what the GPU draws, not
    /// memory, so the constructor is safe.
    pub const fn with_staged_slot_prepacked_colors(
        verts: [(i16, i16); 4],
        uv_words: [u16; 4],
        colors: [u32; 4],
        clut_high_word: u32,
        tpage_high_word: u32,
        texture_window_word: u32,
        ot_slot: u16,
    ) -> Self {
        debug_assert!((colors[0] | colors[1] | colors[2] | colors[3]) >> 24 == 0);
        debug_assert!((clut_high_word | tpage_high_word) & 0xffff == 0);
        Self {
            tag: ((Self::WORDS as u32) << 24) | ot_slot as u32,
            tex_window: texture_window_word,
            color0_cmd: packet::SHADED_TEXTURED_QUAD | colors[0],
            v0: pack_vertex(verts[0].0, verts[0].1),
            uv0_clut: uv_words[0] as u32 | clut_high_word,
            color1: colors[1],
            v1: pack_vertex(verts[1].0, verts[1].1),
            uv1_tpage: uv_words[1] as u32 | tpage_high_word,
            color2: colors[2],
            v2: pack_vertex(verts[2].0, verts[2].1),
            uv2: uv_words[2] as u32,
            color3: colors[3],
            v3: pack_vertex(verts[3].0, verts[3].1),
            uv3: uv_words[3] as u32,
        }
    }

    /// Zeroed packet for static prebuilt-pool initialisation. Real
    /// content is written by the first draw of each surface before the
    /// packet ever links into an ordering table (per-surface validity
    /// bytes guarantee it).
    pub const EMPTY: Self = Self {
        tag: 0,
        tex_window: 0,
        color0_cmd: 0,
        v0: 0,
        uv0_clut: 0,
        color1: 0,
        v1: 0,
        uv1_tpage: 0,
        color2: 0,
        v2: 0,
        uv2: 0,
        color3: 0,
        v3: 0,
        uv3: 0,
    };

    /// Rewrite the four vertex words of a prebuilt packet, leaving
    /// every material/UV/colour word untouched. This is the per-frame
    /// patch for precompiled static world geometry.
    #[inline(always)]
    pub fn set_positions(&mut self, verts: [(i16, i16); 4]) {
        self.v0 = pack_vertex(verts[0].0, verts[0].1);
        self.v1 = pack_vertex(verts[1].0, verts[1].1);
        self.v2 = pack_vertex(verts[2].0, verts[2].1);
        self.v3 = pack_vertex(verts[3].0, verts[3].1);
    }

    /// Copy every packet word except the OT tag from a prebuilt
    /// skeleton. The destination can then patch positions and link
    /// into an ordering table without inheriting a stale DMA link.
    #[inline(always)]
    pub fn copy_payload_from(&mut self, source: &Self) {
        self.tex_window = source.tex_window;
        self.color0_cmd = source.color0_cmd;
        self.v0 = source.v0;
        self.uv0_clut = source.uv0_clut;
        self.color1 = source.color1;
        self.v1 = source.v1;
        self.uv1_tpage = source.uv1_tpage;
        self.color2 = source.color2;
        self.v2 = source.v2;
        self.uv2 = source.uv2;
        self.color3 = source.color3;
        self.v3 = source.v3;
        self.uv3 = source.uv3;
    }

    /// Rewrite the four colour words of a prebuilt packet, preserving
    /// the opcode byte that shares v0's colour word.
    #[inline(always)]
    pub fn set_colors(&mut self, colors: [(u8, u8, u8); 4]) {
        let (r0, g0, b0) = colors[0];
        let (r1, g1, b1) = colors[1];
        let (r2, g2, b2) = colors[2];
        let (r3, g3, b3) = colors[3];
        self.color0_cmd = (self.color0_cmd & 0xff00_0000) | pack_color(r0, g0, b0);
        self.color1 = pack_color(r1, g1, b1);
        self.color2 = pack_color(r2, g2, b2);
        self.color3 = pack_color(r3, g3, b3);
    }
}

/// Textured quad with a single flat tint. 10 words (tag + 9 data).
///
/// Same CLUT + tpage embedding as [`TriTextured`], extended by
/// one vertex. Vertex order: TL, TR, BL, BR.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
pub struct QuadTextured {
    /// OT linkage.
    pub tag: u32,
    /// `0x2C000000 | tint` header.
    pub color_cmd: u32,
    /// V0 position.
    pub v0: u32,
    /// `(u0, v0, clut)`.
    pub uv0_clut: u32,
    /// V1 position.
    pub v1: u32,
    /// `(u1, v1, tpage)`.
    pub uv1_tpage: u32,
    /// V2 position.
    pub v2: u32,
    /// `(u2, v2, 0)`.
    pub uv2: u32,
    /// V3 position.
    pub v3: u32,
    /// `(u3, v3, 0)`.
    pub uv3: u32,
}

impl QuadTextured {
    /// Data-word count.
    pub const WORDS: u8 = 9;

    /// Build a textured quad.
    pub const fn new(
        verts: [(i16, i16); 4],
        uvs: [(u8, u8); 4],
        clut: u16,
        tpage: u16,
        tint: (u8, u8, u8),
    ) -> Self {
        Self::with_material(verts, uvs, TextureMaterial::opaque(clut, tpage, tint))
    }

    /// Build a textured quad using a [`TextureMaterial`].
    pub const fn with_material(
        verts: [(i16, i16); 4],
        uvs: [(u8, u8); 4],
        material: TextureMaterial,
    ) -> Self {
        let (u0, v0) = uvs[0];
        let (u1, v1) = uvs[1];
        let (u2, v2) = uvs[2];
        let (u3, v3) = uvs[3];
        let clut = material.clut_word();
        let tpage = material.texture_page_word();
        Self {
            tag: 0,
            color_cmd: material.flat_textured_polygon_header(true),
            v0: pack_vertex(verts[0].0, verts[0].1),
            uv0_clut: pack_texcoord(u0, v0, clut),
            v1: pack_vertex(verts[1].0, verts[1].1),
            uv1_tpage: pack_texcoord(u1, v1, tpage),
            v2: pack_vertex(verts[2].0, verts[2].1),
            uv2: pack_texcoord(u2, v2, 0),
            v3: pack_vertex(verts[3].0, verts[3].1),
            uv3: pack_texcoord(u3, v3, 0),
        }
    }
}

/// Textured quad with inline texture-window state. 11 words (tag + 10 data).
///
/// This mirrors [`TriTextured`]'s self-contained OT packet shape for
/// quads: GP0(E2) texture-window state immediately followed by the
/// GP0(2Ch) textured-quad command. Use it when OT interleaving must
/// not leak window state across different textured draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
pub struct QuadTexturedMaterial {
    /// OT linkage.
    pub tag: u32,
    /// GP0(E2) texture-window command.
    pub tex_window: u32,
    /// `0x2C000000 | tint` header.
    pub color_cmd: u32,
    /// V0 position.
    pub v0: u32,
    /// `(u0, v0, clut)`.
    pub uv0_clut: u32,
    /// V1 position.
    pub v1: u32,
    /// `(u1, v1, tpage)`.
    pub uv1_tpage: u32,
    /// V2 position.
    pub v2: u32,
    /// `(u2, v2, 0)`.
    pub uv2: u32,
    /// V3 position.
    pub v3: u32,
    /// `(u3, v3, 0)`.
    pub uv3: u32,
}

impl QuadTexturedMaterial {
    /// Data-word count.
    pub const WORDS: u8 = 10;

    /// Build a textured quad with self-contained material state.
    pub const fn with_material(
        verts: [(i16, i16); 4],
        uvs: [(u8, u8); 4],
        material: TextureMaterial,
    ) -> Self {
        let (u0, v0) = uvs[0];
        let (u1, v1) = uvs[1];
        let (u2, v2) = uvs[2];
        let (u3, v3) = uvs[3];
        let clut = material.clut_word();
        let tpage = material.texture_page_word();
        Self {
            tag: 0,
            tex_window: material.texture_window_word(),
            color_cmd: material.flat_textured_polygon_header(true),
            v0: pack_vertex(verts[0].0, verts[0].1),
            uv0_clut: pack_texcoord(u0, v0, clut),
            v1: pack_vertex(verts[1].0, verts[1].1),
            uv1_tpage: pack_texcoord(u1, v1, tpage),
            v2: pack_vertex(verts[2].0, verts[2].1),
            uv2: pack_texcoord(u2, v2, 0),
            v3: pack_vertex(verts[3].0, verts[3].1),
            uv3: pack_texcoord(u3, v3, 0),
        }
    }
}

/// Textured sprite (variable size). 5 words (tag + 4 data).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
pub struct Sprite {
    /// OT linkage.
    pub tag: u32,
    /// `0x64000000 | color` header (blend color applied over texture).
    pub color_cmd: u32,
    /// Top-left `xy`.
    pub xy: u32,
    /// `uv | clut` (U/V in low half, CLUT handle in high half).
    pub uv_clut: u32,
    /// Size `wh`.
    pub wh: u32,
}

impl Sprite {
    /// Data-word count.
    pub const WORDS: u8 = 4;

    /// Build a textured sprite. `clut` is the CLUT register handle
    /// (`y << 6 | x >> 4`); `uv` is the 8-bit texcoord within the
    /// texture page.
    pub const fn new(
        x: i16,
        y: i16,
        w: u16,
        h: u16,
        uv: (u8, u8),
        clut: u16,
        r: u8,
        g: u8,
        b: u8,
    ) -> Self {
        let material = TextureMaterial::opaque(clut, 0, (r, g, b));
        Self::with_material(x, y, w, h, uv, material)
    }

    /// Build a textured sprite using a [`TextureMaterial`].
    ///
    /// Sprite packets do not carry a tpage word. The material's CLUT,
    /// tint, raw-texture bit, and semi-transparent command bit are
    /// encoded in the packet; the caller must set the matching draw
    /// mode before OT submission if the sprite samples a non-current
    /// tpage.
    pub const fn with_material(
        x: i16,
        y: i16,
        w: u16,
        h: u16,
        uv: (u8, u8),
        material: TextureMaterial,
    ) -> Self {
        Self {
            tag: 0,
            color_cmd: material.textured_rect_header(),
            xy: pack_vertex(x, y),
            uv_clut: pack_texcoord(uv.0, uv.1, material.clut_word()),
            wh: pack_xy(w, h),
        }
    }
}

/// A GPU packet that can be linked into an ordering table as one DMA node.
///
/// [`crate::frame::OtFrame::add`] uses it to insert a packet without a
/// separate word count.
///
/// # Safety
///
/// The implementing type must be `#[repr(C)]` with 4-byte alignment and a
/// `u32` tag word as its first field, followed by at least `WORDS` more
/// initialised `u32`s that form the packet's GP0 payload. `WORDS` must not
/// exceed [`crate::chain::MAX_NODE_WORDS`]. The type must have no interior
/// mutability, so the payload cannot change while it is borrowed.
pub unsafe trait GpuPacket {
    /// Payload words after the tag.
    const WORDS: u8;
}

macro_rules! impl_gpu_packet {
    ($($ty:ty),+ $(,)?) => {
        $(
            // SAFETY: an SDK packet: `#[repr(C, align(4))]`, tag first, then
            // `WORDS` payload words of plain `u32` data (checked below).
            unsafe impl GpuPacket for $ty {
                const WORDS: u8 = <$ty>::WORDS;
            }
            const _: () = {
                assert!(core::mem::size_of::<$ty>() >= 4 * (1 + <$ty>::WORDS as usize));
                assert!(core::mem::align_of::<$ty>() >= 4);
            };
        )+
    };
}

impl_gpu_packet!(
    TriFlat,
    TriGouraud,
    QuadFlat,
    RectFlat,
    FillRect,
    QuadGouraud,
    QuadGouraudBlended,
    TriFlatBlended,
    QuadFlatBlended,
    TriGouraudBlended,
    DrawArea,
    ClutLoad16,
    LineMono,
    LineGouraud,
    TriTextured,
    ClassicTriTextured,
    TriTexturedGouraud,
    ClassicTriTexturedGouraud,
    ClassicQuadTexturedGouraud,
    QuadTexturedGouraud,
    QuadTextured,
    QuadTexturedMaterial,
    Sprite,
    TextureWindowPacket,
    WindowScopedTriTextured,
    WindowScopedTriTexturedGouraud,
    WindowScopedQuadTextured,
    WindowScopedQuadTexturedGouraud,
);

// Every packet here fits one linked-list node (see `crate::chain::MAX_NODE_WORDS`).
const _: () = {
    let words = [
        TriFlat::WORDS,
        TriGouraud::WORDS,
        QuadFlat::WORDS,
        RectFlat::WORDS,
        FillRect::WORDS,
        QuadGouraud::WORDS,
        QuadGouraudBlended::WORDS,
        TriFlatBlended::WORDS,
        QuadFlatBlended::WORDS,
        TriGouraudBlended::WORDS,
        DrawArea::WORDS,
        ClutLoad16::WORDS,
        LineMono::WORDS,
        LineGouraud::WORDS,
        TriTextured::WORDS,
        ClassicTriTextured::WORDS,
        TriTexturedGouraud::WORDS,
        ClassicTriTexturedGouraud::WORDS,
        ClassicQuadTexturedGouraud::WORDS,
        QuadTexturedGouraud::WORDS,
        QuadTextured::WORDS,
        QuadTexturedMaterial::WORDS,
        Sprite::WORDS,
        TextureWindowPacket::WORDS,
        WindowScopedTriTextured::WORDS,
        WindowScopedTriTexturedGouraud::WORDS,
        WindowScopedQuadTextured::WORDS,
        WindowScopedQuadTexturedGouraud::WORDS,
    ];
    let mut i = 0;
    while i < words.len() {
        assert!(words[i] as usize <= crate::chain::MAX_NODE_WORDS);
        i += 1;
    }
};

#[cfg(test)]
mod tests {
    use super::*;

    fn words_of<T: GpuPacket>(packet: &T) -> &[u32] {
        // SAFETY: a `GpuPacket` is `repr(C, align(4))` of plain u32 words, so every
        // word of it is initialised and aligned.
        unsafe {
            core::slice::from_raw_parts(
                (packet as *const T).cast::<u32>(),
                core::mem::size_of::<T>() / 4,
            )
        }
    }

    // The word layout the games wrote by hand (VoXide ui_tri_blend, ui_tri_add_gouraud,
    // ui_quad_blend_depth): GP0(E1) from the blended material, the polygon header, then
    // the vertices, each as `x as u16 | y << 16`. The games' extra GP0(E2) is the
    // no-window word, which an untextured polygon never reads.
    fn game_rgb(r: u8, g: u8, b: u8) -> u32 {
        r as u32 | (g as u32) << 8 | (b as u32) << 16
    }

    fn game_xy(x: i16, y: i16) -> u32 {
        x as u16 as u32 | (y as u16 as u32) << 16
    }

    #[test]
    fn blended_flat_and_gouraud_polygons_equal_the_games_hand_built_words() {
        for mode in [
            BlendMode::Average,
            BlendMode::Add,
            BlendMode::Subtract,
            BlendMode::AddQuarter,
        ] {
            let e1 = TextureMaterial::blended(0, 0, (0, 0, 0), mode).draw_mode_word();
            let tri = TriFlatBlended::new([(1, -2), (300, 4), (-5, 239)], (9, 8, 7), mode);
            assert_eq!(
                words_of(&tri),
                [
                    0,
                    e1,
                    0x2200_0000 | game_rgb(9, 8, 7),
                    game_xy(1, -2),
                    game_xy(300, 4),
                    game_xy(-5, 239)
                ]
            );
            let quad = QuadFlatBlended::new([(1, 2), (3, 4), (5, 6), (7, -8)], (1, 2, 3), mode);
            assert_eq!(
                words_of(&quad),
                [
                    0,
                    e1,
                    0x2a00_0000 | game_rgb(1, 2, 3),
                    game_xy(1, 2),
                    game_xy(3, 4),
                    game_xy(5, 6),
                    game_xy(7, -8)
                ]
            );
            let c = [(1, 2, 3), (40, 50, 60), (250, 251, 252)];
            let gtri = TriGouraudBlended::new([(0, 0), (10, 0), (0, 10)], c, mode);
            assert_eq!(
                words_of(&gtri),
                [
                    0,
                    e1,
                    0x3200_0000 | game_rgb(1, 2, 3),
                    game_xy(0, 0),
                    game_rgb(40, 50, 60),
                    game_xy(10, 0),
                    game_rgb(250, 251, 252),
                    game_xy(0, 10)
                ]
            );
            assert_eq!(TriFlatBlended::WORDS as usize + 1, words_of(&tri).len());
            assert_eq!(QuadFlatBlended::WORDS as usize + 1, words_of(&quad).len());
            assert_eq!(TriGouraudBlended::WORDS as usize + 1, words_of(&gtri).len());
        }
    }

    #[test]
    fn translucent_rect_is_gp0_62() {
        let rect = RectFlat::new(4, 5, 6, 7, 0x80, 0x40, 0x20).translucent();
        assert_eq!(rect.color_cmd, 0x6200_0000 | game_rgb(0x80, 0x40, 0x20));
        assert_eq!(
            RectFlat::new(4, 5, 6, 7, 0x80, 0x40, 0x20).color_cmd >> 24,
            0x60
        );
    }

    #[test]
    fn draw_area_and_clut_load_equal_nitroxides_hand_built_packets() {
        // Nitro's AreaPacket::set for a viewport at (8, 16) of size 304 x 100 in buffer row 240.
        let (x0, y0, x1, y1) = (8u32, 240u32 + 16, 8 + 304 - 1, 240 + 16 + 100 - 1);
        let area = DrawArea::new((x0, y0), (x1, y1));
        assert_eq!(
            words_of(&area),
            [
                0,
                0xe300_0000 | (x0 & 0x3ff) | ((y0 & 0x1ff) << 10),
                0xe400_0000 | (x1 & 0x3ff) | ((y1 & 0x1ff) << 10)
            ]
        );
        let mut moved = DrawArea::EMPTY;
        assert_eq!(words_of(&moved), [0, 0xe300_0000, 0xe400_0000]);
        moved.set((x0, y0), (x1, y1));
        assert_eq!(moved, area);

        // Nitro's ClutLoad::EMPTY with sixteen colours packed two to a word.
        let colors: [u16; 16] = core::array::from_fn(|i| 0x8000 | (i as u16 * 0x0421));
        let row = ClutLoad16::new(320, 500, colors);
        let mut want = [0u32; 13];
        want[1] = 0xa000_0000;
        want[2] = 320 | (500 << 16);
        want[3] = (1 << 16) | 16;
        for i in 0..8 {
            want[4 + i] = colors[2 * i] as u32 | (colors[2 * i + 1] as u32) << 16;
        }
        want[12] = 0x0100_0000;
        assert_eq!(words_of(&row), want);
        assert_eq!(ClutLoad16::WORDS as usize + 1, want.len());
        assert_eq!(ClutLoad16::empty(1, 2).data, [0; 8]);
    }

    #[test]
    fn blended_gouraud_quad_keeps_draw_mode_and_polygon_together() {
        let quad = QuadGouraudBlended::new(
            [(1, 2), (3, 4), (5, 6), (7, 8)],
            [
                (0x10, 0x20, 0x30),
                (0x40, 0x50, 0x60),
                (0x70, 0x80, 0x90),
                (0xa0, 0xb0, 0xc0),
            ],
            BlendMode::AddQuarter,
        );
        // SAFETY: QuadGouraudBlended is `repr(C, align(4))` with only u32 fields, so `quad` is
        // aligned and its size_of / 4 words are initialised u32s that outlive the slice.
        let words = unsafe {
            core::slice::from_raw_parts(
                (&quad as *const QuadGouraudBlended).cast::<u32>(),
                core::mem::size_of::<QuadGouraudBlended>() / core::mem::size_of::<u32>(),
            )
        };
        assert_eq!(words.len(), 10);
        assert_eq!(QuadGouraudBlended::WORDS, 9);
        assert_eq!(words[0], 0, "tag zero until OT insert");
        assert_eq!(words[1] >> 24, 0xe1, "draw-mode prefix");
        assert_eq!((words[1] >> 5) & 3, 3, "add-quarter ABR bits");
        assert_eq!(words[2] >> 24, 0x3a, "Gouraud+quad+semi-trans opcode");
    }

    /// The Gouraud-textured quad packet must serialize to the exact GP0
    /// 0x3C word stream: a GP0(E2) texture-window prefix, then
    /// `[0x3C|c0, v0, uv0|clut, c1, v1, uv1|tpage, c2, v2, uv2, c3, v3, uv3]`.
    /// This guards the on-wire layout the DMA walker and emulator decode.
    #[test]
    fn quad_textured_gouraud_serializes_to_gp0_3c_stream() {
        let material =
            TexturedGouraudPacketMaterial::from_texture(TextureMaterial::new(0x1234, 0x0105));
        let uvw = [0x0201u16, 0x3c04, 0x3c42, 0x0240];
        let cols = [
            (0x11u8, 0x22u8, 0x33u8),
            (0x44, 0x55, 0x66),
            (0x77, 0x88, 0x99),
            (0xaa, 0xbb, 0xcc),
        ];
        let verts = [(10i16, 20i16), (110, 20), (110, 90), (10, 90)];
        let quad =
            QuadTexturedGouraud::with_packet_material_packed_uv_words(verts, uvw, cols, material);

        assert_eq!(core::mem::size_of::<QuadTexturedGouraud>(), 14 * 4);
        assert_eq!(QuadTexturedGouraud::WORDS, 13);

        // SAFETY: QuadTexturedGouraud is `repr(C, align(4))` with only u32 fields, and its size was
        // just asserted to be 14 words, so the slice covers exactly `quad`.
        let words = unsafe {
            core::slice::from_raw_parts((&quad as *const QuadTexturedGouraud).cast::<u32>(), 14)
        };
        assert_eq!(words[0], 0, "tag zero until OT insert");
        assert_eq!(words[1], material.tex_window_word, "E2 window prefix");
        assert_eq!(words[2] >> 24, 0x3c, "Gouraud+textured+quad opcode");
        assert_eq!(words[2] & 0x00ff_ffff, pack_color(0x11, 0x22, 0x33));
        assert_eq!(words[3], pack_vertex(10, 20));
        assert_eq!(words[4], 0x0201 | material.clut_high_word);
        assert_eq!(words[5], pack_color(0x44, 0x55, 0x66));
        assert_eq!(words[6], pack_vertex(110, 20));
        assert_eq!(words[7], 0x3c04 | material.tpage_high_word);
        assert_eq!(words[8], pack_color(0x77, 0x88, 0x99));
        assert_eq!(words[9], pack_vertex(110, 90));
        assert_eq!(words[10], 0x3c42);
        assert_eq!(words[11], pack_color(0xaa, 0xbb, 0xcc));
        assert_eq!(words[12], pack_vertex(10, 90));
        assert_eq!(words[13], 0x0240);
    }

    #[test]
    fn classic_packets_omit_texture_window_and_stage_ot_slot() {
        let tri = ClassicTriTexturedGouraud::with_staged_slot(
            [(1, 2), (3, 4), (5, 6)],
            [0x0201, 0x0403, 0x0605],
            [0x0033_2211, 0x0066_5544, 0x0099_8877],
            0x1234,
            0x0105,
            77,
        );
        assert_eq!(core::mem::size_of::<ClassicTriTexturedGouraud>(), 10 * 4);
        assert_eq!(tri.tag, (9 << 24) | 77);
        assert_eq!(tri.color0_cmd, 0x3433_2211);
        assert_eq!(tri.uv0_clut, 0x1234_0201);
        assert_eq!(tri.uv1_tpage, 0x0105_0403);

        let quad = ClassicQuadTexturedGouraud::with_staged_slot(
            [(1, 2), (3, 4), (5, 6), (7, 8)],
            [0x0201, 0x0403, 0x0605, 0x0807],
            [0x0033_2211, 0x0066_5544, 0x0099_8877, 0x00cc_bbaa],
            0x1234,
            0x0105,
            88,
        );
        assert_eq!(core::mem::size_of::<ClassicQuadTexturedGouraud>(), 13 * 4);
        assert_eq!(quad.tag, (12 << 24) | 88);
        assert_eq!(quad.color0_cmd, 0x3c33_2211);
        assert_eq!(quad.uv3, 0x0807);
    }

    #[test]
    fn classic_unchecked_packets_match_checked_packets_for_valid_words() {
        let tri_verts = [(1, 2), (3, 4), (5, 6)];
        let tri_uvs = [0x0201, 0x0403, 0x0605];
        let tri_colors = [0x0033_2211, 0x0066_5544, 0x0099_8877];
        let checked_tri = ClassicTriTexturedGouraud::with_staged_slot_prepacked_material(
            tri_verts,
            tri_uvs,
            tri_colors,
            0x1234_0000,
            0x0105_0000,
            77,
        );
        let unchecked_tri = ClassicTriTexturedGouraud::with_staged_slot_prepacked_colors(
            tri_verts,
            tri_uvs,
            tri_colors,
            0x1234_0000,
            0x0105_0000,
            77,
        );
        // SAFETY: ClassicTriTexturedGouraud is `repr(C, align(4))` with only u32 fields, so the
        // slice covers exactly the initialised local, which outlives it.
        let checked_tri_words = unsafe {
            core::slice::from_raw_parts(
                (&raw const checked_tri).cast::<u32>(),
                core::mem::size_of::<ClassicTriTexturedGouraud>() / core::mem::size_of::<u32>(),
            )
        };
        // SAFETY: ClassicTriTexturedGouraud is `repr(C, align(4))` with only u32 fields, so the
        // slice covers exactly the initialised local, which outlives it.
        let unchecked_tri_words = unsafe {
            core::slice::from_raw_parts(
                (&raw const unchecked_tri).cast::<u32>(),
                core::mem::size_of::<ClassicTriTexturedGouraud>() / core::mem::size_of::<u32>(),
            )
        };
        assert_eq!(checked_tri_words, unchecked_tri_words);

        let quad_verts = [(1, 2), (3, 4), (5, 6), (7, 8)];
        let quad_uvs = [0x0201, 0x0403, 0x0605, 0x0807];
        let quad_colors = [0x0033_2211, 0x0066_5544, 0x0099_8877, 0x00cc_bbaa];
        let checked_quad = ClassicQuadTexturedGouraud::with_staged_slot_prepacked_material(
            quad_verts,
            quad_uvs,
            quad_colors,
            0x1234_0000,
            0x0105_0000,
            88,
        );
        let unchecked_quad = ClassicQuadTexturedGouraud::with_staged_slot_prepacked_colors(
            quad_verts,
            quad_uvs,
            quad_colors,
            0x1234_0000,
            0x0105_0000,
            88,
        );
        // SAFETY: ClassicQuadTexturedGouraud is `repr(C, align(4))` with only u32 fields, so the
        // slice covers exactly the initialised local, which outlives it.
        let checked_quad_words = unsafe {
            core::slice::from_raw_parts(
                (&raw const checked_quad).cast::<u32>(),
                core::mem::size_of::<ClassicQuadTexturedGouraud>() / core::mem::size_of::<u32>(),
            )
        };
        // SAFETY: ClassicQuadTexturedGouraud is `repr(C, align(4))` with only u32 fields, so the
        // slice covers exactly the initialised local, which outlives it.
        let unchecked_quad_words = unsafe {
            core::slice::from_raw_parts(
                (&raw const unchecked_quad).cast::<u32>(),
                core::mem::size_of::<ClassicQuadTexturedGouraud>() / core::mem::size_of::<u32>(),
            )
        };
        assert_eq!(checked_quad_words, unchecked_quad_words);
    }
}
