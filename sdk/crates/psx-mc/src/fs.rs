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
    pub fn find_in(dir: &Directory, name: &[u8], options: DirOptions) -> Option<usize> {
        (0..DATA_BLOCKS).find(|&i| {
            dir[i][E_STATE] == ST_FIRST && entry_matches(name, &dir[i], options.wildcards)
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

    /// Does `pattern` match the NUL-terminated name in `entry`: exactly, or with `wildcards`
    /// where `?` is any one character and `*` is the rest of the name (even an empty rest)?
    /// A name with no NUL in its twenty bytes is twenty long.
    pub(super) fn entry_matches(pattern: &[u8], entry: &[u8; FRAME_SIZE], wildcards: bool) -> bool {
        let name = &entry[E_NAME..E_NAME + MAX_NAME_LEN + 1];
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
    checksum, is_free, E_CHK, E_LINK, E_NAME, E_SIZE, E_STATE, LINK_NONE, ST_FIRST, ST_FREE,
    ST_LAST, ST_MIDDLE,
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

fn write_u32(buf: &mut [u8], v: u32) {
    buf[0..4].copy_from_slice(&v.to_le_bytes());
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

/// The directory entries of the files a write replaces, one bit per entry.
#[cfg(test)]
struct Replaced {
    first_entries: u16,
    all_entries: u16,
}

/// [`Card::write`] taken apart, so that a [`CardJob`](crate::CardJob) can
/// plan a save a few frames at a time ([`CardJob::plan_write`](crate::CardJob::plan_write)).
/// `write` itself runs it in one go, so both send the same frames in the same
/// order.
///
/// Steps, in the order of the one-pass writer it replaced: the directory is
/// scanned (one entry a unit, the chain of a file with the same name counted
/// with it) for the copy to release and the free entries to take; then the
/// title and icon frames, the data frames, the new entries from the last to
/// the first, and the old copy's entries, first entries first. Every frame
/// written is a unit.
///
/// All zero is [`WriteSteps::IDLE`], so a `static` job that holds one stays in
/// `.bss`.
#[repr(C)]
pub(crate) struct WriteSteps {
    phase: WritePhase,
    cursor: u32,
    need: u32,
    got: u32,
    total: u32,
    first_entries: u32,
    all_entries: u32,
    hdr: [u8; CONTAINER_LEN],
    alloc: [u8; DATA_BLOCKS + 1],
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[repr(u32)]
enum WritePhase {
    Idle = 0,
    /// Directory entry `cursor` is next.
    Scan,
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
        got: 0,
        total: 0,
        first_entries: 0,
        all_entries: 0,
        hdr: [0; CONTAINER_LEN],
        alloc: [0; DATA_BLOCKS + 1],
    };

    /// A write of `stored_len` bytes under `name`. Checks what
    /// [`Card::write`] checks before it reads the card.
    pub(crate) fn new(
        name: &str,
        title: &str,
        stored_len: usize,
        compressed: bool,
        raw_len: u32,
    ) -> Result<Self> {
        validate_name(name.as_bytes())?;
        validate_title(title)?;
        let total = CONTAINER_LEN + stored_len;
        let need = blocks_for(total);
        if need > DATA_BLOCKS {
            return Err(Error::NoSpace);
        }
        let mut steps = WriteSteps::IDLE;
        steps.hdr[0..4].copy_from_slice(&CONTAINER_MAGIC);
        steps.hdr[4] = if compressed { FLAG_COMPRESSED } else { 0 };
        write_u32(&mut steps.hdr[8..], raw_len);
        write_u32(&mut steps.hdr[12..], stored_len as u32);
        steps.phase = WritePhase::Scan;
        steps.need = need as u32;
        steps.total = total as u32;
        Ok(steps)
    }

    /// Whether a write has been started and has not finished.
    pub(crate) fn is_started(&self) -> bool {
        !matches!(self.phase, WritePhase::Idle | WritePhase::Done)
    }

    /// Do at least one unit and at most `budget` (see the type), then say
    /// whether the write is complete. `name`, `title`, `stored` and `icon` must
    /// be the ones the write began with; a payload of another length fails
    /// with [`Error::Protocol`].
    pub(crate) fn step<B: Block>(
        &mut self,
        card: &mut Card<B>,
        name: &str,
        title: &str,
        stored: &[u8],
        icon: Option<&SaveIcon>,
        budget: u32,
    ) -> Result<bool> {
        if self.phase == WritePhase::Idle || CONTAINER_LEN + stored.len() != self.total as usize {
            return Err(Error::Protocol);
        }
        let name = name.as_bytes();
        let need = self.need as usize;
        let mut spent = 0u32;
        while spent < budget.max(1) {
            match self.phase {
                WritePhase::Scan => {
                    let i = self.cursor as usize;
                    if i == block_count() {
                        // The old file's blocks are not free, so a replacement needs
                        // room for both copies, and one that does not fit is refused
                        // before any write.
                        if (self.got as usize) < need {
                            return Err(Error::NoSpace);
                        }
                        self.phase = WritePhase::Title;
                        continue;
                    }
                    let e = card.read_dir(i)?;
                    spent += 1;
                    if e[E_STATE] == ST_FIRST && entry_name_eq(&e, name) {
                        self.first_entries |= 1 << i;
                        let chain = card.chain(i)?;
                        for &block in &chain.blocks[..chain.len] {
                            self.all_entries |= 1 << (block - 1);
                        }
                        spent += chain.len as u32;
                    }
                    if (self.got as usize) < need && is_free(e[E_STATE]) {
                        self.alloc[self.got as usize] = i as u8;
                        self.got += 1;
                    }
                    self.cursor += 1;
                }
                WritePhase::Title => {
                    card.write_title(self.alloc[0] + 1, title, need as u8, icon)?;
                    spent += 2;
                    self.phase = WritePhase::Data;
                    self.cursor = 0;
                }
                WritePhase::Data => {
                    let total = self.total as usize;
                    let from = self.cursor as usize * FRAME_SIZE;
                    if from >= total {
                        self.phase = WritePhase::Entries;
                        self.cursor = 0;
                        continue;
                    }
                    let to = (from + FRAME_SIZE).min(total);
                    let mut frame = [0u8; FRAME_SIZE];
                    if from < CONTAINER_LEN {
                        let n = CONTAINER_LEN.min(to) - from;
                        frame[..n].copy_from_slice(&self.hdr[from..from + n]);
                    }
                    let at = from.max(CONTAINER_LEN);
                    if at < to {
                        frame[at - from..to - from]
                            .copy_from_slice(&stored[at - CONTAINER_LEN..to - CONTAINER_LEN]);
                    }
                    // The title and icon take the first two frames of the first block.
                    let p = self.cursor as usize + 2;
                    let block = p / FRAMES_PER_BLOCK;
                    if block >= need {
                        return Err(Error::NoSpace);
                    }
                    let phys = (self.alloc[block] as u16 + 1) * FRAMES_PER_BLOCK as u16
                        + (p % FRAMES_PER_BLOCK) as u16;
                    card.dev.write_frame(phys, &frame)?;
                    spent += 1;
                    self.cursor += 1;
                }
                WritePhase::Entries => {
                    let done = self.cursor as usize;
                    if done == need {
                        self.phase = WritePhase::ReleaseFirst;
                        self.cursor = 0;
                        continue;
                    }
                    // The first entry goes last: a file appears only once its whole
                    // chain is in place, so a card pulled before then still holds
                    // the old save.
                    let k = need - 1 - done;
                    let mut e = [0u8; FRAME_SIZE];
                    e[E_STATE] = if k == 0 {
                        ST_FIRST // a single-block file is FIRST with a terminal link
                    } else if k == need - 1 {
                        ST_LAST
                    } else {
                        ST_MIDDLE
                    };
                    // Link points at the NEXT block's directory index.
                    let link = if k + 1 < need {
                        self.alloc[k + 1] as u16
                    } else {
                        LINK_NONE
                    };
                    e[E_LINK] = link as u8;
                    e[E_LINK + 1] = (link >> 8) as u8;
                    if k == 0 {
                        // Sony's directory field is allocated file size, not payload
                        // length: one 0x2000-byte unit for every linked card block.
                        write_u32(&mut e[E_SIZE..], (need * BLOCK_CAP) as u32);
                        let n = name.len().min(MAX_NAME_LEN);
                        e[E_NAME..E_NAME + n].copy_from_slice(&name[..n]);
                    }
                    card.write_dir(self.alloc[k] as usize, &mut e)?;
                    spent += 1;
                    self.cursor += 1;
                }
                // The new save is whole. Release the old one, first entries first
                // so it disappears in one frame write.
                WritePhase::ReleaseFirst | WritePhase::ReleaseRest => {
                    let first = self.phase == WritePhase::ReleaseFirst;
                    let mask = if first {
                        self.first_entries
                    } else {
                        self.all_entries & !self.first_entries
                    };
                    let i = self.cursor as usize;
                    if i == block_count() {
                        self.cursor = 0;
                        self.phase = if first {
                            WritePhase::ReleaseRest
                        } else {
                            WritePhase::Done
                        };
                        continue;
                    }
                    self.cursor += 1;
                    if mask & (1 << i) != 0 {
                        card.free_entry(i)?;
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
// Sequential reader over a file's payload region (skips title+icon frames).
// --------------------------------------------------------------------------

struct DataCursor<'a> {
    blocks: &'a [u8],
    li: usize,  // index into `blocks`
    fib: usize, // frame-in-block (starts at 2 for the first block)
    off: usize, // byte within the current frame
    frame: [u8; FRAME_SIZE],
    loaded: bool,
}

impl<'a> DataCursor<'a> {
    fn new(blocks: &'a [u8]) -> Self {
        DataCursor {
            blocks,
            li: 0,
            fib: 2, // skip title + icon frames of the first block
            off: 0,
            frame: [0; FRAME_SIZE],
            loaded: false,
        }
    }

    fn next_byte<B: Block>(&mut self, dev: &mut B) -> Result<u8> {
        if self.li >= self.blocks.len() {
            return Err(Error::Corrupt);
        }
        if !self.loaded {
            let phys = self.blocks[self.li] as u16 * FRAMES_PER_BLOCK as u16 + self.fib as u16;
            dev.read_frame(phys, &mut self.frame)?;
            self.loaded = true;
        }
        let b = self.frame[self.off];
        self.off += 1;
        if self.off == FRAME_SIZE {
            self.off = 0;
            self.loaded = false;
            self.fib += 1;
            if self.fib == FRAMES_PER_BLOCK {
                self.fib = 0;
                self.li += 1;
            }
        }
        Ok(b)
    }

    fn read_exact<B: Block>(&mut self, dev: &mut B, out: &mut [u8]) -> Result<()> {
        for b in out.iter_mut() {
            *b = self.next_byte(dev)?;
        }
        Ok(())
    }
}

// --------------------------------------------------------------------------
// Sequential writer over a file's payload region.
// --------------------------------------------------------------------------

// --------------------------------------------------------------------------
// Filesystem operations on Card.
// --------------------------------------------------------------------------

/// The directory size as a loop bound LLVM cannot see through. With the constant, every loop over
/// the directory unrolled fifteen copies of `read_dir` and its 128-byte checksum.
#[inline(always)]
fn block_count() -> usize {
    core::hint::black_box(DATA_BLOCKS)
}

impl<B: Block> Card<B> {
    /// Read directory entry `index`, refusing one whose XOR checksum does not
    /// match. Every operation walks these entries, so a flipped link or state
    /// byte must stop it before it frees or reuses another save's blocks.
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] on a checksum mismatch, or whatever the device reports.
    #[inline(never)]
    pub fn read_dir(&mut self, index: usize) -> Result<[u8; FRAME_SIZE]> {
        let mut f = [0u8; FRAME_SIZE];
        self.dev.read_frame(1 + index as u16, &mut f)?;
        if checksum(&f) != f[E_CHK] {
            return Err(Error::Corrupt);
        }
        Ok(f)
    }

    #[inline(never)]
    fn write_dir(&mut self, index: usize, frame: &mut [u8; FRAME_SIZE]) -> Result<()> {
        frame[E_CHK] = checksum(frame);
        self.dev.write_frame(1 + index as u16, frame)
    }

    /// True if the card carries the `MC` directory header.
    pub fn is_formatted(&mut self) -> Result<bool> {
        let mut f = [0u8; FRAME_SIZE];
        self.dev.read_frame(0, &mut f)?;
        Ok(f[0] == b'M' && f[1] == b'C')
    }

    /// Validate the directory structure shared by strict validation and the
    /// narrowly-scoped legacy-size repair path.
    fn validate_structure(&mut self) -> Result<()> {
        let mut header = [0u8; FRAME_SIZE];
        self.dev.read_frame(0, &mut header)?;
        if header[0] != b'M' || header[1] != b'C' {
            return Err(Error::NotFormatted);
        }
        if checksum(&header) != header[E_CHK] {
            return Err(Error::Corrupt);
        }

        let mut states = [0u8; DATA_BLOCKS];
        let mut links = [LINK_NONE; DATA_BLOCKS];
        for i in 0..block_count() {
            let entry = self.read_dir(i)?;
            let state = entry[E_STATE];
            if !is_free(state) && !matches!(state, ST_FIRST | ST_MIDDLE | ST_LAST) {
                return Err(Error::Corrupt);
            }
            states[i] = state;
            links[i] = u16::from_le_bytes([entry[E_LINK], entry[E_LINK + 1]]);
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
        Ok(())
    }

    /// Validate the directory before a safety-critical write.
    ///
    /// This checks the `MC` header, every directory-sector checksum, every
    /// allocation state and link, rejects loops/cross-links and orphan
    /// continuation blocks, and requires each first entry's file size to
    /// equal its allocated chain in 8 KiB units as required by the Sony BIOS.
    /// It performs no writes.
    pub fn validate_filesystem(&mut self) -> Result<()> {
        self.validate_structure()?;
        for first in 0..block_count() {
            let entry = self.read_dir(first)?;
            if entry[E_STATE] != ST_FIRST {
                continue;
            }
            let chain = self.chain(first)?;
            let expected = (chain.len * BLOCK_CAP) as u32;
            if read_u32(&entry[E_SIZE..]) != expected {
                return Err(Error::Corrupt);
            }
        }
        Ok(())
    }

    /// Lay down a fresh, empty directory (byte-identical to a BIOS format's
    /// system area). Data blocks are left as-is; the directory marks them free.
    pub fn format(&mut self) -> Result<()> {
        // Frame 0: "MC" header.
        let mut hdr = [0u8; FRAME_SIZE];
        hdr[0] = b'M';
        hdr[1] = b'C';
        hdr[E_CHK] = checksum(&hdr);
        self.dev.write_frame(0, &hdr)?;

        // Frames 1..=15: free directory entries.
        for i in 0..block_count() {
            let mut e = [0u8; FRAME_SIZE];
            e[E_STATE] = ST_FREE;
            e[E_LINK] = 0xff;
            e[E_LINK + 1] = 0xff;
            self.write_dir(i, &mut e)?;
        }

        // Frames 16..=35: broken-sector list (all "no broken sector").
        for frame in 16..36u16 {
            let mut f = [0u8; FRAME_SIZE];
            f[0] = 0xff;
            f[1] = 0xff;
            f[2] = 0xff;
            f[3] = 0xff;
            f[8] = 0xff;
            f[9] = 0xff;
            self.dev.write_frame(frame, &f)?;
        }
        // Remaining system frames 36..=63: cleared.
        let zero = [0u8; FRAME_SIZE];
        for frame in 36..FRAMES_PER_BLOCK as u16 {
            self.dev.write_frame(frame, &zero)?;
        }
        Ok(())
    }

    /// Number of free 8 KiB blocks.
    pub fn free_blocks(&mut self) -> Result<usize> {
        let mut n = 0;
        for i in 0..block_count() {
            if is_free(self.read_dir(i)?[E_STATE]) {
                n += 1;
            }
        }
        Ok(n)
    }

    /// Find the first-block directory index of `name`, if present.
    ///
    /// # Errors
    ///
    /// As [`read_dir`](Self::read_dir), for any entry it walks.
    pub fn find(&mut self, name: &[u8]) -> Result<Option<usize>> {
        for i in 0..block_count() {
            let e = self.read_dir(i)?;
            if e[E_STATE] == ST_FIRST && entry_name_eq(&e, name) {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }

    /// Follow the link chain from a first-block entry.
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] on a loop, an overrun, a link out of range or a state that is not a
    /// file block, or as [`read_dir`](Self::read_dir).
    #[inline(never)]
    pub fn chain(&mut self, first: usize) -> Result<Chain> {
        let mut blocks = [0u8; DATA_BLOCKS];
        let mut len = 0;
        let mut idx = first;
        loop {
            if len >= DATA_BLOCKS {
                return Err(Error::Corrupt); // loop / overrun
            }
            let e = self.read_dir(idx)?;
            blocks[len] = (idx + 1) as u8; // physical block = dir index + 1
            len += 1;
            let link = u16::from_le_bytes([e[E_LINK], e[E_LINK + 1]]);
            match e[E_STATE] {
                ST_LAST => break,
                ST_FIRST | ST_MIDDLE => {
                    if link == LINK_NONE {
                        break; // single-block file (first with no link)
                    }
                    if link as usize >= DATA_BLOCKS {
                        return Err(Error::Corrupt);
                    }
                    idx = link as usize;
                }
                _ => return Err(Error::Corrupt),
            }
        }
        Ok(Chain { blocks, len })
    }

    /// [`read_dir`](Self::read_dir) with `options`: with `accept_bad_checksum` a frame whose
    /// checksum does not match is returned as it is.
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] on a checksum mismatch unless it is accepted, or what the device reports.
    pub fn read_dir_with(&mut self, index: usize, options: DirOptions) -> Result<[u8; FRAME_SIZE]> {
        if options.accept_bad_checksum {
            let mut f = [0u8; FRAME_SIZE];
            self.dev.read_frame(1 + index as u16, &mut f)?;
            Ok(f)
        } else {
            self.read_dir(index)
        }
    }

    /// [`find`](Self::find) with `options`: `wildcards` makes `name` a pattern, and
    /// `accept_bad_checksum` lets the walk pass a damaged entry.
    ///
    /// # Errors
    ///
    /// As [`read_dir_with`](Self::read_dir_with), for any entry it walks.
    pub fn find_with(&mut self, name: &[u8], options: DirOptions) -> Result<Option<usize>> {
        for i in 0..block_count() {
            let e = self.read_dir_with(i, options)?;
            if e[E_STATE] != ST_FIRST {
                continue;
            }
            if dir::entry_matches(name, &e, options.wildcards) {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }

    /// [`chain`](Self::chain) with `options`: with `stop_at_bad_link` the chain ends where the
    /// BIOS's would (the last-block state, a link that is `FFFF` or out of range, or fifteen
    /// blocks) and the blocks so far are returned; `accept_bad_checksum` applies to each entry.
    ///
    /// # Errors
    ///
    /// As [`chain`](Self::chain) unless `stop_at_bad_link` turns the fault into an end.
    pub fn chain_with(&mut self, first: usize, options: DirOptions) -> Result<Chain> {
        if !options.stop_at_bad_link {
            if !options.accept_bad_checksum {
                return self.chain(first);
            }
            return self.chain_walk(first, options, true);
        }
        self.chain_walk(first, options, false)
    }

    fn chain_walk(
        &mut self,
        first: usize,
        options: DirOptions,
        strict_links: bool,
    ) -> Result<Chain> {
        let mut blocks = [0u8; DATA_BLOCKS];
        let mut len = 0;
        let mut idx = first;
        while len < DATA_BLOCKS {
            let e = self.read_dir_with(idx, options)?;
            blocks[len] = (idx + 1) as u8;
            len += 1;
            let link = u16::from_le_bytes([e[E_LINK], e[E_LINK + 1]]);
            if strict_links {
                match e[E_STATE] {
                    ST_LAST => return Ok(Chain { blocks, len }),
                    ST_FIRST | ST_MIDDLE => {
                        if link == LINK_NONE {
                            return Ok(Chain { blocks, len });
                        }
                        if link as usize >= DATA_BLOCKS {
                            return Err(Error::Corrupt);
                        }
                    }
                    _ => return Err(Error::Corrupt),
                }
            } else if e[E_STATE] == ST_LAST || link as usize >= DATA_BLOCKS {
                break;
            }
            idx = link as usize;
        }
        if strict_links && len >= DATA_BLOCKS {
            return Err(Error::Corrupt);
        }
        Ok(Chain { blocks, len })
    }

    /// List all files. Returns the number written to `out` (capped at its len).
    pub fn list(&mut self, out: &mut [Entry]) -> Result<usize> {
        let mut n = 0;
        for i in 0..block_count() {
            let e = self.read_dir(i)?;
            if e[E_STATE] != ST_FIRST {
                continue;
            }
            if n >= out.len() {
                break;
            }
            let mut name = [0u8; MAX_NAME_LEN + 1];
            let name_len = copy_entry_name(&e, &mut name);
            let blocks = self.chain(i)?.len as u8;
            out[n] = Entry {
                name,
                name_len,
                blocks,
            };
            n += 1;
        }
        Ok(n)
    }

    /// Delete `name`, freeing its blocks. `Ok(())` even if it did not exist.
    pub fn delete(&mut self, name: &str) -> Result<()> {
        let name = name.as_bytes();
        let Some(first) = self.find(name)? else {
            return Ok(());
        };
        let chain = self.chain(first)?;
        for k in 0..chain.len {
            let index = chain.blocks[k] as usize - 1;
            let mut e = [0u8; FRAME_SIZE];
            e[E_STATE] = ST_FREE;
            e[E_LINK] = 0xff;
            e[E_LINK + 1] = 0xff;
            self.write_dir(index, &mut e)?;
        }
        Ok(())
    }

    /// Write a save (uncompressed), replacing any existing file of the same
    /// name. The old save stays on the card until the new one is complete, so a
    /// failed or interrupted write leaves it readable; the price is that the
    /// card needs room for both copies at once, and a write that does not fit
    /// returns [`Error::NoSpace`] without touching the card. `name` is the BIOS file name (product code + label, <= 20 ASCII);
    /// `title` is the human-readable label shown by the card manager (<= 32
    /// ASCII).
    pub fn write(&mut self, name: &str, title: &str, data: &[u8]) -> Result<()> {
        self.write_inner(name, title, data, false, data.len() as u32, None)
    }

    /// Write an uncompressed save with a caller-supplied native 16×16 icon.
    pub fn write_with_icon(
        &mut self,
        name: &str,
        title: &str,
        data: &[u8],
        icon: &SaveIcon,
    ) -> Result<()> {
        self.write_inner(name, title, data, false, data.len() as u32, Some(icon))
    }

    /// Write a save, compressing the payload with LZSS when it helps. `scratch`
    /// receives the compressor output and must be at least `data.len()` bytes;
    /// if compression does not shrink the data, it is stored as-is.
    #[cfg(feature = "compress")]
    pub fn write_compressed(
        &mut self,
        name: &str,
        title: &str,
        data: &[u8],
        scratch: &mut [u8],
    ) -> Result<()> {
        match crate::compress::compress(data, scratch) {
            Some(clen) if clen < data.len() => {
                self.write_inner(name, title, &scratch[..clen], true, data.len() as u32, None)
            }
            _ => self.write_inner(name, title, data, false, data.len() as u32, None),
        }
    }

    fn write_inner(
        &mut self,
        name: &str,
        title: &str,
        stored: &[u8],
        compressed: bool,
        raw_len: u32,
        icon: Option<&SaveIcon>,
    ) -> Result<()> {
        let mut steps = WriteSteps::new(name, title, stored.len(), compressed, raw_len)?;
        while !steps.step(self, name, title, stored, icon, u32::MAX)? {}
        Ok(())
    }

    #[cfg(test)]
    /// Directory indices of every file called `name`, as bit masks: the first
    /// entries and every entry of the chains they own. Normally one file, but a
    /// card pulled during a replacement can leave the old and new copies both.
    fn same_name_blocks(&mut self, name: &[u8]) -> Result<Replaced> {
        let mut found = Replaced {
            first_entries: 0,
            all_entries: 0,
        };
        for i in 0..block_count() {
            let e = self.read_dir(i)?;
            if e[E_STATE] != ST_FIRST || !entry_name_eq(&e, name) {
                continue;
            }
            found.first_entries |= 1 << i;
            let chain = self.chain(i)?;
            for &block in &chain.blocks[..chain.len] {
                found.all_entries |= 1 << (block - 1);
            }
        }
        Ok(found)
    }

    /// Mark every directory entry in `mask` free, lowest index first.
    #[cfg(test)]
    fn free_blocks_in(&mut self, mask: u16) -> Result<()> {
        for i in 0..block_count() {
            if mask & (1 << i) != 0 {
                self.free_entry(i)?;
            }
        }
        Ok(())
    }

    /// Mark directory entry `index` free.
    fn free_entry(&mut self, index: usize) -> Result<()> {
        let mut e = [0u8; FRAME_SIZE];
        e[E_STATE] = ST_FREE;
        e[E_LINK] = 0xff;
        e[E_LINK + 1] = 0xff;
        self.write_dir(index, &mut e)
    }

    /// Write the `SC` title header + default icon into a file's first block.
    fn write_title(
        &mut self,
        phys_block: u8,
        title: &str,
        blocks: u8,
        icon: Option<&SaveIcon>,
    ) -> Result<()> {
        let mut hdr = [0u8; FRAME_SIZE];
        hdr[0] = b'S';
        hdr[1] = b'C';
        hdr[T_ICON_FLAG] = 0x11; // one icon frame
        hdr[T_BLOCKS] = blocks;
        // Title as Shift-JIS: ASCII is a single-byte subset, copied verbatim.
        let tb = title.as_bytes();
        let n = tb.len().min(T_TITLE_LEN);
        hdr[T_TITLE..T_TITLE + n].copy_from_slice(&tb[..n]);
        // Icon palette.
        let clut = icon.map(|icon| icon.palette).unwrap_or_else(default_clut);
        for (i, c) in clut.iter().enumerate() {
            hdr[T_CLUT + i * 2] = *c as u8;
            hdr[T_CLUT + i * 2 + 1] = (*c >> 8) as u8;
        }
        let base = phys_block as u16 * FRAMES_PER_BLOCK as u16;
        self.dev.write_frame(base, &hdr)?;

        // Icon pixels in the next frame.
        let mut pixels = [0u8; FRAME_SIZE];
        match icon {
            Some(icon) => pixels.copy_from_slice(&icon.pixels),
            None => default_icon(&mut pixels),
        }
        self.dev.write_frame(base + 1, &pixels)?;
        Ok(())
    }

    /// Read a save into `buf`. Returns the payload length. Transparently
    /// decompresses if the save was written with [`Card::write_compressed`]
    /// (requires the `compress` feature).
    pub fn read(&mut self, name: &str, buf: &mut [u8]) -> Result<usize> {
        let name = name.as_bytes();
        let first = self.find(name)?.ok_or(Error::NotFound)?;
        let chain = self.chain(first)?;
        let blocks = &chain.blocks[..chain.len];

        let mut cur = DataCursor::new(blocks);
        let mut hdr = [0u8; CONTAINER_LEN];
        cur.read_exact(&mut self.dev, &mut hdr)?;
        if hdr[0..4] != CONTAINER_MAGIC {
            return Err(Error::BadContainer);
        }
        let flags = hdr[4];
        let raw_len = read_u32(&hdr[8..]) as usize;
        let stored_len = read_u32(&hdr[12..]) as usize;
        if buf.len() < raw_len {
            return Err(Error::BufferTooSmall);
        }

        if flags & FLAG_COMPRESSED == 0 {
            // Writer invariant: uncompressed saves store the payload verbatim,
            // so the two lengths must agree. A mismatch means a corrupt header;
            // reject it instead of trusting stored_len (which was never checked
            // against buf and could slice out of bounds).
            if stored_len != raw_len {
                return Err(Error::BadContainer);
            }
            cur.read_exact(&mut self.dev, &mut buf[..stored_len])?;
            return Ok(stored_len);
        }

        // Compressed: stream the compressed bytes straight into the LZSS decoder,
        // which uses `buf` itself as the history window (no scratch needed).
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
                    match cur.next_byte(&mut self.dev) {
                        Ok(byte) => Some(byte),
                        Err(e) => {
                            transport_error = Some(e);
                            None
                        }
                    }
                },
                &mut buf[..raw_len],
            );
            if let Some(e) = transport_error {
                return Err(e);
            }
            let produced = produced.ok_or(Error::Compression)?;
            if produced != raw_len {
                return Err(Error::Compression);
            }
            Ok(raw_len)
        }
        #[cfg(not(feature = "compress"))]
        {
            let _ = stored_len;
            Err(Error::Compression)
        }
    }
}

// --------------------------------------------------------------------------
// Name / title helpers.
// --------------------------------------------------------------------------

fn validate_name(name: &[u8]) -> Result<()> {
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        return Err(Error::BadName);
    }
    if name.iter().any(|&b| !(0x20..=0x7e).contains(&b)) {
        return Err(Error::BadName);
    }
    Ok(())
}

fn validate_title(title: &str) -> Result<()> {
    if title.is_empty() || title.len() > 32 {
        return Err(Error::BadName);
    }
    Ok(())
}

fn entry_name_eq(entry: &[u8; FRAME_SIZE], name: &[u8]) -> bool {
    let mut buf = [0u8; MAX_NAME_LEN + 1];
    let len = copy_entry_name(entry, &mut buf) as usize;
    &buf[..len] == name
}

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

/// 16-entry BGR555 palette: transparent, frame, fill, accent.
fn default_clut() -> [u16; 16] {
    let mut c = [0u16; 16];
    c[0] = 0x0000; // background
    c[1] = 0x7fff; // white frame
    c[2] = 0x7c00; // blue fill (BGR555: blue in high bits)
    c[3] = 0x03ff; // yellow accent
    c
}

/// Draw a 16x16 4bpp icon: a bordered blue square with an accent corner.
fn default_icon(out: &mut [u8; FRAME_SIZE]) {
    for y in 0..16usize {
        for x in 0..16usize {
            let idx: u8 = if x == 0 || x == 15 || y == 0 || y == 15 {
                1 // frame
            } else if (2..=5).contains(&x) && (2..=3).contains(&y) {
                3 // accent label strip
            } else {
                2 // fill
            };
            let byte = (y * 16 + x) / 2;
            if x & 1 == 0 {
                out[byte] = (out[byte] & 0xf0) | idx; // low nibble = left pixel
            } else {
                out[byte] = (out[byte] & 0x0f) | (idx << 4); // high nibble = right
            }
        }
    }
}
