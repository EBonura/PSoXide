// SPDX-License-Identifier: GPL-2.0-or-later
//! The scene core's image: everything that runs from the window 0x801FDF00..0x801FFF00.
//!
//! Built alone (`image.ld`), flattened to `psx-core.bin` and embedded byte for byte in every
//! program on the core. Sections, in the order a size report lists them:
//! - `cmd`: the CD command layer (send and wait, response FIFO, bounded drain, acknowledge);
//! - `drive`: the polled reader and its rules: never assume an idle drive (settle on first use),
//!   seek-first starts, sectors by DMA (by the CPU beside a DMA transfer that no console run has
//!   proven), Pause and never Stop, a Pause resent when refused mid-seek, and the drive proven
//!   stopped before every command the core sends but the probe that proves it (a GetStat, or a read's
//!   own SetMode): a read or `psx_core_pause` ends on an acknowledged Pause and the next use
//!   proves it (`drive::settle`, `drive::prepare`), so the wait overlaps the program's work;
//! - `read`: the read loop with retries from a fresh start and contiguous chunks;
//! - `switch`: the table row, bounds, quiesce, load with the checksum folded in, I-cache flush,
//!   handoff block and jump;
//! - `fatal`: the screen, shared with the program side in `psx_core::fatal`;
//! - the entry table and the statics.
//!
//! Every wait is bounded by time on root counter 2, read and never written, with a spin
//! backstop, as psx-io's polled reader does (its module docs carry the console measurements
//! the rules come from).
#![no_std]
#![no_main]
#![feature(asm_experimental_arch)]

use psx_core::abi::{self, block, code, table};
use psx_core::fnv;
use psx_hw::dma::{channel, CHCR_START, CHCR_SYNC_BLOCK, CHCR_SYNC_LINKED, CHCR_TO_DEVICE};

// ---------------------------------------------------------------------------------------------
// Registers.

const CD_INDEX: u32 = psx_hw::cd::reg::INDEX;
const CD_CMD: u32 = psx_hw::cd::reg::COMMAND_RESPONSE;
const CD_PARAM: u32 = psx_hw::cd::reg::PARAMETER;
const CD_REQ: u32 = psx_hw::cd::reg::REQUEST_IRQ;
const I_STAT: u32 = psx_hw::irq::I_STAT;
const I_MASK: u32 = psx_hw::irq::I_MASK;
/// Timer 2's counter.
const TIMER2: u32 = psx_hw::timers::block(2) + psx_hw::timers::COUNTER;
const DPCR: u32 = psx_hw::dma::DPCR;
const DICR: u32 = psx_hw::dma::DICR;
/// Channel 0's CHCR; the other channels follow every `CHANNEL_STRIDE` bytes.
const DMA_CHCR0: u32 = psx_hw::dma::CHANNEL_BASE + psx_hw::dma::CHCR;
const CHANNEL_STRIDE: u32 = psx_hw::dma::CHANNEL_STRIDE;
/// The bits of a CHCR that say what kind of transfer runs.
const FORM: u32 = CHCR_START
    | CHCR_TO_DEVICE
    | psx_hw::dma::CHCR_CHOPPING_ENABLE
    | CHCR_SYNC_BLOCK
    | CHCR_SYNC_LINKED;
/// Set in every address of the scratchpad, which DMA cannot reach, and in none of main RAM's.
const NOT_RAM: u32 = 0x1000_0000;
const GP1: u32 = psx_hw::gpu::GP1;
const SPU_KEY_OFF: u32 = psx_hw::spu::mask::KEY_OFF_LO;

const CDROM_IRQ_BIT: u32 = 1 << 2;

const ST_PARAM_NOT_FULL: u8 = 1 << 4;
const ST_RESPONSE: u8 = 1 << 5;
const ST_DATA: u8 = 1 << 6;

const INT_DATA_READY: u8 = 1;
const INT_COMPLETE: u8 = 2;
const INT_ACK: u8 = 3;
const INT_ERROR: u8 = 5;

const CMD_GETSTAT: u8 = 0x01;
const CMD_SETLOC: u8 = 0x02;
const CMD_READN: u8 = 0x06;
const CMD_PAUSE: u8 = 0x09;
const CMD_SETMODE: u8 = 0x0e;
const CMD_SEEKL: u8 = 0x15;

/// Double speed, 2048-byte user data. Without this bit the drive reads at single speed.
const MODE_DATA: u8 = 0x80;
/// Status bits of a drive that is doing something.
const STAT_ACTIVE: u8 = 0x80 | 0x40 | 0x20;

const CLOCKS_PER_MS: u32 = 33_869;
const ACK_WAIT: u32 = 200 * CLOCKS_PER_MS;
const FIRST_SECTOR_WAIT: u32 = 10_000 * CLOCKS_PER_MS;
const NEXT_SECTOR_WAIT: u32 = 2_000 * CLOCKS_PER_MS;
const FIFO_WAIT: u32 = 100 * CLOCKS_PER_MS;
const PAUSE_COMPLETE_WAIT: u32 = 700 * CLOCKS_PER_MS;
const SEEK_END_WAIT: u32 = 1_000 * CLOCKS_PER_MS;
/// A step of the counter is counted at most this many clocks (a wrap cannot end a wait).
const MAX_STEP: u32 = 0x4000;
/// The spin backstop: at most one spin per this many clocks of a bound.
const MIN_SPIN_CLOCKS: u32 = 8;
/// GetStats asked when a Pause's second response never came.
const STATUS_POLLS: u32 = 1_000;
const PAUSE_ATTEMPTS: u32 = 3;
const DRAIN_LIMIT: u32 = 256;
const PARAM_POLL: u32 = 16_384;
/// Sectors per seek-first read start: long implicit-seek streams corrupted on a console
/// (psx-io reader.rs), so every chunk starts with its own SeekL.
const CHUNK_SECTORS: u32 = 256;
const DEFAULT_ATTEMPTS: u32 = 3;
const SECTOR_WORDS: u32 = 512;

/// A register's address as an offset from one base the compiler cannot see through: it then keeps
/// the base in a register and reaches every port with one load or store, where a constant address
/// costs an instruction more each time.
#[inline(always)]
fn port(addr: u32) -> u32 {
    // The scratchpad and every register share the upper half of their addresses.
    const WINDOW: u32 = psx_hw::memory::scratchpad::BASE;
    let base: u32;
    // SAFETY: loads a constant.
    unsafe {
        core::arch::asm!(
            ".set noat",
            "lui {0}, {1}",
            ".set at",
            out(reg) base,
            const WINDOW >> 16,
            options(pure, nomem, nostack, preserves_flags)
        )
    };
    base + (addr - WINDOW)
}
#[inline(always)]
fn r8(addr: u32) -> u8 {
    // SAFETY: fixed MMIO register.
    unsafe { core::ptr::read_volatile(port(addr) as *const u8) }
}
#[inline(always)]
fn w8(addr: u32, v: u8) {
    // SAFETY: fixed MMIO register.
    unsafe { core::ptr::write_volatile(port(addr) as *mut u8, v) }
}
#[inline(always)]
fn r16(addr: u32) -> u16 {
    // SAFETY: fixed MMIO register.
    unsafe { core::ptr::read_volatile(port(addr) as *const u16) }
}
#[inline(always)]
fn w16(addr: u32, v: u16) {
    // SAFETY: fixed MMIO register.
    unsafe { core::ptr::write_volatile(port(addr) as *mut u16, v) }
}
#[inline(always)]
fn r32(addr: u32) -> u32 {
    // SAFETY: fixed MMIO register.
    unsafe { core::ptr::read_volatile(port(addr) as *const u32) }
}
#[inline(always)]
fn w32(addr: u32, v: u32) {
    // SAFETY: fixed MMIO register.
    unsafe { core::ptr::write_volatile(port(addr) as *mut u32, v) }
}
/// A word of the handoff block.
#[inline(always)]
fn block32(offset: u32, v: u32) {
    // SAFETY: core-owned RAM.
    unsafe { core::ptr::write_volatile((block::ADDR + offset) as *mut u32, v) }
}

// ---------------------------------------------------------------------------------------------
// Statics: zeroed by `__core_boot` on a cold entry, kept across switches.

/// `State::prepared`: nothing known of the drive yet (zeroed statics).
const UNKNOWN: u32 = 0;
/// `State::prepared`: the drive is proven stopped, or doing what the core last started.
const PROVEN: u32 = 1;
/// `State::prepared`: a Pause was acknowledged and its proof is owed to the next use.
const OWED: u32 = 2;

#[repr(C)]
struct State {
    // These ten words are the handoff block's 0x08..0x30, in its order: `write_block` copies them.
    /// The running core's hash, written by a cold attach (never 0: psx-core asserts it), so a
    /// core entry that finds 0 has no live core.
    hash: u32,
    lba_offset: u32,
    cdda_base: u32,
    /// `current | previous << 16` as last written.
    scenes: u32,
    /// The block's flags as last written.
    block_flags: u32,
    switches: u32,
    /// Arguments of the switch in flight.
    args: [u32; 4],
    current: u32,
    flags: u32,
    /// A stream client holds the drive.
    client: u32,
    /// What the core knows of the drive: [`UNKNOWN`], [`PROVEN`] stopped or idle, or a Pause
    /// acknowledged whose proof is [`OWED`] to the next use (`drive::settle`).
    prepared: u32,
    /// `I_MASK` as the caller had it while a polled read runs.
    saved_mask: u32,
    /// First response byte of the last command that matched.
    last_status: u32,
    /// The program's idle hook, called from every spin of every wait.
    idle: Option<extern "C" fn()>,
    /// The scene row's first four words (id, image and flags; entry PC; credit and block version;
    /// the images it needs) and the image row of the switch or load in flight: copied, the
    /// caller's table may be overwritten by the load.
    scene: [u32; 4],
    image: [u32; 8],
    /// The image index of the rows in flight.
    img: u32,
    /// One bit per image of the table that is in RAM now.
    mask: u32,
    /// A cold boot has not yet added the overlays the boot program's exe carries to `mask`
    /// (the first table the program passes has them).
    carry_pending: u32,
    /// SetMode's byte for the read in flight: [`MODE_DATA`], or 0 (single speed) after a
    /// chunk failed at double speed.
    mode: u8,
    /// The running read has not delivered a sector yet.
    first_sector: u8,
    /// `I_MASK` is saved in `saved_mask` (a read or a stream is open).
    mask_saved: u8,
    /// A sector's DMA transfer never finished: the CPU takes every later one.
    no_dma: u8,
}

static mut ST: State = State {
    hash: 0,
    lba_offset: 0,
    cdda_base: 0,
    scenes: 0,
    block_flags: 0,
    switches: 0,
    args: [0; 4],
    current: 0,
    flags: 0,
    client: 0,
    prepared: UNKNOWN,
    saved_mask: 0,
    last_status: 0,
    first_sector: 0,
    mask_saved: 0,
    no_dma: 0,
    idle: None,
    scene: [0; 4],
    image: [0; 8],
    img: 0,
    mask: 0,
    carry_pending: 0,
    mode: 0,
};

#[inline(always)]
fn st() -> &'static mut State {
    // SAFETY: single-threaded; no interrupt handler touches the core's statics.
    unsafe { &mut *core::ptr::addr_of_mut!(ST) }
}

// ---------------------------------------------------------------------------------------------
// Bounded waits on root counter 2.

struct Elapsed {
    last: u32,
    clocks: u32,
    spins: u32,
}

impl Elapsed {
    #[inline(always)]
    fn start() -> Self {
        Elapsed {
            last: r16(TIMER2) as u32,
            clocks: 0,
            spins: 0,
        }
    }

    /// One spin; `true` once `limit` clocks (or the spin backstop) have passed.
    #[inline(never)]
    fn step(&mut self, limit: u32) -> bool {
        let now = r16(TIMER2) as u32;
        let step = (now.wrapping_sub(self.last) & 0xffff).min(MAX_STEP);
        self.last = now;
        // No overflow: a bound is at most 10 s of clocks, far under 2^32, and the wait ends there.
        self.clocks += step;
        self.spins += 1;
        self.clocks >= limit || self.spins >= limit / MIN_SPIN_CLOCKS
    }
}

// ---------------------------------------------------------------------------------------------
// cmd: the command layer.

mod cmd {
    use super::*;

    #[inline(always)]
    pub fn index(i: u8) {
        w8(CD_INDEX, i);
    }

    #[inline(never)]
    pub fn flag() -> u8 {
        index(1);
        let f = r8(CD_REQ) & 0x1f;
        index(0);
        f
    }

    #[inline(never)]
    pub fn ack(bits: u8) {
        index(1);
        w8(CD_REQ, (bits | 0x07) & 0x1f);
        w32(I_STAT, !CDROM_IRQ_BIT);
        index(0);
    }

    /// Acknowledge every controller IRQ, then the CD-ROM bit of `I_STAT`.
    #[inline(always)]
    pub fn ack_all() {
        ack(0x1f);
    }

    #[inline(never)]
    pub fn drain() {
        index(0);
        let mut n = 0;
        while r8(CD_INDEX) & ST_RESPONSE != 0 && n < DRAIN_LIMIT {
            let _ = r8(CD_CMD);
            n += 1;
        }
    }

    pub fn irq_enable() -> u8 {
        index(0);
        r8(CD_REQ) & 0x1f
    }

    pub fn set_irq_enable(mask: u8) {
        index(1);
        w8(CD_PARAM, mask & 0x1f);
        index(0);
    }

    #[inline(always)]
    pub fn data_ready() -> bool {
        index(0);
        r8(CD_INDEX) & ST_DATA != 0
    }

    pub fn clear_data_request() {
        index(0);
        w8(CD_REQ, 0);
    }

    /// Wait outcomes.
    pub const MATCHED: u32 = 0;
    pub const CD_ERROR: u32 = 1;
    pub const TIMEOUT: u32 = 2;

    /// Wait up to `limit` clocks for `expected`, acknowledging (and for a stale DataReady
    /// draining) anything else on the way.
    #[inline(never)]
    pub fn wait(expected: u8, limit: u32) -> u32 {
        let mut e = Elapsed::start();
        loop {
            if let Some(hook) = st().idle {
                hook();
            }
            let f = flag();
            // Some drives raise the data FIFO before, or without, the DataReady flag.
            if f == expected || (expected == INT_DATA_READY && data_ready()) {
                return MATCHED;
            }
            if f == INT_ERROR {
                return CD_ERROR;
            }
            if f != 0 {
                drive::ack_unexpected(f);
            }
            if e.step(limit) {
                return TIMEOUT;
            }
        }
    }

    /// Send `command` with `params`, controller IRQs masked and every FIFO in a known state, and
    /// wait for its acknowledge. The mask and acknowledge order is the one proven on silicon.
    #[inline(never)]
    pub fn send(command: u8, params: &[u8]) -> u32 {
        send_collect(command, params, core::ptr::null_mut()) & 0xff
    }

    /// Empty the parameter FIFO, push the parameters and write the command byte; no wait (also
    /// the raw slot's op 1).
    #[inline(never)]
    pub fn dispatch(command: u8, params: &[u8]) -> u32 {
        index(1);
        w8(CD_REQ, 0x40);
        index(0);
        for &p in params {
            let mut spins = PARAM_POLL;
            while r8(CD_INDEX) & ST_PARAM_NOT_FULL == 0 {
                if spins == 0 {
                    return TIMEOUT;
                }
                spins -= 1;
            }
            w8(CD_PARAM, p);
        }
        w8(CD_CMD, command);
        MATCHED
    }

    /// Pop the response FIFO into `resp` (16 bytes at most); the length.
    pub fn collect(resp: *mut u8) -> u32 {
        index(0);
        let mut len = 0u32;
        while r8(CD_INDEX) & ST_RESPONSE != 0 && len < 16 {
            let b = r8(CD_CMD);
            if len == 0 {
                st().last_status = b as u32;
            }
            if !resp.is_null() {
                // SAFETY: the caller's 16-byte response buffer.
                unsafe { core::ptr::write_volatile(resp.add(len as usize), b) };
            }
            len += 1;
        }
        len
    }

    /// [`send`] for a raw command: its response is copied to `resp` too.
    #[inline(never)]
    pub fn send_collect(command: u8, params: &[u8], resp: *mut u8) -> u32 {
        let saved = irq_enable();
        set_irq_enable(0);
        ack_all();
        drain();
        if dispatch(command, params) != MATCHED {
            set_irq_enable(saved);
            return TIMEOUT;
        }
        let r = wait(INT_ACK, ACK_WAIT);
        match r {
            MATCHED => {
                let len = collect(resp);
                drain();
                ack(INT_ACK);
                set_irq_enable(saved);
                return MATCHED | (len << 8);
            }
            CD_ERROR => drive::ack_unexpected(INT_ERROR),
            _ => {}
        }
        set_irq_enable(saved);
        r
    }
}

/// Wait for the DMA channel with this CHCR; `false` when it had to be stopped. About 2 ms at the
/// slowest bus.
#[inline(never)]
fn channel_done(chcr: u32) -> bool {
    let mut spins = 0x1_0000u32;
    while r32(chcr) & CHCR_START != 0 {
        spins -= 1;
        if spins == 0 {
            w32(chcr, r32(chcr) & !CHCR_START);
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------------------------
// drive: the polled reader and its rules.

mod drive {
    use super::*;

    /// Take one sector into `dst`, by DMA where the bus allows it and by the CPU otherwise (into a
    /// register when `dst` is null), then carry `*hash` over it unless `hash` is null (a stream
    /// sector). `false` when the FIFO never filled or the DMA transfer never finished (the request is
    /// dropped, so a late sector cannot land in the next read).
    #[inline(never)]
    pub fn pop(dst: *mut u32, hash: *mut u32) -> bool {
        w8(CD_REQ, 0x80);
        let mut e = Elapsed::start();
        while !cmd::data_ready() {
            if e.step(FIFO_WAIT) {
                cmd::clear_data_request();
                return false;
            }
        }
        // A stale sector (null `dst`) is popped word by word into a register.
        let stored = !dst.is_null();
        if stored && dst as u32 & NOT_RAM == 0 && by_dma() {
            if !transfer(dst) {
                cmd::clear_data_request();
                return false;
            }
        } else {
            let mut at = dst;
            let end = dst.wrapping_add(SECTOR_WORDS as usize);
            while at != end {
                let b0 = r8(CD_PARAM) as u32;
                let b1 = r8(CD_PARAM) as u32;
                let b2 = r8(CD_PARAM) as u32;
                let b3 = r8(CD_PARAM) as u32;
                if stored {
                    let word = (b3 << 24) | (b2 << 16) | (b1 << 8) | b0;
                    // SAFETY: the caller's destination covers a whole sector.
                    unsafe { core::ptr::write_volatile(at, word) };
                }
                at = at.wrapping_add(1);
            }
        }
        if stored && !hash.is_null() {
            // SAFETY: a non-null `hash` is the caller's running checksum, and the sector at `dst`
            // was written above.
            unsafe { *hash = checksum(dst, *hash) };
        }
        true
    }

    /// Whether DMA channel 3 may take the sector: it has not failed before, and no channel runs
    /// that a console has not shown beside it (psx-io `cd::fetch`, hardware test 3.3: a drawing
    /// list to the GPU and blocks to sound memory are fine; the MDEC, an image upload and the
    /// rest leave the sector to the CPU).
    #[inline(always)]
    fn by_dma() -> bool {
        let quiet = |ch: u32, form: u32| {
            let control = r32(DMA_CHCR0 + ch * CHANNEL_STRIDE) & FORM;
            control & CHCR_START == 0 || control == form
        };
        let others = r32(DMA_CHCR0 + channel::MDEC_IN * CHANNEL_STRIDE)
            | r32(DMA_CHCR0 + channel::MDEC_OUT * CHANNEL_STRIDE)
            | r32(DMA_CHCR0 + channel::CD * CHANNEL_STRIDE)
            | r32(DMA_CHCR0 + channel::PIO * CHANNEL_STRIDE)
            | r32(DMA_CHCR0 + channel::OTC * CHANNEL_STRIDE);
        st().no_dma == 0
            && others & CHCR_START == 0
            && quiet(channel::GPU, CHCR_TO_DEVICE | CHCR_SYNC_LINKED | CHCR_START)
            && quiet(channel::SPU, CHCR_TO_DEVICE | CHCR_SYNC_BLOCK | CHCR_START)
    }

    /// The whole sector in one unchopped piece (a chopped CD transfer can latch busy for good).
    /// `false` when it never finished: it is stopped, and later sectors go by the CPU.
    #[inline(always)]
    fn transfer(dst: *mut u32) -> bool {
        const CD: u32 = DMA_CHCR0 + channel::CD * CHANNEL_STRIDE;
        w32(CD - psx_hw::dma::CHCR + psx_hw::dma::MADR, dst as u32);
        w32(CD - psx_hw::dma::CHCR + psx_hw::dma::BCR, SECTOR_WORDS);
        w32(CD, CHCR_START | psx_hw::dma::CHCR_TRIGGER);
        let done = channel_done(CD);
        st().no_dma = u8::from(!done);
        done
    }

    /// The word FNV `h` carried over the sector at `at`.
    ///
    /// # Safety
    /// `at` holds a sector.
    #[inline(always)]
    unsafe fn checksum(mut at: *const u32, mut h: u32) -> u32 {
        let end = at.wrapping_add(SECTOR_WORDS as usize);
        while at != end {
            // SAFETY: as the caller vouches.
            let x = h ^ unsafe { core::ptr::read_volatile(at) };
            at = at.wrapping_add(1);
            // The FNV prime as shifts and adds (0x0100_0193 = 2^24 + 2^8 + 2^7 + 2^4 + 2^1 + 1):
            // no `mult`, so no wait on `mflo`.
            // SAFETY: register arithmetic only.
            unsafe {
                core::arch::asm!(
                    ".set noat",
                    "sll {t}, {x}, 1",
                    "addu {s}, {x}, {t}",
                    "sll {t}, {x}, 4",
                    "addu {s}, {s}, {t}",
                    "sll {t}, {x}, 7",
                    "addu {s}, {s}, {t}",
                    "sll {t}, {x}, 8",
                    "addu {s}, {s}, {t}",
                    "sll {t}, {x}, 24",
                    "addu {s}, {s}, {t}",
                    ".set at",
                    x = in(reg) x, s = out(reg) h, t = out(reg) _,
                    options(pure, nomem, nostack)
                )
            };
        }
        h
    }

    /// Clear an IRQ nobody waited for. A stale DataReady has its sector drained first, or the
    /// FIFO stays occupied and later reads misalign. For [`INT_ERROR`] everything is cleared.
    #[inline(never)]
    pub fn ack_unexpected(f: u8) {
        if f == INT_DATA_READY {
            let _ = pop(core::ptr::null_mut(), core::ptr::null_mut());
        }
        cmd::drain();
        if f <= 4 {
            cmd::ack(f);
        } else {
            cmd::ack_all();
        }
    }

    /// SetMode with the speed of the read in flight, or a GetStat.
    #[inline(never)]
    pub fn ask(set_mode: bool) -> u32 {
        let command = if set_mode { CMD_SETMODE } else { CMD_GETSTAT };
        // GetStat takes no parameter byte.
        cmd::send(
            command,
            &core::slice::from_ref(&st().mode)[..usize::from(set_mode)],
        )
    }

    /// After a refused Pause: wait for the read's first sector, which ends its seek.
    pub fn wait_seek_end() {
        match cmd::wait(INT_DATA_READY, SEEK_END_WAIT) {
            cmd::MATCHED => ack_unexpected(INT_DATA_READY),
            cmd::CD_ERROR => ack_unexpected(INT_ERROR),
            _ => {}
        }
    }

    /// Pause the drive and return only once it has stopped: INT2, or failing that a status with
    /// no active bit. A refusal mid-seek waits the seek out and sends again.
    #[inline(never)]
    pub fn pause_proved() -> u32 {
        let mut attempt = 0;
        while attempt < PAUSE_ATTEMPTS {
            match cmd::send(CMD_PAUSE, &[]) {
                cmd::MATCHED => match cmd::wait(INT_COMPLETE, PAUSE_COMPLETE_WAIT) {
                    cmd::MATCHED => {
                        cmd::drain();
                        cmd::ack(INT_COMPLETE);
                        return code::OK;
                    }
                    cmd::CD_ERROR => {
                        ack_unexpected(INT_ERROR);
                    }
                    _ => {
                        let mut polls = 0;
                        while polls < STATUS_POLLS {
                            if ask(false) != cmd::MATCHED {
                                break;
                            }
                            if st().last_status as u8 & STAT_ACTIVE == 0 {
                                return code::OK;
                            }
                            polls += 1;
                        }
                        return code::PAUSE;
                    }
                },
                cmd::CD_ERROR => wait_seek_end(),
                _ => return code::NO_ANSWER,
            }
            attempt += 1;
        }
        code::PAUSE
    }

    /// The acknowledge-only stop, between chunks, at the end of a read and at `psx_core_pause`:
    /// Pause until the drive takes it (once more after a refusal mid-seek), without waiting for
    /// it to stop. Its proof is owed to the next use of the drive ([`settle`]), so the drive
    /// finishes stopping while the program works on what it read. `MATCHED` once acknowledged.
    #[inline(never)]
    pub fn stop() -> u32 {
        let mut r = cmd::send(CMD_PAUSE, &[]);
        if r == cmd::CD_ERROR {
            wait_seek_end();
            r = cmd::send(CMD_PAUSE, &[]);
        }
        cmd::ack_all();
        st().prepared = OWED;
        r
    }

    /// What proves the drive stopped when its proof is not already in ([`settle`]).
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum Probe {
        /// A GetStat, before any other command.
        Status,
        /// The read's own SetMode (it moves nothing; a read sends it anyway), with the controller
        /// taken for polled reads first: one command round trip less per read.
        ReadMode,
    }

    /// Prove the drive stopped before the core's own next command. On the first use, whatever
    /// the drive is doing (it is never assumed idle); after [`stop`], that Pause: by its
    /// second response if it has latched (no command), else the status in the probe's
    /// acknowledge and a proven Pause while the drive is still active. Never a blocking wait for
    /// that latched response: our own acknowledges, or a program's register-level driver, may
    /// have taken it. With [`Probe::ReadMode`] the controller is taken for polled reads first
    /// ([`prepare`]: `I_MASK` saved and VBlank-only, controller IRQs on) and the SetMode goes out
    /// in every case; its failure is the read's.
    #[inline(never)]
    pub fn settle(probe: Probe) -> u32 {
        let s = st();
        let read = probe == Probe::ReadMode;
        if read {
            enter_mask();
        }
        if s.prepared == PROVEN && !read {
            // Nothing to prove and nothing to send: the flags stay as they are (a program's own
            // driver may wait on one).
            return code::OK;
        }
        // Before anything is acknowledged: an owed Pause's latched second response is its proof.
        let proven = s.prepared == PROVEN || (s.prepared == OWED && cmd::flag() == INT_COMPLETE);
        if !proven {
            let mut n = 0;
            while n < 16 {
                let f = cmd::flag();
                if f == 0 {
                    break;
                }
                ack_unexpected(f);
                n += 1;
            }
        }
        // The latched second response's status byte too: nothing is left pending. A read takes
        // the controller's IRQs (`I_MASK` keeps the CD source out, so none is taken) and drops
        // whatever the previous tenant left in the data FIFO.
        cmd::drain();
        if read {
            cmd::set_irq_enable(0x1f);
        }
        cmd::ack_all();
        if read {
            cmd::clear_data_request();
        }
        if read || !proven {
            let mut r = ask(read);
            if r != cmd::MATCHED {
                // Refused (a drive mid-seek answers INT5) or unanswered: wait the seek out and ask
                // once more, as `pause_proved` does for its Pause.
                wait_seek_end();
                r = ask(read);
            }
            if r != cmd::MATCHED {
                // A read cannot start. A status probe proves nothing: the state stays as it was
                // (never PROVEN), so the core's next command probes again.
                return if read { code::NO_ANSWER } else { code::OK };
            }
            if s.last_status as u8 & STAT_ACTIVE != 0 {
                // Active, whatever the state said: a program's own commands (a player's ReadS,
                // its no-wait Pause) may have moved the drive since the core last proved it.
                let r = pause_proved();
                if r != code::OK {
                    cmd::ack_all();
                    return r;
                }
            }
        }
        s.prepared = PROVEN;
        code::OK
    }

    /// Take the controller for polled reads: the CD source out of `I_MASK` until [`release`],
    /// the drive proven stopped (its read's SetMode the probe), controller IRQs on, the data
    /// mode set.
    #[inline(always)]
    pub fn prepare() -> u32 {
        st().mode = MODE_DATA;
        settle(Probe::ReadMode)
    }

    /// Save `I_MASK` (once per read) and keep only VBlank while the drive is polled, as psx-io's
    /// reader does: a CD-ROM IRQ with no handler would otherwise storm.
    #[inline(never)]
    pub fn enter_mask() {
        let s = st();
        if s.mask_saved == 0 {
            s.saved_mask = r32(I_MASK);
            s.mask_saved = 1;
        }
        // DMA channel 3 on for the sectors, with no interrupt between the read and the write: a
        // VBlank handler enables the GPU's channel in the same register.
        w32(I_MASK, 0);
        w32(DPCR, r32(DPCR) | psx_hw::dma::dpcr_enable(channel::CD));
        w32(I_MASK, 1);
    }

    /// Give `I_MASK` back.
    pub fn release() {
        cmd::ack_all();
        let s = st();
        if s.mask_saved != 0 {
            w32(I_MASK, s.saved_mask);
            s.mask_saved = 0;
        }
    }

    /// How many `unit`s `rest` holds (fewer than 100 on any disc), taken out of `rest`, in BCD.
    /// Counted by subtraction: under 100 rounds, once per read start, and no divide code.
    #[inline(never)]
    fn take_bcd(rest: &mut u32, unit: u32) -> u8 {
        let mut n = 0;
        while *rest >= unit {
            *rest -= unit;
            n += 1;
            if n & 0xf == 10 {
                n += 6;
            }
        }
        n as u8
    }

    /// SetLoc, SeekL and its completion, SetMode, ReadN: the start the BIOS uses.
    #[inline(never)]
    pub fn start(lba: u32, implicit_seek: bool) -> bool {
        let mut abs = if lba & abi::READ_ABSOLUTE != 0 {
            lba & !abi::READ_ABSOLUTE
        } else {
            lba + st().lba_offset
        } + 150;
        let msf = [
            take_bcd(&mut abs, 75 * 60),
            take_bcd(&mut abs, 75),
            take_bcd(&mut abs, 1),
        ];
        if cmd::send(CMD_SETLOC, &msf) != cmd::MATCHED {
            return false;
        }
        if !implicit_seek {
            if cmd::send(CMD_SEEKL, &[]) != cmd::MATCHED {
                return false;
            }
            match cmd::wait(INT_COMPLETE, FIRST_SECTOR_WAIT) {
                cmd::MATCHED => cmd::ack(INT_COMPLETE),
                cmd::CD_ERROR => {
                    ack_unexpected(INT_ERROR);
                    return false;
                }
                _ => return false,
            }
            // The BIOS re-sends SetMode between the seek and ReadN; so does this.
            if ask(true) != cmd::MATCHED {
                return false;
            }
        }
        if cmd::send(CMD_READN, &[]) != cmd::MATCHED {
            return false;
        }
        cmd::set_irq_enable(0x1f);
        st().first_sector = 1;
        true
    }

    /// Wait for the next sector and pop it (`hash` as for [`pop`]): `code::OK`, or `code::READ`
    /// when it never came whole.
    #[inline(never)]
    pub fn sector(dst: *mut u32, hash: *mut u32) -> u32 {
        let s = st();
        let limit = if s.first_sector != 0 {
            FIRST_SECTOR_WAIT
        } else {
            NEXT_SECTOR_WAIT
        };
        s.first_sector = 0;
        if cmd::wait(INT_DATA_READY, limit) != cmd::MATCHED || !pop(dst, hash) {
            ack_unexpected(INT_ERROR);
            return code::READ;
        }
        cmd::drain();
        cmd::ack(INT_DATA_READY);
        code::OK
    }
}

// ---------------------------------------------------------------------------------------------
// read: the loop with retries.

mod read {
    use super::*;

    pub type Hook = Option<extern "C" fn(u32)>;

    /// Read `sectors` from member-relative `lba` into `dst` (null: discard), `CHUNK_SECTORS` per
    /// seek-first start, each chunk retried from a fresh start up to `DEFAULT_ATTEMPTS` times. The
    /// word FNV of everything read comes back in `hash`. Ends with an acknowledged Pause whose
    /// proof is owed to the next use of the drive (`drive::stop`).
    #[inline(never)]
    pub fn run(lba: u32, sectors: u32, dst: *mut u32, hook: Hook, hash: &mut u32) -> u32 {
        let r = drive::prepare();
        if r != code::OK {
            drive::release();
            return r;
        }
        let mut done = 0;
        let mut to = dst;
        let mut h = fnv::BASIS;
        let mut attempt = 0;
        while done < sectors {
            let end = sectors.min(done + CHUNK_SECTORS);
            let mut k = done;
            let mut at = to;
            let mut ch = h;
            let mut ok = drive::start(lba + done, false);
            while ok && k < end {
                ok = drive::sector(at, &mut ch) == code::OK;
                if ok {
                    if let Some(f) = hook {
                        f(k);
                    }
                    k += 1;
                    if !at.is_null() {
                        at = at.wrapping_add(SECTOR_WORDS as usize);
                    }
                }
            }
            if ok {
                done = end;
                to = at;
                h = ch;
                attempt = 0;
                // The proof of the last chunk's Pause waits for the next use of the drive. A Pause
                // that was not acknowledged is found there too (the drive is then still active).
                let _ = drive::stop();
            } else {
                // A fresh start for the retry: stop and prove it, then try the chunk again at the
                // other speed: a worn or dirty disc often reads at single speed. The rest of the
                // read stays at the speed that worked.
                let _ = drive::pause_proved();
                st().mode ^= MODE_DATA;
                attempt += 1;
                if attempt >= DEFAULT_ATTEMPTS {
                    drive::release();
                    return code::READ;
                }
            }
        }
        drive::release();
        *hash = h;
        code::OK
    }
}

// ---------------------------------------------------------------------------------------------
// switch.

mod switch {
    use super::*;

    /// The rows of scene `want` (or of image `want` with `by_image`) from the caller's RAM copy of
    /// the table. On success `img` holds the image index.
    #[inline(never)]
    pub fn rows(want: u32, by_image: u32, table: *const u32) -> u32 {
        let s = st();
        // Neither a switch nor a load while a stream client holds the drive.
        if s.client != 0 {
            return code::CLIENT;
        }
        // The table is the caller's: read once at boot into its own RAM (psx-core's
        // `read_table`), so a switch never seeks for it.
        if table.is_null() {
            return code::TABLE_MAGIC;
        }
        // SAFETY (every read below): the caller's copy of the table, word-aligned, holding the
        // header and every row it counts; row indices are checked against the header first.
        let word = |i: u32| unsafe { core::ptr::read_volatile(table.add(i as usize)) };
        let head = word(2);
        if word(0) != table::MAGIC[0]
            || word(1) != table::MAGIC[1]
            || head & 0xffff != table::VERSION
        {
            return code::TABLE_MAGIC;
        }
        let scenes = word(3) & 0xffff;
        if scenes > table::MAX_ROWS {
            return code::NO_ROW;
        }
        if s.carry_pending != 0 {
            // The boot program (image 0) is running since the BIOS: the overlays its exe carries
            // are in RAM too.
            s.carry_pending = 0;
            // Image row 0's word 5, inside the copy (every table has image 0).
            s.mask |=
                word(table::HEADER_WORDS + table::ROW_WORDS * scenes + table::I_EVICTS as u32);
        }
        let image = if by_image != 0 {
            want
        } else {
            // Scene rows are looked up by their id: a compact copy keeps only the scenes the
            // program reaches, in id order.
            let mut i = 0;
            loop {
                if i == scenes {
                    return code::NO_ROW;
                }
                let at = table::HEADER_WORDS + table::ROW_WORDS * i;
                // Row `i` of `scenes`, inside the copy. Its first four words are used: id, image
                // and flags; the entry PC; credit and block version; the images it needs.
                if word(at) & 0xffff == want {
                    // SAFETY: as above.
                    unsafe { copy_words(s.scene.as_mut_ptr(), table.add(at as usize), 4) };
                    break;
                }
                i += 1;
            }
            (s.scene[0] >> 16) & 0xff
        };
        if image >= head >> 16 || image >= table::MAX_IMAGES || scenes + image >= table::MAX_ROWS {
            return code::NO_ROW;
        }
        unsafe {
            copy_words(
                s.image.as_mut_ptr(),
                table.add((table::HEADER_WORDS + table::ROW_WORDS * (scenes + image)) as usize),
                8,
            )
        };
        s.img = image;
        code::OK
    }

    /// Copy `n` words.
    ///
    /// # Safety
    /// Both ranges valid for `n` words.
    #[inline(never)]
    pub unsafe fn copy_words(dst: *mut u32, src: *const u32, n: u32) {
        let mut i = 0;
        while i < n as usize {
            // SAFETY: as the caller vouches.
            unsafe { core::ptr::write_volatile(dst.add(i), core::ptr::read_volatile(src.add(i))) };
            i += 1;
        }
    }

    /// The image row's load range is whole sectors inside the program area.
    fn bounds_ok() -> bool {
        let im = &st().image;
        let (addr, size) = (im[table::I_ADDR], im[table::I_SIZE]);
        let end = addr.wrapping_add(size);
        addr >= 0x8001_0000 && size % 2048 == 0 && end <= abi::PAYLOAD_END && end >= addr
    }

    /// An overlay may be loaded now: it is one, its owner program is the one running, its range
    /// is sane and does not hold `caller` (the code that asked).
    fn overlay_ok(caller: u32) -> u32 {
        let s = st();
        let im = &s.image;
        let k = im[table::I_KIND];
        if k & 0xff != table::KIND_OVERLAY || !bounds_ok() {
            return code::BOUNDS;
        }
        if s.mask & (1 << ((k >> 16) & 0x1f)) == 0 {
            return code::NOT_LOADED;
        }
        if caller.wrapping_sub(im[table::I_ADDR]) < im[table::I_SIZE] {
            return code::BOUNDS;
        }
        code::OK
    }

    /// Read the image in the state's rows into its range unless its bit says it is there, check
    /// it, flush the I-cache and update the mask. The evicts word is applied after the image's
    /// own bit: a VOLATILE overlay (its owner also uses its range) lists itself, so its bit is
    /// never kept and every load reads it. What the load overwrites is marked gone before the
    /// first byte is read, so a load that fails leaves nothing marked loaded over its range.
    #[inline(never)]
    fn load_overlay() -> u32 {
        let s = st();
        let bit = 1 << s.img;
        if s.mask & bit != 0 {
            return code::OK;
        }
        let evicts = s.image[table::I_EVICTS];
        s.mask &= !evicts;
        let r = load_into(0);
        if r != code::OK {
            return r;
        }
        dma_settle();
        flush_icache();
        s.mask = (s.mask | bit) & !evicts;
        code::OK
    }

    /// Load every overlay whose bit is set in `needs` and clear in the loaded mask, in image order,
    /// `caller` the code that asked (0 for a switch, which never returns): the one load path of
    /// `psx_core_load_image` (one bit), `psx_core::link::require` and a scene's needed images.
    /// Each is refused (nothing of it read) when it has no row, is not an Overlay of the program
    /// that runs, or its range is bad or holds `caller`. The disc builder guarantees a scene's
    /// needed images are its program's Overlays and overlap neither each other nor its own image.
    /// A needed image may evict one another scene of the program needs (its evicts word): that is
    /// allowed, and the program keeps no handler or hook in an image a later load can overlap
    /// (CORE-ABI "landing fixes", S7).
    #[inline(never)]
    pub fn walk(mut needs: u32, table: *const u32, caller: u32) -> u32 {
        let mut i = 0;
        while needs != 0 {
            if needs & 1 != 0 {
                let mut r = rows(i, 1, table);
                if r == code::OK {
                    r = overlay_ok(caller);
                }
                if r == code::OK {
                    r = load_overlay();
                }
                if r != code::OK {
                    return r;
                }
            }
            needs >>= 1;
            i += 1;
        }
        code::OK
    }

    /// Read the image in the state's rows to its load address, `skip` sectors past its LBA (1 for
    /// a program's header), and check its checksum, the whole load retried up to the core-wide
    /// attempts.
    #[inline(never)]
    fn load_into(skip: u32) -> u32 {
        let im = st().image;
        let mut tries = 0;
        loop {
            let mut h = 0;
            let r = read::run(
                im[table::I_LBA] + skip,
                im[table::I_SIZE] / 2048,
                im[table::I_ADDR] as *mut u32,
                None,
                &mut h,
            );
            if r != code::OK {
                return r;
            }
            if h == im[table::I_FNV] {
                return code::OK;
            }
            tries += 1;
            if tries >= DEFAULT_ATTEMPTS {
                return code::PAYLOAD_FNV;
            }
        }
    }

    /// Between two tries of a load that has no program left to return an error to, for a lid that
    /// is open or a disc being wiped: ask for the status (which clears the mark a closed lid leaves),
    /// send the head to the start of the disc, stop it, and wait a moment. The picture is off
    /// meanwhile, so the last frame blinks while the disc does not read. Only the display bit is
    /// touched: the video memory is the program's.
    #[inline(never)]
    fn away() {
        w32(GP1, 0x0300_0001);
        let _ = drive::ask(false);
        let _ = drive::start(abi::READ_ABSOLUTE, false);
        let _ = drive::pause_proved();
        drive::wait_seek_end();
        w32(GP1, 0x0300_0000);
    }

    /// Let the DMA channels finish, aborting one that will not within the command wait.
    #[inline(never)]
    fn dma_settle() {
        let mut ch = DMA_CHCR0;
        while ch != DMA_CHCR0 + 7 * CHANNEL_STRIDE {
            let _ = channel_done(ch);
            ch += CHANNEL_STRIDE;
        }
    }

    /// Mask everything, let the DMA channels finish, silence the voices. No GP1(00h): the
    /// outgoing frame stays on screen.
    #[inline(never)]
    fn quiesce() {
        // SAFETY: SR is COP0 12; interrupts off, coprocessor 2 kept usable.
        unsafe {
            core::arch::asm!(".set noat", "mtc0 {0}, $12", "nop", "nop", ".set at", in(reg) 0x4000_0000u32)
        };
        w32(I_MASK, 0);
        w32(I_STAT, 0);
        dma_settle();
        w32(DICR, 0);
        // Key off all 24 voices: two 16-bit registers.
        w16(SPU_KEY_OFF, 0xffff);
        w16(SPU_KEY_OFF + 2, 0x00ff);
    }

    /// The checks of a switch, the rows read among them; nothing changed when it refuses.
    #[inline(never)]
    fn accept(id: u32, args: *const [u32; 4], table: *const u32) -> u32 {
        let s = st();
        let r = rows(id, 0, table);
        if r != code::OK {
            return r;
        }
        let k = s.image[table::I_KIND];
        if k & 0xff == table::KIND_PROGRAM {
            if s.scene[0] & table::SCENE_START != 0 {
                if s.image[table::I_CORE_HASH] != s.hash {
                    return code::CORE_HASH;
                }
                if !bounds_ok() {
                    return code::BOUNDS;
                }
            } else if s.mask & (1 << s.img) == 0 {
                return code::NOT_LOADED;
            }
        } else {
            // The switch never returns, so the caller's own range may be overwritten.
            let r = overlay_ok(0);
            if r != code::OK {
                return r;
            }
        }
        if !args.is_null() {
            // SAFETY: the caller's four words; copied before anything can overwrite them.
            s.args = unsafe { core::ptr::read_volatile(args) };
        } else {
            s.args = [0; 4];
        }
        code::OK
    }

    /// The whole switch, from the outgoing scene's call.
    #[inline(never)]
    pub fn begin(id: u32, args: *const [u32; 4], table: *const u32) -> u32 {
        let r = accept(id, args, table);
        if r != code::OK {
            return r;
        }
        let s = st();
        if s.image[table::I_KIND] & 0xff == table::KIND_PROGRAM
            && s.scene[0] & table::SCENE_START != 0
        {
            // A program switch. The hook is the outgoing program's code, about to be overwritten.
            s.idle = None;
            quiesce();
            // SAFETY: `land` never returns, takes no arguments and uses only the new stack.
            unsafe {
                core::arch::asm!(
                    ".set noat",
                    "move $sp, {sp}",
                    "j {land}",
                    "nop",
                    sp = in(reg) abi::STACK_INIT,
                    land = sym land,
                    options(noreturn)
                )
            }
        }
        // An in-program entry: an overlay (read first unless it is in RAM) or a scene of the
        // program that is running, then every image the scene needs. Only adds: nothing is
        // discarded but what a load's evicts word names. A failed load has overwritten RAM: no
        // way back, so the loads keep trying and only a table that makes no sense is fatal.
        loop {
            // The image in the rows: the scene's own, or the needed one that failed to load.
            let mut r = load_overlay();
            if r == code::OK {
                r = walk(s.scene[table::S_NEEDS], table, 0);
            }
            match r {
                code::OK => enter(block::FLAG_IN_PROGRAM),
                code::READ | code::PAUSE | code::NO_ANSWER | code::PAYLOAD_FNV => away(),
                _ => fatal_screen(r),
            }
        }
    }

    /// Write the block for the scene in the state's rows and jump to its entry.
    fn enter(flag: u32) -> ! {
        let s = st();
        let id = s.scene[0] & 0xffff;
        let previous = s.current;
        s.current = id;
        s.switches += 1;
        write_block(id, previous, s.flags | flag);
        // SAFETY: the scene's code is in place, checked and the I-cache flushed; the registers
        // are the documented entry state of a scene (psx-scene-abi).
        unsafe {
            core::arch::asm!(
                ".set noat",
                "move $gp, $zero",
                "move $sp, {sp}",
                "move $fp, $zero",
                "jr {pc}",
                "nop",
                sp = in(reg) abi::STACK_INIT,
                pc = in(reg) s.scene[table::S_ENTRY],
                in("$4") abi::PSXD,
                in("$5") s.lba_offset,
                in("$6") s.cdda_base,
                in("$7") block::ADDR,
                options(noreturn)
            )
        }
    }

    /// Load a program, check, hand over. Runs on the switch stack.
    #[inline(never)]
    extern "C" fn land() -> ! {
        let s = st();
        while load_into(1) != code::OK {
            away();
        }
        // Channel 3 took the sectors: every channel is off again for the incoming program.
        w32(DPCR, psx_hw::dma::DPCR_ENTRY);
        // A program is entered with the drive proven stopped (CORE-ABI 3.3).
        while drive::settle(drive::Probe::Status) != code::OK {}
        flush_icache();
        // The incoming program's disc bases: its member's, relative to where the table was read.
        s.lba_offset += s.image[table::I_BASE];
        s.cdda_base += s.image[table::I_KIND] >> 24;
        s.flags = u32::from(s.lba_offset != 0) * block::FLAG_NESTED;
        // The program and the overlays its own exe carries (its row's word 5).
        s.mask = (1 << s.img) | s.image[table::I_EVICTS];
        // Across tables (a launcher's member) the scene ids are the outer table's: the block says
        // so with the current scene NO_SCENE, and the member takes its own table's boot scene.
        if s.image[table::I_BASE] != 0 {
            s.scene[0] |= 0xffff;
        }
        enter(block::FLAG_CORE_ENTRY)
    }
}

// ---------------------------------------------------------------------------------------------
// The handoff block.

#[inline(never)]
fn write_block(current: u32, previous: u32, flags: u32) {
    let s = st();
    s.scenes = current | (previous << 16);
    s.block_flags = flags;
    block32(block::OFF_NOT_MAGIC, 0);
    block32(block::OFF_MAGIC, block::MAGIC);
    block32(block::OFF_VERSION, block::VERSION | (block::BYTES << 16));
    // SAFETY: the ten State words from `hash` mirror the block's 0x08..0x30 (repr(C), in order).
    unsafe {
        switch::copy_words(
            (block::ADDR + block::OFF_CORE_HASH) as *mut u32,
            core::ptr::addr_of!(s.hash),
            10,
        )
    };
    block32(block::OFF_MASK, s.mask);
    block32(block::OFF_NOT_MAGIC, !block::MAGIC);
}

// ---------------------------------------------------------------------------------------------
// I-cache.

/// Invalidate every I-cache line. Runs uncached (KSEG1), interrupts already off, DMA idle.
#[inline(never)]
fn flush_icache() {
    // SAFETY: the sequence of psx-rt's `__psx_rt_flush_i_cache`: isolate the cache, zero every
    // line tag, restore; only caller-saved registers, no stack.
    unsafe {
        core::arch::asm!(
            ".set noreorder",
            "la    $t0, 1f",
            "lui   $t1, 0xA000",
            "or    $t0, $t0, $t1",
            "jr    $t0",
            "nop",
            "1:",
            "mfc0  $t2, $12",
            "lui   $t3, 0xFFFE",
            "mtc0  $zero, $12",
            "li    $t4, 0x00000804",
            "sw    $t4, 0x130($t3)",
            "lui   $t4, 0x0001",
            "mtc0  $t4, $12",
            "nop",
            "nop",
            "move  $t5, $zero",
            "li    $t6, 0x1000",
            "2:",
            "addiu $t5, $t5, 16",
            "bne   $t5, $t6, 2b",
            "sw    $zero, -16($t5)",
            "mtc0  $zero, $12",
            "nop",
            "nop",
            "li    $t4, 0x0001E988",
            "sw    $t4, 0x130($t3)",
            "mtc0  $t2, $12",
            "nop",
            ".set reorder",
            out("$8") _, out("$9") _, out("$10") _, out("$11") _, out("$12") _, out("$13") _, out("$14") _,
        )
    }
}

// ---------------------------------------------------------------------------------------------
// fatal.

#[inline(never)]
fn fatal_screen(stage: u32) -> ! {
    // SAFETY: interrupts off before the screen is touched.
    unsafe { core::arch::asm!("mtc0 $zero, $12", "nop", "nop") };
    psx_core::fatal::paint(stage);
    loop {
        core::hint::spin_loop();
    }
}

// ---------------------------------------------------------------------------------------------
// Entries (jump table targets).

#[no_mangle]
extern "C" fn __psx_core_attach_impl(a0: u32, a1: u32, a2: u32, hash: u32) {
    let s = st();
    if s.hash != 0 {
        // A core entry: `__core_boot` routes one here only when the block the switch wrote is
        // valid (otherwise it is a cold entry and the statics are zeroed).
        return;
    }
    s.hash = hash;
    // The boot program is image 0 of its table; what its exe carries is added at the first table.
    s.mask = 1;
    s.carry_pending = 1;
    if a0 == abi::PSXD {
        s.lba_offset = a1;
        s.cdda_base = a2;
        s.flags = u32::from(a1 != 0) * block::FLAG_NESTED;
    }
    write_block(0, block::NO_SCENE, s.flags);
}

#[no_mangle]
extern "C" fn __psx_core_switch_impl(scene: u32, args: *const [u32; 4], table: *const u32) -> u32 {
    switch::begin(scene, args, table)
}

#[no_mangle]
extern "C" fn __psx_core_load_image_impl(image: u32, table: *const u32) -> u32 {
    // The slot is a plain `j`, so `$ra` is still the caller's return address: the load refuses
    // to overwrite the code it would return to.
    let caller: u32;
    // SAFETY: a register move.
    unsafe {
        core::arch::asm!("move {0}, $ra", out(reg) caller, options(nomem, nostack, preserves_flags))
    };
    if image >= table::MAX_IMAGES {
        return code::NO_ROW;
    }
    switch::walk(1 << image, table, caller)
}

#[no_mangle]
extern "C" fn __psx_core_read_impl(lba: u32, sectors: u32, dst: *mut u32, hook: read::Hook) -> u32 {
    if st().client != 0 {
        return code::CLIENT;
    }
    let mut h = 0;
    read::run(lba, sectors, dst, hook, &mut h)
}

#[no_mangle]
extern "C" fn __psx_core_pause_impl() -> u32 {
    drive::enter_mask();
    // The previous Pause (or whatever the drive does) is proven before this one is sent; this one
    // is only acknowledged, its proof owed to the next use of the drive.
    let mut r = drive::settle(drive::Probe::Status);
    if r == code::OK && drive::stop() != cmd::MATCHED {
        r = code::NO_ANSWER;
    }
    drive::release();
    r
}

#[no_mangle]
extern "C" fn __psx_core_stream_open_impl(lba: u32, flags: u32) -> u32 {
    let r = drive::prepare();
    if r != code::OK {
        drive::release();
        return r;
    }
    // The core-wide retry policy, as a blocking read's: a start that fails is retried from a
    // proven Pause, three times in all.
    let mut attempt = 0;
    while attempt < DEFAULT_ATTEMPTS {
        if drive::start(lba, flags & abi::STREAM_IMPLICIT_SEEK != 0) {
            return code::OK;
        }
        let _ = drive::pause_proved();
        attempt += 1;
    }
    drive::release();
    code::READ
}

#[no_mangle]
extern "C" fn __psx_core_stream_sector_impl(dst: *mut u32) -> u32 {
    // No checksum: the stream client checks its own data, the shape of psx-io's reader.
    drive::sector(dst, core::ptr::null_mut())
}

/// The CD command slot for a game's own driver (HL's XA player): op 0 only, a command and the
/// core's bounded wait for its acknowledge. `b` = n | command << 8, the n parameter bytes (16 at
/// most) at `a`; the response (16 bytes at most) copied to `c`, or discarded when `c` is null.
/// Returns the outcome (0 acknowledged, 1 INT5, 2 timeout) | length << 8. The register-level ops
/// (1 to 6: no-wait command, flag, acknowledge, mixer, IRQ enables, response) hold no core state
/// and live in the program (psx-io's `core-cd`); any op but 0 returns `u32::MAX`.
#[no_mangle]
extern "C" fn __psx_core_cd_impl(op: u32, a: u32, b: u32, c: *mut u8) -> u32 {
    if op != 0 {
        return u32::MAX;
    }
    // A short command a program sends from play: its waits never call the idle hook, so the
    // program's own loop alone decides what runs between its frames (and the slot's stack depth
    // is its own, with no hook on top).
    let s = st();
    let hook = s.idle.take();
    // The drive is proven stopped before any command the core sends, this one included (with
    // the caller's `I_MASK`, as the command itself: no CD-ROM IRQ handler is installed).
    let _ = drive::settle(drive::Probe::Status);
    let params = if a == 0 || b & 0xff == 0 {
        &[][..]
    } else {
        // SAFETY: the caller's `b` parameter bytes at `a`.
        unsafe { core::slice::from_raw_parts(a as *const u8, (b & 0xff).min(16) as usize) }
    };
    let r = cmd::send_collect((b >> 8) as u8, params, c);
    s.idle = hook;
    r
}

#[no_mangle]
extern "C" fn __psx_core_set_idle_hook_impl(hook: Option<extern "C" fn()>) {
    st().idle = hook;
}

#[no_mangle]
extern "C" fn __psx_core_client_attach_impl() -> u32 {
    let s = st();
    let held = s.client;
    s.client = 1;
    // `client` is 0 or 1: CLIENT when it was held, OK when it was free.
    code::CLIENT & held.wrapping_neg()
}

#[no_mangle]
extern "C" fn __psx_core_client_detach_impl() {
    let s = st();
    s.client = 0;
    // The client drove the drive by itself: proven again before the core's next command.
    s.prepared = UNKNOWN;
}

#[no_mangle]
extern "C" fn __psx_core_fatal_impl(stage: u32) -> ! {
    fatal_screen(stage)
}

/// The program drove the drive itself: nothing is known of it until it is proven again.
#[no_mangle]
extern "C" fn __psx_core_release_impl() {
    st().prepared = UNKNOWN;
}

core::arch::global_asm!(
    ".section .text.__psx_core_table,\"ax\",@progbits",
    ".globl __psx_core_table",
    ".set noreorder",
    "__psx_core_table:",
    "j __psx_core_attach_impl",
    "nop",
    "j __psx_core_switch_impl",
    "nop",
    "j __psx_core_read_impl",
    "nop",
    "j __psx_core_pause_impl",
    "nop",
    "j __psx_core_client_attach_impl",
    "nop",
    "j __psx_core_client_detach_impl",
    "nop",
    "j __psx_core_fatal_impl",
    "nop",
    "j __psx_core_release_impl",
    "nop",
    "j __psx_core_stream_open_impl",
    "nop",
    "j __psx_core_stream_sector_impl",
    "nop",
    "j __psx_core_cd_impl",
    "nop",
    "j __psx_core_set_idle_hook_impl",
    "nop",
    "j __psx_core_load_image_impl",
    "nop",
    // The slot count (psx-scene-abi `slot::TABLE_WORD`).
    ".word 13",
    ".set reorder",
);

#[cfg(feature = "alt")]
#[used]
#[no_mangle]
static __PSX_CORE_ALT: u32 = 0xa17c_0de5;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    fatal_screen(0xff)
}
