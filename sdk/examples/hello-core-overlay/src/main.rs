//! `hello-core-overlay` -- a program on the scene core with a fixed-address overlay
//! (psoxide-overlay.ld), loaded, written over and loaded again.
//!
//! Overlay 1 holds `menu_sum` and its table `SQUARES`, linked with the program at `OVERLAY_VMA`
//! (ram.ld) but kept out of its EXE: `psx-exe --overlay` writes it as `MENU.OVL`, and the scene
//! disc's manifest names it. `menu_sum` calls back into resident code, the way a title menu calls
//! the game's own drawing and input code.
//!
//! The program loads the overlay with the core and calls it, then writes over every word of its
//! range, as a game does when its world takes that memory, and loads it again. With
//! `class=volatile` (the shipping case) the core reads it again and the second call gives the same
//! sum: `hello-core-overlay: PASS`. With `class=swap` the core trusts the overlay's loaded bit,
//! returns at once and leaves the overwritten words in place: the program sees them and stops with
//! `hello-core-overlay: STALE` instead of jumping into them.
//!
//! Then Half-Life's quit to the title: a far read, the overlay again, the pack header right after
//! it on the disc, the menu art. On the discs where the overlay carries the header as its tail
//! (`place=before-world tail=1`) the header comes from RAM; on the others it is read after the
//! core's stop. The CD command log of each disc shows what that costs.
//!
//! The `prefetch` build (feature `prefetch`) then reads in the background as a game reads its next
//! room (`psx_cdstream::prefetch` with `core-cd`: the core's stream client): a prefetch polled with
//! busy stretches between polls must match a blocking core read of the same sectors word for word;
//! the core's blocking read must refuse while it runs (0x31); a prefetch cancelled mid-read and
//! one cancelled during its seek must each leave the drive to a blocking read that works.
//!
//! The `host` build (feature `host`, linked with ram-host.ld) puts the overlay over a static,
//! `WORLD`, in `.bss.overlay_host`: psoxide-overlay.ld makes it the host buffer, so the overlay
//! runs at its start without an OVERLAY_VMA and the link keeps every other overlap an error. The
//! program checks that `_start` zeroed it, then runs the same steps over it.
#![no_std]
#![no_main]

extern crate psx_rt;

use core::hint::black_box;
use psx_core::{abi, link};
use psx_rt::tty;

extern "C" {
    static __overlay_vma: u32;
    static __overlay_end: u32;
    static __overlay_1_bytes: u32;
    #[cfg(feature = "boot")]
    static __boot_lma: u32;
}

/// The overlay's image index in the scene table (image 0 is this program).
const MENU: u32 = 1;
/// The sum `menu_sum(8)` gives: 0 + 1 + 4 + ... + 49.
const SUM: u32 = 140;

/// The program's copy of its scene table: header and rows, read by the first load.
static mut TABLE: [u32; 64] = [0; 64];

/// Read-only data in the overlay.
#[link_section = ".rodata.overlay.1.squares"]
static SQUARES: [u32; 8] = [0, 1, 4, 9, 16, 25, 36, 49];

/// Resident code the overlay calls.
#[inline(never)]
fn resident_add(a: u32, b: u32) -> u32 {
    a.wrapping_add(black_box(b))
}

/// Overlay code: the sum of the first `n` squares, through resident code.
#[inline(never)]
#[link_section = ".text.overlay.1.menu_sum"]
fn menu_sum(n: u32) -> u32 {
    let mut sum = 0;
    for square in SQUARES.iter().take(n as usize) {
        sum = resident_add(sum, *square);
    }
    sum
}

fn fail(what: &str, value: u32) -> ! {
    tty::print("hello-core-overlay: FAIL ");
    tty::print(what);
    tty::print(" ");
    tty::print_hex_u32(value);
    tty::println("");
    loop {}
}

/// Load the overlay and call it, unless the load left stale words in its place.
fn load_and_call(table: &mut [u32], round: &str) -> u32 {
    let r = link::load_image(MENU, table);
    if r != 0 {
        fail("load", r);
    }
    tty::print("hello-core-overlay: ");
    tty::print(round);
    tty::println(" load ok");
    // Link-time symbol: only its address is taken.
    let start = core::ptr::addr_of!(__overlay_vma) as *const u32;
    // SAFETY: the overlay's first word, in this program's RAM.
    if unsafe { core::ptr::read_volatile(start) } == 0xffff_ffff {
        tty::println("hello-core-overlay: STALE");
        loop {}
    }
    menu_sum(black_box(8))
}

/// `WORLD.PAK`'s first sector (every disc of this example has the pack at LBA 1024).
const PACK_LBA: u32 = 1024;
/// A sector far into the pack, read first so the drive starts far away (Half-Life's head sits
/// near its last map's data when the player quits to the title).
const FAR_LBA: u32 = PACK_LBA + 2000;
/// The sector read after the header (Half-Life's menu art, 21 sectors into the pack).
const ART_LBA: u32 = PACK_LBA + 21;
/// "PSOXWPAK", the pack header's magic, as two little-endian words.
const PACK_MAGIC: [u32; 2] = [0x584f_5350, 0x4b41_5057];

/// One sector of scratch for the reads around the header.
static mut SECTOR: [u32; 512] = [0; 512];
/// The pack header as the program uses it.
static mut HEADER: [u32; 512] = [0; 512];

/// Half-Life's quit to the title: the drive far away, the menu overlay loaded, the pack header
/// read next, then the menu art. With `tail=1` on the overlay's line the header came in with the
/// overlay (one read, no stop between); otherwise it is read after the core's stop, the way
/// Half-Life reads it now (a stream of one sector at an implicit seek, then a Pause).
fn header_after_overlay(table: &mut [u32]) {
    // SAFETY: the one reference to each buffer, taken once.
    let (sector, header) = unsafe {
        (
            &mut *core::ptr::addr_of_mut!(SECTOR),
            &mut *core::ptr::addr_of_mut!(HEADER),
        )
    };
    // SAFETY: one sector's worth of words.
    let r = unsafe { link::read(FAR_LBA, 1, sector.as_mut_ptr(), None) };
    if r != 0 {
        fail("far read", r);
    }
    tty::println("hello-core-overlay: header phase");
    if load_and_call(table, "menu") != SUM {
        fail("menu sum", 0);
    }
    // Link-time symbol: only its address is taken (it is the overlay file's size).
    let own = core::ptr::addr_of!(__overlay_1_bytes) as u32;
    match link::image_tail(MENU, own, table) {
        Some(tail) => {
            header.copy_from_slice(&tail[..512]);
            tty::println("hello-core-overlay: header from the tail");
        }
        None => {
            let mut r = link::stream_open(PACK_LBA, abi::STREAM_IMPLICIT_SEEK);
            if r == 0 {
                // SAFETY: one sector's worth of words.
                r = unsafe { link::stream_sector(header.as_mut_ptr()) };
            }
            let _ = link::pause();
            if r != 0 {
                fail("header read", r);
            }
            tty::println("hello-core-overlay: header read after the overlay");
        }
    }
    if header[..2] != PACK_MAGIC {
        fail("header magic", header[0]);
    }
    // SAFETY: one sector's worth of words.
    let r = unsafe { link::read(ART_LBA, 1, sector.as_mut_ptr(), None) };
    if r != 0 {
        fail("art read", r);
    }
    tty::println("hello-core-overlay: art read");
}

/// The world's memory in the `host` build: a static in `.bss.overlay_host`, psoxide-overlay.ld's
/// host buffer. The overlay runs at its start (no OVERLAY_VMA), and `_start` zeroes it with .bss.
#[cfg(feature = "host")]
#[link_section = ".bss.overlay_host"]
static mut WORLD: [u32; 4096] = [0; 4096];

/// The `host` build: the overlay runs over `WORLD`, which starts zeroed although the EXE stores
/// the core's image right where it lies.
#[cfg(feature = "host")]
fn check_host() {
    // Two symbols, one address: hidden from the compiler, which takes distinct statics to differ.
    let world = black_box(core::ptr::addr_of!(WORLD) as *const u32);
    // Link-time symbol: only its address is taken.
    let vma = core::ptr::addr_of!(__overlay_vma) as u32;
    if world as u32 != vma {
        fail("host address", world as u32);
    }
    let mut at = 0;
    while at < 4096 {
        // SAFETY: a word of the buffer, read as memory holds it (the compiler would take the
        // static's initial zeros).
        if unsafe { core::ptr::read_volatile(world.add(at)) } != 0 {
            fail("host not zeroed at word", at as u32);
        }
        at += 1;
    }
    tty::print("hello-core-overlay: host buffer zeroed at ");
    tty::print_hex_u32(vma);
    tty::println("");
}

#[cfg(not(feature = "host"))]
fn check_host() {}

/// Boot-only data for the `boot` build: 4 KiB stored after `.data`, copied to its run range by
/// the boot mover, and then under the host buffer.
#[cfg(feature = "boot")]
#[link_section = ".rodata.boot_only.hello_core_overlay.BOOT_WORDS"]
static BOOT_WORDS: [u32; 1024] = {
    let mut w = [0u32; 1024];
    let mut i = 0;
    while i < 1024 {
        w[i] = 0x9e37_79b9u32.wrapping_mul(i as u32 + 1);
        i += 1;
    }
    w
};

/// The `boot` build's boot-only code: sums its boot-only data where the mover put it.
#[cfg(feature = "boot")]
#[inline(never)]
#[link_section = ".text.boot_only.hello_core_overlay.boot_sum"]
fn boot_sum() -> u32 {
    let mut sum = 0u32;
    let mut i = 0;
    while i < 1024 {
        // SAFETY: a word of the boot-only static, at its run address.
        sum = sum
            .wrapping_add(unsafe { core::ptr::read_volatile(core::ptr::addr_of!(BOOT_WORDS[i])) });
        i += 1;
    }
    sum
}

/// The `boot` build: the boot-only code ran from its run range, and the host starts at or below
/// the boot-only store (its memory reused, not left under the host).
#[cfg(feature = "boot")]
fn check_boot() {
    let mut want = 0u32;
    let mut i = 0u32;
    while i < 1024 {
        want = want.wrapping_add(0x9e37_79b9u32.wrapping_mul(i + 1));
        i += 1;
    }
    let got = boot_sum();
    if got != want {
        fail("boot sum", got);
    }
    // Link-time symbols: only their addresses are taken.
    let vma = core::ptr::addr_of!(__overlay_vma) as u32;
    let store = core::ptr::addr_of!(__boot_lma) as u32;
    if vma > store {
        fail("host above the boot store", vma);
    }
    tty::println("hello-core-overlay: boot ran, host over the boot store");
}

#[cfg(not(feature = "boot"))]
fn check_boot() {}

#[cfg(feature = "prefetch")]
mod background {
    use super::{fail, link};
    use core::hint::black_box;
    use psx_cdstream::prefetch::{self, Status};
    use psx_rt::tty;

    /// The sectors read: the program's own EXE and what follows it (anything not all one byte).
    const LBA: u32 = psx_core::abi::table::BOOT_EXE_LBA;
    const SECTORS: u32 = 16;
    const WORDS: usize = SECTORS as usize * 512;

    static mut REFERENCE: [u32; WORDS] = [0; WORDS];
    static mut BUFFER: [u32; WORDS] = [0; WORDS];

    /// A refusal as a number for the TTY: 1 busy, 2 arguments, 3 client, 4 drive.
    fn refusal(e: prefetch::Refused) -> u32 {
        use prefetch::Refused::{Arguments, Busy, Client, Drive};
        [Busy, Arguments, Client, Drive]
            .iter()
            .position(|&r| r == e)
            .map_or(0, |p| p as u32 + 1)
    }

    fn spin(n: u32) {
        let mut i = 0;
        while i < n {
            black_box(i);
            i += 1;
        }
    }

    fn fill(buffer: &mut [u32; WORDS], word: u32) {
        for w in buffer.iter_mut() {
            // SAFETY: a word of the buffer; no read is running.
            unsafe { core::ptr::write_volatile(w, word) };
        }
    }

    /// The first `sectors` sectors of the buffer equal the reference.
    fn same(buffer: &[u32; WORDS], reference: &[u32; WORDS], sectors: u32) -> bool {
        let n = sectors as usize * 512;
        // SAFETY: words of two live statics; the reads have ended.
        (0..n).all(|i| unsafe {
            core::ptr::read_volatile(&buffer[i]) == core::ptr::read_volatile(&reference[i])
        })
    }

    /// A blocking read into the buffer, compared with the reference.
    fn blocking(buffer: &mut [u32; WORDS], reference: &[u32; WORDS], what: &str) {
        fill(buffer, 0x5555_5555);
        // SAFETY: SECTORS sectors of words.
        let r = unsafe { link::read(LBA, SECTORS, buffer.as_mut_ptr(), None) };
        if r != 0 || !same(buffer, reference, SECTORS) {
            fail(what, r);
        }
    }

    pub(super) fn run() {
        // SAFETY: the one reference to each buffer, taken once.
        let (reference, buffer) = unsafe {
            (
                &mut *core::ptr::addr_of_mut!(REFERENCE),
                &mut *core::ptr::addr_of_mut!(BUFFER),
            )
        };
        fill(reference, 0xaaaa_aaaa);
        // SAFETY: SECTORS sectors of words.
        let r = unsafe { link::read(LBA, SECTORS, reference.as_mut_ptr(), None) };
        if r != 0 {
            fail("prefetch reference read", r);
        }
        // Polled with busy stretches of growing length between polls.
        fill(buffer, 0x5555_5555);
        let before = psx_rt::interrupts::vblank_count();
        // SAFETY: the buffer is not touched until poll() says the read ended.
        if let Err(e) = unsafe { prefetch::begin(LBA, SECTORS, buffer.as_mut_ptr()) } {
            fail("prefetch begin", refusal(e));
        }
        let begin_vblanks = psx_rt::interrupts::vblank_count().wrapping_sub(before);
        // The core's blocking read is refused while the prefetch holds the drive.
        let mut sector = [0u32; 512];
        // SAFETY: one sector of words.
        let refused = unsafe { link::read(LBA, 1, sector.as_mut_ptr(), None) };
        if refused != psx_core::abi::code::CLIENT {
            fail("blocking read during a prefetch", refused);
        }
        let mut polls = 0u32;
        let status = loop {
            match prefetch::poll() {
                Status::Pending { .. } => {}
                other => break other,
            }
            polls += 1;
            spin((polls % 7) * 20_000);
            if polls > 2_000_000 {
                fail("prefetch never ended", polls);
            }
        };
        if status != Status::Done || !same(buffer, reference, SECTORS) {
            fail("prefetch data", prefetch::transfers());
        }
        tty::print("hello-core-overlay: prefetch matches the blocking read, polls ");
        tty::print_hex_u32(polls);
        tty::print(" begin vblanks ");
        tty::print_hex_u32(begin_vblanks);
        tty::println("");
        blocking(buffer, reference, "blocking read after a prefetch");

        // Cancelled after 4 sectors, then cancelled during the seek: each time a blocking read
        // after it works.
        for after in [4u32, 0] {
            fill(buffer, 0x5555_5555);
            // SAFETY: as above; cancel() ends the read.
            if let Err(e) = unsafe { prefetch::begin(LBA, SECTORS, buffer.as_mut_ptr()) } {
                fail("prefetch begin (cancel)", refusal(e));
            }
            let mut landed = 0;
            while after > 0 {
                match prefetch::poll() {
                    Status::Pending { received } if received < after => {}
                    Status::Pending { received } => {
                        landed = received;
                        break;
                    }
                    _ => break,
                }
            }
            if !prefetch::cancel() {
                fail("prefetch cancel", after);
            }
            if prefetch::poll() != Status::Failed(0) || !same(buffer, reference, landed) {
                fail("prefetch after cancel", landed);
            }
            blocking(buffer, reference, "blocking read after a cancel");
            tty::print("hello-core-overlay: prefetch cancelled after ");
            tty::print_hex_u32(landed);
            tty::println(" sectors, blocking read after it ok");
        }
        tty::println("hello-core-overlay: prefetch ok");
    }
}

#[cfg(not(feature = "prefetch"))]
mod background {
    pub(super) fn run() {}
}

#[no_mangle]
fn main() {
    tty::println("hello-core-overlay: main");
    if link::window_hash() != link::CORE_HASH {
        fail("window", link::window_hash());
    }
    check_host();
    check_boot();
    // SAFETY: the one reference to the table, taken once.
    let table = unsafe { &mut *core::ptr::addr_of_mut!(TABLE) };
    let first = load_and_call(table, "first");
    if first != SUM {
        fail("first sum", first);
    }
    // What a game's world does to the memory once play starts: every word of the overlay's range
    // written over, with a word that is no instruction.
    // Link-time symbols: only their addresses are taken.
    let start = core::ptr::addr_of!(__overlay_vma) as *mut u32;
    let end = core::ptr::addr_of!(__overlay_end) as *mut u32;
    let mut at = start;
    while at < end {
        // SAFETY: psoxide-overlay.ld's run range, this program's own memory, unused now.
        unsafe { core::ptr::write_volatile(at, 0xffff_ffff) };
        at = at.wrapping_add(1);
    }
    psx_rt::cache::flush_instruction_cache_range(start as u32, end as u32);
    tty::print("hello-core-overlay: overlay memory overwritten ");
    tty::print_hex_u32(start as u32);
    tty::print(" ");
    tty::print_hex_u32(end as u32);
    tty::println("");
    let second = load_and_call(table, "second");
    if second != SUM {
        fail("second sum", second);
    }
    header_after_overlay(table);
    background::run();
    tty::println("hello-core-overlay: PASS");
    loop {}
}
