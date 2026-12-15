// SPDX-License-Identifier: GPL-2.0-or-later
//! Cook opaque 4-bit textures with a different CLUT per horizontal mesh strip.
//! The consumer supplies the actual inclusive V bounds of its polygons. Shared
//! rows use identical indices and colours on both sides of a strip boundary.
//! Upload the pixels once and use the returned palette ID in each primitive.
//! This is a host-only primitive, independent of any particular model format.

use std::collections::BTreeMap;
use std::ops::Range;

type Color = [i32; 3];

/// Packed PS1 image and colour tables, in input polygon order.
#[derive(Debug)]
#[non_exhaustive]
pub struct Banded {
    /// Four 4-bit texels per word, least significant nibble first.
    pub words: Vec<u16>,
    /// Opaque BGR555 palettes, with 0x8000 for visible black.
    pub palettes: Vec<[u16; 16]>,
    /// Index into palettes for each input polygon.
    pub polygon_palettes: Vec<usize>,
    /// First row owned by each strip, including the first strip at zero.
    pub starts: Vec<usize>,
}

fn distance(a: Color, b: Color) -> i32 {
    (0..3).map(|i| (a[i] - b[i]).pow(2) * [3, 4, 2][i]).sum()
}

// Seed by weighted farthest colour, then run deterministic weighted Lloyd
// iterations. Reserved seam colours participate but cannot move.
fn fit(pixels: impl Iterator<Item = Color>, pal: &mut [Color], locked: &[bool]) {
    let mut hist = BTreeMap::new();
    for p in pixels {
        *hist.entry(p).or_insert(0usize) += 1;
    }
    if hist.is_empty() {
        return;
    }
    for i in 0..pal.len() {
        if locked[i] {
            continue;
        }
        let Some(&seed) = hist.keys().max_by_key(|&&c| {
            let d = pal
                .iter()
                .enumerate()
                .filter(|(j, _)| *j < i || locked[*j])
                .map(|(_, &v)| distance(c, v))
                .min()
                .unwrap_or(1);
            d as usize * (hist[&c] as f64).powf(0.65).ceil() as usize
        }) else {
            return;
        };
        pal[i] = seed;
    }
    for _ in 0..20 {
        let mut sums = [[0.; 4]; 16];
        for (&c, &freq) in &hist {
            let Some(i) = (0..pal.len()).min_by_key(|&i| distance(c, pal[i])) else {
                return;
            };
            let weight = (freq as f64).powf(0.88);
            for (sum, channel) in sums[i].iter_mut().zip(c) {
                *sum += weight * channel as f64
            }
            sums[i][3] += weight;
        }
        let mut changed = false;
        for (i, p) in pal.iter_mut().enumerate() {
            if !locked[i] && sums[i][3] > 0. {
                let next = std::array::from_fn(|k| (sums[i][k] / sums[i][3]).round() as i32);
                changed |= *p != next;
                *p = next;
            }
        }
        if !changed {
            break;
        }
    }
}

/// Fit opaque PS1 colours to ordered strips. Width must be a multiple of
/// four. Both dimensions are limited to one texture page. Each V interval
/// is inclusive. Polygons that span more than two strips are rejected.
/// `starts` begins with zero and must increase. `diffusion` (0..=1) scales
/// colour error carried to neighbours. No transparency or blending flags
/// are inferred from the RGB input.
///
/// # Errors
/// Returns an error for invalid dimensions, diffusion, strip boundaries or V
/// ranges, polygons spanning multiple boundaries, or overlapping seams.
pub fn cook(
    width: usize,
    rgb: &[[u8; 3]],
    starts: &[usize],
    spans: &[(u8, u8)],
    diffusion: f32,
) -> Result<Banded, &'static str> {
    if !(4..=256).contains(&width)
        || !width.is_multiple_of(4)
        || !rgb.len().is_multiple_of(width)
        || !(0.0..=1.0).contains(&diffusion)
    {
        return Err("invalid width, pixel count or diffusion");
    }
    let height = rgb.len() / width;
    if height > 256
        || starts.first() != Some(&0)
        || starts.windows(2).any(|w| w[0] >= w[1])
        || starts.last().is_none_or(|&last| last >= height)
    {
        return Err("invalid band boundaries");
    }
    let pixels: Vec<Color> = rgb
        .iter()
        .map(|p| p.map(|v| (i32::from(v) * 31 + 127) / 255))
        .collect();
    let band = |y| starts.partition_point(|&s| s <= y) - 1;
    let mut polygon_palettes = Vec::with_capacity(spans.len());
    let mut seams: Vec<Range<usize>> = starts.iter().map(|&s| s..s).collect();
    for &(a, b) in spans {
        let (lo, hi) = (a as usize, b as usize);
        if lo > hi || hi >= height {
            return Err("invalid polygon V bounds");
        }
        let id = band((lo + hi) / 2);
        polygon_palettes.push(id);
        if band(hi) > band(lo) + 1 {
            return Err("polygon crosses multiple palette boundaries");
        }
        if lo < starts[id] {
            seams[id].start = seams[id].start.min(lo);
        }
        if id + 1 < starts.len() && hi >= starts[id + 1] {
            seams[id + 1].end = seams[id + 1].end.max(hi + 1);
        }
    }
    let mut pals = vec![[[0; 3]; 16]; starts.len()];
    let mut locked = vec![[false; 16]; starts.len()];
    let mut choices = vec![0..16; height];
    for (i, rows) in seams.iter().enumerate().skip(1) {
        if rows.is_empty() {
            continue;
        }
        if rows.start < seams[i - 1].end {
            return Err("overlapping palette seams");
        }
        // Alternate ends so a strip can meet two independent neighbours.
        let slots = if i % 2 == 0 { 0..3 } else { 13..16 };
        fit(
            pixels[rows.start * width..rows.end * width].iter().copied(),
            &mut pals[i][slots.clone()],
            &[false; 3],
        );
        for j in slots.clone() {
            pals[i - 1][j] = pals[i][j];
            locked[i - 1][j] = true;
            locked[i][j] = true;
        }
        choices[rows.clone()].fill(slots);
    }
    for (i, &start) in starts.iter().enumerate() {
        let end = starts.get(i + 1).copied().unwrap_or(height);
        let body = (start..end)
            .filter(|&y| choices[y].len() == 16)
            .flat_map(|y| pixels[y * width..(y + 1) * width].iter().copied());
        fit(body, &mut pals[i], &locked[i]);
    }
    let mut words = vec![0; pixels.len() / 4];
    let mut err = vec![[0f32; 3]; pixels.len() + width + 1];
    for (j, c) in pixels.iter().enumerate() {
        let y = j / width;
        let colors = &pals[band(y)];
        let f: [f32; 3] = std::array::from_fn(|k| c[k] as f32 + err[j][k]);
        let i = choices[y]
            .clone()
            .min_by_key(|&i| {
                (0..3)
                    .map(|k| ((f[k] - colors[i][k] as f32).powi(2) * [300., 400., 200.][k]) as i32)
                    .sum::<i32>()
            })
            .ok_or("empty palette selection")?;
        for (k, &channel) in f.iter().enumerate() {
            let e = (channel - colors[i][k] as f32).clamp(-3., 3.) * diffusion;
            for (delta, wt) in [(1, 7), (width - 1, 3), (width, 5), (width + 1, 1)] {
                if ((j + delta) % width).abs_diff(j % width) <= 1 {
                    err[j + delta][k] += e * wt as f32 / 16.;
                }
            }
        }
        words[j / 4] |= (i as u16) << (4 * (j % 4));
    }
    let palettes = pals
        .into_iter()
        .map(|p| {
            p.map(|[r, g, b]| {
                let word = (r + 32 * g + 1024 * b) as u16;
                if word == 0 {
                    0x8000
                } else {
                    word
                }
            })
        })
        .collect();
    Ok(Banded {
        words,
        palettes,
        polygon_palettes,
        starts: starts.to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_polygons_decode_the_same_colour_on_overlap_rows() {
        let rgb: Vec<_> = (0..256 * 218)
            .map(|i| [(i % 256) as u8, (i / 256) as u8, (i % 71) as u8])
            .collect();
        let spans = [(0, 28), (27, 43), (43, 61), (60, 79), (79, 102), (101, 217)];
        let starts = [0, 27, 43, 60, 79, 101];
        let image = cook(256, &rgb, &starts, &spans, 0.38).unwrap();
        assert_eq!(image.words.len(), 64 * 218);
        assert_eq!(image.polygon_palettes, [0, 1, 2, 3, 4, 5]);
        for (&(a, b), &id) in spans.iter().zip(&image.polygon_palettes) {
            for row in a..=b {
                let expected = image.starts.partition_point(|&s| s <= row as usize) - 1;
                for x in 0..256 {
                    let ix =
                        (image.words[row as usize * 64 + x / 4] >> (4 * (x % 4))) as usize & 15;
                    assert_eq!(image.palettes[id][ix], image.palettes[expected][ix]);
                }
            }
        }
    }

    #[test]
    fn nibble_order_and_visible_black() {
        let p = cook(
            4,
            &[[0; 3], [255, 0, 0], [0, 255, 0], [0, 0, 255]],
            &[0],
            &[(0, 0)],
            0.,
        )
        .unwrap();
        let actual: [u16; 4] =
            std::array::from_fn(|i| p.palettes[0][(p.words[0] >> (4 * i)) as usize & 15]);
        assert_eq!(actual, [0x8000, 31, 992, 31744]);
    }

    #[test]
    fn rejects_ambiguous_seams_and_invalid_dimensions() {
        let rgb = [[123; 3]; 32];
        assert!(cook(4, &rgb, &[0, 2, 5], &[(0, 6)], 0.).is_err());
        assert!(cook(4, &rgb, &[0, 2, 5], &[(0, 3), (3, 7)], 0.).is_err());
        assert!(cook(4, &rgb, &[0, 2, 2], &[], 0.).is_err());
        assert!(cook(4, &rgb, &[0], &[(0, 8)], 0.).is_err());
        assert!(cook(4, &rgb, &[0], &[(3, 2)], 0.).is_err());
        assert!(cook(4, &[], &[0], &[], 0.).is_err());
        assert!(cook(4, &rgb, &[], &[], 0.).is_err());
        assert!(cook(0, &rgb, &[0], &[], 0.).is_err());
        assert!(cook(4, &rgb, &[0], &[], f32::NAN).is_err());
    }
}
