//! PS1 memory map.
//!
//! The MIPS R3000A's 4 GiB virtual address space is divided into four
//! segments. On PS1, three of them mirror the same 512 MiB physical
//! address space; only the cache hint changes.
//!
//! | Segment | Virtual range              | Cached | Physical mapping |
//! |---------|----------------------------|--------|------------------|
//! | KUSEG   | `0x0000_0000..0x8000_0000` | yes    | `v & 0x1FFF_FFFF`|
//! | KSEG0   | `0x8000_0000..0xA000_0000` | yes    | `v & 0x1FFF_FFFF`|
//! | KSEG1   | `0xA000_0000..0xC000_0000` | no     | `v & 0x1FFF_FFFF`|
//! | KSEG2   | `0xC000_0000..0xFFFF_FFFF` | n/a    | cache control only |
//!
//! Reference: nocash PSX-SPX "Memory Map" section.

/// Strip the segment bits from a virtual address to get the physical address.
///
/// Valid for KUSEG, KSEG0, and KSEG1. KSEG2 addresses (≥ `0xC000_0000`)
/// do not participate in normal memory accesses -- they are reserved for
/// the cache-control register.
///
/// ```
/// use psx_hw::memory::to_physical;
/// assert_eq!(to_physical(0x0000_1234), 0x0000_1234); // KUSEG
/// assert_eq!(to_physical(0x8000_1234), 0x0000_1234); // KSEG0
/// assert_eq!(to_physical(0xA000_1234), 0x0000_1234); // KSEG1
/// assert_eq!(to_physical(0xBFC0_0000), 0x1FC0_0000); // BIOS via KSEG1
/// ```
#[inline]
pub const fn to_physical(virt: u32) -> u32 {
    virt & 0x1fff_ffff
}

/// Base of KSEG0, the cached mirror of the physical map.
pub const KSEG0_BASE: u32 = 0x8000_0000;

/// The cached (KSEG0) address of any KUSEG, KSEG0 or KSEG1 address: the one
/// canonical form a RAM pointer is compared or handed to DMA in, whichever
/// mirror it was formed through.
///
/// For an address inside main RAM this is the same value as
/// `(addr & 0x001f_ffff) | 0x8000_0000`, the mask the games carried as
/// `canonical_ram`; it differs only for addresses outside RAM (the
/// scratchpad, for one, keeps its own physical address).
///
/// ```
/// use psx_hw::memory::to_kseg0;
/// assert_eq!(to_kseg0(0x0001_2340), 0x8001_2340); // KUSEG
/// assert_eq!(to_kseg0(0x8001_2340), 0x8001_2340); // already KSEG0
/// assert_eq!(to_kseg0(0xA001_2340), 0x8001_2340); // KSEG1
/// assert_eq!(to_kseg0(0x1f80_0000), 0x9f80_0000); // scratchpad
/// ```
#[inline]
#[must_use]
pub const fn to_kseg0(addr: u32) -> u32 {
    KSEG0_BASE | to_physical(addr)
}

/// [`to_kseg0`] of a pointer: the one canonical form a RAM pointer is compared or handed to DMA
/// in. On the guest it is `to_kseg0` on the address; on a host build, where a pointer is not a
/// 32-bit PS1 address, it is the pointer unchanged.
#[inline(always)]
#[must_use]
pub fn to_kseg0_ptr<T>(p: *const T) -> *const T {
    #[cfg(target_arch = "mips")]
    {
        to_kseg0(p as usize as u32) as usize as *const T
    }
    #[cfg(not(target_arch = "mips"))]
    {
        p
    }
}

/// [`to_kseg0_ptr`] for a mutable pointer.
#[inline(always)]
#[must_use]
pub fn to_kseg0_mut<T>(p: *mut T) -> *mut T {
    to_kseg0_ptr(p.cast_const()).cast_mut()
}

/// Base of KSEG1, the uncached mirror of the physical map.
pub const KSEG1_BASE: u32 = 0xa000_0000;

/// The uncached (KSEG1) address of physical address `phys`, the view device
/// registers outside the I/O window are conventionally accessed through.
///
/// ```
/// use psx_hw::memory::{expansion2, to_kseg1};
/// assert_eq!(to_kseg1(expansion2::telemetry::EVENT), 0xBF80_2F00);
/// ```
#[inline]
pub const fn to_kseg1(phys: u32) -> u32 {
    KSEG1_BASE | to_physical(phys)
}

/// Main RAM: 2 MiB starting at physical `0x0000_0000`.
pub mod ram {
    /// Physical base address.
    pub const BASE: u32 = 0x0000_0000;
    /// Size in bytes (2 MiB).
    pub const SIZE: usize = 2 * 1024 * 1024;
    /// Hardware-mirrored range: 2 MiB of physical RAM repeats four times,
    /// filling `0x0000_0000..0x0080_0000`.
    pub const MIRROR_END: u32 = 0x0080_0000;
}

/// Expansion Region 1: up to 8 MiB for parallel-port carts.
///
/// Unused by stock hardware; reads return `0xFF`.
pub mod expansion1 {
    /// Physical base address.
    pub const BASE: u32 = 0x1f00_0000;
    /// Maximum size (configurable via `EXP1_DELAY_SIZE` register).
    pub const SIZE: usize = 8 * 1024 * 1024;
}

/// Scratchpad RAM: 1 KiB of fast CPU-local memory.
///
/// Lives inside the D-cache; accessible only through KUSEG or KSEG0, never
/// KSEG1 (uncached access to scratchpad is undefined).
pub mod scratchpad {
    /// Physical base address.
    pub const BASE: u32 = 0x1f80_0000;
    /// Size in bytes (1 KiB).
    pub const SIZE: usize = 1024;
}

/// Hardware I/O registers.
///
/// Every MMIO register lives in this 4 KiB window. Individual register
/// addresses are defined in the module for their owning hardware block
/// (`gpu`, `spu`, `cd`, …).
pub mod io {
    /// Physical base address.
    pub const BASE: u32 = 0x1f80_1000;
    /// Size in bytes (4 KiB). Expansion 2 begins immediately after at
    /// `0x1F80_2000`.
    pub const SIZE: usize = 4 * 1024;
}

/// Expansion Region 2: 8 KiB debug / dev-kit port.
pub mod expansion2 {
    /// Physical base address.
    pub const BASE: u32 = 0x1f80_2000;
    /// Size in bytes (8 KiB).
    pub const SIZE: usize = 8 * 1024;
    /// POST status byte: BIOS writes progress codes here during boot.
    pub const POST: u32 = 0x1f80_2041;
    /// Debug console character-out: a byte stored here is printed on the host
    /// by PCSX-Redux, OpenBIOS's own `putchar` and PSoXide's emulator. A
    /// retail console raises a data bus error on a store here when Expansion 2 is configured at 128 bytes
    /// (the entry state does; seen 2026-11-14 on an SCPH-9002), so no program that runs on a console may
    /// store to it.
    pub const DEBUG_CONSOLE: u32 = 0x1f80_2080;

    /// PSoXide's emulator-only telemetry port: four word registers in the
    /// expansion window that instrumented guests write and the emulator
    /// timestamps. Retail hardware sees ordinary expansion-port accesses.
    pub mod telemetry {
        /// Physical base of the port.
        pub const BASE: u32 = super::BASE + 0x0f00;
        /// Event command word (`kind << 24 | id`); a write appends one event.
        pub const EVENT: u32 = BASE;
        /// Event value latch; the next event write snapshots it.
        pub const VALUE: u32 = BASE + 4;
        /// Read only: low 32 bits of the emulator's guest cycle counter.
        pub const CYCLES: u32 = BASE + 8;
        /// Write only: debug-log bytes; a newline commits one line.
        pub const LOG: u32 = BASE + 12;
        /// Write only: a primitive-class word for a depth-sort probe, read by
        /// emulator builds that have one and ignored by the rest. Measurement
        /// builds only, like every port here.
        pub const SORT_CLASS: u32 = BASE + 0x28;
        /// Write only: view depth (GTE SZ units) of a CPU-projected vertex, for the texture-warp
        /// probe. Written before [`WARP_XY`], which commits the vertex. Measurement builds only.
        pub const WARP_Z: u32 = BASE + 0x20;
        /// Write only: the vertex's screen position (`y << 16 | x & 0xffff`); commits the vertex
        /// whose depth was written to [`WARP_Z`].
        pub const WARP_XY: u32 = BASE + 0x24;
    }
}

/// The memory controller's access-timing registers (nocash PSX-SPX "Memory Control"). The
/// base-address and RAM-size registers beside them are not here: a program never sets those.
pub mod timing {
    /// Expansion 1 (parallel port) delay and size.
    pub const EXPANSION1: u32 = 0x1f80_1008;
    /// Expansion 3 delay and size.
    pub const EXPANSION3: u32 = 0x1f80_100c;
    /// BIOS ROM delay and size.
    pub const BIOS_ROM: u32 = 0x1f80_1010;
    /// SPU delay and size.
    pub const SPU: u32 = 0x1f80_1014;
    /// CD-ROM controller delay and size.
    pub const CDROM: u32 = 0x1f80_1018;
    /// Expansion 2 delay and size.
    pub const EXPANSION2: u32 = 0x1f80_101c;
    /// Common delay: the extra cycles around every device access.
    pub const COMMON: u32 = 0x1f80_1020;

    /// Each register with the value a program starts with (`psx_rt::entry` writes them).
    ///
    /// They are the values the retail BIOS programs, from PSX-SPX; the SPU word is the
    /// one a retail console measured at program start (hardware tests, boot capture). OpenBIOS
    /// writes a few of its own (CD-ROM `0x00020943`, common `0x0000132C`, Expansion 2
    /// `0x00080777`), and Sony versions need not agree either, which is why a program sets
    /// them instead of taking what it finds.
    pub const ENTRY: [(u32, u32); 7] = [
        (EXPANSION1, 0x0013_243f),
        (EXPANSION3, 0x0000_3022),
        (BIOS_ROM, 0x0013_243f),
        (SPU, 0x2009_31e1),
        (CDROM, 0x0002_0843),
        (EXPANSION2, 0x0007_0777),
        (COMMON, 0x0000_1325),
    ];
}

/// Expansion Region 3: 2 MiB, rarely used.
pub mod expansion3 {
    /// Physical base address.
    pub const BASE: u32 = 0x1fa0_0000;
    /// Size in bytes (2 MiB).
    pub const SIZE: usize = 2 * 1024 * 1024;
}

/// BIOS ROM: 512 KiB.
///
/// Conventionally accessed via KSEG1 at `0xBFC0_0000` so that the initial
/// boot sequence runs uncached (important because the I-cache starts in
/// an undefined state at reset).
pub mod bios {
    /// Physical base address.
    pub const BASE: u32 = 0x1fc0_0000;
    /// Size in bytes (512 KiB).
    pub const SIZE: usize = 512 * 1024;
    /// Reset vector: KSEG1 view of BIOS base.
    pub const RESET_VECTOR: u32 = 0xbfc0_0000;
}

/// Cache control register at `0xFFFE_0130`.
///
/// The only KSEG2 address actually used by PS1 software. Controls the
/// I-cache enable, scratchpad enable, and a handful of debug bits. Bit
/// names and the "usually" settings follow psx-spx, "Memory Control",
/// FFFE0130h.
///
/// This is the hardware map, for the emulator and host tools. Guest code never writes the
/// register: changing it (or isolating the cache) while a DMA channel runs corrupts the next
/// instruction fetch on a console. `psx_rt::cache` is the only code that does it, behind a
/// DMA-idle gate, and the `cache-gate` link check fails an image in which anything else does
/// (`sdk/docs/CACHE-CONTROL.md`).
pub mod cache_control {
    /// Virtual address. Does not follow the KUSEG/KSEG0/KSEG1 mirror rule.
    pub const ADDR: u32 = 0xfffe_0130;

    /// Bit 2: tag test mode. While COP0 SR.IsC is set, word stores to
    /// `0x000..0x1000` write instruction-cache tags, which is how a line
    /// is invalidated.
    pub const TAG_TEST: u32 = 1 << 2;
    /// Bit 3: scratchpad mode.
    pub const SCRATCHPAD: u32 = 1 << 3;
    /// Bit 7: data cache (the scratchpad) enable.
    pub const DATA_CACHE: u32 = 1 << 7;
    /// Bits 8-9 = 1: instruction-cache refills fetch 4 words.
    pub const I_REFILL_4_WORDS: u32 = 1 << 8;
    /// Bit 11: instruction cache enable.
    pub const I_CACHE: u32 = 1 << 11;
    /// Bit 13: read priority.
    pub const READ_PRIORITY: u32 = 1 << 13;
    /// Bit 14: no wait state.
    pub const NO_WAIT_STATE: u32 = 1 << 14;
    /// Bit 15: bus grant. DMA never completes without it.
    pub const BUS_GRANT: u32 = 1 << 15;
    /// Bit 16: load scheduling.
    pub const LOAD_SCHEDULING: u32 = 1 << 16;

    /// The setting used while invalidating the instruction cache: cache
    /// on, tag test mode on, scratchpad off.
    pub const FLUSH: u32 = TAG_TEST | I_CACHE;

    /// The normal running setting: every bit psx-spx lists as usually
    /// set. It is also the literal the BIOS ROM writes after its own flush
    /// (read from SCPH-5501, 5502 and 7502); a hardware-tests case that
    /// reads the register after boot would confirm it on a console.
    pub const RUNNING: u32 = SCRATCHPAD
        | DATA_CACHE
        | I_REFILL_4_WORDS
        | I_CACHE
        | READ_PRIORITY
        | NO_WAIT_STATE
        | BUS_GRANT
        | LOAD_SCHEDULING;
}

#[cfg(test)]
mod tests {
    /// The game-side `canonical_ram` mask, kept as the oracle.
    fn game_canonical_ram(addr: u32) -> u32 {
        (addr & 0x001f_ffff) | 0x8000_0000
    }

    #[test]
    fn to_kseg0_equals_the_game_mask_on_every_ram_word_in_all_three_segments() {
        for base in [0x0000_0000u32, 0x8000_0000, 0xa000_0000] {
            let mut off = 0u32;
            while off < 0x0020_0000 {
                let a = base + off;
                assert_eq!(to_kseg0(a), game_canonical_ram(a), "{a:#x}");
                off += if cfg!(miri) { 4092 } else { 4 };
            }
        }
    }

    #[test]
    fn to_kseg0_ptr_is_the_pointer_on_a_host() {
        let x = 5u32;
        let p = &raw const x;
        assert_eq!(to_kseg0_ptr(p), p);
        assert_eq!(to_kseg0_mut(p.cast_mut()), p.cast_mut());
    }

    use super::*;

    #[test]
    fn bios_reset_vector_resolves_to_physical_bios_base() {
        assert_eq!(to_physical(bios::RESET_VECTOR), bios::BASE);
    }

    #[test]
    fn io_window_fits_inside_scratchpad_to_expansion2_gap() {
        assert!(io::BASE + io::SIZE as u32 <= expansion2::BASE);
        assert!(scratchpad::BASE + scratchpad::SIZE as u32 <= io::BASE);
    }

    #[test]
    fn ram_mirrors_fill_expected_window() {
        assert_eq!(ram::SIZE as u32 * 4, ram::MIRROR_END);
    }

    /// The games' `canonical_ram` mask, kept here as the oracle.
    fn canonical_ram(addr: u32) -> u32 {
        (addr & 0x001f_ffff) | 0x8000_0000
    }

    #[test]
    fn to_kseg0_matches_the_games_ram_mask_over_ram_in_every_mirror() {
        for base in [0x0000_0000u32, 0x8000_0000, 0xa000_0000] {
            for off in (0..ram::SIZE as u32).step_by(4093) {
                assert_eq!(to_kseg0(base + off), canonical_ram(base + off));
            }
            let last = base + ram::SIZE as u32 - 1;
            assert_eq!(to_kseg0(last), canonical_ram(last));
        }
    }

    #[test]
    fn to_kseg0_is_idempotent_and_const() {
        const A: u32 = to_kseg0(0xa001_0000);
        assert_eq!(A, 0x8001_0000);
        assert_eq!(to_kseg0(A), A);
        assert_eq!(to_physical(to_kseg0(0xbf80_2f00)), 0x1f80_2f00);
    }

    #[test]
    fn cache_control_settings_add_up() {
        assert_eq!(cache_control::FLUSH, 0x0000_0804);
        assert_eq!(cache_control::RUNNING, 0x0001_e988);
    }
}
