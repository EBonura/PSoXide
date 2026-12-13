//! Fixed-timestep game clock shared by every PSoXide game.
//!
//! Game logic runs in fixed ticks of a whole number of VBlanks; rendering runs
//! as often as the frame cost allows and shows the latest tick (optionally
//! interpolated with [`FixedClock::phase_q12`]). Logic speed then never
//! depends on how long a frame takes to draw.
//!
//! Each game picks its own [`TickConfig`] (tick rate and catch-up policy);
//! the functions are the same everywhere, so behaviour and the
//! [`TickStats`] consistency counters mean the same thing in every game.
//!
//! The clock never reads hardware. Callers pass the current VBlank count
//! (`psx_rt::interrupts::vblank_count()` on the console), which keeps every
//! rule host-testable.
//!
//! ```
//! use psx_tick::{FixedClock, TickConfig, TickRate};
//! let now = 100;
//! let mut clock = FixedClock::new(TickConfig::new(TickRate::HZ60), now);
//! // A frame that took three VBlanks owes three ticks.
//! let mut ran = 0;
//! while clock.due(now + 2) {
//!     ran += 1; // simulate one tick
//! }
//! clock.end_frame();
//! assert_eq!(ran, 3);
//! ```
#![no_std]

/// Tick length in VBlanks: 1 is 60 Hz on NTSC, 2 is 30 Hz, 3 is 20 Hz.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct TickRate(u16);

impl TickRate {
    /// One tick per VBlank (60 Hz NTSC, 50 Hz PAL).
    pub const HZ60: TickRate = TickRate(1);
    /// One tick every second VBlank.
    pub const HZ30: TickRate = TickRate(2);
    /// One tick every third VBlank.
    pub const HZ20: TickRate = TickRate(3);

    /// One tick every `vblanks` VBlanks (0 is treated as 1).
    #[must_use]
    pub const fn every_vblanks(vblanks: u16) -> TickRate {
        TickRate(if vblanks == 0 { 1 } else { vblanks })
    }

    /// Tick length in VBlanks.
    pub const fn vblanks(self) -> u16 {
        self.0
    }
}

/// What to do when a frame falls further behind than the game allows.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CatchUp {
    /// Run every owed tick before the next render. Logic time never drops.
    Unbounded,
    /// Run at most this many ticks per frame, render, and carry the rest of
    /// the debt into the next frames. Logic time never drops; a long stall is
    /// caught up over several rendered frames instead of one frozen burst.
    Interleave(u16),
    /// Run at most this many ticks per frame and drop the rest of the debt
    /// (counted in [`TickStats::dropped`]). Game time then falls behind real
    /// time, so use it only where a burst would be worse than a slowdown.
    Cap(u16),
}

/// A game's clock settings.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct TickConfig {
    /// Tick length.
    pub rate: TickRate,
    /// Catch-up policy.
    pub catch_up: CatchUp,
}

impl TickConfig {
    /// `rate` with unbounded catch-up.
    pub const fn new(rate: TickRate) -> TickConfig {
        TickConfig {
            rate,
            catch_up: CatchUp::Unbounded,
        }
    }

    /// At most `max_ticks` ticks per frame, the rest carried forward.
    pub const fn with_interleave(self, max_ticks: u16) -> TickConfig {
        TickConfig {
            rate: self.rate,
            catch_up: CatchUp::Interleave(if max_ticks == 0 { 1 } else { max_ticks }),
        }
    }

    /// At most `max_ticks` ticks per frame, the rest dropped.
    pub const fn with_cap(self, max_ticks: u16) -> TickConfig {
        TickConfig {
            rate: self.rate,
            catch_up: CatchUp::Cap(if max_ticks == 0 { 1 } else { max_ticks }),
        }
    }
}

/// The fastest a game may change the picture: the fewest VBlanks between two
/// display flips.
///
/// Every PSoXide game is capped at [`PresentCap::HZ30`] (a flip at most every
/// second VBlank, 30 fps NTSC and 25 fps PAL) unless it opts out by name with
/// [`PresentCap::UNCAPPED`]. A frame built inside one VBlank interval then waits
/// for the next flip slot instead of flipping at 60 for a moment and falling back,
/// which reads as a stutter. Frames slower than the cap are untouched: the cap
/// bounds the rate from above and never speeds anything up.
///
/// `psx-rt` enforces it where the flip happens (see
/// `psx_rt::interrupts::set_present_cap`); [`FlipGate`] is the same rule as pure
/// logic, so it is host-testable and a tool can check a recorded run against it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct PresentCap(u8);

impl PresentCap {
    /// At most one flip every second VBlank (30 fps NTSC, 25 PAL): the default.
    pub const HZ30: PresentCap = PresentCap(2);
    /// A flip on every VBlank (60 fps NTSC, 50 PAL). The explicit opt-out, for a
    /// game that deliberately targets the full display rate.
    pub const UNCAPPED: PresentCap = PresentCap(1);

    /// At most one flip every `vblanks` VBlanks (0 is treated as 1).
    pub const fn every_vblanks(vblanks: u8) -> PresentCap {
        PresentCap(if vblanks == 0 { 1 } else { vblanks })
    }

    /// The fewest VBlanks between two flips.
    #[must_use]
    pub const fn min_vblanks(self) -> u8 {
        self.0
    }
}

impl Default for PresentCap {
    /// [`PresentCap::HZ30`].
    fn default() -> PresentCap {
        PresentCap::HZ30
    }
}

/// Buckets in [`FlipHistogram`]: flips 0 to 6 VBlanks after the previous one,
/// and the last bucket for 7 or more.
pub const FLIP_HISTOGRAM_BUCKETS: usize = 8;

/// How many flips came `k` VBlanks after the one before.
///
/// `psx-rt` keeps one in RAM (`psx_rt::interrupts::flip_histogram`, read with
/// [`from_buckets`](Self::from_buckets)), so a run's
/// flip pacing can be read off a frame dump or a RAM watch and checked with
/// [`below`](Self::below).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct FlipHistogram {
    buckets: [u32; FLIP_HISTOGRAM_BUCKETS],
}

impl FlipHistogram {
    /// `buckets()[k]`: flips `k` VBlanks after the previous one (the last bucket
    /// is "that many or more"). The first flip after a reset has no previous one
    /// and is counted in the last bucket.
    #[must_use]
    pub const fn buckets(&self) -> &[u32; FLIP_HISTOGRAM_BUCKETS] {
        &self.buckets
    }

    /// The histogram of `buckets` as `psx_rt::interrupts::flip_histogram` returns it.
    #[must_use]
    pub const fn from_buckets(buckets: [u32; FLIP_HISTOGRAM_BUCKETS]) -> FlipHistogram {
        FlipHistogram { buckets }
    }

    /// Flips that came sooner than `min_vblanks` after the one before: zero for
    /// a game that honours its cap.
    #[must_use]
    pub fn below(&self, min_vblanks: u8) -> u32 {
        let end = usize::from(min_vblanks).min(FLIP_HISTOGRAM_BUCKETS);
        self.buckets[..end].iter().sum()
    }

    /// All flips counted.
    #[must_use]
    pub fn total(&self) -> u32 {
        self.buckets.iter().sum()
    }

    fn record(&mut self, interval: u32) {
        let k = (interval as usize).min(FLIP_HISTOGRAM_BUCKETS - 1);
        self.buckets[k] = self.buckets[k].saturating_add(1);
    }
}

/// The presentation cap as a state machine, one call per VBlank edge: the
/// reference for what `psx-rt`'s VBlank handler does with a queued flip.
///
/// ```
/// use psx_tick::{FlipGate, PresentCap};
/// let mut gate = FlipGate::new(PresentCap::HZ30);
/// // A flip wanted on every edge is granted on every second one.
/// let granted: Vec<bool> = (0..6).map(|_| gate.edge(true)).collect();
/// assert_eq!(granted, [true, false, true, false, true, false]);
/// assert_eq!(gate.histogram().below(2), 0);
/// ```
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FlipGate {
    min: u32,
    hold: u32,
    age: u32,
    histogram: FlipHistogram,
}

impl FlipGate {
    /// A gate with `cap`, free to flip at the first edge.
    #[must_use]
    pub const fn new(cap: PresentCap) -> FlipGate {
        FlipGate {
            min: cap.min_vblanks() as u32,
            hold: 0,
            age: FLIP_HISTOGRAM_BUCKETS as u32 - 1,
            histogram: FlipHistogram {
                buckets: [0; FLIP_HISTOGRAM_BUCKETS],
            },
        }
    }

    /// One VBlank edge. `flip_wanted` is whether a finished frame is waiting to
    /// be shown. Returns whether the flip was applied: it is held back while
    /// fewer than the cap's VBlanks have passed since the last one.
    pub fn edge(&mut self, flip_wanted: bool) -> bool {
        let flipped = flip_wanted && self.hold == 0;
        if flipped {
            self.histogram.record(self.age);
            self.age = 0;
            self.hold = self.min;
        }
        self.hold = self.hold.saturating_sub(1);
        self.age = self.age.saturating_add(1);
        flipped
    }

    /// The flip intervals so far.
    #[must_use]
    pub const fn histogram(&self) -> FlipHistogram {
        self.histogram
    }
}

/// Buckets in [`TickStats::ticks_per_frame`]; the last one collects
/// every frame with that many ticks or more.
pub const TICK_HISTOGRAM_BUCKETS: usize = 9;

/// Frame-consistency counters since construction or [`FixedClock::reset_stats`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct TickStats {
    /// Frames closed with [`FixedClock::end_frame`].
    pub frames: u32,
    /// Ticks run.
    pub ticks: u32,
    /// Ticks the catch-up cap dropped (only [`CatchUp::Cap`] drops any).
    pub dropped: u32,
    /// Most ticks any single frame ran.
    pub max_frame_ticks: u16,
    /// `ticks_per_frame[k]`: frames that ran `k` ticks (the last bucket is
    /// "that many or more"). A steady game sits in one or two buckets.
    pub ticks_per_frame: [u32; TICK_HISTOGRAM_BUCKETS],
}

/// Fixed-timestep clock. See the crate docs.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FixedClock {
    rate: u16,
    cap: u16,
    drop_excess: bool,
    next_due: u32,
    tick: u32,
    frame_ticks: u16,
    stats: TickStats,
}

#[inline(always)]
fn reached(now: u32, target: u32) -> bool {
    now.wrapping_sub(target) < 0x8000_0000
}

impl FixedClock {
    /// A clock whose first tick is due at VBlank `first_due`.
    pub const fn new(config: TickConfig, first_due: u32) -> FixedClock {
        FixedClock {
            rate: config.rate.vblanks(),
            cap: match config.catch_up {
                CatchUp::Unbounded => 0,
                CatchUp::Interleave(n) | CatchUp::Cap(n) => n,
            },
            drop_excess: matches!(config.catch_up, CatchUp::Cap(_)),
            next_due: first_due,
            tick: 0,
            frame_ticks: 0,
            stats: TickStats {
                frames: 0,
                ticks: 0,
                dropped: 0,
                max_frame_ticks: 0,
                ticks_per_frame: [0; TICK_HISTOGRAM_BUCKETS],
            },
        }
    }

    /// Forget any owed time and make the next tick due at `first_due`.
    /// Call after a load, a pause menu or anything else that should not be
    /// caught up. Not counted as dropped ticks.
    pub fn realign(&mut self, first_due: u32) {
        self.next_due = first_due;
    }

    /// `true` when a tick is due at VBlank `now`: run one tick, then ask
    /// again. The tick is counted as run when this returns `true`.
    ///
    /// Reading `now` fresh each time lets a frame keep catching up while its
    /// own ticks take time, exactly as a `while vblank >= next` loop does.
    pub fn due(&mut self, now: u32) -> bool {
        if !reached(now, self.next_due) {
            return false;
        }
        if self.cap != 0 && self.frame_ticks >= self.cap {
            if !self.drop_excess {
                return false;
            }
            self.advance(0, self.owed(now));
            return false;
        }
        self.consume();
        true
    }

    /// `true` when a tick is due at VBlank `now`, without running it and
    /// ignoring the catch-up policy. For schedulers that decide first and
    /// commit later with [`consume`](Self::consume); game loops use
    /// [`due`](Self::due).
    pub fn is_due(&self, now: u32) -> bool {
        reached(now, self.next_due)
    }

    /// Record one tick as run: advance the deadline and the counters. The
    /// caller has already decided it was due (see [`is_due`](Self::is_due)).
    pub fn consume(&mut self) {
        self.advance(1, 0);
    }

    /// Caller has checked that the first tick is due.
    #[inline(always)]
    fn owed(&self, now: u32) -> u32 {
        now.wrapping_sub(self.next_due) / u32::from(self.rate) + 1
    }

    #[inline(always)]
    fn advance(&mut self, count: u32, skipped: u32) {
        self.next_due = self
            .next_due
            .wrapping_add((count + skipped).wrapping_mul(u32::from(self.rate)));
        self.tick = self.tick.wrapping_add(count);
        self.frame_ticks = u32::from(self.frame_ticks)
            .saturating_add(count)
            .min(u32::from(u16::MAX)) as u16;
        self.stats.ticks = self.stats.ticks.saturating_add(count);
        self.stats.dropped = self.stats.dropped.saturating_add(skipped);
    }

    /// Consume the remaining ticks due at a single VBlank sample and close
    /// the frame. Returns the number consumed by this call. Equivalent to
    /// counting `while self.due(now) {}` and calling [`Self::end_frame`].
    ///
    /// Use when the game runs a batch from one clock sample. Keep using
    /// [`Self::due`] if each step reads a new time or can interrupt catch-up.
    #[inline(always)]
    pub fn finish_frame(&mut self, now: u32) -> u32 {
        let mut count = 0;
        if self.is_due(now) {
            let owed = self.owed(now);
            count = if self.cap == 0 {
                owed
            } else {
                owed.min(u32::from(self.cap.saturating_sub(self.frame_ticks)))
            };
            let skipped = if self.drop_excess { owed - count } else { 0 };
            self.advance(count, skipped);
        }
        self.end_frame();
        count
    }

    /// Close the current frame: record how many ticks it ran and start
    /// counting the next frame's.
    pub fn end_frame(&mut self) {
        let k = usize::from(self.frame_ticks).min(TICK_HISTOGRAM_BUCKETS - 1);
        self.stats.ticks_per_frame[k] = self.stats.ticks_per_frame[k].saturating_add(1);
        self.stats.frames = self.stats.frames.saturating_add(1);
        self.stats.max_frame_ticks = self.stats.max_frame_ticks.max(self.frame_ticks);
        self.frame_ticks = 0;
    }

    /// Ticks run since construction.
    pub const fn tick(&self) -> u32 {
        self.tick
    }

    /// Ticks run so far in the current frame.
    pub const fn frame_ticks(&self) -> u16 {
        self.frame_ticks
    }

    /// Tick length in VBlanks.
    pub const fn rate(&self) -> TickRate {
        TickRate(self.rate)
    }

    /// VBlank at which the next tick is due.
    pub const fn next_due(&self) -> u32 {
        self.next_due
    }

    /// How far VBlank `now` is from the last tick toward the next one, in
    /// Q12 (0 = the last tick has just been reached, 4096 = the next one is
    /// due). Renderers draw `lerp(previous, latest, phase)`: one tick of
    /// latency in exchange for motion that moves on every rendered frame at
    /// any tick rate. A game ticking every VBlank can simply draw the latest
    /// state instead.
    pub fn phase_q12(&self, now: u32) -> u16 {
        let ahead = self.next_due.wrapping_sub(now) as i32;
        let rate = i32::from(self.rate);
        if ahead <= 0 {
            4096
        } else {
            (((rate - ahead.min(rate)) << 12) / rate) as u16
        }
    }

    /// Consistency counters.
    pub const fn stats(&self) -> TickStats {
        self.stats
    }

    /// Zero the consistency counters (for example at the start of a level).
    pub fn reset_stats(&mut self) {
        self.stats = TickStats::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(clock: &mut FixedClock, now: u32) -> u32 {
        let mut n = 0;
        while clock.due(now) {
            n += 1;
        }
        clock.end_frame();
        n
    }

    #[test]
    fn finishing_a_batch_matches_individual_ticks_including_partial_frames() {
        for rate in [1, 2, 3, 17, u16::MAX] {
            let cfg = TickConfig::new(TickRate::every_vblanks(rate));
            for config in [cfg, cfg.with_cap(3), cfg.with_interleave(4)] {
                for partial in [0, 1, 3, 5] {
                    let mut batch = FixedClock::new(config, u32::MAX - 3);
                    batch.tick = u32::MAX - 2;
                    batch.stats.ticks = u32::MAX - 3;
                    batch.stats.dropped = u32::MAX - 10;
                    for _ in 0..partial {
                        batch.consume();
                    }
                    let mut single = batch;
                    for delta in [u32::MAX, 0, 1, 3, 7, 101, 70_000] {
                        let now = batch.next_due().wrapping_add(delta);
                        assert_eq!(batch.finish_frame(now), run(&mut single, now));
                        assert_eq!(batch, single);
                    }
                }
            }
        }
    }

    #[test]
    fn sixty_hz_runs_one_tick_per_vblank_and_catches_up_a_slow_frame() {
        let mut c = FixedClock::new(TickConfig::new(TickRate::HZ60), 10);
        assert_eq!(run(&mut c, 9), 0);
        assert_eq!(run(&mut c, 10), 1);
        assert_eq!(run(&mut c, 11), 1);
        assert_eq!(run(&mut c, 15), 4);
        assert_eq!(c.tick(), 6);
        assert_eq!(c.stats().ticks_per_frame[..5], [1, 2, 0, 0, 1]);
        assert_eq!(c.stats().max_frame_ticks, 4);
        assert_eq!(c.stats().dropped, 0);
    }

    #[test]
    fn twenty_hz_ticks_every_third_vblank() {
        let mut c = FixedClock::new(TickConfig::new(TickRate::HZ20), 3);
        let ticks: u32 = (0..=30).map(|now| run(&mut c, now)).sum();
        assert_eq!(ticks, 10); // due at 3, 6, ..., 30
        assert_eq!(c.next_due(), 33);
    }

    #[test]
    fn logic_time_matches_real_time_whatever_the_frame_lengths() {
        // Frames of 1..7 VBlanks in a fixed pattern: every tick owed by
        // VBlank 1000 has run, the same count a 60 fps game would have run.
        let mut c = FixedClock::new(TickConfig::new(TickRate::HZ30), 0);
        let mut now = 0u32;
        let mut k = 0u32;
        while now < 1000 {
            run(&mut c, now);
            now += 1 + (k % 7);
            k += 1;
        }
        run(&mut c, 1000);
        assert_eq!(c.tick(), 501); // ticks at 0, 2, ..., 1000
        assert_eq!(c.stats().dropped, 0);
    }

    #[test]
    fn cap_drops_the_excess_and_counts_it() {
        let mut c = FixedClock::new(TickConfig::new(TickRate::HZ60).with_cap(4), 0);
        assert_eq!(run(&mut c, 0), 1);
        // 10 ticks owed (1..=10), 4 allowed.
        assert_eq!(run(&mut c, 10), 4);
        assert_eq!(c.stats().dropped, 6);
        assert_eq!(c.next_due(), 11);
        assert_eq!(run(&mut c, 11), 1);
    }

    #[test]
    fn interleave_renders_between_bursts_and_loses_no_time() {
        let mut c = FixedClock::new(TickConfig::new(TickRate::HZ60).with_interleave(4), 0);
        assert_eq!(run(&mut c, 0), 1);
        assert_eq!(run(&mut c, 10), 4); // ticks 1..=4
        assert_eq!(run(&mut c, 10), 4); // 5..=8
        assert_eq!(run(&mut c, 11), 3); // 9..=11: caught up
        assert_eq!(c.tick(), 12);
        assert_eq!(c.stats().dropped, 0);
    }

    #[test]
    fn is_due_and_consume_split_the_decision_from_the_commit() {
        let mut c = FixedClock::new(TickConfig::new(TickRate::HZ60), 5);
        assert!(!c.is_due(4));
        assert!(c.is_due(5));
        assert!(c.is_due(5)); // a query does not run the tick
        c.consume();
        assert!(!c.is_due(5));
        assert_eq!((c.tick(), c.frame_ticks(), c.next_due()), (1, 1, 6));
    }

    #[test]
    fn realign_forgets_debt_without_counting_it_dropped() {
        let mut c = FixedClock::new(TickConfig::new(TickRate::HZ60), 0);
        run(&mut c, 0);
        c.realign(501); // a 500-VBlank load
        assert_eq!(run(&mut c, 501), 1);
        assert_eq!(c.stats().dropped, 0);
    }

    #[test]
    fn phase_sweeps_from_last_tick_to_next() {
        let mut c = FixedClock::new(TickConfig::new(TickRate::HZ20), 0);
        run(&mut c, 0); // next due at 3
        assert_eq!(c.phase_q12(0), 0);
        assert_eq!(c.phase_q12(1), 1365);
        assert_eq!(c.phase_q12(2), 2730);
        assert_eq!(c.phase_q12(3), 4096);
        let mut s = FixedClock::new(TickConfig::new(TickRate::HZ60), 0);
        run(&mut s, 0);
        assert_eq!(s.phase_q12(0), 0);
        assert_eq!(s.phase_q12(1), 4096);
    }

    #[test]
    fn the_default_cap_never_flips_twice_in_two_vblanks_whatever_is_asked() {
        let mut gate = FlipGate::new(PresentCap::default());
        let mut last = None;
        for edge in 0..1000u32 {
            // An irregular request pattern, heavy on back-to-back wants.
            let wanted = edge % 5 != 3;
            if gate.edge(wanted) {
                if let Some(prev) = last {
                    assert!(edge - prev >= 2, "flips at {prev} and {edge}");
                }
                last = Some(edge);
            }
        }
        assert_eq!(gate.histogram().below(2), 0);
        assert!(gate.histogram().total() > 400);
    }

    #[test]
    fn a_slower_game_is_not_delayed_and_uncapped_flips_every_edge() {
        // A flip wanted every third edge is granted at once.
        let mut gate = FlipGate::new(PresentCap::HZ30);
        let granted: u32 = (0..30).map(|e| u32::from(gate.edge(e % 3 == 0))).sum();
        assert_eq!(granted, 10);
        assert_eq!(gate.histogram().buckets()[3], 9);
        let mut free = FlipGate::new(PresentCap::UNCAPPED);
        assert!((0..10).all(|_| free.edge(true)));
        assert_eq!(free.histogram().buckets()[1], 9);
        assert_eq!(free.histogram().below(2), 9);
    }

    #[test]
    fn caps_below_one_vblank_are_one_and_slower_caps_hold_longer() {
        assert_eq!(PresentCap::every_vblanks(0), PresentCap::UNCAPPED);
        let mut gate = FlipGate::new(PresentCap::every_vblanks(3));
        let mut granted = [false; 7];
        for slot in &mut granted {
            *slot = gate.edge(true);
        }
        assert_eq!(granted, [true, false, false, true, false, false, true]);
    }

    #[test]
    fn survives_vblank_counter_wraparound() {
        let start = u32::MAX - 2;
        let mut c = FixedClock::new(TickConfig::new(TickRate::HZ60), start);
        assert_eq!(run(&mut c, start.wrapping_add(5)), 6);
        assert_eq!(c.next_due(), start.wrapping_add(6));
    }
}
