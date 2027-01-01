//! Analogue movement prompts. These are axes, separate from the L3/R3
//! buttons. Use the same texture packing and palette as [super::buttons].
use super::buttons::Style;

/// Stick to move. A click uses [super::buttons::Button] instead.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(clippy::exhaustive_enums)] // The two physical sticks are a closed pair.
pub enum Stick {
    /// Left analogue stick.
    Left,
    /// Right analogue stick.
    Right,
}

macro_rules! tile {
    ($name:ident, $n:literal) => {
        #[doc = concat!("Native ", stringify!($n), " px movement prompt in PS1 4bpp order.")]
        pub const fn $name(self, style: Style) -> [[u16; $n / 4]; $n] {
            let mut out = [[0u16; $n / 4]; $n];
            let mut y = 0;
            while y < $n {
                let mut x = 0;
                while x < $n {
                    let index = self.pixel($n, x as i32, y as i32, style);
                    out[y][x / 4] |= (index as u16) << (4 * (x % 4));
                    x += 1;
                }
                y += 1;
            }
            out
        }
    };
}

impl Stick {
    tile!(px12, 12);
    tile!(px16, 16);
    tile!(px24, 24);
    tile!(px32, 32);

    const fn pixel(self, n: i32, col: i32, row: i32, style: Style) -> u8 {
        let ink = matches!(style, Style::Ink);
        // Raised circular thumb pad with a separate lower arc for the socket.
        let x = (col * 2 + 1 - n) * 128 / n;
        let y = (row * 2 + 1 - n) * 128 / n;
        let cap = x * x + (y + 20) * (y + 20);
        if cap > 105 * 105 {
            let base = x * x + (y - 29) * (y - 29);
            if y > 2 && base <= 99 * 99 && cap > 125 * 125 {
                return if ink {
                    15
                } else if base > 86 * 86 {
                    3
                } else {
                    6
                };
            }
            return 0;
        }
        let scale = n / 8;
        let width = if n == 12 { 4 } else { 3 * scale };
        let height = if n == 12 { 6 } else { 4 * scale };
        let u = col - (n - width) / 2;
        let v = row - (n - height) / 2 + (n + 6) / 12;
        if u >= 0 && v >= 0 && u < width && v < height {
            let bits = match self {
                Self::Left => {
                    if v >= height - scale {
                        15
                    } else {
                        8
                    }
                }
                Self::Right => {
                    if n == 12 {
                        [14, 9, 9, 14, 10, 9][v as usize]
                    } else {
                        [14, 9, 14, 10, 9][(v * 5 / height) as usize]
                    }
                }
            };
            if bits
                & (8 >> (if u < width / 2 {
                    u / scale
                } else {
                    3 - (width - 1 - u) / scale
                }))
                != 0
            {
                return if ink { 0 } else { 7 };
            }
        }
        if ink {
            15
        } else if cap > 91 * 91 {
            if x + y < -75 {
                7
            } else if x + y < 0 {
                6
            } else {
                4
            }
        } else if cap > 78 * 78 {
            1
        } else if y < -32 {
            3
        } else {
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::buttons::Button;
    use super::*;

    #[test]
    fn axes_have_distinct_tiles_and_never_show_click_labels() {
        for style in [Style::Ink, Style::Colour] {
            macro_rules! check {
                ($tile:ident) => {{
                    let left = Stick::Left.$tile(style);
                    let right = Stick::Right.$tile(style);
                    assert_ne!(left, right);
                    for tile in [left, right] {
                        assert_ne!(tile, Button::L3.$tile(style));
                        assert_ne!(tile, Button::R3.$tile(style));
                        assert_eq!(tile[0][0] & 15, 0);
                        assert!(tile.iter().flatten().any(|&word| word != 0));
                    }
                }};
            }
            check!(px12);
            check!(px16);
            check!(px24);
            check!(px32);
        }
    }
}
