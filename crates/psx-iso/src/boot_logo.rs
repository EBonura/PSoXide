// SPDX-License-Identifier: GPL-2.0-or-later
//! The 3D logo the console draws on its black boot screen.
//!
//! The boot shell reads a small model from sectors 5 to 11 of the disc and
//! draws it, fading in from black, while the game loads. This module encodes
//! such a model (a TMD file, the format documented in PSX-SPX), checks it the
//! way the shell reads it, and puts it into a disc image. The project's own
//! mark is [`PSOXIDE_LOGO`], which [`IsoBuilder`](crate::IsoBuilder) writes on
//! every disc unless the caller supplies a system area.
//!
//! Below the logo the shell draws the text of sector 4 in five pieces, from a
//! buffer it never clears. A short or empty text leaves some pieces to
//! whatever the stack held, and random letters show. [`BOOT_TEXT`] and
//! [`BLANK_TEXT`] fill all five.
//!
//! What the shell accepts is narrower than TMD:
//!
//! - one object, its primitives directly after the object table;
//! - flat triangles with one normal (mode 0x20) only. An unknown mode byte
//!   makes it reread the same primitive for the rest of the count;
//! - at most [`MAX_TRIANGLES`] triangles, sorted by average depth, back faces
//!   dropped;
//! - at most [`LOGO_BYTES`] bytes.
//!
//! Shells of Japanese consoles compare the logo with a copy in ROM and refuse
//! any other bytes, zeros included, so no disc without that copy starts there
//! through the shell.

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::iso9660::{protect_mode2_form1, RAW_SECTOR_SIZE, SECTOR_SIZE};

/// Sector of the text line, just before the logo.
pub const TEXT_SECTOR: usize = 4;
/// First sector of the logo.
pub const LOGO_SECTOR: usize = 5;
/// Sectors the logo occupies (the shell reads this many).
pub const LOGO_SECTORS: usize = 7;
/// Bytes of text the shell draws from the disc: four pieces of 16 and one of 6.
/// Any shorter last piece it replaces or takes from its own stack.
pub const TEXT_BYTES: usize = 70;
/// The line below the logo. The first two pieces stand side by side, centred
/// below the shell's own word; the other three stand off centre and stay blank.
pub const BOOT_TEXT: &[u8; TEXT_BYTES] =
    b"Built with      PSoXide                                               ";
/// A line that shows nothing.
pub const BLANK_TEXT: &[u8; TEXT_BYTES] = &[b' '; TEXT_BYTES];
/// Bytes of logo a console that checks compares, and the most a logo can hold.
pub const LOGO_BYTES: usize = 0x3278;
/// Triangles the shell has room for.
pub const MAX_TRIANGLES: usize = 600;

/// The PSoXide X. Written by `psx-bootlogo make`; the tool's tests rebuild it.
pub const PSOXIDE_LOGO: &[u8] = include_bytes!("../assets/psoxide-boot-logo.tmd");

const MAGIC: u32 = 0x41;
/// Offsets in the file count from here, the start of the object table.
const TABLE_AT: usize = 12;
const PRIMITIVES_AT: usize = TABLE_AT + 28;
const TRIANGLE_BYTES: usize = 16;
const VECTOR_BYTES: usize = 8;
/// Mode 0x20 (lit flat triangle), no flags, 3 words in, 4 words out.
const TRIANGLE_HEADER: u32 = 0x2000_0304;
const TRIANGLE_CODE: u8 = 0x20;

/// One flat triangle. Corners run clockwise on screen, seen from the front.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Triangle {
    /// Colour before the shell's light and fade.
    pub rgb: [u8; 3],
    /// Index into the normals.
    pub normal: u16,
    /// Indices into the vertices.
    pub corners: [u16; 3],
}

/// A model for the boot screen. Coordinates are x right, y down, z away.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogoModel {
    /// Corner positions.
    pub vertices: Vec<[i16; 3]>,
    /// Normals for the light, 4096 = 1.0.
    pub normals: Vec<[i16; 3]>,
    /// Faces, in any order.
    pub triangles: Vec<Triangle>,
}

/// Why a logo was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogoError {
    /// Larger than [`LOGO_BYTES`].
    TooLarge(usize),
    /// No triangle, or more than [`MAX_TRIANGLES`].
    TriangleCount(usize),
    /// A triangle names a vertex or normal that isn't there.
    Index(usize),
    /// The header or a primitive isn't what the shell reads.
    Layout(&'static str),
    /// The image has no raw Mode 2 Form 1 sector at this LBA.
    Sector(usize),
}

impl fmt::Display for LogoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge(n) => write!(f, "logo is {n} bytes, the limit is {LOGO_BYTES}"),
            Self::TriangleCount(n) => {
                write!(f, "logo has {n} triangles, 1 to {MAX_TRIANGLES} work")
            }
            Self::Index(n) => write!(f, "triangle {n} points outside the model"),
            Self::Layout(what) => write!(f, "not a boot logo: {what}"),
            Self::Sector(lba) => write!(f, "sector {lba} is not raw Mode 2 Form 1"),
        }
    }
}

impl core::error::Error for LogoError {}

impl LogoModel {
    /// Encode as the TMD file the shell reads.
    pub fn encode(&self) -> Result<Vec<u8>, LogoError> {
        let count = self.triangles.len();
        if count == 0 || count > MAX_TRIANGLES {
            return Err(LogoError::TriangleCount(count));
        }
        let vertices_at = PRIMITIVES_AT + count * TRIANGLE_BYTES;
        let normals_at = vertices_at + self.vertices.len() * VECTOR_BYTES;
        let size = normals_at + self.normals.len() * VECTOR_BYTES;
        if size > LOGO_BYTES {
            return Err(LogoError::TooLarge(size));
        }

        let mut out = Vec::with_capacity(size);
        let mut word = |value: u32| out.extend_from_slice(&value.to_le_bytes());
        word(MAGIC);
        word(0); // offsets, not addresses
        word(1); // objects
        word((vertices_at - TABLE_AT) as u32);
        word(self.vertices.len() as u32);
        word((normals_at - TABLE_AT) as u32);
        word(self.normals.len() as u32);
        word((PRIMITIVES_AT - TABLE_AT) as u32);
        word(count as u32);
        word(0); // scale
        for (index, triangle) in self.triangles.iter().enumerate() {
            let [a, b, c] = triangle.corners;
            if usize::from(triangle.normal) >= self.normals.len()
                || triangle
                    .corners
                    .iter()
                    .any(|&corner| usize::from(corner) >= self.vertices.len())
            {
                return Err(LogoError::Index(index));
            }
            let [red, green, blue] = triangle.rgb;
            word(TRIANGLE_HEADER);
            word(u32::from_le_bytes([red, green, blue, TRIANGLE_CODE]));
            word(u32::from(triangle.normal) | u32::from(a) << 16);
            word(u32::from(b) | u32::from(c) << 16);
        }
        for [x, y, z] in self.vertices.iter().chain(&self.normals) {
            word(u32::from(*x as u16) | u32::from(*y as u16) << 16);
            word(u32::from(*z as u16));
        }
        Ok(out)
    }
}

/// Check `logo` the way the shell reads it. Returns its triangle count.
pub fn check_logo(logo: &[u8]) -> Result<usize, LogoError> {
    if logo.len() > LOGO_BYTES {
        return Err(LogoError::TooLarge(logo.len()));
    }
    if logo.len() < PRIMITIVES_AT || !logo.len().is_multiple_of(4) {
        return Err(LogoError::Layout("cut short"));
    }
    let word = |at: usize| {
        let mut bytes = [0u8; 4];
        bytes.copy_from_slice(&logo[at..at + 4]);
        u32::from_le_bytes(bytes)
    };
    if [word(0), word(4), word(8)] != [MAGIC, 0, 1] {
        return Err(LogoError::Layout("header is not a one-object TMD"));
    }
    let count = word(32) as usize;
    if count == 0 || count > MAX_TRIANGLES {
        return Err(LogoError::TriangleCount(count));
    }
    let primitives_end = PRIMITIVES_AT + count * TRIANGLE_BYTES;
    if primitives_end > logo.len() || word(28) as usize != PRIMITIVES_AT - TABLE_AT {
        return Err(LogoError::Layout("primitives out of place"));
    }
    let table = |offset: usize, length: usize| -> Result<u32, LogoError> {
        let (offset, length) = (word(offset) as usize, word(length) as usize);
        let end = length
            .checked_mul(VECTOR_BYTES)
            .and_then(|bytes| bytes.checked_add(offset))
            .and_then(|end| end.checked_add(TABLE_AT));
        match end {
            Some(end) if offset.is_multiple_of(4) && end <= logo.len() => Ok(length as u32),
            _ => Err(LogoError::Layout("vectors out of place")),
        }
    };
    let vertices = table(12, 16)?;
    let normals = table(20, 24)?;
    for index in 0..count {
        let at = PRIMITIVES_AT + index * TRIANGLE_BYTES;
        if word(at) != TRIANGLE_HEADER || logo[at + 7] != TRIANGLE_CODE {
            return Err(LogoError::Layout("a primitive is not a lit flat triangle"));
        }
        let (first, second) = (word(at + 8), word(at + 12));
        if first & 0xffff >= normals
            || first >> 16 >= vertices
            || second & 0xffff >= vertices
            || second >> 16 >= vertices
        {
            return Err(LogoError::Index(index));
        }
    }
    Ok(count)
}

/// A 16-sector system area holding `text` and `logo`, zeros elsewhere.
pub fn system_area_with_logo(text: &[u8; TEXT_BYTES], logo: &[u8]) -> Result<Vec<u8>, LogoError> {
    check_logo(logo)?;
    let mut area = vec![0u8; 16 * SECTOR_SIZE];
    fill(&mut area, text, logo);
    Ok(area)
}

/// Write `text` and `logo` into a cooked image's zeroed system area.
pub(crate) fn fill(area: &mut [u8], text: &[u8; TEXT_BYTES], logo: &[u8]) {
    area[TEXT_SECTOR * SECTOR_SIZE..][..TEXT_BYTES].copy_from_slice(text);
    area[LOGO_SECTOR * SECTOR_SIZE..][..logo.len()].copy_from_slice(logo);
}

/// Put `text` and `logo` into a finished raw image (2352-byte sectors).
///
/// Changes the 2048 data bytes, EDC and ECC of sectors 4 to 11, nothing else.
/// `image` needs only the first 12 sectors. Refuses before the first write if
/// one of the sectors isn't raw Mode 2 Form 1.
pub fn write_boot_screen(
    image: &mut [u8],
    text: &[u8; TEXT_BYTES],
    logo: &[u8],
) -> Result<(), LogoError> {
    let area = system_area_with_logo(text, logo)?;
    let sectors = TEXT_SECTOR..LOGO_SECTOR + LOGO_SECTORS;
    for lba in sectors.clone() {
        let sector = image
            .get(lba * RAW_SECTOR_SIZE..(lba + 1) * RAW_SECTOR_SIZE)
            .ok_or(LogoError::Sector(lba))?;
        let sync = sector[0] == 0 && sector[11] == 0 && sector[1..11] == [0xff; 10];
        if !sync || sector[15] != 2 || sector[18] & 0x20 != 0 {
            return Err(LogoError::Sector(lba));
        }
    }
    for lba in sectors {
        let sector = &mut image[lba * RAW_SECTOR_SIZE..(lba + 1) * RAW_SECTOR_SIZE];
        sector[24..24 + SECTOR_SIZE].copy_from_slice(&area[lba * SECTOR_SIZE..][..SECTOR_SIZE]);
        protect_mode2_form1(sector);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IsoBuilder;

    fn one_triangle() -> LogoModel {
        LogoModel {
            vertices: vec![[-100, 0, 0], [0, -200, 5], [100, 0, -5]],
            normals: vec![[0, 0, 4096]],
            triangles: vec![Triangle {
                rgb: [1, 2, 3],
                normal: 0,
                corners: [0, 1, 2],
            }],
        }
    }

    #[test]
    fn encodes_the_documented_layout() {
        let logo = one_triangle().encode().unwrap();
        let words: Vec<u32> = logo
            .chunks(4)
            .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
            .collect();
        assert_eq!(words[..10], [0x41, 0, 1, 44, 3, 68, 1, 28, 1, 0]);
        assert_eq!(words[10..14], [0x2000_0304, 0x2003_0201, 0, 0x0002_0001]);
        assert_eq!(words[14..16], [0x0000_ff9c, 0]);
        assert_eq!(words[16..18], [0xff38_0000, 5]);
        assert_eq!(words[18..20], [100, 0xfffb]);
        assert_eq!(words[20..], [0, 4096]);
        assert_eq!(check_logo(&logo), Ok(1));
    }

    #[test]
    fn refuses_what_the_shell_cannot_draw() {
        let mut model = one_triangle();
        model.triangles[0].corners[1] = 3;
        assert_eq!(model.encode(), Err(LogoError::Index(0)));
        model = one_triangle();
        model.triangles = vec![model.triangles[0]; MAX_TRIANGLES + 1];
        assert_eq!(model.encode(), Err(LogoError::TriangleCount(601)));
        model = one_triangle();
        model.vertices = vec![[0; 3]; 1700];
        assert!(matches!(model.encode(), Err(LogoError::TooLarge(_))));

        let logo = one_triangle().encode().unwrap();
        assert!(check_logo(&logo[..40]).is_err());
        let mut gouraud = logo.clone();
        gouraud[43] = 0x30;
        assert!(check_logo(&gouraud).is_err());
        assert!(check_logo(&[0; LOGO_BYTES]).is_err());
    }

    #[test]
    fn every_disc_carries_the_logo_and_a_caller_can_replace_it() {
        assert!(check_logo(PSOXIDE_LOGO).is_ok());
        let at = LOGO_SECTOR * SECTOR_SIZE;
        let image = IsoBuilder::new().build();
        assert!(image[..at - SECTOR_SIZE].iter().all(|&b| b == 0));
        assert_eq!(&image[at - SECTOR_SIZE..][..70], BOOT_TEXT);
        assert!(image[at - SECTOR_SIZE + 70..at].iter().all(|&b| b == 0));
        assert_eq!(&image[at..at + PSOXIDE_LOGO.len()], PSOXIDE_LOGO);
        assert!(image[at + PSOXIDE_LOGO.len()..16 * SECTOR_SIZE]
            .iter()
            .all(|&b| b == 0));

        let blank = vec![0u8; 16 * SECTOR_SIZE];
        let image = IsoBuilder::new().system_area(blank).unwrap().build();
        assert!(image[..16 * SECTOR_SIZE].iter().all(|&b| b == 0));
    }

    #[test]
    fn patching_a_blank_disc_equals_building_with_the_logo() {
        let disc = |builder: IsoBuilder| {
            let mut builder = builder;
            builder.add_file("PSX.EXE", vec![0x5a; 5000]);
            builder.build_bin()
        };
        let blank = vec![0u8; 16 * SECTOR_SIZE];
        let mut patched = disc(IsoBuilder::new().system_area(blank).unwrap());
        write_boot_screen(&mut patched, BOOT_TEXT, PSOXIDE_LOGO).unwrap();
        assert!(patched == disc(IsoBuilder::new()));

        patched[7 * RAW_SECTOR_SIZE + 15] = 1;
        let before = patched.clone();
        assert_eq!(
            write_boot_screen(&mut patched, BOOT_TEXT, PSOXIDE_LOGO),
            Err(LogoError::Sector(7))
        );
        assert!(patched == before);
    }
}
