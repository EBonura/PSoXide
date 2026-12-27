// SPDX-License-Identifier: GPL-2.0-or-later
//! PlayStation 1 memory-card driver.
//!
//! Three layers, each usable on its own:
//!
//! 1. **Transport** -- a [`Block`] device exposes the card as 1024 raw 128-byte
//!    frames. [`HardwareCard`] talks to a physical card over SIO0 (feature
//!    `hw`, on by default); [`RamCard`] is an in-memory image for host tests and
//!    virtual saves.
//! 2. **Filesystem** -- [`Card`] wraps any [`Block`] and implements the standard
//!    PS1 directory: named files, block allocation with the real link-chain,
//!    BIOS-visible title + icon frames, and per-frame XOR checksums. Saves show
//!    up in the console's memory-card manager like any retail game.
//! 3. **Container** -- [`Card::write`] wraps payloads in a small self-describing
//!    header so [`Card::read`] can transparently handle both plain and (feature
//!    `compress`) LZSS-compressed saves.
//!
//! ## Why talk to SIO0 directly
//!
//! Like [`psx_pad`](../psx_pad), this avoids BIOS syscalls so the same code runs
//! under an HLE BIOS side-load or a real boot. The card protocol is a fixed
//! request/response the [`hardware`] module drives byte by byte, over the same
//! shared SIO0 transport the pad driver polls controllers with, so the port has
//! one owner (the `ControllerPort` token) however many drivers use it.
//!
//! ## Example
//!
//! ```text
//! use psx_mc::{Card, HardwareCard, Slot};
//!
//! // `port` is the `ControllerPort` token (or a `&mut` of it, to keep polling
//! // pads between saves).
//! let mut card = Card::new(HardwareCard::on_port(&mut port, Slot::One));
//! // A player's card is formatted only after they agree: see the `ask` module.
//! if !card.is_formatted()? && player_agreed {
//!     card.format()?;
//! }
//! card.write("BESLES-00000MYGAME01", "MY GAME", &save_bytes)?;
//!
//! let mut buf = [0u8; 8192];
//! let len = card.read("BESLES-00000MYGAME01", &mut buf)?;
//! ```
//!
//! ## Saving without stopping the frame
//!
//! `Card::write` on a [`HardwareCard`] is a blocking call: every frame
//! transaction takes milliseconds and each write is followed by the card's
//! commit time, so a save holds the CPU for seconds. A game loop that must
//! keep drawing hands the same operations to a [`CardJob`], which reads the
//! directory, runs them against a staged copy, then sends the writes one per
//! step with the commit waits spread over vblanks. See the [`job`] docs.
//!
//! One frame transaction still holds the CPU for its 140 bytes (130 to 150
//! lines on a console, hardware test 3.2). A [`FrameTransfer`] (feature `hw`)
//! moves the frame a byte at a time from a line interrupt or a bounded
//! [`FrameTransfer::pump`], and [`CardJob::step_beside`] runs the whole job on
//! it, so a save costs a picture only the filesystem's own work. See the
//! [`beside`] docs.
//!
//! All logic below the transport is pure and covered by host unit tests
//! (`cargo test --no-default-features`, optionally `--features compress`).

#![no_std]
#![allow(clippy::result_unit_err)]
// The filesystem and the frame transfers are `#[optimize(size)]`: a byte on the card's serial link
// takes about 1,000 CPU cycles, so their speed never shows, and a game keeps them resident. The
// compressor stays at full speed: it runs between frames, with no link to wait for.
#![feature(optimize_attribute)]

pub mod ask;
mod fs;
pub use ask::FormatQuestion;
pub use fs::{dir, Chain, DirOptions};
pub mod job;
mod ram;

#[cfg(test)]
mod tests;

#[cfg(feature = "compress")]
pub mod compress;

#[cfg(feature = "hw")]
#[doc(alias = "SIO0")]
pub mod hardware;

#[cfg(feature = "hw")]
pub mod beside;

pub use job::{queue_frames, CardJob, Staged, Step, DIR_FRAMES, FORMAT_FRAMES, SETTLE_VBLANKS};
pub use ram::RamCard;

#[cfg(feature = "hw")]
pub use beside::{FrameTransfer, Patience, Progress};
#[cfg(feature = "hw")]
pub use hardware::{HardwareCard, Slot, TransportFault, TransportTrace};
/// The token a [`HardwareCard`] drives the port through.
#[cfg(feature = "hw")]
pub use psx_io::periph::ControllerPort;

// --------------------------------------------------------------------------
// Card geometry (fixed by the hardware).
// --------------------------------------------------------------------------

/// Bytes per frame (the transfer unit of the serial protocol).
pub const FRAME_SIZE: usize = 128;
/// Frames per 8 KiB block.
pub const FRAMES_PER_BLOCK: usize = 64;
/// Total blocks on a standard card (block 0 is the directory).
pub const BLOCK_COUNT: usize = 16;
/// Total frames on a standard card.
pub const FRAME_COUNT: usize = BLOCK_COUNT * FRAMES_PER_BLOCK; // 1024
/// Total card size in bytes (128 KiB).
pub const CARD_SIZE: usize = FRAME_COUNT * FRAME_SIZE;
/// Usable save blocks (blocks 1..=15; block 0 holds the directory).
pub const DATA_BLOCKS: usize = BLOCK_COUNT - 1;
/// Maximum file-name length (region+product code + name), excluding the NUL.
pub const MAX_NAME_LEN: usize = 20;

/// A native PS1 memory-card save icon.
///
/// The BIOS displays a 16×16, 4bpp indexed image. `pixels` contains two
/// left-to-right pixels per byte (low nibble first); `palette` contains the 16
/// BGR555 colours. This type represents one static icon frame.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct SaveIcon {
    /// Sixteen BGR555 palette entries. Palette index zero is conventionally
    /// transparent.
    pub palette: [u16; 16],
    /// 16×16 pixels at 4bpp: exactly one 128-byte memory-card frame.
    pub pixels: [u8; FRAME_SIZE],
}

impl SaveIcon {
    /// Construct a static save icon from its native palette and packed pixels.
    pub const fn new(palette: [u16; 16], pixels: [u8; FRAME_SIZE]) -> Self {
        Self { palette, pixels }
    }
}

// --------------------------------------------------------------------------
// Errors.
// --------------------------------------------------------------------------

/// Everything that can go wrong talking to a card or its filesystem.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// No card responded on the port (no `/ACK`), or it was removed mid-transfer.
    NoCard,
    /// The card broke protocol (bad ID/ACK/terminator byte).
    Protocol,
    /// A frame's stored checksum did not match its data (read); likely a
    /// corrupt or half-written card.
    BadChecksum,
    /// Frame index past the end of the card.
    OutOfRange,
    /// The card has no valid `MC` directory header (needs [`Card::format`]).
    NotFormatted,
    /// No file with the requested name exists.
    NotFound,
    /// Not enough free blocks for the save.
    NoSpace,
    /// A file with that name already exists and `overwrite` was not set.
    Exists,
    /// The directory link-chain is inconsistent (corrupt card).
    Corrupt,
    /// The caller's read buffer is smaller than the stored payload.
    BufferTooSmall,
    /// The save is not a `psx-mc` container, or its header is malformed.
    BadContainer,
    /// The payload is compressed but this build lacks the `compress` feature,
    /// or decompression failed.
    Compression,
    /// A supplied name/title was empty or too long.
    BadName,
}

/// Convenience alias.
pub type Result<T> = core::result::Result<T, Error>;

// --------------------------------------------------------------------------
// Block transport abstraction.
// --------------------------------------------------------------------------

/// A card as a flat array of [`FRAME_COUNT`] 128-byte frames.
///
/// This is the seam between the hardware and the filesystem: implement it once
/// per backing (real card, RAM image, a file on a host) and the whole [`Card`]
/// filesystem works unchanged.
pub trait Block {
    /// Read frame `frame` (0..[`FRAME_COUNT`]) into `out`.
    fn read_frame(&mut self, frame: u16, out: &mut [u8; FRAME_SIZE]) -> Result<()>;
    /// Write `data` to frame `frame` (0..[`FRAME_COUNT`]).
    fn write_frame(&mut self, frame: u16, data: &[u8; FRAME_SIZE]) -> Result<()>;
    /// [`write_frame`](Self::write_frame) without waiting out the card's
    /// commit time afterwards.
    ///
    /// A physical card needs time to commit a frame to flash after the
    /// transfer, and no other transaction may reach it until that has passed.
    /// `write_frame` spins that time away inside the call; this variant returns
    /// as soon as the transfer ends, and the caller owes the card
    /// [`SETTLE_VBLANKS`] before the next read or write. [`CardJob`] is that
    /// caller, spreading the wait over frames. A device with no commit time
    /// (the default) simply writes.
    fn write_frame_unsettled(&mut self, frame: u16, data: &[u8; FRAME_SIZE]) -> Result<()> {
        self.write_frame(frame, data)
    }
}

// --------------------------------------------------------------------------
// Directory listing entry.
// --------------------------------------------------------------------------

/// One file as reported by [`Card::list`].
///
/// The fields stay public because games build `[Entry; N]` listing buffers
/// with a struct literal (voxide's save menu, the hello-memcard example).
/// Nothing relies on them for memory safety: [`Entry::name`] checks both the
/// length and the UTF-8.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// File name bytes (ASCII), `name_len` valid.
    pub name: [u8; MAX_NAME_LEN + 1],
    /// Valid length of `name`.
    pub name_len: u8,
    /// Number of 8 KiB blocks the file occupies.
    pub blocks: u8,
}

impl Entry {
    /// The file name as a `&str`.
    ///
    /// Names this crate writes are ASCII, but a listing reads whatever bytes
    /// the card holds, so a corrupt or foreign card can carry anything. Such
    /// a name (anything that is not ASCII), or a `name_len` past the buffer, reads as `"?"`.
    pub fn name(&self) -> &str {
        match self.name.get(..self.name_len as usize) {
            // SAFETY: ASCII is valid UTF-8. Checking byte-wise keeps `from_utf8` and its validator
            // (about 1 KB) out of the image; a name that is not ASCII reads as "?".
            Some(bytes) if bytes.is_ascii() => unsafe { core::str::from_utf8_unchecked(bytes) },
            _ => "?",
        }
    }
}

// --------------------------------------------------------------------------
// The filesystem handle. Method bodies live in `fs.rs`.
// --------------------------------------------------------------------------

/// A memory card with the standard PS1 filesystem on top of a [`Block`] device.
pub struct Card<B: Block> {
    pub(crate) dev: B,
}

impl<B: Block> Card<B> {
    /// Wrap a block device. Does no I/O; call [`Card::is_formatted`] /
    /// [`Card::format`] as needed.
    pub fn new(dev: B) -> Self {
        Card { dev }
    }

    /// Recover the underlying block device.
    pub fn into_inner(self) -> B {
        self.dev
    }

    /// Borrow the underlying block device.
    pub fn device(&mut self) -> &mut B {
        &mut self.dev
    }
}

/// The save-container header written ahead of every payload so reads are
/// self-describing. 16 bytes, little-endian.
///
/// ```text
/// 0  "PMC1"          magic
/// 4  flags (u8)      bit0 = payload is LZSS-compressed
/// 5  reserved[3]
/// 8  raw_len  (u32)  original payload length
/// 12 stored_len(u32) bytes stored after this header
/// ```
pub(crate) const CONTAINER_MAGIC: [u8; 4] = *b"PMC1";
pub(crate) const CONTAINER_LEN: usize = 16;
pub(crate) const FLAG_COMPRESSED: u8 = 1 << 0;
