// SPDX-License-Identifier: GPL-2.0-or-later
//! Polled CD-ROM data-sector reads: seek, stream and pop 2048-byte sectors.
//!
//! [`SectorReader`] holds the [`Cd`] token and drives the controller through
//! its register steps, so the register map, the IRQ acknowledge order and the
//! BCD arithmetic exist once, in [`super`]. What it adds is the command
//! sequence the pack loader and the FMV streamer have run on silicon: a
//! SetMode-then-Setloc-then-ReadN start with every IRQ masked and every FIFO
//! in a known state, a wait loop that drains stale responses (and a stale
//! data sector into a bounce buffer) before it acknowledges them, and a Pause
//! that leaves the drive spun up. The comments that record silicon findings
//! travel with the code.
//!
//! Every wait is bounded by time, not by a spin count: root counter 2 read
//! once a spin, never written ([`super::wait`] says what that assumes about the
//! counter's owner, and why a game that reprograms it can only lengthen a wait
//! and a stopped counter cannot hang one). Measured on the console
//! (hardware tests v2.24, 2026-11-19): one spin of the data wait is about 96
//! clocks, a read after a Pause and 5 to 30 s idle delivered its first sector in
//! 109 to 150 ms, and after a Stop in 1.92 s; [`FIRST_SECTOR_WAIT`] is 10 s.
//!
//! Sectors come out of the data FIFO through [`Cd::fetch_sector`](super::Cd::fetch_sector):
//! by DMA channel 3 in one unchopped piece where the bus allows it, by CPU reads (PIO)
//! otherwise. The CL1/CL2 silicon probes convicted the *chopped* DMA path on real hardware:
//! the transfer is a state-dependent lottery, and the channel can latch its start bit and stay
//! busy forever while moving nothing, which read as all-zero sectors. The unchopped transfer
//! fetched 12 of 12 sectors correctly in hardware test 3.2 (`0x1C66`) in 1,572 x 8 clocks
//! against 3,405 x 8 for the byte loop; see [`super::fetch`] for when each way is taken and
//! [`super::fetch::set_sector_dma`] to keep to PIO.
//!
//! # What `prepare` does to the machine
//!
//! [`SectorReader::prepare`] polls the controller's own IRQ flags, so it
//! keeps CD-ROM interrupts away from the CPU for the length of a stream:
//!
//! * `I_MASK` is set to VBlank-only (by `prepare`, and again by each
//!   `start_read`) until [`SectorReader::stop`] puts the previous value back,
//!   plus whatever [`irq::keep_enabled_while_polling`] holds. Every other
//!   source stops reaching the CPU in between: a CD-ROM IRQ with no handler would otherwise be an unhandled-IRQ
//!   storm.
//! * The latched CD-ROM `I_STAT` bit is acked and the controller's five IRQ
//!   enables are switched on, then every pending controller IRQ is acked.
//! * On the first `prepare` of a reader the drive is not assumed idle, whatever
//!   booted the program (Sony BIOS versions end their file load differently,
//!   OpenBIOS and a chain loader differently again). IRQs latched by earlier
//!   activity are drained, GetStat asks what the drive is doing, and if it is
//!   reading, seeking or playing it is stopped with the proven Pause
//!   ([`pause::settle_drive`]); an idle drive is left alone, so there is no
//!   Pause for an emulator to leave unanswered. Every wait is counted.
//! * `SetMode` is sent: double speed and 2048-byte user data by default.
//!
//! The only DMA channel it touches is channel 3, enabled by the first sector fetched by DMA.

use super::lba_to_bcd_msf;
use super::pause::{self, Completion, PauseAnswer, PauseDrive, PauseFailure};
use super::wait::{
    poll_until, Elapsed, WaitTime, ACK_WAIT, FIFO_WAIT, FIRST_SECTOR_WAIT, NEXT_SECTOR_WAIT,
};
use crate::irq;
use crate::periph::Cd;
use psx_hw::cd::irq::{
    ACKNOWLEDGE as IRQ_ACK, COMPLETE as IRQ_COMPLETE, DATA_END as IRQ_DATA_END,
    DATA_READY as IRQ_DATA_READY, ERROR as IRQ_ERROR,
};
use psx_hw::cd::{
    CMD_DEMUTE, CMD_GETSTAT, CMD_PAUSE, CMD_READN, CMD_SEEKL, CMD_SETFILTER, CMD_SETLOC,
    CMD_SETMODE, MODE_DOUBLE_SPEED,
};

/// One CD sector's user data in 32-bit words.
pub const SECTOR_WORDS: usize = 2048 / 4;

/// `SetMode` byte for double-speed 2048-byte sectors.
const MODE_DATA_DOUBLE_SPEED: u8 = MODE_DOUBLE_SPEED;

// The waits are bounded by time (see `super::wait`): a command's acknowledge
// `ACK_WAIT`, a seek's completion and a read's first sector `FIRST_SECTOR_WAIT`,
// the sectors after it `NEXT_SECTOR_WAIT`, the data FIFO `FIFO_WAIT`. Only the
// parameter FIFO keeps a spin count: it has room at once on every drive.
const PARAM_POLL: u32 = 16_384;

/// Response bytes drained at most. The FIFO holds 16, but on heavy streaming
/// the controller (or an emulator) can wedge it "not empty", and an unbounded
/// drain would hang the loader.
const DRAIN_LIMIT: u32 = 256;

/// Every controller IRQ enable, which `prepare` and a started read switch on.
const ALL_IRQS_ENABLED: u8 = psx_hw::cd::irq::ALL;

/// [`SectorReader::diagnostics`] cause byte: the drive raised INT5; the
/// snapshot carries the error response's status and error-code bytes.
pub const DIAG_CD_ERROR: u8 = 0x05;
/// [`SectorReader::diagnostics`] cause byte: the wait spun out; the snapshot
/// carries the raw status register and the last IRQ flag seen.
pub const DIAG_TIMEOUT: u8 = 0xff;
/// [`SectorReader::diagnostics`] cause byte: the parameter FIFO never freed up.
pub const DIAG_PARAM_STUCK: u8 = 0xfe;
/// [`SectorReader::diagnostics`] cause byte: [`SectorReader::stop_proved`] could
/// not prove the drive stopped; the snapshot's status byte is
/// [`PauseFailure::code`] and the command byte is `CMD_PAUSE`.
pub const DIAG_PAUSE: u8 = 0xfd;
/// [`SectorReader::diagnostics`] command byte standing in for a `read_sector`
/// wait (ReadN is streaming; no command byte is in flight).
pub const DIAG_SITE_READ: u8 = 0xd0;
/// [`SectorReader::diagnostics`] command byte for a sector whose data FIFO
/// never filled after its request (the wait is [`FIFO_WAIT`]); with
/// [`DIAG_TIMEOUT`] as the cause.
pub const DIAG_SITE_FIFO: u8 = 0xd1;

/// Reads of the steady kind that failed in a row since the last one that worked.
static mut FAILURES: u32 = 0;

/// How many tries of [`SectorReader::read_at_steady`] and the steady streams have failed in a row:
/// 0 while the disc reads. An idle hook looks here to say so on the screen.
#[must_use]
pub fn disc_failures() -> u32 {
    // SAFETY: one word, written by the reads below in the same thread as the hook that asks.
    unsafe { core::ptr::read_volatile(core::ptr::addr_of!(FAILURES)) }
}

fn set_failures(n: u32) {
    // SAFETY: as in `disc_failures`.
    unsafe { core::ptr::write_volatile(core::ptr::addr_of_mut!(FAILURES), n) };
}

/// Called from every spin of every polled wait in this module, see [`set_idle_hook`].
///
/// In `.data`, not `.bss`: a chain-loader image has no `.bss` zeroed for it.
#[cfg_attr(target_arch = "mips", link_section = ".data")]
static mut IDLE_HOOK: Option<fn()> = None;

/// Install (or with `None` remove) a function the polled reader calls from every
/// spin of every wait it makes (a seek, the next sector of a read, a command's
/// acknowledge) and so between the sectors of any load built on it.
///
/// It is how a program keeps something moving while it blocks on the disc: the
/// `psx-loading` widget polls from here, so one hook animates every polled load
/// the program does, whichever crate issues it (pack table scans and chunk reads
/// included). The hook runs with the drive owned by the reader: it must not
/// touch the CD controller, and it must return at once when there is nothing to
/// do, because it runs thousands of times a second. It is global, one at a time.
pub fn set_idle_hook(hook: Option<fn()>) {
    // SAFETY: a plain store to a private static; the guest is single threaded and
    // no interrupt handler reads it.
    unsafe { IDLE_HOOK = hook };
}

#[inline]
fn run_idle_hook() {
    // SAFETY: as `set_idle_hook`.
    if let Some(hook) = unsafe { IDLE_HOOK } {
        hook();
    }
}

enum Wait {
    Matched,
    CdError,
    Timeout,
}

/// The interrupt mask a stream replaced, kept until it ends.
#[derive(Debug, Default)]
struct SavedMask(Option<u32>);

impl SavedMask {
    /// Remember `current`, unless a mask is already kept: a second `prepare`
    /// before `stop` sees the stream's own VBlank-only mask, which is not the
    /// caller's.
    fn keep(&mut self, current: u32) {
        if self.0.is_none() {
            self.0 = Some(current);
        }
    }

    fn take(&mut self) -> Option<u32> {
        self.0.take()
    }
}

/// Blocking, polled CD-ROM sector reader.
///
/// Owns the CD token, plus the state a polled stream needs: whether the
/// first `prepare` has drained boot-time IRQs, the interrupt mask to put back
/// at `stop`, and a one-sector bounce buffer that an unexpected data-ready IRQ
/// is drained into (the data FIFO must be emptied before the ack or the
/// controller wedges). Create one reader and reuse it for the program's
/// lifetime; a fresh reader merely repeats the harmless first-time drain.
///
/// Typical use is not these raw methods but `psx_pack::cd::load_chunk` on top.
/// The raw sequence is: `prepare()`, `start_read(lba)`, N times
/// `read_sector(&mut buf)`, `stop()`.
///
/// The reader owns the drive, so nothing else can command it meanwhile:
///
/// ```compile_fail,E0382
/// use psx_io::cd::reader::SectorReader;
/// use psx_io::periph::Cd;
///
/// // SAFETY: the doctest never runs a command; it only has to compile.
/// let mut cd = unsafe { Cd::steal() };
/// let mut reader = SectorReader::with_cd(cd);
/// // The token moved into the reader, so this is a use after move.
/// let _ = cd.play_track(2);
/// reader.stop();
/// ```
pub struct SectorReader {
    cd: Cd,
    prepared: bool,
    /// Mode byte the last prepare() set; re-sent inside every BIOS-bracket
    /// read start, because that is what the BIOS does.
    mode: u8,
    saved_mask: SavedMask,
    discard: [u32; SECTOR_WORDS],
    /// Last failure snapshot: `[cause, status, command, flag-or-error]`.
    /// Written on every failure path so a caller with only a screen to
    /// print on (the demo-disc loader) can say what the drive did.
    diag: [u8; 4],
    /// The running read has not delivered its first sector yet: its wait is
    /// [`FIRST_SECTOR_WAIT`], which carries the seek and a spin-up, not
    /// [`NEXT_SECTOR_WAIT`].
    first_sector: bool,
}

impl SectorReader {
    /// A reader that has not yet drained boot-time IRQs. `const` so it can
    /// sit in a `static`.
    pub const fn with_cd(cd: Cd) -> Self {
        SectorReader {
            cd,
            prepared: false,
            mode: MODE_DATA_DOUBLE_SPEED,
            saved_mask: SavedMask(None),
            discard: [0; SECTOR_WORDS],
            diag: [0; 4],
            first_sector: false,
        }
    }

    /// [`with_cd`](Self::with_cd) on a token the caller does not hold.
    #[deprecated(note = "use `SectorReader::with_cd` with the `Cd` token")]
    pub const fn new() -> Self {
        // SAFETY: a token is a logic guard, not a memory-safety one (see
        // `crate::periph`), and the old constructor never took one.
        Self::with_cd(unsafe { Cd::steal() })
    }

    /// Give the token back, restoring the interrupt mask first if a stream
    /// is still open. Call [`stop`](Self::stop) first to also pause the drive.
    pub fn release(mut self) -> Cd {
        self.restore_irq_mask();
        self.cd
    }

    /// The token, lent for commands outside the reader's own sequences (the
    /// drive's audio mixer, a status poll). The reader stays borrowed meanwhile.
    pub fn cd_mut(&mut self) -> &mut Cd {
        &mut self.cd
    }

    /// The last failure snapshot packed big-endian:
    /// `cause<<24 | status<<16 | command<<8 | flag_or_error`. Zero when
    /// nothing has failed yet. Causes are the `DIAG_*` constants; for
    /// [`DIAG_CD_ERROR`] the status/flag bytes are the INT5 response pair,
    /// otherwise status is the raw status register at failure and the low
    /// byte is the last IRQ flag seen.
    pub fn diagnostics(&self) -> u32 {
        u32::from_be_bytes(self.diag)
    }

    /// Forget the last failure snapshot, so a read that fails next is not
    /// reported with what an earlier one (retried and recovered) left.
    pub fn clear_diagnostics(&mut self) {
        self.diag = [0; 4];
    }

    /// Pop one sector's 2048 bytes from the data FIFO into `buffer`.
    ///
    /// Arms the data request, waits (bounded) until the FIFO reports data,
    /// then pops byte by byte. The words are written with volatile stores, in
    /// order, so the pops and the stores interleave as on silicon.
    ///
    /// `false` when the FIFO never reported data within [`FIFO_WAIT`]: nothing
    /// is popped, `buffer` is left as it was and the data request is dropped
    /// (which resets the FIFO), so a late sector cannot land in the next read.
    #[must_use]
    fn pop_sector(cd: &mut Cd, buffer: &mut [u32; SECTOR_WORDS]) -> bool {
        cd.request_data();
        // The FIFO fills shortly after the request; the bound covers a slow
        // drive without letting a dead one hang the caller.
        crate::diag::wait_begin(crate::diag::site::CD_FIFO, 0);
        if let Err(spins) = poll_until(|| cd.is_data_fifo_ready(), FIFO_WAIT) {
            crate::diag::wait_timeout(crate::diag::site::CD_FIFO, 0, spins);
            cd.clear_data_request();
            return false;
        }
        crate::diag::wait_end();
        crate::diag::cd_sector();
        // SAFETY: `buffer` is a live, exclusive 512-word array.
        if unsafe { cd.fetch_sector(buffer.as_mut_ptr(), SECTOR_WORDS) } {
            return true;
        }
        // A DMA fetch that never finished: the sector did not all land.
        cd.clear_data_request();
        false
    }

    /// Clear an IRQ we were not waiting for. A stale `DataReady` must have its
    /// sector popped (into the reader's bounce buffer) before the ack, or the
    /// data FIFO stays occupied and later reads misalign.
    fn ack_unexpected(&mut self, flag: u8) {
        match flag {
            IRQ_DATA_READY => {
                // The sector is thrown away either way; a FIFO that never filled
                // has had its request dropped, so the ack below still leaves the
                // controller clean.
                let _ = Self::pop_sector(&mut self.cd, &mut self.discard);
                self.cd.drain_response_limited(DRAIN_LIMIT);
                self.cd.acknowledge_irq(IRQ_DATA_READY);
            }
            IRQ_COMPLETE | IRQ_ACK | IRQ_DATA_END => {
                self.cd.drain_response_limited(DRAIN_LIMIT);
                self.cd.acknowledge_irq(flag);
            }
            _ => {
                self.cd.drain_response_limited(DRAIN_LIMIT);
                self.cd.acknowledge_all_and_reset_parameters();
            }
        }
    }

    fn wait_irq(&mut self, expected: u8, limit: WaitTime) -> Wait {
        self.wait_irq_with(expected, limit, &mut || {})
    }

    /// [`wait_irq`](Self::wait_irq) calling `idle` once per spin, before the
    /// controller is looked at again, so a caller can keep servicing something
    /// else (the pad) through a wait that runs longer than a frame.
    fn wait_irq_with(&mut self, expected: u8, limit: WaitTime, idle: &mut dyn FnMut()) -> Wait {
        let site = if expected == IRQ_DATA_READY {
            crate::diag::site::CD_SECTOR
        } else {
            crate::diag::site::CD_RESPONSE
        };
        crate::diag::wait_begin(site, expected as u32);
        let mut elapsed = Elapsed::start();
        loop {
            idle();
            run_idle_hook();
            let flag = self.cd.irq_flag_value();
            if flag == expected {
                crate::diag::wait_end();
                return Wait::Matched;
            }
            // Some drives raise the data FIFO before (or without) latching the
            // DataReady flag; treat visible data as a match.
            if expected == IRQ_DATA_READY && self.cd.is_data_fifo_ready() {
                crate::diag::wait_end();
                return Wait::Matched;
            }
            if flag == IRQ_ERROR {
                crate::diag::wait_end();
                return Wait::CdError;
            }
            if flag != 0 {
                self.ack_unexpected(flag);
            }
            if elapsed.step(limit) {
                break;
            }
        }
        crate::diag::wait_timeout(site, expected as u32, elapsed.spins());
        Wait::Timeout
    }

    /// Record an INT5: its response pair (status, error code) is read before
    /// the drain throws it away.
    fn note_drive_error(&mut self, command: u8) {
        let status = self.cd.read_response_byte();
        let code = self.cd.read_response_byte();
        self.diag = [DIAG_CD_ERROR, status, command, code];
        crate::diag::cd_error(status, code);
    }

    /// Record a wait that spun out.
    fn note_timeout(&mut self, command: u8) {
        let status = self.cd.status_register();
        let flag = self.cd.irq_flag_value();
        self.diag = [DIAG_TIMEOUT, status, command, flag];
        crate::diag::cd_timeout(u32::from_be_bytes(self.diag));
    }

    /// Dispatch one command with controller IRQs masked and every FIFO in a
    /// known state, then wait for `expected` and ack it. The mask/ack ordering
    /// is load-bearing on silicon; do not reorder.
    fn send_command(&mut self, command: u8, params: &[u8], expected: u8, limit: WaitTime) -> bool {
        matches!(
            self.send_command_waiting(command, params, expected, limit),
            Some(Wait::Matched)
        )
    }

    /// [`send_command`](Self::send_command) saying how the wait ended; `None`
    /// when the command never went out (the parameter FIFO stayed full).
    fn send_command_waiting(
        &mut self,
        command: u8,
        params: &[u8],
        expected: u8,
        limit: WaitTime,
    ) -> Option<Wait> {
        let saved = self.cd.irq_enable_mask();
        self.cd.set_irq_enable_mask(0);
        self.cd.acknowledge_all_and_reset_parameters();
        self.cd.drain_response_limited(DRAIN_LIMIT);
        // Reset the parameter FIFO before queueing parameters.
        self.cd.reset_parameter_fifo();
        for &param in params {
            if !self.cd.wait_parameter_room(PARAM_POLL) {
                self.diag = [DIAG_PARAM_STUCK, self.cd.status_register(), command, 0];
                self.cd.set_irq_enable_mask(saved);
                return None;
            }
            self.cd.send_parameter_byte(param);
        }
        self.cd.send_command_byte(command);
        let outcome = self.wait_irq(expected, limit);
        match outcome {
            Wait::Matched => {
                self.cd.drain_response_limited(DRAIN_LIMIT);
                self.cd.acknowledge_irq(expected);
            }
            Wait::CdError => {
                self.note_drive_error(command);
                self.cd.drain_response_limited(DRAIN_LIMIT);
                self.cd.acknowledge_all_and_reset_parameters();
            }
            Wait::Timeout => self.note_timeout(command),
        }
        self.cd.set_irq_enable_mask(saved);
        Some(outcome)
    }

    /// GetStat: the drive's status byte, or `None` when it does not answer within
    /// [`ACK_WAIT`]. Same masking, draining and acknowledging as
    /// [`send_command`](Self::send_command), so a read still streaming sectors
    /// (each popped and acknowledged by the wait) cannot hold the answer back.
    fn get_status(&mut self) -> Option<u8> {
        let saved = self.cd.irq_enable_mask();
        self.cd.set_irq_enable_mask(0);
        self.cd.acknowledge_all_and_reset_parameters();
        self.cd.drain_response_limited(DRAIN_LIMIT);
        self.cd.reset_parameter_fifo();
        self.cd.send_command_byte(CMD_GETSTAT);
        let status = match self.wait_irq(IRQ_ACK, ACK_WAIT) {
            Wait::Matched => {
                let status = self.cd.read_response_byte();
                self.cd.drain_response_limited(DRAIN_LIMIT);
                self.cd.acknowledge_irq(IRQ_ACK);
                Some(status)
            }
            Wait::CdError => {
                self.note_drive_error(CMD_GETSTAT);
                self.cd.drain_response_limited(DRAIN_LIMIT);
                self.cd.acknowledge_all_and_reset_parameters();
                None
            }
            Wait::Timeout => {
                self.note_timeout(CMD_GETSTAT);
                None
            }
        };
        self.cd.set_irq_enable_mask(saved);
        status
    }

    /// Set `I_MASK` to VBlank-only, keeping the caller's mask for
    /// [`stop`](Self::stop), plus the sources [`irq::keep_enabled_while_polling`]
    /// holds. Idempotent within a stream.
    fn enter_polling_mask(&mut self) {
        self.saved_mask.keep(irq::mask());
        irq::set_mask((1 << psx_hw::irq::source::VBLANK) | irq::polling_keep());
    }

    fn restore_irq_mask(&mut self) {
        if let Some(mask) = self.saved_mask.take() {
            irq::set_mask(mask_after_stream(mask, irq::polling_keep()));
        }
    }

    /// Take over the controller for polled data reads and set
    /// double-speed / 2048-byte-sector mode.
    ///
    /// Sets `I_MASK` to VBlank-only until [`stop`](Self::stop) puts the
    /// previous mask back; see the module docs for the full list of side
    /// effects. Call it only from code that owns interrupt policy, a polling
    /// main loop, and not from an IRQ handler. No CD-ROM IRQ handler may be
    /// installed while a stream runs.
    ///
    /// Returns `false` when the Setmode handshake times out (no drive, tray
    /// open, dead controller); the reader is safe to retry.
    pub fn prepare(&mut self) -> bool {
        self.prepare_with_mode(MODE_DATA_DOUBLE_SPEED)
    }

    /// [`prepare`](Self::prepare) at single speed: half the throughput,
    /// twice the per-sector margin. The demo-disc chain loader measured
    /// silent payload corruption over hundreds of back-to-back
    /// double-speed sectors on the project console (2026-08-01, the
    /// loader's RAM checksum against the disc build); the header sector
    /// alone always read clean, so the failure scales with sustained
    /// rate, and a loader that takes three extra seconds beats one that
    /// jumps into a corrupt payload.
    pub fn prepare_single_speed(&mut self) -> bool {
        self.prepare_with_mode(0x00)
    }

    /// [`prepare`](Self::prepare) with an explicit Setmode byte, for
    /// streams that need more than plain data: e.g. `0x80 | 0x40 | 0x08`
    /// (double speed, XA-ADPCM on, file/channel filter) plays interleaved
    /// XA audio through the SPU while video sectors still arrive as data.
    pub fn prepare_mode(&mut self, mode: u8) -> bool {
        self.prepare_with_mode(mode)
    }

    /// Setfilter: the XA file and channel whose audio sectors the drive
    /// plays when the mode has the filter bit set.
    pub fn set_filter(&mut self, file: u8, channel: u8) -> bool {
        self.send_command(CMD_SETFILTER, &[file, channel], IRQ_ACK, ACK_WAIT)
    }

    /// Unmute the drive: let CD-DA and XA-ADPCM reach the SPU. The drive
    /// stays muted across programs, so a stream that plays XA audio must not
    /// assume the last tenant left it unmuted.
    #[doc(alias = "Demute")]
    pub fn unmute(&mut self) -> bool {
        self.send_command(CMD_DEMUTE, &[], IRQ_ACK, ACK_WAIT)
    }

    fn prepare_with_mode(&mut self, mode: u8) -> bool {
        self.mode = mode;
        // Keep CD-ROM at the controller level and poll its IRQ flags
        // manually, so DataReady cannot enter an unhandled CPU IRQ storm.
        self.enter_polling_mask();
        irq::acknowledge(1 << psx_hw::irq::source::CDROM);
        self.cd.set_irq_enable_mask(ALL_IRQS_ENABLED);
        self.cd.acknowledge_all_and_reset_parameters();
        if !self.prepared {
            // Do not trust what the program that ran before us left in the drive. A Sony BIOS
            // ends its file load with a Pause; another BIOS (OpenBIOS) or a chain loader's last
            // read can hand over with a ReadN still streaming, a Pause's second response
            // pending, or IRQs latched. First drop whatever is already latched (bounded: a
            // streaming drive refills the flag, the loop gives up after 16 and the next steps
            // deal with the stream), then ask the drive what it is doing and stop it if it is
            // doing anything.
            let mut drained = 0;
            while drained < 16 {
                let flag = self.cd.irq_flag_value();
                if flag == 0 {
                    break;
                }
                self.ack_unexpected(flag);
                drained += 1;
            }
            self.cd.acknowledge_all_and_reset_parameters();
            match pause::settle_drive(&mut ReaderPause(self)) {
                // Idle, or stopped and proved so. A drive that does not answer at all is left
                // to the SetMode below, which fails on its own bound and reports it.
                Ok(_) | Err(PauseFailure::NoAnswer) => {}
                Err(failure) => {
                    self.diag = [DIAG_PAUSE, failure.code(), CMD_PAUSE, 0];
                    self.cd.acknowledge_all_and_reset_parameters();
                    return false;
                }
            }
            self.cd.acknowledge_all_and_reset_parameters();
            self.prepared = true;
        }
        // Purge whatever the previous tenant left in the data FIFO by
        // dropping the data request (writing 0 resets the data FIFO). The
        // demo-disc chain loader's header read came back with shifted bytes
        // on silicon (magic mismatch, identical every attempt) after the
        // menu's earlier disc reads; leftover FIFO bytes are the only state
        // that survives the IRQ drain above, and an emulator FIFO never holds
        // any, which is why this cannot reproduce headless.
        self.cd.clear_data_request();
        self.send_command(CMD_SETMODE, &[mode], IRQ_ACK, ACK_WAIT)
    }

    /// Setloc to a program-relative `lba`, shifted by [`crate::disc_base`]
    /// to where this program's image actually landed on a multi-program disc.
    fn set_location(&mut self, lba: u32) -> bool {
        crate::diag::cd_start(crate::disc_base::shift_lba(lba));
        let [minute, second, frame] = lba_to_bcd_msf(crate::disc_base::shift_lba(lba));
        self.send_command(CMD_SETLOC, &[minute, second, frame], IRQ_ACK, ACK_WAIT)
    }

    /// Seek to `lba` (Setloc with BCD MSF) and start a ReadN stream.
    /// [`prepare`](Self::prepare) must have succeeded first.
    ///
    /// `lba` is relative to the start of this program's own disc image; on a
    /// multi-program disc [`crate::disc_base`] shifts it to where that image
    /// actually landed.
    pub fn start_read(&mut self, lba: u32) -> bool {
        // A caller that prepared once and starts several streams still gets
        // the polling mask for each, and `stop` still puts its own back.
        self.enter_polling_mask();
        if !self.set_location(lba) {
            return false;
        }
        if !self.send_command(CMD_READN, &[], IRQ_ACK, ACK_WAIT) {
            return false;
        }
        self.cd.set_irq_enable_mask(ALL_IRQS_ENABLED);
        self.first_sector = true;
        true
    }

    /// [`start_read`](Self::start_read) the way the real BIOS starts one:
    /// SetLoc, then an EXPLICIT SeekL waited to completion, then ReadN.
    ///
    /// Traced from a real SCPH-1001 boot (2026-08-01, emulator CD command
    /// log): the BIOS brackets every read -- even a single sector -- as
    /// SetLoc/SeekL/SetMode/ReadN/Pause. The implicit seek a bare
    /// SetLoc+ReadN performs starts data flowing while the mech is still
    /// settling; the same console that corrupts our sustained implicit-seek
    /// streams loads 1.4 MB EXEs through the BIOS bracket without fault.
    ///
    /// `seek` bounds the seek's completion: [`FIRST_SECTOR_WAIT`] covers a
    /// drive spinning up from idle. A seek that does not complete in it leaves
    /// a timeout in [`diagnostics`](Self::diagnostics) (command SeekL).
    pub fn start_read_seek_first(&mut self, lba: u32, seek: WaitTime) -> bool {
        self.start_read_seek_first_with(lba, seek, &mut || {})
    }

    /// [`start_read_seek_first`](Self::start_read_seek_first) calling `idle`
    /// while it waits for the seek to complete. A long seek (the head crossing
    /// the disc) takes several frames, and the command sequence is otherwise
    /// the same, in the same order; `idle` must not touch the CD controller.
    pub fn start_read_seek_first_with(
        &mut self,
        lba: u32,
        seek: WaitTime,
        idle: &mut dyn FnMut(),
    ) -> bool {
        self.enter_polling_mask();
        if !self.set_location(lba) {
            return false;
        }
        // SeekL acks (INT3) then completes (INT2) once the head has
        // settled on the target; only then is ReadN issued, so the
        // drive never streams during mech settle.
        if !self.send_command(CMD_SEEKL, &[], IRQ_ACK, ACK_WAIT) {
            return false;
        }
        match self.wait_irq_with(IRQ_COMPLETE, seek, idle) {
            Wait::Matched => {}
            Wait::CdError => {
                self.note_drive_error(CMD_SEEKL);
                self.cd.drain_response_limited(DRAIN_LIMIT);
                self.cd.acknowledge_all_and_reset_parameters();
                return false;
            }
            Wait::Timeout => {
                self.note_timeout(CMD_SEEKL);
                return false;
            }
        }
        self.cd.acknowledge_irq(IRQ_COMPLETE);
        // The BIOS re-sends SetMode inside every bracket, between the
        // seek completion and ReadN; every one of its ReadN commands in
        // the trace is prefixed SetLoc,SeekL,SetMode. Match it exactly.
        let mode = self.mode;
        if !self.send_command(CMD_SETMODE, &[mode], IRQ_ACK, ACK_WAIT) {
            return false;
        }
        if !self.send_command(CMD_READN, &[], IRQ_ACK, ACK_WAIT) {
            return false;
        }
        self.cd.set_irq_enable_mask(ALL_IRQS_ENABLED);
        self.first_sector = true;
        true
    }

    /// Block until the next sector of the running ReadN stream is ready, then
    /// pop its 2048 bytes into `buffer`. `false` on drive error or timeout
    /// (the stream is acked/cleaned up; follow with [`stop`](Self::stop)). A
    /// read must be running (a successful [`start_read`](Self::start_read)).
    ///
    /// The first sector of a read is waited for up to [`FIRST_SECTOR_WAIT`] (it
    /// carries the seek and, after an idle drive, the spin-up); the ones after
    /// it up to [`NEXT_SECTOR_WAIT`].
    pub fn read_sector(&mut self, buffer: &mut [u32; SECTOR_WORDS]) -> bool {
        let limit = if self.first_sector {
            FIRST_SECTOR_WAIT
        } else {
            NEXT_SECTOR_WAIT
        };
        let waited = self.wait_irq(IRQ_DATA_READY, limit);
        self.first_sector = false;
        match waited {
            Wait::Matched => {}
            Wait::CdError => {
                self.note_drive_error(DIAG_SITE_READ);
                crate::diag::cd_read_failed(self.diagnostics());
                self.cd.drain_response_limited(DRAIN_LIMIT);
                self.cd.acknowledge_all_and_reset_parameters();
                return false;
            }
            Wait::Timeout => {
                self.note_timeout(DIAG_SITE_READ);
                crate::diag::cd_read_failed(self.diagnostics());
                self.cd.drain_response_limited(DRAIN_LIMIT);
                self.cd.acknowledge_all_and_reset_parameters();
                return false;
            }
        }
        if !Self::pop_sector(&mut self.cd, buffer) {
            self.fifo_timed_out();
            return false;
        }
        self.cd.drain_response_limited(DRAIN_LIMIT);
        self.cd.acknowledge_irq(IRQ_DATA_READY);
        true
    }

    /// A sector was announced but its data FIFO never filled: record it and
    /// leave the controller acked, as for any other failed read.
    fn fifo_timed_out(&mut self) {
        self.note_timeout(DIAG_SITE_FIFO);
        crate::diag::cd_read_failed(self.diagnostics());
        self.cd.drain_response_limited(DRAIN_LIMIT);
        self.cd.acknowledge_all_and_reset_parameters();
    }

    /// Non-blocking [`read_sector`](Self::read_sector): check the controller
    /// once and, if the next sector of the running ReadN stream is ready,
    /// pop its 2048 bytes into `buffer` and ack it.
    ///
    /// `Ok(true)` means `buffer` holds a new sector, `Ok(false)` that none
    /// has arrived yet. `Err(())` is a drive error, or a sector whose data FIFO never
    /// filled within [`FIFO_WAIT`] (nothing popped); the stream is acked and
    /// the caller should [`stop`](Self::stop) (the diag snapshot is set as
    /// for `read_sector`).
    ///
    /// Streaming consumers (FMV) call this between units of other work so
    /// the drive never runs ahead of the CPU by more than the controller can
    /// hold. At double speed a sector lands every ~6.7 ms.
    #[allow(
        clippy::result_unit_err,
        reason = "the failure detail is in `diagnostics`; callers only branch on it"
    )]
    pub fn try_read_sector(&mut self, buffer: &mut [u32; SECTOR_WORDS]) -> Result<bool, ()> {
        let flag = self.cd.irq_flag_value();
        if flag == IRQ_ERROR {
            self.note_drive_error(DIAG_SITE_READ);
            self.cd.drain_response_limited(DRAIN_LIMIT);
            self.cd.acknowledge_all_and_reset_parameters();
            return Err(());
        }
        if flag != IRQ_DATA_READY && !self.cd.is_data_fifo_ready() {
            if flag != 0 {
                self.ack_unexpected(flag);
            }
            return Ok(false);
        }
        if !Self::pop_sector(&mut self.cd, buffer) {
            self.fifo_timed_out();
            return Err(());
        }
        self.cd.drain_response_limited(DRAIN_LIMIT);
        self.cd.acknowledge_irq(IRQ_DATA_READY);
        Ok(true)
    }

    /// Pause the ReadN stream (keeps the drive spun up), ack everything and
    /// put the interrupt mask [`prepare`](Self::prepare) replaced back.
    /// Safe to call after failures; it tolerates a drive with no active read.
    ///
    /// **This does not wait for the drive to stop.** It sends the Pause, takes the
    /// acknowledge and returns. The second response comes 1.2 to 3.9 million clocks after
    /// the acknowledge on the console (see [`pause`](super::pause)), so the call does not
    /// look for it: the next command of a read sequence goes out while the drive is still
    /// completing the Pause, which a console has run (hardware-tests v2.14, `CD STOP AT
    /// ACKNOWLEDGE`) [console result: to fill at the session].
    /// It is wrong for a caller that then asks the drive for its state: a
    /// GetStat right after still says "reading". Use [`stop_proved`](Self::stop_proved)
    /// when the drive has to be quiet before anything else happens.
    ///
    /// A Pause sent while the read is still seeking (a `stop` soon after
    /// [`start_read`](Self::start_read)) is refused by the console with INT5 and
    /// the read carries on; it is sent once more when the read's first sector
    /// shows the seek is over ([`pause::send_until_acknowledged`]).
    #[inline(never)]
    pub fn stop(&mut self) {
        if pause::send_until_acknowledged(&mut ReaderPause(self)) == PauseAnswer::Acknowledged {
            self.cd.drain_response_limited(DRAIN_LIMIT);
            self.cd.acknowledge_irq(IRQ_COMPLETE);
        }
        self.cd.acknowledge_all_and_reset_parameters();
        // Last, so a CD-ROM IRQ still latched cannot reach the CPU through
        // the restored mask.
        self.restore_irq_mask();
    }

    /// Read the one sector `lba` into `buffer`: [`start_read`](Self::start_read), one
    /// [`read_sector`](Self::read_sector), then [`stop`](Self::stop), so the drive is left quiet
    /// whether or not the read worked. `true` when the sector arrived. [`prepare`](Self::prepare)
    /// must have succeeded first. This is the read closure every lookup used to write out
    /// (`start_read && read_sector`, then `stop`), as one call; it is what
    /// [`iso::find`](crate::iso::find) and [`iso::find_in_root`](crate::iso::find_in_root) take
    /// as `|lba, into| reader.read_at(lba, into)`, or through [`find`](Self::find).
    #[inline(always)]
    pub fn read_at(&mut self, lba: u32, buffer: &mut [u32; SECTOR_WORDS]) -> bool {
        let ok = self.start_read(lba) && self.read_sector(buffer);
        self.stop();
        ok
    }

    /// [`read_at`](Self::read_at) for a program that cannot go on without the sector: prepares the
    /// drive itself and tries until the disc reads, every other time at single speed, with the
    /// head sent away in between ([`failed_again`](Self::failed_again)). The idle hook runs
    /// meanwhile and [`disc_failures`] counts, so a loading screen can say what is wrong.
    pub fn read_at_steady(&mut self, lba: u32, buffer: &mut [u32; SECTOR_WORDS]) {
        while !(self.prepare_for_try() && self.read_at(lba, buffer)) {
            self.failed_again();
        }
        set_failures(0);
    }

    /// Prepare the drive and start a stream at `lba`, however long the disc takes. Its sectors
    /// come from [`next_steady`](Self::next_steady), and [`stop`](Self::stop) ends it.
    pub fn start_steady(&mut self, lba: u32) {
        while !(self.prepare_for_try() && self.start_read(lba)) {
            self.failed_again();
        }
        set_failures(0);
    }

    /// The next sector of a stream, which the caller knows to be `lba`: a sector that fails is
    /// read alone until it comes, and the stream goes on behind it.
    pub fn next_steady(&mut self, lba: u32, buffer: &mut [u32; SECTOR_WORDS]) {
        if !self.read_sector(buffer) {
            self.failed_again();
            self.read_at_steady(lba, buffer);
            self.start_steady(lba + 1);
        }
    }

    /// Double speed first, then single and double by turns: a worn or dirty disc often reads at
    /// single speed.
    fn prepare_for_try(&mut self) -> bool {
        if disc_failures() & 1 == 0 {
            self.prepare()
        } else {
            self.prepare_single_speed()
        }
    }

    /// Count one more failure in a row, end the read, and send the head to the start of the disc,
    /// so the next try comes from another place. The next [`prepare`](Self::prepare) asks the
    /// drive what it is doing, as the first one did. A loader with a loop of its own calls this after
    /// each failure and [`recovered`](Self::recovered) once it has its data.
    #[cold]
    #[inline(never)]
    pub fn failed_again(&mut self) {
        set_failures(disc_failures().saturating_add(1));
        self.stop();
        self.prepared = false;
        // Started and stopped: the seek is what counts, and the sector is dropped.
        if self.prepare() && self.start_read(crate::iso::PVD_LBA) {
            let _ = self.wait_irq(IRQ_DATA_READY, FIRST_SECTOR_WAIT);
        }
        self.stop();
        self.prepared = false;
    }

    /// The disc reads again: [`disc_failures`] starts over at 0.
    pub fn recovered(&mut self) {
        set_failures(0);
    }

    /// [`iso::find`](crate::iso::find) over this reader: the file or directory `path` names, down
    /// from `from` (the root directory when `None`), one [`read_at`](Self::read_at) a sector.
    /// `sector` is the caller's buffer and holds the last sector read. Always inlined for the
    /// reason `iso::find` is.
    #[inline(always)]
    pub fn find(
        &mut self,
        sector: &mut crate::iso::Sector,
        from: Option<crate::iso::Extent>,
        path: &[&str],
    ) -> Option<crate::iso::Extent> {
        crate::iso::find(sector, |lba, into| self.read_at(lba, into), from, path)
    }

    /// [`iso::find_in_root_retrying`](crate::iso::find_in_root_retrying) over this reader: `names`
    /// looked up in the root directory, each failed read tried again the way
    /// [`read_at_steady`](Self::read_at_steady) does for as long as `keep_trying(failed)` says so.
    /// Prepares the drive itself and leaves it quiet. [`disc_failures`] is 0 again afterwards,
    /// found or not. For the lookup of the song files at boot, where a program can go on without
    /// them but should not lose them to one bad read.
    #[inline(never)]
    pub fn find_in_root_retrying(
        &mut self,
        sector: &mut crate::iso::Sector,
        names: &[&str],
        out: &mut [Option<crate::iso::Extent>],
        keep_trying: &mut dyn FnMut(u32) -> bool,
    ) -> bool {
        let mut failed = false;
        let read = |lba, into: &mut crate::iso::Sector| {
            if failed {
                self.failed_again();
            }
            failed = !(self.prepare_for_try() && self.read_at(lba, into));
            if !failed {
                set_failures(0);
            }
            !failed
        };
        let found = crate::iso::find_in_root_retrying(sector, read, keep_trying, names, out);
        self.stop();
        set_failures(0);
        found
    }

    /// [`stop`](Self::stop), then wait until the drive has really stopped, with
    /// the protocol the console needs ([`pause::pause_until_stopped`]): wait for
    /// the second response up to [`pause::COMPLETE_WAIT`], settle by status
    /// when it never comes, and send the Pause again after a seek that refused
    /// it. Takes up to about 60 ms of drive time after a long read at double
    /// speed and 115 ms at single speed; in a failure it takes up to a second.
    ///
    /// On `Err` the interrupt mask is restored all the same and
    /// [`diagnostics`](Self::diagnostics) carries [`DIAG_PAUSE`] with the
    /// [`PauseFailure::code`]. The caller decides whether to retry or give up.
    pub fn stop_proved(&mut self) -> Result<(), PauseFailure> {
        let result = pause::pause_until_stopped(&mut ReaderPause(self));
        if let Err(failure) = result {
            self.diag = [DIAG_PAUSE, failure.code(), CMD_PAUSE, 0];
        }
        self.cd.acknowledge_all_and_reset_parameters();
        self.restore_irq_mask();
        result
    }
}

/// [`SectorReader`] as the drive of [`pause::pause_until_stopped`].
struct ReaderPause<'a>(&'a mut SectorReader);

impl PauseDrive for ReaderPause<'_> {
    fn send_pause(&mut self) -> PauseAnswer {
        match self
            .0
            .send_command_waiting(CMD_PAUSE, &[], IRQ_ACK, ACK_WAIT)
        {
            Some(Wait::Matched) => PauseAnswer::Acknowledged,
            Some(Wait::CdError) => PauseAnswer::Refused,
            Some(Wait::Timeout) | None => PauseAnswer::Silent,
        }
    }

    fn wait_completion(&mut self, limit: WaitTime) -> Completion {
        let reader = &mut *self.0;
        match reader.wait_irq(IRQ_COMPLETE, limit) {
            Wait::Matched => {
                reader.cd.drain_response_limited(DRAIN_LIMIT);
                reader.cd.acknowledge_irq(IRQ_COMPLETE);
                Completion::Arrived
            }
            Wait::CdError => {
                reader.note_drive_error(CMD_PAUSE);
                reader.cd.drain_response_limited(DRAIN_LIMIT);
                reader.cd.acknowledge_all_and_reset_parameters();
                Completion::Error
            }
            Wait::Timeout => Completion::TimedOut,
        }
    }

    fn status(&mut self) -> Option<u8> {
        self.0.get_status()
    }

    fn wait_seek_end(&mut self, limit: WaitTime) -> bool {
        let reader = &mut *self.0;
        match reader.wait_irq(IRQ_DATA_READY, limit) {
            Wait::Matched => {
                // wait_irq also matches on a ready FIFO with no flag; pop either way.
                reader.ack_unexpected(IRQ_DATA_READY);
                true
            }
            Wait::CdError => {
                reader.cd.drain_response_limited(DRAIN_LIMIT);
                reader.cd.acknowledge_all_and_reset_parameters();
                false
            }
            Wait::Timeout => false,
        }
    }
}

#[allow(
    deprecated,
    reason = "the old no-argument constructor is what Default always meant"
)]
impl Default for SectorReader {
    fn default() -> Self {
        Self::new()
    }
}

/// The `I_MASK` to put back when a polled stream ends: the one it found, plus
/// the sources a driver installed meanwhile asked to keep
/// ([`irq::keep_enabled_while_polling`]). Restoring the saved word alone would
/// drop a source that was switched on during the stream.
const fn mask_after_stream(saved: u32, keep: u32) -> u32 {
    saved | keep
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_kept_during_the_stream_survives_its_end() {
        // A driver installed mid-stream: its bits were not in the mask
        // the reader saved, and must not be dropped when it is put back.
        assert_eq!(mask_after_stream(0b0101, 0b1000_0000), 0b1000_0101);
        assert_eq!(mask_after_stream(0b0101, 0), 0b0101);
    }

    #[test]
    fn the_reader_owns_the_token_and_hands_it_back() {
        // SAFETY: a test-local token on the host. Releasing a reader that never
        // prepared touches no register (no mask is saved to restore).
        let reader = SectorReader::with_cd(unsafe { Cd::steal() });
        assert_eq!(reader.diagnostics(), 0);
        let _token: Cd = reader.release();
    }

    #[test]
    fn a_reader_fits_a_static_because_the_constructor_is_const() {
        // SAFETY: a test-local token on the host; the static is never used.
        static _READER: SectorReader = SectorReader::with_cd(unsafe { Cd::steal() });
    }

    #[test]
    fn a_second_prepare_keeps_the_callers_mask_not_the_streams() {
        let mut saved = SavedMask::default();
        saved.keep(0x0000_0305); // the caller's mask
        saved.keep(1 << psx_hw::irq::source::VBLANK); // a second prepare's view
        assert_eq!(saved.take(), Some(0x0000_0305));
        assert_eq!(saved.take(), None, "stop restores once");
        saved.keep(0x42);
        assert_eq!(saved.take(), Some(0x42), "a new stream saves afresh");
    }

    #[test]
    fn the_idle_hook_runs_when_set_and_not_after_it_is_removed() {
        use core::sync::atomic::{AtomicU32, Ordering};
        static CALLS: AtomicU32 = AtomicU32::new(0);
        fn count() {
            CALLS.fetch_add(1, Ordering::Relaxed);
        }
        run_idle_hook();
        assert_eq!(CALLS.load(Ordering::Relaxed), 0, "no hook, no call");
        set_idle_hook(Some(count));
        run_idle_hook();
        run_idle_hook();
        assert_eq!(CALLS.load(Ordering::Relaxed), 2);
        set_idle_hook(None);
        run_idle_hook();
        assert_eq!(CALLS.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn the_sector_is_2048_bytes_of_words() {
        assert_eq!(SECTOR_WORDS * 4, 2048);
    }
}
