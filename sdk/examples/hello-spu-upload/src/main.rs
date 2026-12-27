//! `hello-spu-upload` -- do samples sent with `Spu::begin_upload` land whole
//! while the program does something else?
//!
//! For each length the same bytes go into zeroed sound RAM and are read back
//! and compared, five ways:
//!
//! * `wait`: `Spu::upload_adpcm`, which waits. The reference.
//! * `poll`: `begin_upload`, then `is_done` over and over, then `finish`.
//! * `frame`: `begin_upload`, one look a frame (two VBlanks), `finish`. No
//!   wait is left in it by then.
//! * `now`: `begin_upload` and `finish` at once.
//! * `work`: `begin_upload`, then main RAM is copied, an ordering table is
//!   cleared by its own DMA channel and the CD input is switched on until
//!   `is_done`. The copy must be right and the CD input still on afterwards.
//!
//! Then WipEout's whole bank (470,544 bytes, the size hardware test 3.2's old
//! path cut at 347 KB on a console) goes the same way with `upload_adpcm` and
//! with `begin_upload` looked at once a frame, each read back in pieces and
//! compared word for word (`SPU UPLOAD BANK ...`).
//!
//! The words around the destination must stay zero. The verdict goes to the
//! TTY (`SPU UPLOAD PASS ...` or `SPU UPLOAD FAIL ...`), after one line for
//! every length with the scanlines the program spent inside the calls: `wait`
//! for the reference, `begin` and `finish` for `frame`. All numbers are hexadecimal.
//!
//! The emulator moves a word to the SPU in about half the time a console takes
//! and its transfers cost the program nothing, so the lines are its own and the
//! drain at the end of a transfer is a console's to prove.

#![no_std]
#![no_main]

extern crate psx_rt;

use psx_hw::memory::timing::SPU as SPU_TIMING;
use psx_hw::spu::{SPUCNT, SPUSTAT, TRANSFER_ADDR, TRANSFER_CTRL};
use psx_io::dma::{self, Channel};
use psx_io::timers::{self, Timer};
use psx_rt::{interrupts, tty};
use psx_spu::{Spu, SpuAddr, Upload};

/// Bytes sent: one block, a few, what a game streams a frame, and long ones
/// that are no power of two.
const LENGTHS: [usize; 7] = [16, 48, 2048, 4096, 16 * 1024, 40_016, 65_520];
const LONGEST: usize = 65_520;
/// WipEout's sound bank, the length hardware test 3.2 sent (rows 0x9B1 to 0x9B5).
const BANK: usize = 470_544;
const DEST: u32 = 0x2000;
/// Zeroed and checked on both sides of the destination.
const MARGIN: usize = 64;
/// The SPU's bus timing with the DMA override on. SPU to RAM transfers read back
/// faithfully only with it (hardware tests, PX7 values 036-038).
const DMA_OVERRIDE: u32 = 0x0200_0000;
const HBLANK_CLOCK: u16 = 0x100;

const WORDS: usize = (LONGEST + 2 * MARGIN) / 4;
static mut SOURCE: [u32; BANK / 4] = [0; BANK / 4];
static mut BACK: [u32; WORDS] = [0; WORDS];
static ZEROS: [u32; WORDS] = [0; WORDS];
static mut COPY: [u32; 2048] = [0; 2048];
static mut TABLE: [u32; 1024] = [0; 1024];

fn bytes(words: &[u32]) -> &[u8] {
    // SAFETY: a word is four bytes.
    unsafe { words.align_to::<u8>().1 }
}

/// DMA `out.len()` words, a multiple of four, out of sound RAM at `addr`.
fn read_back(addr: u32, out: &mut [u32]) {
    // SAFETY: the registers of the SPU and its channel, which is idle: every upload was
    // finished. The transfer writes exactly `out` and is waited out.
    unsafe {
        let delay = psx_io::read_u32(SPU_TIMING);
        psx_io::write_u32(SPU_TIMING, delay | DMA_OVERRIDE);
        let stop = psx_io::read_u16(SPUCNT) & !0x30;
        let mode = |value: u16| {
            psx_io::write_u16(SPUCNT, value);
            for _ in 0..0xffff {
                if psx_io::read_u16(SPUSTAT) & 0x3f == value & 0x3f {
                    break;
                }
            }
        };
        mode(stop);
        psx_io::write_u16(TRANSFER_CTRL, 4);
        psx_io::write_u16(TRANSFER_ADDR, (addr / 8) as u16);
        mode(stop | 0x30);
        dma::enable_channel(Channel::Spu);
        dma::start(
            Channel::Spu,
            dma::Transfer {
                address: out.as_mut_ptr() as u32,
                size: dma::size_blocks(4, (out.len() / 4) as u16),
                control: psx_hw::dma::CHCR_SYNC_BLOCK | psx_hw::dma::CHCR_START,
            },
        );
        let _ = dma::wait_or_abort(Channel::Spu, dma::spu_wait_spins(out.len() as u32));
        mode(stop);
        psx_io::write_u32(SPU_TIMING, delay);
    }
}

/// Whether sound RAM holds `sent` at `DEST` and nothing beside it.
fn landed(sent: &[u32]) -> bool {
    // SAFETY: only this function uses it, and never twice at once.
    let back = unsafe { &mut (&mut *(&raw mut BACK))[..sent.len() + MARGIN / 2] };
    back.fill(0xdead_beef);
    read_back(DEST - MARGIN as u32, back);
    let (before, rest) = back.split_at(MARGIN / 4);
    let (samples, after) = rest.split_at(sent.len());
    samples == sent && before.iter().chain(after).all(|&w| w == 0)
}

/// [`landed`] for a transfer longer than the readback buffer: read back and
/// compared a piece at a time, margins included.
fn landed_long(sent: &[u32]) -> bool {
    // SAFETY: only this function and `landed` use it, never at once.
    let back = unsafe { &mut *(&raw mut BACK) };
    let margin = MARGIN / 4;
    back[..margin].fill(0xdead_beef);
    read_back(DEST - MARGIN as u32, &mut back[..margin]);
    let mut right = back[..margin].iter().all(|&w| w == 0);
    let piece = 4096;
    for (n, part) in sent.chunks(piece).enumerate() {
        // Whole blocks of four words, the readback's unit; BANK is one.
        let out = &mut back[..part.len()];
        out.fill(0xdead_beef);
        read_back(DEST + (n * piece * 4) as u32, out);
        right &= out == part;
    }
    let end = DEST + (sent.len() * 4) as u32;
    back[..margin].fill(0xdead_beef);
    read_back(end, &mut back[..margin]);
    right && back[..margin].iter().all(|&w| w == 0)
}

fn line() -> u16 {
    timers::counter(Timer::Timer1)
}

/// Copy main RAM and clear a table by DMA until the upload is done. Whether both came out right.
fn work(
    upload: &Upload,
    source: &[u32],
    table_dma: &mut psx_io::periph::OrderingTableClearDma,
) -> bool {
    // SAFETY: only this function uses them.
    let (copy, table) = unsafe { (&mut *(&raw mut COPY), &mut *(&raw mut TABLE)) };
    let mut right = true;
    let mut round = 0;
    while !upload.is_done() {
        let from = round * 7 % (source.len() - copy.len());
        let part = &source[from..from + copy.len()];
        copy.copy_from_slice(part);
        right &= copy[..] == *part;
        table.fill(0);
        right &= table_dma.clear_table(table);
        right &= table[0] & 0xff_ffff == 0xff_ffff;
        right &= table[1] & 0xff_ffff == table.as_ptr() as u32 & 0xff_ffff;
        round += 1;
    }
    right
}

fn number(name: &str, value: u32) {
    tty::print(" ");
    tty::print(name);
    tty::print("=");
    tty::print_hex_u32(value);
}

#[no_mangle]
fn main() {
    interrupts::install_vblank_counter();
    timers::set_mode(Timer::Timer1, HBLANK_CLOCK);
    let Some(mut peripherals) = psx_rt::Peripherals::take() else {
        return;
    };
    let mut spu = Spu::new(peripherals.spu_dma);
    // SAFETY: filled before anything reads it, and only read from here on.
    let source: &'static [u32] = unsafe {
        let words = &mut *(&raw mut SOURCE);
        let mut seed = 0x1234_5678u32;
        for word in words.iter_mut() {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *word = seed ^ seed >> 16;
        }
        words
    };
    let dest = SpuAddr::new(DEST);
    let mut failures = 0;
    let mut check = |right: bool, way: &str, length: usize| {
        if !right {
            failures += 1;
            tty::print("SPU UPLOAD wrong: ");
            tty::print(way);
            number("bytes", length as u32);
            tty::println("");
        }
    };
    for length in LENGTHS {
        let sent = &source[..length / 4];
        let clear = |spu: &mut Spu| {
            let zeros = &ZEROS[..(length + 2 * MARGIN) / 4];
            spu.upload_adpcm(SpuAddr::new(DEST - MARGIN as u32), bytes(zeros))
                .is_ok()
        };
        // SAFETY: `source` is static and nothing writes to it any more.
        let begin = |spu: Spu| unsafe { spu.begin_upload(dest, bytes(sent)) };

        check(clear(&mut spu), "clear", length);
        let from = line();
        let sound = spu.upload_adpcm(dest, bytes(sent)).is_ok();
        let waited = line().wrapping_sub(from);
        check(sound && landed(sent), "wait", length);

        check(clear(&mut spu) && !landed(sent), "clear", length);
        let upload = begin(spu);
        while !upload.is_done() {}
        let (back, result) = upload.finish();
        spu = back;
        check(result.is_ok() && landed(sent), "poll", length);

        check(clear(&mut spu), "clear", length);
        let from = line();
        let upload = begin(spu);
        let begun = line().wrapping_sub(from);
        let mut frames = 0;
        loop {
            interrupts::wait_vblank();
            interrupts::wait_vblank();
            frames += 1;
            if upload.is_done() || frames == 60 {
                break;
            }
        }
        let from = line();
        let (back, result) = upload.finish();
        let finished = line().wrapping_sub(from);
        spu = back;
        check(result.is_ok() && landed(sent), "frame", length);

        check(clear(&mut spu), "clear", length);
        let (back, result) = begin(spu).finish();
        spu = back;
        check(result.is_ok() && landed(sent), "now", length);

        check(clear(&mut spu), "clear", length);
        let upload = begin(spu);
        psx_spu::enable_cd_audio(true);
        let right = work(&upload, source, &mut peripherals.ordering_table_clear_dma);
        let (back, result) = upload.finish();
        spu = back;
        // SAFETY: a register read.
        let still_on = unsafe { psx_io::read_u16(SPUCNT) } & 1 == 1;
        psx_spu::enable_cd_audio(false);
        check(
            right && still_on && result.is_ok() && landed(sent),
            "work",
            length,
        );

        tty::print("SPU UPLOAD");
        number("bytes", length as u32);
        number("wait", waited.into());
        number("begin", begun.into());
        number("finish", finished.into());
        number("frames", frames);
        tty::println("");
    }
    // The whole bank, waited for and in the background, each into zeroed sound RAM.
    let sent = &source[..BANK / 4];
    let zero = |spu: &mut Spu| {
        let mut right = true;
        let mut at = DEST - MARGIN as u32;
        let end = DEST + (BANK + MARGIN) as u32;
        while at < end {
            let len = ((end - at) as usize).min(ZEROS.len() * 4);
            right &= spu
                .upload_adpcm(SpuAddr::new(at), bytes(&ZEROS[..len / 4]))
                .is_ok();
            at += len as u32;
        }
        right
    };
    check(zero(&mut spu), "clear", BANK);
    let from = line();
    let sound = spu.upload_adpcm(dest, bytes(sent)).is_ok();
    let waited = line().wrapping_sub(from);
    check(sound && landed_long(sent), "bank wait", BANK);
    check(zero(&mut spu) && !landed_long(sent), "clear", BANK);
    let from = line();
    // SAFETY: `source` is static and nothing writes to it any more.
    let upload = unsafe { spu.begin_upload(dest, bytes(sent)) };
    let begun = line().wrapping_sub(from);
    let mut frames = 0;
    loop {
        interrupts::wait_vblank();
        interrupts::wait_vblank();
        frames += 1;
        if upload.is_done() || frames == 600 {
            break;
        }
    }
    let from = line();
    let (back, result) = upload.finish();
    let finished = line().wrapping_sub(from);
    spu = back;
    check(result.is_ok() && landed_long(sent), "bank frame", BANK);
    tty::print("SPU UPLOAD BANK");
    number("bytes", BANK as u32);
    number("wait", waited.into());
    number("begin", begun.into());
    number("finish", finished.into());
    number("frames", frames);
    tty::println("");
    let _ = &mut spu;

    check(psx_spu::first_upload_fault().is_none(), "timeout", 0);
    tty::print(if failures == 0 {
        "SPU UPLOAD PASS"
    } else {
        "SPU UPLOAD FAIL"
    });
    number("failures", failures);
    tty::println("");
    loop {
        interrupts::wait_vblank();
    }
}
