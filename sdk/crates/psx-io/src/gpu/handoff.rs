//! Command recording and the direct-access guard: what lets a frame's GPU
//! work be handed to a queue (`psx_rt::present`) instead of the ports.
//!
//! Part of every build: the one present path (`psx_rt::present`) depends on both.
//!
//! - **Recording.** While the [`ActiveRecording`] that
//!   [`start_recording_raw`] returns is alive, [`super::write_command`]
//!   appends to a caller buffer laid out as DMA linked-list nodes instead of
//!   writing the port, and the ready-waits return at once. Immediate drawing
//!   (every psx-gpu `draw_*`, every HUD helper) can then be replayed later by
//!   one DMA walk. [`ActiveRecording::end`] consumes the guard, so a
//!   recording cannot be ended twice, and a closed recording never reopens:
//!   neither a late [`RecordingPause`] nor the deprecated [`end_recording`]
//!   touches the buffer of a recording that is no longer open.
//! - **Direct-access guard.** Once armed ([`arm_direct_access_guard`]), the
//!   first direct command or display-control write, or GPU DMA address
//!   store, runs the guard first, which waits until no queued walk can
//!   collide with the access. On the console the guard is psx-rt's
//!   `wait_idle`, reached by a direct call the linker script resolves (so a
//!   stack proof sees no call through a register, and a program that never
//!   arms the guard does not link the wait); the host runs a registered
//!   function.
//!
//! Both states share one flag, so a plain port write costs one extra load
//! and branch.

use core::ptr::{addr_of, addr_of_mut, read_volatile};

/// Payload words per recorded linked-list node. Silicon (hardware-tests
/// v1.24) loses words from DMA nodes longer than 16 while drawing.
pub const RECORDING_NODE_WORDS: u32 = 16;

/// The one command recording. The buffer pointers are meaningful only while
/// `open` is set; closing clears `open` and `ACTIVE` before anything else,
/// so no path reaches a buffer whose recording has ended.
struct Recording {
    /// Between a start and the close of that recording.
    open: bool,
    /// Counts starts, so a guard or pause knows whether the open recording
    /// is still the one it was made for.
    generation: u32,
    overflowed: bool,
    head: *mut u32,
    node: *mut u32,
    node_words: u32,
    next: *mut u32,
    end: *mut u32,
}

// The recording state is in `.data`, not `.bss`, so a bare chain-loader image
// that nothing zeroes a `.bss` for (it still writes the GPU ports with this
// feature on) starts with no open recording and the guard disarmed. See
// `irq::POLLING_KEEP`; guest-only for the same reason.
#[cfg_attr(target_arch = "mips", link_section = ".data")]
static mut RECORDING: Recording = Recording {
    open: false,
    generation: 0,
    overflowed: false,
    head: core::ptr::null_mut(),
    node: core::ptr::null_mut(),
    node_words: 0,
    next: core::ptr::null_mut(),
    end: core::ptr::null_mut(),
};

/// Set while recording or while the guard is armed: the rare state the port
/// writes test with one load before their plain store.
#[cfg_attr(target_arch = "mips", link_section = ".data")]
static mut SLOW: bool = false;
#[cfg_attr(target_arch = "mips", link_section = ".data")]
static mut GUARD_ARMED: bool = false;
// The host runs the registered function; the console calls the guard by a linker-resolved name and
// has no pointer.
#[cfg(not(target_arch = "mips"))]
static mut GUARD: Option<fn()> = None;

#[cfg_attr(target_arch = "mips", link_section = ".data")]
static mut ACTIVE: bool = false;
#[cfg_attr(target_arch = "mips", link_section = ".data")]
static mut PAUSED: bool = false;

// The flags are read and written with plain accesses, not volatile ones: only
// the foreground touches them (no handler does), and plain accesses let the
// optimiser see that a program which never opens a recording nor arms the guard
// only ever stores `false` into `SLOW`, and drop every test of it. Such a
// program's port writes are then the plain stores they were before.

#[inline(always)]
pub(super) fn is_slow() -> bool {
    // SAFETY: a plain read of a `bool` static; the program is single
    // threaded and no interrupt handler touches it.
    unsafe { *addr_of!(SLOW) }
}

/// Set `SLOW` from the recording and the guard. Called only where one of
/// them changes (opening or closing a recording, arming or running the guard).
fn set_slow(slow: bool) {
    // SAFETY: a plain write of a `bool` static owned by this module.
    unsafe { *addr_of_mut!(SLOW) = slow };
}

/// Write three consecutive GP0 words without a ready-wait.
///
/// The draw area and offset need only one guard check. Explicit stores avoid
/// a stack array and loop on size-optimized MIPS. Reuse the single-word
/// recording path so a game that records no slices need not link the slice writer.
#[inline(always)]
pub fn write_commands3([a, b, c]: [u32; 3]) {
    if is_recording() {
        write_command_slow(a);
        write_command_slow(b);
        write_command_slow(c);
        return;
    }
    run_direct_access_guard();
    super::write_command_unguarded(a);
    super::write_command_unguarded(b);
    super::write_command_unguarded(c);
}

/// The slow half of [`super::write_command`]: record the word, or run the
/// guard before the port write. Out of line and cold, so each write site
/// carries only the flag load and branch.
#[cold]
#[inline(never)]
pub(super) fn write_command_slow(word: u32) {
    if is_recording() {
        record_word(word);
        return;
    }
    run_direct_access_guard();
    super::write_command_unguarded(word);
}

/// The slow half of [`super::write_commands`]: [`write_command_slow`] for each
/// word of the run, with the recording state read once.
#[cold]
#[inline(never)]
pub(super) fn write_commands_slow(words: &[u32]) {
    if is_recording() {
        record_words(words);
        return;
    }
    run_direct_access_guard();
    for &word in words {
        super::write_command_unguarded(word);
    }
}

/// The slow half of [`super::write_display_control`]: run the guard unless a
/// recording is open (display control is never recorded), then write the
/// port.
#[cold]
#[inline(never)]
pub(super) fn write_display_control_slow(word: u32) {
    if !is_recording() {
        run_direct_access_guard();
    }
    super::write_display_control_unguarded(word);
}

/// The slow half of [`super::write_display_controls`]: the guard half of
/// [`write_display_control_slow`], once for the whole run.
#[cold]
#[inline(never)]
pub(super) fn display_control_guard_slow() {
    if !is_recording() {
        run_direct_access_guard();
    }
}

/// A command stream recorded by [`start_recording_raw`]: DMA linked-list
/// nodes that end the list until [`link_to`](Self::link_to) chains them
/// onward.
#[derive(Debug)]
pub struct CommandRecording {
    head: *mut u32,
    tail: *mut u32,
    words: usize,
}

impl CommandRecording {
    /// First node, the address a chain links to or a DMA walk starts at.
    #[inline]
    #[must_use]
    pub fn head(&self) -> *const u32 {
        self.head
    }

    /// Words used in the buffer, node headers included.
    #[inline]
    #[must_use]
    pub fn len_words(&self) -> usize {
        self.words
    }

    /// Point the last node at `next` (a node tag) instead of ending the list
    /// there.
    ///
    /// # Safety
    ///
    /// The recording's buffer must still be live, and no walk of it may have
    /// started.
    #[inline]
    pub unsafe fn link_to(&self, next: *const u32) {
        // SAFETY: `tail` is the last node's tag inside the caller's buffer,
        // which the caller keeps live and unwalked (this fn's `# Safety`).
        unsafe {
            *self.tail = (*self.tail & 0xff00_0000) | (next as u32 & 0x00ff_ffff);
        }
    }
}

/// The recording ran out of buffer, so it was discarded: a command cut short
/// would make the GPU take the words after it as its parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecordingOverflow;

/// True while a recording is open and not paused by [`pause_recording`].
#[inline(always)]
#[must_use]
pub fn is_recording() -> bool {
    // SAFETY: plain reads of `bool` statics owned by this module.
    unsafe { *addr_of!(ACTIVE) && !*addr_of!(PAUSED) }
}

/// Open the recording on `buffer` and return its generation.
///
/// # Safety
///
/// As [`start_recording_raw`].
unsafe fn open(buffer: *mut u32, words: usize) -> u32 {
    // SAFETY: exclusive access to this module's static (single threaded, no
    // handler touches it). `buffer.add(words)` stays inside or one past the
    // caller's buffer (the caller's `# Safety`).
    let generation = unsafe {
        let recording = &mut *addr_of_mut!(RECORDING);
        debug_assert!(!recording.open, "a recording is already open");
        recording.generation = recording.generation.wrapping_add(1);
        recording.open = true;
        recording.overflowed = false;
        recording.head = core::ptr::null_mut();
        recording.node = core::ptr::null_mut();
        recording.node_words = 0;
        recording.next = buffer;
        recording.end = buffer.add(words);
        recording.generation
    };
    // SAFETY: plain writes of `bool` statics owned by this module.
    unsafe {
        *addr_of_mut!(ACTIVE) = true;
        *addr_of_mut!(PAUSED) = false;
    }
    set_slow(true);
    generation
}

/// True when the recording of `generation` is still the open one.
fn is_open(generation: u32) -> bool {
    // SAFETY: volatile reads of this module's static.
    unsafe {
        read_volatile(addr_of!(RECORDING.open))
            && read_volatile(addr_of!(RECORDING.generation)) == generation
    }
}

/// Close the open recording, if it is the one of `generation` (any open one
/// for `None`), and terminate its last node. A recording that is already
/// closed is left alone: `Ok(None)`, and no memory is touched.
fn close(generation: Option<u32>) -> Result<Option<CommandRecording>, RecordingOverflow> {
    // SAFETY: a volatile read of this module's static.
    let open = unsafe { read_volatile(addr_of!(RECORDING.open)) };
    if !open || generation.is_some_and(|generation| !is_open(generation)) {
        return Ok(None);
    }
    // SAFETY: plain accesses to statics owned by this module.
    unsafe {
        *addr_of_mut!(ACTIVE) = false;
        *addr_of_mut!(PAUSED) = false;
        set_slow(*addr_of!(GUARD_ARMED));
    }
    // SAFETY: exclusive access to this module's static. The recording is
    // open (checked above), so `node` and `head` point into the buffer its
    // start's contract keeps live until it is closed, which is now; `next`
    // is in the same buffer at or after `head`. The pointers are cleared
    // before returning, so nothing reaches the buffer through them again.
    unsafe {
        let recording = &mut *addr_of_mut!(RECORDING);
        recording.open = false;
        let result = if recording.overflowed {
            Err(RecordingOverflow)
        } else if recording.node.is_null() {
            Ok(None)
        } else {
            *recording.node = (recording.node_words << 24) | 0x00ff_ffff;
            Ok(Some(CommandRecording {
                head: recording.head,
                tail: recording.node,
                words: recording.next.offset_from(recording.head) as usize,
            }))
        };
        recording.head = core::ptr::null_mut();
        recording.node = core::ptr::null_mut();
        recording.node_words = 0;
        recording.next = core::ptr::null_mut();
        recording.end = core::ptr::null_mut();
        result
    }
}

/// The open recording [`start_recording_raw`] returned. [`end`](Self::end)
/// closes it and hands back the recorded nodes; dropping it closes it too,
/// discarding the result.
#[must_use = "dropping the recording ends it at once"]
#[derive(Debug)]
pub struct ActiveRecording {
    generation: u32,
}

impl ActiveRecording {
    /// Stop recording. `Ok(None)` when nothing was written.
    ///
    /// # Errors
    ///
    /// [`RecordingOverflow`] when the buffer ran out: the recording was
    /// discarded.
    pub fn end(self) -> Result<Option<CommandRecording>, RecordingOverflow> {
        let generation = self.generation;
        core::mem::forget(self);
        close(Some(generation))
    }
}

impl Drop for ActiveRecording {
    fn drop(&mut self) {
        let _ = close(Some(self.generation));
    }
}

/// Record every [`super::write_command`] into `buffer` instead of the port,
/// until the returned [`ActiveRecording`] is ended or dropped. The
/// ready-waits return at once while recording.
///
/// Display-control writes and DMA are not recorded: do not change display
/// state inside a recording, and upload images only through
/// [`pause_recording`] (psx-vram's uploads do).
///
/// # Panics
///
/// In debug builds, if a recording is already open. Release builds close
/// that one first, as dropping its guard would.
///
/// # Safety
///
/// `buffer` must be valid for `words` word writes and 4-byte aligned. It
/// must stay live and unmodified (apart from [`CommandRecording::link_to`])
/// until the recording is closed, which a leaked [`ActiveRecording`] never
/// does, and after that until every walk of the recording has finished.
#[doc(alias = "begin_recording_raw")]
pub unsafe fn start_recording_raw(buffer: *mut u32, words: usize) -> ActiveRecording {
    let _ = close(None);
    // SAFETY: forwarded from this fn's `# Safety`.
    let generation = unsafe { open(buffer, words) };
    ActiveRecording { generation }
}

/// An open recording paused by [`pause_recording`]; it resumes where it left
/// off when this is dropped, provided that recording is still open.
#[must_use = "the recording resumes as soon as this is dropped"]
#[derive(Debug)]
pub struct RecordingPause {
    /// Generation of the recording this paused, if it paused one.
    resume: Option<u32>,
}

/// Pause any open recording until the returned guard is dropped, so command
/// writes in between go to the port (behind the direct-access guard)
/// instead of into the buffer. For VRAM uploads, which a recording cannot
/// carry: a texture first drawn by a recorded HUD is uploaded at once,
/// before the recording is walked, which is all a draw of it needs.
#[inline]
pub fn pause_recording() -> RecordingPause {
    if !is_recording() {
        return RecordingPause { resume: None };
    }
    // SAFETY: a plain write of a `bool` static owned by this module.
    unsafe { *addr_of_mut!(PAUSED) = true };
    // SAFETY: a volatile read of this module's static.
    let generation = unsafe { read_volatile(addr_of!(RECORDING.generation)) };
    RecordingPause {
        resume: Some(generation),
    }
}

impl Drop for RecordingPause {
    #[inline]
    fn drop(&mut self) {
        // A recording closed (or replaced) while paused stays closed: its
        // buffer may already be gone.
        if let Some(generation) = self.resume {
            if is_open(generation) {
                // SAFETY: a plain write of a `bool` static owned by this module.
                unsafe { *addr_of_mut!(PAUSED) = false };
            }
        }
    }
}

#[inline(never)]
fn record_word(word: u32) {
    // SAFETY: exclusive access to this module's static. Every store lands
    // at `next`, which the checks below keep below `end`, inside the buffer
    // `begin_recording_raw`'s caller provided.
    unsafe {
        let recording = &mut *addr_of_mut!(RECORDING);
        if recording.overflowed {
            return;
        }
        if recording.node.is_null() || recording.node_words == RECORDING_NODE_WORDS {
            // A new node needs its tag plus at least this word.
            if (recording.end as usize).saturating_sub(recording.next as usize) < 8 {
                recording.overflowed = true;
                return;
            }
            let tag = recording.next;
            if recording.node.is_null() {
                recording.head = tag;
            } else {
                *recording.node = (recording.node_words << 24) | (tag as u32 & 0x00ff_ffff);
            }
            recording.node = tag;
            recording.node_words = 0;
            recording.next = tag.add(1);
        } else if recording.next >= recording.end {
            recording.overflowed = true;
            return;
        }
        *recording.next = word;
        recording.next = recording.next.add(1);
        recording.node_words += 1;
    }
}

/// [`record_word`] for a run of words: the same nodes and the same overflow
/// behaviour, with the recording's cursor, node and count held in locals and
/// stored back once.
#[inline(never)]
fn record_words(words: &[u32]) {
    // SAFETY: exclusive access to this module's static. Every store lands at
    // `next`, which the checks below keep below `end`, inside the buffer
    // `begin_recording_raw`'s caller provided.
    unsafe {
        let recording = &mut *addr_of_mut!(RECORDING);
        if recording.overflowed {
            return;
        }
        let end = recording.end;
        let mut head = recording.head;
        let mut node = recording.node;
        let mut node_words = recording.node_words;
        let mut next = recording.next;
        let mut overflowed = false;
        for &word in words {
            if node.is_null() || node_words == RECORDING_NODE_WORDS {
                // A new node needs its tag plus at least this word.
                if (end as usize).saturating_sub(next as usize) < 8 {
                    overflowed = true;
                    break;
                }
                let tag = next;
                if node.is_null() {
                    head = tag;
                } else {
                    *node = (node_words << 24) | (tag as u32 & 0x00ff_ffff);
                }
                node = tag;
                node_words = 0;
                next = tag.add(1);
            } else if next >= end {
                overflowed = true;
                break;
            }
            *next = word;
            next = next.add(1);
            node_words += 1;
        }
        recording.head = head;
        recording.node = node;
        recording.node_words = node_words;
        recording.next = next;
        recording.overflowed = overflowed;
    }
}

/// Host only: register the function that makes direct GPU access safe while a queued
/// frame may be walking (`psx_rt::present` registers its `wait_idle`). On the console
/// there is no registration: `run_armed_guard` calls `__psx_direct_access_guard`, which
/// the linker script binds to psx-rt's `wait_idle`, so one mechanism runs there and no
/// call goes through a register. It runs once, on the first direct command or
/// display-control write or GPU DMA address store after [`arm_direct_access_guard`], and
/// is then disarmed.
#[cfg(not(target_arch = "mips"))]
pub fn set_direct_access_guard(guard: fn()) {
    // SAFETY: a volatile write of this module's static.
    unsafe { core::ptr::write_volatile(addr_of_mut!(GUARD), Some(guard)) };
}

/// Arm the guard: the GPU may be busy with work the CPU handed off, so the
/// next direct access must wait for it first.
///
/// On the console, arming also keeps psx-rt's `wait_idle` in the image: the linker script
/// binds the guard's call target to it only when something references it, and this is the
/// reference. Only code that hands a chain over (`psx_rt::present`) arms the guard; a
/// program that never calls this links no wait at all.
#[inline]
pub fn arm_direct_access_guard() {
    // A relocation of type R_MIPS_NONE: it emits nothing, and makes the linker's section
    // collection treat `wait_idle` as used wherever this function is. It comes first so the
    // flag stores below stay free for the scheduler to place, as they were without it.
    #[cfg(target_arch = "mips")]
    // SAFETY: the assembly emits no instruction, touches no memory and no register.
    unsafe {
        core::arch::asm!(
            ".reloc ., R_MIPS_NONE, {}",
            sym __psx_rt_wait_idle,
            options(nomem, nostack, preserves_flags)
        );
    }
    // SAFETY: a plain write of a `bool` static owned by this module.
    unsafe { *addr_of_mut!(GUARD_ARMED) = true };
    set_slow(true);
}

/// Run and disarm the guard if it is armed. Direct-access paths outside the
/// port writes (GPU DMA setup) call it first.
#[inline]
pub fn run_direct_access_guard() {
    // SAFETY: a plain read of a `bool` static owned by this module.
    let armed = unsafe { *addr_of!(GUARD_ARMED) };
    if armed {
        run_armed_guard();
    }
}

/// Disarm and run the guard: the rare half of [`run_direct_access_guard`],
/// kept out of line so each GPU DMA start carries only the flag test.
#[cold]
#[inline(never)]
fn run_armed_guard() {
    // SAFETY: plain accesses to statics owned by this module.
    unsafe {
        *addr_of_mut!(GUARD_ARMED) = false;
        set_slow(*addr_of!(ACTIVE));
    }
    // On the console the guard is one known function, called directly, so a call tree that
    // reaches this path has no call through a register to bound.
    #[cfg(target_arch = "mips")]
    // SAFETY: the linker script (sdk/psoxide.ld) defines the symbol as psx-rt's `wait_idle`
    // whenever that function is in the image, and `arm_direct_access_guard` puts it there. This
    // function runs only after an arm, so the symbol is never the unresolved 0 the script gives a
    // program that has no `wait_idle` (see sdk/docs/PRESENT.md).
    unsafe {
        __psx_direct_access_guard()
    }
    #[cfg(not(target_arch = "mips"))]
    // SAFETY: as above.
    if let Some(guard) = unsafe { read_volatile(addr_of!(GUARD)) } {
        guard();
    }
}

#[cfg(target_arch = "mips")]
extern "Rust" {
    /// Defined by the linker script, as `__psx_rt_wait_idle` when psx-rt's `wait_idle` is linked.
    fn __psx_direct_access_guard();
    /// psx-rt's `wait_idle`.
    fn __psx_rt_wait_idle();
}

#[cfg(test)]
pub(super) mod tests {
    extern crate std;

    use super::super::{wait_command_ready, write_command};
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    /// The recording state is one global, so tests that touch it take turns.
    pub(in crate::gpu) fn serial() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Words land in nodes of at most 16 with tags linking each node to the
    /// next and the last ending the list; waits do not block; an overflow
    /// discards the whole recording; a paused stretch bypasses it.
    #[test]
    fn recording_lays_out_sixteen_word_nodes() {
        let _serial = serial();
        let mut buffer = [0u32; 64];
        // Every access goes through this one pointer: a reference to
        // `buffer` taken while the recording's pointers are in use would
        // retire them (Tree Borrows).
        let words = buffer.as_mut_ptr();
        // SAFETY: in bounds of `buffer`, which outlives this closure's uses.
        let word = |index: usize| unsafe { words.add(index).read() };
        // SAFETY: `buffer` outlives the recording and is never walked.
        let active = unsafe { start_recording_raw(words, 64) };
        assert!(is_recording());
        for word in 0..40u32 {
            wait_command_ready();
            write_command(0x1000 + word);
        }
        let recording = active.end().expect("fits").expect("words recorded");
        assert!(!is_recording());
        let base = words as u32;
        assert_eq!(recording.head() as u32, base);
        assert_eq!(word(0) >> 24, 16);
        assert_eq!(word(0) & 0x00ff_ffff, (base + 17 * 4) & 0x00ff_ffff);
        assert_eq!([word(1), word(2)], [0x1000, 0x1001]);
        assert_eq!(word(17) >> 24, 16);
        assert_eq!(word(34), (8 << 24) | 0x00ff_ffff);
        assert_eq!(word(42), 0x1000 + 39);
        assert_eq!(recording.len_words(), 43);
        // SAFETY: `buffer` is live and never walked.
        unsafe { recording.link_to(0x8001_2340 as *const u32) };
        assert_eq!(word(34), (8 << 24) | 0x0001_2340);

        let mut small = [0u32; 8];
        // SAFETY: as above.
        let active = unsafe { start_recording_raw(small.as_mut_ptr(), small.len()) };
        for word in 0..10u32 {
            write_command(word);
        }
        assert_eq!(active.end().unwrap_err(), RecordingOverflow);

        let mut empty = [0u32; 4];
        // SAFETY: as above.
        let active = unsafe { start_recording_raw(empty.as_mut_ptr(), empty.len()) };
        assert!(active.end().expect("no overflow").is_none());

        let mut resumed = [0u32; 8];
        // SAFETY: as above.
        let active = unsafe { start_recording_raw(resumed.as_mut_ptr(), resumed.len()) };
        write_command(0xaa);
        {
            let _pause = pause_recording();
            assert!(!is_recording());
        }
        assert!(is_recording());
        write_command(0xbb);
        let recording = active.end().expect("fits").expect("words recorded");
        assert_eq!(recording.len_words(), 3);
        assert_eq!(&resumed[1..3], &[0xaa, 0xbb]);
        assert!(!is_slow());
    }

    /// Starts a recording on a stack buffer, pauses it, ends it while
    /// paused, and hands back the pause after the buffer is gone.
    #[inline(never)]
    fn pause_outliving_its_recording() -> RecordingPause {
        let mut buffer = [0u32; 8];
        // SAFETY: the recording is ended below, before `buffer` goes, and it
        // is never walked.
        let active = unsafe { start_recording_raw(buffer.as_mut_ptr(), buffer.len()) };
        write_command(0xcafe);
        let pause = pause_recording();
        assert!(active.end().expect("fits").is_some());
        pause
    }

    /// io-01: dropping a pause taken before its recording ended reopened
    /// the closed recording, after which a safe `write_command` recorded
    /// into the dead buffer. The closed recording now stays closed.
    #[test]
    fn a_pause_outliving_its_recording_does_not_reopen_it() {
        let _serial = serial();
        drop(pause_outliving_its_recording());
        assert!(!is_recording());
        assert!(!is_slow());
    }

    /// Dropping the guard without `end` closes the recording, and a pause
    /// that belongs to an older recording never resumes a newer one.
    #[test]
    fn dropping_the_guard_closes_and_old_pauses_stay_inert() {
        let _serial = serial();
        let mut first = [0u32; 8];
        // SAFETY: both recordings end inside this test, before their buffers
        // go, and neither is walked.
        let active = unsafe { start_recording_raw(first.as_mut_ptr(), first.len()) };
        let pause = pause_recording();
        drop(active);
        assert!(!is_recording());

        let mut second = [0u32; 8];
        // SAFETY: as above.
        let active = unsafe { start_recording_raw(second.as_mut_ptr(), second.len()) };
        let inner = pause_recording();
        drop(pause);
        assert!(!is_recording(), "an older pause must not resume");
        drop(inner);
        assert!(is_recording());
        write_command(0x55);
        let recording = active.end().expect("fits").expect("words recorded");
        assert_eq!(recording.len_words(), 2);
        assert_eq!(second[1], 0x55);
        assert!(!is_slow());
    }

    /// Recording a run of words lays out exactly the buffer, the list and the
    /// overflow state that recording the same words one at a time does.
    #[test]
    fn a_run_of_words_records_like_the_same_words_one_by_one() {
        use super::super::write_commands;
        let _serial = serial();
        let mut state = 0x1234_5678u32;
        let mut next = move |bound: u32| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state % bound
        };
        for capacity in [8usize, 9, 20, 40, 64, 200] {
            for _ in 0..40 {
                let mut runs = [0u32; 24];
                for run in runs.iter_mut() {
                    *run = next(10);
                }
                // The tags hold buffer addresses, so both runs record into the
                // same buffer, one after the other.
                let mut kept = [[0u32; 200]; 2];
                let mut tail = [None; 2];
                let mut errors = [false; 2];
                let mut buffer = [0u32; 200];
                for k in 0..2 {
                    buffer.fill(0);
                    let base = buffer.as_mut_ptr();
                    // SAFETY: the recording ends below, before `buffer` goes.
                    let active = unsafe { start_recording_raw(base, capacity) };
                    let mut value = 0x500u32;
                    for &run in &runs {
                        let words: [u32; 9] = core::array::from_fn(|i| value + i as u32);
                        value += 16;
                        if k == 0 {
                            for &word in &words[..run as usize] {
                                write_command(word);
                            }
                        } else {
                            write_commands(&words[..run as usize]);
                        }
                    }
                    match active.end() {
                        Ok(recording) => {
                            tail[k] = recording
                                .map(|r| (r.head() as usize - base as usize, r.len_words()));
                        }
                        Err(_) => errors[k] = true,
                    }
                    kept[k] = buffer;
                }
                assert_eq!(errors[0], errors[1], "capacity {capacity}");
                assert_eq!(tail[0], tail[1], "capacity {capacity}");
                assert_eq!(kept[0], kept[1], "capacity {capacity}");
                assert!(!is_slow());
            }
        }
    }
}
