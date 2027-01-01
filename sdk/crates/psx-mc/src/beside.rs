// SPDX-License-Identifier: GPL-2.0-or-later
//! One card frame moved beside the program, a byte at a time (feature `hw`).
//!
//! [`HardwareCard`](crate::HardwareCard) moves a frame in one call: 140 byte
//! exchanges, each waited for. Hardware test 3.2 timed a read attempt at 130
//! lines in slot 1 and 149 in slot 2 (records `0xA35`, `0xA3D`), half a video
//! field the program spends spinning. A [`FrameTransfer`] keeps the same
//! protocol as a state machine instead. [`service`](FrameTransfer::service)
//! looks at the port once, does whatever is ready (take a reply, clear an
//! `/ACK`, send the next byte) and returns; it never waits. Call it from
//! wherever the program has time:
//!
//! * from an interrupt that comes about once a line (Cortex Ignition drives it
//!   from root counter 1 at its HBlank target), so the frame takes about as
//!   many lines as the blocking call and the program loses only the
//!   interrupt's own cost;
//! * or from the main loop with [`pump`](FrameTransfer::pump), which services
//!   it for at most a given number of clocks and returns, so a frame spreads
//!   over several pictures and each picture gives up a known slice.
//!
//! A [`CardJob`](crate::CardJob) runs a whole save, format or delete on one with
//! [`CardJob::step_beside`](crate::CardJob::step_beside).
//!
//! # Time limits
//!
//! Every wait (the reply to a byte, its `/ACK`, the `/ACK` letting go, the port
//! taking a byte) ends in an error after [`Patience`]: video fields counted on
//! the VBlank count the caller passes, and system clocks counted on the port's
//! clock between calls. It is never counted in calls or spins, so it cannot run
//! out early however often the program calls. That is the mistake test 3.2
//! made with its own card read: it gave up at the seventh and eighth byte
//! (`0xA32`, `0xA33`) after a fixed number of status reads, where the pad was
//! measured to accept pauses of up to 60 lines between bytes (`0x1C50` to
//! `0x1C55`). The default is far longer than both. Either clock alone ends a
//! wait, so one that stands still (no VBlank handler, say) cannot make it
//! endless; only both standing still could.
//!
//! # Not proven on a console
//!
//! Only the emulator has run this. Hardware test 3.2 measured pauses between
//! bytes on a pad, up to 60 lines, never on a card. [`pump`](FrameTransfer::pump)
//! from a main loop leaves the card selected and unclocked for the rest of the
//! picture, some 240 lines, and whether a real card accepts that is unknown. Nor
//! has a frame driven a byte a line from an interrupt been checked on one. Until
//! a console has shown both, verify every write (`step_beside` with `verify`) and
//! keep the blocking path as the fallback.
//!
//! # Sharing the port
//!
//! The pads hang on the same wires. While a frame runs the card's slot is
//! selected, so no pad may be polled until [`is_running`](FrameTransfer::is_running)
//! is false; [`cancel`](FrameTransfer::cancel) frees the port at once when the
//! program can't wait. A frame starts by leaving `/CS` high for
//! [`PAD_CS_HIGH_CYCLES`] (consoles have missed a device selected right after
//! another), so it can start straight after a pad poll. The program owes the
//! same gap between the end of a frame and its next pad poll: start a frame
//! right after the pads are read and it is long over by the next poll.
//!
//! # From an interrupt
//!
//! `service` must never run at the same time as any other method. A program
//! that calls it from an interrupt keeps that interrupt masked while the main
//! loop calls anything else (start, take, cancel).

use crate::hardware::{Slot, TransportFault, TransportTrace};
use crate::{Error, Result, FRAME_COUNT, FRAME_SIZE};
use psx_hw::sio::sio0;
use psx_io::controller_port::{Transport, PAD_CS_HIGH_CYCLES, PAD_SETUP_CYCLES};

/// System clocks between `/CS` asserting and the first byte: the pad's measured
/// setup time ([`PAD_SETUP_CYCLES`]), which is also about what the blocking
/// card path's 1,024 setup spins take on a console.
pub const CARD_SETUP_CYCLES: u16 = PAD_SETUP_CYCLES;

/// System clocks between the `/ACK` of the select byte (`0x81`) and the command
/// byte: the blocking path's 1,024-spin settle there, on the same clock.
pub const FIRST_COMMAND_SETTLE_CYCLES: u16 = PAD_SETUP_CYCLES;

/// Fewer system clocks than one NTSC field has (about 564,000).
const FIELD_CLOCKS: u32 = 560_000;

/// How long one wait may last before the frame fails.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Patience {
    /// VBlank edges counted on the `vblanks` argument. One edge can come right
    /// after the wait began, so `n` edges are at least `n - 1` whole fields.
    pub vblanks: u32,
}

impl Patience {
    /// Three VBlank edges, or two fields' worth of clocks on the port's clock,
    /// whichever ends first: about 33 ms or 520 lines either way.
    /// That is nine times the longest pause test 3.2 measured the pad to accept
    /// between bytes, and still only a moment for an empty slot, which pays it
    /// once.
    pub const DEFAULT: Patience = Patience { vblanks: 3 };

    /// A wait of `vblanks` VBlank edges (at least `vblanks - 1` whole fields),
    /// or that many fields less one of port clocks, whichever ends first.
    #[must_use]
    pub const fn vblanks(vblanks: u32) -> Self {
        Patience { vblanks }
    }

    /// The same limit in system clocks, for the count kept on the port's clock.
    const fn clocks(self) -> u32 {
        self.vblanks.saturating_sub(1).saturating_mul(FIELD_CLOCKS)
    }
}

impl Default for Patience {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Where a [`FrameTransfer`] is.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Progress {
    /// Nothing started, or the last result was taken.
    Idle,
    /// A frame is on the wire; keep calling [`FrameTransfer::service`].
    Running,
    /// The frame ended, well or not; take it with [`FrameTransfer::take_read`]
    /// or [`FrameTransfer::take_write`].
    Finished,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum State {
    Idle,
    /// `/CS` high since `mark`, for [`PAD_CS_HIGH_CYCLES`].
    Gap,
    /// Selected at `mark`, for [`CARD_SETUP_CYCLES`].
    Setup,
    /// Byte `at` is out; `got` once its reply has been read.
    Byte,
    /// The select byte was acknowledged at `mark`; the command waits
    /// [`FIRST_COMMAND_SETTLE_CYCLES`].
    Settle,
    Finished,
}

const READ_LEN: u8 = 140;
const WRITE_LEN: u8 = 138;
const CARD_SELECT: u8 = 0x81;
const CMD_READ: u8 = 0x52;
const CMD_WRITE: u8 = 0x57;
const ID1: u8 = 0x5a;
const ACK1: u8 = 0x5c;
const END_GOOD: u8 = 0x47;

/// One frame read or write that runs beside the program. See the [module
/// docs](self). About 170 bytes; keep it in a `static` when an interrupt drives
/// it.
#[derive(Clone, Debug)]
pub struct FrameTransfer {
    slot: Slot,
    patience: Patience,
    state: State,
    write: bool,
    frame: u16,
    /// The byte on the wire.
    at: u8,
    got: bool,
    /// Port clock at the start of the current timed gap.
    mark: u16,
    /// VBlank count and port clock when the current wait began, and the
    /// clocks counted on it since.
    since_vblank: u32,
    last_clock: u16,
    waited_clocks: u32,
    started: bool,
    cancelled: bool,
    flags: u8,
    id1: u8,
    ack1: u8,
    echo: [u8; 2],
    check: u8,
    end: u8,
    /// The checksum a write sends.
    sum: u8,
    data: [u8; FRAME_SIZE],
    trace: TransportTrace,
}

impl FrameTransfer {
    /// An idle transfer for the card in `slot`, with [`Patience::DEFAULT`].
    #[must_use]
    pub const fn new(slot: Slot) -> Self {
        Self::with_patience(slot, Patience::DEFAULT)
    }

    /// [`new`](Self::new) with another limit for each wait.
    #[must_use]
    pub const fn with_patience(slot: Slot, patience: Patience) -> Self {
        FrameTransfer {
            slot,
            patience,
            state: State::Idle,
            write: false,
            frame: 0,
            at: 0,
            got: false,
            mark: 0,
            since_vblank: 0,
            last_clock: 0,
            waited_clocks: 0,
            started: false,
            cancelled: false,
            flags: 0,
            id1: 0xff,
            ack1: 0,
            echo: [0; 2],
            check: 0,
            end: 0,
            sum: 0,
            data: [0; FRAME_SIZE],
            trace: TransportTrace::new(),
        }
    }

    /// The slot this transfer talks to.
    #[must_use]
    pub fn slot(&self) -> Slot {
        self.slot
    }

    /// Where it is.
    #[must_use]
    pub fn progress(&self) -> Progress {
        match self.state {
            State::Idle => Progress::Idle,
            State::Finished => Progress::Finished,
            _ => Progress::Running,
        }
    }

    /// A frame is on the wire, so the port is not free for a pad poll.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.progress() == Progress::Running
    }

    /// The frame and direction of the transfer that runs or ended, while it
    /// has not been taken: `(frame, is_write)`.
    #[must_use]
    pub fn request(&self) -> Option<(u16, bool)> {
        (self.state != State::Idle).then_some((self.frame, self.write))
    }

    /// Byte exchanges made so far in this frame, out of 140 for a read and 138
    /// for a write.
    #[must_use]
    pub fn bytes_done(&self) -> u16 {
        self.trace.exchanges
    }

    /// What happened on the wire: exchanges, acknowledgements, and the first
    /// wait that ran out, with the byte it was at.
    #[must_use]
    pub fn trace(&self) -> TransportTrace {
        self.trace
    }

    /// The last frame ended because [`cancel`](Self::cancel) was called.
    #[must_use]
    pub fn was_cancelled(&self) -> bool {
        self.cancelled
    }

    /// Start reading `frame`. Touches no register; the first
    /// [`service`](Self::service) does.
    ///
    /// # Errors
    /// [`Error::OutOfRange`] past the card's end, and [`Error::Protocol`] when a
    /// transfer is running or its result has not been taken; nothing changes
    /// then.
    pub fn start_read(&mut self, frame: u16) -> Result<()> {
        self.start(frame, None)
    }

    /// Start writing `data` to `frame`. The bytes are copied, so the caller may
    /// change its buffer at once. The card commits the frame after the
    /// transfer; leave it alone for [`SETTLE_VBLANKS`](crate::SETTLE_VBLANKS)
    /// before the next frame ([`CardJob::step_beside`](crate::CardJob::step_beside)
    /// does).
    ///
    /// # Errors
    /// As [`start_read`](Self::start_read).
    pub fn start_write(&mut self, frame: u16, data: &[u8; FRAME_SIZE]) -> Result<()> {
        self.start(frame, Some(data))
    }

    fn start(&mut self, frame: u16, data: Option<&[u8; FRAME_SIZE]>) -> Result<()> {
        if frame as usize >= FRAME_COUNT {
            return Err(Error::OutOfRange);
        }
        if self.state != State::Idle {
            return Err(Error::Protocol);
        }
        // A write's checksum goes out as byte 134; a read's is worked out from
        // what came back.
        let mut sum = 0;
        if let Some(data) = data {
            self.data = *data;
            sum = data
                .iter()
                .fold((frame >> 8) as u8 ^ frame as u8, |a, b| a ^ b);
        }
        self.write = data.is_some();
        self.frame = frame;
        self.sum = sum;
        self.at = 0;
        self.got = false;
        self.started = false;
        self.cancelled = false;
        self.flags = 0;
        self.id1 = 0xff;
        self.ack1 = 0;
        self.echo = [0; 2];
        self.check = 0;
        self.end = 0;
        self.trace = TransportTrace::new();
        self.state = State::Gap;
        Ok(())
    }

    /// The read that ended, into `out`.
    ///
    /// # Errors
    /// What [`HardwareCard`](crate::HardwareCard)'s read returns for the same
    /// answer: [`Error::NoCard`] when nothing answered, [`Error::Protocol`] for
    /// a wrong byte, a wait that ran out or a cancel ([`trace`](Self::trace)
    /// and [`was_cancelled`](Self::was_cancelled) say which),
    /// [`Error::BadChecksum`] for data that doesn't match its sum. Asked while
    /// it runs, of another frame, or of a write: [`Error::Protocol`] and
    /// nothing changes, so the right question still gets the answer.
    pub fn take_read(&mut self, frame: u16, out: &mut [u8; FRAME_SIZE]) -> Result<()> {
        self.claim(frame, false)?;
        let result = self.verdict();
        if result.is_ok() {
            *out = self.data;
        }
        result
    }

    /// The write that ended.
    ///
    /// # Errors
    /// As [`take_read`](Self::take_read), except that a write has no checksum
    /// to fail: the card answers a bad one with a status byte other than
    /// `0x47`, which is [`Error::Protocol`].
    pub fn take_write(&mut self, frame: u16) -> Result<()> {
        self.claim(frame, true)?;
        self.verdict()
    }

    /// Forget a result nobody will take, so the next frame can start:
    /// `(frame, is_write)` of the transfer that had ended. `None`, and nothing
    /// changes, while one runs ([`cancel`](Self::cancel) ends it first) or when
    /// there is none. A card still owes a write its commit time.
    pub fn discard(&mut self) -> Option<(u16, bool)> {
        if self.state != State::Finished {
            return None;
        }
        self.state = State::Idle;
        Some((self.frame, self.write))
    }

    fn claim(&mut self, frame: u16, write: bool) -> Result<()> {
        if self.state != State::Finished || self.frame != frame || self.write != write {
            return Err(Error::Protocol);
        }
        self.state = State::Idle;
        Ok(())
    }

    /// The same checks, in the same order, as the blocking frame transaction.
    fn verdict(&self) -> Result<()> {
        if self.id1 == 0xff {
            return Err(Error::NoCard);
        }
        if self.cancelled || self.trace.fault != TransportFault::None {
            return Err(Error::Protocol);
        }
        let msb = (self.frame >> 8) as u8;
        let lsb = self.frame as u8;
        if self.write {
            if self.id1 != ID1 || self.ack1 != ACK1 || self.end != END_GOOD {
                return Err(Error::Protocol);
            }
            return Ok(());
        }
        if self.flags & 0x04 != 0
            || self.id1 != ID1
            || self.ack1 != ACK1
            || self.echo != [msb, lsb]
            || self.end != END_GOOD
        {
            return Err(Error::Protocol);
        }
        let sum = self.data.iter().fold(msb ^ lsb, |a, b| a ^ b);
        if self.check != sum {
            return Err(Error::BadChecksum);
        }
        Ok(())
    }

    /// Free the port now: release `/CS` and reset the port's UART. A running
    /// frame ends as [`Error::Protocol`] with [`was_cancelled`](Self::was_cancelled)
    /// set; a half-written frame is not committed by the card. Does nothing
    /// when no frame is running.
    pub fn cancel<T: Transport>(&mut self, bus: &mut T) {
        match self.state {
            State::Idle | State::Finished => {}
            State::Gap => {
                self.cancelled = true;
                self.state = State::Finished;
            }
            _ => {
                self.cancelled = true;
                bus.finish(false);
                self.state = State::Finished;
            }
        }
    }

    /// Do what is ready on the wire, never waiting. `vblanks` is the VBlank
    /// count (`psx_rt::interrupts::vblank_count()`), which times the waits
    /// together with the port's clock.
    pub fn service<T: Transport>(&mut self, bus: &mut T, vblanks: u32) -> Progress {
        match self.state {
            State::Idle => return Progress::Idle,
            State::Finished => return Progress::Finished,
            _ => {}
        }
        if !self.started {
            // The wait for the first thing begins now, not at `start`.
            self.started = true;
            // A pad read begun ahead and forgotten: over now, and the gap below follows it.
            bus.end_held();
            self.mark = bus.clock();
            self.progressed(bus, vblanks);
        }
        match self.state {
            State::Gap => {
                if self.elapsed(bus, vblanks, PAD_CS_HIGH_CYCLES) {
                    bus.select_with(self.slot, true);
                    self.mark = bus.clock();
                    self.state = State::Setup;
                    self.progressed(bus, vblanks);
                }
            }
            State::Setup => {
                if self.elapsed(bus, vblanks, CARD_SETUP_CYCLES) {
                    bus.drain_receive();
                    if bus.status() & sio0::stat::DSR_LEVEL != 0 {
                        // An `/ACK` left asserted by an aborted transaction.
                        self.waits(bus, vblanks, TransportFault::AckReleaseTimeout);
                    } else {
                        // A late `/ACK` from before may have latched during setup.
                        self.clear_latch(bus);
                        self.send(bus, vblanks, 0);
                    }
                }
            }
            State::Settle => {
                if self.elapsed(bus, vblanks, FIRST_COMMAND_SETTLE_CYCLES) {
                    self.send(bus, vblanks, 1);
                }
            }
            State::Byte => self.byte(bus, vblanks),
            State::Idle | State::Finished => {}
        }
        self.progress()
    }

    /// [`service`](Self::service) over and over until the frame ends or
    /// `budget` system clocks have gone by on the port's clock, for a main loop
    /// that gives the card a slice of each picture. A card takes a byte in
    /// about half a line, so a budget of 20 lines (about 43,000 clocks) moves
    /// some 40 bytes. The card then waits for the rest of the picture in the
    /// middle of its frame, which no console has been seen to accept yet (see
    /// the [module docs](self#not-proven-on-a-console)).
    pub fn pump<T: Transport>(&mut self, bus: &mut T, vblanks: u32, budget: u16) -> Progress {
        // Added up look by look: an interrupt can carry the 16-bit clock past the point where
        // one difference from the start would wrap below the budget again.
        let mut last = bus.clock();
        let mut spent = 0u32;
        loop {
            let progress = self.service(bus, vblanks);
            let now = bus.clock();
            spent += u32::from(now.wrapping_sub(last));
            last = now;
            if progress != Progress::Running || spent >= u32::from(budget) {
                return progress;
            }
        }
    }

    fn last(&self) -> u8 {
        if self.write {
            WRITE_LEN - 1
        } else {
            READ_LEN - 1
        }
    }

    /// What goes out as byte `n`.
    fn out(&self, n: u8) -> u8 {
        let n = usize::from(n);
        match n {
            0 => CARD_SELECT,
            1 if self.write => CMD_WRITE,
            1 => CMD_READ,
            4 => (self.frame >> 8) as u8,
            5 => self.frame as u8,
            6..=133 if self.write => self.data[n - 6],
            134 if self.write => self.sum,
            _ => 0,
        }
    }

    /// Keep the reply to byte `n`.
    fn take(&mut self, n: u8, reply: u8) {
        let index = usize::from(n);
        if index < self.trace.response_prefix.len() {
            self.trace.response_prefix[index] = reply;
        }
        self.trace.exchanges = u16::from(n) + 1;
        match (self.write, n) {
            (_, 1) => self.flags = reply,
            (_, 2) => self.id1 = reply,
            (false, 6) | (true, 135) => self.ack1 = reply,
            (false, 8) => self.echo[0] = reply,
            (false, 9) => self.echo[1] = reply,
            (false, 10..=137) => self.data[index - 10] = reply,
            (false, 138) => self.check = reply,
            (false, 139) | (true, 137) => self.end = reply,
            _ => {}
        }
    }

    fn byte<T: Transport>(&mut self, bus: &mut T, vblanks: u32) {
        if !self.got {
            if bus.status() & sio0::stat::RX_NOT_EMPTY == 0 {
                return self.waits(bus, vblanks, TransportFault::RxTimeout);
            }
            let reply = bus.receive();
            self.take(self.at, reply);
            self.got = true;
            self.progressed(bus, vblanks);
            if self.at == self.last() {
                // The terminator is never acknowledged.
                bus.finish(true);
                self.state = State::Finished;
                return;
            }
        }
        let status = bus.status();
        if status & sio0::stat::IRQ == 0 {
            return self.waits(bus, vblanks, TransportFault::AckTimeout);
        }
        if status & sio0::stat::DSR_LEVEL != 0 {
            return self.waits(bus, vblanks, TransportFault::AckReleaseTimeout);
        }
        self.clear_latch(bus);
        self.trace.acknowledgements += 1;
        if self.at == 0 {
            self.mark = bus.clock();
            self.state = State::Settle;
            self.progressed(bus, vblanks);
        } else {
            self.send(bus, vblanks, self.at + 1);
        }
    }

    fn send<T: Transport>(&mut self, bus: &mut T, vblanks: u32, n: u8) {
        if bus.status() & sio0::stat::TX_READY == 0 {
            self.state = if n == 0 {
                State::Setup
            } else if n == 1 {
                State::Settle
            } else {
                State::Byte
            };
            return self.waits(bus, vblanks, TransportFault::TxTimeout);
        }
        bus.transmit(self.out(n));
        self.at = n;
        self.got = false;
        self.state = State::Byte;
        self.progressed(bus, vblanks);
    }

    /// Clear this byte's `/ACK` latch, `/CS` still asserted.
    fn clear_latch<T: Transport>(&mut self, bus: &mut T) {
        bus.set_control(sio0::selected_ctrl(self.slot.is_two(), true) | sio0::ctrl::ACK);
    }

    /// Whether `cycles` have gone by since `mark` on the port's clock, or two
    /// VBlank edges since the last step (at least a whole field, longer than any
    /// of these gaps), so a stopped clock cannot hold the frame.
    fn elapsed<T: Transport>(&mut self, bus: &mut T, vblanks: u32, cycles: u16) -> bool {
        bus.clock().wrapping_sub(self.mark) >= cycles
            || vblanks.wrapping_sub(self.since_vblank) >= 2
    }

    fn progressed<T: Transport>(&mut self, bus: &mut T, vblanks: u32) {
        self.since_vblank = vblanks;
        self.last_clock = bus.clock();
        self.waited_clocks = 0;
    }

    /// Still waiting for `fault`'s condition: end the frame once either clock
    /// says the wait has lasted longer than the patience.
    fn waits<T: Transport>(&mut self, bus: &mut T, vblanks: u32, fault: TransportFault) {
        let now = bus.clock();
        self.waited_clocks = self
            .waited_clocks
            .saturating_add(u32::from(now.wrapping_sub(self.last_clock)));
        self.last_clock = now;
        let fields = vblanks.wrapping_sub(self.since_vblank);
        if fields < self.patience.vblanks && self.waited_clocks < self.patience.clocks() {
            return;
        }
        if self.trace.fault == TransportFault::None {
            self.trace.fault = fault;
            self.trace.fault_exchange = u16::from(self.at);
        }
        bus.finish(false);
        self.state = State::Finished;
    }
}

#[cfg(test)]
mod tests;
