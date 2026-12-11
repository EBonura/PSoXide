//! Checked packages and relocation for fixed-region CD-loaded code/data.
//!
//! The consumer owns CD transport, allocation and scene pinning. A complete,
//! integrity-checked transport buffer is parsed before any image word is copied
//! or relocated. Bind resident imports and flush the instruction cache before
//! publication; trap incoming imports and flush before eviction reuses memory.
//! This first format has no cross-module imports. Its borrowed views must not
//! outlive the transport buffer. Execution/data leases remain consumer policy.

/// Five-word package magic used by the existing HK module transport: a window
/// package, installed inside one signed-low 64 KiB window ([`placement`]).
pub const MAGIC: u32 = 0x444d_4b48;
/// Magic of an anywhere package: the same five-word layout, installed at any word
/// address. Its self `lui`s are relocated by group ([`HI16_GROUP`], [`Relocator`]).
pub const MAGIC_ANYWHERE: u32 = 0x414d_4b48;

/// Invalid package, placement or relocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// A header, image or fixup lies outside its declared range.
    Bounds,
    /// An unsupported relocation kind was present.
    Kind,
    /// Code spans more than one signed-low-half 64 KiB window, or the LO16s of
    /// one self `lui` would need different high halves where it is installed.
    Window,
    /// A direct jump cannot represent its destination.
    Jump,
}

/// A checked module borrowing the complete transport buffer.
pub struct Package<'a> {
    /// Consumer-defined identity.
    pub id: u32,
    /// Code and immutable data words.
    pub image: &'a [u32],
    /// Encoded kind/byte-offset fixups.
    pub fixups: &'a [u32],
    /// Exclusive executable prefix boundary.
    pub code_end: u32,
    /// An anywhere package ([`MAGIC_ANYWHERE`]), else a window package.
    pub anywhere: bool,
}
impl<'a> Package<'a> {
    /// Parse one checked package and return the next package's words.
    /// Empty inlined-away modules and data-only modules are supported.
    pub fn parse(words: &'a [u32]) -> Result<(Self, &'a [u32]), Error> {
        let header = words.get(..5).ok_or(Error::Bounds)?;
        let anywhere = match header[0] {
            MAGIC => false,
            MAGIC_ANYWHERE => true,
            _ => return Err(Error::Bounds),
        };
        let image_end = 5usize
            .checked_add(header[2] as usize)
            .ok_or(Error::Bounds)?;
        let end = image_end
            .checked_add(header[3] as usize)
            .ok_or(Error::Bounds)?;
        let image = words.get(5..image_end).ok_or(Error::Bounds)?;
        let fixups = words.get(image_end..end).ok_or(Error::Bounds)?;
        let bytes = image.len().checked_mul(4).ok_or(Error::Bounds)?;
        if header[4] as usize > bytes || header[4] & 3 != 0 {
            return Err(Error::Bounds);
        }
        let mut order = Order::new(anywhere);
        for &fixup in fixups {
            let offset = fixup & 0x0fff_ffff;
            if offset & 3 != 0 || offset as usize >= bytes {
                return Err(Error::Bounds);
            }
            order.next(fixup >> 28)?;
        }
        order.end()?;
        Ok((
            Self {
                id: header[1],
                image,
                fixups,
                code_end: header[4],
                anywhere,
            },
            &words[end..],
        ))
    }
}

/// Fixup kind: a J/JAL to the image's own code.
pub const J26: u32 = 1;
/// Fixup kind: a window package's self `lui`, given the loaded window.
pub const HI16: u32 = 2;
/// Fixup kind: a self LO16 (load, store or `addiu` offset), given the low half of
/// its loaded target. In an anywhere package it is a member of the group before it.
pub const LO16: u32 = 3;
/// Fixup kind: a whole-word self address.
pub const W32: u32 = 4;
/// Fixup kind, anywhere packages only: a self `lui`, opening a group. The records
/// up to the next non-member are the LO16s its value reaches; the first gives the
/// `lui` its loaded high half (with that LO16's carry), every other must agree.
pub const HI16_GROUP: u32 = 5;
/// Fixup kind, anywhere packages only: a group member whose LO16 an earlier record
/// already relocated; its carry is checked, its word is not written again.
pub const LO16_CHECK: u32 = 6;

/// The alignment that keeps every target of one `lui` group (linked addresses
/// `low..=high`, one signed window at the link) in one signed window wherever the
/// image is installed, given the load address keeps the link address's residue
/// modulo it: the smallest power of two, at least a word, with no multiple of it
/// in `low + 1..=high`. A group whose span crosses every such boundary needs the
/// whole 64 KiB residue, where the link itself proves it.
#[must_use]
pub const fn group_align(low: u32, high: u32) -> u32 {
    let mut align = 4;
    while align < 0x10000 {
        if low / align == high / align {
            return align;
        }
        align <<= 1;
    }
    0x10000
}

/// Centre of the signed-low-half address window.
pub const fn window(address: u32) -> u32 {
    address.wrapping_add(0x8000) & 0xffff_0000
}

/// Check alignment/range and the code window before copying into a fixed arena.
pub fn placement(address: u32, bytes: u32, code: bool) -> Result<(), Error> {
    let last = address
        .checked_add(bytes.checked_sub(1).ok_or(Error::Bounds)?)
        .ok_or(Error::Bounds)?;
    if address & 3 != 0 || bytes & 3 != 0 {
        return Err(Error::Bounds);
    }
    if code && window(address) != window(last) {
        return Err(Error::Window);
    }
    Ok(())
}

/// The first address at or above `address` where an image of `bytes` may start: a
/// word address for data and anywhere packages, else one whose code stays inside
/// one signed-low window (the start of the next window when it would straddle).
/// `None` when no such address is representable.
#[must_use]
pub fn next_place(address: u32, bytes: u32, code: bool, anywhere: bool) -> Option<u32> {
    let address = address.checked_add(3)? & !3;
    if !code || anywhere || placement(address, bytes, true).is_ok() {
        return Some(address);
    }
    let next = window(address).checked_add(0x8000)?;
    placement(next, bytes, true).is_ok().then_some(next)
}

// The record order a package's fixups must keep. In an anywhere package every
// LO16 record belongs to the group a HI16 record opened, and every group has a
// member; a window package's records are independent.
#[derive(Clone, Copy, Debug)]
struct Order {
    anywhere: bool,
    // 0 no group open, 1 a group awaiting its first member, 2 a group with one.
    group: u8,
}
impl Order {
    const fn new(anywhere: bool) -> Self {
        Self { anywhere, group: 0 }
    }
    fn next(&mut self, kind: u32) -> Result<(), Error> {
        self.group = match (self.anywhere, kind) {
            (false, J26..=W32) => return Ok(()),
            (true, J26 | W32) if self.group != 1 => 0,
            (true, HI16_GROUP) if self.group != 1 => 1,
            (true, LO16 | LO16_CHECK) if self.group != 0 => 2,
            _ => return Err(Error::Kind),
        };
        Ok(())
    }
    fn end(&self) -> Result<(), Error> {
        if self.group == 1 {
            return Err(Error::Kind);
        }
        Ok(())
    }
}

/// Applies a package's fixups in order, one record at a time (so a loader can
/// spread them over frames or take them as a CD read delivers them), relocating
/// the image in place. A window package's records are [`relocate`]d alone. In an
/// anywhere package a self `lui` is written from the carry of its group's first
/// LO16; every other member must give the same high half, else [`Error::Window`]
/// (the image cannot run where it was placed; the packer only emits groups whose
/// targets share a word, which can never disagree).
#[derive(Clone, Copy, Debug)]
pub struct Relocator {
    linked: u32,
    loaded: u32,
    order: Order,
    // The open group's `lui` word index and linked high half.
    site: usize,
    high: u32,
    // Its loaded high half, once the first member has set it.
    written: Option<u32>,
}
impl Relocator {
    /// Relocate an image linked at `linked` and installed at `loaded`.
    #[must_use]
    pub const fn new(linked: u32, loaded: u32, anywhere: bool) -> Self {
        Self {
            linked,
            loaded,
            order: Order::new(anywhere),
            site: 0,
            high: 0,
            written: None,
        }
    }
    /// Apply one fixup word to `image` (the installed image words).
    ///
    /// # Errors
    /// [`Error::Bounds`] for a site outside `image`, [`Error::Kind`] for a kind or
    /// record order the package's form does not allow, [`Error::Window`] for a group
    /// member whose carry disagrees, and a window record's [`relocate`] error.
    pub fn apply(&mut self, image: &mut [u32], fixup: u32) -> Result<(), Error> {
        let offset = fixup & 0x0fff_ffff;
        let kind = fixup >> 28;
        let index = offset as usize / 4;
        if offset & 3 != 0 || index >= image.len() {
            return Err(Error::Bounds);
        }
        self.order.next(kind)?;
        let word = image[index];
        if !self.order.anywhere || matches!(kind, J26 | W32) {
            image[index] = relocate(word, kind, self.linked, self.loaded, offset)?;
            return Ok(());
        }
        let delta = self.loaded.wrapping_sub(self.linked);
        if kind == HI16_GROUP {
            self.site = index;
            self.high = word & 0xffff;
            self.written = None;
            return Ok(());
        }
        let low = if kind == LO16 {
            word
        } else {
            word.wrapping_sub(delta)
        };
        let target = (self.high << 16)
            .wrapping_add(low as u16 as i16 as i32 as u32)
            .wrapping_add(delta);
        let high = target.wrapping_add(0x8000) >> 16;
        match self.written {
            None => {
                image[self.site] = (image[self.site] & 0xffff_0000) | high;
                self.written = Some(high);
            }
            Some(written) if written != high => return Err(Error::Window),
            Some(_) => {}
        }
        if kind == LO16 {
            image[index] = (word & 0xffff_0000) | (target & 0xffff);
        }
        Ok(())
    }
    /// After the last fixup: refuses a group left without a member.
    ///
    /// # Errors
    /// [`Error::Kind`] when the last group has no member.
    pub fn finish(&self) -> Result<(), Error> {
        self.order.end()
    }
}

/// Rebind a statically checked import or trap instruction. This computes a
/// word; storing it and synchronizing I-cache remain the consumer's responsibility.
pub fn direct(word: u32, kind: u32, target: u32, site: u32) -> Result<u32, Error> {
    Ok(match kind {
        1 => {
            if target & 3 != 0 || target & 0xf000_0000 != site.wrapping_add(4) & 0xf000_0000 {
                return Err(Error::Jump);
            }
            (word & 0xfc00_0000) | ((target >> 2) & 0x03ff_ffff)
        }
        2 => (word & 0xffff_0000) | (window(target) >> 16),
        3 => (word & 0xffff_0000) | (target.wrapping_sub(window(target)) & 0xffff),
        4 => target,
        _ => return Err(Error::Kind),
    })
}

/// Relocate a checked self-reference, retaining its instruction opcode.
/// `offset` is the actual instruction offset, including for J26 PC+4 rules.
pub fn relocate(word: u32, kind: u32, linked: u32, loaded: u32, offset: u32) -> Result<u32, Error> {
    let delta = loaded.wrapping_sub(linked);
    Ok(match kind {
        1 => {
            let source = linked.checked_add(offset).ok_or(Error::Bounds)?;
            let target = (source.wrapping_add(4) & 0xf000_0000) | ((word & 0x03ff_ffff) << 2);
            direct(
                word,
                1,
                target.wrapping_add(delta),
                loaded.checked_add(offset).ok_or(Error::Bounds)?,
            )?
        }
        2 => (word & 0xffff_0000) | (window(loaded) >> 16),
        3 => {
            let offset =
                ((word as u16 as i16) as i32).wrapping_sub((linked as u16 as i16) as i32) as u32;
            (word & 0xffff_0000)
                | (loaded.wrapping_add(offset).wrapping_sub(window(loaded)) & 0xffff)
        }
        4 => word.wrapping_add(delta),
        _ => return Err(Error::Kind),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn package_bounds_empty_data_and_concatenation() {
        let words = [
            MAGIC,
            3,
            1,
            1,
            4,
            0x0800_0000,
            0x1000_0000,
            MAGIC,
            4,
            0,
            0,
            0,
        ];
        let (p, next) = Package::parse(&words).unwrap();
        assert_eq!(p.id, 3);
        assert_eq!(p.code_end, 4);
        assert!(Package::parse(next).unwrap().0.image.is_empty());
        for bad in [0x1000_0004, 0x1000_0001, 0x5000_0000] {
            let mut invalid = words;
            invalid[6] = bad;
            assert!(Package::parse(&invalid).is_err());
        }
        assert!(Package::parse(&words[..6]).is_err());
        assert!(Package::parse(&[MAGIC, 2, 1, 0, 0, 42]).is_ok());
    }
    #[test]
    fn arbitrary_link_low_half_and_real_jump_pc() {
        assert_eq!(
            relocate(0x2421_1020, 3, 0x8040_1000, 0x801d_9000, 0).unwrap(),
            0x2421_9020
        );
        assert_eq!(
            relocate(0x3c01_8040, 2, 0x8040_1000, 0x801d_9000, 0).unwrap(),
            0x3c01_801e
        );
        assert_eq!(
            relocate(0x8040_1020, 4, 0x8040_1000, 0x801d_9000, 0).unwrap(),
            0x801d_9020
        );
        assert_eq!(
            relocate(0x0c00_0000, 1, 0x8fff_fffc, 0x801d_8000, 0).unwrap(),
            direct(0x0c00_0000, 1, 0x801d_8004, 0x801d_8000).unwrap()
        );
        assert_eq!(
            direct(0x0c00_0000, 1, 0x9000_0000, 0x8fff_fff8),
            Err(Error::Jump)
        );
    }
    // Apply `fixups` to `image` linked at `linked` and installed at `loaded`.
    fn relocated(
        image: &[u32],
        fixups: &[u32],
        linked: u32,
        loaded: u32,
        anywhere: bool,
    ) -> Result<std::vec::Vec<u32>, Error> {
        let mut image = image.to_vec();
        let mut relocator = Relocator::new(linked, loaded, anywhere);
        for &fixup in fixups {
            relocator.apply(&mut image, fixup)?;
        }
        relocator.finish()?;
        Ok(image)
    }
    fn formed(high: u32, low: u32) -> u32 {
        (high << 16).wrapping_add(low as u16 as i16 as i32 as u32)
    }
    #[test]
    fn a_group_carries_its_lo16_across_the_0x8000_boundary() {
        // lui $1, 0x8041; lw $2, 0x7ffc($1): linked target 0x80417ffc, image at 0x80408000.
        let linked = 0x8040_8000;
        let image = [0x3c01_8041, 0x8c22_7ffc];
        let fixups = [HI16_GROUP << 28, LO16 << 28 | 4];
        for (loaded, target) in [
            (0x8010_0000, 0x8010_fffc), // stays below the boundary
            (0x8010_0004, 0x8011_0000), // the low half wraps to 0: a carry into the high half
            (0x8010_0008, 0x8011_0004),
            (0x800f_8000, 0x8010_7ffc), // exactly at 0x7ffc: no carry yet
            (0x800f_8004, 0x8010_8000), // 0x8000: negative low half, the high half rounds up
        ] {
            let out = relocated(&image, &fixups, linked, loaded, true).unwrap();
            assert_eq!(formed(out[0], out[1]), target, "loaded {loaded:#x}");
            assert_eq!(out[0] >> 16, 0x3c01);
            assert_eq!(out[1] >> 16, 0x8c22);
        }
    }
    #[test]
    fn a_negative_lo16_relocates_on_either_side_of_a_window() {
        // lui $1, 0x8041; sw $0, -0x10($1): target 0x8040fff0, the image's first word at 0x80408000.
        let linked = 0x8040_8000;
        let image = [0x3c01_8041, 0xac20_fff0];
        let fixups = [HI16_GROUP << 28, LO16 << 28 | 4];
        for loaded in [0x8010_0000, 0x8010_8010, 0x8010_8014, 0x801f_fffc] {
            let out = relocated(&image, &fixups, linked, loaded, true).unwrap();
            assert_eq!(
                formed(out[0], out[1]),
                0x8040_fff0u32.wrapping_sub(linked).wrapping_add(loaded)
            );
        }
        // Where the window form may go, both forms give the same words.
        let window = [HI16 << 28, LO16 << 28 | 4];
        assert_eq!(
            relocated(&image, &window, linked, 0x8010_8000, false).unwrap(),
            relocated(&image, &fixups, linked, 0x8010_8000, true).unwrap()
        );
    }
    #[test]
    fn a_shared_lui_writes_once_and_checks_every_other_carry() {
        // lui $1 serves lw 0x10($1), lw 0x14($1) and a LO16 a second lui reaches again.
        let linked = 0x8040_8000;
        let image = [
            0x3c01_8041,
            0x8c22_8010,
            0x8c23_8014,
            0x3c01_8041,
            0x8c24_8010,
        ];
        let fixups = [
            HI16_GROUP << 28,
            LO16 << 28 | 4,
            LO16 << 28 | 8,
            HI16_GROUP << 28 | 12,
            LO16_CHECK << 28 | 4,
            LO16 << 28 | 16,
        ];
        for loaded in (0x8010_0000u32..0x8010_0100).step_by(4) {
            let out = relocated(&image, &fixups, linked, loaded, true).unwrap();
            let delta = loaded.wrapping_sub(linked);
            for (high, low) in [(0, 1), (0, 2), (3, 1), (3, 4)] {
                assert_eq!(
                    formed(out[high], out[low]),
                    formed(image[high], image[low]).wrapping_add(delta)
                );
            }
        }
        // Two LO16s of one `lui` whose targets fall on either side of a boundary where the
        // image lands: no high half serves both.
        let split = [0x3c01_8041, 0x8c22_7ff8, 0x8c23_7ffc];
        let group = [HI16_GROUP << 28, LO16 << 28 | 4, LO16 << 28 | 8];
        assert!(relocated(&split, &group, linked, 0x8010_8000, true).is_ok());
        assert_eq!(
            relocated(&split, &group, linked, 0x8010_8004, true),
            Err(Error::Window)
        );
    }
    #[test]
    fn anywhere_records_keep_their_group_order() {
        let image = [0x3c01_8041, 0x8c22_7ffc, 0x0800_0000, 0];
        for bad in [
            &[LO16 << 28 | 4][..],                        // a member before any group
            &[HI16_GROUP << 28],                          // a group without a member
            &[HI16_GROUP << 28, J26 << 28 | 8],           // closed before its first member
            &[HI16_GROUP << 28, HI16_GROUP << 28],        // a second head before a member
            &[HI16 << 28, LO16 << 28 | 4],                // a window HI16 in an anywhere package
            &[HI16_GROUP << 28, LO16 << 28 | 4, 7 << 28], // an unknown kind
        ] {
            assert_eq!(
                relocated(&image, bad, 0x8040_8000, 0x8010_0000, true),
                Err(Error::Kind),
                "{bad:x?}"
            );
            let mut words = std::vec![MAGIC_ANYWHERE, 1, 4, bad.len() as u32, 12];
            words.extend_from_slice(&image);
            words.extend_from_slice(bad);
            assert_eq!(Package::parse(&words).err(), Some(Error::Kind));
        }
        // A window package keeps refusing the group kinds.
        let mut words = std::vec![MAGIC, 1, 4, 2, 12];
        words.extend_from_slice(&image);
        words.extend_from_slice(&[HI16_GROUP << 28, LO16 << 28 | 4]);
        assert_eq!(Package::parse(&words).err(), Some(Error::Kind));
        words[0] = MAGIC_ANYWHERE;
        let (package, _) = Package::parse(&words).unwrap();
        assert!(package.anywhere);
    }
    #[test]
    fn group_alignment_and_next_place() {
        assert_eq!(group_align(0x8040_1000, 0x8040_1000), 4);
        assert_eq!(group_align(0x8040_1000, 0x8040_1003), 4);
        assert_eq!(group_align(0x8040_1000, 0x8040_1004), 8);
        assert_eq!(group_align(0x8040_0ffc, 0x8040_1000), 0x2000);
        assert_eq!(group_align(0x8040_7ffc, 0x8040_8000), 0x10000);
        // A window package's code skips to the next window; anywhere it stays.
        assert_eq!(next_place(0x801d_7ffc, 8, true, false), Some(0x801d_8000));
        assert_eq!(next_place(0x801d_7ffc, 8, true, true), Some(0x801d_7ffc));
        assert_eq!(next_place(0x801d_7ffa, 8, false, false), Some(0x801d_7ffc));
        assert_eq!(next_place(0x801d_8000, 0x10004, true, false), None);
        assert_eq!(
            next_place(0x801d_8000, 0x10004, true, true),
            Some(0x801d_8000)
        );
    }
    #[test]
    fn destination_window_and_arithmetic_bounds() {
        assert_eq!(placement(0x801d_7ffc, 8, true), Err(Error::Window));
        assert!(placement(0x801d_8000, 0x10000, true).is_ok());
        assert!(placement(0xffff_fffc, 8, false).is_err());
        assert!(placement(0x801d_8000, 0, true).is_err());
    }
}
