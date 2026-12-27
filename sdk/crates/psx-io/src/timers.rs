//! Root counter (timer) MMIO. Three 16-bit counters, each with counter /
//! mode / target registers. Mode bits select the clock source and IRQ
//! behaviour. Register addresses and the mode bits live in
//! [`psx_hw::timers`].

use psx_hw::timers as reg;

/// One of the three root counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Timer {
    /// Dot-clock or system-clock, HSync-gatable.
    Timer0 = 0,
    /// System-clock or HBlank, VSync-gatable.
    Timer1 = 1,
    /// System-clock or system-clock/8.
    Timer2 = 2,
}

impl Timer {
    #[inline(always)]
    const fn base(self) -> u32 {
        reg::block(self as u32)
    }
}

/// Current counter value (0..=65535).
///
/// Root counter 1 counting HBlanks can read one lower than it did just before (hardware test 3.3,
/// records `0x651` to `0x654`: twice in 2.35 million reads). A program that adds up differences
/// takes that for a wrap, 65,535 lines or about four seconds: use [`LineClock`].
#[inline(always)]
pub fn counter(t: Timer) -> u16 {
    // SAFETY: `t.base() + reg::COUNTER` is root counter n's current-value register for n in 0..=2
    // (the `Timer` discriminants): aligned MMIO on every PS1. Reading the counter has no side
    // effects.
    unsafe { crate::read_u32(t.base() + reg::COUNTER) as u16 }
}

/// Set the counter directly.
#[inline(always)]
pub fn set_counter(t: Timer, value: u16) {
    // SAFETY: root counter `t`'s current-value register (see `counter`); a write only reloads the
    // count.
    unsafe { crate::write_u32(t.base() + reg::COUNTER, value as u32) }
}

/// Mode / control register; the bits are [`psx_hw::timers::mode`]. Writing
/// it reconfigures the counter and resets it to 0.
#[inline(always)]
pub fn set_mode(t: Timer, mode: u16) {
    // SAFETY: `t.base() + reg::MODE` is root counter `t`'s mode register (see `counter`); a write
    // reconfigures and resets that counter only.
    unsafe { crate::write_u32(t.base() + reg::MODE, mode as u32) }
}

/// Read the mode register (includes the sticky "reached target" and
/// "reached wrap" bits, [`psx_hw::timers::mode::REACHED_TARGET`] and
/// [`psx_hw::timers::mode::REACHED_WRAP`]).
#[inline(always)]
pub fn mode(t: Timer) -> u16 {
    // SAFETY: `t.base() + reg::MODE` is root counter `t`'s mode register (see `counter`); the read
    // clears the sticky reached bits and touches no memory.
    unsafe { crate::read_u32(t.base() + reg::MODE) as u16 }
}

/// Target value for `reset-on-target` mode.
#[inline(always)]
pub fn set_target(t: Timer, value: u16) {
    // SAFETY: `t.base() + reg::TARGET` is root counter `t`'s target register (see `counter`).
    unsafe { crate::write_u32(t.base() + reg::TARGET, value as u32) }
}

/// Lines [`LineClock`] takes for a counter that stepped back. The console showed one.
const BACK: u16 = 256;

/// Lines gone by, added up from root counter 1.
///
/// The program sets the counter to count HBlanks without a reset
/// (`set_mode(Timer::Timer1, 0x0100)`) and reads the clock at least once every 65,279 lines, a
/// little over four seconds; a longer gap loses whole turns of the counter. A counter that reads
/// up to 256 lower than before has not wrapped: no time has passed, and the next reading counts
/// from the higher value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineClock {
    last: u16,
    lines: u32,
}

impl LineClock {
    /// A clock at 0 lines, from the counter as it reads now.
    #[must_use]
    pub fn start() -> Self {
        Self::starting_at(counter(Timer::Timer1))
    }

    /// A clock at 0 lines, from the reading `now`.
    #[must_use]
    pub const fn starting_at(now: u16) -> Self {
        Self {
            last: now,
            lines: 0,
        }
    }

    /// Lines since the start, wrapping at 2^32.
    #[inline]
    pub fn lines(&mut self) -> u32 {
        self.step_to(counter(Timer::Timer1));
        self.lines
    }

    /// Take the reading `now`; the lines it adds.
    #[inline]
    pub const fn step_to(&mut self, now: u16) -> u16 {
        let step = now.wrapping_sub(self.last);
        if step >= BACK.wrapping_neg() {
            return 0;
        }
        self.last = now;
        self.lines = self.lines.wrapping_add(step as u32);
        step
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reading_that_goes_backwards_is_no_time() {
        for at in [0u16, 1, 5000, u16::MAX] {
            let mut clock = LineClock::starting_at(at);
            assert_eq!(clock.step_to(at.wrapping_add(10)), 10);
            // One lower, as on the console, then on from there: every line counts once.
            assert_eq!(clock.step_to(at.wrapping_add(9)), 0);
            assert_eq!(clock.step_to(at.wrapping_add(10)), 0);
            assert_eq!(clock.step_to(at.wrapping_add(11)), 1);
            assert_eq!(clock.lines, 11);
        }
    }

    #[test]
    fn wraps_and_long_gaps_count_whole() {
        let mut clock = LineClock::starting_at(65_000);
        let mut now = 65_000u16;
        for step in [263, 65_279, 1, 0, 40_000] {
            now = now.wrapping_add(step);
            assert_eq!(clock.step_to(now), step);
        }
        assert_eq!(clock.lines, 263 + 65_279 + 1 + 40_000);
    }
}
