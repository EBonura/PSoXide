//! Deterministic linear-congruential PRNG.
//!
//! Not cryptographically interesting -- perfect for sprinkling
//! variability across particle velocity / enemy-shot cadence /
//! any "looks random but must replay identically" effect. The
//! constants match the venerable `glibc` LCG, which has
//! good-enough statistical properties for game use and produces
//! the same output on every PS1 / host / emulator.

/// 32-bit integer LCG with multiplier `MUL` and increment `ADD`. Step once per `next()` /
/// `signed()` call. [`LcgRng`] (glibc's constants) is the generator the SDK's effects use;
/// [`NrLcg`] (Numerical Recipes' constants) is the one several games carried privately, and
/// keeps their streams bit for bit.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct Lcg<const MUL: u32, const ADD: u32>(u32);

/// The `glibc` generator: multiplier 1,103,515,245, increment 12,345.
pub type LcgRng = Lcg<1_103_515_245, 12_345>;

/// The Numerical Recipes generator: multiplier 1,664,525, increment 1,013,904,223.
pub type NrLcg = Lcg<1_664_525, 1_013_904_223>;

impl<const MUL: u32, const ADD: u32> Lcg<MUL, ADD> {
    /// Build with an explicit seed. Same seed → same sequence.
    pub const fn new(seed: u32) -> Self {
        Self(seed)
    }

    /// The next state after `state`: one step of this generator on a bare `u32`, for code that keeps
    /// the state in its own field or save record (`x = NrLcg::step(x)`). The same two
    /// instructions the games wrote by hand.
    #[inline(always)]
    #[must_use]
    pub const fn step(state: u32) -> u32 {
        state.wrapping_mul(MUL).wrapping_add(ADD)
    }

    /// One LCG step with this generator's multiplier and increment.
    /// Returns the fresh internal state.
    ///
    /// # Take the high bits, not the low ones
    ///
    /// The low bits of any power-of-two LCG are very weak, and bit 0 of this
    /// one is not random at all. The multiplier and the increment are both
    /// odd, so `x' = x*m + c` gives `x'0 = x0 ^ 1`: bit 0 strictly alternates,
    /// period two. Bit `k` has period at most `2^(k+1)`.
    ///
    /// So `next() & 1` ping-pongs, `next() & 127` cycles inside 128 draws, and
    /// `next() % 25` leans on the same weak bits. Use [`LcgRng::next_mixed`]
    /// for anything that masks or takes a remainder, or shift the high half
    /// down yourself as [`LcgRng::signed`] does.
    #[inline]
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> u32 {
        self.0 = Self::step(self.0);
        self.0
    }

    /// One step with the strong high half folded down over the weak low half,
    /// for callers that mask or take a remainder.
    ///
    /// VoXide worked this out and carried it as a private wrapper: its callers
    /// lean on `& 1`, `% 4` and `% 120`, and the raw low bits cycle with tiny
    /// periods. It belongs on the generator rather than in one game.
    #[inline]
    pub fn next_mixed(&mut self) -> u32 {
        let x = self.next();
        x ^ (x >> 16)
    }

    /// Uniform-ish value in `[0, max)`, or 0 when `max` is 0.
    ///
    /// Sourced from [`LcgRng::next_mixed`], so it is safe against the low-bit
    /// weakness a bare `next() % max` walks into.
    #[inline]
    pub fn below(&mut self, max: u32) -> u32 {
        if max == 0 {
            return 0;
        }
        self.next_mixed() % max
    }

    /// Signed integer in `[-range, +range]`, symmetric about zero, sourced from
    /// five bits of the LCG: thirty-two evenly spaced values from `-range` to
    /// `+range`, rounded toward zero. Any `range` is fine, negative included
    /// (the result is then mirrored); the arithmetic is 32-bit, so it does not
    /// overflow for the whole `i16` range.
    #[inline]
    pub fn signed(&mut self, range: i16) -> i16 {
        let r = self.next();
        spread(((r >> 16) & 0x1f) as u8, range)
    }

    /// Current internal state -- useful if a caller wants to save /
    /// restore the RNG across reset boundaries.
    pub const fn state(self) -> u32 {
        self.0
    }
}

/// Marsaglia's 32-bit xorshift (shifts 13, 17, 5): the generator NitroXide, VoXide's playlist,
/// the launcher's playlist and Celeste's synth each wrote out by hand. Three shift-xor pairs, no
/// multiply, so it costs about the same as an [`Lcg`] step without touching the multiplier. A
/// state of zero stays zero forever: seed it with something else. Like the LCG it is not for
/// masks of the low bit alone; the callers shape the output (`>> 8`, `>> 15`) themselves.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct Xorshift32(u32);

impl Xorshift32 {
    /// Build with an explicit seed, which must not be zero.
    #[must_use]
    pub const fn new(seed: u32) -> Self {
        Self(seed)
    }

    /// The next state after `state`: one step on a bare `u32`, for code that keeps the state in
    /// its own field or save record (`x = Xorshift32::step(x)`).
    #[inline(always)]
    #[must_use]
    pub const fn step(mut state: u32) -> u32 {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state
    }

    /// Step once and return the fresh state.
    #[inline]
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> u32 {
        self.0 = Self::step(self.0);
        self.0
    }

    /// Current internal state.
    #[must_use]
    pub const fn state(self) -> u32 {
        self.0
    }
}

/// Map five random bits (`0..=31`) onto `[-range, +range]`: odd multiples of
/// `range / 31` from `-31` to `+31`, so the two ends are exactly `-range` and
/// `+range` and the mapping is odd (`spread(31 - raw) == -spread(raw)`).
const fn spread(raw: u8, range: i16) -> i16 {
    let steps = 2 * (raw as i32) - 31; // -31, -29, ..., 31
    (steps * range as i32 / 31) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    // Keep the same deterministic prefix for the stateful and stateless
    // implementations. The exhaustive spread and overflow tests run separately.
    const STEPS: u32 = if cfg!(miri) { 256 } else { 100_000 };

    #[test]
    fn the_two_generators_equal_the_formulas_the_games_wrote() {
        // Quake's AmbientRandom (Numerical Recipes) and the glibc form, over the same seed.
        let (mut nr, mut glibc) = (NrLcg::new(0x1357_9bdf), LcgRng::new(0x1357_9bdf));
        let (mut a, mut b) = (0x1357_9bdfu32, 0x1357_9bdfu32);
        for _ in 0..STEPS {
            a = a.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            b = b.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            assert_eq!(nr.next(), a);
            assert_eq!(glibc.next(), b);
        }
        assert_eq!((nr.state(), glibc.state()), (a, b));
        let (mut x, mut y) = (0x1357_9bdfu32, 0x1357_9bdfu32);
        for _ in 0..STEPS {
            x = NrLcg::step(x);
            y = LcgRng::step(y);
        }
        assert_eq!((x, y), (a, b));
    }

    #[test]
    fn xorshift_equals_the_hand_written_steps() {
        let mut g = Xorshift32::new(0x2545_f491);
        let mut x = 0x2545_f491u32;
        let mut y = x;
        for _ in 0..STEPS {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            y = Xorshift32::step(y);
            assert_eq!(g.next(), x);
            assert_eq!(y, x);
        }
        // Marsaglia's published first output for state 1.
        assert_eq!(Xorshift32::step(1), 270_369);
        assert_eq!(Xorshift32::step(0), 0);
    }

    #[test]
    fn same_seed_same_sequence() {
        let mut a = LcgRng::new(0xc0de_f00d);
        let mut b = LcgRng::new(0xc0de_f00d);
        for _ in 0..100 {
            assert_eq!(a.next(), b.next());
        }
    }

    #[test]
    fn signed_stays_in_range() {
        let mut rng = LcgRng::new(0xbeef_0042);
        for _ in 0..10_000 {
            let v = rng.signed(40);
            assert!((-40..=40).contains(&v), "out of range: {v}");
        }
    }

    #[test]
    fn signed_spans_the_whole_range_and_is_symmetric() {
        // The old mapping gave [-range, 15 * range / 16]: at range = 40 the
        // maximum was 37, and every burst drifted toward -x / -y.
        for range in [1i16, 5, 40, 100, 1000, 2047, 2048, 20_000, i16::MAX] {
            let mut min = i16::MAX;
            let mut max = i16::MIN;
            let mut sum = 0i64;
            for raw in 0..32u8 {
                let v = spread(raw, range);
                assert_eq!(v, -spread(31 - raw, range), "range {range} raw {raw}");
                min = min.min(v);
                max = max.max(v);
                sum += v as i64;
            }
            assert_eq!((min, max), (-range, range), "range {range}");
            assert_eq!(sum, 0, "no net drift at range {range}");
        }
    }

    #[test]
    fn signed_does_not_overflow_on_large_ranges() {
        // (raw - 16) * range overflowed i16 above 2047: a panic in a host
        // debug build, a flipped sign on the console.
        let mut rng = LcgRng::new(9);
        for _ in 0..1000 {
            let v = rng.signed(i16::MAX);
            assert!(i32::from(v).abs() <= i32::from(i16::MAX));
            let w = rng.signed(i16::MIN + 1);
            assert!(i32::from(w).abs() <= i32::from(i16::MAX));
        }
    }

    #[test]
    fn signed_zero_range_is_zero() {
        let mut rng = LcgRng::new(1);
        for _ in 0..100 {
            assert_eq!(rng.signed(0), 0);
        }
    }
}
