//! Interrupt-serviced drain of a polled read.
//!
//! The polled [`SectorReader`](psx_io::cd::reader::SectorReader) starts a read
//! (Setloc, ReadN) and then has to look at the controller every few
//! milliseconds: the drive delivers a sector every 6.7 ms at double speed, keeps
//! only a few, and hands over the newest when software is late. A frame loop that
//! looks once per frame, and frames take 50 ms to 200 ms on a busy scene, loses
//! most of a read that way.
//!
//! This module is the cheap fix for a program that already loads with the polled
//! reader and wants one read to proceed while the frame loop runs: it takes over
//! only the *popping*. The caller starts the read the way it always did
//! (`prepare`, `start_read`), calls [`start`], and the CD interrupt handler pops
//! each sector straight into the destination as it arrives. The caller looks at
//! [`poll`] once a frame, and when it says [`DrainState::Done`] ends the read the
//! way it always did (`stop`), with the polled reader's Pause protocol, which has
//! been proved on a console. Nothing else about the drive changes.
//!
//! It is small on purpose, because the programs it is for are tight on RAM: no
//! command state machine, no queue, no token. The handler and its registration
//! come to well under 1 KB. The full transport in the crate
//! root ([`install`](crate::install), [`submit`](crate::submit)) owns the whole
//! drive, commands included, and is the one to use when every read can go
//! through it. Do not use both in one program at the same time: each registers
//! for the CD source and the second would replace the first.
//!
//! # What the program has to hold to
//!
//! - From [`start`] until [`poll`] reports something other than
//!   [`DrainState::Running`], or [`cancel`], nothing else touches the CD
//!   controller: no polled command, no polled read.
//! - The destination is not read or written by anything else until then.
//! - After `Done` or `Failed` the program ends the read with the polled
//!   reader's `stop` and calls [`cancel`] (or [`start`] again).
//! - [`start`] installs psx-rt's handler if it is not in the vector.

use core::cell::UnsafeCell;
use psx_hw::cd::{index_status, irq as flag};
use psx_hw::irq::source;
use psx_io::irq;
use psx_io::periph::Cd;

use crate::request::{Request, SECTOR_WORDS};

/// CD interrupt source bit in `I_STAT` and `I_MASK`.
const CD_BIT: u32 = 1 << source::CDROM;
/// Status reads to wait for the data FIFO to fill after a sector interrupt.
const FIFO_POLLS: u32 = 256;
/// VBlanks without a stored sector after which [`poll`] looks for an interrupt flag the
/// handler never ran for. The engine's value ([`crate::LOST_INTERRUPT_VBLANKS`]).
pub const LOST_INTERRUPT_VBLANKS: u32 = crate::engine::LOST_INTERRUPT_VBLANKS;
/// Bytes of the private stack the handler runs on: the dispatcher's, shared with
/// every other handler. The handler is a flat loop with a small frame: its
/// deepest path in `hello-cddrain` is 64 bytes by `stack-guard`'s walk, and the
/// deepest call measured used 112 (Half-Life, five weapon switches in the
/// emulator, before sectors were fetched by DMA). The dispatcher's saved context
/// takes 112 more.
pub const DRAIN_STACK_BYTES: usize = psx_rt::dispatch::STACK_BYTES;

/// Where a drain stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DrainState {
    /// Nothing was started, or the last drain was cancelled.
    Idle,
    /// Sectors are arriving; `received` have been stored.
    Running {
        /// Sectors stored so far.
        received: u32,
    },
    /// Every sector landed. End the read with the polled reader's `stop`.
    Done,
    /// The drain gave up; end the read with the polled reader's `stop`.
    Failed(DrainFailure),
}

/// Why a drain gave up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DrainFailure {
    /// The drive answered with an error (INT5).
    Drive {
        /// Status byte of the error response.
        status: u8,
        /// Error code byte.
        code: u8,
    },
    /// The data FIFO never filled after a sector interrupt.
    DataNotReady,
    /// No sector arrived for the timeout given to [`start`].
    Watchdog,
}

const IDLE: u32 = 0;
const RUNNING: u32 = 1;
const DONE: u32 = 2;
const FAILED: u32 = 3;
/// `Drive` failure codes are `0x0500_0000 | status << 8 | code`.
const FAIL_DRIVE: u32 = 0x0500_0000;
const FAIL_DATA_NOT_READY: u32 = 0xfa00_0000;
const FAIL_WATCHDOG: u32 = 0xff00_0000;

struct Drain {
    destination: *mut u32,
    request: Request,
    received: u32,
    state: u32,
    error: u32,
    /// VBlank count at the last progress (start or a stored sector).
    stamp: u32,
    timeout: u32,
    /// Interrupts [`poll`] found waiting in the controller that the CPU never saw.
    lost: u32,
}

struct Global(UnsafeCell<Drain>);

// SAFETY: reached from one CPU only, from the foreground with the CD source
// closed or from the interrupt handler, never both at once.
unsafe impl Sync for Global {}

// SAFETY: a placeholder that is never read while `state` is `IDLE`; `start` replaces it.
const NO_REQUEST: Request = unsafe { Request::new_raw(0, 0, core::ptr::null_mut()) };

static DRAIN: Global = Global(UnsafeCell::new(Drain {
    destination: core::ptr::null_mut(),
    request: NO_REQUEST,
    received: 0,
    state: IDLE,
    error: 0,
    stamp: 0,
    timeout: 0,
    lost: 0,
}));

// ------------------------------------------------------------------ handler

/// The dispatcher's handler for the CD source (`psx_rt::dispatch`): runs on its
/// stack with CPU interrupts off.
fn on_cd_interrupt() {
    // SAFETY: exception entry masks CPU interrupts, and every foreground access
    // closes the CD source before it takes its reference, so this is the only
    // live reference to the drain.
    let drain = unsafe { &mut *DRAIN.0.get() };
    let mut cd = token();
    let code = cd.irq_flag_value();
    handle(drain, &mut cd, code);
}

/// Act on the controller's interrupt `code`: from the handler, or from [`poll`] when the
/// controller holds a flag the handler never ran for.
fn handle(drain: &mut Drain, cd: &mut Cd, code: u8) {
    if code == flag::DATA_READY {
        take_sector(drain, cd);
    } else if code == flag::ERROR {
        let status = cd.read_response_byte();
        let detail = cd.read_response_byte();
        cd.discard_response();
        cd.acknowledge_irq(flag::ACK_ALL);
        fail(
            drain,
            FAIL_DRIVE | u32::from(status) << 8 | u32::from(detail),
        );
    } else if code != 0 {
        // The acknowledge or completion of an earlier command arriving late:
        // nothing to do with the sectors, so answer it and move on.
        cd.discard_response();
        cd.acknowledge_irq(code);
    }
}

/// Pop the sector the interrupt announced and store it. Past the last one the
/// drive is still reading until the caller's Pause lands, so the extra sectors
/// are popped and dropped to keep the controller moving.
fn take_sector(drain: &mut Drain, cd: &mut Cd) {
    let wanted = drain.state == RUNNING && drain.received < drain.request.sectors();
    let (destination, words) = if wanted {
        let at = drain
            .destination
            .wrapping_add(drain.received as usize * SECTOR_WORDS as usize);
        (at, drain.request.store_words(drain.received))
    } else {
        (core::ptr::null_mut(), 0)
    };
    // SAFETY: `destination` is the sector's slot in the buffer `start` was given
    // (valid for `words` words by its contract), and unused when `words` is 0.
    if !unsafe { pop_sector(cd, destination, words) } {
        cd.discard_response();
        cd.acknowledge_irq(flag::ACK_ALL);
        fail(drain, FAIL_DATA_NOT_READY);
        return;
    }
    cd.discard_response();
    cd.acknowledge_irq(flag::DATA_READY);
    if wanted {
        drain.received += 1;
        drain.stamp = psx_rt::interrupts::vblank_count();
        if drain.received == drain.request.sectors() {
            drain.state = DONE;
            close_source();
        }
    }
}

fn fail(drain: &mut Drain, error: u32) {
    if drain.state == RUNNING {
        drain.state = FAILED;
        drain.error = error;
    }
    close_source();
}

/// Pop one sector's 2048 bytes from the data FIFO as 512 little-endian words,
/// storing the first `store_words` of them at `destination` and dropping the
/// rest. `false` when the FIFO never fills.
///
/// # Safety
///
/// `destination` must be valid for `store_words` word writes.
unsafe fn pop_sector(cd: &mut Cd, destination: *mut u32, store_words: usize) -> bool {
    cd.request_data();
    let mut ready = false;
    for _ in 0..FIFO_POLLS {
        if cd.status_register() & index_status::DATA_FIFO_NOT_EMPTY != 0 {
            ready = true;
            break;
        }
    }
    if !ready {
        return false;
    }
    // SAFETY: the caller's contract.
    unsafe { cd.fetch_sector(destination, store_words) }
}

/// The controller token. The drain only runs while the caller has handed the
/// controller over, which is what [`start`] documents.
fn token() -> Cd {
    // SAFETY: a token is a logic guard (see `psx_io::periph`); the caller of
    // `start` keeps every other user away while a drain runs.
    unsafe { Cd::steal() }
}

// ------------------------------------------------------------- the source

/// Stop the CD source reaching the CPU and unregister the handler, so code that
/// opens it itself (the polled reader) has its strays acknowledged by psx-rt as
/// before.
fn close_source() {
    irq::set_mask(irq::mask() & !CD_BIT);
    psx_rt::dispatch::detach(psx_rt::dispatch::Source::Cdrom);
}

/// Run `f` on the drain with the CD source masked, then let it through again if
/// the drain is still running, with the handler registered while it is; once
/// the drain stops, the handler is unregistered. The registration changes only
/// when the drain starts or stops, not around every call (a `poll` loop would
/// pay for two registrations a round).
fn with_drain<R>(f: impl FnOnce(&mut Drain) -> R) -> R {
    irq::set_mask(irq::mask() & !CD_BIT);
    // SAFETY: the source is masked, so the handler (the only other user) cannot
    // run until it is let through below, and the CPU has one thread of control.
    let drain = unsafe { &mut *DRAIN.0.get() };
    let result = f(drain);
    let registered = psx_rt::dispatch::registered_sources() & CD_BIT != 0;
    if drain.state == RUNNING {
        if !registered {
            psx_rt::dispatch::attach(psx_rt::dispatch::Source::Cdrom, on_cd_interrupt);
        }
        irq::set_mask(irq::mask() | CD_BIT);
    } else if registered {
        psx_rt::dispatch::detach(psx_rt::dispatch::Source::Cdrom);
    }
    result
}

// ------------------------------------------------------------- the foreground

/// Hand the sectors of a read the caller has just started to the CD interrupt
/// handler.
///
/// Call it right after `SectorReader::start_read` (or any polled start of a
/// ReadN stream) returned `true`. `sectors` sectors are stored back to back at
/// `destination`; with `byte_len` between `(sectors - 1) * 2048 + 1` and
/// `sectors * 2048` only that many bytes are written (rounded up to a word), so
/// a transfer never writes past a chunk that does not end on a sector boundary.
/// With `timeout_vblanks` VBlanks passing without a sector the drain fails
/// ([`DrainFailure::Watchdog`]).
///
/// Returns `false`, starting nothing, if the arguments are empty or
/// misaligned.
///
/// # Safety
///
/// `destination` must be word-aligned and valid for writes of the bytes above,
/// and nothing else may read or write them until the drain has finished or been
/// cancelled. The caller must hold to the rules in the module documentation:
/// the controller is the drain's until then.
pub unsafe fn start(
    destination: *mut u32,
    sectors: u32,
    byte_len: u32,
    timeout_vblanks: u32,
) -> bool {
    if destination.is_null() || destination.align_offset(4) != 0 || sectors == 0 {
        return false;
    }
    if !psx_rt::interrupts::is_stack_safe_handler_installed() {
        psx_rt::interrupts::install_vblank_counter();
    }
    // SAFETY: the caller vouches for `destination` and `sectors`.
    let request = unsafe { Request::new_raw(0, sectors, destination) }.with_byte_len(byte_len);
    close_source();
    // The read was started by polled code: anything it left pending on the
    // CPU side must not look like a sector of ours.
    irq::acknowledge(CD_BIT);
    with_drain(|drain| {
        *drain = Drain {
            destination,
            request,
            received: 0,
            state: RUNNING,
            error: 0,
            stamp: psx_rt::interrupts::vblank_count(),
            timeout: timeout_vblanks,
            lost: drain.lost,
        };
    });
    true
}

/// Where the drain is. Also runs the no-progress check: a drain that has
/// stored nothing for the `timeout_vblanks` given to [`start`] fails.
///
/// When nothing has landed for [`LOST_INTERRUPT_VBLANKS`] and the controller holds an
/// interrupt flag, the sector (or error) is taken here as the handler would have: an
/// interrupt edge that never reached the CPU no longer stalls the read until the watchdog
/// (see [`lost_interrupts`]).
#[must_use]
pub fn poll() -> DrainState {
    with_drain(|drain| {
        let quiet = psx_rt::interrupts::vblank_count().wrapping_sub(drain.stamp);
        if drain.state == RUNNING && quiet >= LOST_INTERRUPT_VBLANKS {
            let mut cd = token();
            let code = cd.irq_flag_value();
            if code != 0 {
                // With its I_STAT bit set the interrupt is only masked by this very call.
                if irq::pending() & CD_BIT == 0 {
                    drain.lost = drain.lost.wrapping_add(1);
                }
                handle(drain, &mut cd, code);
            }
        }
        if drain.state == RUNNING
            && psx_rt::interrupts::vblank_count().wrapping_sub(drain.stamp) > drain.timeout
        {
            drain.state = FAILED;
            drain.error = FAIL_WATCHDOG;
        }
        match drain.state {
            RUNNING => DrainState::Running {
                received: drain.received,
            },
            DONE => DrainState::Done,
            FAILED => DrainState::Failed(decode(drain.error)),
            _ => DrainState::Idle,
        }
    })
}

/// Interrupts [`poll`] has found waiting in the controller with nothing pending on the CPU
/// for them, since power-on. Zero on a healthy console; a count that climbs means CD interrupt
/// edges are being lost between the controller and the CPU.
#[must_use]
pub fn lost_interrupts() -> u32 {
    with_drain(|drain| drain.lost)
}

/// End the drain: the CD source is closed and the state goes back to
/// [`DrainState::Idle`]. Call it after `Done` or `Failed`, or to give up on a
/// running one. It does not touch the drive: the caller ends the read with the
/// polled reader's `stop`.
pub fn cancel() {
    close_source();
    // SAFETY: the source is closed, as in `with_drain`.
    let drain = unsafe { &mut *DRAIN.0.get() };
    drain.state = IDLE;
}

fn decode(error: u32) -> DrainFailure {
    match error >> 24 {
        0x05 => DrainFailure::Drive {
            status: (error >> 8) as u8,
            code: error as u8,
        },
        0xfa => DrainFailure::DataNotReady,
        _ => DrainFailure::Watchdog,
    }
}

/// Bytes of the dispatcher's stack never touched since
/// `psx_rt::dispatch::paint_stack`, which a measuring program calls once before
/// [`start`].
#[must_use]
pub fn stack_unused_bytes() -> usize {
    psx_rt::dispatch::stack_unused_bytes()
}
