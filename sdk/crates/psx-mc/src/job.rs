// SPDX-License-Identifier: GPL-2.0-or-later
//! A card operation spread over game frames.
//!
//! [`Card::write`] on a [`HardwareCard`](crate::HardwareCard) holds the CPU
//! for the whole operation: a directory read is a frame transaction of about
//! 5 ms, a write is one plus the card's commit time, and a save is dozens of
//! them. Called from a game loop that is a freeze of seconds.
//!
//! A [`CardJob`] runs the same filesystem code in three bounded phases and
//! never does more than one card transaction per [`step`](CardJob::step):
//!
//! 1. **Probe**: the directory (frames `0..16`) is read into the job, one
//!    frame per step.
//! 2. **Plan**: the caller's closure runs the ordinary [`Card`] operations
//!    (`format`, `write`, `delete`, ...) against a [`Staged`] card, which serves
//!    reads from the cached directory and the writes already queued, and queues
//!    every write instead of sending it. No card is touched and the cost is
//!    CPU only, in one step; for a save, [`CardJob::plan_write`] spreads it
//!    over as many steps as a per-call budget needs.
//! 3. **Write**: the queued frames are sent in the order the filesystem code
//!    wrote them, one per step. After each, the card is left alone for
//!    [`SETTLE_VBLANKS`] while it commits to flash; steps that land inside the
//!    wait return [`Step::Waiting`] without touching the port. The frame is then
//!    read back, and the next is sent only if it is what was written.
//!
//! The queue keeps the filesystem's write order, so the guarantees of
//! [`Card::write`] hold at every point: the old save stays whole until the new
//! one is complete, and the new file appears with its first directory entry
//! last. A card pulled between steps is in the same state it would be in if it
//! had been pulled during the blocking call.
//!
//! Each card transaction inside a step is still the blocking 140-byte
//! exchange. [`step_beside`](CardJob::step_beside) runs the same phases on a
//! [`FrameTransfer`] instead, which moves the bytes beside
//! the program; the step itself then never waits.
//!
//! The job does not own the port. Each [`step`](CardJob::step) is handed the
//! device for that call alone, so a game keeps polling its pads between steps:
//!
//! ```text
//! static mut JOB: CardJob<{ queue_frames(2048) }> = CardJob::new();
//!
//! job.begin();
//! // every game frame:
//! let mut card = HardwareCard::on_port(&mut port, Slot::One);
//! match job.step(&mut card, vblank_count())? {
//!     Step::NeedsPlan => job.plan(|c| c.write(NAME, TITLE, &save_bytes))?,
//!     Step::Done => { /* saved */ }
//!     _ => {}
//! }
//! ```

use crate::fs::{blocks_for, WriteSteps, DEFAULT_ICON};
use crate::{Block, Card, Error, Result, CONTAINER_LEN, FRAME_COUNT, FRAME_SIZE};
#[cfg(feature = "hw")]
use crate::{FrameTransfer, Progress};
use core::task::Poll;

/// Directory frames a job reads before it plans: the `MC` header and the
/// fifteen entries.
pub const DIR_FRAMES: usize = 16;

/// Frames a [`Card::format`] queues: the header, fifteen entries, the
/// broken-sector list and the cleared tail of the directory block.
pub const FORMAT_FRAMES: usize = 64;

/// Video periods the card is left alone after each frame write, while it
/// commits to flash. The blocking path (`HardwareCard::write_frame`) spins
/// 400,000 status reads there, five to six video periods in the emulator and
/// at least two by the reference drivers' rule; a job keeps the same wait,
/// rounded up, by counting vblanks, so a game can spend it drawing instead.
/// A job's wait can be changed with [`CardJob::with_settle_vblanks`].
pub const SETTLE_VBLANKS: u32 = 8;

/// Queue frames for one [`Card::write`] of a `payload_len`-byte save over an
/// older copy of the same size: the title and icon frames, the data frames
/// (container header included), one directory entry per block written, and
/// one per block of the copy released afterwards. A card pulled just as a
/// replacement finished can hold two copies, and releasing the second takes one
/// more per block: leave room for it, or such a card is refused with
/// [`Error::NoSpace`]. A format
/// ([`FORMAT_FRAMES`]) or the deletion of another file is on top.
pub const fn queue_frames(payload_len: usize) -> usize {
    let total = CONTAINER_LEN + payload_len;
    let blocks = blocks_for(total);
    2 + total.div_ceil(FRAME_SIZE) + 2 * blocks
}

/// What one [`CardJob::step`] did.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// No operation is in progress ([`CardJob::begin`] starts one).
    Idle,
    /// The card is committing its last write, or (with
    /// [`CardJob::step_beside`]) a frame is still on its way; the port was not
    /// touched.
    Waiting,
    /// One directory frame was read, or a committed frame was verified.
    Probing,
    /// The directory is cached. Call [`CardJob::plan`]; nothing else moves
    /// until it has been.
    NeedsPlan,
    /// One queued frame was written.
    Writing,
    /// Every frame is written and the card has finished committing the last.
    Done,
}

/// The card as the planning closure sees it. Reads come from the writes
/// queued so far, then from the cached directory; writes are queued, not
/// sent. It is the [`Block`] under the `Card` that [`CardJob::plan`] passes.
///
/// It holds the directory only: a read of any other frame that no queued
/// write covers fails with [`Error::OutOfRange`]. `format`, `write`, `delete`,
/// `list`, `free_blocks` and `is_formatted` read nothing else. A write past
/// the queue's capacity fails with [`Error::NoSpace`].
pub struct Staged<'a, const N: usize>(&'a mut Stage<N>);

// Every field is a whole number of words, so the all-zero job has no padding
// bytes and the linker keeps a `static` one in `.bss`, not in the executable.
#[repr(C)]
struct Stage<const N: usize> {
    len: u32,
    frame: [u32; N],
    dir: [[u8; FRAME_SIZE]; DIR_FRAMES],
    data: [[u8; FRAME_SIZE]; N],
}

impl<const N: usize> Block for Staged<'_, N> {
    fn read_frame(&mut self, frame: u16, out: &mut [u8; FRAME_SIZE]) -> Result<()> {
        let stage = &*self.0;
        for i in (0..stage.len as usize).rev() {
            if stage.frame[i] == frame as u32 {
                *out = stage.data[i];
                return Ok(());
            }
        }
        match stage.dir.get(frame as usize) {
            Some(cached) => {
                *out = *cached;
                Ok(())
            }
            None => Err(Error::OutOfRange),
        }
    }

    fn write_frame(&mut self, frame: u16, data: &[u8; FRAME_SIZE]) -> Result<()> {
        if frame as usize >= FRAME_COUNT {
            return Err(Error::OutOfRange);
        }
        let stage = &mut *self.0;
        let at = stage.len as usize;
        if at == N {
            return Err(Error::NoSpace);
        }
        stage.frame[at] = frame as u32;
        stage.data[at] = *data;
        stage.len += 1;
        Ok(())
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
#[repr(u32)]
enum Phase {
    Idle = 0,
    /// Reading the directory frame at `cursor`.
    Probe,
    /// Reading a header that was not one a second time.
    Reprobe,
    NeedsPlan,
    /// Sending the queued frame at `cursor`.
    Write,
    /// Read the current frame back before advancing to the next write.
    Verify,
    /// Everything sent; waiting out the last commit.
    Drain,
}

/// A save, format or delete run a little at a time. `N` is the number of
/// frame writes it can queue (see [`queue_frames`] and [`FORMAT_FRAMES`]); the
/// job holds `N` frames of 128 bytes plus the 2 KiB directory, so keep it in a
/// `static`. The idle job is all zero bytes, so a `static` one costs no space
/// in the executable.
#[repr(C)]
pub struct CardJob<const N: usize> {
    phase: Phase,
    cursor: u32,
    /// The vblank count at which the card may be touched again.
    ready_at: u32,
    /// Commit wait in vblanks; 0 is [`SETTLE_VBLANKS`].
    settle: u32,
    /// 1 while a frame this job started on a [`FrameTransfer`](crate::FrameTransfer) has not been
    /// collected; a result found there with 0 is a dropped job's.
    asked: u32,
    /// A save [`plan_write`](Self::plan_write) has begun planning.
    writer: WriteSteps,
    stage: Stage<N>,
}

impl<const N: usize> CardJob<N> {
    /// An idle job with the default [`SETTLE_VBLANKS`] commit wait.
    pub const fn new() -> Self {
        CardJob {
            phase: Phase::Idle,
            cursor: 0,
            ready_at: 0,
            settle: 0,
            asked: 0,
            writer: WriteSteps::IDLE,
            stage: Stage {
                len: 0,
                frame: [0; N],
                dir: [[0; FRAME_SIZE]; DIR_FRAMES],
                data: [[0; FRAME_SIZE]; N],
            },
        }
    }

    /// The same job with `vblanks` as the commit wait after each frame write,
    /// for a card slower than the default allows for. 0 is the default.
    pub const fn with_settle_vblanks(mut self, vblanks: u32) -> Self {
        self.settle = vblanks;
        self
    }

    fn settle_vblanks(&self) -> u32 {
        if self.settle == 0 {
            SETTLE_VBLANKS
        } else {
            self.settle
        }
    }

    /// Start an operation: the next steps read the directory. Anything in
    /// progress is dropped (what it had already written stays written); a
    /// frame of it still on the wire ends first, as after [`abort`](Self::abort).
    pub fn begin(&mut self) {
        self.asked = 0;
        self.writer = WriteSteps::IDLE;
        self.stage.len = 0;
        self.cursor = 0;
        self.phase = Phase::Probe;
    }

    /// Drop the operation in progress. Frames already sent stay on the card.
    ///
    /// With [`step_beside`](Self::step_beside) a frame can still be on the wire. The next
    /// operation lets it end, forgets its result and starts after it. To have the port back
    /// at once, call [`FrameTransfer::cancel`](crate::FrameTransfer::cancel); before using the
    /// transfer without a job, [`FrameTransfer::discard`](crate::FrameTransfer::discard) too.
    pub fn abort(&mut self) {
        self.asked = 0;
        self.writer = WriteSteps::IDLE;
        self.stage.len = 0;
        self.phase = Phase::Idle;
    }

    /// Whether an operation is in progress.
    pub fn is_busy(&self) -> bool {
        self.phase != Phase::Idle
    }

    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        self.stage.len as usize
    }

    /// How far along the operation is, 0 to 256: the directory read is the
    /// first sixteenth and the frame writes the rest.
    pub fn progress_q8(&self) -> u32 {
        match self.phase {
            Phase::Idle => 0,
            Phase::Probe | Phase::Reprobe => self.cursor * 16 / DIR_FRAMES as u32,
            Phase::NeedsPlan => 16,
            Phase::Write | Phase::Verify => 16 + self.cursor * 240 / self.stage.len.max(1),
            Phase::Drain => 256,
        }
    }

    fn card_ready(&self, now: u32) -> bool {
        now.wrapping_sub(self.ready_at) < 0x8000_0000
    }

    /// Advance by at most one card transaction. `now` is the vblank count
    /// (`psx_rt::interrupts::vblank_count()`), which times the commit wait;
    /// `dev` is the card for this call only.
    ///
    /// Each frame is read back after its commit wait. A card error or a
    /// mismatch ends the operation (the job is idle again) before any later
    /// frame, directory updates included, is sent.
    ///
    /// # Errors
    /// What the device reports, or [`Error::BadChecksum`] when a committed
    /// frame differs from the staged bytes.
    pub fn step<B: Block>(&mut self, dev: &mut B, now: u32) -> Result<Step> {
        self.drive::<true>(now, &mut Blocking(dev))
    }

    /// Advance with the card transfers running beside the program on `io`,
    /// which the program services meanwhile ([`FrameTransfer::service`] from a
    /// line interrupt, or [`FrameTransfer::pump`]). This call never touches the
    /// port and never waits: it starts the next frame when `io` is free and
    /// collects it once `io` has finished, so the same operation as
    /// [`step`](Self::step) costs a picture only the filesystem's own work.
    /// Without `verify` the frames are not read back.
    ///
    /// While a frame is on its way the step is [`Step::Waiting`], as during the
    /// commit wait. `io` must not be used for anything else while the job is
    /// busy: a result on it that the job did not ask for, such as the frame an
    /// aborted job left on the wire, is dropped.
    ///
    /// # Errors
    /// As [`step`](Self::step), with the errors of
    /// [`FrameTransfer::take_read`] and [`FrameTransfer::take_write`].
    #[cfg(feature = "hw")]
    pub fn step_beside(&mut self, io: &mut FrameTransfer, now: u32, verify: bool) -> Result<Step> {
        if self.is_busy() && self.asked == 0 {
            if let Some((_, true)) = io.discard() {
                // A dropped job's write: the card is committing it.
                self.ready_at = now.wrapping_add(self.settle_vblanks());
            }
        }
        let mut beside = Beside {
            io,
            asked: self.asked != 0,
        };
        let step = if verify {
            self.drive::<true>(now, &mut beside)
        } else {
            self.drive::<false>(now, &mut beside)
        };
        self.asked = u32::from(beside.asked);
        step
    }

    /// The job's one state machine. A pending move changes nothing and is
    /// asked again by the next call.
    fn drive<const VERIFY: bool>(&mut self, now: u32, io: &mut impl Mover) -> Result<Step> {
        match self.phase {
            Phase::Idle => return Ok(Step::Idle),
            Phase::NeedsPlan => return Ok(Step::NeedsPlan),
            _ if !self.card_ready(now) => return Ok(Step::Waiting),
            _ => {}
        }
        match self.phase {
            Phase::Probe | Phase::Reprobe => {
                let n = self.cursor as usize;
                let Poll::Ready(result) = io.read(n as u16, &mut self.stage.dir[n]) else {
                    return Ok(Step::Waiting);
                };
                if let Err(e) = result {
                    self.abort();
                    return Err(e);
                }
                let headed = self.stage.dir[0].starts_with(b"MC");
                if n == 0 && !headed && self.phase == Phase::Probe {
                    // The plan may offer to format such a card: read the header again first.
                    self.phase = Phase::Reprobe;
                } else if n + 1 < DIR_FRAMES {
                    self.phase = Phase::Probe;
                    self.cursor += 1;
                } else {
                    self.phase = Phase::NeedsPlan;
                }
                Ok(Step::Probing)
            }
            Phase::Write => {
                let i = self.cursor as usize;
                let Poll::Ready(sent) = io.write(self.stage.frame[i] as u16, &self.stage.data[i])
                else {
                    return Ok(Step::Waiting);
                };
                if let Err(e) = sent {
                    self.abort();
                    return Err(e);
                }
                // The commit starts when the transfer ends, which for a frame sent
                // beside the program is no earlier than this call.
                self.ready_at = now.wrapping_add(self.settle_vblanks());
                if VERIFY {
                    self.phase = Phase::Verify;
                } else if i + 1 < self.stage.len as usize {
                    self.cursor += 1;
                } else {
                    self.phase = Phase::Drain;
                }
                Ok(Step::Writing)
            }
            Phase::Verify => {
                let i = self.cursor as usize;
                let mut bytes = [0; FRAME_SIZE];
                let Poll::Ready(result) = io.read(self.stage.frame[i] as u16, &mut bytes) else {
                    return Ok(Step::Waiting);
                };
                if let Err(e) = result {
                    self.abort();
                    return Err(e);
                }
                if bytes != self.stage.data[i] {
                    self.abort();
                    return Err(Error::BadChecksum);
                }
                self.cursor += 1;
                self.phase = if self.cursor < self.stage.len {
                    Phase::Write
                } else {
                    Phase::Drain
                };
                Ok(Step::Probing)
            }
            // `Idle` and `NeedsPlan` returned above, and `Drain` is the only
            // phase left once the card is ready.
            _ => {
                self.stage.len = 0;
                self.phase = Phase::Idle;
                Ok(Step::Done)
            }
        }
    }

    /// [`step`](Self::step), which verifies every write. The name is kept for callers of the time
    /// when only this one did.
    ///
    /// # Errors
    /// As [`step`](Self::step).
    pub fn step_verified<B: Block>(&mut self, dev: &mut B, now: u32) -> Result<Step> {
        self.step(dev, now)
    }

    /// Run the filesystem operations for this job on a [`Staged`] card, after
    /// [`step`](Self::step) has returned [`Step::NeedsPlan`]. The closure sees
    /// the card as it was probed and may read what it has written; its result
    /// is passed through.
    ///
    /// On `Ok` the queued writes are sent by the following steps. On `Err` the
    /// job is idle again and nothing was written, so a caller that wants to
    /// act on the error (ask before formatting a blank card, say) starts a new
    /// operation with [`begin`](Self::begin).
    ///
    /// Out of order, this returns [`Error::Protocol`] and changes nothing.
    pub fn plan<R>(
        &mut self,
        build: impl FnOnce(&mut Card<Staged<'_, N>>) -> Result<R>,
    ) -> Result<R> {
        if self.phase != Phase::NeedsPlan {
            return Err(Error::Protocol);
        }
        self.writer = WriteSteps::IDLE;
        self.stage.len = 0;
        let mut card = Card::new(Staged(&mut self.stage));
        match build(&mut card) {
            Ok(value) => {
                self.planned();
                Ok(value)
            }
            Err(e) => {
                self.abort();
                Err(e)
            }
        }
    }

    /// Plan `Card::write(name, title, data)` a few frames at a time, after a
    /// step has returned [`Step::NeedsPlan`]: call it once a picture until it
    /// returns `Ok(true)`, with the same arguments each time. Each call does
    /// at most `budget` units of the write (one directory entry looked at, or
    /// one frame queued; see below), so a save never takes one picture's worth
    /// of CPU the way [`plan`](Self::plan) does. The frames queued, and so the
    /// card afterwards, are the ones `plan(|c| c.write(name, title, data))`
    /// queues.
    ///
    /// A unit is a 128-byte frame read, checked or copied in RAM: about one
    /// scanline for a directory entry, less for a data frame, in the emulator
    /// (hello-card-beside). A save of `n` bytes is about `16 + n / 128 + 2 *
    /// blocks` units, the old copy's chain on top. 0 counts as 1.
    ///
    /// While it returns `Ok(false)` the job stays at [`Step::NeedsPlan`] and
    /// sends nothing. On `Err` the job is idle again and nothing was written,
    /// as with [`plan`](Self::plan). A `data` of another length than the first
    /// call's fails with [`Error::Protocol`]; the bytes themselves must not
    /// change either, which the job cannot see.
    ///
    /// # Errors
    /// [`Card::write`]'s, and [`Error::Protocol`] out of order.
    pub fn plan_write(
        &mut self,
        name: &str,
        title: &str,
        data: &[u8],
        budget: u32,
    ) -> Result<bool> {
        if self.phase != Phase::NeedsPlan {
            return Err(Error::Protocol);
        }
        if !self.writer.is_started() {
            self.stage.len = 0;
            match WriteSteps::new(name.as_bytes(), title.as_bytes(), data.len(), None) {
                Ok(writer) => self.writer = writer,
                Err(e) => {
                    self.abort();
                    return Err(e);
                }
            }
        }
        let (name, title) = (name.as_bytes(), title.as_bytes());
        let mut stage = Staged(&mut self.stage);
        let step = self
            .writer
            .step(&mut stage, name, title, data, &DEFAULT_ICON, budget);
        match step {
            Ok(false) => Ok(false),
            Ok(true) => {
                self.writer = WriteSteps::IDLE;
                self.planned();
                Ok(true)
            }
            Err(e) => {
                self.abort();
                Err(e)
            }
        }
    }

    /// The plan is queued: send it.
    fn planned(&mut self) {
        self.cursor = 0;
        self.phase = if self.stage.len == 0 {
            Phase::Drain
        } else {
            Phase::Write
        };
    }
}

/// How a job moves a frame: at once, or started now and collected later.
trait Mover {
    /// Read `frame` into `out`, or say it is still on its way.
    fn read(&mut self, frame: u16, out: &mut [u8; FRAME_SIZE]) -> Poll<Result<()>>;
    /// Write `data` to `frame` without the commit wait, or say it is still on
    /// its way.
    fn write(&mut self, frame: u16, data: &[u8; FRAME_SIZE]) -> Poll<Result<()>>;
}

/// A device that answers every request in the call.
struct Blocking<'a, B>(&'a mut B);

impl<B: Block> Mover for Blocking<'_, B> {
    fn read(&mut self, frame: u16, out: &mut [u8; FRAME_SIZE]) -> Poll<Result<()>> {
        Poll::Ready(self.0.read_frame(frame, out))
    }
    fn write(&mut self, frame: u16, data: &[u8; FRAME_SIZE]) -> Poll<Result<()>> {
        Poll::Ready(self.0.write_frame_unsettled(frame, data))
    }
}

/// A transfer beside the program: started when it is free, pending while it
/// runs, taken once it has ended. `asked` says whether the frame on it is this
/// job's; one that is not is waited out, and [`CardJob::step_beside`] drops it.
#[cfg(feature = "hw")]
struct Beside<'a> {
    io: &'a mut FrameTransfer,
    asked: bool,
}

#[cfg(feature = "hw")]
impl Beside<'_> {
    fn started(&mut self, result: Result<()>) -> Poll<Result<()>> {
        self.asked = result.is_ok();
        match result {
            Ok(()) => Poll::Pending,
            Err(e) => Poll::Ready(Err(e)),
        }
    }
}

#[cfg(feature = "hw")]
impl Mover for Beside<'_> {
    fn read(&mut self, frame: u16, out: &mut [u8; FRAME_SIZE]) -> Poll<Result<()>> {
        match self.io.progress() {
            Progress::Idle => {
                let result = self.io.start_read(frame);
                self.started(result)
            }
            Progress::Finished if self.asked => {
                self.asked = false;
                Poll::Ready(self.io.take_read(frame, out))
            }
            _ => Poll::Pending,
        }
    }
    fn write(&mut self, frame: u16, data: &[u8; FRAME_SIZE]) -> Poll<Result<()>> {
        match self.io.progress() {
            Progress::Idle => {
                let result = self.io.start_write(frame, data);
                self.started(result)
            }
            Progress::Finished if self.asked => {
                self.asked = false;
                Poll::Ready(self.io.take_write(frame))
            }
            _ => Poll::Pending,
        }
    }
}

impl<const N: usize> Default for CardJob<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
