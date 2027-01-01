//! The command list of one picture: packets in a few layers, the farthest drawn first.

/// Words of one side's list. The scene's fullest picture is well under it; past it packets are
/// left out.
const WORDS: usize = 10 * 1024 + 512;
/// Layers.
pub const LAYERS: usize = 8;
const END: u32 = 0x00ff_ffff;

/// GP0(E1h) with dithering on and the additive blend.
pub const ADD: u32 = 0xe100_0000 | 1 << 9 | 1 << 5;
/// GP0(E1h) with dithering on.
pub const PLAIN: u32 = 0xe100_0000 | 1 << 9;
/// Polygon commands (GP0): four corners, by shading, texture and blend.
pub const G4: u32 = 0x3800_0000;
pub const G4_BLEND: u32 = 0x3a00_0000;
pub const F4_BLEND: u32 = 0x2a00_0000;
pub const GT4_BLEND: u32 = 0x3e00_0000;

#[inline(always)]
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.list.xy"
)]
pub const fn xy(x: i32, y: i32) -> u32 {
    (x as u32 & 0xffff) | (y as u32) << 16
}
#[inline(always)]
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.list.rgb"
)]
pub const fn rgb(r: i32, g: i32, b: i32) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}
/// `t` from `a` to `b` as 0 to 256, held outside.
#[inline(always)]
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.list.span"
)]
pub fn span(t: i32, a: i32, b: i32) -> i32 {
    ((t - a) * 256 / (b - a)).clamp(0, 256)
}
/// The same, eased at both ends.
#[inline(always)]
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.list.smooth"
)]
pub fn smooth(t: i32, a: i32, b: i32) -> i32 {
    let u = span(t, a, b);
    (((u * u) >> 8) * (768 - 2 * u)) >> 8
}

/// One side: its packets and the head of each layer.
#[repr(C)]
pub struct Side {
    words: [u32; WORDS],
    heads: [u32; LAYERS + 1],
}

impl Side {
    /// Where the GPU starts: the farthest layer.
    #[cfg_attr(
        target_arch = "mips",
        link_section = ".text.boot_inner.psx_intro.list.head"
    )]
    pub fn head(&self) -> *const u32 {
        &raw const self.heads[LAYERS]
    }
}

pub struct List<'a> {
    side: &'a mut Side,
    pub at: usize,
    pub packets: u16,
}

impl<'a> List<'a> {
    /// An empty list in `side`, which the GPU must have finished with.
    #[cfg_attr(
        target_arch = "mips",
        link_section = ".text.boot_inner.psx_intro.list.new"
    )]
    pub fn new(side: &'a mut Side) -> Self {
        side.heads[0] = END;
        for i in 1..=LAYERS {
            side.heads[i] = &raw const side.heads[i - 1] as u32 & END;
        }
        Self {
            side,
            at: 0,
            packets: 0,
        }
    }

    /// Room for a packet of `n` words in `layer`, linked in, for the caller to fill. Within a
    /// layer the last one added is drawn first.
    #[inline(always)]
    #[cfg_attr(
        target_arch = "mips",
        link_section = ".text.boot_inner.psx_intro.list.room"
    )]
    pub fn room(&mut self, layer: usize, n: usize) -> Option<*mut u32> {
        if self.at + n + 1 > WORDS || layer > LAYERS {
            return None;
        }
        // SAFETY: the room and the layer were checked.
        unsafe {
            let p = self.side.words.as_mut_ptr().add(self.at);
            let head = self.side.heads.as_mut_ptr().add(layer);
            *p = (n as u32) << 24 | *head;
            *head = p as u32 & END;
            self.at += n + 1;
            self.packets += 1;
            Some(p.add(1))
        }
    }

    #[cfg_attr(
        target_arch = "mips",
        link_section = ".text.boot_inner.psx_intro.list.add"
    )]
    pub fn add<const N: usize>(&mut self, layer: usize, words: [u32; N]) {
        if let Some(p) = self.room(layer, N) {
            for (i, w) in words.into_iter().enumerate() {
                // SAFETY: room for `N` words.
                unsafe { *p.add(i) = w };
            }
        }
    }
}
