//! Native 320x240 flight instruments. One indexed texture, one draw mode,
//! one DMA tag per frame. A single draw list fits in the PS1 tag length.
use psx_gpu::material::TextureMaterial;
use psx_vram::TexturePage;

pub const ATLAS_HW_W: usize = 16;
pub const ATLAS_H: usize = 36;
pub const CLUT_COUNT: usize = 1;
pub struct HudVram {
    pub page: TexturePage,
    pub atlas_u: u8,
    pub atlas_v: u8,
    pub clut_words: [u16; CLUT_COUNT],
}
const fn rgb(c: u32) -> u16 {
    (((c >> 19) & 31) | ((c >> 6) & 992) | ((c << 7) & 31744)) as u16
}
pub static CLUTS: [u16; 16] = [
    0,
    rgb(0x040c14),
    rgb(0x10372a),
    rgb(0x245843),
    rgb(0x76c9cb),
    rgb(0xd8ffff),
    rgb(0x9bfff4),
    rgb(0x53b084),
    rgb(0x55fef4),
    rgb(0xda7032),
    rgb(0xff553c),
    rgb(0xffeee0),
    rgb(0x7ec4db),
    0,
    0,
    0,
];
type Sheet = [u16; ATLAS_HW_W * ATLAS_H];

const fn dot(a: &mut Sheet, x: usize, y: usize, c: u16) {
    let k = y * 16 + x / 4;
    let shift = (x % 4) * 4;
    a[k] = (a[k] & !(15 << shift)) | (c << shift);
}
// 4x5 square-cut lettering. Labels are baked as complete sprites.
const fn label(a: &mut Sheet, x: usize, y: usize, s: &[u8], color: u16) {
    // Keep the counters of small letters legible over pale deck panels.
    // Bake the ink into the sprite to avoid a second draw per label.
    let width = s.len() * 5 - 1;
    let mut pixel = 0;
    while pixel < width * 6 {
        dot(a, x + pixel % width, y + pixel / width, 1);
        pixel += 1;
    }
    let mut j = 0;
    while j < s.len() {
        let rows = match s[j] {
            b'A' => 0x699f9,
            b'B' => 0xe9e9e,
            b'C' => 0x78887,
            b'D' => 0xe999e,
            b'E' => 0xf8e8f,
            b'G' => 0x78b97,
            b'H' => 0x99f99,
            b'I' => 0x72227,
            b'K' => 0x9aca9,
            b'L' => 0x8888f,
            b'M' => 0x9ff99,
            b'N' => 0x9db99,
            b'O' => 0x69996,
            b'P' => 0xe9e88,
            b'R' => 0xe9ea9,
            b'S' => 0x7861e,
            b'T' => 0x72222,
            b'U' => 0x99996,
            b'W' => 0x999f6,
            b'Z' => 0xf124f,
            _ => 0,
        };
        let mut i = 0;
        while i < 20 {
            if rows & (1 << (19 - i)) != 0 {
                let xx = x + j * 5 + i % 4;
                let yy = y + i / 4;
                dot(a, xx, yy, color);
            }
            i += 1;
        }
        j += 1;
    }
}
pub static ATLAS: Sheet = {
    let mut a = [0; ATLAS_HW_W * ATLAS_H];
    let digits = [
        [14, 17, 19, 21, 25, 17, 14],
        [4, 12, 4, 4, 4, 4, 14],
        [30, 1, 1, 14, 16, 16, 31],
        [30, 1, 1, 14, 1, 1, 30],
        [2, 6, 10, 18, 31, 2, 2],
        [31, 16, 16, 30, 1, 1, 30],
        [14, 16, 16, 30, 17, 17, 14],
        [31, 1, 2, 4, 8, 8, 8],
        [14, 17, 17, 14, 17, 17, 14],
        [14, 17, 17, 15, 1, 1, 14],
    ];
    let mut pixel = 0;
    while pixel < 60 * 8 {
        dot(&mut a, pixel % 60, pixel / 60, 1);
        pixel += 1;
    }
    let mut d = 0;
    while d < 10 {
        let mut y = 0;
        while y < 7 {
            let mut x = 0;
            while x < 5 {
                if digits[d][y] & (16 >> x) != 0 {
                    let u = 6 * d + x + if y < 3 { 1 } else { 0 };
                    dot(&mut a, u, y, 5);
                }
                x += 1;
            }
            y += 1;
        }
        d += 1;
    }
    label(&mut a, 0, 9, b"HORIZON", 8);
    label(&mut a, 0, 16, b"ZENITH", 6);
    label(&mut a, 40, 9, b"HP", 6);
    label(&mut a, 40, 16, b"EN", 8);
    label(&mut a, 0, 23, b"BLADE", 5);
    label(&mut a, 32, 23, b"BOLT", 5);
    label(&mut a, 0, 30, b"LOCK", 10);
    label(&mut a, 20, 30, b"AIM", 6);
    label(&mut a, 36, 30, b"LINK", 6);
    // Hatching fills the counter when the blade is active.
    let mut i = 0;
    while i < 12 {
        let mut k = 0;
        while k < 6 {
            if (i + k / 2) % 4 < 2 {
                dot(&mut a, 52 + i, 9 + k, 4);
            } else {
                dot(&mut a, 52 + i, 9 + k, 1);
            }
            k += 1;
        }
        i += 1;
    }
    a
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct State {
    pub hp: u16,
    pub en: u16,
    pub shots: u16,
    pub zenith: bool,
    pub charge: u16,
    pub flash: bool,
    pub status: u8,
}
#[repr(C, align(4))]
pub struct Panel {
    tag: u32,
    words: [u32; 128],
    len: usize,
    previous: Option<State>,
}
const INK: u32 = 0x140c04;
const SLATE: u32 = 0x423319;
const STEEL: u32 = 0xb5ac47;
const ICE: u32 = 0xf4ff9b;
const TEAL: u32 = 0xcbd82c;
const WARN: u32 = 0x4145ff;
const WHITE: u32 = 0xffffe8;
fn pair(x: u16, y: u16) -> u32 {
    u32::from(x) | (u32::from(y) << 16)
}
impl Panel {
    pub fn invalidate(&mut self) {
        self.previous = None;
    }
    pub const fn new() -> Self {
        Self {
            tag: 0,
            words: [0; 128],
            len: 0,
            previous: None,
        }
    }
    #[inline(never)]
    fn rect(&mut self, x: u16, y: u16, w: u16, h: u16, c: u32) {
        if w == 0 {
            return;
        }
        let n = self.len;
        self.words[n] = 0x60000000 | c;
        self.words[n + 1] = pair(x, y);
        self.words[n + 2] = pair(w, h);
        self.len += 3;
    }
    #[inline(never)]
    fn sprite(&mut self, x: u16, y: u16, u: u16, v: u16, w: u16, h: u16) {
        if w == 0 {
            return;
        }
        let n = self.len;
        // The atlas origin and CLUT are installed in word 127 on rebuild.
        self.words[n] = 0x65808080;
        self.words[n + 1] = pair(x, y);
        self.words[n + 2] = self.words[127] + u32::from(u) + (u32::from(v) << 8);
        self.words[n + 3] = pair(w, h);
        self.len += 4;
    }
    fn digits(&mut self, x: u16, y: u16, n: u16) {
        for (i, d) in [n / 100, n / 10 % 10, n % 10].into_iter().enumerate() {
            self.sprite(x + i as u16 * 7, y, d * 6, 0, 6, 8);
        }
    }
    #[inline(never)]
    fn line(&mut self, x: u16, y: u16, u: u16, v: u16, c: u32) {
        let i = self.len;
        self.words[i] = 0x40000000 | c;
        self.words[i + 1] = pair(x, y);
        self.words[i + 2] = pair(u, v);
        self.len += 3;
    }

    fn instruments(&mut self, s: State) {
        // Damage and charge are separate systems. Leave the lower centre
        // free for foot placement, ledges and the grapple landing.
        // Both resources share the same 100-pixel scale and quarter marks.
        // The thicker upper track reads as health even without colour.
        self.sprite(13, 14, 40, 9, 9, 6);
        self.digits(27, 12, s.hp);
        self.sprite(13, 32, 40, 16, 9, 6);
        self.digits(27, 31, s.en);
        self.rect(12, 21, 102, 8, INK);
        self.rect(13, 22, 100, 3, SLATE);
        self.rect(13, 26, 100, 2, SLATE);
        self.rect(13, 22, s.hp, 3, if s.hp <= 25 { WARN } else { ICE });
        self.rect(13, 26, s.en, 2, if s.shots == 0 { WARN } else { TEAL });
        for x in [38, 63, 88] {
            self.rect(x, 22, 1, 6, INK);
        }
        self.line(51, 18, 112, 18, STEEL);
        self.line(112, 18, 118, 12, STEEL);
        self.line(114, 28, 124, 18, TEAL);
        // Current weapon, stored shots, and readiness of a return swap.
        let tint = if s.zenith && s.shots == 0 { WARN } else { TEAL };
        self.line(227, 219, 239, 207, STEEL);
        self.line(239, 207, 308, 207, STEEL);
        self.rect(240, 210, 3, 9, tint);
        self.sprite(
            248,
            212,
            if s.zenith { 32 } else { 0 },
            23,
            if s.zenith { 19 } else { 24 },
            6,
        );
        if s.zenith {
            self.digits(286, 210, s.shots);
        } else {
            self.sprite(283, 212, 52, 9, 12, 6);
            self.sprite(295, 212, 52, 9, 12, 6);
        }
        self.sprite(
            248,
            222,
            0,
            if s.zenith { 16 } else { 9 },
            if s.zenith { 29 } else { 34 },
            6,
        );
        self.rect(285, 223, 22, 3, SLATE);
        self.rect(
            285,
            223,
            s.charge * 22 / 56,
            3,
            if s.flash { WHITE } else { TEAL },
        );
        if s.status != 0 {
            let (u, w) = match s.status {
                1 => (20, 14),
                2 => (0, 19),
                _ => (36, 19),
            };
            self.sprite(307 - w, 198, u, 30, w, 6);
        }
    }
    fn compose(&mut self, s: State, v: &HudVram) {
        if self.previous == Some(s) {
            return;
        }
        self.previous = Some(s);
        let m = TextureMaterial::new(0, v.page.uv_word(0));
        self.words[0] = m.draw_mode_word();
        self.words[1] = m.texture_window_word();
        self.words[127] =
            u32::from(v.atlas_u) | (u32::from(v.atlas_v) << 8) | (u32::from(v.clut_words[0]) << 16);
        self.len = 2;
        self.instruments(s);
        assert!(self.len <= 127);
    }
    pub fn packet(&mut self, s: State, v: &HudVram) -> (*mut u32, u32) {
        self.compose(s, v);
        (core::ptr::addr_of_mut!(self.tag), (self.len as u32) << 24)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_tracks_share_a_scale_but_drain_independently() {
        for (hp, en) in [(0, 100), (100, 0), (25, 19), (26, 20), (57, 88)] {
            let mut panel = Panel::new();
            panel.instruments(State {
                hp,
                en,
                shots: en / 20,
                zenith: true,
                charge: 0,
                flash: false,
                status: 2,
            });
            for (y, amount, height, tint) in [
                (22, hp, 3, if hp <= 25 { WARN } else { ICE }),
                (26, en, 2, if en < 20 { WARN } else { TEAL }),
            ] {
                let fills = panel.words[..panel.len]
                    .windows(3)
                    .filter(|w| w[1] == pair(13, y) && w[0] != (0x60000000 | SLATE));
                let expected = [0x60000000 | tint, pair(13, y), pair(amount, height)];
                assert!(fills.eq((amount > 0).then_some(expected.as_slice())));
            }
        }
    }

    #[test]
    fn all_charge_levels_fit_one_dma_tag_and_sample_inside_the_atlas() {
        let v = HudVram {
            page: TexturePage::new(960, 0, psx_vram::TextureDepth::Bit4),
            atlas_u: 192,
            atlas_v: 192,
            clut_words: [1],
        };
        let mut panel = Panel::new();
        for charge in 0..=56 {
            for status in 0..4 {
                for (hp, en, zenith) in [
                    (100, 100, true),
                    (0, 0, false),
                    (1, 51, true),
                    (25, 99, false),
                ] {
                    let s = State {
                        hp,
                        en,
                        shots: en / 20,
                        zenith,
                        charge,
                        flash: false,
                        status,
                    };
                    let (_, tag) = panel.packet(s, &v);
                    assert_eq!(tag >> 24, panel.len as u32);
                    let mut i = 2;
                    while i < panel.len {
                        let sprite = match panel.words[i] >> 24 {
                            0x65 => true,
                            0x40 => {
                                i += 3;
                                continue;
                            }
                            0x60 => false,
                            _ => panic!("unexpected HUD command"),
                        };
                        let xy = panel.words[i + 1];
                        // The top-right quadrant stays clear of instruments.
                        assert!((xy & 65535) < 160 || (xy >> 16) >= 120);
                        let size = panel.words[i + 2 + usize::from(sprite)];
                        let (w, h) = (size & 65535, size >> 16);
                        assert!(w > 0 && h > 0 && (xy & 65535) + w <= 320 && (xy >> 16) + h <= 240);
                        if sprite {
                            let uv = panel.words[i + 2];
                            assert_eq!(uv >> 16, 1);
                            let (u, v) = (uv & 255, (uv >> 8) & 255);
                            assert!(
                                u >= 192
                                    && v >= 192
                                    && u + w <= 256
                                    && v + h <= 192 + ATLAS_H as u32
                            );
                        }
                        i += if sprite { 4 } else { 3 };
                    }
                    assert_eq!(i, panel.len);
                }
            }
        }
    }
}
