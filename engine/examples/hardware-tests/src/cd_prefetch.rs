// SPDX-License-Identifier: GPL-2.0-or-later
//! CD PREFETCH (v2.25, records `0xAC0`-`0xACF`): `psx_cdstream::prefetch`, the background chunk
//! read a game starts before the player reaches the next room and polls from its frame loop.
//! The read runs on the CD interrupt (seek-first, each sector popped as it arrives); the
//! foreground only polls, with a busy stretch of its own between polls. Here it runs without
//! the scene core (the suite owns the drive, `SectorReader::stop_proved` hands it over); on the
//! core the same module takes the drive as the core's stream client instead.
//!
//! Every case reads from `CDTEST.BIN` into a heap buffer filled with a marker first, and checks
//! every word of every sector against the region's pattern afterwards.
//!
//! * `0xAC0 + 2 * k`, `k` 0 to 3: [`SECTORS`] sectors at file sector 8 with a busy loop of 0,
//!   5, 20 and 50 ms (interrupts on) between polls: sectors right, HBlanks from `begin` to the
//!   end divided by 16, end (0 done, `0x1nn` failed with code byte `nn` = the code's top byte,
//!   `0xE00` refused, `0xF00` the case's own 60 s bound).
//! * `0xAC1 + 2 * k`: HBlanks `begin` took, polls made, the longest poll in HBlanks.
//! * `0xAC8`-`0xAC9`: the same with 20 ms busy stretches run with CPU interrupts off: what a
//!   game's long critical section costs (the drive overwrites what nobody popped; the answer
//!   is the console's buffer depth). Same fields.
//! * `0xACA`: cancel mid-read (after 8 sectors of 64): `cancel()` returned true (bit 0), the
//!   status after it was `Failed(0)` (bit 1) or `Done` (bit 2), a second `begin` during the
//!   read was refused as busy (bit 3); HBlanks `cancel` took; sectors landed before the cancel.
//! * `0xACB`: of those, how many are right; the blocking read after the cancel: sectors right
//!   of 4 at file sector 200; its HBlanks.
//! * `0xACC`-`0xACD`: the same, cancelled at once after `begin` (during the seek).
//! * `0xACE`: a prefetch of 4 sectors past the disc's end: end (as `0xAC0`), HBlanks to the end
//!   divided by 16, transfers started (3: every transfer fails and the module gives up).
//! * `0xACF`: the blocking read after it: sectors right of 4, its HBlanks, 0.
//!
//! Every case also prints its fields on the host TTY (`hardware-tests: prefetch ID ...`, the
//! twin build only), where the record line shows two of three.
//!
//! Emulator figures are in docs/hardware-test-versions.md. Decoder labels:
//! `cd_prefetch_busy_Nms`, `cd_prefetch_busy_Nms_cost`, `cd_prefetch_masked` (and `_cost`),
//! `cd_prefetch_cancel_read`, `cd_prefetch_cancel_seek` (each with `_after`),
//! `cd_prefetch_error`, `cd_prefetch_error_after`.

use crate::console_tests::record;
use crate::ui::{self, Line};
use crate::xa_loop::Clock;
use crate::{push_timing_record, TimingRecord, TIMING_RECORD_COUNT};
use core::ptr::addr_of_mut;
use psx_cdstream::prefetch::{self, Status};
use psx_font::FontAtlas;
use psx_io::cd::reader::{SectorReader, SECTOR_WORDS};
use psx_io::irq;

type Records = [TimingRecord; TIMING_RECORD_COUNT];

const BUSY_RECORD: u16 = 0xAC0;
const MASKED_RECORD: u16 = 0xAC8;
const CANCEL_READ_RECORD: u16 = 0xACA;
const CANCEL_SEEK_RECORD: u16 = 0xACC;
const ERROR_RECORD: u16 = 0xACE;
/// Sectors of the busy cases: a 64 KB room set.
const SECTORS: u32 = 32;
/// Sectors of the cancel cases.
const CANCEL_SECTORS: u32 = 64;
/// Where the reads start in `CDTEST.BIN`.
const FILE_SECTOR: u32 = 8;
/// Where the blocking read after a cancel reads.
const AFTER_SECTOR: u32 = 200;
/// Busy stretches between polls, milliseconds.
const BUSY_MS: [u32; 4] = [0, 5, 20, 50];
/// A sector no disc of the suite reaches (about 66 minutes in).
const PAST_END: u32 = 300_000;
const HZ: u32 = 15_734;
/// The case's own bound, HBlanks.
const CASE_BOUND: u32 = 60 * HZ;
/// Fills the buffer before a case, so stale data never passes.
const MARKER: u32 = 0xDEAD_BEEF;

static mut SECTOR: [u32; SECTOR_WORDS] = [0; SECTOR_WORDS];

/// The case's fields on the host TTY (a no-op on a console build).
fn detail(id: u16, fields: &[u32]) {
    psx_rt::tty::print("hardware-tests: prefetch ");
    psx_rt::tty::print_hex_u32(u32::from(id));
    for &f in fields {
        psx_rt::tty::print(" ");
        psx_rt::tty::print_hex_u32(f);
    }
    psx_rt::tty::println("");
}

fn end_code(status: Status) -> u32 {
    match status {
        Status::Done => 0,
        Status::Failed(code) => 0x100 | code >> 24,
        _ => 0xF00,
    }
}

fn fill(buffer: *mut u32, sectors: u32) {
    for w in 0..sectors * SECTOR_WORDS as u32 {
        // SAFETY: inside the caller's buffer; no read is running.
        unsafe { buffer.add(w as usize).write_volatile(MARKER) };
    }
}

/// Sectors of `buffer` (holding file sectors `first..first + sectors`) that carry the pattern.
fn right(buffer: *const u32, first: u32, sectors: u32) -> u32 {
    (0..sectors)
        .filter(|&s| {
            // SAFETY: inside the caller's buffer; the read has ended.
            let at = unsafe { buffer.add((s * SECTOR_WORDS as u32) as usize) };
            crate::cdstream_cases::verify(at, first + s, 1, 1)
        })
        .count() as u32
}

/// Spin `lines` HBlanks, with CPU interrupts off when `masked`.
#[inline(never)]
fn busy(clock: &mut Clock, lines: u32, masked: bool) {
    let spin = |clock: &mut Clock| {
        let start = clock.ticks();
        while clock.ticks().wrapping_sub(start) < lines {}
    };
    if masked {
        irq::without_interrupts(|| spin(clock));
    } else {
        spin(clock);
    }
}

/// One prefetch of `sectors` at file sector `first`, polled with `lines` of busy work between
/// polls: (end, HBlanks to the end, HBlanks of `begin`, polls, longest poll).
#[inline(never)]
fn polled(buffer: *mut u32, lba: u32, sectors: u32, lines: u32, masked: bool) -> [u32; 5] {
    let mut clock = Clock::start();
    // SAFETY: the buffer holds `sectors` sectors that nothing touches until the poll below sees
    // the end.
    let begun = unsafe { prefetch::begin(lba, sectors, buffer) };
    let begin_lines = clock.ticks();
    if begun.is_err() {
        return [0xE00, 0, begin_lines, 0, 0];
    }
    let (mut polls, mut longest) = (0u32, 0u32);
    let end = loop {
        let before = clock.ticks();
        let status = prefetch::poll();
        let after = clock.ticks();
        longest = longest.max(after - before);
        polls += 1;
        match status {
            Status::Pending { .. } => {}
            other => break end_code(other),
        }
        if after > CASE_BOUND {
            let _ = prefetch::cancel();
            break 0xF00;
        }
        busy(&mut clock, lines, masked);
        crate::bounds::heartbeat();
    };
    [end, clock.ticks(), begin_lines, polls, longest]
}

/// A prefetch of [`CANCEL_SECTORS`] cancelled after `after` sectors landed (0: at once, during
/// the seek), then a blocking read of 4 sectors: the two records' six fields.
#[inline(never)]
fn cancelled(reader: &mut SectorReader, buffer: *mut u32, after: u32) -> [u32; 6] {
    fill(buffer, CANCEL_SECTORS);
    let _ = reader.stop_proved();
    let lba = crate::CDTEST_LBA + FILE_SECTOR;
    // SAFETY: as in `polled`; the cancel below ends the read.
    if unsafe { prefetch::begin(lba, CANCEL_SECTORS, buffer) }.is_err() {
        return [0, 0, 0, 0, 0, 0];
    }
    let mut flags = 0u32;
    // A second prefetch while one runs is refused.
    // SAFETY: refused before it touches the buffer.
    if let Err(prefetch::Refused::Busy) = unsafe { prefetch::begin(lba, 1, buffer) } {
        flags |= 8;
    }
    let mut clock = Clock::start();
    let mut landed = 0;
    while after > 0 && clock.ticks() < CASE_BOUND {
        match prefetch::poll() {
            Status::Pending { received } if received < after => {}
            Status::Pending { received } => {
                landed = received;
                break;
            }
            _ => break,
        }
    }
    let before = clock.ticks();
    if prefetch::cancel() {
        flags |= 1;
    }
    let cancel_lines = clock.ticks() - before;
    match prefetch::poll() {
        Status::Failed(0) => flags |= 2,
        Status::Done => flags |= 4,
        _ => {}
    }
    let good = right(buffer, FILE_SECTOR, landed);
    // The blocking read after it.
    let before = clock.ticks();
    let mut read_right = 0u32;
    if reader.prepare() {
        for s in 0..4 {
            // SAFETY: single thread; the buffer is this module's.
            let sector = unsafe { &mut *addr_of_mut!(SECTOR) };
            sector.fill(MARKER);
            let file_sector = AFTER_SECTOR + s;
            if reader.read_at(crate::CDTEST_LBA + file_sector, sector)
                && crate::cdstream_cases::verify(sector.as_ptr(), file_sector, 1, 1)
            {
                read_right += 1;
            }
        }
    }
    let read_lines = clock.ticks() - before;
    [flags, cancel_lines, landed, good, read_right, read_lines]
}

#[inline(never)]
pub(crate) fn run(font: &FontAtlas, records: &mut Records, next: &mut usize) {
    let mut reader = SectorReader::with_cd(crate::probe_tokens::cd());
    let bytes = CANCEL_SECTORS as usize * 2_048;
    let room = psx_rt::heap::remaining().saturating_sub(32 * 1024);
    let buffer = if room >= bytes {
        psx_rt::heap::alloc_raw(bytes, 4).cast::<u32>()
    } else {
        core::ptr::null_mut()
    };
    if buffer.is_null() {
        for id in BUSY_RECORD..=ERROR_RECORD + 1 {
            push_timing_record(records, next, record(id, 0xFFFF, 0xFFFF, 0xFFFF));
        }
        ui::live_line(font, 0, "PREFETCH: NO HEAP FOR THE BUFFER", (255, 110, 90));
        let _ = reader.release();
        return;
    }
    let lba = crate::CDTEST_LBA + FILE_SECTOR;

    // ---- busy loops between polls, interrupts on, then off
    let mut line = Line::new();
    line.s("PREFETCH BAD OF 32 (BUSY 0/5/20/50 MS, MASKED):");
    let mut good = true;
    for (k, masked) in [(0usize, false), (1, false), (2, false), (3, false), (4, true)] {
        let id = if masked {
            MASKED_RECORD
        } else {
            BUSY_RECORD + 2 * k as u16
        };
        crate::bounds::record_start(id);
        fill(buffer, SECTORS);
        let _ = reader.stop_proved();
        let ms = if masked { 20 } else { BUSY_MS[k] };
        let r = polled(buffer, lba, SECTORS, ms * HZ / 1000, masked);
        let ok = right(buffer, FILE_SECTOR, SECTORS);
        push_timing_record(records, next, record(id, ok, r[1] / 16, r[0]));
        push_timing_record(records, next, record(id + 1, r[2], r[3], r[4]));
        detail(id, &[ok, r[1], r[0], r[2], r[3], r[4], prefetch::transfers()]);
        line.s(" ").u(SECTORS - ok);
        if !masked {
            good &= ok == SECTORS && r[0] == 0;
        }
    }
    ui::live_line(font, 0, line.as_str(), if good { (120, 230, 120) } else { (255, 110, 90) });

    // ---- cancel mid-read and in the seek, each followed by a blocking read
    let mut line = Line::new();
    line.s("PREFETCH CANCEL READ/SEEK:");
    let mut good = true;
    for (id, after) in [(CANCEL_READ_RECORD, 8u32), (CANCEL_SEEK_RECORD, 0)] {
        crate::bounds::record_start(id);
        let r = cancelled(&mut reader, buffer, after);
        push_timing_record(records, next, record(id, r[0], r[1], r[2]));
        push_timing_record(records, next, record(id + 1, r[3], r[4], r[5]));
        detail(id, &r);
        line.s(" FLAGS ").u(r[0]).s(" RIGHT ").u(r[3]).s("/").u(r[2]).s(" THEN ").u(r[4]).s("/4");
        good &= r[0] & 1 != 0 && r[3] == r[2] && r[4] == 4;
    }
    ui::live_line(font, 1, line.as_str(), if good { (120, 230, 120) } else { (255, 110, 90) });

    // ---- past the end of the disc, then a blocking read
    crate::bounds::record_start(ERROR_RECORD);
    let _ = reader.stop_proved();
    let r = polled(buffer, PAST_END, 4, 0, false);
    let transfers = prefetch::transfers();
    push_timing_record(records, next, record(ERROR_RECORD, r[0], r[1] / 16, transfers));
    let mut clock = Clock::start();
    let mut read_right = 0u32;
    if reader.prepare() {
        for s in 0..4 {
            // SAFETY: single thread; the buffer is this module's.
            let sector = unsafe { &mut *addr_of_mut!(SECTOR) };
            sector.fill(MARKER);
            if reader.read_at(crate::CDTEST_LBA + AFTER_SECTOR + s, sector)
                && crate::cdstream_cases::verify(sector.as_ptr(), AFTER_SECTOR + s, 1, 1)
            {
                read_right += 1;
            }
        }
    }
    let read_lines = clock.ticks();
    push_timing_record(records, next, record(ERROR_RECORD + 1, read_right, read_lines, 0));
    detail(ERROR_RECORD, &[r[0], r[1], transfers, r[3], read_right, read_lines]);
    let mut line = Line::new();
    line.s("PREFETCH PAST END: END ").u(r[0]).s(", THEN ").u(read_right).s("/4");
    ui::live_line(
        font,
        2,
        line.as_str(),
        if read_right == 4 { (120, 230, 120) } else { (255, 110, 90) },
    );

    let _ = reader.stop_proved();
    // SAFETY: the buffer is the heap's tip, allocated above and done with.
    let _ = unsafe { psx_rt::heap::resize_tip(buffer.cast::<u8>(), bytes, 0) };
    let _ = reader.release();
}
