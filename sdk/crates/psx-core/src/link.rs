// SPDX-License-Identifier: GPL-2.0-or-later
//! The program side of the core: the embedded image, `__core_boot`, and the calls.
//!
//! A program on the core links with `-T psoxide-core.ld` before psoxide.ld and a `-T` file that
//! sets `RAM_SIZE_OVERRIDE = 0x1FE000`. The script stores [`IMAGE`] right after `.data` (where
//! `.bss` will be; the program's EXE is written from load addresses, see psoxide.ld), makes
//! `__core_boot` the header's entry and gives the jump-table slots their addresses.
//! `__core_boot` then runs before psx-rt's `_start`:
//!
//! 1. it keeps `$a0..$a3` and moves `$sp` to `STACK_INIT` (a BIOS hands over 0x801FFFF0, inside
//!    the handoff block);
//! 2. on a cold entry (anything but a core switch) it copies the image up into the window and
//!    zeroes the rest of the window (the core's statics);
//! 3. it hashes the window and stops on the fatal screen, stage 0x01, if the hash is not this
//!    program's [`CORE_HASH`];
//! 4. it calls the core's attach with `$a0..$a2` and the hash, and jumps on with `$a0..$a2` as
//!    it found them: to the boot-overlay mover `__boot_entry` when psoxide-boot.ld is linked,
//!    else to psx-rt's `_start` (psoxide-core.ld's `__core_next`).
//!
//! So a program behaves the same booted from the BIOS on its own disc, chain-loaded at an LBA
//! offset on a bigger disc, or switched to by the core.

use crate::abi::{self, block};
use crate::{fatal, fnv};

/// The core image, word aligned.
#[repr(C, align(4))]
#[allow(
    clippy::exhaustive_structs,
    reason = "the image's bytes and nothing else, built by include_bytes"
)]
pub struct Image<const N: usize>(pub [u8; N]);

const IMAGE_BYTES: &[u8] = include_bytes!(env!("PSX_CORE_IMAGE"));
const LEN: usize = IMAGE_BYTES.len();

/// The image this program carries, stored by psoxide-core.ld after `.data`.
#[cfg_attr(target_arch = "mips", link_section = ".psx_core")]
#[used]
#[no_mangle]
pub static IMAGE: Image<LEN> = {
    let mut bytes = [0u8; LEN];
    let mut i = 0;
    while i < LEN {
        bytes[i] = IMAGE_BYTES[i];
        i += 1;
    }
    Image(bytes)
};

/// Word FNV of [`IMAGE`]: what the window must hash to.
pub const CORE_HASH: u32 = fnv::of_bytes(IMAGE_BYTES);

/// Bytes of the image.
pub const CORE_BYTES: u32 = LEN as u32;

const _: () = assert!(LEN.is_multiple_of(4), "the core image is whole words");
const _: () = assert!(
    CORE_HASH != 0,
    "the core takes a zero hash for no live core"
);
const _: () = assert!(
    LEN as u32 <= abi::WINDOW_BYTES,
    "the core image fits the window"
);

extern "C" {
    static __psx_core_store_lma: u32;
    fn __psx_core_attach(a0: u32, a1: u32, a2: u32, hash: u32);
    fn psx_core_switch(scene: u32, args: *const [u32; 4], table: *const u32) -> u32;
    fn psx_core_load_image(image: u32, table: *const u32) -> u32;
    fn psx_core_read(
        lba: u32,
        sectors: u32,
        dst: *mut u32,
        hook: Option<extern "C" fn(u32)>,
    ) -> u32;
    fn psx_core_pause() -> u32;
    fn psx_core_client_attach() -> u32;
    fn psx_core_client_detach();
    fn psx_core_fatal(stage: u32) -> !;
    fn psx_core_release();
    fn psx_core_stream_open(lba: u32, flags: u32) -> u32;
    fn psx_core_stream_sector(dst: *mut u32) -> u32;
    // `a` is an address: `usize`, as psx-io's `core-cd` declares the same symbol (one 32-bit
    // register on the console, where the core's own definition takes it as `u32`).
    fn psx_core_cd(op: u32, a: usize, b: u32, c: *mut u8) -> u32;
    fn psx_core_set_idle_hook(hook: Option<extern "C" fn()>);
}

fn r32(addr: u32) -> u32 {
    // SAFETY: the handoff block or the window, fixed RAM.
    unsafe { core::ptr::read_volatile(addr as *const u32) }
}

/// Whether the handoff block is valid.
#[must_use]
pub fn block_valid() -> bool {
    r32(block::ADDR + block::OFF_MAGIC) == block::MAGIC
        && r32(block::ADDR + block::OFF_NOT_MAGIC) == !block::MAGIC
        && r32(block::ADDR + block::OFF_VERSION) & 0xffff >= block::VERSION
}

/// The Rust half of `__core_boot`. No statics: `.bss` is not cleared yet, and its first bytes
/// are where the image is stored.
///
/// Built for size whatever the program's opt-level: at speed LLVM unrolled the zeroing of the
/// window's tail completely (one store per word left after the image, 852 B in all against 300 B),
/// and it runs once per program start.
#[optimize(size)]
#[no_mangle]
#[cfg_attr(target_arch = "mips", link_section = ".text_entry.__core_boot_rs")]
extern "C" fn __core_boot_rs(a0: u32, a1: u32, a2: u32, a3: u32) {
    let core_entry = a3 == block::ADDR
        && block_valid()
        && r32(block::ADDR + block::OFF_FLAGS) & block::FLAG_CORE_ENTRY != 0;
    let window = abi::WINDOW as *mut u32;
    if !core_entry {
        // SAFETY: the stored image is LEN bytes at __psx_core_store_lma (psoxide-core.ld); the window
        // is this program's to fill, nothing runs from it yet.
        unsafe {
            let from = core::ptr::addr_of!(__psx_core_store_lma);
            let mut i = 0;
            while i < LEN / 4 {
                core::ptr::write_volatile(window.add(i), core::ptr::read_volatile(from.add(i)));
                i += 1;
            }
            while i < (abi::WINDOW_BYTES / 4) as usize {
                core::ptr::write_volatile(window.add(i), 0);
                i += 1;
            }
        }
    }
    // SAFETY: the window is fixed RAM.
    if unsafe { fnv::of_ram(window, CORE_HASH_WORDS) } != CORE_HASH {
        // SAFETY: interrupts off before the screen is touched; nothing to return to.
        #[cfg(target_arch = "mips")]
        unsafe {
            core::arch::asm!("mtc0 $zero, $12", "nop", "nop")
        };
        fatal::paint(abi::code::WINDOW_HASH);
        loop {
            core::hint::spin_loop();
        }
    }
    // SAFETY: the window holds this program's core, checked above.
    unsafe { __psx_core_attach(a0, a1, a2, CORE_HASH) };
}

const CORE_HASH_WORDS: u32 = (LEN / 4) as u32;

// The jump table's slots as absolute symbols, from psx-scene-abi: the `extern "C"` declarations
// above resolve to them, so every call is a direct `jal` and the addresses exist in one place.
#[cfg(target_arch = "mips")]
core::arch::global_asm!(
    ".globl __psx_core_attach", ".set __psx_core_attach, {attach}",
    ".globl psx_core_switch", ".set psx_core_switch, {switch}",
    ".globl psx_core_read", ".set psx_core_read, {read}",
    ".globl psx_core_pause", ".set psx_core_pause, {pause}",
    ".globl psx_core_client_attach", ".set psx_core_client_attach, {client_attach}",
    ".globl psx_core_client_detach", ".set psx_core_client_detach, {client_detach}",
    ".globl psx_core_fatal", ".set psx_core_fatal, {fatal}",
    ".globl psx_core_release", ".set psx_core_release, {release}",
    ".globl psx_core_stream_open", ".set psx_core_stream_open, {stream_open}",
    ".globl psx_core_stream_sector", ".set psx_core_stream_sector, {stream_sector}",
    ".globl psx_core_cd", ".set psx_core_cd, {cd}",
    ".globl psx_core_set_idle_hook", ".set psx_core_set_idle_hook, {set_idle_hook}",
    ".globl psx_core_load_image", ".set psx_core_load_image, {load_image}",
    attach = const abi::slot::ATTACH,
    switch = const abi::slot::SWITCH,
    read = const abi::slot::READ,
    pause = const abi::slot::PAUSE,
    client_attach = const abi::slot::CLIENT_ATTACH,
    client_detach = const abi::slot::CLIENT_DETACH,
    fatal = const abi::slot::FATAL,
    release = const abi::slot::RELEASE,
    stream_open = const abi::slot::STREAM_OPEN,
    stream_sector = const abi::slot::STREAM_SECTOR,
    cd = const abi::slot::CD,
    set_idle_hook = const abi::slot::SET_IDLE_HOOK,
    load_image = const abi::slot::LOAD_IMAGE,
);

#[cfg(target_arch = "mips")]
core::arch::global_asm!(
    ".section .text_entry.__core_boot,\"ax\",@progbits",
    ".globl __core_boot",
    ".type __core_boot,@function",
    ".set noreorder",
    "__core_boot:",
    "move $s0, $a0",
    "move $s1, $a1",
    "move $s2, $a2",
    // $sp is written once, by the delay slot: built in $t0 first, so a stack profiler never sees
    // the half-built value (0x801F0000) as a stack 57 KB deep.
    "lui  $t0, {sp_hi}",
    "ori  $t0, $t0, {sp_lo}",
    "jal  __core_boot_rs",
    "move $sp, $t0",
    "move $a0, $s0",
    "move $a1, $s1",
    "j    __core_next",
    "move $a2, $s2",
    ".set reorder",
    ".size __core_boot, . - __core_boot",
    sp_hi = const abi::STACK_INIT >> 16,
    sp_lo = const abi::STACK_INIT & 0xFFFF,
);

/// Switch to `scene`. Returns only when the core refused before anything changed (a
/// [`abi::code`]); on success the scene runs. `table` is the program's RAM copy of its scene
/// table, read from the disc by the first [`switch`] or [`load_image`] that needs it: zeroed
/// memory is fine, and a program that never switches never reads it, so its boot costs no seek.
pub fn switch(scene: u32, args: &[u32; 4], table: &mut [u32]) -> u32 {
    let r = table_ready(table);
    if r != abi::code::OK {
        return r;
    }
    // SAFETY: the core is in the window (checked at boot); the call follows the ABI.
    unsafe { psx_core_switch(scene, args, table.as_ptr()) }
}

/// Load overlay `image` into its range unless it is in RAM, and return: the caller then calls
/// into it. Refused (a code) when its program is not the one running, or when its range would
/// overwrite the calling code. `table` as for [`switch`].
pub fn load_image(image: u32, table: &mut [u32]) -> u32 {
    let r = table_ready(table);
    if r != abi::code::OK {
        return r;
    }
    // SAFETY: the core is in the window (checked at boot); the call follows the ABI.
    unsafe { psx_core_load_image(image, table.as_ptr()) }
}

/// The tail of overlay `image` as the last [`load_image`] left it: the sectors that follow the
/// overlay on the disc (a manifest `tail=n`, `WORLD.PAK`'s first n sectors), read in the same read
/// right after the overlay's sector-padded bytes and checked with them. A program takes the pack
/// header from here instead of reading it after the core's stop, which would cost the drive a
/// restart for sectors it read past anyway. `own_bytes` is the overlay file's size
/// (psoxide-overlay.ld's `__overlay_N_bytes`). `None` when the disc gave the overlay no tail.
///
/// The words stay valid until the program writes over the overlay's range (they are part of it).
#[must_use]
pub fn image_tail(image: u32, own_bytes: u32, table: &[u32]) -> Option<&'static [u32]> {
    let (addr, bytes) = abi::table::tail(table, image, own_bytes)?;
    // SAFETY: the row's load range, inside the owner's reserve (mkisopsx checks it) and filled by
    // the core's load; word-aligned (an overlay loads at a word-aligned address in whole sectors).
    Some(unsafe { core::slice::from_raw_parts(addr as *const u32, (bytes / 4) as usize) })
}

/// `table` holds the disc's scene table: read now unless it already does (its first word is the
/// magic only once [`read_table`] has filled it).
fn table_ready(table: &mut [u32]) -> u32 {
    if table.first() == Some(&abi::table::MAGIC[0]) {
        return abi::code::OK;
    }
    match read_table(table) {
        Ok(_) => abi::code::OK,
        Err(r) => r,
    }
}

/// Read this disc's SCENES.TBL into `table`, the program's own RAM copy that [`switch`] and
/// [`load_image`] take: the header and every row, `16 + 8 * (scenes + images)` words. They read it
/// on their first use; a program calls this itself only to pay for the read earlier. A 2 KB
/// sector passes through the stack while it is read, so it is never inlined into its caller.
/// Returns the words kept, or the code of a failed read, a table of another version (0x21) or a
/// `table` too small for it (0x24).
///
/// # Errors
///
/// The core's code: a failed read, a table of another version (0x21), a `table` too small (0x24).
#[inline(never)]
pub fn read_table(table: &mut [u32]) -> Result<usize, u32> {
    let mut sector = [0u32; 512];
    // SAFETY: one sector's worth of words.
    let r = unsafe { read(abi::table::LBA, 1, sector.as_mut_ptr(), None) };
    if r != abi::code::OK {
        return Err(r);
    }
    if sector[0] != abi::table::MAGIC[0]
        || sector[1] != abi::table::MAGIC[1]
        || sector[2] & 0xffff != abi::table::VERSION
    {
        return Err(abi::code::TABLE_MAGIC);
    }
    let rows = (sector[2] >> 16) + (sector[3] & 0xffff);
    let words = (16 + 8 * rows.min(abi::table::MAX_ROWS)) as usize;
    if table.len() < words {
        return Err(abi::code::BOUNDS);
    }
    table[..words].copy_from_slice(&sector[..words]);
    Ok(words)
}

/// Blocking read of `sectors` from member-relative `lba` into `dst`. It ends with a Pause the drive
/// has acknowledged; the core proves the stop before its next command (the next read, stream,
/// switch, load, Pause or `cd` command), so the wait overlaps the program's own work.
///
/// # Safety
/// `dst` must hold `sectors * 2048` writable, word-aligned bytes.
pub unsafe fn read(lba: u32, sectors: u32, dst: *mut u32, hook: Option<extern "C" fn(u32)>) -> u32 {
    // SAFETY: as the caller vouches.
    unsafe { psx_core_read(lba, sectors, dst, hook) }
}

/// Pause the drive: whatever it did before is proven stopped first, this Pause is acknowledged and
/// its own proof is owed to the core's next command, as for [`read`]. A program that drives the
/// controller itself afterwards (`psx-io`'s `core-cd` register ops) sends its first command through
/// [`cd`] op 0, which proves the stop, not as a no-wait op 1.
#[allow(
    clippy::must_use_candidate,
    reason = "games on the core already call it for its effect; must_use would warn in each of them"
)]
pub fn pause() -> u32 {
    // SAFETY: ABI call.
    unsafe { psx_core_pause() }
}

/// A stream client takes the drive.
#[allow(
    clippy::must_use_candidate,
    reason = "games on the core already call it for its effect; must_use would warn in each of them"
)]
pub fn client_attach() -> u32 {
    // SAFETY: ABI call.
    unsafe { psx_core_client_attach() }
}

/// The client gives it back.
pub fn client_detach() {
    // SAFETY: ABI call.
    unsafe { psx_core_client_detach() }
}

/// The core's fatal screen.
pub fn fatal(stage: u32) -> ! {
    // SAFETY: ABI call.
    unsafe { psx_core_fatal(stage) }
}

/// The program drove the drive with its own raw commands (psx-io's `core-cd` register ops, a
/// player's no-wait Pause): the core no longer knows what the drive does, and proves it stopped
/// before its next command. psx-io's `core-cd` calls it after every command it sends itself.
pub fn release() {
    // SAFETY: ABI call.
    unsafe { psx_core_release() }
}

/// Load the images the program's entry scene needs (its `needs=` line), each one whose loaded bit
/// is clear, with the core's load (`load_image`), and return. The entry scene is the table's boot
/// scene after a BIOS boot or a switch from another table (a launcher's member: the block's
/// current scene is `NO_SCENE`), else the scene the switch entered. Call it once at
/// the start, before the first call into one of those images; `table` as for [`switch`]. Returns
/// 0, or the code of a refusal (nothing loaded) or of a failed load (a needed image's range may
/// have been written: the program stops on the fatal screen).
///
/// In-program scenes need no call: the core loads their needed images when the switch enters
/// them. A program whose start scene needs images and never links this function is refused by the
/// table writer (`psx_scene_abi::REQUIRE_MARKER`). [`require_or_fatal`] stops on the fatal screen
/// instead of returning a code.
#[must_use = "a needed image that failed to load is not in RAM: stop (require_or_fatal) or handle the code"]
pub fn require(table: &mut [u32]) -> u32 {
    // The marker the table writer looks for: read, so it links exactly when this function does.
    // SAFETY: a volatile read of the first byte of a static array.
    let _ = unsafe { core::ptr::read_volatile(REQUIRE_MARKER.as_ptr()) };
    let r = table_ready(table);
    if r != abi::code::OK {
        return r;
    }
    let current = block_word(block::OFF_SCENES) & 0xffff;
    let core_entry = block_word(block::OFF_FLAGS) & block::FLAG_CORE_ENTRY != 0;
    let scene = if core_entry && current != block::NO_SCENE {
        current
    } else {
        abi::table::boot_scene(table)
    };
    let Some(needs) = abi::table::scene_needs(table, scene) else {
        return abi::code::NO_ROW;
    };
    let mut image = 0;
    while image < abi::table::MAX_IMAGES {
        if needs & (1 << image) != 0 {
            let r = load_image(image, table);
            if r != abi::code::OK {
                return r;
            }
        }
        image += 1;
    }
    abi::code::OK
}

/// [`require`], and the core's fatal screen with its code when a needed image did not load: what a
/// program that cannot run without its start scene's images calls.
pub fn require_or_fatal(table: &mut [u32]) {
    let r = require(table);
    if r != abi::code::OK {
        fatal(r);
    }
}

/// `psx_scene_abi::REQUIRE_MARKER`, in `.rodata` while [`require`] is linked.
static REQUIRE_MARKER: [u8; 16] = psx_scene_abi::REQUIRE_MARKER;

/// Open a stream at member-relative `lba`.
#[allow(
    clippy::must_use_candidate,
    reason = "games on the core already call it for its effect; must_use would warn in each of them"
)]
pub fn stream_open(lba: u32, flags: u32) -> u32 {
    // SAFETY: ABI call.
    unsafe { psx_core_stream_open(lba, flags) }
}

/// The next sector of the open stream.
///
/// # Safety
/// `dst` must hold 2048 writable, word-aligned bytes.
pub unsafe fn stream_sector(dst: *mut u32) -> u32 {
    // SAFETY: as the caller vouches.
    unsafe { psx_core_stream_sector(dst) }
}

/// Reads that failed in a row since the last one that worked, for the program's own message.
static mut FAILURES: u32 = 0;

/// How many reads of [`SteadyStream`], [`read_steady`] and [`load_image_steady`] have failed in a row: 0 while the
/// disc reads. An idle hook looks here to say so on the screen; each count is a second or more.
#[must_use]
pub fn disc_failures() -> u32 {
    // SAFETY: one word, written by the reads below in the same thread as the hook that asks.
    unsafe { core::ptr::read_volatile(core::ptr::addr_of!(FAILURES)) }
}

fn set_failures(n: u32) {
    // SAFETY: as in `disc_failures`.
    unsafe { core::ptr::write_volatile(core::ptr::addr_of_mut!(FAILURES), n) };
}

/// One more failure: ask the drive for its status (which clears the mark a closed lid leaves) and
/// send its head to the start of the disc, so the next try comes from another place. A request that
/// makes no sense would fail for good, so it is the fatal screen with its code.
#[cold]
#[inline(never)]
fn failed_again(code: u32) {
    if !is_disc(code) {
        fatal(code);
    }
    set_failures(disc_failures().saturating_add(1));
    let _ = pause();
    lend_drive(|| {
        // SAFETY: a null destination discards the sector.
        let _ = unsafe { read(abi::READ_ABSOLUTE, 1, core::ptr::null_mut(), None) };
    });
}

/// Run blocking reads while the program may hold the drive as a stream client: the core refuses
/// them then, so the drive is given back for `work` and taken again.
fn lend_drive(work: impl FnOnce()) {
    let held = client_attach() != abi::code::OK;
    client_detach();
    work();
    if held {
        let _ = client_attach();
    }
}

/// Ask until the answer is OK.
#[inline]
fn until_ok(mut ask: impl FnMut() -> u32) {
    loop {
        match ask() {
            abi::code::OK => return set_failures(0),
            code => failed_again(code),
        }
    }
}

/// Whether `code` is a drive or disc that did not answer, not a request that makes no sense.
const fn is_disc(code: u32) -> bool {
    matches!(
        code,
        abi::code::READ | abi::code::PAUSE | abi::code::NO_ANSWER | abi::code::PAYLOAD_FNV
    )
}

/// [`load_image`] for a program that cannot go on without the image: a disc that does not read is
/// tried until it does ([`disc_failures`] counts), and a refusal is the fatal screen with its code.
pub fn load_image_steady(image: u32, table: &mut [u32]) {
    until_ok(|| load_image(image, table));
}

/// [`read`] for a program that cannot go on without the data: a disc that does not read is tried
/// until it does ([`disc_failures`] counts, and the idle hook runs meanwhile). A refusal is the
/// fatal screen with its code.
///
/// # Safety
/// As for [`read`].
pub unsafe fn read_steady(lba: u32, sectors: u32, dst: *mut u32, hook: Option<extern "C" fn(u32)>) {
    // SAFETY: as the caller vouches.
    until_ok(|| unsafe { read(lba, sectors, dst, hook) });
}

/// A stream that outlasts a bad sector, a slow drive and an open lid. A sector that fails is read
/// by itself with the core's blocking read (three tries, the second at single speed), the head
/// goes to the start of the disc and back between rounds, and the stream goes on behind it. It
/// never gives up: the idle hook runs meanwhile and [`disc_failures`] says how long it has lasted.
/// The program attaches as the drive's client first ([`client_attach`]), as for any stream.
///
/// ```ignore
/// let mut stream = SteadyStream::open(lba);
/// for sector in out.chunks_exact_mut(512) {
///     unsafe { stream.sector(sector.as_mut_ptr()) };
/// }
/// pause();
/// ```
pub struct SteadyStream {
    lba: u32,
}

impl SteadyStream {
    /// Start reading at member-relative `lba`, seek first.
    #[must_use]
    pub fn open(lba: u32) -> Self {
        until_ok(|| stream_open(lba, 0));
        SteadyStream { lba }
    }

    /// The next sector.
    ///
    /// # Safety
    /// `dst` must hold 2048 writable, word-aligned bytes.
    pub unsafe fn sector(&mut self, dst: *mut u32) {
        // SAFETY: as the caller vouches.
        if unsafe { stream_sector(dst) } != abi::code::OK {
            // SAFETY: as the caller vouches.
            unsafe { self.again(dst) };
        }
        self.lba += 1;
    }

    /// Read the sector the stream broke at, and stream on from the one behind it.
    #[cold]
    #[inline(never)]
    unsafe fn again(&mut self, dst: *mut u32) {
        // SAFETY: as the caller vouches.
        lend_drive(|| unsafe { read_steady(self.lba, 1, dst, None) });
        let _ = Self::open(self.lba + 1);
    }
}

/// The register-level CD slot ([`abi::cd_op`]).
///
/// # Safety
/// `a` and `c` must be what `op` reads and writes (see the core image's `__psx_core_cd_impl`).
pub unsafe fn cd(op: u32, a: u32, b: u32, c: *mut u8) -> u32 {
    // SAFETY: as the caller vouches.
    unsafe { psx_core_cd(op, a as usize, b, c) }
}

/// Install (or with `None` remove) the hook every core wait calls.
pub fn set_idle_hook(hook: Option<extern "C" fn()>) {
    // SAFETY: ABI call.
    unsafe { psx_core_set_idle_hook(hook) }
}

/// One word of the handoff block, by byte offset.
#[must_use]
pub fn block_word(offset: u32) -> u32 {
    r32(block::ADDR + offset)
}

/// Word FNV of the window's image bytes now.
#[must_use]
pub fn window_hash() -> u32 {
    // SAFETY: the window is fixed RAM.
    unsafe { fnv::of_ram(abi::WINDOW as *const u32, CORE_HASH_WORDS) }
}
