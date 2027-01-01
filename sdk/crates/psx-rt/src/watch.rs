//! How close a run comes to running out: the stack's high-water mark and the
//! fullest a pool has been, for development builds.
//!
//! With the `mem-watch` feature `_start` paints the stack reserve (from
//! `STACK_INIT - STACK_RESERVE`, or the end of `.bss` if that is higher, up
//! to just below its own frame) with [`PAINT`] before `main`. [`stack`] later
//! counts the painted words left at the bottom: the stack never reached them.
//! A [`Peak`] keeps the largest use a pool reported through [`Peak::note`]
//! and says so once on the debug console when the pool passes seven eighths
//! of its capacity, and once more when it is full.
//!
//! Without `mem-watch` all of it compiles to nothing: no paint at boot,
//! [`stack`] returns `None`, a [`Peak`] is zero-sized and [`Peak::note`] an
//! empty inline function, so a shipping build keeps the calls at no cost.
//!
//! Messages go through [`crate::tty`], so they reach the host terminal only
//! with `host-tty` as well (an emulator build; a retail console faults on
//! the debug port). On a console build use `mem-watch` alone and read
//! [`stack`] and [`Peak::most`] on screen or from a RAM dump.
//!
//! [`stack`] reads every painted word from the bottom up, a few thousand
//! loads for the default 32 KB reserve, so call it at a checkpoint (a level
//! loaded, the pause menu, every few seconds), not every frame. A frame that
//! reserves space it never writes (a large local array left partly unused)
//! can leave paint inside the used part; the count stops at the first word
//! that is not paint from the bottom, so that only makes the report miss
//! the unwritten words below the deepest written one.

#[cfg(target_arch = "mips")]
use crate::tty::{print, println};

// The debug console exists on the guest only.
#[cfg(not(target_arch = "mips"))]
fn print(_: &str) {}
#[cfg(not(target_arch = "mips"))]
fn println(_: &str) {}

/// The word the stack reserve is painted with.
pub const PAINT: u32 = 0x57ac_0b0e;

/// Stack use measured against the paint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct StackUse {
    /// Bytes from the top of the stack down to the deepest word written.
    pub used: u32,
    /// Bytes painted at boot that are still paint: never reached.
    pub untouched: u32,
}

impl StackUse {
    /// Whether fewer than an eighth of the bytes painted at boot are left
    /// untouched (or none at all: the stack reached the bottom of the
    /// reserve, and may have gone further).
    #[must_use]
    pub const fn is_low(self) -> bool {
        self.untouched == 0 || self.untouched < (self.used + self.untouched) / 8
    }
}

/// Count the paint words at the start of `words` (the bottom of the stack).
#[must_use]
pub fn untouched_words(words: &[u32]) -> usize {
    words.iter().take_while(|&&word| word == PAINT).count()
}

/// The stack's high-water mark since boot, or `None` without `mem-watch`.
#[must_use]
pub fn stack() -> Option<StackUse> {
    imp::stack()
}

/// Print the stack's high-water mark on the debug console, with a warning
/// when it is [low](StackUse::is_low). Nothing without `mem-watch`.
pub fn report_stack() {
    if let Some(use_) = stack() {
        let mut buf = [0u8; psx_math::fmt::U32_DEC_MAX];
        print(if use_.is_low() {
            "mem-watch: WARNING stack "
        } else {
            "mem-watch: stack "
        });
        print(psx_math::fmt::u32_dec(&mut buf, use_.used));
        print(" B used, ");
        print(psx_math::fmt::u32_dec(&mut buf, use_.untouched));
        println(" B never reached");
    }
}

/// The fullest a pool has been, for a `static`.
///
/// Call [`note`](Self::note) where the pool's use is known (the end of a
/// frame for a per-frame packet arena, after an allocation for a heap). The
/// counter is plain memory, not atomic: note from the main program only,
/// never from an interrupt handler.
#[non_exhaustive]
pub struct Peak {
    #[cfg(feature = "mem-watch")]
    name: &'static str,
    #[cfg(feature = "mem-watch")]
    state: core::cell::UnsafeCell<PeakState>,
}

#[cfg(feature = "mem-watch")]
#[derive(Clone, Copy)]
struct PeakState {
    most: u32,
    /// 0 quiet, 1 said it passed seven eighths, 2 said it was full.
    said: u8,
}

// SAFETY: the PS1 has one CPU, and the contract above keeps interrupt
// handlers off it, so no two accesses overlap.
unsafe impl Sync for Peak {}

impl Peak {
    /// A counter named `name` in its messages.
    #[must_use]
    pub const fn new(name: &'static str) -> Self {
        #[cfg(not(feature = "mem-watch"))]
        let _ = name;
        Self {
            #[cfg(feature = "mem-watch")]
            name,
            #[cfg(feature = "mem-watch")]
            state: core::cell::UnsafeCell::new(PeakState { most: 0, said: 0 }),
        }
    }

    /// Record that the pool holds `used` of its `capacity` (in any unit).
    #[inline(always)]
    pub fn note(&self, used: usize, capacity: usize) {
        #[cfg(feature = "mem-watch")]
        self.note_slow(used as u32, capacity as u32);
        #[cfg(not(feature = "mem-watch"))]
        let _ = (used, capacity);
    }

    #[cfg(feature = "mem-watch")]
    #[inline(never)]
    fn note_slow(&self, used: u32, capacity: u32) {
        // SAFETY: see the `Sync` impl; nothing else holds a reference.
        let state = unsafe { &mut *self.state.get() };
        if used <= state.most {
            return;
        }
        state.most = used;
        let level = if used >= capacity {
            2
        } else if capacity - used <= capacity / 8 {
            1
        } else {
            0
        };
        if level > state.said {
            state.said = level;
            let mut buf = [0u8; psx_math::fmt::U32_DEC_MAX];
            print("mem-watch: WARNING ");
            print(self.name);
            print(if level == 2 { " full: " } else { " past 7/8: " });
            print(psx_math::fmt::u32_dec(&mut buf, used));
            print(" of ");
            println(psx_math::fmt::u32_dec(&mut buf, capacity));
        }
    }

    /// The largest `used` noted so far (0 without `mem-watch`).
    #[must_use]
    pub fn most(&self) -> u32 {
        #[cfg(feature = "mem-watch")]
        {
            // SAFETY: see the `Sync` impl.
            unsafe { (*self.state.get()).most }
        }
        #[cfg(not(feature = "mem-watch"))]
        0
    }
}

#[cfg(all(target_arch = "mips", feature = "mem-watch"))]
mod imp {
    use super::{StackUse, PAINT};

    // Script symbols of psoxide.ld: their addresses are the values.
    extern "C" {
        static STACK_INIT: u8;
        static STACK_RESERVE: u8;
        static __bss_end: u8;
    }

    /// The painted range: the stack reserve's bottom (or the end of `.bss`,
    /// which may reach up to 256 bytes into it) to `STACK_INIT`.
    fn range() -> (usize, usize) {
        let top = &raw const STACK_INIT as usize;
        let reserve = &raw const STACK_RESERVE as usize;
        let bss_end = &raw const __bss_end as usize;
        let bottom = (top - reserve).max(bss_end);
        ((bottom + 3) & !3, top)
    }

    /// Paint from the bottom of the reserve to 64 bytes below this
    /// function's stack pointer. A leaf with no calls, so nothing below its
    /// own frame is live.
    #[inline(never)]
    pub(crate) fn paint_stack() {
        let (bottom, _) = range();
        let end = crate::stack_pointer().saturating_sub(64) & !3;
        let mut at = bottom;
        while at < end {
            // SAFETY: [bottom, end) is the unused part of the stack reserve,
            // above `.bss` and below every live frame; interrupts are masked
            // (the entry state), so no handler uses it meanwhile.
            unsafe { (at as *mut u32).write_volatile(PAINT) };
            at += 4;
        }
    }

    pub(super) fn stack() -> Option<StackUse> {
        let (bottom, top) = range();
        let mut at = bottom;
        // SAFETY: reads of the stack reserve, word aligned, below `top`.
        while at < top && unsafe { (at as *const u32).read_volatile() } == PAINT {
            at += 4;
        }
        Some(StackUse {
            used: (top - at) as u32,
            untouched: (at - bottom) as u32,
        })
    }
}

#[cfg(not(all(target_arch = "mips", feature = "mem-watch")))]
mod imp {
    pub(super) fn stack() -> Option<super::StackUse> {
        None
    }
}

#[cfg(all(target_arch = "mips", feature = "mem-watch"))]
pub(crate) use imp::paint_stack;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untouched_counts_paint_from_the_bottom_only() {
        assert_eq!(untouched_words(&[PAINT, PAINT, 7, PAINT]), 2);
        assert_eq!(untouched_words(&[1, PAINT]), 0);
        assert_eq!(untouched_words(&[PAINT; 4]), 4);
    }

    #[test]
    fn low_means_under_an_eighth_left_or_none() {
        assert!(!StackUse {
            used: 700,
            untouched: 100
        }
        .is_low());
        assert!(StackUse {
            used: 701,
            untouched: 99
        }
        .is_low());
        assert!(StackUse {
            used: 0,
            untouched: 0
        }
        .is_low());
    }

    #[test]
    fn a_peak_without_the_feature_costs_nothing() {
        #[cfg(not(feature = "mem-watch"))]
        assert_eq!(core::mem::size_of::<Peak>(), 0);
        static P: Peak = Peak::new("test");
        P.note(3, 4);
        P.note(1, 4);
        assert_eq!(P.most(), if cfg!(feature = "mem-watch") { 3 } else { 0 });
    }
}
