//! `window-parity` -- the texture-window convention of `psx_gpu::prim::window`
//! draws the same pixels as the packets that carry GP0(E2) on every face.
//!
//! Each case draws one scene twice through an ordering table, the old way and
//! the new way, reads the 320x240 picture back over GP0(C0h) and compares FNV
//! hashes. The scenes:
//!
//! - each textured face kind alone: windowed packet with the `NONE` window
//!   against its compact form (`without_window`, `with_material`);
//! - each kind with a real tile window: old windowed packet against its
//!   window-scoped form;
//! - the leak case: a windowed face drawn first, then compact faces over a
//!   wider UV span. Old: every face states its window. New: window-scoped face,
//!   compact faces;
//! - the affine surface path: a raw-UV surface without a window in the old
//!   shape (reset, face, reset) against the new (reset, face), and a scene of
//!   windowed, compact and raw-UV surfaces after a window-scoped model face
//!   with `window_off_between_packets` off against on.
//!
//! Two controls must differ, or the harness could not see a leak at all: an
//! old windowed face with no restore followed by compact faces, and the same
//! before affine surfaces drawn with the convention on.
//!
//! Prints one line a case and ends with `window-parity: PASS` or
//! `window-parity: FAIL`.

#![no_std]
#![no_main]

extern crate psx_rt;

use psx_engine::affine_surface::{
    submit_surface_batch, AffineSurface, AffineVertex, SurfaceProfile,
    AFFINE_SPLIT_SCRATCH_VERTICES,
};
use psx_gpu::display::{DisplayConfig, Resolution, VideoMode};
use psx_gpu::material::{TextureMaterial, TextureWindow};
use psx_gpu::ot::OrderingTable;
use psx_gpu::prim::{
    ClassicQuadTexturedGouraud, ClassicTriTextured, ClassicTriTexturedGouraud, GpuPacket,
    QuadTextured, QuadTexturedGouraud, QuadTexturedMaterial, TriTextured, TriTexturedGouraud,
    WindowScopedQuadTextured, WindowScopedQuadTexturedGouraud, WindowScopedTriTextured,
    WindowScopedTriTexturedGouraud,
};
use psx_gpu::Gpu;
use psx_gte::math::{Mat3I16, Vec3I32};
use psx_gte::scene;
use psx_io::gpu as gpu_io;
use psx_rt::tty;
use psx_vram::{upload_16bpp, Clut, TextureDepth, TexturePage, VramRect};

const PAGE: TexturePage = TexturePage::new(640, 0, TextureDepth::Bit4);
const CLUT: Clut = Clut::new(0, 480);
/// A 32-texel tile at the page origin: UVs 0..63 repeat it twice each way.
const TILE: TextureWindow = TextureWindow::power_of_two_tile(0, 0, 32, 32);
const OT_SLOTS: usize = 2048;
const NONE_WORD: u32 = 0xe200_0000;

static mut OT: OrderingTable<OT_SLOTS> = OrderingTable::new();

/// One packet to link: slot, first word, payload words.
type Item = (usize, *mut u32, u8);

fn item<P: GpuPacket>(z: usize, packet: &mut P) -> Item {
    (z, (packet as *mut P).cast::<u32>(), P::WORDS)
}

fn material(window: TextureWindow) -> TextureMaterial {
    TextureMaterial::new(CLUT.uv_word(), PAGE.uv_word(0))
        .with_tint((128, 128, 128))
        .with_texture_window(window)
}

fn upload_texture() {
    // 64x64 4bpp texels, four to a halfword, so no two 8x8 blocks look alike.
    let mut pixels = [0u16; 16 * 64];
    for v in 0..64u32 {
        for u in 0..64u32 {
            let index = ((u >> 3) + (v >> 3) * 3 + (u ^ v)) & 15;
            pixels[(v * 16 + u / 4) as usize] |= (index as u16) << ((u % 4) * 4);
        }
    }
    upload_16bpp(VramRect::new(640, 0, 16, 64), &pixels);
    let mut clut = [0u16; 16];
    for (i, entry) in clut.iter_mut().enumerate() {
        // Never 0: that colour is transparent.
        *entry = ((i as u16 * 2 + 1) & 31) | ((31 - i as u16) << 5) | (((i as u16 * 7) & 31) << 10);
    }
    upload_16bpp(VramRect::new(0, 480, 16, 1), &clut);
}

fn fill_black() {
    gpu_io::wait_command_ready();
    gpu_io::write_command(0x0200_0000);
    gpu_io::write_command(0);
    gpu_io::write_command((240 << 16) | 320);
}

/// FNV-1a over the 320x240 picture, read back over GP0(C0h).
fn picture_hash() -> u32 {
    gpu_io::wait_command_ready();
    gpu_io::write_command(0xc000_0000);
    gpu_io::write_command(0);
    gpu_io::write_command((240 << 16) | 320);
    let mut hash = 0x811c_9dc5u32;
    let mut lit = 0u32;
    for _ in 0..(320 * 240 / 2) {
        let mut guard = 0u32;
        while gpu_io::status().bits() & (1 << 27) == 0 && guard < 100_000 {
            guard += 1;
        }
        let word = gpu_io::read_data();
        lit |= word;
        hash = (hash ^ (word & 0xffff)).wrapping_mul(0x0100_0193);
        hash = (hash ^ (word >> 16)).wrapping_mul(0x0100_0193);
    }
    // A blank picture would make every comparison pass: mark it.
    if lit == 0 {
        0
    } else {
        hash
    }
}

/// Clear, link `items` and the tagged stream `stream`, draw, hash.
fn draw(gpu: &mut Gpu, items: &[Item], stream: Option<(*mut u32, *mut u32)>) -> u32 {
    fill_black();
    // SAFETY: single-threaded; the table is only used here.
    let ot = unsafe { &mut *core::ptr::addr_of_mut!(OT) };
    let mut frame = ot.frame();
    for &(z, packet, words) in items {
        // SAFETY: every packet lives in the caller's frame until `draw` returns.
        unsafe { frame.add_raw(z, packet, words) };
    }
    if let Some((first, end)) = stream {
        // SAFETY: the affine writer staged complete packets with slots < 2048.
        unsafe { frame.add_tagged_packet_stream_unchecked(first, end) };
    }
    frame.submit(gpu.dma_mut());
    gpu.wait_idle();
    picture_hash()
}

struct Tally {
    failed: u32,
}

impl Tally {
    fn report(&mut self, name: &str, old: u32, new: u32, want_equal: bool) {
        let ok = old != 0 && new != 0 && ((old == new) == want_equal);
        tty::print(if ok { "ok   " } else { "FAIL " });
        tty::print(name);
        tty::print(" old=");
        tty::print_hex_u32(old);
        tty::print(" new=");
        tty::print_hex_u32(new);
        tty::println(if want_equal {
            " (must match)"
        } else {
            " (control, must differ)"
        });
        if !ok {
            self.failed += 1;
        }
    }
}

const Q: [(i16, i16); 4] = [(20, 20), (148, 20), (20, 148), (148, 148)];
const Q2: [(i16, i16); 4] = [(150, 30), (300, 40), (160, 200), (310, 220)];
const T: [(i16, i16); 3] = [(30, 160), (200, 150), (90, 235)];
const UV4: [(u8, u8); 4] = [(0, 0), (63, 0), (0, 63), (63, 63)];
const UV3: [(u8, u8); 3] = [(0, 0), (63, 8), (10, 63)];
const C4: [(u8, u8, u8); 4] = [
    (128, 128, 128),
    (90, 128, 160),
    (160, 100, 128),
    (128, 64, 200),
];
const C3: [(u8, u8, u8); 3] = [(128, 128, 128), (200, 90, 128), (100, 160, 64)];

fn single_faces(gpu: &mut Gpu, tally: &mut Tally) {
    for (window, label) in [(TextureWindow::NONE, "none"), (TILE, "tile")] {
        let m = material(window);
        let tiled = window != TextureWindow::NONE;

        let mut old = QuadTexturedGouraud::with_material(Q, UV4, C4, m);
        let a = draw(gpu, &[item(10, &mut old)], None);
        let compact = ClassicQuadTexturedGouraud::with_material(Q, UV4, C4, m);
        let b = if tiled {
            let mut p = WindowScopedQuadTexturedGouraud::new(window, &compact);
            draw(gpu, &[item(10, &mut p)], None)
        } else {
            let mut p = compact;
            draw(gpu, &[item(10, &mut p)], None)
        };
        tally.report(if tiled { "gt4 tile" } else { "gt4 none" }, a, b, true);

        let mut old = TriTexturedGouraud::with_material(T, UV3, C3, m);
        let a = draw(gpu, &[item(10, &mut old)], None);
        let compact = ClassicTriTexturedGouraud::without_window(&old);
        let b = if tiled {
            let mut p = WindowScopedTriTexturedGouraud::new(window, &compact);
            draw(gpu, &[item(10, &mut p)], None)
        } else {
            let mut p = compact;
            draw(gpu, &[item(10, &mut p)], None)
        };
        tally.report(if tiled { "gt3 tile" } else { "gt3 none" }, a, b, true);

        let mut old = TriTextured::with_material(T, UV3, m);
        let a = draw(gpu, &[item(10, &mut old)], None);
        let compact = ClassicTriTextured::with_material(T, UV3, m);
        let b = if tiled {
            let mut p = WindowScopedTriTextured::new(window, &compact);
            draw(gpu, &[item(10, &mut p)], None)
        } else {
            let mut p = compact;
            draw(gpu, &[item(10, &mut p)], None)
        };
        tally.report(if tiled { "ft3 tile" } else { "ft3 none" }, a, b, true);

        let mut old = QuadTexturedMaterial::with_material(Q2, UV4, m);
        let a = draw(gpu, &[item(10, &mut old)], None);
        let compact = QuadTextured::without_window(&old);
        let b = if tiled {
            let mut p = WindowScopedQuadTextured::new(window, &compact);
            draw(gpu, &[item(10, &mut p)], None)
        } else {
            let mut p = compact;
            draw(gpu, &[item(10, &mut p)], None)
        };
        tally.report(if tiled { "ft4 tile" } else { "ft4 none" }, a, b, true);
        let _ = label;
    }
}

/// A windowed face drawn first (far slot), then two unwindowed faces.
fn leak(gpu: &mut Gpu, tally: &mut Tally) {
    let tile = material(TILE);
    let open = material(TextureWindow::NONE);
    let mut old_first = QuadTexturedGouraud::with_material(Q, UV4, C4, tile);
    let mut old_second = QuadTexturedGouraud::with_material(Q2, UV4, C4, open);
    let mut old_third = TriTexturedGouraud::with_material(T, UV3, C3, open);
    let old = draw(
        gpu,
        &[
            item(100, &mut old_first),
            item(50, &mut old_second),
            item(20, &mut old_third),
        ],
        None,
    );

    let compact_first = ClassicQuadTexturedGouraud::with_material(Q, UV4, C4, tile);
    let mut new_first = WindowScopedQuadTexturedGouraud::new(TILE, &compact_first);
    let mut new_second = ClassicQuadTexturedGouraud::with_material(Q2, UV4, C4, open);
    let mut new_third = ClassicTriTexturedGouraud::with_material(T, UV3, C3, open);
    let new = draw(
        gpu,
        &[
            item(100, &mut new_first),
            item(50, &mut new_second),
            item(20, &mut new_third),
        ],
        None,
    );
    tally.report("leak: scoped window then compact faces", old, new, true);

    // Control: the old windowed face, no restore, then compact faces.
    let mut bad_first = QuadTexturedGouraud::with_material(Q, UV4, C4, tile);
    let mut bad_second = ClassicQuadTexturedGouraud::with_material(Q2, UV4, C4, open);
    let mut bad_third = ClassicTriTexturedGouraud::with_material(T, UV3, C3, open);
    let bad = draw(
        gpu,
        &[
            item(100, &mut bad_first),
            item(50, &mut bad_second),
            item(20, &mut bad_third),
        ],
        None,
    );
    tally.report(
        "leak control: unrestored window then compact faces",
        old,
        bad,
        false,
    );
}

const BATCH: usize = 4 + AFFINE_SPLIT_SCRATCH_VERTICES;

/// Four corners of a square centred at `x` (world units) at depth 1600.
fn square(x: i16, y: i16) -> [AffineVertex; BATCH] {
    let mut batch = [AffineVertex::default(); BATCH];
    let corners = [
        (-300, -300, 0, 0),
        (300, -300, 63, 0),
        (300, 300, 63, 63),
        (-300, 300, 0, 63),
    ];
    for (vertex, (dx, dy, u, v)) in batch.iter_mut().zip(corners) {
        vertex.position = [x + dx, y + dy, 1600];
        vertex.uv = [u, v];
        vertex.color = 0x0080_8080;
    }
    batch
}

fn surface(compact: bool, window: u32) -> AffineSurface {
    AffineSurface {
        first_vertex: 0,
        vertex_count: 4,
        tpage: PAGE.uv_word(0),
        clut: CLUT.uv_word(),
        uv_offset: [0, 0],
        compact: u8::from(compact),
        texture_window_word: window,
        color_command_word: 0x3400_0000,
    }
}

/// Write `surfaces` (each a square at its x) into `out`; return the end.
fn affine(
    out: &mut [u32],
    surfaces: &[(i16, i16, AffineSurface)],
    profile: SurfaceProfile,
) -> usize {
    let mut next = out.as_mut_ptr();
    for (x, y, s) in surfaces {
        let mut batch = square(*x, *y);
        // SAFETY: `batch` holds four vertices and the scratch slots; `out`
        // has room for every packet four squares can make.
        next =
            unsafe { submit_surface_batch(batch.as_mut_ptr(), 4, s, 1, next, profile) }.next_packet;
    }
    // SAFETY: both pointers lie in `out`.
    unsafe { next.offset_from(out.as_ptr()) as usize }
}

/// Rebuild the old shape: a packet that leads with a reset gets a reset after.
fn old_shape(from: &[u32], to: &mut [u32]) -> usize {
    let (mut i, mut o) = (0, 0);
    while i < from.len() {
        let words = (from[i] >> 24) as usize;
        let reset_led = from[i + 1] == NONE_WORD && (words == 10 || words == 13);
        to[o] = if reset_led {
            from[i] + (1 << 24)
        } else {
            from[i]
        };
        to[o + 1..o + 1 + words].copy_from_slice(&from[i + 1..i + 1 + words]);
        o += 1 + words;
        if reset_led {
            to[o] = NONE_WORD;
            o += 1;
        }
        i += 1 + words;
    }
    o
}

fn affine_cases(gpu: &mut Gpu, tally: &mut Tally) {
    scene::set_screen_offset(160 << 16, 120 << 16);
    scene::set_projection_plane(160);
    scene::set_average_z_weights(0x155, 0x100);
    scene::load_rotation(&Mat3I16::IDENTITY);
    scene::load_translation(Vec3I32::ZERO);
    let off = SurfaceProfile::THIRD_PERSON;
    let on = off.with_window_off_between_packets(true);

    // Raw UVs without a window: old shape against new.
    let mut new_words = [0u32; 512];
    let mut old_words = [0u32; 600];
    let raw = [
        (-500, 0, surface(false, NONE_WORD)),
        (500, 0, surface(false, NONE_WORD)),
    ];
    let n = affine(&mut new_words, &raw, off);
    let m = old_shape(&new_words[..n], &mut old_words);
    let range = |w: &mut [u32], len: usize| {
        let p = w.as_mut_ptr();
        (p, p.wrapping_add(len))
    };
    let old = draw(gpu, &[], Some(range(&mut old_words, m)));
    let new = draw(gpu, &[], Some(range(&mut new_words, n)));
    tally.report("affine raw-UV no window: two resets vs one", old, new, true);
    if m <= n {
        tally.failed += 1;
        tty::println("FAIL old shape has no extra reset: the case tested nothing");
    }

    // A window-scoped model face drawn first, then world surfaces.
    let mixed = [
        (-700, -300, surface(false, TILE.word())),
        (0, 0, surface(true, 0)),
        (700, 300, surface(false, NONE_WORD)),
    ];
    let model = ClassicQuadTexturedGouraud::with_material(Q, UV4, C4, material(TILE));
    let mut scoped = WindowScopedQuadTexturedGouraud::new(TILE, &model);
    let mut words_off = [0u32; 512];
    let mut words_on = [0u32; 512];
    let n_off = affine(&mut words_off, &mixed, off);
    let n_on = affine(&mut words_on, &mixed, on);
    let a = draw(
        gpu,
        &[item(2000, &mut scoped)],
        Some(range(&mut words_off, n_off)),
    );
    let mut scoped = WindowScopedQuadTexturedGouraud::new(TILE, &model);
    let b = draw(
        gpu,
        &[item(2000, &mut scoped)],
        Some(range(&mut words_on, n_on)),
    );
    tally.report(
        "affine scene: window_off_between_packets off vs on",
        a,
        b,
        true,
    );
    if n_on >= n_off {
        tally.failed += 1;
        tty::println("FAIL the convention saved no words: the case tested nothing");
    }

    // Control: an old windowed model face with no restore, convention on.
    let mut unrestored = QuadTexturedGouraud::with_material(Q, UV4, C4, material(TILE));
    let n_on = affine(&mut words_on, &mixed, on);
    let c = draw(
        gpu,
        &[item(2000, &mut unrestored)],
        Some(range(&mut words_on, n_on)),
    );
    tally.report(
        "affine control: unrestored model window, convention on",
        a,
        c,
        false,
    );
}

#[no_mangle]
fn main() {
    let Some(peripherals) = psx_rt::Peripherals::take() else {
        return;
    };
    let mut gpu = Gpu::new(
        peripherals.gpu_dma,
        DisplayConfig::new(VideoMode::Ntsc, Resolution::R320X240),
    );
    gpu.set_draw_area((0, 0), (319, 239));
    gpu.set_draw_offset((0, 0));
    upload_texture();
    let mut tally = Tally { failed: 0 };
    single_faces(&mut gpu, &mut tally);
    leak(&mut gpu, &mut tally);
    affine_cases(&mut gpu, &mut tally);
    tty::println(if tally.failed == 0 {
        "window-parity: PASS"
    } else {
        "window-parity: FAIL"
    });
    loop {
        psx_rt::interrupts::wait_vblank();
    }
}
