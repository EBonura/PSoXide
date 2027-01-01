// SPDX-License-Identifier: GPL-2.0-or-later
//! What to do after a failed disc read: the decisions, with no hardware access.
//!
//! A worn disc, a marginal recordable or an opened lid fails reads that a program cannot go on
//! without (the room behind a door). `psx_cdstream::required` carries this policy out on the
//! interrupt transport. The steady reads of [`SectorReader`](super::reader::SectorReader) and the
//! resident scene core keep trying in an order of their own. A reader carries the steps out with
//! its own commands:
//!
//! 1. After a failure the reader sends one GetStat and calls [`Retry::next`] with the first
//!    sector it does not have and the answer. What failed makes no difference: a lid that was
//!    opened is in that answer.
//! 2. It does what the returned [`Step`] says, and reads again from that sector: what landed is
//!    kept.
//! 3. It throws the [`Retry`] away when the read is whole (the next read is at double speed again).
//!
//! The order of the attempts: the head moves away and back before each one; from the third in a
//! row without a new sector on they are at single speed, each waits a little, and
//! [`Retry::notice`] says so, for a program to put on the screen; every eighth starts the drive
//! over with Init. A sector gained starts the count again, but not the speed.
//!
//! # The lid
//!
//! Bit 4 of the drive status is set while the lid is open and stays set, after it is closed,
//! until a GetStat has reported it. So the lid is closed when a GetStat reads the bit clear.
//! While it is open the reader waits and asks again ([`Step::Lid`]); none of that counts as an
//! attempt. This is the documented behaviour; no lid test has been run on a console.

/// Drive status bit 4: the lid is open, or was since the last GetStat.
pub const STATUS_LID: u8 = 0x10;

/// VBlanks between two looks at an open lid.
pub const LID_POLL_VBLANKS: u32 = 15;

/// VBlanks a disc gets to spin up after the lid closed or the drive was started over.
pub const SPIN_UP_VBLANKS: u32 = 60;

/// VBlanks between attempts once several in a row brought nothing.
pub const PAUSE_VBLANKS: u32 = 30;

/// Attempts in a row without a new sector before single speed.
const SINGLE_SPEED_AFTER: u32 = 3;

/// Attempts in a row without a new sector before [`Notice::Reading`].
const NOTICE_AFTER: u32 = 3;

/// One attempt in this many starts the drive over.
const INIT_EVERY: u32 = 8;

/// How far the head moves away between attempts, in sectors: half a minute of disc.
const AWAY_SECTORS: u32 = 2250;

/// The reader's next step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::exhaustive_enums)] // a reader carries out every step
pub enum Step {
    /// Try again: start the drive over with Init if `init`, wait `wait` VBlanks, move the head to
    /// `away`, then read from the first missing sector at the speed given.
    Read {
        /// Send Init first.
        init: bool,
        /// VBlanks to let pass before the head moves.
        wait: u32,
        /// Sector to move the head to first, in the caller's numbering. How that ends does not
        /// matter.
        away: u32,
        /// Read at single speed.
        single_speed: bool,
    },
    /// The lid is open: send a GetStat after [`LID_POLL_VBLANKS`] and call [`Retry::next`] again.
    Lid,
    /// The limit is reached, and stays so without a new sector. Never with [`Retry::REQUIRED`].
    GiveUp,
}

/// What a program should tell the player while a read is being retried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::exhaustive_enums)] // a program has words for each
pub enum Notice {
    /// Nothing: the read is going, or has just begun to be tried again.
    None,
    /// The disc cannot be read at this place and is being tried again.
    Reading,
    /// The lid is open.
    Lid,
}

/// One read's attempts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retry {
    /// Attempts allowed in a row without a new sector; 0 for no limit.
    limit: u32,
    /// Failures in a row at `sector`.
    failures: u32,
    /// The first missing sector at the last failure.
    sector: u32,
    slow: bool,
    lid: bool,
}

impl Retry {
    /// A read the program cannot go on without: it never gives up.
    pub const REQUIRED: Self = Self::limited(0);

    /// A read that gives up after `limit` failures in a row without a new sector (0: never).
    #[must_use]
    pub const fn limited(limit: u32) -> Self {
        Self {
            limit,
            failures: 0,
            sector: 0,
            slow: false,
            lid: false,
        }
    }

    /// A read ended without its sectors from `sector` on, or the lid was open at the last look.
    /// `status` is the answer to a GetStat sent just now, `None` when there was none.
    #[must_use]
    pub fn next(&mut self, sector: u32, status: Option<u8>) -> Step {
        // No answer says nothing new about a lid known to be open.
        if status.map_or(self.lid, |s| s & STATUS_LID != 0) {
            self.lid = true;
            return Step::Lid;
        }
        if sector != self.sector {
            self.failures = 0;
            self.sector = sector;
        }
        let mut init = self.lid;
        if init {
            // Closed again. That was no attempt.
            self.lid = false;
        } else {
            self.failures += 1;
            if self.limit != 0 && self.failures >= self.limit {
                return Step::GiveUp;
            }
            self.slow |= self.failures >= SINGLE_SPEED_AFTER;
            init = self.failures.is_multiple_of(INIT_EVERY);
        }
        Step::Read {
            init,
            wait: if init {
                SPIN_UP_VBLANKS
            } else if self.failures >= NOTICE_AFTER {
                PAUSE_VBLANKS
            } else {
                0
            },
            away: if sector >= AWAY_SECTORS {
                sector - AWAY_SECTORS
            } else {
                sector + AWAY_SECTORS
            },
            single_speed: self.slow,
        }
    }

    /// What to tell the player.
    #[must_use]
    pub const fn notice(&self) -> Notice {
        if self.lid {
            Notice::Lid
        } else if self.failures >= NOTICE_AFTER {
            Notice::Reading
        } else {
            Notice::None
        }
    }

    /// Failures in a row without a new sector.
    #[must_use]
    pub const fn failures(&self) -> u32 {
        self.failures
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(step: Step) -> (bool, u32, u32, bool) {
        match step {
            Step::Read {
                init,
                wait,
                away,
                single_speed,
            } => (init, wait, away, single_speed),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_first_failure_moves_the_head_and_reads_again_at_once() {
        let mut r = Retry::REQUIRED;
        assert_eq!(read(r.next(5000, Some(2))), (false, 0, 2750, false));
        assert_eq!(r.notice(), Notice::None);
        let mut r = Retry::REQUIRED;
        assert_eq!(read(r.next(100, None)).2, 2350);
    }

    #[test]
    fn failures_in_a_row_slow_down_then_tell_the_player_then_start_the_drive_over() {
        let mut r = Retry::REQUIRED;
        let steps: [_; 8] = core::array::from_fn(|_| {
            let (init, wait, _, single) = read(r.next(9000, Some(2)));
            (init, wait, single, r.notice())
        });
        let (quiet, told) = (Notice::None, Notice::Reading);
        assert_eq!(steps[0], (false, 0, false, quiet));
        assert_eq!(steps[1], (false, 0, false, quiet));
        assert_eq!(steps[2], (false, PAUSE_VBLANKS, true, told));
        assert_eq!(steps[3], (false, PAUSE_VBLANKS, true, told));
        assert_eq!(steps[6], (false, PAUSE_VBLANKS, true, told));
        assert_eq!(steps[7], (true, SPIN_UP_VBLANKS, true, told));
    }

    #[test]
    fn a_required_read_never_gives_up_and_a_limited_one_does() {
        let mut r = Retry::REQUIRED;
        for _ in 0..100_000 {
            assert_ne!(r.next(1, None), Step::GiveUp);
        }
        let mut r = Retry::limited(3);
        assert_ne!(r.next(1, None), Step::GiveUp);
        assert_ne!(r.next(1, None), Step::GiveUp);
        assert_eq!(r.next(1, None), Step::GiveUp);
        assert_eq!(r.next(1, None), Step::GiveUp);
        assert_ne!(r.next(2, None), Step::GiveUp);
    }

    #[test]
    fn a_new_sector_starts_the_count_again_but_keeps_the_speed() {
        let mut r = Retry::REQUIRED;
        for _ in 0..5 {
            let _ = r.next(9000, Some(2));
        }
        assert_eq!(read(r.next(9001, Some(2))), (false, 0, 6751, true));
        assert_eq!(r.notice(), Notice::None);
    }

    #[test]
    fn an_open_lid_waits_without_spending_attempts() {
        for answer in [0x10, 0x12, 0x11] {
            let mut r = Retry::limited(1);
            assert_eq!(r.next(9000, Some(answer)), Step::Lid);
            assert_eq!(r.notice(), Notice::Lid);
            for _ in 0..1000 {
                assert_eq!(r.next(9000, Some(0x10)), Step::Lid);
            }
            assert_eq!(r.next(9000, None), Step::Lid);
            assert_eq!(
                read(r.next(9000, Some(0x02))),
                (true, SPIN_UP_VBLANKS, 6750, false)
            );
            assert_eq!(r.notice(), Notice::None);
        }
    }
}
