// SPDX-License-Identifier: GPL-2.0-or-later
//! Reads on the [`counted`](crate::counted) transport that a program can ask to keep trying.
//!
//! The same front as [`counted`](crate::counted) ([`start`], [`status`], [`received`],
//! [`cancel`]), except that the program says, each time it asks how a read is going, whether it
//! can go on without it. A read it can ends at its first failure, as the transport's does. For one
//! it cannot, the program calls [`retry`] in its wait: the read is tried again from its first
//! missing sector until it is whole, by the steps of [`psx_io::cd::retry`] (the head moved away
//! and back, single speed after a few failures, a wait while the lid is open). [`status`] says
//! [`Status::Busy`] through all of that and [`received`] only ever grows, so code that decodes a
//! read while it lands needs no change. [`notice`] is what to tell the player meanwhile.
//!
//! The destination is the program's again once [`status`] says [`Status::Done`] or
//! [`Status::Failed`]. A failure that was handed out is final: [`retry`] leaves that read alone,
//! and a program that wants it after all starts it again.
//!
//! Foreground only. A program that uses this module starts all its reads and parks here.

// The bookkeeping is the console's; the host builds it only for its tests.
#![cfg_attr(not(any(target_arch = "mips", test, doc)), allow(dead_code))]

use crate::request::{Request, SubmitError};
use crate::Status;
use psx_io::cd::retry::{Notice, Retry, Step, LID_POLL_VBLANKS};

/// The transport and the drive as the retries use them.
pub(crate) trait Drive {
    fn submit(&mut self, request: Request) -> Result<(), SubmitError>;
    fn status(&mut self) -> Status;
    /// Whether the last transfer is over and the drive stopped, without a look at the watchdog.
    fn idle(&mut self) -> bool;
    fn cancel(&mut self);
    fn last_error(&mut self) -> u32;
    /// Sectors stored since the transport started, wrapping.
    fn landed(&mut self) -> u32;
    /// From the next transfer on.
    fn double_speed(&mut self, on: bool);
    /// One polled GetStat: the drive's status, `None` without an answer. Only while no transfer
    /// runs.
    fn drive_status(&mut self) -> Option<u8>;
    /// One polled Init, its acknowledge only. Only while no transfer runs.
    fn init(&mut self);
    fn vblank(&mut self) -> u32;
}

/// What the transport is doing for the read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Doing {
    /// The read itself, or nothing.
    Read,
    /// Nothing until `at`, then the head moves to `away`.
    Wait,
    /// Moving the head to `away`.
    Away,
    /// The lid is open; look again at `at`.
    Lid,
}

pub(crate) struct Job {
    /// Whether the program reads at double speed.
    double: bool,
    /// What the program asked for.
    request: Request,
    /// Sectors stored by the transfers of this read that have ended.
    stored: u32,
    /// The transport's count when the transfer in flight began.
    mark: u32,
    doing: Doing,
    /// The VBlank `Wait` and `Lid` end at.
    at: u32,
    away: u32,
    retry: Retry,
    /// The transfer in flight, or the last one, is the read's and not in `stored` yet.
    counting: bool,
    /// Nothing follows the transfer in flight: the read was cancelled, or its last sector landed
    /// before a failure.
    over: bool,
    /// The program was told that the read failed, and may have reused its memory.
    dropped: bool,
}

impl Job {
    pub(crate) const fn new(double: bool) -> Self {
        Self {
            double,
            request: Request::park(0),
            stored: 0,
            mark: 0,
            doing: Doing::Read,
            at: 0,
            away: 0,
            retry: Retry::REQUIRED,
            counting: false,
            over: false,
            dropped: false,
        }
    }

    /// Whether a transfer that was asked for is still to come. The transport is idle in between.
    pub(crate) fn between(&self) -> bool {
        self.doing != Doing::Read
    }

    #[optimize(size)]
    pub(crate) fn start<D: Drive>(
        &mut self,
        d: &mut D,
        request: Request,
    ) -> Result<(), SubmitError> {
        // Asked before the speed is set: a refused start must not speed up a retry in flight.
        if self.between() || !d.idle() {
            return Err(SubmitError::QueueFull);
        }
        d.double_speed(self.double);
        let mark = d.landed();
        d.submit(request)?;
        *self = Self {
            request,
            mark,
            counting: true,
            ..Self::new(self.double)
        };
        Ok(())
    }

    pub(crate) fn received<D: Drive>(&self, d: &mut D) -> u32 {
        if self.counting {
            self.stored + d.landed().wrapping_sub(self.mark)
        } else {
            self.stored
        }
    }

    pub(crate) fn cancel<D: Drive>(&mut self, d: &mut D) {
        self.doing = Doing::Read;
        self.over = true;
        d.cancel();
    }

    /// How the read is going. `required`: the program cannot go on without it, and calls
    /// [`Self::retry`].
    pub(crate) fn status<D: Drive>(&mut self, d: &mut D, required: bool) -> Status {
        let status = d.status();
        if status == Status::Busy || self.between() {
            Status::Busy
        } else if self.over {
            Status::Done
        } else if status == Status::Failed && required && !self.dropped {
            Status::Busy
        } else {
            self.dropped |= status == Status::Failed;
            status
        }
    }

    /// Take the next step of a failed read's retries, if one is due.
    #[optimize(size)]
    pub(crate) fn retry<D: Drive>(&mut self, d: &mut D) {
        if self.over || self.dropped || !d.idle() {
            return;
        }
        let now = d.vblank();
        match self.doing {
            Doing::Read if d.last_error() == 0 => return,
            Doing::Wait | Doing::Lid if (now.wrapping_sub(self.at) as i32) < 0 => return,
            Doing::Read | Doing::Lid => {
                self.stored = self.received(d);
                self.counting = false;
                if self.stored >= self.request.sectors {
                    // Every sector landed before the failure (an error on the Pause).
                    self.over = true;
                    return;
                }
                let status = d.drive_status();
                let mut wait = LID_POLL_VBLANKS;
                self.doing = Doing::Lid;
                // A required read is never given up.
                if let Step::Read {
                    init,
                    wait: pause,
                    away,
                    single_speed,
                } = self.retry.next(self.request.lba + self.stored, status)
                {
                    self.doing = Doing::Wait;
                    self.away = away;
                    wait = pause;
                    d.double_speed(self.double && !single_speed);
                    if init {
                        d.init();
                    }
                }
                self.at = now.wrapping_add(wait);
                return;
            }
            Doing::Wait => {
                self.doing = Doing::Away;
                if d.submit(Request::park(self.away)).is_ok() {
                    return;
                }
            }
            // However the move ended.
            Doing::Away => {}
        }
        self.mark = d.landed();
        // SAFETY: `stored` counts sectors of this request, whose memory the program leaves alone
        // until the read is over. Never `None`: a whole read ended above.
        let rest = unsafe { self.request.remaining_after(self.stored) };
        // Refused only while the drive is still stopping: asked again at the next step.
        if rest.is_some_and(|rest| d.submit(rest).is_ok()) {
            self.counting = true;
            self.doing = Doing::Read;
        }
    }

    pub(crate) fn notice<D: Drive>(&self, d: &mut D) -> Notice {
        // The policy's last word stands until the read is over.
        if self.over || self.dropped || (!self.between() && d.last_error() == 0 && d.idle()) {
            Notice::None
        } else {
            self.retry.notice()
        }
    }
}

#[cfg(any(target_arch = "mips", doc))]
mod console {
    use super::{Drive, Job};
    use crate::request::{Request, SubmitError};
    use crate::{counted, Config, Status};
    use psx_hw::cd::{CMD_GETSTAT, CMD_INIT};
    use psx_io::cd::retry::Notice;
    use psx_io::periph::Cd;

    /// Polls for a command's acknowledge: far longer than the milliseconds a drive takes, far
    /// shorter than the blocking helpers' own limit.
    const COMMAND_SPINS: u32 = 32_768;

    struct Counted;

    impl Counted {
        /// Send a command and take the first byte of its answer. The general command helper also
        /// keeps the whole answer and the interrupt enable; the transport's next command sets
        /// that itself.
        #[inline(never)]
        #[optimize(size)]
        fn polled(command: u8) -> Option<u8> {
            // SAFETY: a token is a logic guard. No transfer runs (the trait's contract), so the
            // transport is not using the controller and its interrupt source is closed.
            let mut cd = unsafe { Cd::steal() };
            cd.set_irq_enable_mask(0);
            cd.acknowledge_all_and_reset_parameters();
            cd.discard_response();
            cd.send_command_byte(command);
            for _ in 0..COMMAND_SPINS {
                if cd.irq_flag_value() != 0 {
                    let status = cd.read_response_byte();
                    cd.discard_response();
                    cd.acknowledge_all_and_reset_parameters();
                    return Some(status);
                }
            }
            None
        }
    }

    impl Drive for Counted {
        fn submit(&mut self, request: Request) -> Result<(), SubmitError> {
            counted::submit(request)
        }
        fn status(&mut self) -> Status {
            counted::status()
        }
        #[inline(never)]
        fn idle(&mut self) -> bool {
            counted::is_idle()
        }
        fn cancel(&mut self) {
            counted::cancel();
        }
        fn last_error(&mut self) -> u32 {
            counted::last_error()
        }
        fn landed(&mut self) -> u32 {
            counted::sectors_landed()
        }
        fn double_speed(&mut self, on: bool) {
            counted::set_double_speed(on);
        }
        fn drive_status(&mut self) -> Option<u8> {
            Self::polled(CMD_GETSTAT)
        }
        fn init(&mut self) {
            let _ = Self::polled(CMD_INIT);
        }
        fn vblank(&mut self) -> u32 {
            psx_rt::interrupts::vblank_count()
        }
    }

    static mut JOB: Job = Job::new(true);

    fn job() -> &'static mut Job {
        // SAFETY: foreground only (the module documents it), one CPU; the interrupt handler
        // never touches this state, only the transport's own.
        unsafe { &mut *core::ptr::addr_of_mut!(JOB) }
    }

    /// Install the transport ([`counted::ensure_installed`]). `config` must be
    /// [`IrqMaskPolicy::OnlyWhileBusy`](crate::IrqMaskPolicy): between two attempts the drive is
    /// asked how it is by polling.
    #[must_use]
    pub fn install(config: Config) -> bool {
        *job() = Job::new(config.double_speed);
        counted::ensure_installed(config)
    }

    /// Start a read or a park. A retry asks for the rest of the same request.
    ///
    /// # Errors
    ///
    /// As [`counted::submit`]; [`SubmitError::QueueFull`] too while a read is being retried.
    pub fn start(request: Request) -> Result<(), SubmitError> {
        job().start(&mut Counted, request)
    }

    /// How the latest read is going. With `required` a failed one is still [`Status::Busy`]: the
    /// caller waits for it and calls [`retry`]. Without, it is [`Status::Failed`] and
    /// [`counted::last_error`] says why; it then stays `Failed`, `required` or not, until the next
    /// [`start`]. A cancelled read is [`Status::Done`]. A read that is being retried ends whole or
    /// by [`cancel`], so a program that no longer needs it cancels it.
    #[must_use]
    pub fn status(required: bool) -> Status {
        job().status(&mut Counted, required)
    }

    /// Try a failed read again: takes the next step if one is due and waits for the drive only
    /// for the acknowledge of a polled GetStat and, now and then, of an Init. Call it once a VBlank
    /// or more while waiting for a read the program cannot go on without, and at no other time.
    /// Returns whether the read has failed. While it has not, a [`notice`] on the screen can only
    /// have ended.
    #[must_use]
    #[inline(always)]
    pub fn retry() -> bool {
        // One load each while nothing has failed: the wait may be a decoder's inner loop.
        let failed = job().between() || counted::last_error() != 0;
        if failed {
            step();
        }
        failed
    }

    #[inline(never)]
    #[optimize(size)]
    fn step() {
        job().retry(&mut Counted);
    }

    /// Sectors of the latest read in place, from its first.
    #[must_use]
    pub fn received() -> u32 {
        job().received(&mut Counted)
    }

    /// Stop the read at its next sector; [`status`] is `Busy` until the drive has stopped.
    pub fn cancel() {
        job().cancel(&mut Counted);
    }

    /// Whether the drive is stopped and no read holds it, or is about to be retried.
    #[must_use]
    pub fn is_idle() -> bool {
        !job().between() && Counted.idle()
    }

    /// Failures in a row of the latest read without a new sector.
    #[must_use]
    pub fn failures() -> u32 {
        job().retry.failures()
    }

    /// What to tell the player.
    #[must_use]
    pub fn notice() -> Notice {
        job().notice(&mut Counted)
    }
}

#[cfg(any(target_arch = "mips", doc))]
pub use console::{cancel, failures, install, is_idle, notice, received, retry, start, status};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::vec;
    use std::vec::Vec;

    /// A transport that ends each request as scripted: the sectors it stores, then a failure
    /// code (0 for none).
    struct Fake {
        script: VecDeque<(u32, u32)>,
        requests: Vec<(u32, u32, bool)>,
        last: Option<Request>,
        status: Status,
        error: u32,
        landed: u32,
        double: bool,
        lid: u32,
        inits: u32,
        now: u32,
    }

    const BAD: u32 = 0x0503_0604;

    impl Fake {
        fn new(script: &[(u32, u32)]) -> Self {
            Self {
                script: script.iter().copied().collect(),
                requests: vec![],
                last: None,
                status: Status::Idle,
                error: 0,
                landed: 1000,
                double: true,
                lid: 0,
                inits: 0,
                now: 0,
            }
        }
    }

    impl Drive for Fake {
        fn submit(&mut self, r: Request) -> Result<(), SubmitError> {
            assert_ne!(self.status, Status::Busy);
            self.requests.push((r.lba, r.sectors, self.double));
            self.last = Some(r);
            self.status = Status::Busy;
            self.error = 0;
            Ok(())
        }
        fn status(&mut self) -> Status {
            if self.status == Status::Busy {
                // Busy once more, then over.
                let (_, sectors, _) = *self.requests.last().unwrap();
                let (stored, error) = self.script.pop_front().unwrap_or((sectors, 0));
                self.landed += stored;
                self.error = error;
                self.status = if error == 0 {
                    Status::Done
                } else {
                    Status::Failed
                };
                return Status::Busy;
            }
            self.status
        }
        fn idle(&mut self) -> bool {
            // The drive moves on at each look, as it would with time.
            self.status() != Status::Busy
        }
        fn cancel(&mut self) {
            if self.status == Status::Busy {
                self.status = Status::Failed;
                self.error = 0;
            }
        }
        fn last_error(&mut self) -> u32 {
            self.error
        }
        fn landed(&mut self) -> u32 {
            self.landed
        }
        fn double_speed(&mut self, on: bool) {
            self.double = on;
        }
        fn drive_status(&mut self) -> Option<u8> {
            assert_ne!(self.status, Status::Busy);
            if self.lid > 0 {
                self.lid -= 1;
                return Some(0x10);
            }
            Some(0x02)
        }
        fn init(&mut self) {
            assert_ne!(self.status, Status::Busy);
            self.inits += 1;
        }
        fn vblank(&mut self) -> u32 {
            self.now
        }
    }

    fn started(f: &mut Fake) -> Job {
        let mut job = Job::new(true);
        // Whole and never freed: a retry points into it.
        let buffer = vec![0u32; 10 * 512].leak();
        // SAFETY: the fake never writes the destination, and it lives on.
        let request = unsafe { Request::new_raw(9000, 10, buffer.as_mut_ptr()) };
        job.start(f, request).unwrap();
        job
    }

    /// One look of a program that cannot go on without the read.
    fn ask(job: &mut Job, f: &mut Fake) -> Status {
        job.retry(f);
        job.status(f, true)
    }

    /// Ask until the read ends; the count must never go back. The VBlanks it took.
    fn run(job: &mut Job, f: &mut Fake) -> u32 {
        let begin = f.now;
        let mut received = 0;
        loop {
            let status = ask(job, f);
            let r = job.received(f);
            assert!(r >= received && r <= 10, "{received} then {r}");
            received = r;
            if status == Status::Done {
                assert_eq!(received, 10);
                return f.now - begin;
            }
            assert_eq!(status, Status::Busy);
            f.now += 1;
            assert!(f.now < 100_000);
        }
    }

    #[test]
    fn a_clean_read_is_one_request() {
        let mut f = Fake::new(&[]);
        let mut job = started(&mut f);
        run(&mut job, &mut f);
        assert_eq!(f.requests, [(9000, 10, true)]);
        assert_eq!(job.notice(&mut f), Notice::None);
    }

    #[test]
    fn one_failure_moves_the_head_away_and_reads_the_rest() {
        let mut f = Fake::new(&[(4, BAD)]);
        let mut job = started(&mut f);
        run(&mut job, &mut f);
        assert_eq!(
            f.requests,
            [(9000, 10, true), (6753, 1, true), (9004, 6, true)]
        );
    }

    #[test]
    fn twenty_failures_in_a_row_end_whole_at_single_speed_then_double_again() {
        let mut script = vec![(3, BAD)];
        for _ in 0..19 {
            // The move away stores its own sector: it must not count as the read's.
            script.extend([(1, 0), (0, BAD)]);
        }
        let mut f = Fake::new(&script);
        let mut job = started(&mut f);
        run(&mut job, &mut f);
        assert_eq!(f.requests.len(), 41);
        assert_eq!(*f.requests.last().unwrap(), (9003, 7, false));
        assert_eq!(f.inits, 2);
        assert_eq!(job.notice(&mut f), Notice::None, "the read is whole");
        let mut buffer = [0u32; 1];
        // SAFETY: as in `started`.
        let request = unsafe { Request::new_raw(50, 2, buffer.as_mut_ptr()) };
        job.start(&mut f, request).unwrap();
        assert!(
            f.requests.last().unwrap().2,
            "the next read is at double speed"
        );
        assert_eq!(job.notice(&mut f), Notice::None);
    }

    #[test]
    fn a_move_that_fails_does_not_matter() {
        let mut f = Fake::new(&[(0, BAD), (0, BAD), (10, 0)]);
        let mut job = started(&mut f);
        run(&mut job, &mut f);
        assert_eq!(f.requests.len(), 3);
    }

    #[test]
    fn an_open_lid_is_waited_out() {
        let mut f = Fake::new(&[(2, 0x0511_0708)]);
        f.lid = 40;
        let mut job = started(&mut f);
        let mut told = false;
        while f.lid > 0 {
            assert_eq!(ask(&mut job, &mut f), Status::Busy);
            told |= job.notice(&mut f) == Notice::Lid;
            f.now += 1;
        }
        assert!(told);
        assert_eq!(
            f.requests.len(),
            1,
            "no command but GetStat with the lid open"
        );
        run(&mut job, &mut f);
        assert_eq!(job.notice(&mut f), Notice::None);
        assert_eq!(f.inits, 1);
        assert_eq!(f.requests.last().unwrap(), &(9002, 8, true));
    }

    #[test]
    fn a_read_can_become_required_until_its_failure_is_handed_out() {
        let mut f = Fake::new(&[(4, BAD)]);
        let mut job = started(&mut f);
        // Over after this look, but the program has only heard that it runs.
        assert_eq!(job.status(&mut f, false), Status::Busy);
        assert_eq!(f.status, Status::Failed);
        run(&mut job, &mut f);
        assert_eq!(f.requests.last().unwrap(), &(9004, 6, true));
    }

    #[test]
    fn a_read_the_program_was_told_failed_is_never_retried() {
        let mut f = Fake::new(&[(4, BAD)]);
        let mut job = started(&mut f);
        while job.status(&mut f, false) == Status::Busy {}
        assert_eq!(job.status(&mut f, false), Status::Failed);
        assert_eq!(job.received(&mut f), 4);
        // Its memory may hold something else by now, whatever the program waits for next.
        for _ in 0..100 {
            assert_eq!(ask(&mut job, &mut f), Status::Failed);
            f.now += 1;
        }
        assert_eq!(f.requests.len(), 1);
        assert_eq!(job.notice(&mut f), Notice::None);
        // The next read is retried as any other.
        f.script = [(0, BAD)].into();
        let buffer = vec![0u32; 2 * 512].leak();
        // SAFETY: as in `started`.
        let request = unsafe { Request::new_raw(50, 2, buffer.as_mut_ptr()) };
        job.start(&mut f, request).unwrap();
        while ask(&mut job, &mut f) == Status::Busy {
            f.now += 1;
        }
        assert_eq!(f.requests.last().unwrap(), &(50, 2, true));
        assert_eq!(f.requests.len(), 4);
    }

    #[test]
    fn a_park_that_is_retried_still_stores_one_word() {
        let mut f = Fake::new(&[(0, BAD)]);
        let mut job = Job::new(true);
        let park = Request::park(9001);
        job.start(&mut f, park).unwrap();
        while ask(&mut job, &mut f) == Status::Busy {
            f.now += 1;
        }
        assert_eq!(f.requests.len(), 3);
        assert_eq!(f.last, Some(park));
    }

    #[test]
    fn a_refused_start_does_not_change_the_speed_of_a_retry() {
        let mut f = Fake::new(&[(0, BAD), (1, 0), (0, BAD), (1, 0), (0, BAD), (1, 0)]);
        let mut job = started(&mut f);
        while f.requests.len() < 7 {
            let _ = ask(&mut job, &mut f);
            f.now += 1;
        }
        assert_eq!(f.requests[6], (9000, 10, false));
        f.status = Status::Busy;
        assert_eq!(
            job.start(&mut f, Request::park(50)),
            Err(SubmitError::QueueFull)
        );
        assert!(!f.double);
    }

    #[test]
    fn a_failure_after_the_last_sector_is_a_whole_read() {
        let mut f = Fake::new(&[(10, BAD)]);
        let mut job = started(&mut f);
        run(&mut job, &mut f);
        assert_eq!(f.requests.len(), 1);
    }

    #[test]
    fn a_cancel_ends_every_step() {
        // How far into the retries the cancel comes.
        for calls in 0..60 {
            let mut f = Fake::new(&[
                (4, BAD),
                (1, 0),
                (0, BAD),
                (1, 0),
                (0, BAD),
                (1, 0),
                (0, BAD),
            ]);
            let mut job = started(&mut f);
            for _ in 0..calls {
                if ask(&mut job, &mut f) == Status::Done {
                    break;
                }
                f.now += 1;
            }
            job.cancel(&mut f);
            let asked = f.requests.len();
            for _ in 0..10 {
                let _ = ask(&mut job, &mut f);
                f.now += 100;
            }
            assert_ne!(ask(&mut job, &mut f), Status::Busy);
            assert_eq!(f.requests.len(), asked, "cancelled after {calls}");
            let mut buffer = [0u32; 1];
            // SAFETY: as in `started`.
            let request = unsafe { Request::new_raw(50, 2, buffer.as_mut_ptr()) };
            job.start(&mut f, request).unwrap();
        }
    }
}
