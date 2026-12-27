//! Textured faces without a GP0(E2) texture-window word, and the convention
//! that makes them safe.
//!
//! # Why
//!
//! [`TriTextured`], [`TriTexturedGouraud`], [`QuadTexturedGouraud`] and
//! [`QuadTexturedMaterial`] begin with a GP0(E2) word so that a windowed
//! material cannot leak its window into a face drawn after it when the
//! ordering table interleaves them. On a console that word costs GPU time
//! even when it repeats the window already in force, because the GPU seems
//! to finish the face before it first (a **guess** from the numbers: the cost
//! grows with that face). Hardware test 3.2, 64 Gouraud textured quads with
//! one command between each: 33 clocks a command after 8x8 quads (records
//! 0x10DE against 0x10E2), 240 after 48x48 quads (0x10F1 against 0x10F5), and
//! about 100 after 16x32 triangles (0x103 against 0x146 to 0x14B). GP0(E1)
//! and GP0(E6) cost the same; GP0(E3) to GP0(E5) cost nothing measurable.
//! An extra word inside a packet that is not a command costs under one
//! clock (0x1174 against 0x1175), so the saving is the wait, not the word.
//! The word still costs the CPU one store and four bytes of packet memory.
//!
//! # The convention: the window is off between packets
//!
//! A pass that follows it keeps one rule: **after every DMA node the texture
//! window is [`TextureWindow::NONE`]**. Then
//!
//! - a face whose material has no window needs no GP0(E2) at all: use the
//!   compact packets [`ClassicTriTextured`], [`ClassicTriTexturedGouraud`],
//!   [`ClassicQuadTexturedGouraud`] and [`QuadTextured`];
//! - a face whose material repeats a tile sets the window and puts it back
//!   inside its own node: use the window-scoped packets
//!   [`WindowScopedTriTextured`], [`WindowScopedTriTexturedGouraud`],
//!   [`WindowScopedQuadTextured`] and [`WindowScopedQuadTexturedGouraud`],
//!   which carry GP0(E2) before the face and GP0(E2) `NONE` after it.
//!
//! A windowed face then pays two commands instead of one, and every other
//! textured face pays none, so the convention wins whenever fewer than half of
//! a frame's textured faces use a window. The packets that pick between the
//! two for one material are [`TexturedPacketMaterial::has_window`] and
//! [`TexturedGouraudPacketMaterial::has_window`].
//!
//! The convention only holds if **everything** drawn in the frame keeps it:
//! one old-style packet with a real window and no restore leaves its window
//! on for every compact face the GPU draws after it. Before a program moves
//! a pass to compact packets it has to check every other emitter in the same
//! ordering table, its own and the engine's, and replace each windowed
//! packet with a window-scoped one. Packets whose E2 word is already `NONE`
//! (the old-style packets with an unwindowed material) keep the rule and may
//! stay. Immediate state set outside the ordering table
//! ([`crate::Gpu::set_texture_window`], [`crate::Gpu::set_draw_mode`] with a
//! windowed material) must be put back before the frame is drawn; one
//! [`TextureWindowPacket::NONE`] at the far end of the table does it.
//!
//! # Assembly
//!
//! Every packet here and its old-style counterpart exports its size
//! (`BYTES`), the high byte of its tag (`TAG_WORDS`, so `lui` takes
//! `TAG_WORDS >> 16`) and the byte offset of every word (`OFFSET_*`), so an
//! `asm!` block can take them as `const` operands and assert the size it was
//! written for instead of hard-coding offsets.

use super::{
    pack_color, pack_vertex, packet, ClassicQuadTexturedGouraud, ClassicTriTextured,
    ClassicTriTexturedGouraud, QuadTextured, QuadTexturedGouraud, QuadTexturedMaterial,
    TriTextured, TriTexturedGouraud,
};
use crate::material::{
    TextureMaterial, TextureWindow, TexturedGouraudPacketMaterial, TexturedPacketMaterial,
};

/// The GP0(E2) word that turns the texture window off.
pub const NO_WINDOW_WORD: u32 = TextureWindow::NONE.word();

/// The tag of a packet built from `source_tag`: its link or staged
/// ordering-table slot (bits 0 to 23) kept, and its word count replaced by
/// `words` when the source carried one.
#[inline(always)]
const fn retag(source_tag: u32, words: u8) -> u32 {
    if source_tag >> 24 == 0 {
        source_tag
    } else {
        (source_tag & 0x00ff_ffff) | (words as u32) << 24
    }
}

/// One GP0(E2) command in a node of its own. 2 words (tag + 1 data).
///
/// [`Self::NONE`] linked into the far end of an ordering table puts the
/// window convention in force before the first face of a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, align(4))]
#[allow(clippy::exhaustive_structs)] // closed by hardware: the GP0 words of one node
pub struct TextureWindowPacket {
    /// OT linkage.
    pub tag: u32,
    /// GP0(E2) texture-window command.
    pub tex_window: u32,
}

impl TextureWindowPacket {
    /// Data-word count.
    pub const WORDS: u8 = 1;

    /// The packet that turns the window off.
    pub const NONE: Self = Self::new(TextureWindow::NONE);

    /// A packet that sets `window`.
    #[must_use]
    pub const fn new(window: TextureWindow) -> Self {
        Self {
            tag: 0,
            tex_window: window.word(),
        }
    }
}

impl ClassicTriTextured {
    /// Build a compact flat-tinted textured triangle from a material. The
    /// material's texture window is not encoded; see the
    /// [window convention](crate::prim::window).
    #[must_use]
    pub const fn with_material(
        verts: [(i16, i16); 3],
        uvs: [(u8, u8); 3],
        material: TextureMaterial,
    ) -> Self {
        Self::without_window(&TriTextured::with_material(verts, uvs, material))
    }

    /// Build a compact packet from UV words and prepacked material words.
    #[must_use]
    pub const fn with_packet_material_packed_uv_words(
        verts: [(i16, i16); 3],
        uv_words: [u16; 3],
        material: TexturedPacketMaterial,
    ) -> Self {
        Self {
            tag: 0,
            color_cmd: material.color_command_word,
            v0: pack_vertex(verts[0].0, verts[0].1),
            uv0_clut: (uv_words[0] as u32) | material.clut_high_word,
            v1: pack_vertex(verts[1].0, verts[1].1),
            uv1_tpage: (uv_words[1] as u32) | material.tpage_high_word,
            v2: pack_vertex(verts[2].0, verts[2].1),
            uv2: uv_words[2] as u32,
        }
    }

    /// The same face as `windowed`, without its GP0(E2) word.
    #[must_use]
    pub const fn without_window(windowed: &TriTextured) -> Self {
        Self {
            tag: retag(windowed.tag, Self::WORDS),
            color_cmd: windowed.color_cmd,
            v0: windowed.v0,
            uv0_clut: windowed.uv0_clut,
            v1: windowed.v1,
            uv1_tpage: windowed.uv1_tpage,
            v2: windowed.v2,
            uv2: windowed.uv2,
        }
    }
}

impl ClassicTriTexturedGouraud {
    /// Zeroed packet for static prebuilt-pool initialisation.
    pub const EMPTY: Self = Self {
        tag: 0,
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

    /// Build a compact textured Gouraud triangle from a material. The
    /// material's texture window is not encoded; see the
    /// [window convention](crate::prim::window).
    #[must_use]
    pub const fn with_material(
        verts: [(i16, i16); 3],
        uvs: [(u8, u8); 3],
        colors: [(u8, u8, u8); 3],
        material: TextureMaterial,
    ) -> Self {
        Self::without_window(&TriTexturedGouraud::with_material(
            verts, uvs, colors, material,
        ))
    }

    /// Build a compact packet from UV words and prepacked material words.
    #[must_use]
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

    /// The same face as `windowed`, without its GP0(E2) word.
    #[must_use]
    pub const fn without_window(windowed: &TriTexturedGouraud) -> Self {
        Self {
            tag: retag(windowed.tag, Self::WORDS),
            color0_cmd: windowed.color0_cmd,
            v0: windowed.v0,
            uv0_clut: windowed.uv0_clut,
            color1: windowed.color1,
            v1: windowed.v1,
            uv1_tpage: windowed.uv1_tpage,
            color2: windowed.color2,
            v2: windowed.v2,
            uv2: windowed.uv2,
        }
    }

    /// Rewrite the three vertex words, leaving every other word untouched.
    #[inline(always)]
    pub fn set_positions(&mut self, verts: [(i16, i16); 3]) {
        self.v0 = pack_vertex(verts[0].0, verts[0].1);
        self.v1 = pack_vertex(verts[1].0, verts[1].1);
        self.v2 = pack_vertex(verts[2].0, verts[2].1);
    }

    /// Rewrite the three colour words, keeping the opcode byte.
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

impl ClassicQuadTexturedGouraud {
    /// Zeroed packet for static prebuilt-pool initialisation.
    pub const EMPTY: Self = Self {
        tag: 0,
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

    /// Build a compact textured Gouraud quad from a material. Vertex order
    /// and the hardware split are as for [`QuadTexturedGouraud`]. The
    /// material's texture window is not encoded; see the
    /// [window convention](crate::prim::window).
    #[must_use]
    pub const fn with_material(
        verts: [(i16, i16); 4],
        uvs: [(u8, u8); 4],
        colors: [(u8, u8, u8); 4],
        material: TextureMaterial,
    ) -> Self {
        Self::without_window(&QuadTexturedGouraud::with_material(
            verts, uvs, colors, material,
        ))
    }

    /// Build a compact packet from UV words and prepacked material words.
    /// `material` holds the triangle command, as
    /// [`QuadTexturedGouraud::with_packet_material_packed_uv_words`] expects.
    #[must_use]
    pub const fn with_packet_material_packed_uv_words(
        verts: [(i16, i16); 4],
        uv_words: [u16; 4],
        colors: [(u8, u8, u8); 4],
        material: TexturedGouraudPacketMaterial,
    ) -> Self {
        Self::without_window(&QuadTexturedGouraud::with_packet_material_packed_uv_words(
            verts, uv_words, colors, material,
        ))
    }

    /// The same face as `windowed`, without its GP0(E2) word.
    #[must_use]
    pub const fn without_window(windowed: &QuadTexturedGouraud) -> Self {
        Self {
            tag: retag(windowed.tag, Self::WORDS),
            color0_cmd: windowed.color0_cmd,
            v0: windowed.v0,
            uv0_clut: windowed.uv0_clut,
            color1: windowed.color1,
            v1: windowed.v1,
            uv1_tpage: windowed.uv1_tpage,
            color2: windowed.color2,
            v2: windowed.v2,
            uv2: windowed.uv2,
            color3: windowed.color3,
            v3: windowed.v3,
            uv3: windowed.uv3,
        }
    }

    /// Rewrite the four vertex words, leaving every other word untouched.
    #[inline(always)]
    pub fn set_positions(&mut self, verts: [(i16, i16); 4]) {
        self.v0 = pack_vertex(verts[0].0, verts[0].1);
        self.v1 = pack_vertex(verts[1].0, verts[1].1);
        self.v2 = pack_vertex(verts[2].0, verts[2].1);
        self.v3 = pack_vertex(verts[3].0, verts[3].1);
    }

    /// Rewrite the four colour words, keeping the opcode byte.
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

impl QuadTextured {
    /// Build a flat-tinted textured quad from UV words and prepacked
    /// material words. `material` holds the triangle command (as
    /// [`TexturedPacketMaterial::from_texture`] builds it); the quad bit is
    /// added here.
    #[must_use]
    pub const fn with_packet_material_packed_uv_words(
        verts: [(i16, i16); 4],
        uv_words: [u16; 4],
        material: TexturedPacketMaterial,
    ) -> Self {
        Self {
            tag: 0,
            color_cmd: material.color_command_word | packet::QUAD,
            v0: pack_vertex(verts[0].0, verts[0].1),
            uv0_clut: (uv_words[0] as u32) | material.clut_high_word,
            v1: pack_vertex(verts[1].0, verts[1].1),
            uv1_tpage: (uv_words[1] as u32) | material.tpage_high_word,
            v2: pack_vertex(verts[2].0, verts[2].1),
            uv2: uv_words[2] as u32,
            v3: pack_vertex(verts[3].0, verts[3].1),
            uv3: uv_words[3] as u32,
        }
    }

    /// The same face as `windowed`, without its GP0(E2) word.
    #[must_use]
    pub const fn without_window(windowed: &QuadTexturedMaterial) -> Self {
        Self {
            tag: retag(windowed.tag, Self::WORDS),
            color_cmd: windowed.color_cmd,
            v0: windowed.v0,
            uv0_clut: windowed.uv0_clut,
            v1: windowed.v1,
            uv1_tpage: windowed.uv1_tpage,
            v2: windowed.v2,
            uv2: windowed.uv2,
            v3: windowed.v3,
            uv3: windowed.uv3,
        }
    }
}

/// Declares a window-scoped packet: GP0(E2) with the face's window, the
/// compact face `$face`, then GP0(E2) `NONE`.
macro_rules! window_scoped {
    ($(#[$doc:meta])* $name:ident wraps $face:ident) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[repr(C, align(4))]
        #[allow(clippy::exhaustive_structs)] // closed by hardware: the GP0 words of one node
        pub struct $name {
            /// OT linkage.
            pub tag: u32,
            /// GP0(E2) with the face's window.
            pub tex_window: u32,
            /// The face, whose own tag word is not part of this packet.
            pub face: [u32; $face::WORDS as usize],
            /// GP0(E2) `NONE`, which keeps the convention for what follows.
            pub restore: u32,
        }

        impl $name {
            /// Data-word count: the face and two GP0(E2) words.
            pub const WORDS: u8 = $face::WORDS + 2;

            /// Wrap `face` in `window`. The face's staged slot or link is
            /// kept, and its word count replaced if it carried one.
            #[must_use]
            pub const fn new(window: TextureWindow, face: &$face) -> Self {
                Self::with_window_word(window.word(), face)
            }

            /// [`Self::new`] with an already encoded GP0(E2) word.
            #[must_use]
            pub const fn with_window_word(tex_window: u32, face: &$face) -> Self {
                // SAFETY: `$face` is `#[repr(C, align(4))]` with a `u32` tag
                // followed by exactly `WORDS` `u32` fields (checked by the
                // layout assertions below), so its bytes from offset 4 are
                // `WORDS` initialised words.
                let words = unsafe {
                    *(face as *const $face)
                        .cast::<u32>()
                        .add(1)
                        .cast::<[u32; $face::WORDS as usize]>()
                };
                Self {
                    tag: retag(face.tag, Self::WORDS),
                    tex_window,
                    face: words,
                    restore: NO_WINDOW_WORD,
                }
            }

            /// Byte offset of the face's first data word (its command).
            pub const OFFSET_FACE: usize = core::mem::offset_of!($name, face);
            /// Byte offset of the closing GP0(E2) `NONE`.
            pub const OFFSET_RESTORE: usize = core::mem::offset_of!($name, restore);
        }

        const _: () = {
            assert!(
                core::mem::size_of::<$face>() == 4 * (1 + $face::WORDS as usize),
                "compact face is a tag and its data words"
            );
            assert!(core::mem::size_of::<$name>() == 4 * (1 + $name::WORDS as usize));
        };
    };
}

window_scoped!(
    /// A flat-tinted textured triangle with its own window, restored after
    /// it. 10 words (tag + 9 data).
    WindowScopedTriTextured wraps ClassicTriTextured
);
window_scoped!(
    /// A textured Gouraud triangle with its own window, restored after it.
    /// 12 words (tag + 11 data).
    WindowScopedTriTexturedGouraud wraps ClassicTriTexturedGouraud
);
window_scoped!(
    /// A flat-tinted textured quad with its own window, restored after it.
    /// 12 words (tag + 11 data).
    WindowScopedQuadTextured wraps QuadTextured
);
window_scoped!(
    /// A textured Gouraud quad with its own window, restored after it.
    /// 15 words (tag + 14 data).
    WindowScopedQuadTexturedGouraud wraps ClassicQuadTexturedGouraud
);

/// Exports a packet's size, tag word count and word offsets for `asm!`.
macro_rules! layout {
    ($ty:ident { $($konst:ident = $field:ident),* $(,)? }) => {
        impl $ty {
            /// Size in bytes, tag included.
            pub const BYTES: usize = core::mem::size_of::<$ty>();
            /// The word count in the tag's high byte (`lui` takes it `>> 16`).
            pub const TAG_WORDS: u32 = (Self::WORDS as u32) << 24;
            $(
                #[doc = concat!("Byte offset of `", stringify!($field), "`.")]
                pub const $konst: usize = core::mem::offset_of!($ty, $field);
            )*
        }
        const _: () = assert!($ty::BYTES == 4 * (1 + $ty::WORDS as usize));
    };
}

layout!(ClassicTriTextured {
    OFFSET_COLOR_CMD = color_cmd, OFFSET_V0 = v0, OFFSET_UV0_CLUT = uv0_clut,
    OFFSET_V1 = v1, OFFSET_UV1_TPAGE = uv1_tpage, OFFSET_V2 = v2, OFFSET_UV2 = uv2,
});
layout!(TriTextured {
    OFFSET_TEX_WINDOW = tex_window, OFFSET_COLOR_CMD = color_cmd, OFFSET_V0 = v0,
    OFFSET_UV0_CLUT = uv0_clut, OFFSET_V1 = v1, OFFSET_UV1_TPAGE = uv1_tpage, OFFSET_V2 = v2,
    OFFSET_UV2 = uv2,
});
layout!(ClassicTriTexturedGouraud {
    OFFSET_COLOR0_CMD = color0_cmd, OFFSET_V0 = v0, OFFSET_UV0_CLUT = uv0_clut,
    OFFSET_COLOR1 = color1, OFFSET_V1 = v1, OFFSET_UV1_TPAGE = uv1_tpage,
    OFFSET_COLOR2 = color2, OFFSET_V2 = v2, OFFSET_UV2 = uv2,
});
layout!(TriTexturedGouraud {
    OFFSET_TEX_WINDOW = tex_window, OFFSET_COLOR0_CMD = color0_cmd, OFFSET_V0 = v0,
    OFFSET_UV0_CLUT = uv0_clut, OFFSET_COLOR1 = color1, OFFSET_V1 = v1,
    OFFSET_UV1_TPAGE = uv1_tpage, OFFSET_COLOR2 = color2, OFFSET_V2 = v2, OFFSET_UV2 = uv2,
});
layout!(ClassicQuadTexturedGouraud {
    OFFSET_COLOR0_CMD = color0_cmd, OFFSET_V0 = v0, OFFSET_UV0_CLUT = uv0_clut,
    OFFSET_COLOR1 = color1, OFFSET_V1 = v1, OFFSET_UV1_TPAGE = uv1_tpage,
    OFFSET_COLOR2 = color2, OFFSET_V2 = v2, OFFSET_UV2 = uv2,
    OFFSET_COLOR3 = color3, OFFSET_V3 = v3, OFFSET_UV3 = uv3,
});
layout!(QuadTexturedGouraud {
    OFFSET_TEX_WINDOW = tex_window, OFFSET_COLOR0_CMD = color0_cmd, OFFSET_V0 = v0,
    OFFSET_UV0_CLUT = uv0_clut, OFFSET_COLOR1 = color1, OFFSET_V1 = v1,
    OFFSET_UV1_TPAGE = uv1_tpage, OFFSET_COLOR2 = color2, OFFSET_V2 = v2, OFFSET_UV2 = uv2,
    OFFSET_COLOR3 = color3, OFFSET_V3 = v3, OFFSET_UV3 = uv3,
});
layout!(QuadTextured {
    OFFSET_COLOR_CMD = color_cmd, OFFSET_V0 = v0, OFFSET_UV0_CLUT = uv0_clut,
    OFFSET_V1 = v1, OFFSET_UV1_TPAGE = uv1_tpage, OFFSET_V2 = v2, OFFSET_UV2 = uv2,
    OFFSET_V3 = v3, OFFSET_UV3 = uv3,
});
layout!(QuadTexturedMaterial {
    OFFSET_TEX_WINDOW = tex_window, OFFSET_COLOR_CMD = color_cmd, OFFSET_V0 = v0,
    OFFSET_UV0_CLUT = uv0_clut, OFFSET_V1 = v1, OFFSET_UV1_TPAGE = uv1_tpage, OFFSET_V2 = v2,
    OFFSET_UV2 = uv2, OFFSET_V3 = v3, OFFSET_UV3 = uv3,
});
layout!(WindowScopedTriTextured {});
layout!(WindowScopedTriTexturedGouraud {});
layout!(WindowScopedQuadTextured {});
layout!(WindowScopedQuadTexturedGouraud {});
layout!(TextureWindowPacket {});

#[cfg(test)]
mod tests {
    use super::*;

    fn material(window: TextureWindow) -> TextureMaterial {
        TextureMaterial::new(0x7c01, 0x0015)
            .with_tint((10, 20, 30))
            .with_texture_window(window)
    }

    const TILE: TextureWindow = TextureWindow::power_of_two_tile(64, 0, 32, 32);

    /// Payload words of a packet, tag excluded.
    fn words<P: crate::prim::GpuPacket>(packet: &P) -> &[u32] {
        // SAFETY: a `GpuPacket` is a tag followed by `WORDS` `u32`s.
        unsafe {
            core::slice::from_raw_parts(
                (packet as *const P).cast::<u32>().add(1),
                P::WORDS as usize,
            )
        }
    }

    #[test]
    fn compact_faces_are_the_windowed_ones_less_their_first_word() {
        let m = material(TILE);
        let verts3 = [(1, 2), (3, 4), (5, 6)];
        let verts4 = [(1, 2), (3, 4), (5, 6), (7, 8)];
        let uv3 = [(9, 10), (11, 12), (13, 14)];
        let uv4 = [(9, 10), (11, 12), (13, 14), (15, 16)];
        let c3 = [(1, 2, 3), (4, 5, 6), (7, 8, 9)];
        let c4 = [(1, 2, 3), (4, 5, 6), (7, 8, 9), (10, 11, 12)];

        let ft3 = TriTextured::with_material(verts3, uv3, m);
        assert_eq!(
            words(&ClassicTriTextured::with_material(verts3, uv3, m)),
            &words(&ft3)[1..]
        );
        let gt3 = TriTexturedGouraud::with_material(verts3, uv3, c3, m);
        assert_eq!(
            words(&ClassicTriTexturedGouraud::with_material(
                verts3, uv3, c3, m
            )),
            &words(&gt3)[1..]
        );
        let gt4 = QuadTexturedGouraud::with_material(verts4, uv4, c4, m);
        assert_eq!(
            words(&ClassicQuadTexturedGouraud::with_material(
                verts4, uv4, c4, m
            )),
            &words(&gt4)[1..]
        );
        let ft4 = QuadTexturedMaterial::with_material(verts4, uv4, m);
        assert_eq!(
            words(&QuadTextured::without_window(&ft4)),
            &words(&ft4)[1..]
        );
        assert_eq!(
            words(&QuadTextured::with_material(verts4, uv4, m)),
            words(&QuadTextured::with_packet_material_packed_uv_words(
                verts4,
                [0x0a09, 0x0c0b, 0x0e0d, 0x100f],
                m.textured_packet_material()
            ))
        );
        let packed = [0x0a09, 0x0c0b, 0x0e0d];
        assert_eq!(
            words(&ClassicTriTextured::with_packet_material_packed_uv_words(
                verts3,
                packed,
                m.textured_packet_material()
            )),
            &words(&ft3)[1..]
        );
        assert_eq!(
            words(
                &ClassicTriTexturedGouraud::with_packet_material_packed_uv_words(
                    verts3,
                    packed,
                    c3,
                    m.textured_gouraud_packet_material()
                )
            ),
            &words(&gt3)[1..]
        );
    }

    #[test]
    fn window_scoped_faces_set_the_window_then_turn_it_off() {
        let m = material(TILE);
        let face = ClassicQuadTexturedGouraud::with_material(
            [(1, 2), (3, 4), (5, 6), (7, 8)],
            [(0, 0), (31, 0), (0, 31), (31, 31)],
            [(128, 128, 128); 4],
            m,
        );
        let scoped = WindowScopedQuadTexturedGouraud::new(TILE, &face);
        let w = words(&scoped);
        assert_eq!(w.len(), 14);
        assert_eq!(w[0], TILE.word());
        assert_eq!(&w[1..13], words(&face));
        assert_eq!(w[13], 0xe200_0000);
        assert_eq!(WindowScopedQuadTexturedGouraud::OFFSET_FACE, 8);
        assert_eq!(WindowScopedQuadTexturedGouraud::OFFSET_RESTORE, 56);
        assert!(WindowScopedQuadTexturedGouraud::WORDS as usize <= crate::chain::MAX_NODE_WORDS);
    }

    #[test]
    fn rewrapping_keeps_a_staged_slot_and_fixes_the_word_count() {
        let staged =
            ClassicTriTexturedGouraud::with_staged_slot([(0, 0); 3], [0; 3], [0; 3], 1, 2, 0x1234);
        let scoped = WindowScopedTriTexturedGouraud::new(TILE, &staged);
        assert_eq!(scoped.tag, (11 << 24) | 0x1234);
        let windowed = TriTexturedGouraud::with_staged_slot_prepacked_colors(
            [(0, 0); 3],
            [0; 3],
            [0; 3],
            0,
            0,
            TILE.word(),
            0x0042,
        );
        assert_eq!(
            ClassicTriTexturedGouraud::without_window(&windowed).tag,
            (9 << 24) | 0x42
        );
        let unstaged = TriTexturedGouraud::EMPTY;
        assert_eq!(ClassicTriTexturedGouraud::without_window(&unstaged).tag, 0);
    }

    #[test]
    fn layouts_name_the_words_the_gpu_reads() {
        assert_eq!(ClassicQuadTexturedGouraud::BYTES, 52);
        assert_eq!(QuadTexturedGouraud::BYTES, 56);
        assert_eq!(ClassicQuadTexturedGouraud::TAG_WORDS >> 16, 0x0c00);
        assert_eq!(ClassicQuadTexturedGouraud::OFFSET_COLOR0_CMD, 4);
        assert_eq!(ClassicQuadTexturedGouraud::OFFSET_UV3, 48);
        assert_eq!(QuadTexturedGouraud::OFFSET_TEX_WINDOW, 4);
        assert_eq!(QuadTexturedGouraud::OFFSET_UV3, 52);
        assert_eq!(ClassicTriTexturedGouraud::BYTES, 40);
        assert_eq!(ClassicTriTextured::BYTES, 32);
        assert_eq!(QuadTextured::BYTES, 40);
        assert_eq!(TextureWindowPacket::BYTES, 8);
    }

    #[test]
    fn has_window_tells_which_packet_a_material_needs() {
        assert!(!material(TextureWindow::NONE).has_texture_window());
        assert!(material(TILE).has_texture_window());
        assert!(!material(TextureWindow::NONE)
            .textured_packet_material()
            .has_window());
        assert!(material(TILE)
            .textured_gouraud_packet_material()
            .has_window());
        assert_eq!(TextureWindowPacket::NONE.tex_window, NO_WINDOW_WORD);
    }
}
