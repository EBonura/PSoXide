// SPDX-License-Identifier: GPL-2.0-or-later
//! The standard PlayStation 1 memory-card filesystem, on top of any [`Block`].
//!
//! Layout (matching the BIOS / PCSX-Redux formatted image, so saves are visible
//! in the console's card manager):
//!
//! ```text
//! block 0  = directory
//!   frame 0        "MC" header + XOR checksum
//!   frames 1..=15  one directory entry per data block 1..=15
//!   frames 16..=35 broken-sector list (0xFF)
//! blocks 1..=15 = 8 KiB data blocks
//!   a saved file's first block:
//!     frame 0      "SC" title header + 16-colour icon CLUT
//!     frame 1      16x16 4bpp icon
//!     frames 2..63 payload
//!   continuation blocks: 64 payload frames
//! ```
//!
//! Directory entry (128 bytes):
//! `[0]` alloc state, `[4..8]` size LE, `[8..10]` next-block link LE,
//! `[10..30]` NUL-terminated name, `[127]` XOR checksum of `[0..127)`.
//! In a continuation entry this crate also writes the file's name at `[32..52]`, bytes the format
//! leaves unused, so a block that a cut-off save left behind can be told from another game's.

use crate::{
    Block, Card, Entry, Error, Result, SaveIcon, CONTAINER_LEN, CONTAINER_MAGIC, DATA_BLOCKS,
    FLAG_COMPRESSED, FRAMES_PER_BLOCK, FRAME_SIZE, MAX_NAME_LEN,
};

/// The directory-entry layout, shared with any program that reads a card's directory itself (the
/// restored games' BIOS-style card layer): field offsets, allocation states, the free test and
/// the XOR checksum of a 128-byte entry.
pub mod dir {
    use super::{Chain, DirOptions};
    use crate::{Block, Error, Result, DATA_BLOCKS, FRAME_SIZE, MAX_NAME_LEN};

    /// Offset of the allocation state byte.
    pub const E_STATE: usize = 0;
    /// Offset of the little-endian file size (first block only).
    pub const E_SIZE: usize = 4;
    /// Offset of the little-endian next-block link.
    pub const E_LINK: usize = 8;
    /// Offset of the NUL-terminated name.
    pub const E_NAME: usize = 10;
    /// Offset of the owning file's name in a continuation entry this crate wrote.
    pub const E_OWNER: usize = 32;
    /// Offset of the XOR checksum of bytes `0..127`.
    pub const E_CHK: usize = 127;

    /// State of a file's first block.
    pub const ST_FIRST: u8 = 0x51;
    /// State of a file's middle block.
    pub const ST_MIDDLE: u8 = 0x52;
    /// State of a file's last block.
    pub const ST_LAST: u8 = 0x53;
    /// State of a free (formatted) block.
    pub const ST_FREE: u8 = 0xa0;
    /// The link value that ends a chain.
    pub const LINK_NONE: u16 = 0xffff;
    /// A block is free if its state's high nibble is `0xA` (formatted or deleted).
    #[must_use]
    pub fn is_free(state: u8) -> bool {
        state & 0xf0 == 0xa0
    }

    /// [`checksum`] always inlined: the same XOR, for a caller that has its own loop inline today
    /// (the restored games' card layer): through the call form the loop is an outlined function
    /// and a call, 148 B more in its `open`. `checksum` itself is unchanged.
    #[inline(always)]
    #[must_use]
    pub fn checksum_inline(frame: &[u8; FRAME_SIZE]) -> u8 {
        frame[..E_CHK].iter().fold(0u8, |a, &b| a ^ b)
    }

    /// XOR of a frame's first 127 bytes (the directory checksum).
    #[must_use]
    #[optimize(size)]
    pub fn checksum(frame: &[u8; FRAME_SIZE]) -> u8 {
        frame[..E_CHK].iter().fold(0u8, |a, &b| a ^ b)
    }

    /// The fifteen directory entries (frames 1 to 15 of block 0), for a program that reads them
    /// once and walks them in place with [`find_in`] and [`chain_in`].
    pub type Directory = [[u8; FRAME_SIZE]; DATA_BLOCKS];

    /// Read the directory from `dev` into `out`: the `MC` header frame first, then the fifteen
    /// entries in order. Unless `options` accepts a bad checksum, an entry whose XOR checksum does
    /// not match ends the read. Only `accept_bad_checksum` is consulted.
    ///
    /// # Errors
    ///
    /// [`Error::NotFormatted`] when frame 0 does not start with `MC`, [`Error::Corrupt`] on a
    /// checksum mismatch that is not accepted, or what the device reports.
    #[optimize(size)]
    pub fn read_into<B: Block>(
        dev: &mut B,
        options: DirOptions,
        out: &mut Directory,
    ) -> Result<()> {
        let mut head = [0u8; FRAME_SIZE];
        dev.read_frame(0, &mut head)?;
        if head[0] != b'M' || head[1] != b'C' {
            return Err(Error::NotFormatted);
        }
        for (i, e) in out.iter_mut().enumerate() {
            dev.read_frame(1 + i as u16, e)?;
            if !options.accept_bad_checksum && checksum_inline(e) != e[E_CHK] {
                return Err(Error::Corrupt);
            }
        }
        Ok(())
    }

    /// The index of the first file whose first-block entry matches `name`, walking `dir` in
    /// place (nothing is copied): the walk [`Card::find_with`] does over a card, over a directory
    /// already read. Only `wildcards` is consulted (`?` any one character, `*` the rest);
    /// checksums are [`read_into`]'s concern.
    #[must_use]
    #[optimize(size)]
    pub fn find_in(dir: &Directory, name: &[u8], options: DirOptions) -> Option<usize> {
        (0..DATA_BLOCKS).find(|&i| {
            dir[i][E_STATE] == ST_FIRST && entry_matches(name, &dir[i], E_NAME, options.wildcards)
        })
    }

    /// A file's blocks from its first entry, following links in `dir` in place as the BIOS does:
    /// the chain ends at the last-block state, at a link out of range or at fifteen blocks, and
    /// the blocks so far are returned. The state of a linked block is not examined. This is
    /// [`Card::chain_with`] with `stop_at_bad_link` over a directory already read.
    ///
    /// # Panics
    ///
    /// If `first` is not below fifteen.
    #[must_use]
    #[optimize(size)]
    pub fn chain_in(dir: &Directory, first: usize) -> Chain {
        let (mut blocks, mut len, mut i) = ([0u8; DATA_BLOCKS], 0, first);
        while len < DATA_BLOCKS {
            blocks[len] = i as u8 + 1;
            len += 1;
            let link = u16::from_le_bytes([dir[i][E_LINK], dir[i][E_LINK + 1]]) as usize;
            if dir[i][E_STATE] == ST_LAST || link >= DATA_BLOCKS {
                break;
            }
            i = link;
        }
        Chain { blocks, len }
    }

    /// Does `pattern` match the NUL-terminated name at `at` in `entry`: exactly, or with `wildcards`
    /// where `?` is any one character and `*` is the rest of the name (even an empty rest)?
    /// A name with no NUL in its twenty bytes is twenty long.
    #[optimize(size)]
    pub(super) fn entry_matches(
        pattern: &[u8],
        entry: &[u8; FRAME_SIZE],
        at: usize,
        wildcards: bool,
    ) -> bool {
        let name = &entry[at..at + MAX_NAME_LEN + 1];
        let len = name.iter().position(|&b| b == 0).unwrap_or(MAX_NAME_LEN);
        let name = &name[..len];
        let mut i = 0;
        for &p in pattern {
            match p {
                b'*' if wildcards => return true,
                b'?' if wildcards && i < name.len() => {}
                c if i < name.len() && name[i] == c => {}
                _ => return false,
            }
            i += 1;
        }
        i == name.len()
    }
}

/// How a directory walk treats a damaged or pattern-bearing card, for a program that must behave
/// as the console BIOS does (the restored games' card layer). The default, [`STRICT`](Self::STRICT),
/// is what [`Card::find`], [`Card::chain`] and [`Card::read_dir`] do; those functions are
/// unchanged. Use through [`Card::read_dir_with`], [`Card::find_with`] and [`Card::chain_with`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DirOptions {
    /// Take a directory frame whose XOR checksum does not match as it is.
    pub accept_bad_checksum: bool,
    /// In [`Card::find_with`], read `?` as any one character and `*` as the rest of the name.
    pub wildcards: bool,
    /// In [`Card::chain_with`], end the chain at a link out of range, at a repeat of the
    /// fifteen-block limit or at the last block, instead of returning [`Error::Corrupt`]. The
    /// state byte of a linked block is not examined (only the last-block state ends the chain),
    /// as the BIOS follows links.
    pub stop_at_bad_link: bool,
}

impl DirOptions {
    /// What [`Card::find`], [`Card::chain`] and [`Card::read_dir`] do.
    pub const STRICT: Self = Self {
        accept_bad_checksum: false,
        wildcards: false,
        stop_at_bad_link: false,
    };
    /// All three options on: the console BIOS's directory behaviour.
    pub const BIOS: Self = Self {
        accept_bad_checksum: true,
        wildcards: true,
        stop_at_bad_link: true,
    };

    /// `self` with a bad checksum accepted.
    #[must_use]
    pub const fn accepting_bad_checksum(mut self) -> Self {
        self.accept_bad_checksum = true;
        self
    }

    /// `self` with `?` and `*` wildcards in a find.
    #[must_use]
    pub const fn with_wildcards(mut self) -> Self {
        self.wildcards = true;
        self
    }

    /// `self` with a chain that stops at a bad link.
    #[must_use]
    pub const fn stopping_at_bad_link(mut self) -> Self {
        self.stop_at_bad_link = true;
        self
    }
}

#[cfg(test)]
mod reference;

use dir::{
    checksum, is_free, E_CHK, E_LINK, E_NAME, E_OWNER, E_SIZE, E_STATE, LINK_NONE, ST_FIRST,
    ST_FREE, ST_LAST, ST_MIDDLE,
};

// Title (`SC`) header offsets within a file's first frame.
const T_ICON_FLAG: usize = 2;
const T_BLOCKS: usize = 3;
const T_TITLE: usize = 4;
const T_TITLE_LEN: usize = 64;
const T_CLUT: usize = 0x60;

/// Payload frames in a file's first block (title + icon consume 2 frames).
const FIRST_BLOCK_FRAMES: usize = FRAMES_PER_BLOCK - 2;
/// Payload bytes in a file's first block.
const FIRST_BLOCK_CAP: usize = FIRST_BLOCK_FRAMES * FRAME_SIZE; // 7936
/// Payload bytes in a continuation block.
const BLOCK_CAP: usize = FRAMES_PER_BLOCK * FRAME_SIZE; // 8192

/// Blocks needed to hold `total` payload bytes (including the container header).
pub(crate) const fn blocks_for(total: usize) -> usize {
    if total <= FIRST_BLOCK_CAP {
        1
    } else {
        1 + (total - FIRST_BLOCK_CAP).div_ceil(BLOCK_CAP)
    }
}

#[inline(always)]
fn read_u32(buf: &[u8]) -> u32 {
    psx_math::le::read_u32_inline(buf, 0)
}

// --------------------------------------------------------------------------
// A file's block chain: physical block numbers (1..=15), in order.
// --------------------------------------------------------------------------

/// A file's block chain: physical block numbers (1..=15), in order ([`Card::chain`]).
#[non_exhaustive]
pub struct Chain {
    /// The physical block numbers in order; `blocks[..len]` is valid.
    pub blocks: [u8; DATA_BLOCKS],
    /// How many blocks the chain holds.
    pub len: usize,
}

// --------------------------------------------------------------------------
// The filesystem over one device.
// --------------------------------------------------------------------------

/// The directory size as a loop bound LLVM cannot see through. With the constant, every loop over
/// the directory unrolled fifteen copies of the entry read.
#[inline(always)]
fn block_count() -> usize {
    core::hint::black_box(DATA_BLOCKS)
}

/// One operation in progress: the device, the one frame every step works on, the block chain of
/// the file in hand and the position in it.
///
/// It calls its device directly, so a program links one copy for each card type it uses. A copy
/// shared through function pointers is smaller for a program with two types, but the stack guard
/// refuses a call through a register, and a trait object's table would sit in resident data and
/// point into an overlay that is not loaded. The entry points are never inlined, so the copy
/// stays size-optimised: an inlined `#[optimize(size)]` function takes on its caller's
/// optimisation level.
pub(crate) struct Fs<'a, D: Block> {
    dev: &'a mut D,
    frame: [u8; FRAME_SIZE],
    chain: Chain,
    /// The directory entry [`Fs::seek`] found.
    entry: usize,
    /// Byte position in the file's blocks, counted along the chain.
    at: usize,
}

impl<'a, D: Block> Fs<'a, D> {
    #[inline(always)]
    pub(crate) fn new(dev: &'a mut D) -> Self {
        Fs {
            dev,
            frame: [0; FRAME_SIZE],
            chain: Chain {
                blocks: [0; DATA_BLOCKS],
                len: 0,
            },
            entry: 0,
            at: 2 * FRAME_SIZE, // a file's title and icon frames come first
        }
    }

    /// Write the frame in hand to card frame `at` and read it back. A difference is
    /// [`Error::BadChecksum`], so nothing later is written.
    #[inline(never)]
    #[optimize(size)]
    fn store(&mut self, at: u16) -> Result<()> {
        self.dev.write_frame(at, &self.frame)?;
        let mut back = [0u8; FRAME_SIZE];
        self.dev.read_frame(at, &mut back)?;
        if back != self.frame {
            return Err(Error::BadChecksum);
        }
        Ok(())
    }

    // ---- directory frames ----

    /// Read directory entry `index` as it is.
    #[inline(always)]
    fn load_dir_unchecked(&mut self, index: usize) -> Result<()> {
        self.dev.read_frame(1 + index as u16, &mut self.frame)
    }

    /// Read directory entry `index`, refusing one whose checksum does not match.
    #[inline(never)]
    #[optimize(size)]
    fn load_dir(&mut self, index: usize) -> Result<()> {
        self.load_dir_unchecked(index)?;
        if checksum(&self.frame) != self.frame[E_CHK] {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// Write the frame in hand as directory entry `index`, with its checksum.
    #[inline(never)]
    #[optimize(size)]
    fn store_dir(&mut self, index: usize) -> Result<()> {
        self.frame[E_CHK] = checksum(&self.frame);
        self.store(1 + index as u16)
    }

    /// Mark directory entry `index` free.
    #[inline(never)]
    #[optimize(size)]
    fn store_free(&mut self, index: usize) -> Result<()> {
        self.frame.fill(0);
        self.frame[E_STATE] = ST_FREE;
        self.frame[E_LINK] = 0xff;
        self.frame[E_LINK + 1] = 0xff;
        self.store_dir(index)
    }

    #[inline(always)]
    fn link(&self) -> u16 {
        u16::from_le_bytes([self.frame[E_LINK], self.frame[E_LINK + 1]])
    }

    /// Read frame 0 and say whether it carries the `MC` header.
    #[inline(never)]
    #[optimize(size)]
    fn load_header(&mut self) -> Result<bool> {
        self.dev.read_frame(0, &mut self.frame)?;
        Ok(self.frame[0] == b'M' && self.frame[1] == b'C')
    }

    /// Put the first-block entry called `name` in `self.entry`.
    #[inline(never)]
    #[optimize(size)]
    fn seek(&mut self, name: &[u8]) -> Result<()> {
        for i in 0..block_count() {
            self.load_dir(i)?;
            if self.frame[E_STATE] == ST_FIRST
                && dir::entry_matches(name, &self.frame, E_NAME, false)
            {
                self.entry = i;
                return Ok(());
            }
        }
        Err(Error::NotFound)
    }

    /// [`seek`](Self::seek), then load the file's chain.
    #[inline(never)]
    #[optimize(size)]
    fn seek_chain(&mut self, name: &[u8]) -> Result<()> {
        self.seek(name)?;
        self.load_chain(self.entry)
    }

    /// Follow the links from entry `first` into `self.chain`.
    #[inline(never)]
    #[optimize(size)]
    fn load_chain(&mut self, first: usize) -> Result<()> {
        self.chain.len = 0;
        let mut index = first;
        loop {
            if self.chain.len >= DATA_BLOCKS {
                return Err(Error::Corrupt); // loop / overrun
            }
            self.load_dir(index)?;
            self.chain.blocks[self.chain.len] = (index + 1) as u8; // physical block = index + 1
            self.chain.len += 1;
            let link = self.link();
            match self.frame[E_STATE] {
                ST_LAST => return Ok(()),
                ST_FIRST | ST_MIDDLE => {
                    if link == LINK_NONE {
                        return Ok(()); // single-block file (first with no link)
                    }
                    if link as usize >= DATA_BLOCKS {
                        return Err(Error::Corrupt);
                    }
                    index = link as usize;
                }
                _ => return Err(Error::Corrupt),
            }
        }
    }

    // ---- payload ----

    /// The card frame holding byte `at` of the file, or `past_end` when the chain is used up.
    #[inline(never)]
    #[optimize(size)]
    fn payload_frame(&self, at: usize, past_end: Error) -> Result<u16> {
        let block = at / BLOCK_CAP;
        if block >= self.chain.len {
            return Err(past_end);
        }
        let first = self.chain.blocks[block] as usize * FRAMES_PER_BLOCK;
        Ok((first + at % BLOCK_CAP / FRAME_SIZE) as u16)
    }

    #[inline(never)]
    #[optimize(size)]
    fn next_byte(&mut self) -> Result<u8> {
        let offset = self.at % FRAME_SIZE;
        if offset == 0 {
            let frame = self.payload_frame(self.at, Error::Corrupt)?;
            self.dev.read_frame(frame, &mut self.frame)?;
        }
        self.at += 1;
        Ok(self.frame[offset])
    }

    #[inline(never)]
    #[optimize(size)]
    fn get(&mut self, out: &mut [u8]) -> Result<()> {
        for b in out {
            *b = self.next_byte()?;
        }
        Ok(())
    }

    #[inline(never)]
    #[optimize(size)]
    fn put(&mut self, bytes: &[u8]) -> Result<()> {
        for &b in bytes {
            self.frame[self.at % FRAME_SIZE] = b;
            self.at += 1;
            if self.at.is_multiple_of(FRAME_SIZE) {
                self.flush()?;
            }
        }
        Ok(())
    }

    /// Write the payload frame holding the last byte put, and start the next one zeroed.
    #[inline(never)]
    #[optimize(size)]
    fn flush(&mut self) -> Result<()> {
        let frame = self.payload_frame(self.at - 1, Error::NoSpace)?;
        self.store(frame)?;
        self.frame.fill(0);
        Ok(())
    }

    // ---- operations ----

    #[inline(never)]
    #[optimize(size)]
    fn is_formatted(dev: &mut D) -> Result<bool> {
        // "Not formatted" can lead to an offer to erase the card, so one odd read is not enough.
        let mut fs = Fs::new(dev);
        Ok(fs.load_header()? || fs.load_header()?)
    }

    #[inline(never)]
    #[optimize(size)]
    fn read_dir(dev: &mut D, index: usize, checked: bool) -> Result<[u8; FRAME_SIZE]> {
        let mut fs = Fs::new(dev);
        if checked {
            fs.load_dir(index)?;
        } else {
            fs.load_dir_unchecked(index)?;
        }
        Ok(fs.frame)
    }

    #[inline(never)]
    #[optimize(size)]
    fn find(dev: &mut D, name: &[u8]) -> Result<Option<usize>> {
        let mut fs = Fs::new(dev);
        match fs.seek(name) {
            Ok(()) => Ok(Some(fs.entry)),
            Err(Error::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    #[inline(never)]
    #[optimize(size)]
    fn chain(dev: &mut D, first: usize) -> Result<Chain> {
        let mut fs = Fs::new(dev);
        fs.load_chain(first)?;
        Ok(fs.chain)
    }

    #[inline(never)]
    #[optimize(size)]
    fn free_blocks(dev: &mut D) -> Result<usize> {
        let mut fs = Fs::new(dev);
        let mut n = 0;
        for i in 0..block_count() {
            fs.load_dir(i)?;
            n += usize::from(is_free(fs.frame[E_STATE]));
        }
        Ok(n)
    }

    #[inline(never)]
    #[optimize(size)]
    fn list(dev: &mut D, out: &mut [Entry]) -> Result<usize> {
        let mut fs = Fs::new(dev);
        let mut n = 0;
        for i in 0..block_count() {
            fs.load_dir(i)?;
            if fs.frame[E_STATE] != ST_FIRST {
                continue;
            }
            if n >= out.len() {
                break;
            }
            let mut name = [0u8; MAX_NAME_LEN + 1];
            let name_len = copy_entry_name(&fs.frame, &mut name);
            fs.load_chain(i)?;
            out[n] = Entry {
                name,
                name_len,
                blocks: fs.chain.len as u8,
            };
            n += 1;
        }
        Ok(n)
    }

    #[inline(never)]
    #[optimize(size)]
    fn format(dev: &mut D) -> Result<()> {
        let mut fs = Fs::new(dev);
        // Frame 0: "MC" header.
        fs.frame[0] = b'M';
        fs.frame[1] = b'C';
        fs.frame[E_CHK] = checksum(&fs.frame);
        fs.store(0)?;

        // Frames 1..=15: free directory entries.
        for i in 0..block_count() {
            fs.store_free(i)?;
        }

        // Frames 16..=35: broken-sector list (all "no broken sector").
        // Remaining system frames 36..=63: cleared.
        fs.frame.fill(0);
        for frame in 16..FRAMES_PER_BLOCK as u16 {
            let fill = if frame < 36 { 0xff } else { 0 };
            for at in [0, 1, 2, 3, 8, 9] {
                fs.frame[at] = fill;
            }
            fs.store(frame)?;
        }
        Ok(())
    }

    #[inline(never)]
    #[optimize(size)]
    fn delete(dev: &mut D, name: &[u8]) -> Result<()> {
        let mut steps = WriteSteps::IDLE;
        steps.phase = WritePhase::Scan; // of a file of no blocks, which only releases
        steps.step(dev, name, &[], &[], &DEFAULT_ICON, u32::MAX)?;
        Ok(())
    }

    /// The entries in `self.chain`, one bit each.
    #[inline(never)]
    #[optimize(size)]
    fn chain_mask(&self) -> u16 {
        let mut mask = 0;
        for &block in &self.chain.blocks[..self.chain.len] {
            mask |= 1 << (block - 1);
        }
        mask
    }

    /// `stranded` without the entries that the file starting at entry `index` reaches, if one
    /// does. A block's owner name alone is not proof: another file may reach it, and a chain that
    /// cannot be followed may too, so with one of those on the card nothing is reclaimed.
    #[inline(never)]
    #[optimize(size)]
    fn unreached(&mut self, index: usize, stranded: u16) -> Result<u16> {
        self.chain.len = 0;
        self.load_dir(index)?;
        if self.frame[E_STATE] != ST_FIRST {
            return Ok(stranded);
        }
        match self.load_chain(index) {
            Ok(()) => Ok(stranded & !self.chain_mask()),
            Err(Error::Corrupt) => Ok(0),
            Err(e) => Err(e),
        }
    }

    /// Write the directory entry of block `k` of the file `name` whose blocks are `self.chain`.
    #[inline(never)]
    #[optimize(size)]
    fn store_entry(&mut self, k: usize, name: &[u8]) -> Result<()> {
        let blocks = self.chain.len;
        // The NEXT block's directory index.
        let link = if k + 1 < blocks {
            self.chain.blocks[k + 1] as u16 - 1
        } else {
            LINK_NONE
        };
        self.frame.fill(0);
        self.frame[E_STATE] = if k == 0 {
            ST_FIRST // a single-block file is FIRST with a terminal link
        } else if link == LINK_NONE {
            ST_LAST
        } else {
            ST_MIDDLE
        };
        self.frame[E_LINK] = link as u8;
        self.frame[E_LINK + 1] = (link >> 8) as u8;
        let at = if k == 0 {
            // Sony's directory field is allocated file size, not payload
            // length: one 0x2000-byte unit for every linked card block.
            let size = (blocks * BLOCK_CAP) as u32;
            self.frame[E_SIZE..E_SIZE + 4].copy_from_slice(&size.to_le_bytes());
            E_NAME
        } else {
            E_OWNER
        };
        self.frame[at..at + name.len()].copy_from_slice(name);
        self.store_dir(self.chain.blocks[k] as usize - 1)
    }

    /// Write the `SC` title header and icon into the chain's first block.
    #[inline(never)]
    #[optimize(size)]
    fn write_title(&mut self, title: &[u8], icon: &SaveIcon) -> Result<()> {
        self.frame.fill(0);
        self.frame[0] = b'S';
        self.frame[1] = b'C';
        self.frame[T_ICON_FLAG] = 0x11; // one icon frame
        self.frame[T_BLOCKS] = self.chain.len as u8;
        encode_title(title, &mut self.frame[T_TITLE..T_TITLE + T_TITLE_LEN]);
        for (i, c) in icon.palette.iter().enumerate() {
            self.frame[T_CLUT + i * 2] = *c as u8;
            self.frame[T_CLUT + i * 2 + 1] = (*c >> 8) as u8;
        }
        let base = self.chain.blocks[0] as u16 * FRAMES_PER_BLOCK as u16;
        self.store(base)?;
        self.frame = icon.pixels;
        self.store(base + 1)
    }

    #[inline(never)]
    #[optimize(size)]
    fn write(
        dev: &mut D,
        name: &[u8],
        title: &[u8],
        stored: &[u8],
        // The payload's length before compression, when `stored` is compressed.
        compressed_from: Option<u32>,
        icon: &SaveIcon,
    ) -> Result<()> {
        let mut steps = WriteSteps::new(name, title, stored.len(), compressed_from)?;
        steps.step(dev, name, title, stored, icon, u32::MAX)?;
        Ok(())
    }

    #[inline(never)]
    #[optimize(size)]
    fn read(dev: &mut D, name: &[u8], buf: &mut [u8]) -> Result<usize> {
        let mut fs = Fs::new(dev);
        fs.seek_chain(name)?;

        let mut hdr = [0u8; CONTAINER_LEN];
        fs.get(&mut hdr)?;
        if read_u32(&hdr) != u32::from_le_bytes(CONTAINER_MAGIC) {
            return Err(Error::BadContainer);
        }
        let raw_len = read_u32(&hdr[8..]) as usize;
        let stored_len = read_u32(&hdr[12..]) as usize;
        let Some(out) = buf.get_mut(..raw_len) else {
            return Err(Error::BufferTooSmall);
        };

        if hdr[4] & FLAG_COMPRESSED == 0 {
            // Writer invariant: uncompressed saves store the payload verbatim,
            // so the two lengths must agree. A mismatch means a corrupt header;
            // reject it instead of trusting stored_len.
            if stored_len != raw_len {
                return Err(Error::BadContainer);
            }
            fs.get(out)?;
            return Ok(raw_len);
        }

        // Compressed: stream the compressed bytes straight into the LZSS decoder,
        // which uses `out` itself as the history window (no scratch needed).
        #[cfg(feature = "compress")]
        {
            let mut remaining = stored_len;
            // A transport error ends the input the way a short stream does, so
            // keep it: a card pulled mid-load is not a codec fault.
            let mut transport_error = None;
            let produced = crate::compress::decompress_from(
                || {
                    if remaining == 0 {
                        return None;
                    }
                    remaining -= 1;
                    match fs.next_byte() {
                        Ok(byte) => Some(byte),
                        Err(e) => {
                            transport_error = Some(e);
                            None
                        }
                    }
                },
                out,
            );
            if let Some(e) = transport_error {
                return Err(e);
            }
            if produced.ok_or(Error::Compression)? != raw_len {
                return Err(Error::Compression);
            }
            Ok(raw_len)
        }
        #[cfg(not(feature = "compress"))]
        Err(Error::Compression)
    }

    #[inline(never)]
    #[optimize(size)]
    fn validate_filesystem(dev: &mut D) -> Result<()> {
        let mut fs = Fs::new(dev);
        if !fs.load_header()? {
            return Err(Error::NotFormatted);
        }
        if checksum(&fs.frame) != fs.frame[E_CHK] {
            return Err(Error::Corrupt);
        }

        let mut states = [0u8; DATA_BLOCKS];
        let mut links = [LINK_NONE; DATA_BLOCKS];
        for i in 0..block_count() {
            fs.load_dir(i)?;
            let state = fs.frame[E_STATE];
            if !is_free(state) && !matches!(state, ST_FIRST | ST_MIDDLE | ST_LAST) {
                return Err(Error::Corrupt);
            }
            states[i] = state;
            links[i] = fs.link();
        }

        let mut visited = 0u16;
        for first in 0..block_count() {
            if states[first] != ST_FIRST {
                continue;
            }
            let mut current = first;
            let mut first_node = true;
            loop {
                let bit = 1u16 << current;
                if visited & bit != 0 {
                    return Err(Error::Corrupt);
                }
                visited |= bit;

                let state = states[current];
                if first_node {
                    if state != ST_FIRST {
                        return Err(Error::Corrupt);
                    }
                    first_node = false;
                } else if !matches!(state, ST_MIDDLE | ST_LAST) {
                    return Err(Error::Corrupt);
                }

                let link = links[current];
                if state == ST_LAST || (state == ST_FIRST && link == LINK_NONE) {
                    if link != LINK_NONE {
                        return Err(Error::Corrupt);
                    }
                    break;
                }
                if link == LINK_NONE || link as usize >= DATA_BLOCKS {
                    return Err(Error::Corrupt);
                }
                current = link as usize;
            }
        }

        // `i` is both a slot index and a bit position in `visited`, so the
        // iterator form would still need the counter.
        #[allow(clippy::needless_range_loop)]
        for i in 0..block_count() {
            if matches!(states[i], ST_MIDDLE | ST_LAST) && visited & (1u16 << i) == 0 {
                return Err(Error::Corrupt);
            }
        }

        for first in 0..block_count() {
            fs.load_dir(first)?;
            if fs.frame[E_STATE] != ST_FIRST {
                continue;
            }
            let size = read_u32(&fs.frame[E_SIZE..]);
            fs.load_chain(first)?;
            if size != (fs.chain.len * BLOCK_CAP) as u32 {
                return Err(Error::Corrupt);
            }
        }
        Ok(())
    }

    /// Read directory entry `index` as `options` asks.
    #[optimize(size)]
    fn load_dir_with(&mut self, index: usize, options: DirOptions) -> Result<()> {
        if options.accept_bad_checksum {
            self.load_dir_unchecked(index)
        } else {
            self.load_dir(index)
        }
    }

    #[inline(never)]
    #[optimize(size)]
    fn find_with(dev: &mut D, name: &[u8], options: DirOptions) -> Result<Option<usize>> {
        let mut fs = Fs::new(dev);
        for i in 0..block_count() {
            fs.load_dir_with(i, options)?;
            if fs.frame[E_STATE] == ST_FIRST
                && dir::entry_matches(name, &fs.frame, E_NAME, options.wildcards)
            {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }

    #[inline(never)]
    #[optimize(size)]
    fn chain_with(dev: &mut D, first: usize, options: DirOptions) -> Result<Chain> {
        let mut fs = Fs::new(dev);
        let strict_links = !options.stop_at_bad_link;
        let mut index = first;
        while fs.chain.len < DATA_BLOCKS {
            fs.load_dir_with(index, options)?;
            fs.chain.blocks[fs.chain.len] = (index + 1) as u8;
            fs.chain.len += 1;
            let link = fs.link();
            let state = fs.frame[E_STATE];
            if state == ST_LAST {
                return Ok(fs.chain);
            }
            if strict_links && !matches!(state, ST_FIRST | ST_MIDDLE) {
                return Err(Error::Corrupt);
            }
            if link as usize >= DATA_BLOCKS {
                if strict_links && link != LINK_NONE {
                    return Err(Error::Corrupt);
                }
                return Ok(fs.chain);
            }
            index = link as usize;
        }
        if strict_links {
            return Err(Error::Corrupt); // loop / overrun
        }
        Ok(fs.chain)
    }
}

/// [`Card::write`] taken apart, so that a [`CardJob`](crate::CardJob) can plan a save a few frames
/// at a time ([`CardJob::plan_write`](crate::CardJob::plan_write)). `write` itself runs it in one
/// go, so both send the same frames in the same order.
///
/// The directory is scanned (one entry a unit, the chain of a file with the same name counted with
/// it) for the copy to release, the blocks a cut-off save of the name stranded and the free ones.
/// Then come the title and icon frames, the data frames, the new entries from the last to the
/// first, and the old copy's entries, first entries first. Every frame written is a unit. A delete is
/// the scan and the release alone: a write of no blocks.
///
/// All zero is [`WriteSteps::IDLE`], so a `static` job that holds one stays in `.bss`.
#[repr(C)]
pub(crate) struct WriteSteps {
    phase: WritePhase,
    cursor: u32,
    need: u32,
    stored_len: u32,
    /// The payload's length before compression, or `stored_len`.
    raw_len: u32,
    flags: u32,
    /// The entries of the files the write replaces.
    first_entries: u16,
    all_entries: u16,
    stranded: u16,
    free: u16,
    /// The new file's blocks, once the scan has chosen them. One spare, so that no byte of the
    /// struct is padding.
    blocks: [u8; DATA_BLOCKS + 1],
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[repr(u32)]
enum WritePhase {
    Idle = 0,
    /// Directory entry `cursor` is next.
    Scan,
    /// Entry `cursor` is next to be asked whether its file reaches a stranded block.
    Owners,
    /// The new file's blocks are chosen from what the scan found.
    Choose,
    Title,
    /// Data frame `cursor` is next.
    Data,
    /// `cursor` entries of the new file are written, from the last.
    Entries,
    /// Entries before `cursor` of the old copy's first entries are free.
    ReleaseFirst,
    /// The same for the rest of the old copy.
    ReleaseRest,
    Done,
}

impl WriteSteps {
    /// Nothing started.
    pub(crate) const IDLE: WriteSteps = WriteSteps {
        phase: WritePhase::Idle,
        cursor: 0,
        need: 0,
        stored_len: 0,
        raw_len: 0,
        flags: 0,
        first_entries: 0,
        all_entries: 0,
        stranded: 0,
        free: 0,
        blocks: [0; DATA_BLOCKS + 1],
    };

    /// A write of `stored_len` bytes under `name`, compressed from `compressed_from` bytes if that
    /// is given. Checks what [`Card::write`] checks before it reads the card.
    #[inline(never)]
    #[optimize(size)]
    pub(crate) fn new(
        name: &[u8],
        title: &[u8],
        stored_len: usize,
        compressed_from: Option<u32>,
    ) -> Result<Self> {
        validate_name(name)?;
        validate_title(title)?;
        let need = blocks_for(CONTAINER_LEN + stored_len);
        if need > DATA_BLOCKS {
            return Err(Error::NoSpace);
        }
        let mut steps = WriteSteps::IDLE;
        steps.phase = WritePhase::Scan;
        steps.need = need as u32;
        steps.stored_len = stored_len as u32;
        steps.raw_len = stored_len as u32;
        if let Some(raw_len) = compressed_from {
            steps.raw_len = raw_len;
            steps.flags = FLAG_COMPRESSED as u32;
        }
        Ok(steps)
    }

    /// Whether a write has been started and has not finished.
    pub(crate) fn is_started(&self) -> bool {
        !matches!(self.phase, WritePhase::Idle | WritePhase::Done)
    }

    /// Go to the first unit of `phase`.
    #[inline(always)]
    fn enter(&mut self, phase: WritePhase) {
        self.phase = phase;
        self.cursor = 0;
    }

    /// Do at least one unit and at most `budget` (see the type), then say whether the write is
    /// complete. `name`, `title`, `stored` and `icon` must be the ones the write began with; a
    /// payload of another length fails with [`Error::Protocol`].
    #[inline(never)]
    #[optimize(size)]
    pub(crate) fn step<D: Block>(
        &mut self,
        dev: &mut D,
        name: &[u8],
        title: &[u8],
        stored: &[u8],
        icon: &SaveIcon,
        budget: u32,
    ) -> Result<bool> {
        if self.phase == WritePhase::Idle || stored.len() != self.stored_len as usize {
            return Err(Error::Protocol);
        }
        let need = self.need as usize;
        let mut fs = Fs::new(dev);
        // The scan walks other files' chains in `fs.chain`; from `Title` on it is the new file's.
        fs.chain.blocks.copy_from_slice(&self.blocks[..DATA_BLOCKS]);
        fs.chain.len = need;
        let mut spent = 0u32;
        while spent < budget.max(1) {
            let i = self.cursor as usize;
            match self.phase {
                WritePhase::Scan => {
                    if i == block_count() {
                        self.stranded &= !self.all_entries;
                        self.enter(if self.stranded == 0 {
                            WritePhase::Choose
                        } else {
                            WritePhase::Owners
                        });
                        continue;
                    }
                    fs.load_dir(i)?;
                    spent += 1;
                    let bit = 1 << i;
                    match fs.frame[E_STATE] {
                        state if is_free(state) => self.free |= bit,
                        ST_FIRST if dir::entry_matches(name, &fs.frame, E_NAME, false) => {
                            fs.load_chain(i)?;
                            spent += fs.chain.len as u32;
                            self.first_entries |= bit;
                            self.all_entries |= fs.chain_mask();
                        }
                        ST_MIDDLE | ST_LAST
                            if dir::entry_matches(name, &fs.frame, E_OWNER, false) =>
                        {
                            self.stranded |= bit;
                        }
                        _ => {}
                    }
                    self.cursor += 1;
                }
                WritePhase::Owners => {
                    if i == block_count() {
                        self.enter(WritePhase::Choose);
                        continue;
                    }
                    self.stranded = fs.unreached(i, self.stranded)?;
                    spent += 1 + fs.chain.len as u32;
                    self.cursor += 1;
                }
                // First the blocks a cut-off save of this name stranded, reused in place so
                // recovering them costs no extra write, then those free now. The old file's blocks
                // are not free, so a replacement needs room for both copies, and one that does not
                // fit is refused before any write.
                WritePhase::Choose => {
                    fs.chain.len = 0;
                    for from in [&mut self.stranded, &mut self.free] {
                        for i in 0..block_count() {
                            if *from & (1 << i) != 0 && fs.chain.len < need {
                                fs.chain.blocks[fs.chain.len] = i as u8 + 1;
                                fs.chain.len += 1;
                                *from &= !(1 << i);
                            }
                        }
                    }
                    if fs.chain.len < need {
                        return Err(Error::NoSpace);
                    }
                    self.blocks[..DATA_BLOCKS].copy_from_slice(&fs.chain.blocks);
                    self.enter(if need == 0 {
                        WritePhase::ReleaseFirst // a delete
                    } else {
                        WritePhase::Title
                    });
                }
                WritePhase::Title => {
                    fs.write_title(title, icon)?;
                    spent += 2;
                    self.enter(WritePhase::Data);
                }
                // The container header and the payload, one frame of them.
                WritePhase::Data => {
                    let from = i * FRAME_SIZE;
                    let end = CONTAINER_LEN + stored.len();
                    if from >= end {
                        self.enter(WritePhase::Entries);
                        continue;
                    }
                    fs.frame.fill(0);
                    fs.at = from + 2 * FRAME_SIZE;
                    if i == 0 {
                        for word in [
                            u32::from_le_bytes(CONTAINER_MAGIC),
                            self.flags,
                            self.raw_len,
                            self.stored_len,
                        ] {
                            fs.put(&word.to_le_bytes())?;
                        }
                    }
                    let to = (from + FRAME_SIZE).min(end) - CONTAINER_LEN;
                    fs.put(&stored[from.saturating_sub(CONTAINER_LEN)..to])?;
                    if !fs.at.is_multiple_of(FRAME_SIZE) {
                        fs.flush()?; // the final partial frame, zero-padded
                    }
                    spent += 1;
                    self.cursor += 1;
                }
                // Directory entries with the link chain, name + size in the first. The first entry
                // goes last: a file appears only once its whole chain is in place, so a card
                // pulled before then still holds the old save.
                WritePhase::Entries => {
                    if i == need {
                        self.enter(WritePhase::ReleaseFirst);
                        continue;
                    }
                    fs.store_entry(need - 1 - i, name)?;
                    spent += 1;
                    self.cursor += 1;
                }
                // The new save is whole. Release the old one, first entry first so it disappears in
                // one frame write.
                WritePhase::ReleaseFirst | WritePhase::ReleaseRest => {
                    let first = self.phase == WritePhase::ReleaseFirst;
                    if i == block_count() {
                        self.enter(if first {
                            WritePhase::ReleaseRest
                        } else {
                            WritePhase::Done
                        });
                        continue;
                    }
                    let mask = if first {
                        self.first_entries
                    } else {
                        (self.all_entries | self.stranded) & !self.first_entries
                    };
                    self.cursor += 1;
                    if mask & (1 << i) != 0 {
                        fs.store_free(i)?;
                        spent += 1;
                    }
                }
                WritePhase::Done => return Ok(true),
                WritePhase::Idle => return Err(Error::Protocol),
            }
        }
        Ok(self.phase == WritePhase::Done)
    }
}

// --------------------------------------------------------------------------
// Filesystem operations on Card: each names the device and calls the one copy above.
// --------------------------------------------------------------------------

impl<B: Block> Card<B> {
    /// Read directory entry `index`, refusing one whose XOR checksum does not
    /// match. Every operation walks these entries, so a flipped link or state
    /// byte must stop it before it frees or reuses another save's blocks.
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] on a checksum mismatch, or whatever the device reports.
    #[inline]
    pub fn read_dir(&mut self, index: usize) -> Result<[u8; FRAME_SIZE]> {
        Fs::read_dir(&mut self.dev, index, true)
    }

    /// True if the card carries the `MC` directory header. A card that seems to lack it is read a
    /// second time before the answer is false.
    #[inline]
    pub fn is_formatted(&mut self) -> Result<bool> {
        Fs::is_formatted(&mut self.dev)
    }

    /// Validate the directory before a safety-critical write.
    ///
    /// This checks the `MC` header, every directory-sector checksum, every
    /// allocation state and link, rejects loops/cross-links and orphan
    /// continuation blocks, and requires each first entry's file size to
    /// equal its allocated chain in 8 KiB units as required by the Sony BIOS.
    /// It performs no writes.
    #[inline]
    pub fn validate_filesystem(&mut self) -> Result<()> {
        Fs::validate_filesystem(&mut self.dev)
    }

    /// Lay down a fresh, empty directory (byte-identical to a BIOS format's
    /// system area). Data blocks are left as-is; the directory marks them free.
    #[inline]
    pub fn format(&mut self) -> Result<()> {
        Fs::format(&mut self.dev)
    }

    /// Number of free 8 KiB blocks.
    #[inline]
    pub fn free_blocks(&mut self) -> Result<usize> {
        Fs::free_blocks(&mut self.dev)
    }

    /// Find the first-block directory index of `name`, if present.
    ///
    /// # Errors
    ///
    /// As [`read_dir`](Self::read_dir), for any entry it walks.
    #[inline]
    pub fn find(&mut self, name: &[u8]) -> Result<Option<usize>> {
        Fs::find(&mut self.dev, name)
    }

    /// Follow the link chain from a first-block entry.
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] on a loop, an overrun, a link out of range or a state that is not a
    /// file block, or as [`read_dir`](Self::read_dir).
    #[inline]
    pub fn chain(&mut self, first: usize) -> Result<Chain> {
        Fs::chain(&mut self.dev, first)
    }

    /// [`read_dir`](Self::read_dir) with `options`: with `accept_bad_checksum` a frame whose
    /// checksum does not match is returned as it is.
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] on a checksum mismatch unless it is accepted, or what the device reports.
    #[inline]
    pub fn read_dir_with(&mut self, index: usize, options: DirOptions) -> Result<[u8; FRAME_SIZE]> {
        Fs::read_dir(&mut self.dev, index, !options.accept_bad_checksum)
    }

    /// [`find`](Self::find) with `options`: `wildcards` makes `name` a pattern, and
    /// `accept_bad_checksum` lets the walk pass a damaged entry.
    ///
    /// # Errors
    ///
    /// As [`read_dir_with`](Self::read_dir_with), for any entry it walks.
    #[inline]
    pub fn find_with(&mut self, name: &[u8], options: DirOptions) -> Result<Option<usize>> {
        Fs::find_with(&mut self.dev, name, options)
    }

    /// [`chain`](Self::chain) with `options`: with `stop_at_bad_link` the chain ends where the
    /// BIOS's would (the last-block state, a link that is `FFFF` or out of range, or fifteen
    /// blocks) and the blocks so far are returned; `accept_bad_checksum` applies to each entry.
    ///
    /// # Errors
    ///
    /// As [`chain`](Self::chain) unless `stop_at_bad_link` turns the fault into an end.
    #[inline]
    pub fn chain_with(&mut self, first: usize, options: DirOptions) -> Result<Chain> {
        Fs::chain_with(&mut self.dev, first, options)
    }

    /// List all files. Returns the number written to `out` (capped at its len).
    #[inline]
    pub fn list(&mut self, out: &mut [Entry]) -> Result<usize> {
        Fs::list(&mut self.dev, out)
    }

    /// Delete `name`, freeing its blocks and any that a cut-off save or delete of it left behind.
    /// Every copy goes, when an interrupted replacement left two. `Ok(())` even if it did not
    /// exist.
    #[inline]
    pub fn delete(&mut self, name: &str) -> Result<()> {
        Fs::delete(&mut self.dev, name.as_bytes())
    }

    /// Write a save (uncompressed), replacing any existing file of the same
    /// name. The old save stays on the card until the new one is complete, so a
    /// failed or interrupted write leaves it readable. Every frame is read back
    /// before the next is sent, so a card that accepts a frame and does not keep
    /// it ends the write with [`Error::BadChecksum`] while the old save is still
    /// whole. The price is that the
    /// card needs room for both copies at once, and a write that does not fit
    /// returns [`Error::NoSpace`] without touching the card. Blocks that a cut-off
    /// save of the same name left behind are taken back. `name` is the BIOS file name (product code + label, <= 20 ASCII);
    /// `title` is the label the card manager shows, 32 characters at most: letters, digits, spaces
    /// and hyphens (see `encode_title`).
    #[inline]
    pub fn write(&mut self, name: &str, title: &str, data: &[u8]) -> Result<()> {
        self.write_with_icon(name, title, data, &DEFAULT_ICON)
    }

    /// Write an uncompressed save with a caller-supplied native 16×16 icon.
    #[inline]
    pub fn write_with_icon(
        &mut self,
        name: &str,
        title: &str,
        data: &[u8],
        icon: &SaveIcon,
    ) -> Result<()> {
        Fs::write(
            &mut self.dev,
            name.as_bytes(),
            title.as_bytes(),
            data,
            None,
            icon,
        )
    }

    /// [`write_with_icon`](Self::write_with_icon) with an optional icon. Every write is verified;
    /// this name is kept for callers of the time when only this one was.
    ///
    /// # Errors
    ///
    /// As [`write`](Self::write).
    #[inline]
    pub fn write_verified(
        &mut self,
        name: &str,
        title: &str,
        data: &[u8],
        icon: Option<&SaveIcon>,
    ) -> Result<()> {
        self.write_with_icon(name, title, data, icon.unwrap_or(&DEFAULT_ICON))
    }

    /// Write a save, compressing the payload with LZSS when it helps. `scratch`
    /// receives the compressor output and must be at least `data.len()` bytes;
    /// if compression does not shrink the data, it is stored as-is.
    #[cfg(feature = "compress")]
    #[optimize(size)]
    pub fn write_compressed(
        &mut self,
        name: &str,
        title: &str,
        data: &[u8],
        scratch: &mut [u8],
    ) -> Result<()> {
        let (stored, compressed_from) = match crate::compress::compress(data, scratch) {
            Some(clen) if clen < data.len() => (&scratch[..clen], Some(data.len() as u32)),
            _ => (data, None),
        };
        Fs::write(
            &mut self.dev,
            name.as_bytes(),
            title.as_bytes(),
            stored,
            compressed_from,
            &DEFAULT_ICON,
        )
    }

    /// Read a save into `buf`. Returns the payload length. Transparently
    /// decompresses if the save was written with [`Card::write_compressed`]
    /// (requires the `compress` feature).
    #[inline]
    pub fn read(&mut self, name: &str, buf: &mut [u8]) -> Result<usize> {
        Fs::read(&mut self.dev, name.as_bytes(), buf)
    }
}

// --------------------------------------------------------------------------
// Name / title helpers.
// --------------------------------------------------------------------------

#[optimize(size)]
fn validate_name(name: &[u8]) -> Result<()> {
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        return Err(Error::BadName);
    }
    if name.iter().any(|&b| !(0x20..=0x7e).contains(&b)) {
        return Err(Error::BadName);
    }
    Ok(())
}

#[optimize(size)]
fn validate_title(title: &[u8]) -> Result<()> {
    if title.is_empty() || title.len() > 32 {
        return Err(Error::BadName);
    }
    Ok(())
}

/// `title` as the BIOS card manager draws it: double-width Shift-JIS, two bytes a character. Its
/// letters and digits start at 8260h, 8281h and 824Fh; a hyphen is 817Ch and anything else a
/// double-width space. The title is encoded here, before the frame is written, and not in a game's
/// own [`Block`]: every frame is compared with what was sent, so one changed on its way fails.
#[optimize(size)]
fn encode_title(title: &[u8], out: &mut [u8]) {
    for (to, &c) in out.chunks_exact_mut(2).zip(title) {
        let code = match c {
            b'0'..=b'9' => 0x824f + u16::from(c - b'0'),
            b'A'..=b'Z' => 0x8260 + u16::from(c - b'A'),
            b'a'..=b'z' => 0x8281 + u16::from(c - b'a'),
            b'-' => 0x817c,
            _ => 0x8140,
        };
        to.copy_from_slice(&code.to_be_bytes());
    }
}

#[optimize(size)]
fn copy_entry_name(entry: &[u8; FRAME_SIZE], out: &mut [u8; MAX_NAME_LEN + 1]) -> u8 {
    let mut len = 0;
    while len < MAX_NAME_LEN {
        let b = entry[E_NAME + len];
        if b == 0 {
            break;
        }
        out[len] = b;
        len += 1;
    }
    len as u8
}

// --------------------------------------------------------------------------
// Default icon (a simple framed disk so saves are visible in the manager).
// --------------------------------------------------------------------------

/// The icon of a save written without one: a bordered blue square with an accent strip.
pub(crate) static DEFAULT_ICON: SaveIcon = {
    // 16-entry BGR555 palette: background, white frame, blue fill, yellow accent.
    let mut palette = [0u16; 16];
    palette[1] = 0x7fff;
    palette[2] = 0x7c00;
    palette[3] = 0x03ff;
    let mut pixels = [0u8; FRAME_SIZE];
    let mut at = 0;
    while at < 256 {
        let (x, y) = (at % 16, at / 16);
        let index: u8 = if x == 0 || x == 15 || y == 0 || y == 15 {
            1 // frame
        } else if x >= 2 && x <= 5 && y >= 2 && y <= 3 {
            3 // accent label strip
        } else {
            2 // fill
        };
        pixels[at / 2] |= index << (4 * (x & 1)); // low nibble = left pixel
        at += 1;
    }
    SaveIcon::new(palette, pixels)
};
