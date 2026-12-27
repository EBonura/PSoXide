// SPDX-License-Identifier: GPL-2.0-or-later
//! PS1 bare-metal runtime.
//!
//! Provides the `_start` entry point that the PSX-EXE loader jumps to,
//! a panic handler, direct i-cache control, a debug TTY that is off unless
//! asked for, and optional heap initialisation. Homebrew crates
//! depend on this crate to get a working `main()` environment without
//! thinking about linker symbols or cache-flushing.
//!
//! # Entry sequence
//!
//! 1. The loader (our emulator or the real BIOS) copies the EXE
//!    payload to `LOAD_ADDR` and jumps to [`_start`].
//! 2. [`_start`] zeroes the `.bss` section using the linker-defined
//!    `__zero_start` / `__bss_end` symbols (`__zero_start` is `__bss_start`, or
//!    the start of an overlay host buffer in front of `.bss`, psoxide-overlay.ld).
//!    `.bss` starts where `.data` ends, so the zero bytes that round the stored image up to whole
//!    sectors (`hazard-patch` appends them) land over its first bytes and
//!    are cleared with it; nothing may read `.bss` before this.
//! 3. With the `alloc` feature, the bump allocator is seeded from
//!    `__heap_start..__heap_end`.
//! 4. `main()` is called. When it returns, we halt.
//!
//! # Placing code
//!
//! `psoxide.ld` places two groups of functions a program asks for, so a program does not edit
//! the script text. `#[link_section = ".psx_cold.<name>"]` puts a function after all other
//! text (code that runs once or rarely); `#[link_section = ".psx_hot.<NN>_<name>"]` puts it
//! ahead of the rest, in name order, so the `NN` prefixes choose which functions sit side by
//! side in the 4 KiB direct-mapped I-cache. A program that uses neither links byte for byte
//! as before. The stack is `STACK_RESERVE_OVERRIDE`, the RAM size `RAM_SIZE_OVERRIDE`, the
//! initial PC `__initial_pc` and boot-only memory `psoxide-boot.ld` (see the script; its mover,
//! `__boot_entry`, is this crate's).

#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]
// Required for MIPS `global_asm!` blocks (the exception handler and friends). Suppress
// the "feature is declared but not used" warning that shows on the
// host target where only the panic handler + heap are live.
#![cfg_attr(target_arch = "mips", feature(asm_experimental_arch))]
// The console stop-panel is cold; its functions are size-optimised so a diagnostic build costs
// as little RAM as possible.
#![cfg_attr(
    all(feature = "console-diag", target_arch = "mips"),
    feature(optimize_attribute)
)]

// Corrected signed 64-bit divide/mod (compiler-builtins' are broken here).
#[cfg(target_arch = "mips")]
mod builtins;
// Hand-scheduled memcpy/memset/memcmp (compiler-builtins' are generic loops).
#[cfg(target_arch = "mips")]
mod mem;

#[cfg(all(target_arch = "mips", feature = "runtime"))]
mod boot;
pub mod cache;
pub mod critical_section;
#[cfg(all(feature = "console-diag", target_arch = "mips"))]
pub mod diag;
pub mod dispatch;
pub mod entry;
pub mod interrupts;
mod peripherals;
pub mod present;
pub mod scratchpad;
#[cfg(feature = "scratchpad-window")]
pub mod scratchpad_window;
#[cfg(target_arch = "mips")]
pub mod tty;
pub mod watch;
#[allow(
    dead_code,
    reason = "used by the MIPS waits and the present queue, which a host build lacks"
)]
mod wait;

pub mod heap;

pub use peripherals::Peripherals;

/// Registers psx-rt's critical section as the `critical-section` crate's
/// implementation, so `critical_section::with` anywhere in the program masks
/// interrupts. Off by default: a program links at most one implementation.
#[cfg(feature = "critical-section")]
mod critical_section_impl {
    struct PsxRt;
    critical_section::set_impl!(PsxRt);

    // SAFETY: psx-rt's acquire/release pair masks interrupts and restores
    // the previous state, nesting like brackets, which is the crate's
    // contract.
    unsafe impl critical_section::Impl for PsxRt {
        unsafe fn acquire() -> critical_section::RawRestoreState {
            // SAFETY: the crate pairs every acquire with one release.
            let state = unsafe { crate::critical_section::acquire() };
            crate::critical_section::RestoreState::was_enabled(state)
        }

        unsafe fn release(restore: critical_section::RawRestoreState) {
            // SAFETY: `restore` came from the matching acquire.
            unsafe {
                crate::critical_section::release(
                    crate::critical_section::RestoreState::from_enabled(restore),
                )
            }
        }
    }
}

/// Post-link home for R3000 load-delay hazard trampolines.
///
/// LLVM's MIPS delay-slot filler leaves loads in branch delay slots whose
/// consumer runs one instruction later, inside the load delay, and so reads
/// the stale register. `hazard-patch` rewrites each such branch to
/// jump through a short trampoline it writes here after the link (magic,
/// capacity, then code words), which the staged guest build runs and verifies
/// instead of disabling the filler's backward search at a cost of tens of
/// kilobytes of nops. Every guest that links psx-rt therefore carries this
/// 392-byte array in `.data` (96 code words and the two header words); nothing reads it at runtime
/// except the CPU. A program whose link reports "trampoline array full" sets the build variable
/// `PSX_HAZARD_TRAMPOLINE_WORDS` (a whole number of code words, 1 to 1024; 4 bytes each) in the
/// environment of its guest build, or in the `[env]` table of its `.cargo/config.toml` as
/// `PSX_GATE_FILE` is set. 192 words cost 384 bytes of `.data` more, 256 words 640 bytes more.
#[cfg(feature = "runtime")]
#[no_mangle]
#[used]
static mut HAZARD_TRAMPOLINES: [u32; 2 + HAZARD_TRAMPOLINE_WORDS] = {
    let mut words = [0u32; 2 + HAZARD_TRAMPOLINE_WORDS];
    words[0] = 0x4841_5a54;
    words[1] = HAZARD_TRAMPOLINE_WORDS as u32;
    words
};
// Code words available to the patcher: `PSX_HAZARD_TRAMPOLINE_WORDS` at build time, 96 when unset
// (generated by `build.rs`).
#[cfg(feature = "runtime")]
include!(concat!(env!("OUT_DIR"), "/hazard_trampoline_words.rs"));

/// `__psx_rt_started`'s value before `_start` has cleared `.bss` (`"pre_"`): what the EXE stores,
/// so RAM holds it from the moment the program is loaded, by a BIOS or by the scene core.
pub const NOT_STARTED: u32 = 0x5f65_7270;
/// `__psx_rt_started`'s value once `_start` has cleared `.bss` (`"run_"`).
pub const STARTED: u32 = 0x5f6e_7572;

/// Whether the program has started, for tools that read RAM from outside (a test harness): until
/// it is [`STARTED`], `.bss` still holds whatever was there before the program (on a program of
/// the scene core, the stored `.boot` and core image bytes), so no `.bss` symbol may be read as
/// the program's state. In `.data` (a non-zero initial value), so the EXE carries
/// [`NOT_STARTED`].
#[cfg(all(
    target_arch = "mips",
    any(feature = "runtime", feature = "start-marker")
))]
#[no_mangle]
#[used]
#[allow(
    non_upper_case_globals,
    reason = "a link symbol harnesses find by this name"
)]
pub static mut __psx_rt_started: u32 = NOT_STARTED;

/// Set [`__psx_rt_started`] to [`STARTED`]: for a program that starts through its own entry (feature
/// `start-marker` without `runtime`, such as a psyq layer), right after it has cleared `.bss` and
/// before anything else runs. psx-rt's own `_start` does the same.
///
/// # Safety
/// Call it once, from the entry code, after `.bss` is clear.
#[cfg(all(
    target_arch = "mips",
    feature = "start-marker",
    not(feature = "runtime")
))]
pub unsafe fn mark_started() {
    // SAFETY: a volatile aligned store to the marker static; the entry code is the only writer.
    unsafe { (&raw mut __psx_rt_started).write_volatile(STARTED) };
}

// Symbols emitted by `psoxide.ld`.
extern "C" {
    static mut __zero_start: u8;
    static mut __bss_end: u8;
    #[cfg(feature = "alloc")]
    static __heap_start: u8;
    #[cfg(feature = "alloc")]
    static __heap_end: u8;
}

#[cfg(all(target_arch = "mips", feature = "runtime"))]
extern "Rust" {
    fn main();
}

#[cfg(all(target_arch = "mips", feature = "runtime"))]
#[used]
#[link_section = ".region"]
static PSX_EXE_REGION: [u8; 55] = *b"PSoXide SDK homebrew executable                        ";

/// Entry point the PSX-EXE loader jumps to.
///
/// The arguments are the MIPS ABI's first three registers as the loader left
/// them. A BIOS boot leaves garbage there, which is why
/// [`psx_io::disc_base::install`] gates on a magic value rather than trusting
/// them; a multi-program loader passes
/// (`HANDOFF_MAGIC`, disc LBA offset, CD-DA track base) so the SDK can find
/// this program's data on a disc it does not own.
///
/// # Safety
/// Called exactly once at boot by the loader. The caller must
/// have set up a valid stack pointer before branching here -- the
/// PSX-EXE header's `initial_sp_base` + `initial_sp_offset` fields
/// guarantee this.
#[cfg(all(
    target_arch = "mips",
    feature = "runtime",
    not(feature = "called-program")
))]
#[no_mangle]
#[link_section = ".text._start"]
pub unsafe extern "C" fn _start(a0: u32, a1: u32, a2: u32) -> ! {
    // SAFETY: as this function's.
    unsafe { start(a0, a1, a2) };
    #[cfg(feature = "boot-trace")]
    tty::println("psx-rt: main returned");
    halt();
}

/// The entry of a program another program calls and that returns to it (feature `called-program`,
/// Hollow Knight's intro blob): `.bss` cleared, the entry state without the parts its caller keeps
/// (VRAM, the display, the CD mixer: see [`entry::set_entry_state`]), `main`, then back to the
/// caller, on the caller's stack. The caller saves and restores the registers it needs around the call
/// (the CPU, interrupt, DMA, timer, SIO and SPU resets still run).
///
/// # Safety
/// Called as a function, once per call, by a program that has loaded this one at its link address
/// and flushed the instruction cache; `` is the caller's, with room for this program's stack.
#[cfg(all(target_arch = "mips", feature = "runtime", feature = "called-program"))]
#[no_mangle]
#[link_section = ".text._start"]
pub unsafe extern "C" fn _start(a0: u32, a1: u32, a2: u32) {
    // The marker the disc tools refuse in a disc's own program: read, so it links.
    // SAFETY: a volatile read of the first byte of a static array.
    let _ = unsafe { core::ptr::read_volatile(CALLED_PROGRAM.as_ptr()) };
    // SAFETY: as this function's.
    unsafe { start(a0, a1, a2) };
}

/// Bytes a called program carries (`.rodata`): mkisopsx refuses a disc program that holds them, so
/// `called-program` cannot end up on a program a BIOS or the scene core starts.
#[cfg(all(target_arch = "mips", feature = "runtime", feature = "called-program"))]
static CALLED_PROGRAM: [u8; 24] = CALLED_PROGRAM_MARKER;

/// The bytes of [`CALLED_PROGRAM`], for the tools that look for them.
pub const CALLED_PROGRAM_MARKER: [u8; 24] = *b"psx-rt:called-program\0\0\0";

/// `_start`'s body, up to and including `main`.
#[cfg(all(target_arch = "mips", feature = "runtime"))]
#[inline(always)]
unsafe fn start(a0: u32, a1: u32, a2: u32) {
    #[cfg(feature = "boot-trace")]
    tty::println("psx-rt: start");

    // Zero BSS (and a host buffer in front of it, psoxide-overlay.ld).
    let bss_start = &raw mut __zero_start;
    let bss_end = &raw const __bss_end;
    let bss_len = bss_end as usize - bss_start as usize;
    if bss_len > 0 {
        // SAFETY: [__zero_start, __bss_end) is this image's .bss as psoxide.ld lays it out (from
        // a host buffer's start when its overlays run there): writable RAM the program owns. No
        // Rust code has run yet, so nothing reads or references it, and zero is each .bss
        // static's initial value (an overlay is in RAM only after its first load).
        unsafe { core::ptr::write_bytes(bss_start, 0, bss_len) };
    }
    // From here a harness may read the program's statics (`__psx_rt_started`).
    // SAFETY: a word of this image's .data, written once before any Rust code reads it.
    unsafe { (&raw mut __psx_rt_started).write_volatile(STARTED) };
    #[cfg(feature = "boot-trace")]
    tty::println("psx-rt: bss ok");

    // Before anything else uses the machine: set it to one documented state instead of
    // inheriting what this BIOS (or the program that handed over) left.
    entry::set_entry_state();

    // Development builds: paint the stack reserve so `watch::stack` can tell how deep it went.
    #[cfg(feature = "mem-watch")]
    watch::paint_stack();

    // Before any game code can replace the exception vector: `wait_vblank` installs lazily only
    // over the word found here.
    interrupts::record_boot_vector();

    // After the zeroing, not before: the bases live in statics.
    // SAFETY: once, at boot, before anything can observe them.
    unsafe { psx_io::disc_base::install(a0, a1, a2) };

    #[cfg(feature = "alloc")]
    {
        let heap_start = &raw const __heap_start as usize;
        let heap_end = &raw const __heap_end as usize;
        // The RAM region ends 0x100 bytes above __heap_end, so a .bss that ends in that window
        // puts __heap_start past __heap_end: that leaves no heap, not a wrapped 4 GiB one.
        let heap_size = heap_end.saturating_sub(heap_start);
        // SAFETY: runs once, before `main` and any allocation. [heap_start, heap_start +
        // heap_size) is the range psoxide.ld leaves between .bss and the stack reserve (empty if
        // they meet), used by nothing else.
        unsafe { heap::init(heap_start, heap_size) };
    }

    #[cfg(feature = "boot-trace")]
    tty::println("psx-rt: main");
    // SAFETY: the game crate defines `#[no_mangle] fn main()` and the link resolves this
    // declaration to it. The signature is not checked across that boundary; a `main` with a
    // different signature would be undefined behaviour.
    unsafe { main() };
}

/// Current MIPS stack pointer (`$sp`). No memory or stack side effects.
#[cfg(target_arch = "mips")]
#[inline(always)]
fn stack_pointer() -> usize {
    let sp: usize;
    // SAFETY: a single register move out of `$sp`.
    unsafe {
        // The allocator may pick $at; `.set noat` keeps the assembler quiet.
        core::arch::asm!(".set noat", "move {}, $sp", ".set at", out(reg) sp, options(nomem, nostack, preserves_flags));
    }
    sp
}

/// Trap (loudly, via TTY) if the live stack pointer has descended into
/// the static data region.
///
/// The linker lays out `.text/.data/.bss` from the load address upward
/// and runs the stack downward from the top of RAM. The two are only
/// safe while `$sp` stays above the top of `.bss`. A large
/// stack-resident object (e.g. a multi-hundred-KB struct held in a
/// `main` local) or very deep call frames push `$sp` *below* `__bss_end`;
/// from there a stack write and a write to some `static` alias the same
/// RAM and silently corrupt each other -- the corruption surfaces far
/// from the cause and is brutal to debug. Call this once the deepest
/// expected stack frame is live (e.g. right after constructing the main
/// scene object) to turn that into an immediate, located halt instead.
///
/// Note: this checks against the *actual* top of static data, not the
/// linker's `__heap_end` stack floor, which currently reserves only a
/// nominal slice and would false-positive on any real stack.
#[cfg(target_arch = "mips")]
pub fn assert_stack_headroom() {
    /// Bytes of slack required between `$sp` and the top of `.bss`.
    const GUARD: usize = 0x800;
    let data_top = &raw const __bss_end as usize;
    let sp = stack_pointer();
    if sp <= data_top.saturating_add(GUARD) {
        tty::print("\nSTACK/DATA COLLISION: $sp=0x");
        tty::print_hex_u32(sp as u32);
        tty::print(" is inside static data (top=0x");
        tty::print_hex_u32(data_top as u32);
        tty::print(").\n  A large stack object or deep call frames overran the stack and\n  now alias `static` memory -- this silently corrupts both. Move big\n  objects into .bss, shrink static buffers, or enlarge the stack.\n");
        halt();
    }
}

/// Infinite loop with no useful side effects. Used after `main()`
/// returns or from panic / reset paths.
#[inline(never)]
pub fn halt() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

/// Panic handler. With the `host-tty` feature it writes the message to the
/// debug console (PCSX-Redux and our emulator print it), then halts; without
/// it, and without `console-diag`'s stop-panel, it just halts.
///
/// A panic raised on a [`scratchpad::ScratchpadStack`] first moves back to
/// the RAM stack, so reporting never runs on the
/// scratchpad. `stack-guard` counts this function's own frame and
/// nothing below it, which is only sound while the report stays out of line.
///
/// Only registered when targeting PS1 hardware. Host builds of the
/// SDK use `std`'s panic handler -- this avoids the lang-item conflict
/// that would otherwise fire when something on host transitively
/// depends on both `psx-rt` and `std`.
#[cfg(all(target_arch = "mips", feature = "runtime"))]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    let info = (info as *const core::panic::PanicInfo<'_>).cast::<u8>();
    scratchpad::leave_for_panic(info, report_panic);
    report_panic(info)
}

#[cfg(all(target_arch = "mips", feature = "runtime"))]
#[inline(never)]
extern "C" fn report_panic(info: *const u8) -> ! {
    // SAFETY: `panic` passes its `&PanicInfo`, alive for the whole panic.
    let info = unsafe { &*info.cast::<core::panic::PanicInfo<'_>>() };
    #[cfg(feature = "console-diag")]
    diag::panic_panel(info);
    #[cfg(not(feature = "console-diag"))]
    {
        tty::print("PANIC: ");
        if let Some(msg) = info.message().as_str() {
            tty::print(msg);
        }
        tty::print("\n");
        if let Some(loc) = info.location() {
            tty::print("  at ");
            tty::print(loc.file());
            tty::print(":");
            // The line number through psx_math::fmt: no fmt machinery, and no UTF-8 validator
            // (its writers return the digits as `&str` unchecked).
            // Only when the console prints: `tty::print` is a no-op without `host-tty`, but
            // the formatting call is not, and a build that prints nothing must not carry it.
            if tty::ENABLED {
                let mut buf = [0u8; psx_math::fmt::U32_DEC_MAX];
                tty::print(psx_math::fmt::u32_dec(&mut buf, loc.line()));
            }
            tty::print("\n");
        }
        halt()
    }
}

#[cfg(all(test, feature = "runtime"))]
mod trampoline_capacity_tests {
    #[test]
    fn selected_header_and_exact_storage_match_the_build_variable() {
        let expected = option_env!("PSX_HAZARD_TRAMPOLINE_WORDS").map_or(96, |text| {
            text.trim().parse::<usize>().expect("a whole number")
        });
        assert_eq!(super::HAZARD_TRAMPOLINE_WORDS, expected);
        assert_eq!(
            core::mem::size_of::<[u32; 2 + super::HAZARD_TRAMPOLINE_WORDS]>(),
            (expected + 2) * 4
        );
        // SAFETY: the host unit test only reads this initialized array; no
        // runtime post-link patcher or guest CPU mutates it in this process.
        let header = unsafe {
            let words = (&raw const super::HAZARD_TRAMPOLINES).cast::<u32>();
            [words.read(), words.add(1).read()]
        };
        assert_eq!(header, [0x4841_5a54, expected as u32]);
    }
}
