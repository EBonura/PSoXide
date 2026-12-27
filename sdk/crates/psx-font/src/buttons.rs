//! Controller prompts. One tile per physical button, in psx_pad::button bit order.
//!
//! Bake on the host or use a const initializer so the game only stores the
//! tiles it uses. Four pixels per word, leftmost in bits 0..3. Upload with
//! [CLUT] for colour or a coverage palette for ink. Draw one textured rectangle.
//!
//! From the SDK workspace, export to a fresh directory with
//! `cargo run -p psx-font --example button-sheet -- prompts`.
//! Each file is 16 consecutive tiles, indexed by the binding's bit position.
//! A tile occupies 72, 128, 288 or 512 bytes at 12, 16, 24 or 32 px.
//! The 32-byte colour palette is shared across sizes.
//!
//! ```
//! use psx_font::buttons::{Button, Style};
//! const CROSS: [[u16; 4]; 16] = Button::Cross.px16(Style::Colour);
//! assert_eq!(CROSS.len(), 16);
//! ```

/// The sixteen individually reportable buttons. L3 and R3 require stick clicks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
#[allow(missing_docs)]
#[allow(clippy::exhaustive_enums)] // Exactly one variant for each bit of the 16-bit pad report.
pub enum Button {
    Select,
    L3,
    R3,
    Start,
    Up,
    Right,
    Down,
    Left,
    L2,
    R2,
    L1,
    R1,
    Triangle,
    Circle,
    Cross,
    Square,
}

use Button::{
    Circle, Cross, Down, Left, Right, Select, Square, Start, Triangle, Up, L1, L2, L3, R1, R2, R3,
};

/// Tile palette convention.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Style {
    /// Bevelled keys and coloured face symbols. Use [CLUT].
    Colour,
    /// Coverage from 0 (clear) to 15 (opaque) for a game's text CLUT.
    Ink,
}

const fn rgb(r: u16, g: u16, b: u16) -> u16 {
    (r >> 3) | ((g >> 3) << 5) | ((b >> 3) << 10)
}

/// PS1 BGR555. Index zero is transparent. Indices 8 through 11 are
/// triangle, circle, cross and square. Their edge tones are at 12 through 15.
pub const CLUT: [u16; 16] = [
    0,
    rgb(8, 12, 24),
    rgb(29, 33, 49),
    rgb(51, 58, 78),
    rgb(70, 78, 103),
    rgb(92, 101, 124),
    rgb(151, 162, 184),
    rgb(245, 249, 255),
    rgb(72, 240, 189),
    rgb(255, 102, 114),
    rgb(100, 184, 255),
    rgb(255, 154, 221),
    rgb(42, 139, 118),
    rgb(156, 62, 76),
    rgb(58, 104, 158),
    rgb(168, 87, 147),
];

/// Iterate in pad bit order to build a sheet or look up a binding.
pub const ALL: [Button; 16] = {
    [
        Select, L3, R3, Start, Up, Right, Down, Left, L2, R2, L1, R1, Triangle, Circle, Cross,
        Square,
    ]
};

macro_rules! tile {
    ($name:ident, $n:literal) => {
        #[doc=concat!("Native ",stringify!($n)," px square tile in PS1 4bpp order.")]
        pub const fn $name(self, style: Style) -> [[u16; $n / 4]; $n] {
            let mut out = [[0u16; $n / 4]; $n];
            let mut y = 0;
            while y < $n {
                let mut x = 0;
                while x < $n {
                    out[y][x / 4] |=
                        (self.pixel($n, x as i32, y as i32, style) as u16) << ((x % 4) * 4);
                    x += 1;
                }
                y += 1;
            }
            out
        }
    };
}

/// Movement on the whole directional pad. Bind individual directions with
/// [Button] instead. This glyph has no bit in the sixteen-button sheet.
///
/// ```
/// use psx_font::buttons::{DPad, Style};
/// const MOVE: [[u16; 3]; 12] = DPad.px12(Style::Ink);
/// assert_eq!(MOVE.len(), 12);
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DPad;

impl DPad {
    tile!(px12, 12);
    tile!(px16, 16);
    tile!(px24, 24);
    tile!(px32, 32);

    const fn pixel(self, n: i32, col: i32, row: i32, style: Style) -> u8 {
        // Fold into one eighth of the pad. The separate key tops taper
        // inward, with a two-pixel well even on the smallest text tile.
        let x = (2 * col + 1 - n).abs() / 2;
        let y = (2 * row + 1 - n).abs() / 2;
        let (across, along) = if x < y { (x, y) } else { (y, x) };
        let half = (n + 2) / 6;
        // Twelve-pixel text tiles have a ten-pixel advance.
        let margin = if n == 12 && matches!(style, Style::Ink) {
            1
        } else {
            0
        };
        let rim = n / 2 - 1 - margin - along;
        let tip = along - across - 1;
        if rim < 0 || across >= half || tip < 0 || (rim == 0 && across == half - 1) {
            return 0;
        }
        let edge = rim == 0 || across == half - 1 || tip == 0;
        if matches!(style, Style::Ink) {
            if edge {
                12
            } else {
                15
            }
        } else if edge {
            2
        } else if rim == 1 {
            7
        } else if tip == 1 {
            4
        } else {
            6
        }
    }
}

impl Button {
    /// A chord or an empty input has no unique prompt.
    #[must_use]
    pub const fn from_mask(bits: u16) -> Option<Self> {
        if bits.is_power_of_two() {
            Some(ALL[bits.trailing_zeros() as usize])
        } else {
            None
        }
    }

    /// Active-high physical button mask.
    #[must_use]
    pub const fn mask(self) -> u16 {
        1u16 << (self as u8)
    }
    tile!(px12, 12);
    tile!(px16, 16);
    tile!(px24, 24);
    tile!(px32, 32);

    const fn pixel(self, n: i32, col: i32, row: i32, style: Style) -> u8 {
        let ink = matches!(style, Style::Ink);
        let x = (col * 2 + 1 - n) * 128 / n;
        let y = (row * 2 + 1 - n) * 128 / n;
        let ax = x.abs();
        let ay = y.abs();
        match self {
            Cross | Triangle | Circle | Square => {
                // Sample the painted mark separately from the moulded rim.
                // Coverage drives the font intensity or the two shades of dye.
                if ink && n == 12 {
                    // Ten-pixel text advance. Draw each mark in columns 1..=10.
                    let rows = match self {
                        Cross => [
                            0, 0x201, 0x303, 0x186, 0x0cc, 0x078, 0x078, 0x0cc, 0x186, 0x303,
                            0x201, 0,
                        ],
                        Circle => [
                            0, 0x0fc, 0x1fe, 0x186, 0x303, 0x303, 0x303, 0x303, 0x186, 0x1fe,
                            0x0fc, 0,
                        ],
                        Square => [
                            0, 0x3ff, 0x3ff, 0x303, 0x303, 0x303, 0x303, 0x303, 0x303, 0x3ff,
                            0x3ff, 0,
                        ],
                        _ => [
                            0, 0x030, 0x030, 0x078, 0x048, 0x0cc, 0x084, 0x186, 0x102, 0x3ff,
                            0x3ff, 0,
                        ],
                    };
                    return if (rows[row as usize] << 1) & (1 << (11 - col)) != 0 {
                        15
                    } else {
                        0
                    };
                }
                if n == 12 && !ink {
                    let mask = match self {
                        Cross => [
                            0, 0, 0x204, 0x108, 0x090, 0x060, 0x060, 0x090, 0x108, 0x204, 0, 0,
                        ],
                        Circle => [
                            0, 0, 0x0f0, 0x108, 0x204, 0x204, 0x204, 0x204, 0x108, 0x0f0, 0, 0,
                        ],
                        Triangle => [
                            0, 0, 0x060, 0x060, 0x090, 0x090, 0x108, 0x108, 0x204, 0x3fc, 0, 0,
                        ],
                        _ => [0, 0, 0, 0x1f8, 0x108, 0x108, 0x108, 0x108, 0x1f8, 0, 0, 0],
                    };
                    if mask[row as usize] & (1 << col) != 0 {
                        return self as u8 - 4;
                    }
                    return keycap(x, y);
                }
                let mut hits = 0;
                let mut i = 0;
                while i < 16 {
                    let u = ((col * 8 + (i % 4) * 2 + 1 - n * 4) * 32 / n).abs();
                    let v = (row * 8 + (i / 4) * 2 + 1 - n * 4) * 32 / n;
                    if self.mark(n, u, v, ink) {
                        hits += 1;
                    }
                    i += 1;
                }
                if ink {
                    return ((hits * 15 + 8) / 16) as u8;
                }
                let colour = self as u8 - 4;
                if hits >= 9 {
                    return colour;
                }
                if hits >= 4 {
                    return colour + 4;
                }
                keycap(x, y)
            }
            Up | Right | Down | Left => {
                let (a, b) = match self {
                    Up => (ax, y),
                    Right => (ay, -x),
                    Down => (ax, -y),
                    _ => (ay, x),
                };
                if ink {
                    return if (b >= -106 && b < 12 && a <= b + 106)
                        || (b >= 12 && b < 106 && a <= 38)
                    {
                        15
                    } else {
                        0
                    };
                }
                // The selected arm points into the centre, as on the pad.
                let tip = b <= -12 && b >= -112 && a <= 44 && (b < -48 || a < -b + 2);
                if tip {
                    return if n >= 24 {
                        if b < -96 {
                            7
                        } else if b >= -80 && b <= -40 && a <= -b - 40 {
                            3
                        } else if a >= 36 {
                            5
                        } else {
                            6
                        }
                    } else if b < -84 {
                        7
                    } else {
                        6
                    };
                }
                if ax > 48 && ay > 48 {
                    return 0;
                }
                if ax > 116 || ay > 116 {
                    return 1;
                }
                if a <= 52 && b < 0 {
                    return 1;
                }
                if ax < 24 && ay < 24 {
                    return 1;
                }
                if (ax <= 44 && ay > 48) || (ay <= 44 && ax > 48) {
                    return if y < -86 || (y < -18 && ax > 48) {
                        6
                    } else if y > 84 {
                        3
                    } else {
                        5
                    };
                }
                1
            }
            Start | Select => {
                // Distinct silhouettes, including in a single-colour dialogue font.
                let start = matches!(self, Start);
                let m = if start {
                    let side = (ay * 2 + x - 100) / 2;
                    if side > -72 - x {
                        side
                    } else {
                        -72 - x
                    }
                } else {
                    let a = (x - y / 4).abs() - 96;
                    let b = ay - 42;
                    if a > b {
                        a
                    } else {
                        b
                    }
                };
                if ink {
                    return if m <= 0 { 15 } else { 0 };
                }
                if m > 18 {
                    0
                } else if m > 5 {
                    1
                } else if m > -9 {
                    if y < 0 {
                        7
                    } else {
                        5
                    }
                } else if y < 0 {
                    7
                } else {
                    6
                }
            }
            _ => {
                let click = matches!(self, L3 | R3);
                // Dialogue-size shoulders use a knockout legend. The solid
                // field keeps the key visible even in dark text palettes.
                if ink && n == 12 && !click {
                    if ax > 100 || ay > 100 || (ax > 90 && ay > 90) {
                        return 0;
                    }
                    if row < 3 || row > 8 {
                        return 15;
                    }
                    let left = if matches!(self, L1 | L2) {
                        [8, 8, 8, 8, 8, 14]
                    } else {
                        [12, 10, 10, 12, 10, 10]
                    };
                    let right = if matches!(self, L1 | R1) {
                        [2, 6, 2, 2, 2, 7]
                    } else {
                        [14, 1, 1, 6, 8, 15]
                    };
                    let i = (row - 3) as usize;
                    let bits = (left[i] << 4) | right[i];
                    return if col >= 2 && col <= 9 && bits & (1 << (9 - col)) != 0 {
                        0
                    } else {
                        15
                    };
                }
                let label = self.letter(n, col, row);
                if ink {
                    return if label { 15 } else { 0 };
                }
                if label {
                    return 7;
                }
                if click {
                    let d = x * x + y * y;
                    return if d > 128 * 128 {
                        0
                    } else if d > 116 * 116 {
                        1
                    } else if d > 108 * 108 {
                        if y < 0 {
                            7
                        } else {
                            5
                        }
                    } else if d > 100 * 100 {
                        1
                    } else if y < 0 {
                        3
                    } else {
                        4
                    };
                }
                let outer = if matches!(self, L1 | L2) { -x } else { x };
                let trigger = matches!(self, L2 | R2);
                let top = if trigger { -108 } else { -92 };
                let bottom = if trigger { 116 } else { 100 };
                let cut = if outer > 64 { (outer - 64) / 2 } else { 0 };
                let flank = if trigger && y > 24 { (y - 24) / 4 } else { 0 };
                let border = if ax > 112 - flank || y < top + cut || y > bottom - 22 {
                    1
                } else {
                    0
                };
                if ax > 126 - flank || y < top + cut - 12 || y > bottom + 12 {
                    0
                } else if border != 0 {
                    1
                } else if y > bottom - 35 {
                    2
                } else if y < top + cut + 18 {
                    6
                } else if ax > 98 - flank {
                    5
                } else if y < -20 {
                    4
                } else if y < 32 {
                    3
                } else {
                    2
                }
            }
        }
    }

    const fn mark(self, n: i32, u: i32, v: i32, ink: bool) -> bool {
        let t = if n == 16 && !ink { 19 } else { 22 };
        let h = if ink { 105 } else { 74 };
        match self {
            Cross => {
                let a = if ink { 91 } else { 60 };
                (u - v.abs()).abs() <= t * 2 / 3 && u + v.abs() <= a * 2
            }
            Circle => {
                let r = u * u + v * v;
                r <= h * h && r >= (h - t) * (h - t)
            }
            Square => {
                let a = if ink {
                    h
                } else if n == 12 {
                    64
                } else {
                    62
                };
                u < a && v.abs() < a && (u >= a - t || v.abs() >= a - t)
            }
            Triangle => {
                let height = if ink { 102 } else { 82 };
                let base = if ink { 94 } else { 62 };
                let side = 17 * u - 10 * v;
                v <= base && side <= 10 * height && (side >= 10 * height - 16 * t || v > base - t)
            }
            _ => false,
        }
    }

    const fn letter(self, n: i32, col: i32, row: i32) -> bool {
        let (w, h, gap) = match n {
            12 => (3, 5, 2),
            16 => (4, 6, 2),
            24 => (6, 9, 2),
            _ => (8, 12, 3),
        };
        let u = col - (n - 2 * w - gap) / 2;
        let v = row - (n - h) / 2
            + if matches!(self, L1 | R1 | L2 | R2) && n >= 24 {
                1
            } else {
                0
            };
        let left = u < w;
        let local = if left { u } else { u - w - gap };
        if v < 0 || v >= h || local < 0 || local >= w {
            return false;
        }
        if n == 12 {
            let bits = if left {
                if matches!(self, L1 | L2 | L3) {
                    [4, 4, 4, 4, 7]
                } else {
                    [6, 5, 6, 5, 5]
                }
            } else {
                match self {
                    L1 | R1 => [2, 6, 2, 2, 7],
                    L2 | R2 => [7, 1, 7, 4, 7],
                    _ => [7, 1, 7, 1, 7],
                }
            };
            return bits[v as usize] & (4 >> local) != 0;
        }
        if n == 16 {
            let b = if left {
                if matches!(self, L1 | L2 | L3) {
                    [8, 8, 8, 8, 8, 15]
                } else {
                    [14, 9, 9, 14, 10, 9]
                }
            } else {
                match self {
                    L1 | R1 => [2, 6, 2, 2, 2, 7],
                    L2 | R2 => [14, 1, 1, 6, 8, 15],
                    _ => [14, 1, 6, 1, 1, 14],
                }
            };
            return b[v as usize] & (8 >> local) != 0;
        }
        // Hint stems, diagonals and counters at their actual pixel sizes.
        let l = matches!(self, L1 | L2 | L3);
        let bits = if n == 24 {
            let rows = if left {
                if l {
                    [48, 48, 48, 48, 48, 48, 48, 63, 63]
                } else {
                    [62, 63, 51, 51, 62, 60, 54, 51, 51]
                }
            } else {
                match self {
                    L1 | R1 => [12, 28, 60, 12, 12, 12, 12, 63, 63],
                    L2 | R2 => [30, 63, 51, 3, 6, 12, 24, 63, 63],
                    _ => [62, 63, 3, 6, 14, 3, 3, 63, 62],
                }
            };
            rows[v as usize]
        } else {
            let rows = if left {
                if l {
                    [192, 192, 192, 192, 192, 192, 192, 192, 192, 192, 255, 255]
                } else {
                    [252, 254, 195, 195, 195, 254, 252, 216, 204, 198, 195, 195]
                }
            } else {
                match self {
                    L1 | R1 => [12, 28, 60, 108, 12, 12, 12, 12, 12, 12, 126, 126],
                    L2 | R2 => [126, 255, 195, 3, 7, 14, 28, 56, 112, 224, 255, 255],
                    _ => [254, 255, 3, 3, 6, 60, 62, 7, 3, 3, 255, 254],
                }
            };
            rows[v as usize]
        };
        bits & (1 << (w - 1 - local)) != 0
    }
}
const fn keycap(x: i32, y: i32) -> u8 {
    let d = x * x + y * y;
    let light = x + 2 * y;
    if d > 128 * 128 {
        0
    } else if d > 121 * 121 {
        1
    } else if d > 102 * 102 {
        if light < -135 {
            6
        } else if light < 30 {
            5
        } else {
            2
        }
    } else if d > 95 * 95 {
        if y > 55 {
            4
        } else {
            1
        }
    } else if y < -44 {
        4
    } else if y < 8 {
        3
    } else {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_pad_uses_four_equal_keys_in_the_shared_palette() {
        for style in [Style::Ink, Style::Colour] {
            macro_rules! check {
                ($size:ident) => {{
                    let tile = DPad.$size(style);
                    let n = tile.len();
                    let at = |x: usize, y: usize| (tile[y][x / 4] >> (4 * (x % 4))) & 15;
                    for y in 0..n {
                        for x in 0..n {
                            let value = at(x, y);
                            assert_eq!(value, at(n - 1 - y, x));
                            assert!(matches!(style, Style::Ink) || value < 8);
                            if x == y {
                                assert_eq!(value, 0);
                            }
                        }
                        if n == 12 && y == 0 && matches!(style, Style::Ink) {
                            assert!(tile[y].iter().all(|&word| word == 0));
                        } else if y < n / 2 - 1 {
                            assert_ne!(at(n / 2, y), 0);
                        }
                    }
                    assert!(tile.iter().flatten().any(|&w| w != 0));
                    for key in ALL {
                        assert_ne!(tile, key.$size(style));
                    }
                }};
            }
            check!(px12);
            check!(px16);
            check!(px24);
            check!(px32);
        }
    }

    #[test]
    fn bindings() {
        for i in 0..=u16::MAX {
            assert_eq!(
                Button::from_mask(i).map(Button::mask),
                i.is_power_of_two().then_some(i)
            );
        }
    }
    #[test]
    fn packing_and_transparency() {
        assert_eq!(CLUT[0], 0);
        assert!(CLUT[1..].iter().all(|&c| c != 0 && c < 0x8000));
        for b in ALL {
            for style in [Style::Ink, Style::Colour] {
                let tile = b.px12(style);
                for (y, row) in tile.iter().enumerate() {
                    for x in 0..12 {
                        assert_eq!(
                            ((row[x / 4] >> (4 * (x % 4))) & 15) as u8,
                            b.pixel(12, x as i32, y as i32, style)
                        );
                    }
                }
            }
        }
    }
    #[test]
    fn every_tile_has_distinct_ink() {
        for style in [Style::Ink, Style::Colour] {
            for (i, b) in ALL.iter().enumerate() {
                for n in [12, 16, 24, 32] {
                    let mut distinct = [false; 16];
                    let mut ink = 0;
                    for y in 0..n {
                        for x in 0..n {
                            let p = b.pixel(n, x, y, style);
                            assert!(p <= 15);
                            if style == Style::Ink && n == 12 && (x == 0 || x == 11) {
                                assert_eq!(p, 0, "{b:?} overlaps text advance");
                            }
                            if p >= if style == Style::Colour { 6 } else { 8 } {
                                ink += 1;
                            }
                            for j in 0..i {
                                distinct[j] |= p != ALL[j].pixel(n, x, y, style);
                            }
                        }
                    }
                    assert!(ink > 0 && distinct[..i].iter().all(|&v| v), "{b:?} {n}");
                }
            }
        }
    }
}
