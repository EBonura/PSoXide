// SPDX-License-Identifier: GPL-2.0-or-later
//! One background chunk read while the frame loop keeps running: [`begin`] returns as soon as
//! the drive has the first command, [`poll`] says how far the read has got, [`cancel`] stops it.
//!
//! For a program that reads its next room, kit or scene while the player is still in the
//! current one, and must not stall a frame for it. One read at a time, into memory the caller
//! names, every sector stored by the CD interrupt the moment the drive delivers it.
//!
//! # How it reads
//!
//! It is the [`counted`](crate::counted) transport with a frame around it:
//!
//! - **Seek first, without waiting.** Setloc, SeekL, Setmode, ReadN, each command sent when the
//!   drive answered the previous one, from the CD interrupt. [`begin`] sends only the Setloc.
//! - **Sectors are never left in the drive.** The interrupt handler pops each sector into its
//!   place as it arrives, whatever the frame loop is doing. A loop that only looks at the drive
//!   once per frame loses sectors (the controller keeps a few and hands over the newest), and
//!   pausing the drive whenever the loop is busy costs a seek per frame on a console (tens of
//!   milliseconds) that can be longer than the idle part of the frame, so the read would never
//!   get going. Interrupts must stay enabled while a read runs: with them off for longer than
//!   about two sectors (13 ms at double speed) the drive overwrites what nobody popped.
//! - **Retries from a proven stop.** A transfer that fails (a drive error, a data FIFO that
//!   never filled, no progress for [`TIMEOUT_VBLANKS`]) is started again at its first missing
//!   sector, [`ATTEMPTS`] tries in all, as the scene core's blocking read does; each restart
//!   begins with a Pause whose completion the transport waits for before it seeks.
//! - **Cancel at the next sector.** [`cancel`] marks the read; the handler drops the next sector
//!   and pauses the drive itself (a Pause sent from the foreground while sectors were arriving
//!   lost its acknowledge on a console), and [`cancel`] waits for that Pause to complete.
//!
//! [`poll`] never waits for the drive: call it as often as you like from the frame loop or its
//! idle spin (never from an interrupt handler).
//!
//! # On the scene core (feature `core-cd`)
//!
//! The core owns the drive. A prefetch takes it as the core's stream client
//! (`psx_core_client_attach`), proves through the core's command slot that the drive has
//! stopped after the core's last read, and gives it back (`psx_core_client_detach`) when the
//! read ends or is cancelled; the core then proves the drive stopped again before its own next
//! command. While a prefetch holds the drive the core refuses its blocking read, load and
//! switch with code `0x31`: call [`cancel`] first. The core's image is unchanged: none of this
//! is in the core's window, and a program that does not call [`begin`] links none of it.
//!
//! Never call [`begin`] from inside a core call (the core's idle hook or a read's per-sector
//! hook): the core is in the middle of a command there.
//!
//! # Without the core
//!
//! The caller hands the controller over: its polled reader has stopped the drive with a proven
//! Pause (`SectorReader::stop_proved`) and sends nothing until [`poll`] reports an end or
//! [`cancel`] returns.
//!
//! # Example
//!
//! ```ignore
//! // SAFETY: NEXT_ROOM is not touched until poll() says Done or Failed, or cancel() returns.
//! unsafe { prefetch::begin(lba, sectors, NEXT_ROOM.as_mut_ptr().cast()) }?;
//! // Each frame, or in the frame lock's spin:
//! match prefetch::poll() {
//!     prefetch::Status::Done => { /* NEXT_ROOM holds the chunk */ }
//!     prefetch::Status::Failed(code) => { /* read it the blocking way */ }
//!     _ => {}
//! }
//! // Before any blocking read while one may still run:
//! prefetch::cancel();
//! ```

// The bookkeeping is the console's; the host builds it only for its tests.
#![cfg_attr(not(any(target_arch = "mips", test, doc)), allow(dead_code))]

/// Transfers per prefetch, the first one included: the scene core's read attempts.
pub const ATTEMPTS: u32 = 3;

/// VBlanks with no sector, response or phase change before a transfer fails (the SDK's stream
/// bound; a console has taken 4.4 s to a first sector after a long idle).
pub const TIMEOUT_VBLANKS: u32 = 600;

/// Where a prefetch is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Status {
    /// None has been started since boot.
    Idle,
    /// The read runs; `received` sectors are in place, the first `received` of the chunk.
    Pending {
        /// Sectors stored so far, counted from the chunk's first.
        received: u32,
    },
    /// Every sector is in place and the drive is handed back.
    Done,
    /// The read gave up after [`ATTEMPTS`] transfers, or was cancelled (code 0). The code is
    /// the last transfer's ([`Failure::code`](crate::Failure::code): `0x05..` a drive error,
    /// `0xfa..` a data FIFO that never filled, `0xff..` the watchdog). The drive is handed
    /// back; the sectors before the first missing one are in place.
    Failed(u32),
}

/// Why [`begin`] started nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refused {
    /// A prefetch is running: wait for its end or [`cancel`] it.
    Busy,
    /// No sectors, or a destination that is null or not word-aligned.
    Arguments,
    /// The scene core's drive is held by another stream client.
    Client,
    /// The drive could not be shown stopped (the core's command slot got no answer, or the
    /// status still reads busy), or the transport would not take the read.
    Drive,
}

/// What a running prefetch does next, from what the transport reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Next {
    /// Keep going: `received` sectors of the chunk are in place.
    Wait(u32),
    /// Start a transfer of `sectors` at `lba`, `skip` sectors into the destination.
    Restart { lba: u32, sectors: u32, skip: u32 },
    /// The prefetch is over.
    End(Status),
}

/// What the transport says about the transfer in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Report {
    /// Running, or the drive is still stopping; `landed` sectors stored by this transfer.
    Busy { landed: u32 },
    /// The transfer stored every sector and the drive has stopped.
    Done,
    /// The transfer failed with `code` after storing `landed` sectors.
    Failed { landed: u32, code: u32 },
}

/// One prefetch's bookkeeping, apart from the transport (so the host tests drive it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Job {
    lba: u32,
    sectors: u32,
    /// Sectors stored by the transfers that have ended.
    stored: u32,
    /// Transfers started.
    transfers: u32,
}

impl Job {
    /// A prefetch of `sectors` at `lba`, its first transfer started.
    pub(crate) const fn new(lba: u32, sectors: u32) -> Self {
        Job {
            lba,
            sectors,
            stored: 0,
            transfers: 1,
        }
    }

    /// Transfers started, the first one included.
    pub(crate) const fn transfers(&self) -> u32 {
        self.transfers
    }

    /// Whether the chunk is whole once the transfer in flight has stored `landed` sectors.
    pub(crate) const fn complete_with(&self, landed: u32) -> bool {
        self.stored + landed >= self.sectors
    }

    /// The next step after `report` on the transfer in flight.
    pub(crate) fn next(&mut self, report: Report) -> Next {
        match report {
            Report::Busy { landed } => Next::Wait((self.stored + landed).min(self.sectors)),
            Report::Done => Next::End(Status::Done),
            Report::Failed { landed, code } => {
                self.stored = (self.stored + landed).min(self.sectors);
                if self.stored == self.sectors {
                    // Every sector landed before the failure (a late error on the Pause).
                    return Next::End(Status::Done);
                }
                if self.transfers >= ATTEMPTS {
                    return Next::End(Status::Failed(code));
                }
                self.transfers += 1;
                Next::Restart {
                    lba: self.lba + self.stored,
                    sectors: self.sectors - self.stored,
                    skip: self.stored,
                }
            }
        }
    }
}

#[cfg(any(target_arch = "mips", doc))]
mod console {
    use super::{Job, Next, Refused, Report, Status, TIMEOUT_VBLANKS};
    use crate::counted;
    use crate::engine::{Config, IrqMaskPolicy, Status as Engine};
    use crate::request::{Request, SECTOR_WORDS};
    use psx_io::periph::Cd;

    /// Words a destination advances per sector.
    const WORDS_PER_SECTOR: usize = SECTOR_WORDS as usize;

    /// The transport's settings: the CD source open only while a transfer runs, so the core's
    /// (or the program's) polled reads never share the controller with the handler.
    const CONFIG: Config = Config {
        timeout_vblanks: TIMEOUT_VBLANKS,
        irq_mask_policy: IrqMaskPolicy::OnlyWhileBusy,
        ..Config::DEFAULT
    };

    struct State {
        job: Job,
        destination: *mut u32,
        /// `counted::sectors_landed` when the transfer in flight started.
        mark: u32,
        running: bool,
        last: Status,
    }

    static mut STATE: State = State {
        job: Job::new(0, 0),
        destination: core::ptr::null_mut(),
        mark: 0,
        running: false,
        last: Status::Idle,
    };

    fn state() -> &'static mut State {
        // SAFETY: foreground only (the module documents it), one CPU; the interrupt handler
        // never touches this state, only the transport's own.
        unsafe { &mut *core::ptr::addr_of_mut!(STATE) }
    }

    #[cfg(feature = "core-cd")]
    mod drive {
        use super::Refused;
        use psx_hw::cd::{CMD_GETSTAT, STAT_PLAYING, STAT_READING, STAT_SEEKING};
        use psx_scene_abi::cd_op;

        extern "C" {
            /// The core's slots (`psx_scene_abi::slot`); a hosting program's link script
            /// defines the symbols. `a` is an address: one 32-bit register on the console.
            fn psx_core_client_attach() -> u32;
            fn psx_core_client_detach();
            fn psx_core_cd(op: u32, a: usize, b: u32, c: *mut u8) -> u32;
        }

        /// Take the drive from the core: its stream client, and the drive shown stopped. The
        /// core's command slot proves whatever its last read or Pause left before it sends
        /// the GetStat; the status that comes back must have no activity bit.
        pub(super) fn take() -> Result<(), Refused> {
            // SAFETY: an ABI call that takes and changes nothing but the core's client word.
            if unsafe { psx_core_client_attach() } != 0 {
                return Err(Refused::Client);
            }
            let mut response = [0u8; cd_op::RESPONSE_BYTES];
            // SAFETY: op COMMAND with no parameter bytes writes at most RESPONSE_BYTES into the
            // live buffer.
            let r = unsafe {
                psx_core_cd(
                    cd_op::COMMAND,
                    0,
                    u32::from(CMD_GETSTAT) << 8,
                    response.as_mut_ptr(),
                )
            };
            let active = STAT_PLAYING | STAT_SEEKING | STAT_READING;
            if r & 0xff != cd_op::ACKNOWLEDGED || r >> 8 == 0 || response[0] & active != 0 {
                give_back();
                return Err(Refused::Drive);
            }
            Ok(())
        }

        /// Hand the drive back: the core proves it stopped before its own next command.
        pub(super) fn give_back() {
            // SAFETY: an ABI call; it marks the drive unknown to the core.
            unsafe { psx_core_client_detach() }
        }
    }

    #[cfg(not(feature = "core-cd"))]
    mod drive {
        use super::Refused;

        /// The caller handed the controller over (see the module documentation).
        #[allow(clippy::unnecessary_wraps, reason = "the core variant can refuse")]
        pub(super) fn take() -> Result<(), Refused> {
            Ok(())
        }

        pub(super) fn give_back() {}
    }

    /// Start a transfer of `sectors` at `lba` into `destination`; the transport's count marked.
    #[optimize(size)]
    fn submit(lba: u32, sectors: u32, destination: *mut u32) -> bool {
        let s = state();
        s.mark = counted::sectors_landed();
        // SAFETY: `destination` holds `sectors` sectors, as `begin`'s caller vouched for the
        // whole chunk (a restart writes its tail).
        let request = unsafe { Request::new_raw(lba, sectors, destination) };
        counted::submit(request).is_ok()
    }

    /// The transport detached and the drive handed back: the end of every prefetch, and of a
    /// [`begin`] the transport refused. The transport is idle whenever this runs (a terminal
    /// status, a cancel that waited for one, or no transfer started), so it detaches; a refusal
    /// leaves the CD source closed all the same. One out-of-line body for [`finish`] and `begin`.
    #[inline(never)]
    #[optimize(size)]
    fn release() {
        let _ = counted::uninstall();
        drive::give_back();
    }

    /// End the prefetch: [`release`], `status` kept for [`poll`].
    #[inline(never)]
    #[optimize(size)]
    fn finish(status: Status) -> Status {
        release();
        let s = state();
        s.running = false;
        s.last = status;
        status
    }

    /// Start reading `sectors` sectors at program-relative `lba` (the disc base applies, as for
    /// every SDK read) into `destination`, and return: the drive has its first command.
    ///
    /// # Errors
    ///
    /// [`Refused`]: nothing was started and the drive is as it was.
    ///
    /// # Safety
    ///
    /// `destination` must be word-aligned and valid for writes of `sectors * 2048` bytes, and
    /// nothing may read or write them until [`poll`] reports `Done` or `Failed`, or [`cancel`]
    /// returns: the CD interrupt writes them. See the module documentation for who else may
    /// use the drive meanwhile.
    #[optimize(size)]
    pub unsafe fn begin(lba: u32, sectors: u32, destination: *mut u32) -> Result<(), Refused> {
        let s = state();
        if s.running {
            return Err(Refused::Busy);
        }
        if sectors == 0 || destination.is_null() || destination.align_offset(4) != 0 {
            return Err(Refused::Arguments);
        }
        drive::take()?;
        // SAFETY: a token is a logic guard (see `psx_io::periph`): the drive was handed over
        // above, and the transport holds it until `finish` takes it back.
        if counted::install(unsafe { Cd::steal() }, CONFIG).is_err() {
            drive::give_back();
            return Err(Refused::Drive);
        }
        s.job = Job::new(lba, sectors);
        s.destination = destination;
        if !submit(lba, sectors, destination) {
            release();
            return Err(Refused::Drive);
        }
        s.running = true;
        Ok(())
    }

    /// Where the prefetch is. A transfer that failed is started again from its first missing
    /// sector here; an ended prefetch hands the drive back here. Never waits for the drive.
    /// After the end it keeps returning that end until the next [`begin`].
    #[optimize(size)]
    #[allow(
        clippy::must_use_candidate,
        reason = "a call that ignores the answer still restarts a failed transfer or hands the drive back"
    )]
    pub fn poll() -> Status {
        let s = state();
        if !s.running {
            return s.last;
        }
        let report = match counted::status() {
            Engine::Busy => Report::Busy {
                landed: counted::sectors_landed().wrapping_sub(s.mark),
            },
            Engine::Done => Report::Done,
            _ => Report::Failed {
                landed: counted::sectors_landed().wrapping_sub(s.mark),
                code: counted::last_error(),
            },
        };
        match s.job.next(report) {
            Next::Wait(received) => Status::Pending { received },
            Next::Restart { lba, sectors, skip } => {
                let at = s.destination.wrapping_add(skip as usize * WORDS_PER_SECTOR);
                if submit(lba, sectors, at) {
                    Status::Pending { received: skip }
                } else {
                    finish(Status::Failed(counted::last_error()))
                }
            }
            Next::End(status) => finish(status),
        }
    }

    /// Transfers the latest prefetch started: 1, plus one per retry. For diagnostics.
    #[must_use]
    pub fn transfers() -> u32 {
        state().job.transfers()
    }

    /// Stop the prefetch at the next sector and wait (a few milliseconds; a Pause after a long
    /// read can take a few frames) until the drive has stopped, then hand it back. `true` when
    /// the drive stopped on the transport's Pause, or nothing ran; `false` when it did not stop
    /// within [`TIMEOUT_VBLANKS`] and more (the transfer was failed by its watchdog and the drive
    /// is left to the next reader's proof: the core's blocking read proves it before it seeks).
    /// The prefetch then reports `Failed(0)` unless it had already ended. Required before any
    /// blocking read while a prefetch may run.
    #[optimize(size)]
    #[allow(
        clippy::must_use_candidate,
        reason = "the cancel is the point; whether the Pause was proven is for callers that check"
    )]
    pub fn cancel() -> bool {
        let s = state();
        if !s.running {
            return true;
        }
        let stopped = counted::stop_and_wait(TIMEOUT_VBLANKS + 60);
        if !stopped {
            // No phase change for longer than the watchdog: this status fails the transfer.
            let _ = counted::status();
        }
        // A read whose last sector landed before the cancel took effect is complete.
        let landed = counted::sectors_landed().wrapping_sub(s.mark);
        finish(if s.job.complete_with(landed) {
            Status::Done
        } else {
            Status::Failed(0)
        });
        stopped
    }
}

#[cfg(any(target_arch = "mips", doc))]
pub use console::{begin, cancel, poll, transfers};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clean_transfer_counts_up_then_ends() {
        let mut job = Job::new(1000, 25);
        assert_eq!(job.next(Report::Busy { landed: 0 }), Next::Wait(0));
        assert_eq!(job.next(Report::Busy { landed: 7 }), Next::Wait(7));
        assert_eq!(job.next(Report::Done), Next::End(Status::Done));
    }

    #[test]
    fn a_failure_restarts_at_the_first_missing_sector() {
        let mut job = Job::new(1000, 25);
        assert_eq!(
            job.next(Report::Failed {
                landed: 10,
                code: 0x0500_1004
            }),
            Next::Restart {
                lba: 1010,
                sectors: 15,
                skip: 10
            }
        );
        // The second transfer's count adds to what the first stored.
        assert_eq!(job.next(Report::Busy { landed: 3 }), Next::Wait(13));
        assert_eq!(
            job.next(Report::Failed {
                landed: 5,
                code: 0xff00_0006
            }),
            Next::Restart {
                lba: 1015,
                sectors: 10,
                skip: 15
            }
        );
        assert_eq!(job.next(Report::Done), Next::End(Status::Done));
    }

    #[test]
    fn three_failed_transfers_end_the_prefetch_with_the_last_code() {
        let mut job = Job::new(50, 4);
        let fail = |landed, code| Report::Failed { landed, code };
        assert!(matches!(job.next(fail(0, 1)), Next::Restart { .. }));
        assert!(matches!(
            job.next(fail(1, 2)),
            Next::Restart { lba: 51, .. }
        ));
        assert_eq!(
            job.next(fail(0, 0xfa00_0007)),
            Next::End(Status::Failed(0xfa00_0007))
        );
        assert_eq!(job.transfers(), ATTEMPTS);
    }

    #[test]
    fn a_failure_after_the_last_sector_is_a_success() {
        let mut job = Job::new(50, 4);
        assert_eq!(
            job.next(Report::Failed {
                landed: 4,
                code: 0x0500_0001
            }),
            Next::End(Status::Done)
        );
    }

    #[test]
    fn a_cancel_after_the_last_sector_keeps_the_chunk() {
        let mut job = Job::new(50, 4);
        assert!(matches!(
            job.next(Report::Failed { landed: 1, code: 1 }),
            Next::Restart { .. }
        ));
        assert!(!job.complete_with(2));
        assert!(job.complete_with(3));
    }

    #[test]
    fn counts_never_pass_the_chunk() {
        let mut job = Job::new(50, 4);
        assert_eq!(job.next(Report::Busy { landed: 9 }), Next::Wait(4));
        assert_eq!(
            job.next(Report::Failed { landed: 9, code: 1 }),
            Next::End(Status::Done)
        );
    }
}
