//! Debug/status overlays for editor-playtest.
//!
//! Cooked UI scenes are rendered by the engine's scene-state UI pass. This
//! module keeps only diagnostic overlays the playtest still draws directly.

use super::*;
use psx_engine::ui::{
    draw_expanding_message_panel_styled, draw_interaction_prompt_panel_styled,
    draw_item_acquired_panel_styled, draw_message_panel_styled, PanelStyle,
};
pub(crate) use psx_engine::ui::{MessagePageMeta, MessagePanelVariant};

/// Apply the six-step demo-disc brightness control as a native PS1 blend over
/// the composed frame. This costs two flat triangles and no VRAM. Level one
/// matches the old level three, level four is the authored image, and the top
/// two levels lift the image above neutral.
pub(crate) fn draw_brightness_overlay(gpu: &mut Gpu, level: u8) {
    let (amount, blend_mode) = match level.clamp(1, BRIGHTNESS_LEVELS) {
        1 => (24, BlendMode::Subtract),
        2 => (14, BlendMode::Subtract),
        3 => (6, BlendMode::Subtract),
        4 => (0, BlendMode::Opaque),
        5 => (6, BlendMode::Add),
        _ => (14, BlendMode::Add),
    };
    if amount == 0 {
        return;
    }
    // Level four (the only opaque blend) has amount 0 and returned above, so
    // both triangles are translucent.
    let material = TextureMaterial::blended(0, 0, (amount, amount, amount), blend_mode);
    gpu.set_draw_mode(material);
    gpu.draw(
        &TriFlat::new(
            [(0, 0), (SCREEN_W, 0), (0, SCREEN_H)],
            amount,
            amount,
            amount,
        )
        .translucent(),
    );
    gpu.set_draw_mode(material);
    gpu.draw(
        &TriFlat::new(
            [(SCREEN_W, 0), (0, SCREEN_H), (SCREEN_W, SCREEN_H)],
            amount,
            amount,
            amount,
        )
        .translucent(),
    );
}

/// Animated proximity prompt. `prompt` is the action verb; the shared engine
/// chrome adds the matching Cross icon.
pub(crate) fn draw_interaction_prompt_animated(
    gpu: &mut Gpu,
    font: &FontAtlas,
    prompt: &str,
    frame: u16,
    cross_prompt: Option<UiTextureSlot>,
) {
    draw_interaction_prompt_panel_styled(
        PanelStyle::Cockpit,
        gpu,
        font,
        prompt,
        frame,
        cross_prompt,
    );
}

pub(crate) fn draw_interactable_message(
    gpu: &mut Gpu,
    font: &FontAtlas,
    _title: &str,
    body: &str,
    typewriter_frame: u16,
    cross_prompt: Option<UiTextureSlot>,
) {
    draw_message_page(
        gpu,
        font,
        body,
        MessagePanelVariant::PointOfInterest,
        MessagePageMeta::new(0, 1),
        0,
        typewriter_frame,
        cross_prompt,
    );
}

/// Shared POI/world-message bridge used by the playtest state machine.
pub(crate) fn draw_message_page(
    gpu: &mut Gpu,
    font: &FontAtlas,
    page_text: &str,
    variant: MessagePanelVariant,
    page: MessagePageMeta,
    frame: u16,
    typewriter_frame: u16,
    cross_prompt: Option<UiTextureSlot>,
) {
    draw_message_panel_styled(
        PanelStyle::Cockpit,
        gpu,
        font,
        page_text,
        variant,
        page,
        frame,
        typewriter_frame,
        cross_prompt,
        crate::loc::dismiss_action(),
    );
}

/// POI-only presentation bridge that visibly morphs the active interaction
/// prompt into the first message page.
pub(crate) fn draw_expanding_poi_message(
    gpu: &mut Gpu,
    font: &FontAtlas,
    action: &str,
    page_text: &str,
    page: MessagePageMeta,
    frame: u16,
    transition_frame: u16,
    typewriter_frame: u16,
    cross_prompt: Option<UiTextureSlot>,
) {
    draw_expanding_message_panel_styled(
        PanelStyle::Cockpit,
        gpu,
        font,
        action,
        page_text,
        page,
        frame,
        transition_frame,
        typewriter_frame,
        cross_prompt,
        crate::loc::dismiss_action(),
    );
}

pub(crate) fn draw_acquired_module(
    gpu: &mut Gpu,
    font: &FontAtlas,
    item_name: &str,
    frame: u16,
    transition_frame: u16,
    typewriter_frame: u16,
    cross_prompt: Option<UiTextureSlot>,
) {
    draw_item_acquired_panel_styled(
        PanelStyle::Cockpit,
        gpu,
        font,
        item_name,
        frame,
        transition_frame,
        typewriter_frame,
        cross_prompt,
        crate::loc::item_acquired_prefix(),
        crate::loc::dismiss_action(),
    );
}

/// Hardware-ratification overlay (burn builds only): presented frames
/// per second and the worst inter-frame gap in vblanks over the last
/// second, top-right. The emulator does not model GPU draw time, so
/// silicon framerate is the only true measurement; this makes it
/// readable from a console photo. 30 fps steady shows "30 W2".
#[cfg(feature = "fps-overlay")]
pub(crate) fn draw_fps_overlay(gpu: &mut Gpu, font: &FontAtlas, fps: u8, worst_gap_vblanks: u8) {
    let mut buf = [0u8; 8];
    let mut len = 0usize;
    push_u8_decimal(&mut buf, &mut len, fps);
    buf[len] = b' ';
    len += 1;
    buf[len] = b'W';
    len += 1;
    push_u8_decimal(&mut buf, &mut len, worst_gap_vblanks);
    let Ok(text) = core::str::from_utf8(&buf[..len]) else {
        return;
    };
    let width = font.text_width(text) as i16;
    let x = SCREEN_W - 8 - width;
    draw_rect(gpu, x - 3, 6, width + 6, 12, (10, 12, 16));
    font.draw_text(x, 8, text, (170, 255, 190));
}

#[cfg(feature = "fps-overlay")]
fn push_u8_decimal(buf: &mut [u8; 8], len: &mut usize, value: u8) {
    if value >= 100 {
        buf[*len] = b'0' + value / 100;
        *len += 1;
    }
    if value >= 10 {
        buf[*len] = b'0' + (value / 10) % 10;
        *len += 1;
    }
    buf[*len] = b'0' + value % 10;
    *len += 1;
}

/// DIAGNOSTIC (vertex-explosion probe, not for release): the controlled
/// fixed-pose diff (IMG_6161-6165) showed the stretch is HORIZONTAL -- only
/// the projected X widens on hardware, while depth/Y/projection match the
/// emulator. So the view-space X is computed wider on hardware. This overlay
/// shows the view-space X EXTENT (min..max) per skinning stage to find which
/// step widens it:
///   AX = primary-joint transform view-space X
///   BX = secondary-joint transform view-space X (AFTER the GTE matrix reload)
///   LX = blended (lerp) view-space X
///   SX = projected screen X range (the symptom), O = verts off hw bounds
/// Whichever of AX/BX/LX widens on hardware vs the emulator is the culprit.
/// Reads + RESETS the per-frame accumulator.
#[cfg(feature = "vert-debug-overlay")]
pub(crate) fn draw_player_vert_debug(font: &FontAtlas) {
    use psx_engine::render3d::player_vert_debug as vdbg;
    let b = vdbg::get();

    // No blended verts observed this frame (model culled / not yet rendered):
    // the accumulator still holds its i32::MAX/MIN sentinels, which would
    // photograph as plausible-looking garbage. Say so explicitly instead.
    if b.total == 0 {
        font.draw_text(8, 44, "NO VERTS", (255, 90, 90));
        vdbg::reset();
        return;
    }

    // ALL-STAGES capture, auto-cycling pages (~3 s each at 30 Hz render).
    // The pose is static while photographing, so each page shows the same
    // worst vertex; one photo per page = the full chain for offline replay
    // through the console-exact GTE core.
    let page = unsafe {
        PAGE_TICKS = PAGE_TICKS.wrapping_add(1);
        (PAGE_TICKS / 90) % 4
    };
    // Header carries the latch score: identical SC on every photographed
    // page proves all pages show the same latched event.
    let mut hdr = DbgLine::new();
    hdr.s(b"P");
    hdr.i(page as i32 + 1);
    hdr.s(b"/4 SC ");
    hdr.i(vdbg::snapshot().score);
    font.draw_text(216, 44, hdr.text(), (255, 255, 255));

    match page {
        0 => draw_vdbg_extents(font, &b),
        1 => draw_vdbg_vertex_page(font),
        2 => draw_vdbg_matrices_page(font),
        _ => draw_vdbg_compose_inputs_page(font),
    }

    vdbg::reset();
}

#[cfg(feature = "vert-debug-overlay")]
static mut PAGE_TICKS: u32 = 0;

/// Page 1: the original per-stage view-space X extents (kept so the new
/// burn stays comparable with the IMG_6161-6172 rounds).
#[cfg(feature = "vert-debug-overlay")]
fn draw_vdbg_extents(font: &FontAtlas, b: &psx_engine::render3d::player_vert_debug::Bounds) {
    // The stretch is HORIZONTAL, so we show the view-space X EXTENT
    // (min..max) per skinning stage -- the stage whose X widens on hardware
    // vs the emulator is the bug. AX = primary joint, BX = secondary joint
    // after the GTE matrix reload, LX = blended (lerp). SX = projected.
    let mut l1 = DbgLine::new();
    l1.s(b"AX ");
    l1.i(b.ax_min);
    l1.s(b"..");
    l1.i(b.ax_max);
    font.draw_text(8, 44, l1.text(), (255, 232, 120));

    let mut l2 = DbgLine::new();
    l2.s(b"BX ");
    l2.i(b.bx_min);
    l2.s(b"..");
    l2.i(b.bx_max);
    font.draw_text(8, 56, l2.text(), (255, 200, 120));

    let mut l3 = DbgLine::new();
    l3.s(b"LX ");
    l3.i(b.lx_min);
    l3.s(b"..");
    l3.i(b.lx_max);
    font.draw_text(8, 68, l3.text(), (255, 170, 120));

    let mut l4 = DbgLine::new();
    l4.s(b"SX ");
    l4.i(b.scr_min_x as i32);
    l4.s(b"..");
    l4.i(b.scr_max_x as i32);
    l4.s(b" O ");
    l4.i(b.oob as i32);
    font.draw_text(8, 80, l4.text(), (160, 230, 255));

    // ALL-path projected X (blended + single-bone batch + remainder), from
    // the model pass accumulator. SX above covers only the blended verts;
    // PX wider than SX on hardware = the single-bone paths widen too.
    let mut l5 = DbgLine::new();
    l5.s(b"PX ");
    l5.i(b.px_min as i32);
    l5.s(b"..");
    l5.i(b.px_max as i32);
    font.draw_text(8, 92, l5.text(), (120, 255, 220));
}

/// Page 2: worst vertex identity + every stage OUTPUT in hex. Offline:
/// va =? MVMVA(rot0, tr0, pos), vb =? MVMVA(rot1, tr1, pos),
/// vl =? lerp(va, vb, blend), (sx, sy) =? RTPS(vl).
#[cfg(feature = "vert-debug-overlay")]
fn draw_vdbg_vertex_page(font: &FontAtlas) {
    use psx_engine::render3d::player_vert_debug as vdbg;
    let s = vdbg::snapshot();
    if !s.valid {
        font.draw_text(8, 44, "NO SNAP", (255, 90, 90));
        return;
    }
    let mut l = DbgLine::new();
    l.s(b"V ");
    l.x16(s.pos.x as u16);
    l.b(b' ');
    l.x16(s.pos.y as u16);
    l.b(b' ');
    l.x16(s.pos.z as u16);
    l.s(b" J");
    l.i(s.j0 as i32);
    l.b(b'/');
    l.i(s.j1 as i32);
    l.s(b" W");
    l.i(s.blend as i32);
    font.draw_text(8, 44, l.text(), (255, 255, 160));
    draw_hex3(font, 56, b"VA", &s.va, (255, 232, 120));
    draw_hex3(font, 68, b"VB", &s.vb, (255, 200, 120));
    draw_hex3(font, 80, b"VL", &s.vl, (255, 170, 120));
    let mut l5 = DbgLine::new();
    l5.s(b"SXY ");
    l5.x16(s.sx as u16);
    l5.b(b' ');
    l5.x16(s.sy as u16);
    l5.s(b" FLG ");
    l5.x32(s.flag);
    font.draw_text(8, 92, l5.text(), (160, 230, 255));
}

/// Page 3: the matrices exactly as CTC2'd for the worst vertex (primary on
/// the left column block, secondary below) + view-space translations.
#[cfg(feature = "vert-debug-overlay")]
fn draw_vdbg_matrices_page(font: &FontAtlas) {
    use psx_engine::render3d::player_vert_debug as vdbg;
    let s = vdbg::snapshot();
    if !s.valid {
        font.draw_text(8, 44, "NO SNAP", (255, 90, 90));
        return;
    }
    draw_mat3(font, 44, b"R0", &s.rot0.m, (255, 232, 120));
    draw_hex3(font, 80, b"T0", &s.tr0, (255, 232, 120));
    draw_mat3(font, 92, b"R1", &s.rot1.m, (255, 200, 120));
    draw_hex3(font, 128, b"T1", &s.tr1, (255, 200, 120));
}

/// Page 4: the GTE compose INPUTS for the worst vertex's two joints:
/// shared view*instance matrix, then each joint's model/pose matrix and
/// pose translation. Offline: rot0 =? compose(VI, M0), rot1 =? compose(VI, M1).
#[cfg(feature = "vert-debug-overlay")]
fn draw_vdbg_compose_inputs_page(font: &FontAtlas) {
    use psx_engine::render3d::player_vert_debug as vdbg;
    let s = vdbg::snapshot();
    if !s.valid {
        font.draw_text(8, 44, "NO SNAP", (255, 90, 90));
        return;
    }
    draw_mat3(font, 44, b"VI", &s.vi.m, (160, 230, 255));
    if s.m0.valid {
        draw_mat3(font, 80, b"M0", &s.m0.model.m, (255, 232, 120));
        let pt0 = [
            s.m0.ptrans.x as i32,
            s.m0.ptrans.y as i32,
            s.m0.ptrans.z as i32,
        ];
        draw_hex3(font, 116, b"P0", &pt0, (255, 232, 120));
    } else {
        font.draw_text(8, 80, "M0 MISSING", (255, 90, 90));
    }
    if s.m1.valid {
        draw_mat3(font, 128, b"M1", &s.m1.model.m, (255, 200, 120));
        let pt1 = [
            s.m1.ptrans.x as i32,
            s.m1.ptrans.y as i32,
            s.m1.ptrans.z as i32,
        ];
        draw_hex3(font, 164, b"P1", &pt1, (255, 200, 120));
    } else {
        font.draw_text(8, 128, "M1 MISSING", (255, 90, 90));
    }
}

/// One labelled row of three 32-bit hex values.
#[cfg(feature = "vert-debug-overlay")]
fn draw_hex3(font: &FontAtlas, y: i16, label: &[u8], v: &[i32; 3], color: (u8, u8, u8)) {
    let mut l = DbgLine::new();
    l.s(label);
    l.b(b' ');
    l.x32(v[0] as u32);
    l.b(b' ');
    l.x32(v[1] as u32);
    l.b(b' ');
    l.x32(v[2] as u32);
    font.draw_text(8, y, l.text(), color);
}

/// A 3x3 i16 matrix as three rows of three 16-bit hex values.
#[cfg(feature = "vert-debug-overlay")]
fn draw_mat3(font: &FontAtlas, y: i16, label: &[u8], m: &[[i16; 3]; 3], color: (u8, u8, u8)) {
    for (row, values) in m.iter().enumerate() {
        let mut l = DbgLine::new();
        l.s(label);
        l.i(row as i32);
        l.b(b' ');
        l.x16(values[0] as u16);
        l.b(b' ');
        l.x16(values[1] as u16);
        l.b(b' ');
        l.x16(values[2] as u16);
        font.draw_text(8, y + (row as i16) * 12, l.text(), color);
    }
}

/// Tiny stack-buffer line builder for the diagnostic overlay (no_std, no alloc).
#[cfg(feature = "vert-debug-overlay")]
struct DbgLine {
    buf: [u8; 48],
    len: usize,
}

#[cfg(feature = "vert-debug-overlay")]
impl DbgLine {
    fn new() -> Self {
        Self {
            buf: [0; 48],
            len: 0,
        }
    }
    fn b(&mut self, c: u8) {
        if self.len < self.buf.len() {
            self.buf[self.len] = c;
            self.len += 1;
        }
    }
    fn s(&mut self, t: &[u8]) {
        for &c in t {
            self.b(c);
        }
    }
    fn i(&mut self, v: i32) {
        if v < 0 {
            self.b(b'-');
        }
        let mut n = v.unsigned_abs();
        let mut tmp = [0u8; 10];
        let mut t = 0;
        loop {
            tmp[t] = b'0' + (n % 10) as u8;
            t += 1;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        while t > 0 {
            t -= 1;
            self.b(tmp[t]);
        }
    }
    fn x16(&mut self, v: u16) {
        self.hex(v as u32, 4);
    }
    fn x32(&mut self, v: u32) {
        self.hex(v, 8);
    }
    fn hex(&mut self, v: u32, digits: u32) {
        let mut d = digits;
        while d > 0 {
            d -= 1;
            let nibble = ((v >> (d * 4)) & 0xF) as u8;
            self.b(if nibble < 10 {
                b'0' + nibble
            } else {
                b'A' + nibble - 10
            });
        }
    }
    fn text(&self) -> &str {
        // SAFETY: only ASCII digits/letters/punctuation pushed above.
        unsafe { core::str::from_utf8_unchecked(&self.buf[..self.len]) }
    }
}

#[inline(never)]
pub(super) fn draw_rect(
    gpu: &mut Gpu,
    x: i16,
    y: i16,
    width: i16,
    height: i16,
    color: (u8, u8, u8),
) {
    if width <= 0 || height <= 0 {
        return;
    }
    gpu.draw(&QuadFlat::new(
        [
            (x, y),
            (x + width, y),
            (x, y + height),
            (x + width, y + height),
        ],
        color.0,
        color.1,
        color.2,
    ));
}

pub(crate) fn draw_enemy_vitality_hud(
    gpu: &mut Gpu,
    _font: &FontAtlas,
    left_x: i16,
    top_y: i16,
    stance: VitalityChannelId,
    hp: u16,
    en: u16,
) {
    target_rails(gpu, left_x, top_y, stance, hp, en);
}

pub(super) fn target_rails(
    gpu: &mut Gpu,
    x: i16,
    y: i16,
    stance: VitalityChannelId,
    hp: u16,
    en: u16,
) {
    let color = if stance == VitalityChannelId::One {
        (255, 158, 76)
    } else {
        (78, 243, 232)
    };
    let ink = (6, 14, 22);
    draw_rect(gpu, x - 1, y - 1, 48, 7, ink);
    draw_rect(gpu, x, y, 46, 2, (70, 82, 98));
    draw_rect(
        gpu,
        x,
        y,
        (i32::from(hp.min(4096)) * 46 + 4095 >> 12) as i16,
        2,
        color,
    );
    draw_rect(
        gpu,
        x,
        y + 4,
        (i32::from(en.min(4096)) * 46 + 4095 >> 12) as i16,
        1,
        (219, 238, 246),
    );
    for dx in [11, 23, 35] {
        draw_rect(gpu, x + dx, y, 1, 2, ink);
    }
    draw_rect(gpu, x - 4, y - 1, 2, 6, color);
}

pub(crate) fn draw_opening_skip(gpu: &mut Gpu, font: &FontAtlas, progress: u8) {
    font.draw_text(192, 216, "HOLD X TO SKIP", (180, 195, 190));
    draw_rect(gpu, 192, 229, 112, 2, (38, 51, 48));
    draw_rect(
        gpu,
        192,
        229,
        i16::from(progress) * 112 / 30,
        2,
        (156, 219, 207),
    );
}

/// Dim the composed framebuffer rather than clipping dark colours with subtraction.
/// Exact 1:1 texture coordinates make the read/write pass safe within each pixel;
/// clear the texture cache before sampling this frame's newly drawn image.
pub(crate) fn draw_opening_fade(gpu: &mut Gpu, fb: &DoubleBuffer, amount: u8) {
    use psx_io::gpu::{wait_command_ready, write_command};
    if amount == 0 {
        return;
    }
    if amount == 255 {
        gpu.draw(&QuadFlat::new(
            [(0, 0), (SCREEN_W, 0), (0, SCREEN_H), (SCREEN_W, SCREEN_H)],
            0,
            0,
            0,
        ));
        return;
    }
    let tint = ((255 - u16::from(amount)) * 128 / 255) as u8;
    wait_command_ready();
    write_command(0x0100_0000); // Clear GPU texture cache after world rendering.
    let base_y = fb.draw_origin().1;
    let (fb_width, fb_height) = fb.size();
    let mut y = 0u16;
    while y < fb_height {
        let source_y = base_y + y;
        let v = (source_y & 255) as u8;
        let h = (fb_height - y).min(128).min(255 - u16::from(v));
        let row_height = h.max(1);
        let mut x = 0u16;
        while x < fb_width {
            let w = (fb_width - x).min(128);
            let tpage = (x / 64) | ((source_y / 256) << 4) | (2 << 7);
            let material = TextureMaterial::opaque(0, tpage, (tint, tint, tint)).with_dither(true);
            gpu.set_draw_mode(material);
            if h == 0 {
                gpu.set_draw_mode(material);
                gpu.draw(&Sprite::with_material(
                    x as i16,
                    y as i16,
                    w,
                    1,
                    (0, v),
                    material,
                ));
            } else {
                gpu.draw(&QuadTexturedMaterial::with_material(
                    [
                        (x as i16, y as i16),
                        ((x + w) as i16, y as i16),
                        (x as i16, (y + h) as i16),
                        ((x + w) as i16, (y + h) as i16),
                    ],
                    [
                        (0, v),
                        (w as u8, v),
                        (0, v + h as u8),
                        (w as u8, v + h as u8),
                    ],
                    material,
                ));
            }
            x += w;
        }
        y += row_height;
    }
}

/// Six one-second sections. Keep a lit pixel until the actual detach tick.
fn tether_width(ticks: u16) -> i16 {
    use psx_game_runtime::combat_flow::AIR_TICKS;
    (u32::from(ticks.min(AIR_TICKS)) * 108).div_ceil(u32::from(AIR_TICKS)) as i16
}

/// Below the heading scale only while latched. Match the hook prompt's dark
/// backing so the button remains legible against the lit arch.
pub(crate) fn draw_tether_meter(
    gpu: &mut Gpu,
    font: &FontAtlas,
    ticks_left: u16,
    blade: bool,
    charged: bool,
) {
    let (light, shade) = if ticks_left < 120 {
        ((255, 216, 144), (224, 80, 32))
    } else {
        ((184, 255, 248), (32, 168, 176))
    };
    let ink = (8, 22, 30);
    let width = tether_width(ticks_left);
    draw_rect(gpu, 12, 43, 110, 5, ink);
    draw_rect(gpu, 13, 44, width, 3, shade);
    draw_rect(gpu, 13, 44, width, 1, light);
    for x in [30, 48, 66, 84, 102] {
        draw_rect(gpu, x, 44, 1, 3, ink);
    }

    // Circle is the same input as evade. A hollow ring distinguishes the
    // control from a filled ammunition pip, even on a monochrome display.
    let label = loc::tr("ui.prompt.release", "RELEASE");
    draw_rect(gpu, 12, 48, font.text_width(label) as i16 + 16, 12, ink);
    let red = (255, 112, 96);
    for y in [50, 57] {
        draw_rect(gpu, 17, y, 4, 1, red);
    }
    for x in [15, 22] {
        draw_rect(gpu, x, 52, 1, 4, red);
    }
    for x in [16, 21] {
        for y in [51, 56] {
            draw_rect(gpu, x, y, 1, 1, red);
        }
    }
    font.draw_text(25, 50, label, (216, 240, 248));
    if blade {
        let cut = if charged {
            loc::tr("ui.arch.critical", "R2 CRIT")
        } else {
            loc::tr("ui.arch.cut", "R2 DROP")
        };
        let x = 32 + font.text_width(label) as i16;
        draw_rect(gpu, x - 3, 48, font.text_width(cut) as i16 + 6, 12, ink);
        font.draw_text(
            x,
            50,
            cut,
            if charged {
                (255, 218, 120)
            } else {
                (128, 228, 212)
            },
        );
    }
}

#[test]
fn tether_tracks_the_air_allowance_in_seconds() {
    use psx_game_runtime::combat_flow::AIR_TICKS;
    assert_eq!(tether_width(0), 0);
    assert_eq!(tether_width(1), 1);
    for seconds in 1..=6 {
        assert_eq!(tether_width(seconds * 60), seconds as i16 * 18);
    }
    assert_eq!(tether_width(AIR_TICKS), 108);
    assert_eq!(tether_width(u16::MAX), 108);
}
