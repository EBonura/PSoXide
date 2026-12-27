//! GPU MMIO: `GP0`, `GP1`, `GPUREAD`, `GPUSTAT`.
//!
//! Thin wrappers over [`crate::read_u32`] / [`crate::write_u32`] that use
//! the register addresses from `psx-hw`. Each helper commits exactly
//! one MMIO access; higher-level SDK code composes them into commands.

use psx_hw::gpu::{GpuStat, GP0, GP1, GPUREAD, GPUSTAT};

mod handoff;
#[cfg(not(target_arch = "mips"))]
pub use handoff::set_direct_access_guard;
pub use handoff::{
    arm_direct_access_guard, is_recording, pause_recording, run_direct_access_guard,
    start_recording_raw, write_commands3, ActiveRecording, CommandRecording, RecordingOverflow,
    RecordingPause, RECORDING_NODE_WORDS,
};

/// Push a drawing or VRAM command word, or one of its parameters, to the
/// GPU's command port (`GP0`). Pairs with the word builders in
/// `psx_hw::gpu::gp0`: `write_command(gp0::draw_mode(...))`.
///
/// The word goes into the open command
/// recording instead, if there is one, and an armed direct-access guard runs
/// before the port write.
#[doc(alias = "GP0")]
#[inline(always)]
pub fn write_command(word: u32) {
    if handoff::is_slow() {
        handoff::write_command_slow(word);
        return;
    }
    // SAFETY: GP0 (`psx_hw::gpu::GP0`) is the GPU's aligned 32-bit command/data port on every PS1. Any
    // word is a legal write: the GPU parses it as a command or parameter, with no effect on
    // CPU-visible memory.
    unsafe { crate::write_u32(GP0, word) }
}

/// [`write_command`] for a run of words: the same words, in order, to the
/// port or into the open recording.
///
/// A recording is walked once per run instead of once per word, which is
/// what a HUD primitive of five to nine words wants: recording one word at
/// a time costs a call, a flag test and a reload of the whole recording
/// state for each of them.
#[inline(always)]
pub fn write_commands(words: &[u32]) {
    if handoff::is_slow() {
        handoff::write_commands_slow(words);
        return;
    }
    for &word in words {
        // SAFETY: GP0 (`psx_hw::gpu::GP0`) is the GPU's aligned 32-bit command/data port on every PS1. Any
        // word is a legal write: the GPU parses it as a command or parameter, with no effect on
        // CPU-visible memory.
        unsafe { crate::write_u32(GP0, word) }
    }
}

/// [`wait_command_ready`] then [`write_commands`], as one test on the way in.
///
/// The common case, a ready GPU with no recording open and no guard armed,
/// is the status read, one flag load and the plain stores. Anything else
/// (a busy GPU, a recording, an armed guard) is one tail call into a single
/// out-of-line body that does the ready-wait and then the guarded write, so a
/// packet's call site carries no stack frame and no second call for the
/// wait. Same order as the two calls: wait first, then record or guard.
#[inline(always)]
pub fn write_commands_when_ready(words: &[u32]) {
    #[cfg(target_arch = "mips")]
    if !handoff::is_slow() && status().contains(GpuStat::READY_CMD) {
        for &word in words {
            // SAFETY: GP0 (`psx_hw::gpu::GP0`) is the GPU's aligned 32-bit command/data port on every PS1. Any
            // word is a legal write: the GPU parses it as a command or parameter, with no effect on
            // CPU-visible memory.
            unsafe { crate::write_u32(GP0, word) }
        }
        return;
    }
    write_commands_when_ready_slow(words);
}

/// The rare half of [`write_commands_when_ready`].
#[cold]
#[inline(never)]
fn write_commands_when_ready_slow(words: &[u32]) {
    wait_command_ready();
    // The slow half handles every state: a recording, an armed guard, and neither (the
    // guard test is then a no-op and the words go to the port), so this holds no second copy
    // of the write loop.
    handoff::write_commands_slow(words);
}

/// [`write_command`] straight to the port: never recorded, never behind the
/// direct-access guard. For code that has already made the port safe, such
/// as the present queue's stall recovery, which the guard itself runs.
/// With no recording open and the guard disarmed it is the same store as [`write_command`].
#[inline(always)]
pub fn write_command_unguarded(word: u32) {
    // SAFETY: GP0 (`psx_hw::gpu::GP0`) is the GPU's aligned 32-bit command/data port on every PS1. Any
    // word is a legal write: the GPU parses it as a command or parameter, with no effect on
    // CPU-visible memory.
    unsafe { crate::write_u32(GP0, word) }
}

/// [`write_command_unguarded`] for the payload of an image upload: `words` to the port in order,
/// loaded and stored four at a time.
///
/// On the console 2,048 words took 16,553 clocks this way against 22,904 one at a time, with no
/// word lost (hardware test 3.3, records `0x22A0` and `0x22A1`): four stores in a row fit the
/// CPU's write buffer, and a load right behind a store waits for it. Groups of eight took
/// 16,309, not worth their registers.
///
/// Only for data behind a GP0(A0h) header. The port is not polled, which is right for image data
/// and wrong for commands.
#[inline(never)]
pub fn write_image_words_unguarded(words: &[u32]) {
    #[cfg(target_arch = "mips")]
    let words = {
        let (groups, rest) = words.split_at(words.len() & !3);
        if !groups.is_empty() {
            let range = groups.as_ptr_range();
            // SAFETY: reads `groups`, a whole, non-zero number of four words, and stores each
            // word to GP0 as `write_command_unguarded` does. An interrupt between two stores
            // only delays the next one.
            unsafe {
                core::arch::asm!(
                    ".set push",
                    ".set noreorder",
                    "2:",
                    "lw    $8, 0($4)",
                    "lw    $9, 4($4)",
                    "lw    $10, 8($4)",
                    "lw    $11, 12($4)",
                    "addiu $4, $4, 16",
                    "sw    $8, 0($6)",
                    "sw    $9, 0($6)",
                    "sw    $10, 0($6)",
                    "sw    $11, 0($6)",
                    "bne   $4, $5, 2b",
                    "nop",
                    ".set pop",
                    inout("$4") range.start => _,
                    in("$5") range.end,
                    in("$6") GP0,
                    out("$8") _, out("$9") _, out("$10") _, out("$11") _,
                    options(nostack),
                );
            }
        }
        rest
    };
    for &word in words {
        write_command_unguarded(word);
    }
}

/// Write a display-control command (reset, display mode, display area,
/// DMA direction) to the GPU's control port (`GP1`).
///
/// An armed direct-access guard runs first,
/// unless a command recording is open (display control is never recorded).
#[doc(alias = "GP1")]
#[inline(always)]
pub fn write_display_control(word: u32) {
    if handoff::is_slow() {
        handoff::write_display_control_slow(word);
        note_display_word(word);
        return;
    }
    crate::diag::gp1_write();
    // SAFETY: GP1 (`psx_hw::gpu::GP1`) is the GPU's aligned 32-bit control port on every PS1; any word is
    // a legal write and only changes GPU state.
    unsafe { crate::write_u32(GP1, word) };
    note_display_word(word);
}

/// [`write_display_control`] for a run of words: the same words, in order.
///
/// The recording and guard test of the port write happens once for the run,
/// not once per word, so a sequence of display-control writes (a reset, a
/// display window) carries one flag load, one branch and one cold call
/// instead of one of each per word. After the first word the guard is spent
/// and the rest are plain stores, which is what the per-word form does too.
#[inline(always)]
pub fn write_display_controls<const N: usize>(words: [u32; N]) {
    if handoff::is_slow() {
        handoff::display_control_guard_slow();
    }
    for word in words {
        crate::diag::gp1_write();
        // SAFETY: GP1 (`psx_hw::gpu::GP1`) is the GPU's aligned 32-bit control port on every PS1; any word is
        // a legal write and only changes GPU state.
        unsafe { crate::write_u32(GP1, word) };
        note_display_word(word);
    }
}

/// The loading frame: the VRAM rectangle (x, y, width, height) a launcher shows while the scene
/// core loads the next program (a 320x240 15-bit display from (0, 0)). `psx_rt`'s entry state
/// clears all of VRAM but this (on a BIOS boot, this too), shows it in that display, and marks it
/// live: it stays on screen through the program's load until the program first shows a frame of
/// its own (its first display-start write, [`write_display_control`] or a queued flip). Then, if
/// that frame is elsewhere in VRAM, the rectangle is filled black (no longer shown, so nothing
/// flashes, and no cover is left for a later draw to show); if it is inside the rectangle the
/// program drew over it, and the mark just drops. A program that leaves parts of a first buffer at
/// (0, 0) undrawn shows the cover there.
pub const LOADING_FRAME: (u16, u16, u16, u16) = (0, 0, 320, 240);

/// No loading frame on screen.
const FRAME_GONE: u8 = 0;
/// The entry state's frame is shown and no frame of the program's has been.
const FRAME_LIVE: u8 = 1;
/// A queued flip will show the program's first frame elsewhere: clear the rectangle once it has.
const FRAME_PENDING: u8 = 2;

/// Where the loading frame stands ([`FRAME_GONE`], [`FRAME_LIVE`], [`FRAME_PENDING`]).
static mut LOADING_FRAME_STATE: u8 = FRAME_GONE;

/// Mark the loading frame live: the entry state has just shown it. Called by `psx_rt`'s entry state
/// (and by a layer with its own entry, after it has shown the frame the same way).
pub fn set_loading_frame_live() {
    // SAFETY: a volatile store to a private static, foreground only.
    unsafe { core::ptr::write_volatile(&raw mut LOADING_FRAME_STATE, FRAME_LIVE) }
}

/// Whether the loading frame is still on screen (no frame of the program's shown yet).
#[must_use]
pub fn loading_frame_live() -> bool {
    // SAFETY: a volatile read of a private static.
    unsafe { core::ptr::read_volatile(&raw const LOADING_FRAME_STATE) == FRAME_LIVE }
}

/// Whether `word` (a GP1(05h) display-start word) shows VRAM inside [`LOADING_FRAME`].
const fn starts_in_loading_frame(word: u32) -> bool {
    let (x, y, w, h) = LOADING_FRAME;
    let (sx, sy) = (word & 0x3ff, (word >> 10) & 0x1ff);
    sx >= x as u32 && sx < (x + w) as u32 && sy >= y as u32 && sy < (y + h) as u32
}

/// A GP1 word just written straight to the port: if it is the program's first display start, the
/// loading frame is done with (cleared when the new start is elsewhere). One load and a branch per
/// display-start write; nothing for other words when the word is a constant.
#[inline(always)]
fn note_display_word(word: u32) {
    if word >> 24 == 0x05 {
        // SAFETY: a volatile read of a private static.
        if unsafe { core::ptr::read_volatile(&raw const LOADING_FRAME_STATE) } == FRAME_LIVE {
            loading_frame_shown_over(word, false);
        }
    }
}

/// A GP1(05h) word handed to the VBlank handler to apply at an edge (psx-rt's present queue): the
/// same rule as a direct write, except that the rectangle is cleared only once the flip has landed
/// ([`settle_loading_frame`], called by the queue after its own flip wait).
#[inline]
pub fn note_queued_display_start(word: u32) {
    // SAFETY: a volatile read of a private static.
    if unsafe { core::ptr::read_volatile(&raw const LOADING_FRAME_STATE) } == FRAME_LIVE {
        loading_frame_shown_over(word, true);
    }
}

/// Whether a queued flip away from the loading frame owes it a clear ([`settle_loading_frame`]).
#[inline(always)]
#[must_use]
pub fn loading_frame_pending() -> bool {
    // SAFETY: a volatile read of a private static.
    unsafe { core::ptr::read_volatile(&raw const LOADING_FRAME_STATE) == FRAME_PENDING }
}

/// Clear the loading frame if a queued flip away from it is owed a clear: call once that flip has
/// landed and the GPU is idle (the present queue's wait before its next part does both).
#[inline]
pub fn settle_loading_frame() {
    // SAFETY: a volatile read of a private static.
    if unsafe { core::ptr::read_volatile(&raw const LOADING_FRAME_STATE) } == FRAME_PENDING {
        // SAFETY: a volatile store to a private static.
        unsafe { core::ptr::write_volatile(&raw mut LOADING_FRAME_STATE, FRAME_GONE) };
        clear_loading_frame();
    }
}

#[cold]
#[inline(never)]
fn loading_frame_shown_over(word: u32, queued: bool) {
    let next = if starts_in_loading_frame(word) {
        FRAME_GONE
    } else if queued {
        FRAME_PENDING
    } else {
        // The display already shows the new start: the rectangle is not on screen.
        wait_dma_ready();
        clear_loading_frame();
        FRAME_GONE
    };
    // SAFETY: a volatile store to a private static.
    unsafe { core::ptr::write_volatile(&raw mut LOADING_FRAME_STATE, next) };
}

/// Fill [`LOADING_FRAME`] black (GP0(02h)), waiting for the GPU to take the command first.
pub fn clear_loading_frame() {
    let (x, y, w, h) = LOADING_FRAME;
    wait_command_ready();
    for word in [
        0x0200_0000,
        (u32::from(y) << 16) | u32::from(x),
        (u32::from(h) << 16) | u32::from(w),
    ] {
        // SAFETY: GP0 is the GPU's aligned 32-bit command port; a fill is these three words.
        unsafe { crate::write_u32(GP0, word) }
    }
}

/// GP1(00h)'s reset without its display part: the command buffer reset (GP1(01h)), the IRQ
/// acknowledged (GP1(02h)), DMA direction off (GP1(04h)) and the drawing settings GP0(E1h..E6h)
/// at zero, as GP1(00h) leaves them. The display (enable, start, mode and ranges) is left as it
/// is: GP1(00h) would turn it off and move it to (0, 0), blanking the loading frame the entry
/// state put up. A driver's set-up (psx-gpu's `Gpu::new`, a psyq layer's `ResetGraph`) calls this,
/// then programs its own display mode and ranges and turns the display on.
pub fn reset_keeping_display() {
    // SAFETY: GP1 is the GPU's aligned 32-bit control port; any word only changes GPU state.
    unsafe {
        crate::write_u32(GP1, 0x0100_0000);
        crate::write_u32(GP1, 0x0200_0000);
        crate::write_u32(GP1, 0x0400_0000);
    }
    wait_command_ready();
    for word in [
        0xe100_0000u32,
        0xe200_0000,
        0xe300_0000,
        0xe400_0000,
        0xe500_0000,
        0xe600_0000,
    ] {
        // SAFETY: GP0 is the GPU's aligned 32-bit command port; each is a one-word setting.
        unsafe { crate::write_u32(GP0, word) }
    }
}

/// The function a display flip waits in, installed by the runtime that owns the
/// VBlank clock (`psx_rt::interrupts::install_vblank_counter`).
static mut FLIP_PACER: Option<fn()> = None;

/// Install (or with `None` remove) the pacer [`pace_flip`] calls. Called by
/// psx-rt; a program without that runtime never has one and flips unpaced.
pub fn set_flip_pacer(pacer: Option<fn()>) {
    // SAFETY: a volatile aligned store of a plain function pointer to a private static; the only
    // reader is `pace_flip`, which runs in the same foreground thread.
    unsafe { core::ptr::write_volatile(&raw mut FLIP_PACER, pacer) }
}

/// Wait, if the runtime says so, until a display flip is allowed (the
/// presentation cap, `psx_tick::PresentCap`), and count the flip. Call it
/// immediately before writing a GP1(05h) display-start word directly; a no-op
/// without a pacer.
#[inline]
pub fn pace_flip() {
    // SAFETY: a volatile aligned read of the private static written by `set_flip_pacer`.
    if let Some(pacer) = unsafe { core::ptr::read_volatile(&raw const FLIP_PACER) } {
        pacer();
    }
}

/// [`write_display_control`] straight to the port, past the direct-access
/// guard; see [`write_command_unguarded`].
#[inline(always)]
pub fn write_display_control_unguarded(word: u32) {
    // SAFETY: GP1 (`psx_hw::gpu::GP1`) is the GPU's aligned 32-bit control port on every PS1; any word is
    // a legal write and only changes GPU state.
    unsafe { crate::write_u32(GP1, word) }
}

/// Read the GPU status register.
#[doc(alias = "GPUSTAT")]
#[inline(always)]
pub fn status() -> GpuStat {
    // SAFETY: GPUSTAT (`psx_hw::gpu::GP1` on read) is the GPU's aligned 32-bit status register; reading it
    // has no side effects.
    GpuStat::from_bits_retain(unsafe { crate::read_u32(GPUSTAT) })
}

/// Read the GPU's response latch: VRAM-to-CPU transfer data or a GP1(10h)
/// info reply.
#[doc(alias = "GPUREAD")]
#[inline(always)]
pub fn read_data() -> u32 {
    // SAFETY: GPUREAD (`psx_hw::gpu::GP0` on read) is the GPU's aligned 32-bit response latch. A read may
    // advance a VRAM-to-CPU transfer, which is its purpose, and touches no CPU memory.
    unsafe { crate::read_u32(GPUREAD) }
}

/// Spin until the GPU is ready to accept a new command word.
///
/// Polls `GPUSTAT.READY_CMD`. On real hardware this bit is briefly
/// cleared while the GPU is busy ingesting a multi-word packet; our
/// emulator forces it on, so the loop is essentially a single read.
/// Do not use this between GP0(0xA0) image payload words: after the
/// transfer setup packet, the GPU is waiting for data, not a new
/// normal command.
#[inline]
pub fn wait_command_ready() {
    wait_ready(GpuStat::READY_CMD);
}

/// Spin budget for one GPUSTAT ready-wait. Long enough for the slowest
/// legitimate primitive, short enough that a stuck GPU hands control
/// back well inside a frame.
pub const READY_SPINS: u32 = 500_000;

/// Bounded ready-wait with recovery.
///
/// A GPU left mid-command never re-asserts its ready bits, so a bare
/// `while !ready {}` hangs forever. That is not hypothetical: aborting a
/// wedged linked-list DMA (see `psx_io::dma::abort`) stops the walker
/// partway through a packet, and the GPU then sits waiting for command
/// words that will never arrive. On timeout, GP1(01h) resets the command
/// buffer, which is the documented way to discard that partial command
/// and make the GPU accept work again.
#[inline(always)]
fn wait_ready(flag: GpuStat) {
    // The GPU is nearly always ready: one status read and nothing else, so a
    // packet pays nothing here for the recording that may be open. (The host
    // has no GPU to read: its tests record, and only the slow path knows.)
    #[cfg(target_arch = "mips")]
    if status().contains(flag) {
        return;
    }
    wait_ready_slow(flag);
}

/// [`wait_ready`] once the first read found the GPU busy: return at once while
/// a recording is open (the words go to its buffer, and the GPU may be busy
/// with a walk for a long time), else wait, bounded.
#[cold]
#[inline(never)]
fn wait_ready_slow(flag: GpuStat) {
    if handoff::is_recording() {
        return;
    }
    let mut spins = 0u32;
    let diag_site = if flag == GpuStat::READY_CMD {
        crate::diag::site::GPU_READY_CMD
    } else {
        crate::diag::site::GPU_READY_DMA
    };
    crate::diag::wait_begin(diag_site, 0);
    while !status().contains(flag) {
        if spins >= READY_SPINS {
            crate::diag::wait_timeout(diag_site, 0, READY_SPINS);
            count_command_reset();
            write_display_control(psx_hw::gpu::gp1::RESET_CMD_BUFFER);
            return;
        }
        spins += 1;
    }
    crate::diag::wait_end();
}

/// GP1(01h) resets [`wait_command_ready`] and [`wait_dma_ready`] have issued
/// after a ready bit stayed low for [`READY_SPINS`] polls.
///
/// In `.data`, not `.bss`, so a bare chain-loader image that nothing zeroes a
/// `.bss` for counts from zero (see `irq::POLLING_KEEP`).
#[cfg_attr(target_arch = "mips", link_section = ".data")]
static mut COMMAND_RESETS: u32 = 0;

#[cold]
fn count_command_reset() {
    // SAFETY: volatile aligned accesses to this private static; only this
    // function writes it and the program is single threaded (no handler
    // touches it).
    unsafe {
        let count = core::ptr::addr_of_mut!(COMMAND_RESETS);
        count.write_volatile(count.read_volatile().wrapping_add(1));
    }
}

/// How many times a ready-wait has timed out and reset the GPU's command
/// buffer since boot: a count of GPU hangs the SDK recovered from.
pub fn command_reset_count() -> u32 {
    // SAFETY: a volatile aligned read of a private static.
    unsafe { core::ptr::addr_of!(COMMAND_RESETS).read_volatile() }
}

/// The draw-done sequence ([`psx_hw::gpu::gp0::DRAW_DONE_SEQUENCE`]) as one
/// linked-list node, then the end of the list. Shared by
/// `psx_gpu::chain::DRAW_DONE_NODE` and [`signal_draw_done`]. A `static mut`
/// only so that [`set_draw_done_scratch`] can move the filled block; nothing
/// else writes it.
static mut DRAW_DONE_LIST: [u32; 1 + psx_hw::gpu::gp0::DRAW_DONE_WORDS] = {
    let mut list = [0u32; 1 + psx_hw::gpu::gp0::DRAW_DONE_WORDS];
    list[0] = ((psx_hw::gpu::gp0::DRAW_DONE_WORDS as u32)
        << psx_hw::dma::linked_list::LENGTH_SHIFT)
        | psx_hw::dma::linked_list::END;
    let mut i = 0;
    while i < psx_hw::gpu::gp0::DRAW_DONE_WORDS {
        list[1 + i] = psx_hw::gpu::gp0::DRAW_DONE_SEQUENCE[i];
        i += 1;
    }
    list
};

/// Pointer to the draw-done list (a node chains can end on).
#[inline]
#[must_use]
pub fn draw_done_list() -> *const u32 {
    core::ptr::addr_of!(DRAW_DONE_LIST).cast::<u32>()
}

/// Move the 16 x 8 block the draw-done sequence fills with black to `(x, y)`,
/// for a game that keeps data in the default one (the bottom right corner of
/// VRAM, [`psx_hw::gpu::gp0::DRAW_DONE_SCRATCH`]). Call it once at start, before
/// the first frame is submitted: it waits for channel 2 to go idle (bounded)
/// and rewrites the three fill coordinates in place.
///
/// `x` must be a multiple of 16 (GP0(02h) rounds it down) and the block must
/// lie inside VRAM and stay unused.
///
/// # Panics
///
/// When `x` is not a multiple of 16, or the block would not fit VRAM.
pub fn set_draw_done_scratch(x: u16, y: u16) {
    assert!(
        x.is_multiple_of(16) && x <= 1008 && y <= 504,
        "the scratch block must fit VRAM"
    );
    #[cfg(target_arch = "mips")]
    let _ = crate::dma::wait_done(crate::dma::Channel::Gpu, crate::dma::DEFAULT_SPINS);
    let at = psx_hw::gpu::pack_xy(x, y);
    // SAFETY: the list is only read by a channel 2 walk, which is idle; the three words
    // are the fills' coordinate words in the sequence (list index = word index + 1).
    unsafe {
        let list = core::ptr::addr_of_mut!(DRAW_DONE_LIST).cast::<u32>();
        for fill in 0..3 {
            list.add(1 + 4 * fill + 2).write_volatile(at);
        }
    }
}

/// Close immediate drawing so that GPUSTAT bit 24 ([`GpuStat::IRQ1`]) rises
/// once it is drawn: send the draw-done sequence
/// ([`psx_hw::gpu::gp0::DRAW_DONE_SEQUENCE`], GP0(1Fh) requests with fills of
/// a scratch block between them, see its documentation for why one request is
/// not enough on an FPGA PSX core).
///
/// The words go to the GPU as one DMA channel 2 linked-list node, back to
/// back, because the fix depends on the later requests already being queued
/// behind the fills; a write-by-write port path waiting on GPUSTAT bit 26
/// would hand each request to an idle GPU. With a command recording open
/// the same words, including a relocated scratch block, are recorded instead. Otherwise an armed
/// direct-access guard runs first, a walk still running on the channel is
/// waited out (aborted if it is wedged: [`psx_hw::dma`] spin budget), the
/// list is kicked and waited out again. Every wait is bounded.
#[inline(never)]
pub fn signal_draw_done() {
    if handoff::is_recording() {
        // SAFETY: scratch relocation happens before submission. This synchronous
        // recording copies the static node's payload without running a guard or
        // changing the node. The recorder supplies its own DMA header.
        let payload = unsafe {
            core::slice::from_raw_parts(draw_done_list().add(1), psx_hw::gpu::gp0::DRAW_DONE_WORDS)
        };
        write_commands(payload);
        return;
    }
    run_direct_access_guard();
    kick_draw_done_list();
}

/// [`signal_draw_done`] past the direct-access guard and any recording, for
/// code that has already made the port and the channel safe (the present
/// queue's stall recovery, which the guard itself runs, and every frame's present).
///
/// Inline: a call site calls the one kick body directly. The presenter sends this once a frame,
/// so a cold wrapper in front of it cost a second call and a cache line far from the frame's code.
#[inline(always)]
pub fn signal_draw_done_unguarded() {
    kick_draw_done_list();
}

/// One body for [`signal_draw_done`] and [`signal_draw_done_unguarded`]: inlined into both it
/// was two 340 B copies in every program on the present path.
#[inline(never)]
fn kick_draw_done_list() {
    use crate::dma::{self, Channel};
    settle_gpu_channel();
    // Games re-route DMA for VRAM readback and do not always restore it.
    write_display_control_unguarded(psx_hw::gpu::gp1::dma_direction(
        psx_hw::gpu::DmaDirection::CpuToGp0 as u32,
    ));
    dma::enable_channel(Channel::Gpu);
    // SAFETY: the channel is idle (waited out or aborted above) and the list is
    // immutable static RAM that outlives the walk, which is waited out below.
    unsafe {
        dma::start_unguarded(
            Channel::Gpu,
            dma::Transfer {
                address: draw_done_list() as usize as u32,
                size: dma::size_words(0),
                control: psx_hw::dma::CHCR_TO_DEVICE
                    | psx_hw::dma::CHCR_SYNC_LINKED
                    | psx_hw::dma::CHCR_START,
            },
        );
    }
    settle_gpu_channel();
    dma::compiler_barrier();
}

/// Wait out the GPU channel's walk, bounded; a walk that does not end is aborted and the GPU's
/// command buffer reset. An idle channel (the common case before the kick) is one register test
/// here; only a busy one calls the wait.
#[inline(always)]
fn settle_gpu_channel() {
    use crate::dma::{self, Channel};
    if dma::is_busy(Channel::Gpu) {
        settle_busy_gpu_channel();
    }
}

/// The waiting half of [`settle_gpu_channel`]: one body for the two waits of
/// [`kick_draw_done_list`].
#[inline(never)]
fn settle_busy_gpu_channel() {
    use crate::dma::{self, Channel};
    if !dma::wait_done(Channel::Gpu, dma::DEFAULT_SPINS) {
        dma::abort(Channel::Gpu);
        write_display_control_unguarded(psx_hw::gpu::gp1::RESET_CMD_BUFFER);
    }
}

/// Spin until the GPU can start a DMA block transfer.
#[inline]
pub fn wait_dma_ready() {
    wait_ready(GpuStat::READY_DMA_RECV);
}

/// Poll command readiness without resetting the GPU on timeout.
/// Reads once, then retries at most `spin_limit` times.
#[inline]
pub fn try_wait_command_ready(spin_limit: u32) -> bool {
    try_wait_ready(GpuStat::READY_CMD, spin_limit)
}
/// Poll DMA receive readiness without resetting the GPU on timeout.
#[inline]
pub fn try_wait_dma_ready(spin_limit: u32) -> bool {
    try_wait_ready(GpuStat::READY_DMA_RECV, spin_limit)
}
fn try_wait_ready(flag: GpuStat, spin_limit: u32) -> bool {
    (cfg!(target_arch = "mips") && status().contains(flag))
        || handoff::is_recording()
        || poll_ready(spin_limit, || status().contains(flag))
}

fn poll_ready(spin_limit: u32, mut ready: impl FnMut() -> bool) -> bool {
    let mut remaining = spin_limit;
    loop {
        if ready() {
            return true;
        }
        if remaining == 0 {
            return false;
        }
        remaining -= 1;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    /// The draw-done kick runs inside the present queue's stall recovery, which a
    /// scratchpad stack call tree reaches: the stack guard cannot bound a call
    /// through a register, and `dma::start` stores the channel address through
    /// the direct-access guard's function pointer. It must use
    /// `dma::start_unguarded` (Cortex's build was refused for this).
    #[test]
    fn the_draw_done_kick_never_reaches_the_direct_access_guard() {
        let source = include_str!("gpu.rs");
        let from = source
            .find("fn kick_draw_done_list()")
            .expect("the kick exists");
        let body = &source[from..];
        let body = &body[..body.find("\n}\n").expect("the kick ends")];
        assert!(
            body.contains("dma::start_unguarded("),
            "the kick starts the walk unguarded"
        );
        assert!(
            !body.contains("dma::start("),
            "dma::start runs the guard on its address store"
        );
        assert!(
            !body.contains("raw::set_address"),
            "raw::set_address runs the guard"
        );
        assert!(
            !body.contains("run_direct_access_guard"),
            "the kick is already past the guard"
        );
    }

    #[test]
    fn the_scratch_block_can_be_moved_and_the_list_stays_well_formed() {
        let _serial = handoff::tests::serial();
        let words = psx_hw::gpu::gp0::DRAW_DONE_WORDS;
        // SAFETY: `draw_done_list()` points at the static list of `1 + DRAW_DONE_WORDS` words, and no
        // channel 2 walk runs on the host.
        let list = || unsafe { core::slice::from_raw_parts(draw_done_list(), 1 + words) };
        assert_eq!(&list()[1..], &psx_hw::gpu::gp0::DRAW_DONE_SEQUENCE);
        set_draw_done_scratch(960, 488);
        let at = psx_hw::gpu::pack_xy(960, 488);
        for fill in 0..3 {
            assert_eq!(list()[1 + 4 * fill], psx_hw::gpu::gp0::REQUEST_IRQ);
            assert_eq!(list()[1 + 4 * fill + 1], psx_hw::gpu::gp0::FILL_RECT);
            assert_eq!(list()[1 + 4 * fill + 2], at);
            assert_eq!(list()[1 + 4 * fill + 3], psx_hw::gpu::pack_xy(16, 8));
        }
        assert_eq!(list()[words], psx_hw::gpu::gp0::REQUEST_IRQ);
        assert_eq!(list()[0] >> 24, words as u32);
        let mut buffer = [0u32; 1 + psx_hw::gpu::gp0::DRAW_DONE_WORDS];
        // SAFETY: the buffer lives until the recording ends and no DMA walk uses it.
        let active = unsafe { start_recording_raw(buffer.as_mut_ptr(), buffer.len()) };
        signal_draw_done();
        let recorded = active.end().expect("fits").expect("nonempty");
        assert_eq!(recorded.len_words(), buffer.len());
        assert_eq!(
            buffer,
            list(),
            "recording must use the relocated scratch block"
        );
        set_draw_done_scratch(1008, 504);
        assert_eq!(&list()[1..], &psx_hw::gpu::gp0::DRAW_DONE_SEQUENCE);
    }

    #[test]
    fn readiness_budget_includes_initial_probe() {
        for limit in 0..5 {
            let mut reads = 0;
            assert!(!poll_ready(limit, || {
                reads += 1;
                false
            }));
            assert_eq!(reads, limit + 1);
        }
        let mut reads = 0;
        assert!(poll_ready(2, || {
            reads += 1;
            reads == 3
        }));
        assert_eq!(reads, 3);
    }
}
