// SPDX-License-Identifier: GPL-2.0-or-later
//! Textures: WAD lookup, palettes cut to sixteen colours, the sky, animation chains, and dropping
//! what no face uses.

use crate::bsp::{i32le, u16le, u32le};
use std::collections::HashMap;
use std::path::Path;

/// The zero-ended name in the sixteen bytes at `o`.
#[must_use]
pub fn read_name(b: &[u8], o: usize) -> String {
    let mut s = String::new();
    for k in 0..16 {
        match b.get(o + k) {
            Some(&0) | None => break,
            Some(&c) => s.push(c as char),
        }
    }
    s
}

#[derive(Clone, Copy)]
struct WadEntry {
    file: usize,
    ofs: usize,
    len: usize,
}

/// The WAD files a map names and where each texture is in them.
#[derive(Default)]
pub struct WadIndex {
    files: Vec<Vec<u8>>,
    entries: HashMap<String, WadEntry>,
}

impl WadIndex {
    /// Reads the WAD files named by the map beside the map file.
    #[must_use]
    pub fn load_for_bsp(path: &str) -> WadIndex {
        let mut idx = WadIndex {
            files: Vec::new(),
            entries: HashMap::new(),
        };
        let Some(wad_dir) = Path::new(path).parent().and_then(|maps| maps.parent()) else {
            return idx;
        };
        let Ok(read_dir) = std::fs::read_dir(wad_dir) else {
            return idx;
        };
        let mut paths: Vec<_> = read_dir
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("wad"))
            })
            .collect();
        paths.sort();
        for path in paths {
            let Ok(data) = std::fs::read(&path) else {
                continue;
            };
            if data.len() < 12 || &data[0..4] != b"WAD3" {
                continue;
            }
            let Some(n) = i32le(&data, 4).filter(|&n| n >= 0).map(|n| n as usize) else {
                continue;
            };
            let Some(dir_ofs) = i32le(&data, 8).filter(|&o| o >= 0).map(|o| o as usize) else {
                continue;
            };
            let file_idx = idx.files.len();
            for i in 0..n {
                let o = dir_ofs + i * 32;
                let Some(filepos) = i32le(&data, o).filter(|&p| p >= 0).map(|p| p as usize) else {
                    continue;
                };
                let Some(disksize) = i32le(&data, o + 4).filter(|&s| s >= 0).map(|s| s as usize)
                else {
                    continue;
                };
                let compression = *data.get(o + 13).unwrap_or(&1);
                let name = read_name(&data, o + 16).to_ascii_lowercase();
                if name.is_empty()
                    || compression != 0
                    || filepos
                        .checked_add(disksize)
                        .is_none_or(|end| end > data.len())
                {
                    continue;
                }
                idx.entries.entry(name).or_insert(WadEntry {
                    file: file_idx,
                    ofs: filepos,
                    len: disksize,
                });
            }
            idx.files.push(data);
        }
        idx
    }

    /// The texture record of that name.
    #[must_use]
    pub fn miptex(&self, name: &str) -> Option<&[u8]> {
        let e = *self.entries.get(&name.to_ascii_lowercase())?;
        self.files.get(e.file)?.get(e.ofs..e.ofs + e.len)
    }
}

/// Largest power-of-two <= min(orig, MAX_TEX), clamped to [8, MAX_TEX].
const MAX_TEX: u32 = 64;

/// The side a texture of side `o` is cooked at: the power of two at or below it, from 8 to the limit.
#[must_use]
pub fn final_size(o: u32) -> u32 {
    let cap = o.min(MAX_TEX);
    let mut s = 8u32;
    while s * 2 <= cap {
        s *= 2;
    }
    s.clamp(8, MAX_TEX)
}

/// PS1 BGR555 with bit 15 set, so opaque black (0x0000 = the transparent
/// texel) is never produced.
#[must_use]
pub fn to_bgr555(r: u8, g: u8, b: u8) -> u16 {
    ((r as u16 >> 3) | ((g as u16 >> 3) << 5) | ((b as u16 >> 3) << 10)) | 0x8000
}

/// A 4-bit texture with its sixteen colours.
#[allow(
    clippy::exhaustive_structs,
    reason = "plain data the games' cooks build"
)]
pub struct CookedTex {
    /// Width in texels.
    pub w: u16,
    /// Height in texels.
    pub h: u16,
    /// The colours; 0 is transparent.
    pub clut: [u16; 16],
    /// Two texels a byte, the left one low.
    pub pix4: Vec<u8>,
    /// The sky's 8 bit form, which replaces `clut` and `pix4` when present.
    pub eight: Option<EightBitTex>,
}

/// An 8 bit texture: `pix` is one palette index per texel, `clut` the 256
/// palette entries, or empty when the entry shares the previous 8 bit entry's.
#[allow(
    clippy::exhaustive_structs,
    reason = "plain data the games' cooks build"
)]
pub struct EightBitTex {
    /// The colours.
    pub clut: Vec<u16>,
    /// One texel a byte.
    pub pix: Vec<u8>,
}

/// A picture, row by row.
#[allow(
    clippy::exhaustive_structs,
    reason = "plain data the games' cooks build"
)]
pub struct RgbImage {
    /// Width.
    pub w: usize,
    /// Height.
    pub h: usize,
    /// Red, green and blue.
    pub pixels: Vec<(u8, u8, u8)>,
}

/// Side of a cooked sky face in texels.
pub const SKY_TEX_SIZE: usize = 128;

/// A grey 8 by 8 texture, for one that cannot be read.
#[must_use]
pub fn placeholder_tex() -> CookedTex {
    let mut clut = [0u16; 16];
    clut[0] = to_bgr555(110, 110, 110);
    CookedTex {
        w: 8,
        h: 8,
        clut,
        pix4: vec![0u8; 8 * 8 / 2],
        eight: None,
    }
}

/// Compact the cooked texture set to the ids actually referenced by triangles
/// (plus `extra_keep` -- animation chain frames that no face references
/// directly but the +N/+a texture cycler swaps in at runtime). Returns the
/// compact set, the number of stripped source textures, and the old->new remap
/// (u16::MAX = dropped) so chain records can be rewritten in compact ids.
pub fn compact_used_textures(
    texs: Vec<CookedTex>,
    tri_tex: &mut [u16],
    extra_keep: &[u16],
) -> (Vec<CookedTex>, usize, Vec<u16>) {
    let original_count = texs.len();
    let mut source: Vec<Option<CookedTex>> = texs.into_iter().map(Some).collect();
    let mut remap = vec![u16::MAX; source.len()];
    let mut compact = Vec::new();
    let mut fallback_slot = u16::MAX;

    for slot in tri_tex {
        let old = *slot as usize;
        if old < remap.len() {
            let new = if remap[old] == u16::MAX {
                let next = compact.len().min(u16::MAX as usize) as u16;
                remap[old] = next;
                compact.push(source[old].take().unwrap_or_else(placeholder_tex));
                next
            } else {
                remap[old]
            };
            *slot = new;
        } else {
            // Malformed texinfo should not reach here, but keep the cooked file
            // internally valid if it does: all bad refs share one placeholder.
            if fallback_slot == u16::MAX {
                fallback_slot = compact.len().min(u16::MAX as usize) as u16;
                compact.push(placeholder_tex());
            }
            *slot = fallback_slot;
        }
    }

    for &keep in extra_keep {
        let old = keep as usize;
        if old < remap.len() && remap[old] == u16::MAX {
            remap[old] = compact.len().min(u16::MAX as usize) as u16;
            compact.push(source[old].take().unwrap_or_else(placeholder_tex));
        }
    }

    let stripped = original_count.saturating_sub(compact.len());
    (compact, stripped, remap)
}

/// One GoldSrc texture-animation group: miptexes named `+0name`..`+9name`
/// cycle as the primary chain at 10 Hz; `+aname`..`+jname` are the alternate
/// chain an entity swaps to when its frame state is toggled (R_TextureAnimation
/// semantics: frame != 0 shows the OTHER chain of the face's own texture).
/// Ids are BSP miptex indices at collection, remapped to compact ids for the
/// cooked file.
#[allow(
    clippy::exhaustive_structs,
    reason = "plain data the games' cooks build"
)]
#[derive(Debug, PartialEq)]
pub struct TexAnimChain {
    /// Frames of the first sequence.
    pub primary: Vec<u16>,
    /// Frames of the other one.
    pub alt: Vec<u16>,
}

/// Texture compaction + animation-chain cooking in one auditable step. A
/// chain is live when any of its frames is referenced by a face; the whole
/// chain then survives compaction so the 10 Hz cycler can swap in frames no
/// face references directly (e.g. c1a0d's +0generic_113, reachable only from
/// the retinal scanner's +ageneric_113 face). Faces keep their AUTHORED
/// texture: `tri_tex` entries are remapped in place, never redirected to
/// another chain frame; the chain records come back rewritten in compact ids.
///
/// # Panics
///
/// A frame of a live chain was dropped, which is a bug here.
pub fn compact_textures_with_anim_chains(
    texs: Vec<CookedTex>,
    tri_tex: &mut [u16],
    tex_names: &[String],
) -> (Vec<CookedTex>, usize, Vec<TexAnimChain>) {
    let raw_chains = collect_tex_anim_chains(tex_names);
    let mut tex_referenced = vec![false; texs.len()];
    for &t in tri_tex.iter() {
        if (t as usize) < tex_referenced.len() {
            tex_referenced[t as usize] = true;
        }
    }
    let mut chain_keep: Vec<u16> = Vec::new();
    let live_chains: Vec<&TexAnimChain> = raw_chains
        .iter()
        .filter(|chain| {
            let live = chain
                .primary
                .iter()
                .chain(chain.alt.iter())
                .any(|&id| tex_referenced[id as usize]);
            if live {
                chain_keep.extend(chain.primary.iter().chain(chain.alt.iter()));
            }
            live
        })
        .collect();
    let (compact, stripped, tex_remap) = compact_used_textures(texs, tri_tex, &chain_keep);
    // Chains rewritten in compact ids. Every live member was force-kept above,
    // so a missed remap is cook corruption -- fail loudly rather than truncate
    // u16::MAX into a wild one-byte id in the chain section.
    let remap_member = |id: u16| -> u16 {
        let mapped = tex_remap[id as usize];
        assert!(
            mapped != u16::MAX,
            "animation chain frame {} ({}) was dropped by texture compaction",
            id,
            tex_names
                .get(id as usize)
                .map(String::as_str)
                .unwrap_or("?")
        );
        mapped
    };
    let chains = live_chains
        .iter()
        .map(|chain| TexAnimChain {
            primary: chain.primary.iter().map(|&id| remap_member(id)).collect(),
            alt: chain.alt.iter().map(|&id| remap_member(id)).collect(),
        })
        .collect();
    (compact, stripped, chains)
}

/// Group `+`-prefixed miptex names into animation chains. Frame chars are
/// '0'..'9' (primary) and 'a'..'j' (alternate, either case); grouping on the
/// remaining name is case-insensitive like the rest of GoldSrc's texture
/// lookups. Chains with a gap in their frame sequence are dropped with a
/// warning (GoldSrc errors on them), as are chains with nothing to cycle or
/// swap (a lone frame and no counterpart chain).
#[must_use]
pub fn collect_tex_anim_chains(tex_names: &[String]) -> Vec<TexAnimChain> {
    use std::collections::BTreeMap;
    let mut groups: BTreeMap<String, (Vec<(u8, u16)>, Vec<(u8, u16)>)> = BTreeMap::new();
    for (id, name) in tex_names.iter().enumerate() {
        let mut chars = name.chars();
        if chars.next() != Some('+') {
            continue;
        }
        let Some(frame_char) = chars.next() else {
            continue;
        };
        let rest: String = chars.as_str().to_ascii_lowercase();
        if rest.is_empty() || id > u16::MAX as usize {
            continue;
        }
        let entry = groups.entry(rest).or_default();
        match frame_char {
            '0'..='9' => entry.0.push((frame_char as u8 - b'0', id as u16)),
            'a'..='j' => entry.1.push((frame_char as u8 - b'a', id as u16)),
            'A'..='J' => entry.1.push((frame_char as u8 - b'A', id as u16)),
            _ => continue,
        }
    }
    let mut chains = Vec::new();
    for (name, (mut primary, mut alt)) in groups {
        primary.sort();
        alt.sort();
        let contiguous = |frames: &[(u8, u16)]| {
            frames
                .iter()
                .enumerate()
                .all(|(expect, &(frame, _))| frame as usize == expect)
        };
        if !contiguous(&primary) || !contiguous(&alt) {
            eprintln!("warning: texture chain +{name} has missing frames; not animated");
            continue;
        }
        if primary.len() + alt.len() < 2 {
            continue; // a lone frame has nothing to cycle or swap to
        }
        chains.push(TexAnimChain {
            primary: primary.into_iter().map(|(_, id)| id).collect(),
            alt: alt.into_iter().map(|(_, id)| id).collect(),
        });
    }
    chains
}

/// The `gfx/env` folder of the game a map file belongs to.
#[must_use]
pub fn sky_env_dir_for_bsp(path: &str) -> Option<std::path::PathBuf> {
    let maps = Path::new(path).parent()?;
    let valve = maps.parent()?;
    Some(valve.join("gfx").join("env"))
}

/// An uncompressed 8 or 24-bit BMP, `None` when it is something else.
#[must_use]
pub fn read_bmp_rgb(data: &[u8]) -> Option<RgbImage> {
    if data.len() < 54 || data.get(0..2)? != b"BM" {
        return None;
    }
    let pix_off = u32le(data, 10)? as usize;
    let dib = u32le(data, 14)? as usize;
    if dib < 40 {
        return None;
    }
    let w_raw = i32le(data, 18)?;
    let h_raw = i32le(data, 22)?;
    let planes = u16le(data, 26)?;
    let bpp = u16le(data, 28)?;
    let compression = u32le(data, 30)?;
    if planes != 1 || compression != 0 || w_raw == 0 || h_raw == 0 {
        return None;
    }
    let w = w_raw.unsigned_abs() as usize;
    let h = h_raw.unsigned_abs() as usize;
    if w == 0 || h == 0 || pix_off >= data.len() {
        return None;
    }
    let top_down = h_raw < 0;
    let row_bits = w.checked_mul(bpp as usize)?;
    let stride = row_bits.div_ceil(32).checked_mul(4)?;
    let mut pixels = vec![(0u8, 0u8, 0u8); w * h];
    match bpp {
        8 => {
            let palette_off = 14 + dib;
            if palette_off > pix_off {
                return None;
            }
            let pal_count = ((pix_off - palette_off) / 4).min(256);
            if pal_count == 0 {
                return None;
            }
            for y in 0..h {
                let sy = if top_down { y } else { h - 1 - y };
                let row = pix_off + sy * stride;
                if row + w > data.len() {
                    return None;
                }
                for x in 0..w {
                    let idx = data[row + x] as usize;
                    let po = palette_off + idx.min(pal_count - 1) * 4;
                    pixels[y * w + x] = (data[po + 2], data[po + 1], data[po]);
                }
            }
        }
        24 | 32 => {
            let bytes_pp = (bpp / 8) as usize;
            for y in 0..h {
                let sy = if top_down { y } else { h - 1 - y };
                let row = pix_off + sy * stride;
                if row + w * bytes_pp > data.len() {
                    return None;
                }
                for x in 0..w {
                    let o = row + x * bytes_pp;
                    pixels[y * w + x] = (data[o + 2], data[o + 1], data[o]);
                }
            }
        }
        _ => return None,
    }
    Some(RgbImage { w, h, pixels })
}

/// Peak-to-peak dither amplitude, in square-root (gamma 2) colour units.
const SKY_DITHER_AMPLITUDE: i32 = 4;

/// Colours in the sky's shared palette (an 8 bit texture's full CLUT).
pub const SKY_PALETTE_SIZE: usize = 256;

/// Deterministic per-texel noise in 0..256 for the dither. A regular ordered
/// pattern beats against the sky's 2.5x screen magnification and shows as
/// diagonal stripes; noise reads as grain.
fn sky_noise(face: usize, x: usize, y: usize) -> i32 {
    let mut h = (x as u32).wrapping_mul(0x9e37_79b1)
        ^ (y as u32).wrapping_mul(0x85eb_ca6b)
        ^ (face as u32).wrapping_mul(0xc2b2_ae35);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2c1b_3c6d);
    h ^= h >> 12;
    ((h >> 8) & 0xff) as i32
}

/// Area-average an image down to `SKY_TEX_SIZE` square. Point sampling
/// dropped every other texel of a 256 px face (stars, thin filaments) and
/// aliased the rest.
fn sky_box_downscale(img: &RgbImage) -> Vec<(u8, u8, u8)> {
    let mut out = Vec::with_capacity(SKY_TEX_SIZE * SKY_TEX_SIZE);
    for y in 0..SKY_TEX_SIZE {
        let y0 = y * img.h / SKY_TEX_SIZE;
        let y1 = ((y + 1) * img.h / SKY_TEX_SIZE).max(y0 + 1).min(img.h);
        for x in 0..SKY_TEX_SIZE {
            let x0 = x * img.w / SKY_TEX_SIZE;
            let x1 = ((x + 1) * img.w / SKY_TEX_SIZE).max(x0 + 1).min(img.w);
            let (mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32);
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let p = img.pixels[sy * img.w + sx];
                    r += p.0 as u32;
                    g += p.1 as u32;
                    b += p.2 as u32;
                    n += 1;
                }
            }
            let n = n.max(1);
            out.push(((r / n) as u8, (g / n) as u8, (b / n) as u8));
        }
    }
    out
}

/// Colour to and from the square-root space the sky is quantised in: the
/// sky is mostly dark and low contrast, and a linear fit spends its entries
/// on the few bright smudges.
fn sky_to_gamma(c: (u8, u8, u8)) -> (u8, u8, u8) {
    let f = |v: u8| ((v as f32 / 255.0).sqrt() * 255.0).round() as u8;
    (f(c.0), f(c.1), f(c.2))
}

fn sky_from_gamma(c: (u8, u8, u8)) -> (u8, u8, u8) {
    let f = |v: u8| {
        let x = v as f32 / 255.0;
        (x * x * 255.0).round() as u8
    };
    (f(c.0), f(c.1), f(c.2))
}

/// Weighted Lloyd refinement of a palette over a sample of the colours: the
/// median cut splits on pixel counts, so rare but distinct colours (the orange
/// nebula edges, the stars) were merged into the dominant murk. Saturated
/// colours count for more, since they carry the sky's character.
fn sky_refine_palette(colors: &[(u8, u8, u8)], pal: &mut [(u8, u8, u8)]) {
    for _ in 0..8 {
        let mut sum = vec![[0u64; 4]; pal.len()];
        for c in colors.iter().step_by(2) {
            let k = nearest16(pal, *c) as usize;
            let chroma = c.0.max(c.1).max(c.2) as u64 - c.0.min(c.1).min(c.2) as u64;
            let w = 64 + 2 * chroma;
            sum[k][0] += c.0 as u64 * w;
            sum[k][1] += c.1 as u64 * w;
            sum[k][2] += c.2 as u64 * w;
            sum[k][3] += w;
        }
        for (k, s) in sum.iter().enumerate() {
            if s[3] > 0 {
                pal[k] = (
                    (s[0] / s[3]) as u8,
                    (s[1] / s[3]) as u8,
                    (s[2] / s[3]) as u8,
                );
            }
        }
    }
}

/// Quantise the six sky faces to 8 bit textures that share one 256 colour
/// palette. Fitting each face its own palette gave every face a different
/// posterised tint, with hard edges where the cube's faces meet; one palette
/// keeps the colour continuous across them. 256 entries hold the nebulae's
/// blues, greens and oranges that 16 flattened to beige. The texels are
/// dithered lightly against it so the darkest gradients (5 bit CLUT channels
/// are coarse there) do not band. Only the first face carries the palette; the
/// others point at it.
#[must_use]
pub fn cook_sky_faces(imgs: &[RgbImage]) -> Vec<CookedTex> {
    let faces: Vec<Vec<(u8, u8, u8)>> = imgs
        .iter()
        .map(|img| {
            sky_box_downscale(img)
                .into_iter()
                .map(sky_to_gamma)
                .collect()
        })
        .collect();
    let all: Vec<(u8, u8, u8)> = faces.iter().flatten().copied().collect();
    let mut pal = median_cut(&all, SKY_PALETTE_SIZE);
    sky_refine_palette(&all, &mut pal);
    // The CLUT holds 5-bit channels, rounded here from the 8-bit mean:
    // dither against what the GPU will show.
    let mut shown = [(0u8, 0u8, 0u8); SKY_PALETTE_SIZE];
    let mut clut = vec![0u16; SKY_PALETTE_SIZE];
    for (i, c) in pal.iter().enumerate().take(SKY_PALETTE_SIZE) {
        let lin = sky_from_gamma(*c);
        let r5 = |v: u8| (v as u16 + 4).min(255) as u8 & 0xf8;
        let snapped = (r5(lin.0), r5(lin.1), r5(lin.2));
        clut[i] = to_bgr555(snapped.0, snapped.1, snapped.2);
        shown[i] = sky_to_gamma(snapped);
    }
    let used = pal.len().min(SKY_PALETTE_SIZE);
    faces
        .iter()
        .enumerate()
        .map(|(face, colors)| {
            let mut pix = vec![0u8; SKY_TEX_SIZE * SKY_TEX_SIZE];
            for y in 0..SKY_TEX_SIZE {
                for x in 0..SKY_TEX_SIZE {
                    let c = colors[y * SKY_TEX_SIZE + x];
                    let t = sky_noise(face, x, y) * SKY_DITHER_AMPLITUDE / 256
                        - SKY_DITHER_AMPLITUDE / 2;
                    let adj = |v: u8| (v as i32 + t).clamp(0, 255) as u8;
                    pix[y * SKY_TEX_SIZE + x] =
                        nearest16(&shown[..used], (adj(c.0), adj(c.1), adj(c.2)));
                }
            }
            CookedTex {
                w: SKY_TEX_SIZE as u16,
                h: SKY_TEX_SIZE as u16,
                clut: [0; 16],
                pix4: Vec::new(),
                eight: Some(EightBitTex {
                    clut: if face == 0 { clut.clone() } else { Vec::new() },
                    pix,
                }),
            }
        })
        .collect()
}

/// A colour as the console stores it, without the mask bit.
#[must_use]
pub fn pack_rgb555(r: u8, g: u8, b: u8) -> u16 {
    ((r as u16 >> 3) & 31) | (((g as u16 >> 3) & 31) << 5) | (((b as u16 >> 3) & 31) << 10)
}

/// Read a miptex's 256-colour palette (RGB triples) from the BSP.
#[must_use]
pub fn read_palette(l: &[u8], mo: usize, w: usize, h: usize) -> Option<[(u8, u8, u8); 256]> {
    let off3 = u32le(l, mo + 36)? as usize;
    let pal = mo + off3 + (w >> 3) * (h >> 3) + 2; // after mip3 + 2-byte count
    let mut p = [(0u8, 0u8, 0u8); 256];
    for (i, e) in p.iter_mut().enumerate() {
        *e = (
            *l.get(pal + i * 3)?,
            *l.get(pal + i * 3 + 1)?,
            *l.get(pal + i * 3 + 2)?,
        );
    }
    Some(p)
}

/// Cook one embedded miptex. Returns the cooked texture + its original
/// (width, height) so UVs (in original texels) can scale to the cooked size. `palette` picks the
/// colours: [`split_palette`] or [`refined_palette`].
#[must_use]
pub fn cook_miptex(
    l: &[u8],
    mo: usize,
    wads: &WadIndex,
    palette: PaletteFn,
) -> (CookedTex, (u32, u32)) {
    let name = miptex_name(l, mo);
    let (mut src, mut src_mo) = (l, mo);
    let (w0, h0) = match (u32le(src, src_mo + 16), u32le(src, src_mo + 20)) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (w as usize, h as usize),
        _ => return (placeholder_tex(), (64, 64)),
    };
    let mut off0 = u32le(src, src_mo + 24).unwrap_or(0) as usize;
    let (w0, h0) = if off0 == 0 {
        match wads.miptex(&name) {
            Some(wad_miptex) => {
                src = wad_miptex;
                src_mo = 0;
                let dims = match (u32le(src, 16), u32le(src, 20)) {
                    (Some(w), Some(h)) if w > 0 && h > 0 => (w as usize, h as usize),
                    _ => return (placeholder_tex(), (w0 as u32, h0 as u32)),
                };
                off0 = u32le(src, 24).unwrap_or(0) as usize;
                dims
            }
            None => return (placeholder_tex(), (w0 as u32, h0 as u32)),
        }
    } else {
        (w0, h0)
    };
    let pal = match read_palette(src, src_mo, w0, h0) {
        Some(p) if off0 != 0 => p,
        _ => return (placeholder_tex(), (w0 as u32, h0 as u32)),
    };
    let fw = final_size(w0 as u32) as usize;
    let fh = final_size(h0 as u32) as usize;
    let px = src_mo + off0;
    // "{..." textures are masked: source palette index 255 is transparent.
    let masked = src.get(src_mo) == Some(&b'{');
    // Box-filter downscale: each cooked texel averages the source texels it
    // covers. Nearest-neighbour decimation kept one texel in sixteen of a
    // 256 px grass or gravel texture and turned its fine noise into camouflage
    // blocks. `idxv` keeps a representative palette index per texel, and
    // only decides transparency (a masked texel is clear when most of its
    // block is).
    let mut idxv: Vec<u8> = Vec::with_capacity(fw * fh);
    let mut avg: Vec<(u8, u8, u8)> = Vec::with_capacity(fw * fh);
    for y in 0..fh {
        let (y0, y1) = (y * h0 / fh, ((y + 1) * h0 / fh).max(y * h0 / fh + 1));
        for x in 0..fw {
            let (x0, x1) = (x * w0 / fw, ((x + 1) * w0 / fw).max(x * w0 / fw + 1));
            let (mut sum, mut n, mut clear, mut total) = ([0u32; 3], 0u32, 0u32, 0u32);
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let i = *src.get(px + sy * w0 + sx).unwrap_or(&0);
                    total += 1;
                    if masked && i == 255 {
                        clear += 1;
                        continue;
                    }
                    let c = pal[i as usize];
                    sum[0] += c.0 as u32;
                    sum[1] += c.1 as u32;
                    sum[2] += c.2 as u32;
                    n += 1;
                }
            }
            let nearest = *src
                .get(px + (y * h0 / fh) * w0 + (x * w0 / fw))
                .unwrap_or(&0);
            if n == 0 || (masked && clear * 2 > total) {
                idxv.push(if masked { 255 } else { nearest });
                avg.push(pal[nearest as usize]);
            } else {
                idxv.push(if nearest == 255 { 0 } else { nearest });
                avg.push((
                    ((sum[0] + n / 2) / n) as u8,
                    ((sum[1] + n / 2) / n) as u8,
                    ((sum[2] + n / 2) / n) as u8,
                ));
            }
        }
    }
    let mut clut = [0u16; 16];
    let mut pix4 = vec![0u8; fw * fh / 2];
    if masked {
        // Slot 0 = 0x0000 (the PS1 GPU skips it); 15 opaque colours in 1..=15.
        let opaque: Vec<(u8, u8, u8)> = idxv
            .iter()
            .zip(&avg)
            .filter(|(&i, _)| i != 255)
            .map(|(_, &c)| c)
            .collect();
        let pal15 = palette(&opaque, 15);
        let n = pal15.len();
        for i in 0..n {
            clut[i + 1] = to_bgr555(pal15[i].0, pal15[i].1, pal15[i].2);
        }
        let map = |t: usize| -> u8 {
            if idxv[t] == 255 || n == 0 {
                0
            } else {
                nearest16(&pal15[..n], avg[t]) + 1
            }
        };
        for i in 0..pix4.len() {
            let hi = if 2 * i + 1 < idxv.len() {
                map(2 * i + 1)
            } else {
                0
            };
            pix4[i] = map(2 * i) | (hi << 4);
        }
    } else {
        let colors: Vec<(u8, u8, u8)> = avg.clone();
        let pal16 = palette(&colors, 16);
        // A texture that is entirely (near-)black (e.g. GoldSrc's `black`, used as
        // a backdrop wall) renders as a solid black region that reads as a missing
        // triangle on a CRT/emulator. Lift it to a faint dark grey so it looks like
        // a wall. Targeted at all-black textures only, so shadow detail in normal
        // textures (which keep their black texels) is untouched.
        let all_black = pal16.iter().all(|c| c.0 < 8 && c.1 < 8 && c.2 < 8);
        for (i, c) in pal16.iter().enumerate() {
            clut[i] = if all_black {
                to_bgr555(28, 28, 28)
            } else {
                to_bgr555(c.0, c.1, c.2)
            };
        }
        for (i, chunk) in colors.chunks(2).enumerate() {
            let lo = nearest16(&pal16, chunk[0]);
            let hi = chunk.get(1).map(|c| nearest16(&pal16, *c)).unwrap_or(0);
            pix4[i] = lo | (hi << 4);
        }
    }
    (
        CookedTex {
            w: fw as u16,
            h: fh as u16,
            clut,
            pix4,
            eight: None,
        },
        (w0 as u32, h0 as u32),
    )
}

/// The palette entry nearest to `c`, the first when several are as near.
#[must_use]
pub fn nearest16(pal: &[(u8, u8, u8)], c: (u8, u8, u8)) -> u8 {
    let mut best = 0u8;
    let mut bd = i32::MAX;
    for (i, p) in pal.iter().enumerate() {
        let (dr, dg, db) = (
            c.0 as i32 - p.0 as i32,
            c.1 as i32 - p.1 as i32,
            c.2 as i32 - p.2 as i32,
        );
        let d = dr * dr + dg * dg + db * db;
        if d < bd {
            bd = d;
            best = i as u8;
        }
    }
    best
}

fn chan(c: (u8, u8, u8), ch: u8) -> u8 {
    match ch {
        0 => c.0,
        1 => c.1,
        _ => c.2,
    }
}

fn box_extent(b: &[(u8, u8, u8)]) -> (u8, i32) {
    let (mut mn, mut mx) = ((255u8, 255u8, 255u8), (0u8, 0u8, 0u8));
    for c in b {
        mn = (mn.0.min(c.0), mn.1.min(c.1), mn.2.min(c.2));
        mx = (mx.0.max(c.0), mx.1.max(c.1), mx.2.max(c.2));
    }
    let (rr, rg, rb) = (
        (mx.0 - mn.0) as i32,
        (mx.1 - mn.1) as i32,
        (mx.2 - mn.2) as i32,
    );
    let ch = if rr >= rg && rr >= rb {
        0
    } else if rg >= rb {
        1
    } else {
        2
    };
    (ch, rr.max(rg).max(rb))
}

/// Picks a texture's palette: at most `count` colours (up to 16) for these texels.
pub type PaletteFn = fn(&[(u8, u8, u8)], usize) -> Vec<(u8, u8, u8)>;

/// The first `count` colours of a median cut to 16.
#[must_use]
pub fn split_palette(colors: &[(u8, u8, u8)], count: usize) -> Vec<(u8, u8, u8)> {
    let mut palette = median_cut(colors, 16);
    palette.truncate(count);
    palette
}

/// A texture's <=`count` colours, as the GPU shows them (5 bits a channel, widened).
///
/// The median cut splits on texel counts, so a texture's few bright texels (the green bars and
/// the lamps on the lab's consoles) were averaged into the grey around them. Lloyd's iteration
/// moves each colour to the mean of the texels it serves, and the result is rounded to what the
/// palette can hold rather than cut down to it, so the texels are matched to the real colours.
#[must_use]
pub fn refined_palette(colors: &[(u8, u8, u8)], count: usize) -> Vec<(u8, u8, u8)> {
    let mut pal = median_cut(colors, count);
    for _ in 0..8 {
        let mut sums = vec![[0u32; 4]; pal.len()];
        for &c in colors {
            let sum = &mut sums[nearest16(&pal, c) as usize];
            for (sum, v) in sum.iter_mut().zip([c.0, c.1, c.2, 1]) {
                *sum += u32::from(v);
            }
        }
        for (c, [r, g, b, n]) in pal.iter_mut().zip(sums) {
            if n > 0 {
                let mean = |sum: u32| ((sum + n / 2) / n) as u8;
                *c = (mean(r), mean(g), mean(b));
            }
        }
    }
    let shown = |v: u8| ((u32::from(v) * 31 + 127) / 255 * 255 / 31) as u8;
    for c in &mut pal {
        *c = (shown(c.0), shown(c.1), shown(c.2));
    }
    pal
}

/// Nearest palette entry (squared-distance) for one colour.
#[must_use]
pub fn nearest_pal_index(pal: &[(u8, u8, u8)], c: (u8, u8, u8)) -> u8 {
    let mut best = 0usize;
    let mut bd = i32::MAX;
    for (i, p) in pal.iter().enumerate() {
        let dr = c.0 as i32 - p.0 as i32;
        let dg = c.1 as i32 - p.1 as i32;
        let db = c.2 as i32 - p.2 as i32;
        let d = dr * dr + dg * dg + db * db;
        if d < bd {
            bd = d;
            best = i;
        }
    }
    best as u8
}

/// A palette of at most `n_target` colours, by median cut.
#[must_use]
pub fn median_cut(colors: &[(u8, u8, u8)], n_target: usize) -> Vec<(u8, u8, u8)> {
    if colors.is_empty() {
        return vec![(110, 110, 110)];
    }
    let mut boxes: Vec<Vec<(u8, u8, u8)>> = vec![colors.to_vec()];
    while boxes.len() < n_target {
        // Split the box with the widest channel range.
        let mut pick = None;
        let mut best = 0i32;
        for (i, b) in boxes.iter().enumerate() {
            if b.len() < 2 {
                continue;
            }
            let (_, r) = box_extent(b);
            if r > best {
                best = r;
                pick = Some(i);
            }
        }
        let Some(bi) = pick else { break };
        let mut b = boxes.swap_remove(bi);
        let (ch, _) = box_extent(&b);
        b.sort_by_key(|c| chan(*c, ch));
        let hi = b.split_off(b.len() / 2);
        boxes.push(b);
        boxes.push(hi);
    }
    boxes
        .iter()
        .map(|b| {
            let (mut r, mut g, mut bl) = (0u32, 0u32, 0u32);
            for c in b {
                r += c.0 as u32;
                g += c.1 as u32;
                bl += c.2 as u32;
            }
            let n = b.len().max(1) as u32;
            ((r / n) as u8, (g / n) as u8, (bl / n) as u8)
        })
        .collect()
}

/// Tone curve applied to every baked lightmap sample.
///
/// This replaces a flat `v * 3 / 2` gain with a hard clamp, which was wrong at
/// both ends of the range and in the middle. Shadows were lifted by the same
/// factor as everything else, so a luxel of 20 reached only 30 and stayed under
/// the 15-bit floor -- measured on the capture gallery, c1a4d-silo put 81% of
/// its frame below luminance 16 and c1a3-canals 51%, both of them maps whose
/// worldspawn does NOT set startdark. At the other end the gain saturated: a
/// luxel of 200 clamped to 255, and because each channel clamped independently
/// a warm (220,180,140) light became (255,255,210), losing its hue. c1a0-walk
/// blew 6% of its frame to pure white.
///
/// A gamma curve fixes all three: it lifts darks far more than mids, it reaches
/// 255 only when the source does, and being monotonic per channel it cannot
/// invent a hue shift. GoldSrc's own ramp lives in the engine, which is not in
/// the released SDK, so this exponent is not a claim about matching Valve's
/// exact constant -- it is tuned against measured capture histograms.
pub const LIGHT_GAMMA: f32 = 1.8;

/// A lightmap byte through the display curve.
#[must_use]
pub fn light_curve(v: u8) -> u8 {
    let n = v as f32 / 255.0;
    (n.powf(1.0 / LIGHT_GAMMA) * 255.0 + 0.5).min(255.0) as u8
}

/// The name of the texture at `mo` in the texture lump.
#[must_use]
pub fn miptex_name(l: &[u8], mo: usize) -> String {
    let name = match l.get(mo..mo + 16) {
        Some(n) => n,
        None => return String::new(),
    };
    let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    String::from_utf8_lossy(&name[..end]).to_string()
}

/// Whether a texture marks something for the map tools and is never drawn.
#[must_use]
pub fn is_tool_texture(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    n == "origin"
        || n == "sky"
        || n == "clip"
        || n == "skip"
        || n == "hint"
        || n == "null"
        || n.starts_with("aaatrigger")
        || n.starts_with("trigger")
}

/// GoldSrc liquid surfaces (`!water`, `!lava`, `!slime`, plus the legacy Quake
/// `*` prefix) render semi-transparent -- you see the geometry below the
/// surface. These become the map's translucent faces (drawn in a second,
/// blended pass over the opaque world).
#[must_use]
pub fn is_translucent_texture(name: &str) -> bool {
    let n = name.trim();
    n.starts_with('!') || n.starts_with('*')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_few_bright_texels_keep_their_colour() {
        // A noisy grey panel with one texel in sixteen green.
        let texels: Vec<(u8, u8, u8)> = (0..4096u32)
            .map(|i| {
                if i % 16 == 0 {
                    (20, 150 + (i / 16 % 8) as u8, 30)
                } else {
                    let v = 20 + (i * 7919 % 101) as u8;
                    (v, v, v + (i % 5) as u8)
                }
            })
            .collect();
        let on_screen = |c: (u8, u8, u8)| {
            let word = to_bgr555(c.0, c.1, c.2);
            let wide = |shift: u16| (u32::from(word >> shift & 31) * 255 / 31) as u8;
            (wide(0), wide(5), wide(10))
        };
        let error = |pal: &[(u8, u8, u8)]| -> i64 {
            texels
                .iter()
                .map(|&c| {
                    let p = on_screen(pal[nearest16(pal, c) as usize]);
                    let d = |a: u8, b: u8| (i64::from(a) - i64::from(b)).pow(2);
                    d(p.0, c.0) + d(p.1, c.1) + d(p.2, c.2)
                })
                .sum()
        };
        let pal = refined_palette(&texels, 16);
        assert!(pal.len() <= 16);
        assert!(error(&pal) < error(&median_cut(&texels, 16)));
        // Every entry survives the trip through the palette word unchanged.
        for c in pal {
            assert_eq!(c, on_screen(c));
        }
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn test_tex(w: u16) -> CookedTex {
        let mut tex = placeholder_tex();
        tex.w = w;
        tex.h = 8;
        tex.pix4 = vec![0; (w as usize * tex.h as usize) / 2];
        tex
    }

    #[test]
    fn sky_faces_share_one_palette_and_keep_a_gradient_smooth() {
        // Two 256 px faces: a dark-to-bright horizontal ramp, and the same
        // ramp reversed. One palette means one CLUT in every face.
        let ramp = |reverse: bool| RgbImage {
            w: 256,
            h: 256,
            pixels: (0..256 * 256)
                .map(|i| {
                    let x = (i % 256) as u32;
                    let v = if reverse { 255 - x } else { x } as u8;
                    (v, v / 2, 255 - v)
                })
                .collect(),
        };
        let faces = cook_sky_faces(&[ramp(false), ramp(true)]);
        assert_eq!(faces.len(), 2);
        fn eight(f: &CookedTex) -> &EightBitTex {
            f.eight.as_ref().expect("sky faces are 8 bit")
        }
        // The first face carries the one palette, the others point at it.
        assert_eq!(eight(&faces[0]).clut.len(), SKY_PALETTE_SIZE);
        assert!(eight(&faces[1]).clut.is_empty());
        let texel = |f: &CookedTex, x: usize, y: usize| eight(f).pix[y * SKY_TEX_SIZE + x];
        // The ramp is not posterised into long flat runs: dithering mixes
        // neighbouring palette entries along it.
        let mut changes = 0;
        for x in 1..SKY_TEX_SIZE {
            changes += (texel(&faces[0], x, 0) != texel(&faces[0], x - 1, 0)) as usize;
        }
        assert!(changes > 20, "{changes} palette changes along the ramp");
        // Mirrored faces see the same palette mirrored, so their mean colours
        // agree (area-averaged, not point-sampled).
        let clut = &eight(&faces[0]).clut;
        let mean = |f: &CookedTex, x: usize| {
            let c = clut[texel(f, x, 5) as usize];
            ((c & 31) + ((c >> 5) & 31) + ((c >> 10) & 31)) as i32
        };
        assert!((mean(&faces[0], 64) - mean(&faces[1], 127 - 64)).abs() <= 24);
    }

    #[test]
    fn tool_textures_are_not_renderable() {
        assert!(is_tool_texture("aaatrigger"));
        assert!(is_tool_texture("clip"));
        assert!(is_tool_texture("origin"));
        assert!(is_tool_texture("sky"));
        assert!(!is_tool_texture("c1a0_labw5"));
    }

    #[test]
    fn compact_used_textures_remaps_triangle_texture_ids() {
        let texs = vec![test_tex(8), test_tex(16), test_tex(32), test_tex(64)];
        let mut tri_tex = vec![2, 0, 2, 1];

        let (compact, stripped, remap) = compact_used_textures(texs, &mut tri_tex, &[]);

        assert_eq!(stripped, 1);
        assert_eq!(tri_tex, vec![0, 1, 0, 2]);
        assert_eq!(compact.len(), 3);
        assert_eq!(compact[0].w, 32);
        assert_eq!(compact[1].w, 8);
        assert_eq!(compact[2].w, 16);
        assert_eq!(remap, vec![1, 2, 0, u16::MAX]);
    }

    #[test]
    fn compact_used_textures_retains_animation_chain_frames() {
        let texs = vec![test_tex(8), test_tex(16), test_tex(32), test_tex(64)];
        let mut tri_tex = vec![2];

        // Ids 0 and 3 are chain siblings of a referenced frame: kept and
        // remapped even though no triangle references them. Id 1 still drops.
        let (compact, stripped, remap) = compact_used_textures(texs, &mut tri_tex, &[0, 3]);

        assert_eq!(stripped, 1);
        assert_eq!(compact.len(), 3);
        assert_eq!(remap, vec![1, u16::MAX, 0, 2]);
    }

    #[test]
    fn tex_anim_chains_group_primary_and_alternate_frames() {
        // Deliberately out of order, mixed case, with an unrelated static
        // texture in between (grouping is on the name after the +N prefix).
        let chains = collect_tex_anim_chains(&names(&[
            "+1generic_113",
            "crate01",
            "+Ageneric_113",
            "+0generic_113",
            "+0lab_pc",
            "+1lab_pc",
        ]));

        assert_eq!(
            chains,
            vec![
                TexAnimChain {
                    primary: vec![3, 0],
                    alt: vec![2],
                },
                TexAnimChain {
                    primary: vec![4, 5],
                    alt: vec![],
                },
            ]
        );
    }

    #[test]
    fn animated_face_keeps_its_authored_alternate_texture_through_compaction() {
        // AM-04 regression shape (c1a0d retinal scanner): the face references
        // ONLY the alternate +a frame; the primary +0/+1 frames enter solely
        // via chain retention. The face must still resolve to +ax after the
        // remap, and the cooked primary chain must carry BOTH +0x and +1x.
        let texs = vec![test_tex(8), test_tex(16), test_tex(32), test_tex(64)];
        let tex_names = names(&["plain", "+0x", "+1x", "+ax"]);
        let mut tri_tex = vec![0, 3, 3];

        let (compact, stripped, chains) =
            compact_textures_with_anim_chains(texs, &mut tri_tex, &tex_names);

        assert_eq!(stripped, 0); // +0x/+1x survive via the chain keep-list
        assert_eq!(compact.len(), 4);
        // The scanner face still points at its authored +ax image (w=64).
        assert_eq!(tri_tex, vec![0, 1, 1]);
        assert_eq!(compact[1].w, 64);
        // The chain kept both primary frames + the alternate, in compact ids
        // bound to the right images (+0x w=16, +1x w=32).
        assert_eq!(
            chains,
            vec![TexAnimChain {
                primary: vec![2, 3],
                alt: vec![1],
            }]
        );
        assert_eq!(compact[2].w, 16);
        assert_eq!(compact[3].w, 32);
    }

    #[test]
    fn tex_anim_chains_drop_gapped_and_single_frame_groups() {
        let chains = collect_tex_anim_chains(&names(&[
            "+0broken", "+2broken", // gap at frame 1: not animated
            "+0lonely", // one frame, no alternate: nothing to cycle or swap
        ]));
        assert!(chains.is_empty());
    }
}
