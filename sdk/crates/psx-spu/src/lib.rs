// SPDX-License-Identifier: GPL-2.0-or-later
//! High-level PS1 SPU (Sound Processing Unit) API.
//!
//! Turns SPU-programming-by-magic-numbers into typed primitives:
//!
//! - [`Voice`] -- typed voice index in `0..24`.
//! - [`Pitch`] -- Q5.12 sample-rate multiplier; `Pitch::UNITY` =
//!   44100 Hz (one sample per SPU tick).
//! - [`Volume`] -- per-voice / main-output signed linear gain.
//! - [`CdVolume`] -- CD-DA / XA input signed Q15 gain.
//! - [`Adsr`] -- typed envelope descriptor; builds the two-word SPU
//!   envelope register pair.
//! - [`SpuAddr`] -- 8-byte-aligned SPU RAM pointer (the only shape
//!   voice-start / loop / transfer registers accept).
//!
//! Typical boot sequence:
//!
//! ```ignore
//! spu::init();                              // turn the SPU on, sensible defaults
//! spu::set_main_volume(Volume::MAX, Volume::MAX);
//! spu::upload_adpcm(SpuAddr::new(0x1010), &TONE_SAMPLE)?;
//! let v = Voice::V0;
//! v.set_volume(Volume::MAX, Volume::MAX);
//! v.set_pitch(Pitch::UNITY);
//! v.set_start_addr(SpuAddr::new(0x1010));
//! v.set_adsr(Adsr::default_tone());
//! Voice::start(v.mask());                   // start the tone
//! ```
//!
//! ## What this crate owns vs doesn't
//!
//! - **Owns**: typed register access, key-on/off masks, the ADPCM
//!   byte-stream upload path, ADSR encoding helpers, sample-start
//!   address alignment.
//! - **Doesn't own (yet)**: ADPCM encoder (ship pre-baked samples
//!   instead -- see `vendor/tone_*.adpcm`, or cook `.psau` with
//!   `psxed audio-pack`), reverb presets beyond [`ReverbPreset::HALL`].
//!   Those land as the ladder pulls them in.
//! - **Reverb**: [`ReverbPreset`], [`ReverbArea`], [`ReverbInput`],
//!   [`Spu::start_reverb`], [`stop_reverb`] and [`set_reverb_depth`].
//!
//! ## Q-format conventions
//!
//! - **Pitch**: Q5.12 in a u16. `0x1000` = 1.0 = the sample plays
//!   at its recorded rate (44100 Hz). Halving to `0x0800` drops an
//!   octave; `0x2000` raises one. Pitch field is 14 bits on
//!   hardware; values above `0x3FFF` clamp.
//! - **Volumes**: i16. Sign carries, the magnitude is linear. Max
//!   output is `0x3FFF` (= 1.0); `Volume::MAX` already uses this.
//!   Negative means "phase-inverted," used for stereo tricks we
//!   don't wire up here yet.
//! - **CD volumes**: signed Q15. Max input gain is `0x7FFF`, exposed
//!   as `CdVolume::MAX`.
//! - **SPU RAM addresses**: stored in registers as `addr / 8`,
//!   [`SpuAddr`] does the divide so the caller passes byte offsets.

#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

#[cfg(test)]
extern crate std;

use psx_hw::spu::{
    control as spucnt_bits, mask as voice_mask, status as spustat_bits, voice, CD_VOL_LEFT,
    CD_VOL_RIGHT, IRQ_ADDR, MAIN_VOL_LEFT, MAIN_VOL_RIGHT, REVERB_COEFFICIENTS, REVERB_VOL_LEFT,
    REVERB_VOL_RIGHT, REVERB_WORK_BASE, SPUCNT, SPUSTAT, TRANSFER_ADDR, TRANSFER_CTRL,
    TRANSFER_CTRL_NORMAL, TRANSFER_DATA,
};
use psx_io::periph::SpuDma;

// ======================================================================
// MMIO helpers -- hand-rolled volatile access at fixed SPU offsets
// ======================================================================

/// Raw MMIO write of a 16-bit SPU register.
///
/// Every SPU register is 16-bit (the controller doesn't care about
/// higher-width accesses -- the lower half is what matters). We go
/// through a volatile pointer so the compiler can't reorder writes
/// across register boundaries.
#[cfg(not(test))]
#[inline]
fn write_reg16(addr: u32, value: u16) {
    // SAFETY: SPU registers live in the hardware-MMIO window
    // (`psx_hw::spu`). The SDK only exposes functions
    // that compute their `addr` from typed handles whose
    // constructors validate ranges, so no caller can point this at
    // non-SPU memory.
    unsafe {
        core::ptr::write_volatile(addr as *mut u16, value);
    }
}

/// Raw MMIO read of a 16-bit SPU register.
#[cfg(not(test))]
#[inline]
fn read_reg16(addr: u32) -> u16 {
    // SAFETY: same MMIO contract as `write_reg16`.
    unsafe { core::ptr::read_volatile(addr as *const u16) }
}

// Host tests run against a register file instead of the MMIO window.
#[cfg(test)]
fn write_reg16(addr: u32, value: u16) {
    mock::write(addr, value);
}

#[cfg(test)]
fn read_reg16(addr: u32) -> u16 {
    mock::read(addr)
}

// ======================================================================
// The driver
// ======================================================================

/// The SPU's memory-moving driver: it owns the SPU's DMA channel, so the one
/// operation that copies RAM into sound RAM, the ADPCM upload, is a method
/// here and the borrow checker sees a second uploader.
///
/// The voice, volume and reverb registers are free functions in this crate:
/// writing one cannot touch RAM, so they need no owner yet.
///
/// ```text
/// let mut spu = psx_spu::Spu::new(peripherals.spu_dma);
/// spu.upload_adpcm(SpuAddr::new(0x1010), &TONE_SAMPLE)?;
/// ```
#[derive(Debug)]
#[repr(transparent)]
pub struct Spu(SpuDma);

impl Spu {
    /// Take over the SPU: reset it to a sane playable state and write the
    /// silence block every one-shot's repeat address points at.
    ///
    /// Sets:
    /// - SPUCNT: enable, unmute, default reverb off, CD audio off
    /// - Main volume: max
    /// - Every voice: silenced (volume 0, ADSR release fire, key-off)
    /// - Reverb input and wet-output depth, pitch-mod, and noise: all disabled
    /// - Transfer mode: "normal" (the upload path we expose)
    ///
    /// Call once at boot before any voice operations.
    ///
    /// The silence block goes over DMA like any upload. It is 16 bytes, so its
    /// wait only runs out on a wedged channel; that is reported like every
    /// other timeout (the debug console in a `host-tty` build, the stop-panel
    /// counters in a `console-diag` one) but not returned, since a driver that
    /// failed to write 16 bytes is still the only way to reach the SPU.
    #[doc(alias = "SpuInit")]
    #[inline(always)]
    pub fn new(mut dma: SpuDma) -> Self {
        init_with(&mut dma);
        Self(dma)
    }

    /// Upload ADPCM sample bytes to SPU RAM.
    ///
    /// Goes over DMA channel 4 when `bytes` is word-aligned and a whole number
    /// of words, and otherwise (`include_bytes!` data, an odd number of
    /// halfwords) through the manual-transfer FIFO, at most
    /// [`MANUAL_BURST_HALFWORDS`] at a time, each burst drained before the
    /// next. Both paths land the same bytes in the emulator and report a stuck
    /// transfer the same way.
    ///
    /// Only the DMA path is proven on a console (hardware tests v2.24). The
    /// manual-write path is the fallback and is unproven on hardware until
    /// hardware-test rows 0x9BB and 0x9BC (v2.25) run: include sample data with
    /// `psx_sfx::include_psau!` (or keep it in a [`WordAligned`]) so it never
    /// takes it.
    ///
    /// `bytes` must be a multiple of 2 (one halfword per two bytes).
    /// `dest` must be 8-byte-aligned (the SPU voice-start register's
    /// resolution) and above the silence block.
    ///
    /// The DMA path sends [`UPLOAD_PIECE_BYTES`] at a time and waits each
    /// piece out against a budget sized from its length at the console's rate,
    /// so an upload of any size lands whole on silicon, not only on emulators.
    ///
    /// # Errors
    /// [`TransferTimeout`] when a DMA piece or a manual-write burst did not
    /// finish inside its budget (a wedged channel or a stuck busy flag):
    /// nothing after it was sent, and only [`TransferTimeout::landed_bytes`]
    /// are known to be in SPU RAM. The caller decides what a missing sample
    /// means; it is never silently partial.
    ///
    /// # Panics
    /// If `bytes` is odd in length, or `dest` overlaps the silence block at
    /// 0x1000.
    #[doc(alias = "SpuWrite")]
    pub fn upload_adpcm(&mut self, dest: SpuAddr, bytes: &[u8]) -> Result<(), TransferTimeout> {
        upload_adpcm_with(&mut self.0, dest, bytes)
    }

    /// Start an upload and return at once: the DMA channel moves the samples
    /// while the program goes on. For sound that arrives during play, where
    /// [`upload_adpcm`](Self::upload_adpcm) would hold a frame for about 33
    /// clocks a halfword (2 KiB is some 16 scanlines on a console).
    ///
    /// The [`Upload`] owns the driver until it is finished, so nothing else can
    /// upload or start a reverb over it. Voices, volumes and the CD input may
    /// be changed meanwhile. Ask [`Upload::is_done`] once a frame, then call
    /// [`Upload::finish`] to get the driver back; the samples may be played
    /// after that, not before.
    ///
    /// ```text
    /// // SAFETY: `BANK` is static and nothing writes to it.
    /// let mut upload = unsafe { spu.begin_upload(SpuAddr::new(0x1010), BANK.as_bytes()) };
    /// // ... every frame:
    /// if upload.is_done() {
    ///     let (spu, landed) = upload.finish();
    /// }
    /// ```
    ///
    /// What it costs the program: hardware test 3.2 timed short pieces of code
    /// beside a 1 KB sound DMA on a console (records `0x1C00` to `0x1C2D`); their
    /// middle values match the emulator's, the slowest are about 60 clocks
    /// longer. An instruction-cache flush (`psx_rt::cache`, which an overlay or
    /// code install runs) waits for every DMA channel to go idle, this one
    /// included, so don't flush while an upload is on its way: the flush would
    /// stall until the samples have landed.
    ///
    /// The whole of `bytes` goes as one transfer. It takes the DMA path only,
    /// so the source must be word-aligned (`psx_sfx::include_psau!`,
    /// [`WordAligned`]).
    ///
    /// # Safety
    /// `bytes` must stay readable and unchanged until [`Upload::finish`] has
    /// returned: the channel reads it behind the program's back, and the borrow
    /// ends when this function returns. Dropping the [`Upload`] stops nothing.
    ///
    /// # Panics
    /// If `bytes` is empty, not word-aligned or not a whole number of 16-byte
    /// ADPCM blocks, is longer than sound RAM, or if `dest` overlaps the
    /// silence block at 0x1000.
    pub unsafe fn begin_upload(self, dest: SpuAddr, bytes: &[u8]) -> Upload {
        assert!(
            !bytes.is_empty()
                && bytes.len().is_multiple_of(16)
                && bytes.len() <= SPU_RAM_BYTES as usize
                && (bytes.as_ptr() as usize).is_multiple_of(4),
            "begin_upload: whole word-aligned ADPCM blocks only",
        );
        assert_above_silence_block(dest);
        let words = (bytes.len() / 4) as u32;
        let (block, count) = dma_blocks(words);
        let _ = begin_dma_write(dest);
        enable_dma_channel();
        // SAFETY: `block * count` is exactly the slice, which the caller keeps until the
        // transfer is over. `self` owns the channel, and every transfer before this one was
        // waited out, so it is idle.
        unsafe { start_dma_words(bytes.as_ptr().cast(), block, count) };
        Upload {
            spu: self,
            dest,
            words,
            began: vblanks(),
        }
    }

    /// Give the DMA token back.
    #[inline(always)]
    pub fn release(self) -> SpuDma {
        self.0
    }
}

/// An upload on its way into sound RAM, from [`Spu::begin_upload`]. It holds the
/// driver until [`finish`](Self::finish).
#[derive(Debug)]
#[must_use = "only `finish` gives the driver back and says whether the samples landed"]
pub struct Upload {
    spu: Spu,
    dest: SpuAddr,
    words: u32,
    /// The VBlank count when it was started.
    began: u32,
}

impl Upload {
    /// Whether the channel has handed everything over. Two register reads; it
    /// never waits.
    ///
    /// It stays `false` for a wedged channel. A program that wants to give up
    /// calls [`finish`](Self::finish), whose wait is bounded.
    #[must_use]
    pub fn is_done(&self) -> bool {
        !dma_busy() && read_reg16(SPUSTAT) & spustat_bits::TRANSFER_BUSY == 0
    }

    /// End the upload and get the driver back. May be called at any time: what
    /// is still on its way is waited for, up to the same budget as
    /// [`Spu::upload_adpcm`]'s.
    ///
    /// The SPU goes on writing for a moment after the channel is done, and that
    /// moment is waited out too, unless enough VBlanks have gone by since the
    /// start that it must be long over. So a program that finishes an upload
    /// the frame after it began does not wait at all at 30 frames a second.
    ///
    /// # Errors
    /// [`TransferTimeout`] when the channel did not finish inside its budget.
    /// How much landed is not known, so `landed_bytes` is 0. It is on record in
    /// [`first_upload_fault`] like every other timeout.
    pub fn finish(self) -> (Spu, Result<(), TransferTimeout>) {
        let long_over =
            self.is_done() && vblanks().wrapping_sub(self.began) >= vblanks_to_land(self.words);
        let mut result = Ok(());
        if !long_over {
            if !finish_dma(self.words) {
                result = Err(TransferTimeout { landed_bytes: 0 });
            }
            wait_transfer_idle();
        }
        // Read again, not restored from the start: the CD input or the reverb may have been
        // switched while the samples were on their way.
        let control = read_reg16(SPUCNT);
        write_reg16(SPUCNT, control & !spucnt_bits::TRANSFER_MODE_MASK);
        if let Err(timeout) = result {
            note_timeout(self.dest, timeout);
        }
        (self.spu, result)
    }
}

/// VBlanks after which an upload of `words` words begun in the background has
/// certainly landed, if its channel reads idle: one for the edge that may have
/// come right after the start, and whole fields for twice the console's
/// transfer time.
const fn vblanks_to_land(words: u32) -> u32 {
    /// Fewer clocks than an NTSC field has (about 564,000).
    const FIELD_CLOCKS: u32 = 560_000;
    2 + words * psx_io::dma::SPU_CLOCKS_PER_WORD * 2 / FIELD_CLOCKS
}

/// A token for a deprecated forwarder that never took one.
fn steal_dma() -> SpuDma {
    // SAFETY: a token is a logic guard, not a memory-safety one (see
    // `psx_io::periph`), and the old free functions never took one.
    unsafe { SpuDma::steal() }
}

/// Reset the SPU to a sane playable state.
#[deprecated(note = "use `Spu::new` with the `SpuDma` token")]
pub fn init() {
    init_with(&mut steal_dma());
}

/// Upload ADPCM sample bytes to SPU RAM.
///
/// # Errors
/// As [`Spu::upload_adpcm`].
#[deprecated(note = "use `Spu::upload_adpcm` with the `SpuDma` token")]
pub fn upload_adpcm(dest: SpuAddr, bytes: &[u8]) -> Result<(), TransferTimeout> {
    upload_adpcm_with(&mut steal_dma(), dest, bytes)
}

/// An SPU transfer (an upload by DMA or by the manual-write FIFO, or a
/// reverb-area clear) that outlived its wait budget: the rest of the transfer
/// was not sent.
///
/// The budget is sixteen times the console's transfer time, so on a working
/// machine this means a wedged channel, not a slow one.
///
/// A caller cannot drop it by accident: the upload returns a `Result`, and a
/// build that denies warnings (every SDK gate, `-D warnings`) refuses an
/// unused one.
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// fn load(spu: &mut psx_spu::Spu, bytes: &[u8]) {
///     spu.upload_adpcm(psx_spu::SpuAddr::new(0x1010), bytes);
/// }
/// ```
///
/// Handled, the same call builds:
///
/// ```no_run
/// #![deny(unused_must_use)]
/// fn load(spu: &mut psx_spu::Spu, bytes: &[u8]) -> Result<(), psx_spu::TransferTimeout> {
///     spu.upload_adpcm(psx_spu::SpuAddr::new(0x1010), bytes)
/// }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct TransferTimeout {
    /// Bytes of the transfer sent in pieces that finished before the one that
    /// timed out: what is known to be in SPU RAM, from the destination up.
    pub landed_bytes: u32,
}

// ======================================================================
// Initialisation
// ======================================================================

// The register sequence behind `Spu::new`.
fn init_with(dma: &mut SpuDma) {
    // Silence everything immediately -- key-off on all 24 voices
    // before we touch any other state, so nothing glitches audibly
    // on cold boot.
    keys::write(keys::OFF, 0x00ff_ffff);

    // Zero every voice register block.
    for v in 0..24 {
        let base = voice::base(v as u32);
        write_reg16(base + voice::VOL_LEFT, 0);
        write_reg16(base + voice::VOL_RIGHT, 0);
        write_reg16(base + voice::PITCH, 0);
        write_reg16(base + voice::START_ADDR, 0);
        write_reg16(base + voice::ADSR_LO, 0);
        write_reg16(base + voice::ADSR_HI, 0);
    }

    // Disable reverb, noise, pitch modulation on all voices.
    write_reg16(voice_mask::REVERB_ENABLE_LO, 0);
    write_reg16(voice_mask::REVERB_ENABLE_HI, 0);
    // Clearing SPUCNT's reverb-master bit stops feedback writes but does not
    // stop the hardware read/APF/output path. The retail BIOS leaves a live
    // preset (including non-zero vLOUT and mBASE) behind; a later sample-bank
    // DMA can overwrite that work area and become audible even with EON=0.
    // PA5 on silicon measured 56.8 dB of suppression from these two writes.
    write_reg16(REVERB_VOL_LEFT, 0);
    write_reg16(REVERB_VOL_RIGHT, 0);
    // Park the reverb work area at the very top of SPU RAM.
    //
    // The work area runs from mBASE upward to the end of RAM, so a BIOS-left
    // base low in memory reserves most of SPU RAM for reverb and anything a
    // game uploads above it shares memory with the reverb engine. Zeroing the
    // volumes above silences reverb's OUTPUT but leaves that claim on memory,
    // and nothing else here moves it.
    write_reg16(REVERB_WORK_BASE, 0xfffe);
    write_reg16(voice_mask::PITCH_MOD_LO, 0);
    write_reg16(voice_mask::PITCH_MOD_HI, 0);
    write_reg16(voice_mask::NOISE_LO, 0);
    write_reg16(voice_mask::NOISE_HI, 0);

    // Main volume to max -- per-voice volume still controls the mix.
    write_reg16(MAIN_VOL_LEFT, Volume::MAX.register_bits());
    write_reg16(MAIN_VOL_RIGHT, Volume::MAX.register_bits());
    write_reg16(CD_VOL_LEFT, CdVolume::SILENCE.0 as u16);
    write_reg16(CD_VOL_RIGHT, CdVolume::SILENCE.0 as u16);

    // SPUCNT: bit 15 = SPU enable, bit 14 = mute OFF (i.e. audible),
    // everything else zero. Writing in that order matches PSX-SPX's
    // recommendation -- enable-then-unmute avoids a click.
    write_reg16(SPUCNT, spucnt_bits::ENABLE); // enabled, muted
    wait_spu_status(0x0000); // wait for SPUSTAT to stabilise
    write_reg16(SPUCNT, spucnt_bits::ENABLE | spucnt_bits::UNMUTE); // enabled + unmuted
    wait_spu_status(0x0000);

    // Transfer mode: "Stop" (bit 0..=2 = 0). Games toggle this to
    // Manual/DMA as needed when uploading.
    write_reg16(TRANSFER_CTRL, TRANSFER_CTRL_NORMAL); // normal mode

    // The one upload allowed onto the silence block: it writes the block. A
    // timeout here is reported by `dma_write` and not returned; see `Spu::new`.
    let _ = upload_adpcm_unguarded(dma, SILENCE_BLOCK, &SILENCE_BLOCK_BYTES[..]);
}

/// One ADPCM block of silence that loops on itself, for every one-shot's
/// repeat address to point at. See [`SILENCE_BLOCK_BYTES`].
///
/// SPU RAM below 0x1000 belongs to the hardware's own decode buffers, so
/// 0x1000 is the first address a program may use, and everything in this
/// workspace already starts its sample bank at 0x1010. That leaves exactly one
/// block spare, which is all this needs.
pub const SILENCE_BLOCK: SpuAddr = SpuAddr::new(0x1000);

/// Shift/filter 0, flags END|REPEAT, and fourteen bytes of zero nibbles.
///
/// A voice that lands here decodes silence and jumps straight back to the top
/// of the same block, so it stays here until something keys it off.
///
/// Word-aligned, so its upload goes by DMA: a byte-aligned static would take the
/// manual-write path, which the console fails with the old write order
/// (hardware tests 0xA7 and 0xBD).
static SILENCE_BLOCK_BYTES: WordAligned<16> =
    WordAligned::new([0x00, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);

/// Bytes at a 4-byte-aligned address, the alignment [`Spu::upload_adpcm`] needs to send
/// them by DMA rather than by manual write. A `static` or `const` byte array has an
/// alignment of 1, so a short block kept in one (a parking or silence block) can land
/// on any address; wrap it in this instead and upload `&block[..]`.
#[repr(C, align(4))]
pub struct WordAligned<const N: usize>([u8; N]);

impl<const N: usize> WordAligned<N> {
    /// `bytes` at a word-aligned address.
    #[must_use]
    pub const fn new(bytes: [u8; N]) -> Self {
        Self(bytes)
    }

    /// The bytes, word-aligned. A `const fn`, so a `const` table of samples can name them.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; N] {
        &self.0
    }
}

impl<const N: usize> core::ops::Deref for WordAligned<N> {
    type Target = [u8; N];

    fn deref(&self) -> &[u8; N] {
        &self.0
    }
}

/// Spin budget for one SPU handshake. Generous next to the delay the
/// hardware actually takes, short enough that a wedged SPU hands control
/// back rather than freezing the frame.
const SPU_HANDSHAKE_SPINS: u32 = 100_000;

/// Poll SPUSTAT's "SPU mode" field (low 6 bits) until it matches
/// `want & 0x3F`.
///
/// This is not optional politeness. Per PSX-SPX, SPUCNT bits 0-5 are NOT
/// applied immediately: after writing SPUCNT you must wait until the low
/// bits of SPUSTAT reflect the new mode. Code that writes the transfer
/// mode and starts moving data on the next instruction is talking to an
/// SPU that has not entered that mode yet.
///
/// Bounded, unlike the first version of this: an unbounded spin on a
/// register the hardware may never update is a hung console.
fn wait_spu_status(want: u16) {
    let mask = spustat_bits::MODE_MASK;
    for _ in 0..SPU_HANDSHAKE_SPINS {
        if (read_reg16(SPUSTAT) & mask) == (want & mask) {
            return;
        }
    }
}

/// Wait for SPUSTAT bit 10, the data-transfer busy flag, to clear.
///
/// The DMA channel reporting "done" only means the CPU side finished
/// handing bytes over; the SPU is still draining its own FIFO into sound
/// RAM. Changing the transfer mode before this clears cuts the tail of
/// the upload off.
fn wait_transfer_idle() {
    // Bit 10 clearing once is not enough on silicon. The 2026-08-07 console
    // capture reconstructs a 64-byte DMA upload as having landed only its
    // first 6 bytes, with the boundary MOVING between builds while a
    // manual-FIFO upload of the same shape lands identically every time. A
    // head that arrives, a tail that does not, and a boundary that wanders is
    // a race on the drain rather than a wrong address or a dropped mode: the
    // DMA controller has handed its words over, this flag reads clear, and
    // the SPU is still writing them into sound RAM when the caller puts the
    // transfer mode back to Stop underneath it.
    //
    // So require the flag to stay clear rather than to be clear once
    // ([`transfer_idle_within`]), and then leave a settle behind it. Timing
    // record 0x65 puts 512 halfwords at roughly 32 cycles each, so a whole
    // 32-halfword FIFO drains in about a thousand; the margin below is several
    // times that and costs nothing against an upload measured in kilobytes.
    let _ = transfer_idle_within(SPU_HANDSHAKE_SPINS);
    // Settle. `read_reg16` is a volatile MMIO read, so this cannot be
    // optimised away into nothing.
    for _ in 0..SPU_DRAIN_SETTLE_READS {
        let _ = read_reg16(SPUSTAT);
    }
}

/// Whether SPUSTAT's transfer-busy flag (bit 10) read clear sixteen times in a
/// row within `spins` status reads: the drain test [`wait_transfer_idle`] and
/// each manual-write burst use. `false` when it never did (a stuck flag).
fn transfer_idle_within(spins: u32) -> bool {
    const CONSECUTIVE_CLEAR: u32 = 16;
    let mut clear = 0u32;
    for _ in 0..spins {
        if read_reg16(SPUSTAT) & spustat_bits::TRANSFER_BUSY == 0 {
            clear += 1;
            if clear >= CONSECUTIVE_CLEAR {
                return true;
            }
        } else {
            clear = 0;
        }
    }
    false
}

/// Status reads spent letting the SPU finish writing sound RAM after its
/// transfer-busy flag goes clear. See [`wait_transfer_idle`].
const SPU_DRAIN_SETTLE_READS: u32 = 256;

// ======================================================================
// Typed primitives
// ======================================================================

/// A 16-bit signed SPU voice/main volume.
///
/// Static voice/main volume uses `-0x4000..=0x3FFF` as its linear range.
/// Positive magnitudes are the normal "louder" direction and a negative one
/// inverts the phase. A value outside the range is limited to it when it is
/// written to the register, so it never reaches the sweep-mode bit.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct Volume(pub i16);

impl Volume {
    /// Silence.
    pub const SILENCE: Self = Self(0);
    /// Maximum linear-positive volume (0x3FFF = +1.0).
    pub const MAX: Self = Self(0x3fff);
    /// Half-scale convenience (0x2000 ≈ 0.5).
    pub const HALF: Self = Self(0x2000);

    /// Build from a normalized float-ish 0.0..=1.0 value without
    /// actually using floats (since we're `no_std`, no FPU). `num`
    /// and `den` are integer -- `Volume::linear(3, 4)` is 0.75.
    pub const fn linear(num: u16, den: u16) -> Self {
        if num >= den {
            return Self::MAX; // 1.0 and above saturate (a zero `den` too)
        }
        let v = ((Self::MAX.0 as u32) * (num as u32)) / (den as u32);
        Self(v as i16)
    }

    /// The 16-bit value the SPU volume registers take.
    ///
    /// Bit 15 selects sweep mode and bits 0 to 14 hold a signed 15-bit level
    /// (psx-spx, "SPU Voice Volume"), so a fixed volume clears bit 15 and a
    /// negative level is its 15-bit two's complement. The level is limited to
    /// `-0x4000..=0x3FFF` first; a wider `i16` would otherwise set bit 15
    /// or wrap in the 15-bit field.
    const fn register_bits(self) -> u16 {
        let level = if self.0 < -0x4000 {
            -0x4000
        } else if self.0 > 0x3fff {
            0x3fff
        } else {
            self.0
        };
        (level as u16) & 0x7fff
    }
}

impl Default for Volume {
    fn default() -> Self {
        Self::SILENCE
    }
}

/// CD-DA / XA input volume.
///
/// CD input volumes are plain signed Q15 values on hardware, so full
/// positive gain is `0x7FFF`. Use this instead of [`Volume`], whose
/// `0x3FFF` maximum is for voice/main registers.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct CdVolume(pub i16);

impl CdVolume {
    /// Silence.
    pub const SILENCE: Self = Self(0);
    /// Maximum positive CD input gain.
    pub const MAX: Self = Self(0x7fff);
    /// Half-scale CD input gain.
    pub const HALF: Self = Self(0x4000);

    /// Build from a normalized `0.0..=1.0` ratio without floats.
    pub const fn linear(num: u16, den: u16) -> Self {
        let v = ((Self::MAX.0 as u32) * (num as u32)) / (den as u32);
        Self(v as i16)
    }
}

impl Default for CdVolume {
    fn default() -> Self {
        Self::SILENCE
    }
}

/// Q5.12 pitch / sample-rate multiplier. `0x1000` = play at the
/// sample's recorded rate. Halving = one octave down, doubling =
/// one octave up.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct Pitch(u16);

impl Pitch {
    /// `0x1000` -- play at the sample's native 44100 Hz rate.
    pub const UNITY: Self = Self(0x1000);
    /// `0x0800` -- one octave below recorded rate.
    pub const OCTAVE_DOWN: Self = Self(0x0800);
    /// `0x2000` -- one octave above recorded rate.
    pub const OCTAVE_UP: Self = Self(0x2000);
    /// Hardware cap (14-bit field). Higher values clamp.
    pub const MAX: Self = Self(0x3fff);

    /// Raw constructor. Values above `0x3FFF` clamp on hardware.
    pub const fn raw(v: u16) -> Self {
        Self(v)
    }

    /// The raw register value, as [`Pitch::raw`] took it. Callers scaling a
    /// duration by pitch need the number back: at half unity a sample lasts
    /// twice as long, and a cutoff that ignores that clips the sound.
    pub const fn raw_value(self) -> u16 {
        self.0
    }

    /// Pitch that makes a native-rate sine loop play at `hz_num /
    /// hz_den` where the loop's natural frequency is `base_hz`.
    /// Integer-only so `no_std` users can compute at compile time.
    pub const fn for_frequency(target_hz: u32, base_hz: u32) -> Self {
        let raw = ((0x1000u32) * target_hz) / base_hz;
        if raw > 0x3fff {
            Self(0x3fff)
        } else {
            Self(raw as u16)
        }
    }

    /// Pitch that plays a decoded sample stream at its declared
    /// source rate. `44100` maps to [`Pitch::UNITY`].
    pub const fn for_sample_rate(sample_rate_hz: u32) -> Self {
        if sample_rate_hz == 0 {
            return Self::UNITY;
        }
        let raw = ((0x1000u32) * sample_rate_hz + 22_050) / 44_100;
        if raw > 0x3fff {
            Self(0x3fff)
        } else if raw == 0 {
            Self(1)
        } else {
            Self(raw as u16)
        }
    }

    /// Underlying 14-bit value.
    pub const fn as_u16(self) -> u16 {
        self.0
    }
}

/// An 8-byte-aligned SPU RAM address.
///
/// SPU voice-start / loop / transfer registers all hold `addr / 8`
/// in their 16-bit field. Construction asserts alignment so the
/// division is lossless and caller bugs don't silently round down.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct SpuAddr(u32);

impl SpuAddr {
    /// Build from a byte offset into SPU RAM. Panics if `addr`
    /// isn't a multiple of 8.
    #[allow(clippy::manual_is_multiple_of)]
    pub const fn new(addr: u32) -> Self {
        assert!(addr % 8 == 0, "SpuAddr: addr must be multiple of 8");
        assert!(addr < 512 * 1024, "SpuAddr: past end of 512 KiB SPU RAM",);
        Self(addr)
    }

    /// The byte offset this address represents.
    pub const fn byte_offset(self) -> u32 {
        self.0
    }

    /// The 16-bit field value the SPU registers actually want
    /// (`addr / 8`).
    pub const fn register_value(self) -> u16 {
        (self.0 / 8) as u16
    }
}

/// ADSR envelope descriptor. Builds the pair of 16-bit envelope
/// registers the SPU needs.
///
/// Hardware bit-fields (PSX-SPX § "Voice 0..23 ADSR Register"):
///
/// **ADSR Lower (u16):**
/// ```text
///   bits 0..=3  : sustain level (0..15, sets target after decay)
///   bits 4..=7  : decay shift (0..15)
///   bits 8..=14 : attack shift (0..127)
///   bit  15     : attack mode (0 = linear, 1 = exponential)
/// ```
///
/// **ADSR Upper (u16):**
/// ```text
///   bits 0..=4  : release shift (0..31)
///   bit  5      : release mode (0 = linear, 1 = exponential)
///   bits 6..=12 : sustain shift (0..127)
///   bit  13     : reserved
///   bit  14     : sustain direction (0 = increase, 1 = decrease)
///   bit  15     : sustain mode (0 = linear, 1 = exponential)
/// ```
///
/// You rarely want to set all of these by hand; use
/// [`Adsr::default_tone`] for a generic instrument-like preset or
/// [`Adsr::percussive`] for a snappy one-shot.
#[derive(Copy, Clone, Debug)]
pub struct Adsr {
    /// Pre-packed 16-bit ADSR lower word.
    pub lower: u16,
    /// Pre-packed 16-bit ADSR upper word.
    pub upper: u16,
}

impl Adsr {
    /// Generic sustained-tone envelope: instant attack to full, hold at
    /// max sustain until [`Voice::release`], then an exponential release
    /// (~100ms). The right default for melodies and held notes.
    ///
    /// The original version packed "attack shift 0x7F" into ADSR1's
    /// 5-bit attack-shift field (bits 14-10); the overflow encoded
    /// attack shift 31 + step 3 -- the slowest envelope the hardware
    /// can express, so the voice never rose above the noise floor.
    /// Layout per PSX-SPX: ADSR1 = [15 atk mode][14-10 atk shift]
    /// [9-8 atk step][7-4 decay shift][3-0 sustain level]; ADSR2 =
    /// [15 sus mode][14 sus dir][12-8 sus shift][7-6 sus step]
    /// [5 rel mode][4-0 rel shift].
    pub const fn default_tone() -> Self {
        Self {
            // Linear attack, shift 0, step 0 (instant); no decay;
            // sustain level 0xF (max).
            lower: 0x000f,
            // Sustain holds (linear increase, capped at max);
            // exponential release, shift 7.
            upper: 0x0027,
        }
    }

    /// Percussive one-shot -- blips, UI clicks, hit SFX. Instant attack
    /// to full, then a snappy exponential fade in the sustain phase
    /// (~150ms), so the voice silences itself without a key-off.
    pub const fn percussive() -> Self {
        Self {
            // Instant attack, no decay, sustain level max.
            lower: 0x000f,
            // Sustain: exponential decrease, shift 6 (the self-fade);
            // exponential release, shift 5.
            upper: 0xc625,
        }
    }

    /// Preserve a one-shot sample's own attack and decay until ADPCM END.
    /// Unlike `percussive`, this does not fade during a sample's lead-in.
    /// Release is fast and exponential; configure the repeat address to the
    /// silence block (as `Voice::configure_sample` does) for END handling.
    pub const fn sample_one_shot() -> Self {
        Self {
            lower: 0x000f,
            upper: 0x0025,
        }
    }

    /// Full-level envelope for sampled playback that a caller will end
    /// itself (looped holds, streams). NOT for fire-and-forget one-shots:
    /// on real hardware the ADPCM END+mute terminator does not silence
    /// the voice, it drops it into RELEASE at this envelope's release
    /// rate -- which is the slowest the hardware encodes -- while the
    /// voice loops from the repeat address. A one-shot keyed under this
    /// envelope therefore repeats at full volume indefinitely, and
    /// key-off does not audibly help. Measured by hardware-tests SB1 on
    /// console (2026-08-02): envelope 7FFF at 4.7 s with ENDX long set,
    /// 3.7 s after key-off. The emulator zeroes the envelope at the
    /// terminator instead, so only silicon shows it. Use
    /// [`Adsr::percussive`] for one-shots; SB1 measured it silent within
    /// two frames on the same console.
    pub const fn sample() -> Self {
        Self {
            lower: 0x000f,
            upper: 0x001f,
        }
    }

    /// All-zero ADSR.
    ///
    /// This does NOT hold the voice at key-on volume, despite being the
    /// obvious "no envelope" choice: zero means sustain level 0, so on real
    /// hardware the envelope decays to silence shortly after key-on. Verified
    /// on console, where a held tone faded out after ~3 seconds. Use
    /// [`Adsr::sample`] for a level that holds.
    pub const fn passthrough() -> Self {
        Self { lower: 0, upper: 0 }
    }
}

// ======================================================================
// Voice handle
// ======================================================================

/// A typed voice index in `0..24`. Construct via the `V0`..`V23`
/// constants or [`Voice::new`]. All per-voice operations are
/// methods on this type.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct Voice(u8);

impl Voice {
    /// Voice index 0.
    pub const V0: Self = Self(0);
    /// Voice index 1.
    pub const V1: Self = Self(1);
    /// Voice index 2.
    pub const V2: Self = Self(2);
    /// Voice index 3.
    pub const V3: Self = Self(3);
    /// Voice index 4.
    pub const V4: Self = Self(4);
    /// Voice index 5.
    pub const V5: Self = Self(5);
    /// Voice index 6.
    pub const V6: Self = Self(6);
    /// Voice index 7.
    pub const V7: Self = Self(7);
    // V8..V23 follow the same pattern; keep them collapsed until a
    // game actually needs 9+ voices in flight. `Voice::new(N)` is
    // always available as the escape hatch.

    /// Build a voice by index. Panics (const-asserts) if `n >= 24`.
    pub const fn new(n: u8) -> Self {
        assert!(n < 24, "Voice: index must be < 24");
        Self(n)
    }

    /// The 0-based voice index this handle points at.
    pub const fn index(self) -> u8 {
        self.0
    }

    /// Bitmask this voice occupies in the 24-bit key-on / key-off
    /// register pair. `Voice::V0.mask() == 0b1`.
    pub const fn mask(self) -> u32 {
        1u32 << (self.0 as u32)
    }

    /// Base MMIO address of this voice's 16-byte register block.
    #[inline]
    const fn reg_base(self) -> u32 {
        voice::base(self.0 as u32)
    }

    /// Set per-voice stereo volume. The main-output mix is still
    /// modulated by [`set_main_volume`], but each voice can have
    /// its own level.
    pub fn set_volume(self, left: Volume, right: Volume) {
        write_reg16(self.reg_base() + voice::VOL_LEFT, left.register_bits());
        write_reg16(self.reg_base() + voice::VOL_RIGHT, right.register_bits());
    }

    /// Set the voice's sample-rate pitch (Q5.12). [`Pitch::UNITY`]
    /// = native 44100 Hz.
    pub fn set_pitch(self, pitch: Pitch) {
        write_reg16(self.reg_base() + voice::PITCH, pitch.as_u16());
    }

    /// Point the voice at the ADPCM sample starting at `addr`.
    /// Voice will begin playing from this address at the next key-on.
    pub fn set_start_addr(self, addr: SpuAddr) {
        write_reg16(self.reg_base() + voice::START_ADDR, addr.register_value());
    }

    /// Set the voice's loop (repeat) address: where playback jumps when a
    /// sample block with the loop-end flag finishes. The hardware itself
    /// rewrites this register when a block with the loop-start flag passes,
    /// so set it AFTER key-on to override; chaining two buffers' loop
    /// addresses is how streamed audio ping-pongs without a key-off.
    pub fn set_loop_addr(self, addr: SpuAddr) {
        write_reg16(self.reg_base() + voice::REPEAT_ADDR, addr.register_value());
    }

    /// Install ADSR envelope parameters on this voice.
    pub fn set_adsr(self, adsr: Adsr) {
        write_reg16(self.reg_base() + voice::ADSR_LO, adsr.lower);
        write_reg16(self.reg_base() + voice::ADSR_HI, adsr.upper);
    }

    /// Configure this voice to play a sample already uploaded at `addr`.
    pub fn configure_sample(self, addr: SpuAddr, sample_rate_hz: u32, volume: Volume, adsr: Adsr) {
        self.configure_sample_stereo(addr, sample_rate_hz, volume, volume, adsr);
    }

    /// Configure a single sample with independent gains at each output.
    pub fn configure_sample_stereo(
        self,
        addr: SpuAddr,
        sample_rate_hz: u32,
        left: Volume,
        right: Volume,
        adsr: Adsr,
    ) {
        self.set_volume(left, right);
        self.set_pitch(Pitch::for_sample_rate(sample_rate_hz));
        self.set_start_addr(addr);
        // Where silicon jumps when the sample's last block raises END. The
        // hardware latches this register itself, but only from a block
        // carrying the loop-start flag, and a one-shot has none: every psau in
        // this workspace is 0x00 on the first block and 0x01 on the last. So
        // without this write the register simply keeps whatever a previous
        // sound left in it, and the voice runs off the end of its own data
        // into whichever sample happens to sit at that stale address.
        //
        // The 2026-08-03 SB2 capture read it back on silicon: 0x034C for
        // thirteen of fifteen segments regardless of what was keyed, against a
        // start of 0x0202. The one segment that wrote the register explicitly
        // read back correct, which is what says this write takes.
        //
        // Audibly, it was a blip after the launcher's browse sound (jump at
        // 0x1010 running into pickup_coin at 0x28B0) and after VoXide's
        // footstep. A caller that wants a genuine loop sets its own address
        // after this returns.
        self.set_loop_addr(SILENCE_BLOCK);
        self.set_adsr(adsr);
    }

    /// Trigger the voices whose bits are set in `mask`. The SPU
    /// begins playing each voice from its configured start address,
    /// applying its ADSR attack phase.
    ///
    /// Example: `Voice::start(Voice::V0.mask() | Voice::V3.mask())`.
    ///
    /// A call right after another waits, if it must, until the SPU has taken the one before (see
    /// [`KEY_SPACING`]), so no voice of either call is lost.
    #[doc(alias = "KON")]
    #[doc(alias = "SpuSetKey")]
    pub fn start(mask: u32) {
        keys::write(keys::ON, mask);
    }

    /// Which voices have decoded a block carrying the END flag since ENDX was
    /// last cleared, one sticky bit each.
    ///
    /// This is the only direct evidence that a one-shot reached its own
    /// terminator. Everything else about termination has to be inferred: the
    /// repeat address says where the hardware *would* jump, not whether it
    /// did, and the 2026-08-03 SB2 capture read that register back as correct
    /// while voices were audibly running into the next sample anyway.
    #[doc(alias = "ENDX")]
    pub fn ended_voices() -> u32 {
        read_reg16(voice_mask::ENDX_LO) as u32 | ((read_reg16(voice_mask::ENDX_HI) as u32) << 16)
    }

    /// Clear the sticky END flags for the voices in `mask`, so the next
    /// [`Voice::ended_voices`] reports only what happened after this call.
    pub fn clear_ended(mask: u32) {
        write_reg16(voice_mask::ENDX_LO, mask as u16);
        write_reg16(voice_mask::ENDX_HI, (mask >> 16) as u16);
    }

    /// Stop the voices whose bits are set in `mask` -- fires the
    /// release phase of the ADSR.
    ///
    /// Spaced like [`Voice::start`], from the last release and from the last start: a release the
    /// SPU takes together with the start of the same voice is lost (the voice keeps sounding).
    #[doc(alias = "KOFF")]
    #[doc(alias = "SpuSetKey")]
    pub fn release(mask: u32) {
        keys::write(keys::OFF, mask);
    }

    /// Release the voices in `mask` and wait until every one of their envelopes reads 0, at most
    /// about `limit` CPU cycles (root counter 2 in its system-clock mode; 10,000,000 is about 0.3 s).
    ///
    /// `true` when they fell silent by themselves. At the limit the envelopes are written to 0
    /// (which holds during a release, measured on a console 2027-01-01), the release is sent once
    /// more and the answer is `false`: the voices are silent either way, so sound RAM under them may
    /// be overwritten. The release is sent again now and then while waiting, in case one was not
    /// taken. A voice's release rate decides how long this takes; set a fast one first to be quick.
    pub fn release_until_silent(mask: u32, limit: u32) -> bool {
        let mask = mask & 0x00ff_ffff;
        Self::release(mask);
        let quiet = || {
            (0..24u32)
                .filter(|n| mask & (1 << n) != 0)
                .all(|n| read_reg16(voice::base(n) + voice::ADSR_LEVEL) == 0)
        };
        let mut last = clock();
        let mut waited = 0u32;
        let mut since_release = 0u32;
        let mut spins = 0u32;
        while !quiet() {
            let now = clock();
            let step = u32::from(now.wrapping_sub(last));
            last = now;
            waited = waited.saturating_add(step);
            since_release = since_release.saturating_add(step);
            spins += 1;
            // A counter that stands still must not hold the wait for ever: a spin is at least
            // MIN_SPIN cycles.
            if waited >= limit || spins >= limit / keys::MIN_SPIN {
                for n in (0..24u32).filter(|n| mask & (1 << n) != 0) {
                    write_reg16(voice::base(n) + voice::ADSR_LEVEL, 0);
                }
                Self::release(mask);
                return false;
            }
            if since_release >= 4 * KEY_SPACING as u32 {
                since_release = 0;
                Self::release(mask);
            }
        }
        true
    }

    /// Route the voices whose bits are set in `mask` to the noise generator
    /// instead of their ADPCM data (the classic PSX percussion/wind source);
    /// voices outside `mask` play normally. [`init`] clears the mask. Pitch
    /// comes from the shared noise clock, [`set_noise_clock`], not the
    /// voice's pitch register.
    pub fn set_noise_mask(mask: u32) {
        write_reg16(voice_mask::NOISE_LO, mask as u16);
        write_reg16(voice_mask::NOISE_HI, (mask >> 16) as u16);
    }
}

// ======================================================================
// Global controls
// ======================================================================

/// Set the sound RAM address that raises the SPU IRQ when accessed.
/// Address units are encoded by [`SpuAddr`]; this does not enable the IRQ.
pub fn set_irq_address(address: SpuAddr) {
    write_reg16(IRQ_ADDR, address.register_value());
}

/// Enable or disable the SPU's address IRQ without changing other controls.
/// Acknowledging the CPU interrupt controller remains the caller's
/// responsibility, so ISR and polled users can differ.
///
/// Disabling and enabling again at once is **not** an acknowledge on a console:
/// use [`acknowledge_irq`]. Hardware test 3.2 found SPUSTAT's flag still set
/// right after the enable bit was cleared (record `0xA2E`), and a ring test
/// that acknowledged with `enable_irq(false); enable_irq(true)` saw all 61 of
/// its interrupts at once (`0x1AE0`, `0x1AE1`), where the emulator spaced them
/// 2,535 lines apart.
pub fn enable_irq(enabled: bool) {
    let control = read_reg16(SPUCNT);
    write_reg16(
        SPUCNT,
        if enabled {
            control | spucnt_bits::IRQ_ENABLE
        } else {
            control & !spucnt_bits::IRQ_ENABLE
        },
    );
}

/// Whether the SPU's address IRQ latch is set.
pub fn is_irq_pending() -> bool {
    read_reg16(SPUSTAT) & spustat_bits::IRQ_FLAG != 0
}

/// SPUSTAT reads [`acknowledge_irq`] and [`try_rearm_irq`] give the flag to
/// drop. Short, because a handler calls them: a flag that has not dropped by
/// then is left for the next try with the IRQ off, never waited for.
pub const IRQ_ACK_READS: u32 = 256;

/// Acknowledge the SPU's address IRQ and arm it again for `next`, in an order
/// that works on a console:
///
/// 1. clear the enable bit (the acknowledge);
/// 2. move the IRQ address to `next`, away from the block the voice that hit it
///    may still be reading, which would raise it again at once;
/// 3. read SPUSTAT until the flag reads clear, at most [`IRQ_ACK_READS`] times;
/// 4. only then set the enable bit again.
///
/// `true` when it is armed for `next`. `false` when the flag still read set:
/// the IRQ is left **off**, so it cannot fire over and over, and
/// [`try_rearm_irq`] arms it later (next frame, say) once the flag has
/// dropped. Acknowledge the CPU's `I_STAT` bit 9 after this returns, so an
/// edge raised before the address moved is not left pending.
///
/// `next` must be another address than the block being played. Hardware test 3.3 took 25
/// interrupts at once when it gave the same address again each time, and one per 1,263 to 1,268
/// lines, as the ring should, when it moved between the ring's start and its middle.
///
/// Why: hardware test 3.2 (records `0xA2E`, `0x1AE0`, `0x1AE1`). After the
/// enable bit was cleared SPUSTAT's flag still read set, and a handler that
/// disabled and enabled back to back with the voice still on the address took
/// 61 interrupts at once on the console, one per 2,535 lines in the emulator.
/// Whether the flag only drops late or the voice raises it again is not known
/// yet; this order covers both. In test 3.3 the flag always dropped in time and
/// [`try_rearm_irq`] was never needed.
#[must_use = "`false` means the IRQ was left off; call `try_rearm_irq` later"]
pub fn acknowledge_irq(next: SpuAddr) -> bool {
    let control = read_reg16(SPUCNT) & !spucnt_bits::IRQ_ENABLE;
    write_reg16(SPUCNT, control);
    write_reg16(IRQ_ADDR, next.register_value());
    try_rearm_irq()
}

/// Arm the SPU's address IRQ (at the address already set) if its flag reads
/// clear within [`IRQ_ACK_READS`] SPUSTAT reads; `false` leaves it off. For a
/// [`acknowledge_irq`] that returned `false`.
#[must_use = "`false` means the IRQ is still off"]
pub fn try_rearm_irq() -> bool {
    for _ in 0..IRQ_ACK_READS {
        if read_reg16(SPUSTAT) & spustat_bits::IRQ_FLAG == 0 {
            // Read again, not kept from before: a voice or the CD input may
            // have been switched meanwhile.
            let control = read_reg16(SPUCNT);
            write_reg16(SPUCNT, control | spucnt_bits::IRQ_ENABLE);
            return true;
        }
    }
    false
}

// ======================================================================

/// Set the main L/R output volume that every voice mixes through.
pub fn set_main_volume(left: Volume, right: Volume) {
    write_reg16(MAIN_VOL_LEFT, left.register_bits());
    write_reg16(MAIN_VOL_RIGHT, right.register_bits());
}

/// Set the SPU CD input volume.
///
/// CD-DA and XA samples first leave the CD-ROM controller, then enter
/// the SPU's CD input where these gains are applied before main mix.
pub fn set_cd_volume(left: CdVolume, right: CdVolume) {
    write_reg16(CD_VOL_LEFT, left.0 as u16);
    write_reg16(CD_VOL_RIGHT, right.0 as u16);
}

/// Set the shared noise-generator clock, SPUCNT bits 8..=13: `shift`
/// (0..=15) halves the frequency per step, 0 = highest pitch; `step`
/// (0..=3) selects the +4..+7 fine increment. Applies to every voice
/// routed to noise via [`Voice::set_noise_mask`].
pub fn set_noise_clock(shift: u8, step: u8) {
    let field = (((shift as u16) & 0xf) << 10) | (((step as u16) & 0x3) << 8);
    let control = read_reg16(SPUCNT) & !spucnt_bits::NOISE_CLOCK_MASK;
    write_reg16(SPUCNT, control | field);
}

/// Enable or disable routing CD-DA/XA input into the SPU mixer.
pub fn enable_cd_audio(enabled: bool) {
    let mut control = read_reg16(SPUCNT);
    if enabled {
        control |= spucnt_bits::CD_AUDIO_ENABLE;
    } else {
        control &= !spucnt_bits::CD_AUDIO_ENABLE;
    }
    write_reg16(SPUCNT, control);
}

// ======================================================================
// Reverb
// ======================================================================

/// One reverb configuration: the 32 coefficient registers and the size of the
/// work area they address.
///
/// `registers` follow the hardware order, written to `REVERB_COEFFICIENTS + 2 * i` (psx-hw):
/// dAPF1, dAPF2, vIIR, vCOMB1..4, vWALL, vAPF1, vAPF2, mLSAME, mRSAME,
/// mLCOMB1, mRCOMB1, mLCOMB2, mRCOMB2, dLSAME, dRSAME, mLDIFF, mRDIFF,
/// mLCOMB3, mRCOMB3, mLCOMB4, mRCOMB4, dLDIFF, dRDIFF, mLAPF1, mRAPF1,
/// mLAPF2, mRAPF2, vLIN, vRIN. The `m*` and `d*` values are offsets into the
/// work area in 8-byte units, so a preset is only valid with a
/// [`ReverbArea`] of at least `work_bytes`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReverbPreset {
    /// The coefficient registers, in register order.
    pub registers: [u16; 32],
    /// Bytes of sound RAM the preset's offsets reach, from the area base.
    pub work_bytes: u32,
}

impl ReverbPreset {
    /// A preset from its registers and work-area size.
    #[must_use]
    pub const fn new(registers: [u16; 32], work_bytes: u32) -> Self {
        Self {
            registers,
            work_bytes,
        }
    }

    /// The standard Hall preset (PSX-SPX's reverb examples).
    pub const HALL: Self = Self::new(
        [
            0x01a5, 0x0139, 0x6000, 0x5000, 0x4c00, 0xb800, 0xbc00, 0xc000, 0x6000, 0x5c00, 0x15ba,
            0x11bb, 0x14c2, 0x10bd, 0x11bc, 0x0dc1, 0x11c0, 0x0dc3, 0x0dc0, 0x09c1, 0x0bc4, 0x07c1,
            0x0a00, 0x06cd, 0x09c2, 0x05c1, 0x05c0, 0x041a, 0x0274, 0x013a, 0x8000, 0x8000,
        ],
        0xade0,
    );
}

/// Where the reverb work area sits in sound RAM: from `base` up to
/// `base + bytes`. Everything in the range belongs to the reverb engine while
/// it runs, so nothing else may be uploaded there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReverbArea {
    base: u32,
    bytes: u32,
}

/// Size of sound RAM in bytes.
const SPU_RAM_BYTES: u32 = 0x8_0000;

impl ReverbArea {
    /// An area of `bytes` starting at the byte address `base`.
    ///
    /// # Panics
    /// If `base` or `bytes` is not a multiple of 8, or the area does not fit
    /// in sound RAM.
    #[must_use]
    pub const fn new(base: u32, bytes: u32) -> Self {
        assert!(
            base.is_multiple_of(8) && bytes.is_multiple_of(8),
            "reverb area must be 8-byte aligned"
        );
        assert!(
            base <= SPU_RAM_BYTES && bytes <= SPU_RAM_BYTES - base,
            "reverb area must fit in sound RAM"
        );
        Self { base, bytes }
    }

    /// The last `bytes` of sound RAM.
    ///
    /// # Panics
    /// As [`ReverbArea::new`].
    #[must_use]
    pub const fn top_of_ram(bytes: u32) -> Self {
        assert!(bytes <= SPU_RAM_BYTES, "reverb area must fit in sound RAM");
        Self::new(SPU_RAM_BYTES - bytes, bytes)
    }

    /// First byte address of the area.
    #[must_use]
    pub const fn base(self) -> u32 {
        self.base
    }

    /// Byte address just past the area.
    #[must_use]
    pub const fn end(self) -> u32 {
        self.base + self.bytes
    }
}

/// Which sources feed the reverb.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReverbInput {
    /// One bit per voice (bits 0..=23) sent through the reverb.
    pub voices: u32,
    /// Also send the CD audio input through the reverb.
    pub cd_audio: bool,
}

impl ReverbInput {
    /// The voices in `voices` (bits 0..=23) and, if `cd_audio`, the CD audio input.
    #[must_use]
    pub const fn new(voices: u32, cd_audio: bool) -> Self {
        Self { voices, cd_audio }
    }

    /// Every voice, no CD audio.
    pub const ALL_VOICES: Self = Self {
        voices: 0x00ff_ffff,
        cd_audio: false,
    };
    /// Every voice and the CD audio input.
    pub const ALL_VOICES_AND_CD: Self = Self {
        voices: 0x00ff_ffff,
        cd_audio: true,
    };
}

/// SPUCNT bits [`stop_reverb`] clears and [`Spu::start_reverb`] sets.
const REVERB_CONTROL_BITS: u16 = spucnt_bits::REVERB_MASTER | spucnt_bits::CD_AUDIO_REVERB;

/// Words sent per piece when clearing a work area: 128 bytes, two of the 16-word blocks the FIFO takes.
/// On the emulator (three presets, two areas) this clears in 171 and 251 HBlanks; a 16-word piece takes
/// 177 and 258, because each piece pays the channel's start and wait, and costs only 64 bytes less stack.
const REVERB_CLEAR_WORDS: usize = 32;

impl Spu {
    /// Start the reverb: stop it, zero the work area, load the preset, route
    /// the input, turn the master bit on, wait for the SPU to apply it, then
    /// set the wet `depth`.
    ///
    /// `depth` is written as is to both reverb output volume registers: a
    /// signed 16-bit level, `0x3FFF` the loudest in range, negative values
    /// invert phase. Change it later with [`set_reverb_depth`].
    ///
    /// The work area is cleared by DMA in 128-byte pieces sent from a block of
    /// zeros on the caller's stack (128 bytes for the length of the call, none
    /// in the image), so this is a load-time call, not a per-frame one.
    ///
    /// # Errors
    /// [`TransferTimeout`] when the work area's clear did not finish: the
    /// reverb is left stopped (as [`stop_reverb`] leaves it), since running it
    /// over a work area of leftover samples would be heard.
    ///
    /// # Panics
    /// If `area` is smaller than `preset.work_bytes`.
    #[doc(alias = "SpuSetReverb")]
    #[inline(always)]
    pub fn start_reverb(
        &mut self,
        area: ReverbArea,
        preset: &ReverbPreset,
        input: ReverbInput,
        depth: i16,
    ) -> Result<(), TransferTimeout> {
        assert!(
            area.bytes >= preset.work_bytes,
            "start_reverb: area smaller than the preset's work area"
        );
        stop_reverb();
        clear_reverb_area(&mut self.0, area)?;
        write_reg16(REVERB_WORK_BASE, (area.base / 8) as u16);
        // A loop, kept a loop: the opaque count stops the compiler unrolling 32 stores.
        let mut register = REVERB_COEFFICIENTS;
        for &value in preset.registers.iter().take(core::hint::black_box(32)) {
            write_reg16(register, value);
            register += 2;
        }
        write_reg16(voice_mask::REVERB_ENABLE_LO, input.voices as u16);
        write_reg16(
            voice_mask::REVERB_ENABLE_HI,
            ((input.voices >> 16) & 0xff) as u16,
        );
        let bits = if input.cd_audio {
            REVERB_CONTROL_BITS
        } else {
            spucnt_bits::REVERB_MASTER
        };
        let control = read_reg16(SPUCNT) | bits;
        write_reg16(SPUCNT, control);
        wait_spu_status(control);
        set_reverb_depth(depth);
        Ok(())
    }
}

/// Stop the reverb: output volumes to zero, no voice routed in, SPUCNT's
/// reverb master and CD-reverb bits cleared. The work area keeps its base, so
/// a bank may only be uploaded over it after the next
/// [`Spu::start_reverb`] has moved or parked it.
pub fn stop_reverb() {
    set_reverb_depth(0);
    write_reg16(voice_mask::REVERB_ENABLE_LO, 0);
    write_reg16(voice_mask::REVERB_ENABLE_HI, 0);
    let control = read_reg16(SPUCNT);
    write_reg16(SPUCNT, control & !REVERB_CONTROL_BITS);
}

/// Set both reverb output volumes (the wet depth).
///
/// `depth` is a signed 16-bit register value written as is: `0x3FFF` is the
/// loudest in range, 0 silences the output, negative values invert phase.
/// There is no clamping, so a caller stepping the value must keep it in range
/// itself.
pub fn set_reverb_depth(depth: i16) {
    write_reg16(REVERB_VOL_LEFT, depth as u16);
    write_reg16(REVERB_VOL_RIGHT, depth as u16);
}

// Zero `area` in one DMA session. The zeros are a block on the stack, not a
// static: it lives only for the call, so the reverb costs a game no RAM of its own.
fn clear_reverb_area(dma: &mut SpuDma, area: ReverbArea) -> Result<(), TransferTimeout> {
    let zeros = [0u32; REVERB_CLEAR_WORDS];
    dma_write(
        dma,
        SpuAddr::new(area.base),
        core::hint::black_box(&zeros),
        area.bytes / 4,
    )
}

// ======================================================================
// ADPCM upload (PIO path)
// ======================================================================

// The upload behind `Spu::upload_adpcm`, guarded against the silence block.
// The DMA path is `dma_write`, the manual-write path `upload_adpcm_pio`.
fn upload_adpcm_with(dma: &mut SpuDma, dest: SpuAddr, bytes: &[u8]) -> Result<(), TransferTimeout> {
    assert!(
        bytes.len().is_multiple_of(2),
        "upload_adpcm: byte slice must be a multiple of 2",
    );
    assert_above_silence_block(dest);
    upload_adpcm_unguarded(dma, dest, bytes)
}

fn assert_above_silence_block(dest: SpuAddr) {
    // The silent block every one-shot's repeat address points at lives at
    // 0x1000, so a bank laid over it takes away the only thing stopping a
    // finished voice wandering into other samples -- and does it silently,
    // since the symptom is a stray blip rather than a crash. Celeste's PICO-8
    // waveform bank starts at exactly 0x1000, which is how this was found.
    // Banks start at 0x1010.
    assert!(
        dest.byte_offset() >= SILENCE_BLOCK.byte_offset() + SILENCE_BLOCK_BYTES.len() as u32,
        "upload_adpcm: destination overlaps the SPU silence block at 0x1000",
    );
}

// The upload without the silence-block guard, for `Spu::new` writing
// that block. `bytes` is a whole number of halfwords.
fn upload_adpcm_unguarded(
    dma: &mut SpuDma,
    dest: SpuAddr,
    bytes: &[u8],
) -> Result<(), TransferTimeout> {
    // Prefer DMA (channel 4): fast, and the only reliable path for uploads
    // larger than the 32-halfword transfer FIFO. Falls back to PIO when the
    // source is not word-aligned / a whole number of 32-bit words.
    let src = bytes.as_ptr() as u32;
    // An empty slice would program a zero block count, which silicon reads
    // as 65,536 blocks: megabytes past the slice. PIO moves nothing instead.
    if bytes.is_empty() || !src.is_multiple_of(4) || !bytes.len().is_multiple_of(4) {
        return upload_adpcm_pio(dest, bytes);
    }
    let words = (bytes.len() / 4) as u32;
    // SAFETY: `bytes` is word-aligned and a whole number of words (checked
    // above), so it is exactly `words` initialised `u32`s.
    let source =
        unsafe { core::slice::from_raw_parts(bytes.as_ptr().cast::<u32>(), words as usize) };
    dma_write(dma, dest, source, words)
}

/// Largest power of two dividing the transfer, capped at the 16-word
/// FIFO, and the corresponding block count. Only the low four bits
/// matter. Shifting avoids a variable division on the R3000.
fn dma_blocks(words: u32) -> (u32, u32) {
    const SHIFT: [u8; 16] = [4, 0, 1, 0, 2, 0, 1, 0, 3, 0, 1, 0, 2, 0, 1, 0];
    let shift = SHIFT[(words & 15) as usize];
    (1 << shift, words >> shift)
}

// A DMA transfer session is the three steps below: `begin_dma_write`, any
// number of `send_dma_words` (the SPU's transfer address advances by itself
// from one to the next), `end_dma_write`. `dma_write` is the one place that
// runs them, for whole uploads and the reverb clear alike, so the code exists
// once in the image.

/// Bytes the DMA path sends per channel start, each waited out on its own.
///
/// Hardware test 3.2 measured both paths on a console with WipEout's bank: the
/// old single transfer behind a fixed wait landed 347 of 460 KB (row 0x9B2),
/// this one all 459 of 459 (0x9B4).
///
/// One transfer per upload used to be one wait for the whole upload, and that
/// wait's fixed budget ran out on a console at about 338 KB: WipEout's 470 KB
/// bank lost its tail (the countdown and most weapon-name voices) on silicon
/// while every emulator, moving SPU words at twice the console's rate, landed
/// it whole. A 4 KiB piece takes about 67,600 clocks on a console; its budget
/// ([`psx_io::dma::spu_wait_spins`]) is sixteen times that. Each extra piece costs
/// one channel start, a few dozen clocks.
pub const UPLOAD_PIECE_BYTES: u32 = 4096;

/// [`UPLOAD_PIECE_BYTES`] in words.
const UPLOAD_PIECE_WORDS: u32 = UPLOAD_PIECE_BYTES / 4;

/// Write `total_words` words to sound RAM at `dest` in one session, sending
/// `source` over and over (once, for an upload; many times, for a fill) in
/// pieces of at most [`UPLOAD_PIECE_WORDS`], each waited out before the next.
/// `total_words` must be a multiple of 2 and `source` must not be empty.
///
/// Stops at the first piece that outlives its budget, still closes the session,
/// reports the timeout once and returns it.
#[inline(never)]
fn dma_write(
    dma: &mut SpuDma,
    dest: SpuAddr,
    source: &[u32],
    total_words: u32,
) -> Result<(), TransferTimeout> {
    let spucnt = begin_dma_write(dest);
    enable_dma_channel();
    // A piece starts at `at` in `source` and runs to the end of `source`, the
    // piece limit or the end of the transfer, whichever is first.
    let len = source.len() as u32;
    let mut sent = 0u32;
    let mut at = 0u32;
    let mut words = 0;
    let (mut block, mut count) = (0, 0);
    let mut result = Ok(());
    while sent < total_words {
        let now = (total_words - sent).min(UPLOAD_PIECE_WORDS).min(len - at);
        // A bank or a reverb clear can repeat a piece size hundreds of times.
        if now != words {
            words = now;
            (block, count) = dma_blocks(words);
        }
        if !send_dma_words(
            dma,
            &source[at as usize..(at + words) as usize],
            block,
            count,
        ) {
            result = Err(TransferTimeout {
                landed_bytes: sent * 4,
            });
            break;
        }
        sent += words;
        at += words;
        if at == len {
            at = 0;
        }
    }
    end_dma_write(spucnt);
    if let Err(timeout) = result {
        note_timeout(dest, timeout);
    }
    result
}

/// The first transfer of the run that timed out, as two words: the destination's byte offset
/// with bit 31 set, then the bytes that landed. Both zero until one times out; never cleared.
///
/// A plain RAM word (no debug-port store), so it is safe on a console: the console-diag overlay
/// and a gate's RAM checks read it by its map symbol, and [`first_upload_fault`] reads it in code.
/// It is what makes a dropped upload `Result` harmless to diagnose: the failure is on record
/// even where the caller ignored it.
static mut UPLOAD_FAULT: [u32; 2] = [0; 2];

/// Bit 31 of [`UPLOAD_FAULT`]'s first word: a fault is recorded.
const UPLOAD_FAULT_SET: u32 = 1 << 31;

/// The first SPU transfer of this run that timed out, from [`first_upload_fault`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct UploadFault {
    /// Where the transfer was going.
    pub dest: SpuAddr,
    /// Bytes known to be in SPU RAM from `dest` up, as in [`TransferTimeout::landed_bytes`].
    pub landed_bytes: u32,
}

/// The first SPU upload or reverb clear of this run that timed out, or `None` while every
/// transfer has finished. Recorded by the SDK whether or not the caller handled the `Result`,
/// and kept for the run (a later timeout does not replace it).
///
/// The SDK's policy for a failed upload: the sample is never played (`psx_sfx::Bank` and
/// `psx_engine::sfx::upload_sample*` hand back no playable sample for it), the failure is on
/// record here, and a game neither retries nor handles it beyond not playing the sound.
#[must_use]
pub fn first_upload_fault() -> Option<UploadFault> {
    // SAFETY: the SPU driver runs on the main thread only; a two-word read of a static no
    // interrupt handler writes.
    let [dest, landed] = unsafe { core::ptr::addr_of!(UPLOAD_FAULT).read_volatile() };
    decode_upload_fault(dest, landed)
}

const fn decode_upload_fault(dest: u32, landed_bytes: u32) -> Option<UploadFault> {
    if dest & UPLOAD_FAULT_SET == 0 {
        return None;
    }
    Some(UploadFault {
        dest: SpuAddr::new(dest & !UPLOAD_FAULT_SET),
        landed_bytes,
    })
}

/// The two words to store for a timeout, or `None` when one is already recorded.
const fn latch_upload_fault(
    recorded: u32,
    dest: SpuAddr,
    timeout: TransferTimeout,
) -> Option<[u32; 2]> {
    if recorded & UPLOAD_FAULT_SET != 0 {
        return None;
    }
    Some([dest.byte_offset() | UPLOAD_FAULT_SET, timeout.landed_bytes])
}

/// Record a timed-out transfer in [`UPLOAD_FAULT`] (the first one only), then report it on the
/// debug console where a `host-tty` build has one.
fn note_timeout(dest: SpuAddr, timeout: TransferTimeout) {
    // SAFETY: the SPU driver runs on the main thread only, and only this function writes the
    // static.
    unsafe {
        let fault = core::ptr::addr_of_mut!(UPLOAD_FAULT);
        if let Some(words) = latch_upload_fault((*fault)[0], dest, timeout) {
            fault.write_volatile(words);
        }
    }
    report_timeout(dest, timeout);
}

/// Say once, on the debug console, that an SPU transfer timed out. Compiled to
/// nothing unless the program turned on `psx-rt`'s `host-tty` (a console build
/// never does: a store to the debug port bus-errors on silicon). A
/// `console-diag` build has already counted it on the stop-panel through
/// `psx_io::dma::wait_done`.
#[cfg(target_arch = "mips")]
fn report_timeout(dest: SpuAddr, timeout: TransferTimeout) {
    if !psx_rt::tty::ENABLED {
        return;
    }
    static mut REPORTED: bool = false;
    // SAFETY: the SPU driver runs on the main thread only, and this flag is
    // only ever read and written here.
    unsafe {
        if REPORTED {
            return;
        }
        REPORTED = true;
    }
    psx_rt::tty::print("psx-spu: SPU transfer timed out at 0x");
    psx_rt::tty::print_hex_u32(dest.byte_offset());
    psx_rt::tty::print(" after 0x");
    psx_rt::tty::print_hex_u32(timeout.landed_bytes);
    psx_rt::tty::println(" bytes");
}

/// Off the console there is no debug port.
#[cfg(not(target_arch = "mips"))]
fn report_timeout(_dest: SpuAddr, _timeout: TransferTimeout) {}

/// Start a DMA write session at `dest`. Returns the SPUCNT value (transfer
/// mode Stop) that [`end_dma_write`] restores.
fn begin_dma_write(dest: SpuAddr) -> u16 {
    // Stop any in-flight transfer, and WAIT for the SPU to really be
    // stopped before touching anything else. Going through Stop is what
    // makes the wait below meaningful: SPUSTAT only tells us the mode
    // changed if it actually changed.
    let spucnt = read_reg16(SPUCNT) & !spucnt_bits::TRANSFER_MODE_MASK;
    write_reg16(SPUCNT, spucnt);
    wait_spu_status(spucnt);
    write_reg16(TRANSFER_CTRL, TRANSFER_CTRL_NORMAL);
    write_reg16(TRANSFER_ADDR, dest.register_value());
    // SPUCNT transfer mode = DMA Write (bits 5..4 = 10), then wait for
    // the SPU to enter it. Without this the DMA can deliver the whole
    // payload to an SPU still in Stop mode -- and the smaller the
    // payload, the more of it is lost, which is exactly the size
    // dependence the console showed: kilobyte banks mostly arrived while
    // a 32-byte table arrived not at all.
    write_reg16(SPUCNT, spucnt | spucnt_bits::TRANSFER_DMA_WRITE);
    wait_spu_status(spucnt | spucnt_bits::TRANSFER_DMA_WRITE);
    spucnt
}

/// The SPU's DMA channel on, once for the session, not for every piece.
#[cfg(not(test))]
fn enable_dma_channel() {
    psx_io::dma::enable_channel(psx_io::dma::Channel::Spu);
}

#[cfg(test)]
fn enable_dma_channel() {}

/// Send `source` to the open session: channel 4, main RAM -> SPU, block-sync,
/// forward, start; blocks until the channel is done. `block_size` (words) must
/// divide `source.len()` and be at most 16. `false` when the wait ran out and
/// the channel was aborted.
#[cfg(not(test))]
fn send_dma_words(dma: &mut SpuDma, source: &[u32], block_size: u32, blocks: u32) -> bool {
    dma.write_counted(source, block_size as u16, blocks as u16)
}

#[cfg(test)]
fn send_dma_words(_dma: &mut SpuDma, source: &[u32], block_size: u32, _blocks: u32) -> bool {
    mock::dma(source.len() as u32, block_size)
}

/// Start the open session's channel on `block * count` words at `source` and
/// return at once.
///
/// # Safety
/// As [`psx_io::dma::start`]: the words stay readable until the channel is
/// done, and it is idle now.
#[cfg(not(test))]
unsafe fn start_dma_words(source: *const u32, block: u32, count: u32) {
    use psx_hw::dma as reg;
    // SAFETY: passed on to the caller. The control word is `SpuDma::write_counted`'s.
    unsafe {
        psx_io::dma::start(
            psx_io::dma::Channel::Spu,
            psx_io::dma::Transfer {
                address: source as u32,
                size: psx_io::dma::size_blocks(block as u16, count as u16),
                control: reg::CHCR_TO_DEVICE | reg::CHCR_SYNC_BLOCK | reg::CHCR_START,
            },
        );
    }
}

#[cfg(test)]
unsafe fn start_dma_words(_source: *const u32, block: u32, count: u32) {
    mock::start(block * count, block);
}

/// Whether the SPU's channel is still moving words.
#[cfg(not(test))]
fn dma_busy() -> bool {
    psx_io::dma::is_busy(psx_io::dma::Channel::Spu)
}

#[cfg(test)]
fn dma_busy() -> bool {
    mock::dma_busy()
}

/// Wait for a transfer of `words` words that [`start_dma_words`] began.
/// `false` when the wait ran out and the channel was aborted.
#[cfg(not(test))]
fn finish_dma(words: u32) -> bool {
    psx_io::dma::wait_or_abort(
        psx_io::dma::Channel::Spu,
        psx_io::dma::spu_wait_spins(words),
    )
}

#[cfg(test)]
fn finish_dma(_words: u32) -> bool {
    mock::finish()
}

/// CPU cycles two writes to the same key register (KEY ON or KEY OFF) must be apart.
///
/// The SPU takes each key register once every 1,536 cycles or so, and a later write replaces an
/// earlier one it has not taken yet: measured on a console (2027-01-01), the first of two writes
/// was lost every time at 190 cycles apart, about half the time at 890 and never at 1,690, and two
/// starts 300 cycles apart started the first voice 5 times in 16. Emulators OR the writes together,
/// so only a console shows it. [`Voice::start`] and [`Voice::release`] wait out the rest of this
/// from the last write, reading root counter 2. That assumes the counter runs free: the system
/// clock after the entry state, or the clock divided by 8 (VoXide's frame timer, `psx-fmv` while a
/// movie plays), which only makes the wait longer. A counter reset at a target would cut the wait
/// short; no game or SDK crate runs counter 2 that way (checked 2027-01-01: Half-Life, WipEout,
/// Ocarina, Hollow Knight, Quake, VoXide). A release after a start of the same voice must wait too,
/// or the SPU keeps the voice sounding; a start right after a release needs no wait.
pub const KEY_SPACING: u16 = 1792;

/// Root counter 2, the clock the key spacing and [`Voice::release_until_silent`] tell time by.
#[cfg(not(test))]
#[inline(always)]
fn clock() -> u16 {
    psx_io::timers::counter(psx_io::timers::Timer::Timer2)
}

#[cfg(test)]
fn clock() -> u16 {
    mock::clock()
}

/// The last write to each key register, for the spacing.
mod keys {
    use super::{clock, voice_mask, write_reg16, KEY_SPACING};

    /// KEY ON.
    pub(crate) const ON: usize = 0;
    /// KEY OFF.
    pub(crate) const OFF: usize = 1;
    /// The fewest cycles one spin of a wait takes (a counter read and a compare), so a counter that
    /// stands still ends a wait after at most `KEY_SPACING / MIN_SPIN` spins.
    pub(crate) const MIN_SPIN: u32 = 8;

    #[cfg(not(test))]
    static mut LAST: [Option<u16>; 2] = [None; 2];

    #[cfg(test)]
    std::thread_local! {
        static LAST: core::cell::Cell<[Option<u16>; 2]> = const { core::cell::Cell::new([None; 2]) };
    }

    #[cfg(not(test))]
    fn last() -> [Option<u16>; 2] {
        // SAFETY: a copy; `write` changes it only with interrupts masked.
        unsafe { LAST }
    }
    #[cfg(not(test))]
    fn set_last(v: [Option<u16>; 2]) {
        // SAFETY: as `last`.
        unsafe { LAST = v }
    }
    #[cfg(test)]
    fn last() -> [Option<u16>; 2] {
        LAST.with(|l| l.get())
    }
    #[cfg(test)]
    fn set_last(v: [Option<u16>; 2]) {
        LAST.with(|l| l.set(v))
    }
    /// Forget the writes before (tests).
    #[cfg(test)]
    pub(crate) fn forget() {
        set_last([None; 2]);
    }

    /// Wait until `KEY_SPACING` cycles have passed since `since`, at most `KEY_SPACING / MIN_SPIN` spins.
    fn wait_from(since: u16) {
        let mut spins = 0;
        while clock().wrapping_sub(since) < KEY_SPACING && spins < u32::from(KEY_SPACING) / MIN_SPIN
        {
            spins += 1;
        }
    }

    /// Wait out the spacing a write to `which` needs after the writes made so far. A release waits
    /// for the last start too; a start only for the last start.
    fn wait_for(which: usize) {
        let l = last();
        let after = if which == ON {
            [l[ON], None]
        } else {
            [l[ON], l[OFF]]
        };
        for since in after.into_iter().flatten() {
            wait_from(since);
        }
    }

    /// Write `mask` to key register `which`, spaced from the writes it could replace or undo.
    ///
    /// Safe beside key writes from an interrupt handler (a game's music in the VBlank handler, say):
    /// the wait runs with interrupts open, then the check is made again with them masked, so a key an
    /// interrupt wrote meanwhile is waited for too (at most `KEY_SPACING` more with them masked), and
    /// the write and its time are recorded before any interrupt can key again.
    #[inline(never)]
    pub(crate) fn write(which: usize, mask: u32) {
        wait_for(which);
        // SAFETY: released below; nothing in between can fail, and sections nest.
        let state = unsafe { psx_rt::critical_section::acquire() };
        wait_for(which);
        let (lo, hi) = if which == ON {
            (voice_mask::KEY_ON_LO, voice_mask::KEY_ON_HI)
        } else {
            (voice_mask::KEY_OFF_LO, voice_mask::KEY_OFF_HI)
        };
        write_reg16(lo, mask as u16);
        write_reg16(hi, (mask >> 16) as u16);
        let mut l = last();
        l[which] = Some(clock());
        set_last(l);
        // SAFETY: the state `acquire` gave above.
        unsafe { psx_rt::critical_section::release(state) };
    }
}

/// The VBlank count, which [`Upload::finish`] tells the time by. It stands
/// still in a program without the VBlank handler, which then always waits.
#[cfg(not(test))]
fn vblanks() -> u32 {
    psx_rt::interrupts::vblank_count()
}

#[cfg(test)]
fn vblanks() -> u32 {
    mock::vblanks()
}

/// Finish a session: the channel is done handing bytes over but the SPU is
/// still writing them into sound RAM, so wait for it, then return to Stop
/// transfer mode (`spucnt` from [`begin_dma_write`]).
fn end_dma_write(spucnt: u16) {
    wait_transfer_idle();
    write_reg16(SPUCNT, spucnt);
}

/// Halfwords the SPU's manual-transfer FIFO holds: the most one manual-write
/// burst pushes before it lets the SPU drain them.
pub const MANUAL_BURST_HALFWORDS: usize = 32;

/// Spin budget for one manual-write burst to drain: the DMA path's budget for
/// the same 16 words ([`psx_io::dma::spu_wait_spins`], sixteen times the
/// console's transfer time plus a fixed allowance), so a stuck busy flag is
/// called a timeout well inside a frame and a slow console never is.
const MANUAL_BURST_SPINS: u32 = psx_io::dma::spu_wait_spins(MANUAL_BURST_HALFWORDS as u32 / 2);

/// PIO upload (manual FIFO writes): uploads the DMA path cannot take (a source
/// that is not word-aligned, such as `include_bytes!` data, or a length that is
/// not a whole number of words).
///
/// The manual-write protocol (PSX-SPX, SPU data transfer): with the transfer
/// mode at Stop, set the transfer address, push at most
/// [`MANUAL_BURST_HALFWORDS`] into the FIFO, switch the mode to Manual Write,
/// wait for SPUSTAT's busy flag to clear, return to Stop and repeat; the SPU's
/// transfer address carries on from one burst to the next. The first version
/// switched to Manual Write once and pushed every halfword back to back, never
/// letting the FIFO drain: more than 32 halfwords in an over-full FIFO, with
/// what the console does then unmeasured (NitroXide's sample bodies, up to
/// 73,136 bytes, all came this way).
///
/// A burst whose busy flag does not clear within [`MANUAL_BURST_SPINS`] ends the
/// upload with [`TransferTimeout`], as the DMA path does; `landed_bytes` counts
/// the bursts that drained before it.
///
/// Measured on a console (hardware test 3.2, 27 December 2026): this path
/// landed all 73,136 bytes of a source two bytes off word alignment (rows
/// 0x9BB, 0x9BC: no byte differs), where the old unpaced push got 41,155 of them
/// wrong from the first byte on (0x9B9, 0x9BA); the emulator lands both. Still
/// the fallback only; sample data is meant to be word-aligned
/// (`psx_sfx::include_psau!`) and go by DMA.
#[inline(never)]
fn upload_adpcm_pio(dest: SpuAddr, bytes: &[u8]) -> Result<(), TransferTimeout> {
    let stop = read_reg16(SPUCNT) & !spucnt_bits::TRANSFER_MODE_MASK;
    let manual = stop | spucnt_bits::TRANSFER_MANUAL_WRITE;
    write_reg16(SPUCNT, stop);
    wait_spu_status(stop);
    write_reg16(TRANSFER_CTRL, TRANSFER_CTRL_NORMAL);
    write_reg16(TRANSFER_ADDR, dest.register_value());

    let mut result = Ok(());
    let mut landed = 0u32;
    for burst in bytes.chunks(MANUAL_BURST_HALFWORDS * 2) {
        // A whole number of halfwords: `upload_adpcm_with` refuses an odd length.
        for pair in burst.chunks_exact(2) {
            write_reg16(TRANSFER_DATA, u16::from_le_bytes([pair[0], pair[1]]));
        }
        write_reg16(SPUCNT, manual);
        wait_spu_status(manual);
        let drained = transfer_idle_within(MANUAL_BURST_SPINS);
        write_reg16(SPUCNT, stop);
        wait_spu_status(stop);
        if !drained {
            result = Err(TransferTimeout {
                landed_bytes: landed,
            });
            break;
        }
        landed += burst.len() as u32;
    }
    // Leave the transfer type NORMAL, not 0. PSX-SPX is explicit that
    // the transfer control register "should be 0004h"; parking it at 0 selects another
    // transfer type, and on silicon that poisons everything that touches
    // sample RAM afterwards -- voices key on and their envelope collapses
    // straight back to zero, so every sampled sound goes silent while
    // noise-mode voices, which never read SPU RAM, keep playing. Measured
    // by hardware-tests SB2 on console (2026-08-02): after a probe that
    // left this at 0, its own tone ladder was silent and a following SB1
    // run was silent too, both fine on the emulator, which ignores this
    // register entirely.
    write_reg16(TRANSFER_CTRL, TRANSFER_CTRL_NORMAL);
    for _ in 0..SPU_DRAIN_SETTLE_READS {
        let _ = read_reg16(SPUSTAT);
    }
    if let Err(timeout) = result {
        note_timeout(dest, timeout);
    }
    result
}

// ======================================================================
// Tests
// ======================================================================

/// A register file and write log standing in for the SPU on the host.
#[cfg(test)]
mod mock {
    use std::cell::RefCell;
    use std::vec::Vec;

    /// What the code under test did to the SPU, in order.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Event {
        /// A 16-bit register write.
        Write(u32, u16),
        /// A DMA channel 4 transfer of `(words, block size in words)`.
        Dma(u32, u32),
        /// A transfer of `(words, block size)` started and not waited for.
        Start(u32, u32),
        /// The wait for a started transfer.
        Finish,
    }

    struct Spu {
        regs: [u16; 0x200],
        log: Vec<Event>,
        fail_at: Option<usize>,
        busy_stuck: bool,
        /// A started transfer is still on its way.
        moving: bool,
        wedged: bool,
        vblanks: u32,
        status_reads: u32,
        /// The SPU IRQ flag (SPUSTAT bit 6).
        irq_flag: bool,
        /// SPUSTAT reads the flag stays up after the enable bit is cleared;
        /// `u32::MAX` keeps it up for good.
        irq_clear_lag: u32,
        irq_lag_left: u32,
        /// Where a voice is reading, which raises the flag whenever the IRQ
        /// is enabled with its address there.
        voice_at: Option<u16>,
        /// Root counter 2, moved on by `clock_step` at every read.
        clock: u16,
        clock_step: u16,
        /// Every key register write: (register, value, counter 2 just after the write's clock read).
        keys: Vec<(u32, u16, u16)>,
        /// An "interrupt" that runs at a counter read: reads left before it, and what it does.
        interrupt: Option<(u32, fn())>,
    }

    std::thread_local! {
        static SPU: RefCell<Spu> = const { RefCell::new(Spu { regs: [0; 0x200], log: Vec::new(), fail_at: None, busy_stuck: false, moving: false, wedged: false, vblanks: 0, status_reads: 0, irq_flag: false, irq_clear_lag: 0, irq_lag_left: 0, voice_at: None, clock: 0, clock_step: 64, keys: Vec::new(), interrupt: None }) };
    }

    fn slot(addr: u32) -> usize {
        ((addr - psx_hw::spu::BASE) / 2) as usize
    }

    pub fn write(addr: u32, value: u16) {
        SPU.with_borrow_mut(|s| {
            s.regs[slot(addr)] = value;
            s.log.push(Event::Write(addr, value));
            if (psx_hw::spu::mask::KEY_ON_LO..=psx_hw::spu::mask::KEY_OFF_HI).contains(&addr) {
                let at = s.clock;
                s.keys.push((addr, value, at));
            }
            if addr == psx_hw::spu::SPUCNT {
                if value & psx_hw::spu::control::IRQ_ENABLE == 0 {
                    s.irq_lag_left = s.irq_clear_lag;
                } else if s.voice_at == Some(s.regs[slot(psx_hw::spu::IRQ_ADDR)]) {
                    s.irq_flag = true;
                }
            }
        });
    }

    /// The IRQ flag is up, and stays up for `lag` SPUSTAT reads after the
    /// enable bit is cleared (`u32::MAX`: for good).
    pub fn raise_irq(lag: u32) {
        SPU.with_borrow_mut(|s| {
            s.irq_flag = true;
            s.irq_clear_lag = lag;
        });
    }

    /// A voice reads the block at this IRQ address value from now on.
    pub fn voice_at(address: Option<u16>) {
        SPU.with_borrow_mut(|s| s.voice_at = address);
    }

    pub fn irq_flag() -> bool {
        SPU.with_borrow(|s| s.irq_flag)
    }

    pub fn read(addr: u32) -> u16 {
        SPU.with_borrow_mut(|s| {
            if addr == psx_hw::spu::SPUSTAT {
                s.status_reads += 1;
                // The applied mode follows SPUCNT at once; the transfer-busy
                // flag is clear unless a test made it stick.
                let busy = if s.busy_stuck {
                    psx_hw::spu::status::TRANSFER_BUSY
                } else {
                    0
                };
                let control = s.regs[slot(psx_hw::spu::SPUCNT)];
                if s.irq_flag && control & psx_hw::spu::control::IRQ_ENABLE == 0 {
                    if s.irq_lag_left == 0 {
                        s.irq_flag = false;
                    } else if s.irq_lag_left != u32::MAX {
                        s.irq_lag_left -= 1;
                    }
                }
                let flag = if s.irq_flag {
                    psx_hw::spu::status::IRQ_FLAG
                } else {
                    0
                };
                (control & psx_hw::spu::status::MODE_MASK) | busy | flag
            } else {
                s.regs[slot(addr)]
            }
        })
    }

    /// Log a transfer; `false` (a timeout) once `fail_at` transfers have
    /// already been logged since the last reset.
    pub fn dma(words: u32, block_size: u32) -> bool {
        SPU.with_borrow_mut(|s| {
            let sent = s.log.iter().filter(|e| matches!(e, Event::Dma(..))).count();
            if s.fail_at == Some(sent) {
                return false;
            }
            s.log.push(Event::Dma(words, block_size));
            true
        })
    }

    pub fn start(words: u32, block_size: u32) {
        SPU.with_borrow_mut(|s| {
            assert!(!s.moving, "a transfer was started over another");
            s.moving = true;
            s.log.push(Event::Start(words, block_size));
        });
    }

    pub fn dma_busy() -> bool {
        SPU.with_borrow(|s| s.moving)
    }

    pub fn finish() -> bool {
        SPU.with_borrow_mut(|s| {
            s.log.push(Event::Finish);
            s.moving = false;
            !s.wedged
        })
    }

    pub fn vblanks() -> u32 {
        SPU.with_borrow(|s| s.vblanks)
    }

    /// Root counter 2 as the code under test reads it: each read moves it on by the step.
    pub fn clock() -> u16 {
        let (now, fire) = SPU.with_borrow_mut(|s| {
            s.clock = s.clock.wrapping_add(s.clock_step);
            let fire = match s.interrupt {
                Some((0, f)) => {
                    s.interrupt = None;
                    Some(f)
                }
                Some((n, f)) => {
                    s.interrupt = Some((n - 1, f));
                    None
                }
                None => None,
            };
            (s.clock, fire)
        });
        if let Some(f) = fire {
            f();
        }
        now
    }

    /// Run `f` as an interrupt would, after `reads` more counter reads.
    pub fn interrupt_after(reads: u32, f: fn()) {
        SPU.with_borrow_mut(|s| s.interrupt = Some((reads, f)));
    }

    /// The key register writes since the last call: (register, value, counter 2 then).
    pub fn take_keys() -> Vec<(u32, u16, u16)> {
        SPU.with_borrow_mut(|s| core::mem::take(&mut s.keys))
    }

    /// Move root counter 2 on by `cycles` without a read.
    pub fn advance(cycles: u16) {
        SPU.with_borrow_mut(|s| s.clock = s.clock.wrapping_add(cycles));
    }

    /// Cycles one read of root counter 2 moves it on (0: it stands still).
    pub fn set_clock_step(step: u16) {
        SPU.with_borrow_mut(|s| s.clock_step = step);
    }

    /// Let `vblanks` go by; the started transfer lands meanwhile.
    pub fn lands_after(vblanks: u32) {
        SPU.with_borrow_mut(|s| {
            s.moving = false;
            s.vblanks = s.vblanks.wrapping_add(vblanks);
        });
    }

    /// Make the started transfer never finish.
    pub fn wedge() {
        SPU.with_borrow_mut(|s| s.wedged = true);
    }

    /// Status reads since the last reset.
    pub fn status_reads() -> u32 {
        SPU.with_borrow(|s| s.status_reads)
    }

    /// Make the transfer after the first `sent` ones time out.
    pub fn fail_at(sent: usize) {
        SPU.with_borrow_mut(|s| s.fail_at = Some(sent));
    }

    /// Make SPUSTAT's transfer-busy flag read set from now on.
    pub fn stick_busy() {
        SPU.with_borrow_mut(|s| s.busy_stuck = true);
    }

    /// Reset the registers to `spucnt` and empty the log.
    pub fn reset(spucnt: u16) {
        SPU.with_borrow_mut(|s| {
            s.regs = [0; 0x200];
            s.log.clear();
            s.fail_at = None;
            s.busy_stuck = false;
            s.moving = false;
            s.wedged = false;
            s.status_reads = 0;
            s.irq_flag = false;
            s.irq_clear_lag = 0;
            s.irq_lag_left = 0;
            s.voice_at = None;
            s.clock = 0;
            s.clock_step = 64;
            s.keys.clear();
            s.interrupt = None;
            s.regs[slot(psx_hw::spu::SPUCNT)] = spucnt;
        });
    }

    pub fn take_log() -> Vec<Event> {
        SPU.with_borrow_mut(|s| core::mem::take(&mut s.log))
    }

    pub fn reg(addr: u32) -> u16 {
        SPU.with_borrow(|s| s.regs[slot(addr)])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const KON: u32 = voice_mask::KEY_ON_LO;
    const KOFF: u32 = voice_mask::KEY_OFF_LO;

    fn fresh_keys() {
        mock::reset(0);
        keys::forget();
    }

    /// Counter 2 at each write to `reg`'s low half.
    fn times(log: &[(u32, u16, u16)], reg: u32) -> Vec<u16> {
        log.iter().filter(|k| k.0 == reg).map(|k| k.2).collect()
    }

    #[test]
    fn a_start_right_after_a_start_waits_for_the_spu_to_take_the_first() {
        fresh_keys();
        Voice::start(1 << 21);
        Voice::start(1 << 22 | 1 << 3);
        let log = mock::take_keys();
        let t = times(&log, KON);
        assert_eq!(t.len(), 2);
        assert!(t[1].wrapping_sub(t[0]) >= KEY_SPACING, "{log:x?}");
        // Both halves of each call, the second call's bits as given.
        assert!(log.contains(&(voice_mask::KEY_ON_HI, 0x40, t[1])));
        assert!(log.contains(&(KON, 1 << 3, t[1])));
    }

    #[test]
    fn a_release_right_after_a_start_waits_too_but_a_start_after_a_release_does_not() {
        fresh_keys();
        Voice::start(1 << 4);
        Voice::release(1 << 4);
        let log = mock::take_keys();
        let (on, off) = (times(&log, KON), times(&log, KOFF));
        assert!(off[0].wrapping_sub(on[0]) >= KEY_SPACING, "{log:x?}");
        mock::advance(KEY_SPACING);
        Voice::release(1 << 5);
        Voice::start(1 << 5);
        let log = mock::take_keys();
        let (on, off) = (times(&log, KON), times(&log, KOFF));
        assert!(on[0].wrapping_sub(off[0]) < KEY_SPACING, "{log:x?}");
    }

    #[test]
    fn three_releases_in_a_row_are_all_spaced() {
        fresh_keys();
        for n in [21, 22, 23] {
            Voice::release(1 << n);
        }
        let t = times(&mock::take_keys(), KOFF);
        assert_eq!(t.len(), 3);
        assert!(
            t.windows(2).all(|w| w[1].wrapping_sub(w[0]) >= KEY_SPACING),
            "{t:?}"
        );
    }

    #[test]
    fn a_start_from_an_interrupt_during_the_wait_is_waited_for_too() {
        fresh_keys();
        Voice::start(1);
        // The foreground's second start is waiting when the "interrupt" keys voice 9.
        mock::interrupt_after(2, || Voice::start(1 << 9));
        Voice::start(2);
        let log = mock::take_keys();
        let t = times(&log, KON);
        assert_eq!(t.len(), 3, "{log:x?}");
        assert!(
            t.windows(2).all(|w| w[1].wrapping_sub(w[0]) >= KEY_SPACING),
            "{log:x?}"
        );
        let values: Vec<u16> = log.iter().filter(|k| k.0 == KON).map(|k| k.1).collect();
        assert_eq!(values, [1, 1 << 9, 2]);
    }

    #[test]
    fn writes_far_apart_do_not_wait() {
        fresh_keys();
        Voice::start(1);
        mock::advance(KEY_SPACING);
        let before = mock::clock();
        Voice::start(2);
        let t = times(&mock::take_keys(), KON);
        assert!(t[1].wrapping_sub(before) < 4 * 64, "{t:?} from {before}");
    }

    #[test]
    fn a_counter_that_stands_still_does_not_hang_the_keys() {
        fresh_keys();
        mock::set_clock_step(0);
        Voice::start(1);
        Voice::start(2);
        Voice::release(3);
        assert_eq!(mock::take_keys().len(), 6);
    }

    #[test]
    fn release_until_silent_ends_at_once_when_the_voices_are_quiet() {
        fresh_keys();
        assert!(Voice::release_until_silent(1 << 21 | 1 << 22, 10_000_000));
        assert_eq!(times(&mock::take_keys(), KOFF).len(), 1);
    }

    #[test]
    fn release_until_silent_forces_the_envelopes_to_zero_at_the_limit() {
        fresh_keys();
        for n in [21u32, 22] {
            mock::write(voice::base(n) + voice::ADSR_LEVEL, 0x3000);
        }
        assert!(!Voice::release_until_silent(1 << 21 | 1 << 22, 100_000));
        for n in [21u32, 22] {
            assert_eq!(mock::reg(voice::base(n) + voice::ADSR_LEVEL), 0);
        }
        let off = times(&mock::take_keys(), KOFF);
        // The first release, the ones sent again while waiting, and one after the forced end.
        assert!(off.len() > 3, "{off:?}");
        assert!(
            off.windows(2)
                .all(|w| w[1].wrapping_sub(w[0]) >= KEY_SPACING),
            "{off:?}"
        );
    }

    #[test]
    fn release_until_silent_ends_with_a_counter_that_stands_still() {
        fresh_keys();
        mock::set_clock_step(0);
        mock::write(voice::base(23) + voice::ADSR_LEVEL, 1);
        assert!(!Voice::release_until_silent(1 << 23, 100_000));
        assert_eq!(mock::reg(voice::base(23) + voice::ADSR_LEVEL), 0);
    }

    #[test]
    fn the_driver_is_its_token_and_gives_it_back() {
        assert_eq!(core::mem::size_of::<Spu>(), 0);
        // SAFETY: a test-local token on the host. `Spu::new` would reset the
        // registers, so the driver is built around the token directly.
        let spu = Spu(unsafe { SpuDma::steal() });
        let _token: SpuDma = spu.release();
    }

    #[test]
    fn the_silence_block_ends_and_repeats_onto_itself() {
        // Without both flags the voice either runs on past this block or
        // stops here by luck rather than by contract.
        assert_eq!(SILENCE_BLOCK_BYTES[1] & 0x01, 0x01, "END");
        assert_eq!(SILENCE_BLOCK_BYTES[1] & 0x02, 0x02, "REPEAT");
        assert!(
            SILENCE_BLOCK_BYTES[2..].iter().all(|&b| b == 0),
            "the block has to decode to silence",
        );
    }

    #[test]
    fn the_silence_block_owns_the_first_usable_block_of_spu_ram() {
        // SPU RAM below 0x1000 is the hardware's own decode area, so 0x1000 is
        // the first address a program may use and this claims it. A bank laid
        // over it takes away the only thing stopping a finished voice
        // wandering, which is why upload_adpcm refuses the overlap rather than
        // trusting every game to start at 0x1010.
        assert_eq!(SILENCE_BLOCK.byte_offset(), 0x1000);
        assert_eq!(SILENCE_BLOCK_BYTES.len(), 16);
    }

    #[test]
    fn the_silence_block_goes_by_dma_never_by_manual_write() {
        assert!((SILENCE_BLOCK_BYTES.as_ptr() as usize).is_multiple_of(4));
        mock::reset(0xc000);
        let mut spu = test_spu();
        upload_adpcm_unguarded(&mut spu.0, SILENCE_BLOCK, &SILENCE_BLOCK_BYTES[..])
            .expect("no timeout");
        let log = mock::take_log();
        assert!(log.contains(&mock::Event::Dma(4, 4)), "{log:?}");
        assert!(
            !writes(&log).iter().any(|&(addr, _)| addr == TRANSFER_DATA),
            "no manual-write pushes: {log:?}"
        );
    }

    #[test]
    fn volume_linear_scales() {
        assert_eq!(Volume::linear(0, 1), Volume::SILENCE);
        assert_eq!(Volume::linear(1, 1), Volume::MAX);
        // 0.5 → 0x1FFF (rounded down from 0x3FFF / 2).
        let half = Volume::linear(1, 2);
        assert_eq!(half.0, 0x1fff);
    }

    /// psx-spx, SPU volume registers: bit 15 selects sweep mode, bits 0-14
    /// hold a signed 15-bit level (-0x4000..=0x3FFF in use). A fixed volume
    /// therefore never sets bit 15, and a negative one is two's complement
    /// in 15 bits.
    #[test]
    fn volume_register_value_follows_the_psx_spx_layout() {
        for raw in i16::MIN..=i16::MAX {
            let bits = Volume(raw).register_bits();
            assert_eq!(bits & 0x8000, 0, "{raw}: sweep bit set");
            // Sign-extend the 15-bit field the way the SPU reads it.
            let level = ((bits << 1) as i16) >> 1;
            assert_eq!(level, raw.clamp(-0x4000, 0x3fff), "{raw}");
        }
        assert_eq!(Volume(0x3fff).register_bits(), 0x3fff);
        assert_eq!(Volume(-0x2000).register_bits(), 0x6000);
        assert_eq!(Volume(-0x4000).register_bits(), 0x4000);
    }

    #[test]
    fn volume_linear_saturates_instead_of_wrapping() {
        // 2.0 used to compute 0x7FFE, which the register reads as -2.
        assert_eq!(Volume::linear(2, 1), Volume::MAX);
        assert_eq!(Volume::linear(5, 4), Volume::MAX);
        assert_eq!(Volume::linear(1, 0), Volume::MAX);
        assert_eq!(Volume::linear(3, 4).0, 0x2fff);
    }

    #[test]
    fn cd_volume_uses_q15_full_scale() {
        assert_eq!(CdVolume::linear(0, 1), CdVolume::SILENCE);
        assert_eq!(CdVolume::linear(1, 1), CdVolume::MAX);
        assert_eq!(CdVolume::HALF.0, 0x4000);
    }

    #[test]
    fn pitch_for_frequency() {
        // Play a 440 Hz native sample at 880 Hz → pitch 0x2000.
        let p = Pitch::for_frequency(880, 440);
        assert_eq!(p.as_u16(), 0x2000);
        // Play at native rate.
        let p = Pitch::for_frequency(440, 440);
        assert_eq!(p, Pitch::UNITY);
        // Very high multiplier clamps to MAX.
        let p = Pitch::for_frequency(100_000, 440);
        assert_eq!(p, Pitch::MAX);
    }

    #[test]
    fn pitch_for_sample_rate_maps_to_spu_step() {
        assert_eq!(Pitch::for_sample_rate(44_100), Pitch::UNITY);
        assert_eq!(Pitch::for_sample_rate(22_050).as_u16(), 0x0800);
        assert_eq!(Pitch::for_sample_rate(88_200).as_u16(), 0x2000);
    }

    #[test]
    fn spu_addr_register_value_divides_by_8() {
        assert_eq!(SpuAddr::new(0x1000).register_value(), 0x0200);
        assert_eq!(SpuAddr::new(0x1008).register_value(), 0x0201);
    }

    #[test]
    #[should_panic = "multiple of 8"]
    fn spu_addr_rejects_misalignment() {
        let _ = SpuAddr::new(0x1004);
    }

    #[test]
    fn voice_mask_correct() {
        assert_eq!(Voice::V0.mask(), 0x01);
        assert_eq!(Voice::V3.mask(), 0x08);
        assert_eq!(Voice::new(23).mask(), 0x0080_0000);
    }

    #[test]
    #[should_panic = "index must be < 24"]
    fn voice_new_rejects_out_of_range() {
        let _ = Voice::new(24);
    }

    fn test_spu() -> Spu {
        // SAFETY: a test-local token on the host; the mock has no DMA.
        Spu(unsafe { SpuDma::steal() })
    }

    fn writes(log: &[mock::Event]) -> std::vec::Vec<(u32, u16)> {
        log.iter()
            .filter_map(|e| match *e {
                mock::Event::Write(a, v) => Some((a, v)),
                _ => None,
            })
            .collect()
    }

    /// The sequence WipEout's hand-written Hall setup produced, plus the
    /// stop writes both games share, then Half-Life's order of depth last.
    #[test]
    fn hall_with_cd_writes_the_expected_sequence() {
        use mock::Event::{Dma, Write};
        mock::reset(0xc000);
        let area = ReverbArea::top_of_ram(ReverbPreset::HALL.work_bytes);
        test_spu()
            .start_reverb(
                area,
                &ReverbPreset::HALL,
                ReverbInput::ALL_VOICES_AND_CD,
                2000,
            )
            .expect("the mock never times out unless told to");
        let mut want = std::vec![
            Write(REVERB_VOL_LEFT, 0),
            Write(REVERB_VOL_RIGHT, 0),
            Write(voice_mask::REVERB_ENABLE_LO, 0),
            Write(voice_mask::REVERB_ENABLE_HI, 0),
            Write(SPUCNT, 0xc000),
            // One DMA session: stop, normal transfer type, address once,
            // DMA-write mode once.
            Write(SPUCNT, 0xc000),
            Write(TRANSFER_CTRL, 0x0004),
            Write(TRANSFER_ADDR, 0xea44),
            Write(SPUCNT, 0xc020),
        ];
        // 11,128 words: 347 pieces of 32 (block 16) and a last one of 24 (block 8).
        want.extend((0..347).map(|_| Dma(32, 16)));
        want.push(Dma(24, 8));
        want.extend([Write(SPUCNT, 0xc000), Write(REVERB_WORK_BASE, 0xea44)]);
        for (i, &v) in ReverbPreset::HALL.registers.iter().enumerate() {
            want.push(Write(REVERB_COEFFICIENTS + 2 * i as u32, v));
        }
        want.extend([
            Write(voice_mask::REVERB_ENABLE_LO, 0xffff),
            Write(voice_mask::REVERB_ENABLE_HI, 0x00ff),
            Write(SPUCNT, 0xc084),
            Write(REVERB_VOL_LEFT, 2000),
            Write(REVERB_VOL_RIGHT, 2000),
        ]);
        assert_eq!(mock::take_log(), want);
    }

    #[test]
    fn a_runtime_preset_without_cd_sets_only_the_master_bit() {
        mock::reset(0xc001);
        let mut regs = [0u16; 32];
        regs[10] = 0x1234;
        let preset = ReverbPreset::new(regs, 0x4000);
        let area = ReverbArea::new(0x7_c000, 0x4000);
        test_spu()
            .start_reverb(area, &preset, ReverbInput::ALL_VOICES, 11_264)
            .expect("no timeout");
        let log = writes(&mock::take_log());
        assert!(log.contains(&(REVERB_WORK_BASE, 0xf800)));
        assert!(log.contains(&(REVERB_COEFFICIENTS + 20, 0x1234)));
        // CD audio input (bit 0) is left as it was, bit 2 stays clear.
        assert_eq!(mock::reg(SPUCNT), 0xc081);
        assert_eq!(mock::reg(REVERB_VOL_LEFT), 11_264);
        assert_eq!(mock::reg(REVERB_VOL_RIGHT), 11_264);
        // The depth is the last thing written.
        assert_eq!(
            log[log.len() - 2..],
            [(REVERB_VOL_LEFT, 11_264), (REVERB_VOL_RIGHT, 11_264)]
        );
    }

    #[test]
    fn stop_silences_unroutes_and_clears_the_master_bits() {
        mock::reset(0xc084);
        mock::write(voice_mask::REVERB_ENABLE_LO, 0xffff);
        mock::write(voice_mask::REVERB_ENABLE_HI, 0x00ff);
        mock::write(REVERB_VOL_LEFT, 2000);
        mock::write(REVERB_VOL_RIGHT, 2000);
        let _ = mock::take_log();
        stop_reverb();
        assert_eq!(
            mock::take_log(),
            std::vec![
                mock::Event::Write(REVERB_VOL_LEFT, 0),
                mock::Event::Write(REVERB_VOL_RIGHT, 0),
                mock::Event::Write(voice_mask::REVERB_ENABLE_LO, 0),
                mock::Event::Write(voice_mask::REVERB_ENABLE_HI, 0),
                mock::Event::Write(SPUCNT, 0xc000),
            ]
        );
    }

    #[test]
    fn depth_is_written_as_is_to_both_registers() {
        mock::reset(0);
        for depth in [0i16, 2000, 0x3fff, i16::MAX, -2000, i16::MIN] {
            set_reverb_depth(depth);
            assert_eq!(mock::reg(REVERB_VOL_LEFT), depth as u16);
            assert_eq!(mock::reg(REVERB_VOL_RIGHT), depth as u16);
        }
    }

    #[test]
    fn partial_voice_masks_split_across_the_two_enable_registers() {
        mock::reset(0);
        let input = ReverbInput {
            voices: 0x0012_8001,
            cd_audio: false,
        };
        let preset = ReverbPreset::new([0; 32], 0x1000);
        test_spu()
            .start_reverb(ReverbArea::top_of_ram(0x1000), &preset, input, 0)
            .expect("no timeout");
        assert_eq!(mock::reg(voice_mask::REVERB_ENABLE_LO), 0x8001);
        assert_eq!(mock::reg(voice_mask::REVERB_ENABLE_HI), 0x0012);
    }

    #[test]
    fn area_helpers() {
        let a = ReverbArea::top_of_ram(0xade0);
        assert_eq!((a.base(), a.end()), (0x7_5220, 0x8_0000));
        assert_eq!(ReverbArea::new(0x1010 + 0x8, 0x10).end(), 0x1028);
    }

    #[test]
    #[should_panic = "8-byte aligned"]
    fn area_rejects_misalignment() {
        let _ = ReverbArea::new(0x7_5224, 0x100);
    }

    #[test]
    #[should_panic = "fit in sound RAM"]
    fn area_rejects_overflow() {
        let _ = ReverbArea::new(0x7_f000, 0x2000);
    }

    #[test]
    #[should_panic = "smaller than the preset"]
    fn start_rejects_a_too_small_area() {
        mock::reset(0);
        test_spu()
            .start_reverb(
                ReverbArea::top_of_ram(0x1000),
                &ReverbPreset::HALL,
                ReverbInput::ALL_VOICES,
                0,
            )
            .expect("panics before any transfer");
    }

    #[test]
    fn every_piece_uses_the_largest_exact_fifo_block() {
        for words in 1..=UPLOAD_PIECE_WORDS {
            let (block, count) = dma_blocks(words);
            assert_eq!(block, 1 << words.trailing_zeros().min(4));
            assert_eq!(block * count, words);
            assert!(u16::try_from(count).is_ok());
        }
    }

    /// The ordinary upload and the reverb clear are the same session: one
    /// stop, one address, one mode switch, then the transfers.
    #[test]
    fn an_upload_is_one_dma_session() {
        use mock::Event::{Dma, Write};
        mock::reset(0xc000);
        let data = [0u32; 8];
        // SAFETY: viewing eight words as thirty-two bytes.
        let bytes = unsafe { core::slice::from_raw_parts(data.as_ptr().cast::<u8>(), 32) };
        test_spu()
            .upload_adpcm(SpuAddr::new(0x1010), bytes)
            .expect("no timeout");
        assert_eq!(
            mock::take_log(),
            std::vec![
                Write(SPUCNT, 0xc000),
                Write(TRANSFER_CTRL, 0x0004),
                Write(TRANSFER_ADDR, 0x0202),
                Write(SPUCNT, 0xc020),
                Dma(8, 8),
                Write(SPUCNT, 0xc000),
            ]
        );
    }

    fn begin(bytes: &[u8]) -> Upload {
        // SAFETY: the mock reads nothing, and every caller keeps `bytes` to the end.
        unsafe { test_spu().begin_upload(SpuAddr::new(0x1010), bytes) }
    }

    /// The same session as an ordinary upload, with the program in between.
    #[test]
    fn a_background_upload_starts_and_returns_then_closes_the_session() {
        use mock::Event::{Finish, Start, Write};
        mock::reset(0xc000);
        let data = WordAligned::new([0u8; 2048]);
        let upload = begin(data.as_bytes());
        assert!(!upload.is_done());
        let begun = std::vec![
            Write(SPUCNT, 0xc000),
            Write(TRANSFER_CTRL, 0x0004),
            Write(TRANSFER_ADDR, 0x0202),
            Write(SPUCNT, 0xc020),
            Start(512, 16),
        ];
        assert_eq!(mock::take_log(), begun);
        // Finished at once: it waits for the channel and for the SPU's own queue.
        let (_spu, result) = upload.finish();
        assert_eq!(result, Ok(()));
        assert_eq!(mock::take_log(), std::vec![Finish, Write(SPUCNT, 0xc000)]);
        assert!(mock::status_reads() > SPU_DRAIN_SETTLE_READS);
    }

    #[test]
    fn a_background_upload_long_over_is_closed_without_a_wait() {
        use mock::Event::Write;
        mock::reset(0xc000);
        let data = WordAligned::new([0u8; 2048]);
        let upload = begin(data.as_bytes());
        mock::lands_after(2);
        assert!(upload.is_done());
        let _ = mock::take_log();
        let before = mock::status_reads();
        let (_spu, result) = upload.finish();
        assert_eq!(result, Ok(()));
        assert_eq!(mock::take_log(), std::vec![Write(SPUCNT, 0xc000)]);
        assert_eq!(mock::status_reads() - before, 1);
    }

    /// One VBlank may have come right after the start, so it proves nothing.
    #[test]
    fn one_vblank_is_not_long_enough_to_skip_the_settle() {
        mock::reset(0xc000);
        let data = WordAligned::new([0u8; 2048]);
        let upload = begin(data.as_bytes());
        mock::lands_after(1);
        assert!(upload.is_done());
        let _ = upload.finish();
        assert!(mock::status_reads() > SPU_DRAIN_SETTLE_READS);
        assert_eq!(vblanks_to_land(512), 2);
        // All of sound RAM: 8.7 million clocks, sixteen fields, and twice that asked for.
        assert_eq!(vblanks_to_land(SPU_RAM_BYTES / 4), 2 + 30);
    }

    /// The control register is the program's while the samples are on their way.
    #[test]
    fn finishing_keeps_what_was_switched_meanwhile() {
        mock::reset(0xc000);
        let data = WordAligned::new([0u8; 64]);
        let upload = begin(data.as_bytes());
        write_reg16(SPUCNT, read_reg16(SPUCNT) | spucnt_bits::CD_AUDIO_ENABLE);
        let _ = upload.finish();
        assert_eq!(mock::reg(SPUCNT), 0xc000 | spucnt_bits::CD_AUDIO_ENABLE);
    }

    #[test]
    fn a_wedged_background_upload_is_given_up_and_returned() {
        mock::reset(0xc000);
        mock::wedge();
        let data = WordAligned::new([0u8; 64]);
        let upload = begin(data.as_bytes());
        assert!(!upload.is_done());
        let (_spu, result) = upload.finish();
        assert_eq!(result, Err(TransferTimeout { landed_bytes: 0 }));
        assert_eq!(mock::reg(SPUCNT), 0xc000);
        assert!(first_upload_fault().is_some());
    }

    #[test]
    #[should_panic = "whole word-aligned ADPCM blocks only"]
    fn a_background_upload_refuses_part_of_a_block() {
        mock::reset(0xc000);
        let data = WordAligned::new([0u8; 24]);
        let _ = begin(data.as_bytes());
    }

    #[test]
    #[should_panic = "whole word-aligned ADPCM blocks only"]
    fn a_background_upload_refuses_nothing_at_all() {
        mock::reset(0xc000);
        let _ = begin(&[]);
    }

    #[test]
    #[should_panic = "overlaps the SPU silence block"]
    fn a_background_upload_keeps_off_the_silence_block() {
        mock::reset(0xc000);
        let data = WordAligned::new([0u8; 16]);
        // SAFETY: refused before anything starts.
        let _ = unsafe { test_spu().begin_upload(SILENCE_BLOCK, data.as_bytes()) };
    }

    /// A bank goes in 4 KiB pieces, each its own transfer and wait, inside one
    /// session; the last piece takes what is left. WipEout's 470,544-byte bank
    /// is 114 whole pieces and one of 900 words.
    #[test]
    fn a_large_upload_is_sent_in_bounded_pieces_in_one_session() {
        use mock::Event::{Dma, Write};
        mock::reset(0xc000);
        let data = std::vec![0u32; 117_636];
        // SAFETY: viewing the words as bytes.
        let bytes = unsafe { core::slice::from_raw_parts(data.as_ptr().cast::<u8>(), 470_544) };
        test_spu()
            .upload_adpcm(SpuAddr::new(0x1010), bytes)
            .expect("no timeout");
        let log = mock::take_log();
        let pieces: std::vec::Vec<_> = log
            .iter()
            .filter(|e| matches!(e, Dma(..)))
            .copied()
            .collect();
        assert_eq!(pieces.len(), 115);
        assert!(pieces[..114].iter().all(|&p| p == Dma(1024, 16)));
        assert_eq!(pieces[114], Dma(900, 4));
        // One address write and one mode switch for the whole bank.
        assert_eq!(
            log.iter()
                .filter(|e| matches!(e, Write(TRANSFER_ADDR, _)))
                .count(),
            1
        );
        assert_eq!(log.last(), Some(&Write(SPUCNT, 0xc000)));
    }

    /// A piece that outlives its wait ends the upload: nothing after it is
    /// sent, the session still closes (transfer mode back to Stop), and the
    /// caller gets what had landed.
    #[test]
    fn a_timed_out_piece_stops_the_upload_and_is_returned() {
        use mock::Event::{Dma, Write};
        mock::reset(0xc000);
        mock::fail_at(3);
        let data = std::vec![0u32; 5 * 1024];
        // SAFETY: viewing the words as bytes.
        let bytes = unsafe { core::slice::from_raw_parts(data.as_ptr().cast::<u8>(), 5 * 4096) };
        let result = test_spu().upload_adpcm(SpuAddr::new(0x2000), bytes);
        assert_eq!(
            result,
            Err(TransferTimeout {
                landed_bytes: 3 * 4096
            })
        );
        let log = mock::take_log();
        assert_eq!(log.iter().filter(|e| matches!(e, Dma(..))).count(), 3);
        assert_eq!(log.last(), Some(&Write(SPUCNT, 0xc000)));
        // The run's fault word now holds a timeout (this one, or one another test in the same
        // process recorded first): a dropped Result still leaves the failure on record.
        assert!(first_upload_fault().is_some());
    }

    #[test]
    fn the_fault_word_keeps_the_first_timeout_and_decodes_it() {
        let first = TransferTimeout {
            landed_bytes: 3 * 4096,
        };
        let words = latch_upload_fault(0, SpuAddr::new(0x2000), first).expect("first latches");
        assert_eq!(
            decode_upload_fault(words[0], words[1]),
            Some(UploadFault {
                dest: SpuAddr::new(0x2000),
                landed_bytes: 3 * 4096,
            })
        );
        assert_eq!(
            latch_upload_fault(words[0], SpuAddr::new(0x9000), first),
            None
        );
        assert_eq!(decode_upload_fault(0, 0), None, "nothing recorded");
        // Address 0 with nothing landed is still a recorded fault.
        let at_zero = latch_upload_fault(0, SpuAddr::new(0), TransferTimeout { landed_bytes: 0 });
        let [dest, landed] = at_zero.expect("latches");
        assert!(decode_upload_fault(dest, landed).is_some());
    }

    /// The halfwords of `bytes` as the SPU's data port takes them.
    fn halfwords(bytes: &[u8]) -> std::vec::Vec<u16> {
        bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect()
    }

    /// `halfwords` bytes starting one byte into a word-aligned buffer, so the
    /// upload cannot take the DMA path (as `include_bytes!` data cannot).
    fn unaligned(halfwords: usize) -> (std::vec::Vec<u32>, usize) {
        let words = halfwords / 2 + 2;
        let mut data = std::vec![0u32; words];
        for (index, word) in data.iter_mut().enumerate() {
            *word = 0x0101_0101u32.wrapping_mul(index as u32 * 4 + 1) ^ 0x5a00_a55a;
        }
        (data, halfwords * 2)
    }

    /// The manual-write bursts of one PIO upload, read off the register log:
    /// the halfwords each pushed, checked to be pushed while the transfer mode
    /// was Stop and each followed by a switch to Manual Write and back to Stop.
    fn bursts(log: &[mock::Event], stop: u16) -> std::vec::Vec<std::vec::Vec<u16>> {
        let manual = stop | spucnt_bits::TRANSFER_MANUAL_WRITE;
        let mut mode = None;
        let mut bursts = std::vec::Vec::new();
        let mut current = std::vec::Vec::new();
        for &(addr, value) in &writes(log) {
            if addr == SPUCNT {
                if value == manual {
                    bursts.push(core::mem::take(&mut current));
                }
                mode = Some(value);
            } else if addr == TRANSFER_DATA {
                assert_eq!(mode, Some(stop), "a halfword pushed outside Stop");
                current.push(value);
            }
        }
        assert!(current.is_empty(), "halfwords pushed after the last burst");
        bursts
    }

    /// Every PIO upload: at most 32 halfwords a burst, pushed in Stop, the
    /// SPU let drain after each, the bytes in order, and the transfer address
    /// written once (the SPU carries it from one burst to the next).
    #[test]
    fn a_pio_upload_pushes_at_most_one_fifo_a_burst() {
        for count in [0usize, 1, 31, 32, 33, 64, 65, 1000] {
            mock::reset(0xc000);
            let (data, len) = unaligned(count);
            // SAFETY: viewing the words as bytes, from the second byte on.
            let all = unsafe { core::slice::from_raw_parts(data.as_ptr().cast::<u8>(), len + 4) };
            let bytes = &all[1..1 + len];
            test_spu()
                .upload_adpcm(SpuAddr::new(0x1010), bytes)
                .expect("no timeout");
            let log = mock::take_log();
            assert!(
                !log.iter().any(|e| matches!(e, mock::Event::Dma(..))),
                "{count}: unaligned data takes no DMA"
            );
            let bursts = bursts(&log, 0xc000);
            assert_eq!(bursts.len(), count.div_ceil(32), "{count} halfwords");
            assert!(
                bursts.iter().all(|b| !b.is_empty() && b.len() <= 32),
                "{count}"
            );
            assert_eq!(
                bursts.concat(),
                halfwords(bytes),
                "{count}: the bytes in order"
            );
            let addresses: std::vec::Vec<_> = writes(&log)
                .into_iter()
                .filter(|&(addr, _)| addr == TRANSFER_ADDR)
                .collect();
            assert_eq!(addresses, [(TRANSFER_ADDR, 0x0202)], "{count}");
            assert_eq!(mock::reg(SPUCNT), 0xc000, "{count}: left at Stop");
            assert_eq!(mock::reg(TRANSFER_CTRL), TRANSFER_CTRL_NORMAL, "{count}");
        }
    }

    /// A word-aligned source of an odd number of halfwords is not a whole
    /// number of words, so it goes by PIO too, in the same bursts.
    #[test]
    fn an_aligned_upload_of_an_odd_halfword_count_goes_by_pio() {
        mock::reset(0xc000);
        let data = [0x1234_5678u32; 17];
        // SAFETY: viewing the words as bytes; 66 of the 68.
        let bytes = unsafe { core::slice::from_raw_parts(data.as_ptr().cast::<u8>(), 66) };
        test_spu()
            .upload_adpcm(SpuAddr::new(0x1010), bytes)
            .expect("no timeout");
        let bursts = bursts(&mock::take_log(), 0xc000);
        assert_eq!(
            bursts.iter().map(|b| b.len()).collect::<std::vec::Vec<_>>(),
            [32, 1]
        );
        assert_eq!(bursts.concat(), halfwords(bytes));
    }

    /// An odd number of bytes is not a whole number of halfwords: refused.
    #[test]
    #[should_panic(expected = "multiple of 2")]
    fn an_odd_byte_count_is_refused() {
        mock::reset(0xc000);
        let data = [0u32; 4];
        // SAFETY: viewing the words as bytes; 15 of the 16.
        let bytes = unsafe { core::slice::from_raw_parts(data.as_ptr().cast::<u8>(), 15) };
        let _ = test_spu().upload_adpcm(SpuAddr::new(0x1010), bytes);
    }

    /// A busy flag that never clears ends a PIO upload after its first burst
    /// with a timeout, the transfer mode back at Stop and nothing more pushed.
    #[test]
    fn a_stuck_busy_flag_times_a_pio_upload_out() {
        mock::reset(0xc000);
        mock::stick_busy();
        let (data, len) = unaligned(100);
        // SAFETY: viewing the words as bytes, from the second byte on.
        let all = unsafe { core::slice::from_raw_parts(data.as_ptr().cast::<u8>(), len + 4) };
        let result = test_spu().upload_adpcm(SpuAddr::new(0x1010), &all[1..1 + len]);
        assert_eq!(result, Err(TransferTimeout { landed_bytes: 0 }));
        let bursts = bursts(&mock::take_log(), 0xc000);
        assert_eq!(bursts.len(), 1);
        assert_eq!(bursts[0].len(), 32);
        assert_eq!(mock::reg(SPUCNT), 0xc000);
        assert_eq!(mock::reg(TRANSFER_CTRL), TRANSFER_CTRL_NORMAL);
    }

    /// The burst budget is the DMA budget for the same 16 words: thousands of
    /// status reads for a drain of about a thousand clocks.
    #[test]
    fn the_burst_budget_is_the_dma_budget_for_one_fifo() {
        assert_eq!(MANUAL_BURST_SPINS, psx_io::dma::spu_wait_spins(16));
        const { assert!(MANUAL_BURST_SPINS >= 4_096) };
    }

    /// A reverb whose work area did not clear is left stopped, not started
    /// over leftover samples.
    #[test]
    fn a_reverb_clear_that_times_out_leaves_the_reverb_off() {
        mock::reset(0xc000);
        mock::fail_at(0);
        let result = test_spu().start_reverb(
            ReverbArea::top_of_ram(ReverbPreset::HALL.work_bytes),
            &ReverbPreset::HALL,
            ReverbInput::ALL_VOICES,
            2000,
        );
        assert_eq!(result, Err(TransferTimeout { landed_bytes: 0 }));
        assert_eq!(mock::reg(SPUCNT) & spucnt_bits::REVERB_MASTER, 0);
        assert_eq!(mock::reg(REVERB_VOL_LEFT), 0);
    }

    /// The ring test's acknowledge, on a model where a voice still reads the
    /// block at the IRQ address: enabling again raises it at once, as the
    /// console's 61 interrupts at once (0x1AE0, 0x1AE1) suggest.
    #[test]
    fn disabling_and_enabling_at_once_leaves_the_irq_up_while_the_voice_sits_on_it() {
        mock::reset(0xc000 | spucnt_bits::IRQ_ENABLE);
        let at = SpuAddr::new(0x1_0000);
        set_irq_address(at);
        mock::voice_at(Some(at.register_value()));
        mock::raise_irq(0);
        enable_irq(false);
        enable_irq(true);
        assert!(is_irq_pending());
    }

    #[test]
    fn acknowledge_moves_the_address_off_the_voice_before_it_arms_again() {
        mock::reset(0xc000 | spucnt_bits::IRQ_ENABLE);
        let at = SpuAddr::new(0x1_0000);
        let next = SpuAddr::new(0x1_0400);
        set_irq_address(at);
        mock::voice_at(Some(at.register_value()));
        mock::raise_irq(0);
        let _ = mock::take_log();
        assert!(acknowledge_irq(next));
        assert!(!mock::irq_flag());
        assert_eq!(mock::reg(IRQ_ADDR), next.register_value());
        assert_ne!(mock::reg(SPUCNT) & spucnt_bits::IRQ_ENABLE, 0);
        // Disable, move, enable: the enable comes last.
        let log = writes(&mock::take_log());
        assert_eq!(log.first(), Some(&(SPUCNT, 0xc000)));
        assert_eq!(log[1], (IRQ_ADDR, next.register_value()));
        assert_eq!(
            log.last(),
            Some(&(SPUCNT, 0xc000 | spucnt_bits::IRQ_ENABLE))
        );
        // The rest of the control register is untouched.
        assert_eq!(mock::reg(SPUCNT) & !spucnt_bits::IRQ_ENABLE, 0xc000);
    }

    /// The flag read set right after the enable bit was cleared on the console
    /// (0xA2E): a flag that drops a little late is waited for.
    #[test]
    fn a_flag_that_drops_late_is_waited_for_within_the_bound() {
        mock::reset(0xc000 | spucnt_bits::IRQ_ENABLE);
        mock::raise_irq(20);
        assert!(acknowledge_irq(SpuAddr::new(0x2000)));
        assert!(!mock::irq_flag());
        assert_ne!(mock::reg(SPUCNT) & spucnt_bits::IRQ_ENABLE, 0);
    }

    /// One that does not drop is left off, never armed over a set flag, and the
    /// wait is bounded; a later try arms it once it has dropped.
    #[test]
    fn a_flag_that_stays_up_leaves_the_irq_off_until_a_later_try() {
        mock::reset(0xc000 | spucnt_bits::IRQ_ENABLE);
        mock::raise_irq(u32::MAX);
        let before = mock::status_reads();
        assert!(!acknowledge_irq(SpuAddr::new(0x2000)));
        assert_eq!(mock::status_reads() - before, IRQ_ACK_READS);
        assert_eq!(mock::reg(SPUCNT) & spucnt_bits::IRQ_ENABLE, 0);
        assert!(!try_rearm_irq());
        assert_eq!(mock::reg(SPUCNT) & spucnt_bits::IRQ_ENABLE, 0);
        mock::raise_irq(0);
        write_reg16(SPUCNT, read_reg16(SPUCNT));
        assert!(try_rearm_irq());
        assert_ne!(mock::reg(SPUCNT) & spucnt_bits::IRQ_ENABLE, 0);
    }

    /// A background upload's timing rests on the console's sound DMA rate.
    /// Hardware test 3.2: 1,024 bytes took 16,760 to 16,830 clocks (records
    /// 0x65, 0x9B0 timed with its own overhead at 16,925), and the whole
    /// 470,544-byte bank in one transfer 3,899 lines with the CPU polling
    /// (0x9B5), about 71 clocks a word. `finish` skips its wait only after twice
    /// the time at `SPU_CLOCKS_PER_WORD`, which still covers that.
    #[test]
    fn the_skip_after_vblanks_covers_the_slowest_rate_the_console_showed() {
        const LINE_CLOCKS: u64 = 2_153;
        let words = 470_544 / 4;
        let measured = 3_899 * LINE_CLOCKS;
        let allowed = u64::from(vblanks_to_land(words) - 1) * 560_000;
        assert!(allowed > measured, "{allowed} against {measured}");
        assert!(u64::from(psx_io::dma::SPU_CLOCKS_PER_WORD) * 256 >= 16_830);
    }
}
