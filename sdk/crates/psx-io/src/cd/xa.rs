// SPDX-License-Identifier: GPL-2.0-or-later
//! XA-ADPCM music: stream one channel of an interleaved XA file through the
//! drive's own decoder to the SPU's CD input.
//!
//! The encoder side is `psx-audio-cook xa-encode`; `docs/XA-MUSIC.md` has the
//! workflow. A song file holds several songs as interleaved channels (every
//! fourth sector for four 37.8 kHz stereo songs at single speed). With
//! XA-ADPCM and the file/channel filter switched on, the drive hands the
//! sectors of the chosen channel to its decoder and drops the rest; the CPU
//! never sees the audio.
//!
//! # The drive is busy while music plays
//!
//! Music is a read: the drive streams the file continuously, so the CPU
//! cannot read data from the disc meanwhile, not even at the same time at the
//! same speed (the laser follows the file, not the data). Load first, then
//! start the song, or lend the drive for the load with
//! [`Player::with_cd_suspended`] and [`Player::resume`] afterwards (a seek
//! back to where the song was), or stop it and start it again (it restarts
//! from the top). Streaming data and music together needs the data
//! interleaved into the filler slots of the song file, which this player does
//! not do.
//!
//! # Polling
//!
//! The player is poll-driven like [`super::audio`]: call [`Player::poll`]
//! about once per frame. It asks the drive where the head is, and when the
//! head reaches the end of the song file it either restarts the file
//! (looping) or pauses the drive. A restart is a seek, so a loop has an
//! audible gap whose length is the drive's seek time; authoring the loop
//! point into a quiet passage hides it.
//!
//! # Stopping
//!
//! A Pause out of a read completes 1.2 to 3.9 million clocks after the command,
//! several frames. [`Player::stop`] therefore does not wait: it silences the
//! song at the drive's mixer, sends the Pause and returns, and the polls that
//! follow see it through ([`Player::is_stopping`], [`Player::poll_stop`]). A
//! song that ends by itself is stopped the same way. [`Player::stop_and_wait`]
//! is the blocking form, for a boot or a load screen where a data read comes
//! next and nothing is presenting.
//!
//! # On the scene core
//!
//! With the `core-cd` feature every drive command the player waits on (Demute,
//! Setmode, Setfilter, Setloc, ReadS, GetlocP and a blocking Pause) goes
//! through the resident scene core's CD slot (`psx_scene_abi::slot::CD`, op
//! `psx_scene_abi::cd_op::COMMAND`) instead of psx-io's polled command layer,
//! so a program hosted by the core does not link that layer. The register
//! steps that wait on nothing (the non-blocking Pause, the IRQ flag looks,
//! the acknowledges, the IRQ enables, the mixer) stay psx-io's own. The state
//! machine and the public API are the same; the program's link script must
//! define `psx_core_cd` at the slot's address.

use crate::disc_base::shift_lba;
use crate::periph::Cd;
use psx_hw::cd::xa::{END_GUARD_SECTORS, SECTORS_PER_SECOND};
use psx_hw::cd::{
    irq, CMD_PAUSE, CMD_READS, CMD_SETFILTER, MODE_DOUBLE_SPEED, MODE_XA_ADPCM, MODE_XA_FILTER,
};

/// Per-command response spin budget: generous, the drive answers far sooner.
pub const COMMAND_SPINS: u32 = 131_072;
/// Spin budget for a pause to finish (the drive spends up to about a tenth
/// of a second stopping a read).
// The interpreted fake drive never completes a stuck pause. Exercise the
// same timeout transition without spinning through a physical drive budget.
const PAUSE_SPINS: u32 = if cfg!(all(test, miri)) { 64 } else { 2_000_000 };
/// Polls a non-blocking [`Player::stop`] waits for the drive's Pause to complete before the
/// blocking protocol finishes it: one second at a poll a frame, over six times the slowest
/// completion measured on the console (3.9 million clocks).
const STOP_POLLS: u8 = 60;
/// The drive's mixer level at reset: unity.
const MIXER_UNITY: (u8, u8) = (0x80, 0x80);

/// Speed the song file was interleaved for (`psx-audio-cook xa-encode --speed`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DriveSpeed {
    /// 75 sectors per second.
    Single,
    /// 150 sectors per second.
    Double,
}

impl DriveSpeed {
    const fn sectors_per_second(self) -> u32 {
        match self {
            DriveSpeed::Single => SECTORS_PER_SECOND,
            DriveSpeed::Double => 2 * SECTORS_PER_SECOND,
        }
    }

    const fn mode(self) -> u8 {
        let speed = match self {
            DriveSpeed::Single => 0,
            DriveSpeed::Double => MODE_DOUBLE_SPEED,
        };
        MODE_XA_ADPCM | MODE_XA_FILTER | speed
    }
}

/// An interleaved XA file on the disc.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct File {
    lba: u32,
    sector_count: u32,
    number: u8,
    speed: DriveSpeed,
}

impl File {
    /// A file at `lba` (relative to this program's disc image, see
    /// [`crate::disc_base`]) of `sector_count` sectors, including the end
    /// guard `mkisopsx` keeps. `number` and `speed` come from the encoder's
    /// manifest.
    pub const fn new(lba: u32, sector_count: u32, number: u8, speed: DriveSpeed) -> Self {
        Self {
            lba,
            sector_count,
            number,
            speed,
        }
    }

    /// A file from its ISO 9660 directory record: first LBA and size in
    /// bytes (a whole number of 2048-byte sectors for an XA file).
    pub const fn from_directory_entry(
        lba: u32,
        size_bytes: u32,
        number: u8,
        speed: DriveSpeed,
    ) -> Self {
        Self::new(lba, size_bytes / 2048, number, speed)
    }

    /// Channel `channel` of this file as a song.
    pub const fn song(self, channel: u8) -> Song {
        Song {
            file: self,
            channel,
            span: self.span_sector_count(),
        }
    }

    /// Channel `channel` of this file as a song that ends `span_sector_count`
    /// sectors from the top of the file, for a file whose encoder padded it
    /// to its longest song: the player loops or stops there, not at the end
    /// of the file. Clamped to [`span_sector_count`](Self::span_sector_count).
    #[must_use]
    pub const fn song_with_span(self, channel: u8, span_sector_count: u32) -> Song {
        let file_span = self.span_sector_count();
        Song {
            file: self,
            channel,
            span: if span_sector_count < file_span {
                span_sector_count
            } else {
                file_span
            },
        }
    }

    /// Sectors the songs span, without the end guard.
    pub const fn span_sector_count(self) -> u32 {
        self.sector_count.saturating_sub(END_GUARD_SECTORS)
    }
}

/// One channel of an [`File`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Song {
    file: File,
    channel: u8,
    /// Sectors from the top of the file to where this song's audio ends.
    span: u32,
}

/// The step of starting a song that the drive refused.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// Demute did not answer.
    Unmute,
    /// Setmode did not answer.
    SetMode,
    /// Setfilter did not answer.
    SetFilter,
    /// Setloc did not answer.
    Seek,
    /// ReadS did not answer.
    Read,
}

/// The drive refused Pause, as it does during the seek at the start of a
/// read. Keep polling and try again.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct PauseRefused;

/// What [`Player::poll`] saw.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// No song is playing.
    Idle,
    /// A song is playing (or its start is still seeking).
    Playing,
    /// The song reached its end and restarted from the top.
    Looped,
    /// The song reached its end and the drive was paused.
    Finished,
}

/// One reading of the drive head inside the playing song, taken by
/// [`Player::poll`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct HeadSample {
    /// Changes whenever a read starts (a start, a loop or a resume): readings
    /// of different epochs do not belong to one run of the song.
    pub epoch: u32,
    /// Changes with every new reading in the same epoch.
    pub serial: u32,
    /// The sector the head was in, counted from the top of the song file.
    pub sector: u32,
    /// Sectors the drive reads per second at the file's speed (75 or 150).
    pub sectors_per_second: u32,
}

impl HeadSample {
    /// Start of the head's sector, in milliseconds since the top of the file.
    ///
    /// `floor(sector * 1000 / sectors_per_second)`, wrapped to `u32` exactly
    /// as the former `u64` expression was, in 32-bit operations: the sector
    /// splits into whole seconds of sectors and a remainder below
    /// `sectors_per_second`, so the remainder term is at most 150 * 1000.
    pub const fn millis(self) -> u32 {
        let whole = self.sector / self.sectors_per_second;
        let part = self.sector % self.sectors_per_second;
        whole
            .wrapping_mul(1000)
            .wrapping_add(part * 1000 / self.sectors_per_second)
    }

    /// Middle of the head's sector, in milliseconds: the head was somewhere
    /// in the sector, so this is the reading with the least expected error
    /// (half a sector, 6.7 ms at single speed).
    ///
    /// `floor((2 * sector + 1) * 500 / sectors_per_second)`, which is
    /// `floor((sector * 1000 + 500) / sectors_per_second)`, split like
    /// [`Self::millis`] so no product exceeds 32 bits.
    pub const fn centre_millis(self) -> u32 {
        let whole = self.sector / self.sectors_per_second;
        let part = self.sector % self.sectors_per_second;
        whole
            .wrapping_mul(1000)
            .wrapping_add((part * 1000 + 500) / self.sectors_per_second)
    }
}

/// The drive commands the player needs, so the state machine can run against
/// a model on the host.
trait Drive {
    fn unmute(&mut self) -> bool;
    fn set_mode(&mut self, mode: u8) -> bool;
    fn set_filter(&mut self, file: u8, channel: u8) -> bool;
    fn set_target(&mut self, lba: u32) -> bool;
    fn start_streaming(&mut self) -> bool;
    /// Pause the drive and wait for it; `false` if the drive refused (it
    /// does during the seek at the start of a read).
    fn pause(&mut self) -> bool;
    /// Silence the drive's audio mixer and send Pause without waiting for either answer.
    /// Returns the controller's interrupt enable, to give back to [`Self::end_stop`].
    fn begin_stop(&mut self) -> u8;
    /// One look at the controller while a Pause is out: `true` once the drive has stopped.
    /// A Pause the drive refused (the head is mid-seek) is sent again here.
    fn look_pause(&mut self) -> bool;
    /// Give the controller back after [`Self::begin_stop`]: drain what is left, restore the
    /// interrupt enable and the mixer level `(left, right)`.
    fn end_stop(&mut self, saved: u8, volume: (u8, u8));
    /// Absolute LBA the head is reading, if the drive answers.
    fn head_lba(&mut self) -> Option<u32>;
}

// The drive steps. The commands that wait for an answer are psx-io's polled command layer, or,
// with the `core-cd` feature, the resident scene core's command slot (`core_slot`); the register
// steps that wait on nothing are psx-io's in both.
impl Drive for Cd {
    #[cfg(not(feature = "core-cd"))]
    fn unmute(&mut self) -> bool {
        self.try_unmute(COMMAND_SPINS).is_some()
    }
    #[cfg(not(feature = "core-cd"))]
    fn set_mode(&mut self, mode: u8) -> bool {
        self.try_set_mode(mode, COMMAND_SPINS).is_some()
    }
    #[cfg(not(feature = "core-cd"))]
    fn set_filter(&mut self, file: u8, channel: u8) -> bool {
        self.try_command(CMD_SETFILTER, &[file, channel], COMMAND_SPINS)
            .is_some()
    }
    #[cfg(not(feature = "core-cd"))]
    fn set_target(&mut self, lba: u32) -> bool {
        self.try_set_target_lba(lba, COMMAND_SPINS).is_some()
    }
    #[cfg(not(feature = "core-cd"))]
    fn start_streaming(&mut self) -> bool {
        self.try_command(CMD_READS, &[], COMMAND_SPINS).is_some()
    }
    #[cfg(not(feature = "core-cd"))]
    fn pause(&mut self) -> bool {
        self.try_pause_until_complete(PAUSE_SPINS)
    }
    #[cfg(feature = "core-cd")]
    fn unmute(&mut self) -> bool {
        core_slot::command(psx_hw::cd::CMD_DEMUTE, &[])
    }
    #[cfg(feature = "core-cd")]
    fn set_mode(&mut self, mode: u8) -> bool {
        core_slot::command(psx_hw::cd::CMD_SETMODE, &[mode])
    }
    #[cfg(feature = "core-cd")]
    fn set_filter(&mut self, file: u8, channel: u8) -> bool {
        core_slot::command(CMD_SETFILTER, &[file, channel])
    }
    #[cfg(feature = "core-cd")]
    fn set_target(&mut self, lba: u32) -> bool {
        core_slot::command(psx_hw::cd::CMD_SETLOC, &super::lba_to_bcd_msf(lba))
    }
    #[cfg(feature = "core-cd")]
    fn start_streaming(&mut self) -> bool {
        core_slot::command(CMD_READS, &[])
    }
    #[cfg(feature = "core-cd")]
    fn pause(&mut self) -> bool {
        core_slot::pause_until_complete(PAUSE_SPINS)
    }
    #[inline(never)]
    fn begin_stop(&mut self) -> u8 {
        set_mixer(self, (0, 0));
        // A Pause has no parameter, so the parameter FIFO wait cannot fail it.
        let saved = self.dispatch_command(CMD_PAUSE, &[], 0).unwrap_or(0);
        // Sent without the core: it proves the drive stopped again before its own next command.
        #[cfg(feature = "core-cd")]
        core_slot::release();
        saved
    }
    #[inline(never)]
    fn look_pause(&mut self) -> bool {
        match self.irq_flag_value() {
            irq::COMPLETE => return true,
            // Refused: the read carries on; send it again (the first send's enable is kept).
            irq::ERROR => {
                self.begin_stop();
            }
            // The first answer, or a sector of the read: nothing final yet. Drop it and keep
            // the output masked, as it is.
            0 => {}
            _ => self.restore_irq_output(0),
        }
        false
    }
    #[inline(never)]
    fn end_stop(&mut self, saved: u8, volume: (u8, u8)) {
        self.restore_irq_output(saved);
        set_mixer(self, volume);
    }
    #[cfg(not(feature = "core-cd"))]
    #[inline(never)]
    fn head_lba(&mut self) -> Option<u32> {
        let response = self.try_play_position(COMMAND_SPINS)?;
        getlocp_lba(response.bytes())
    }
    #[cfg(feature = "core-cd")]
    #[inline(never)]
    fn head_lba(&mut self) -> Option<u32> {
        core_slot::head_lba()
    }
}

/// The absolute LBA in a GetlocP answer, `None` for a short one or a position in the lead-in.
#[inline(always)]
fn getlocp_lba(response: &[u8]) -> Option<u32> {
    // GetlocP answers eight bytes; the absolute minute, second and frame are bytes 5 to 7,
    // in BCD (`bcd_to_bin` for the byte `v` is `v - 6 * (v >> 4)`).
    let &[_, _, _, _, _, min, sec, frame, ..] = response else {
        return None;
    };
    let bcd = |v: u8| u32::from(v) - 6 * u32::from(v >> 4);
    let frames = (bcd(min) * 60 + bcd(sec)) * 75 + bcd(frame);
    // The drive counts from the start of the lead-in, two seconds before LBA 0.
    frames.checked_sub(150)
}

/// The drive's mixer at `(left, right)`, plain stereo: one body for every caller.
#[inline(never)]
fn set_mixer(cd: &mut Cd, (left, right): (u8, u8)) {
    cd.set_audio_mixer(left, 0, right, 0);
}

#[cfg(feature = "core-cd")]
mod core_slot;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum State {
    Idle,
    /// Asked to start while a stop's Pause is out: `song` and `looping` wait for it to end.
    Queued,
    /// Started; the head has not been seen inside the file yet. The drive
    /// reports its old position until the seek lands, so an end test now
    /// would fire on the previous run's position.
    Seeking,
    Streaming,
}

struct Engine {
    state: State,
    /// Looks left before a non-blocking stop's Pause falls back to the blocking protocol, while
    /// that Pause is out and not seen to complete (`state` is then `Idle` or `Queued`); else 0.
    stopping: u8,
    /// The controller's interrupt enable, given back when the Pause ends.
    stop_irq: u8,
    /// The mixer level [`Player::set_volume`] chose, given back when a stop completes.
    volume: (u8, u8),
    song: Option<Song>,
    looping: bool,
    /// A pause was refused; try again at the next poll.
    pause_pending: bool,
    suspended: bool,
    suspend_pending: bool,
    /// Absolute LBA of the top of the song file.
    start_lba: u32,
    /// Absolute LBA where the song's audio ends (the top plus its span).
    end_lba: u32,
    /// Where the last read was aimed: the top of the file for a start or a
    /// loop, the saved position for a resume.
    target_lba: u32,
    head_lba: u32,
    /// Counts reads started (start, loop, resume): a new epoch means the
    /// head readings before it say nothing about the ones after.
    epoch: u32,
    /// Counts head readings taken while streaming, so a clock can tell a
    /// fresh reading from the one it already used.
    head_serial: u32,
    /// The last position the drive gave, inside the song or not.
    seen_lba: u32,
    /// The last poll saw the head stand still or not answer, for the first time at VBlank
    /// `still_since`: see [`STALLED_VBLANKS`].
    still: bool,
    still_since: u32,
}

/// A song whose head has not moved for this many VBlanks (about four seconds) has stopped for
/// good: a sector the drive could not read ends the read, and an opened lid does too, with no word
/// to a player that only asks for the position. Time and not polls, since every position is a
/// drive command and a program may ask once a second.
const STALLED_VBLANKS: u32 = 240;
/// How far past the last position the song goes on, so that it does not stop at the same sector:
/// a fifth of a second of sound at single speed.
const STALL_SKIP: u32 = 16;

/// The runtime's VBlank count.
#[cfg(target_arch = "mips")]
#[inline(always)]
fn vblank_now() -> u32 {
    extern "C" {
        static __psx_rt_vblank_count: u32;
    }
    // SAFETY: an aligned word of psx-rt's, written only by its VBlank handler; the load cannot tear.
    unsafe { core::ptr::read_volatile(&raw const __psx_rt_vblank_count) }
}
/// Host: no VBlank, so no song ever counts as stopped.
#[cfg(not(target_arch = "mips"))]
fn vblank_now() -> u32 {
    0
}

impl Engine {
    const fn new() -> Self {
        Self {
            state: State::Idle,
            stopping: 0,
            stop_irq: 0,
            volume: MIXER_UNITY,
            song: None,
            looping: false,
            pause_pending: false,
            suspended: false,
            suspend_pending: false,
            start_lba: 0,
            end_lba: 0,
            target_lba: 0,
            head_lba: 0,
            epoch: 0,
            head_serial: 0,
            seen_lba: 0,
            still: false,
            still_since: 0,
        }
    }

    #[inline(never)]
    fn start(&mut self, drive: &mut impl Drive, song: Song, looping: bool) -> Result<(), Error> {
        self.song = Some(song);
        self.looping = looping;
        self.suspended = false;
        self.suspend_pending = false;
        if self.stopping != 0 {
            // The drive is still pausing the last song: the new one waits its turn here.
            self.state = State::Queued;
            self.head_lba = self.start_lba;
            return Ok(());
        }
        self.launch(drive)
    }

    /// Start `self.song`: the drive's setup, then the read. One copy, called by a start and by
    /// the poll that sees a stop complete (a PGO build inlined it into both).
    #[inline(never)]
    fn launch(&mut self, drive: &mut impl Drive) -> Result<(), Error> {
        let Some(song) = self.song else {
            return Ok(());
        };
        let top = shift_lba(song.file.lba);
        let result = Self::setup(drive, song)
            .and_then(|()| self.begin_read_at(drive, top, top, top + song.span));
        if result.is_err() {
            self.state = State::Idle;
            self.song = None;
        }
        result
    }

    /// Demute, then the mode and filter of the song's file: the first steps of a start and of a
    /// resume.
    fn setup(drive: &mut impl Drive, song: Song) -> Result<(), Error> {
        if !drive.unmute() {
            return Err(Error::Unmute);
        }
        if !drive.set_mode(song.file.speed.mode()) {
            return Err(Error::SetMode);
        }
        if !drive.set_filter(song.file.number, song.channel) {
            return Err(Error::SetFilter);
        }
        Ok(())
    }

    /// Seek to `at` (an absolute LBA inside the song file whose top is `top`)
    /// and start streaming.
    #[inline(never)]
    fn begin_read_at(
        &mut self,
        drive: &mut impl Drive,
        top: u32,
        at: u32,
        end: u32,
    ) -> Result<(), Error> {
        if !drive.set_target(at) {
            return Err(Error::Seek);
        }
        if !drive.start_streaming() {
            return Err(Error::Read);
        }
        self.start_lba = top;
        self.end_lba = end;
        self.target_lba = at;
        self.head_lba = at;
        self.pause_pending = false;
        self.still = false;
        self.state = State::Seeking;
        self.epoch = self.epoch.wrapping_add(1);
        Ok(())
    }

    /// Stop and wait for the drive: the non-blocking stop, then its last look, which waits for
    /// the Pause (sending it again when the drive refuses it mid-seek). A song queued behind a
    /// stop already out is dropped, and that stop is waited for too.
    #[inline(never)]
    fn stop(&mut self, drive: &mut impl Drive) {
        self.stop_without_waiting(drive);
        if self.stopping != 0 {
            self.stopping = 1;
            self.poll_stopping(drive);
        }
    }

    /// Silence the song and send Pause without waiting for either answer;
    /// [`Self::poll_stopping`] completes it. A stop while one is out only cancels a song `play`
    /// queued behind it.
    #[inline(never)]
    fn stop_without_waiting(&mut self, drive: &mut impl Drive) {
        if self.state == State::Idle {
            return;
        }
        // While a stop is out `state` is `Idle` or `Queued`, so nothing is reading. A suspended
        // song's drive is paused already; otherwise the head keeps streaming until the Pause
        // lands (1.2 to 3.9 million clocks out of a read), so the song is silenced at the
        // drive's mixer, now.
        let reading = matches!(self.state, State::Seeking | State::Streaming) && !self.suspended;
        self.suspended = false;
        self.suspend_pending = false;
        self.pause_pending = false;
        self.state = State::Idle;
        self.song = None;
        if reading {
            self.stop_irq = drive.begin_stop();
            self.stopping = STOP_POLLS;
        }
    }

    /// One look at a Pause that [`Self::stop_without_waiting`] sent. Once [`STOP_POLLS`] looks
    /// have passed (or `stopping` is set to 1, as the blocking stop does) it waits for the second
    /// answer, then lets the blocking protocol settle a Pause that never completes. Returns true
    /// once the drive is quiet, and any song `play` queued has been started.
    #[inline(never)]
    fn poll_stopping(&mut self, drive: &mut impl Drive) -> bool {
        if self.stopping == 0 {
            return true;
        }
        self.stopping -= 1;
        let late = self.stopping == 0;
        let mut spins = if late { PAUSE_SPINS } else { 1 };
        let mut complete = false;
        while spins != 0 && !complete {
            spins -= 1;
            complete = drive.look_pause();
        }
        if !complete && !late {
            return false;
        }
        drive.end_stop(self.stop_irq, self.volume);
        self.stopping = 0;
        if !complete {
            // INT2 never came: the blocking protocol settles it.
            self.pause_pending = !drive.pause();
        }
        if self.state == State::Queued {
            // A refused start leaves the player idle, which the next poll reports.
            let _ = self.launch(drive);
        }
        true
    }

    /// Suspend the song: the next poll pauses the drive, and a Pause the drive refuses (it does
    /// during the seek that starts a read) is retried by the polls after it. The poll that gets
    /// the Pause accepted also asks the drive where the head is, and [`Self::resume`] continues
    /// from that position, or from the last one a poll saw, or from the seek target when no poll
    /// ever saw the head.
    fn suspend(&mut self, drive: &mut impl Drive) -> bool {
        if !self.poll_stopping(drive) {
            // The drive is not quiet yet; keep polling.
            return false;
        }
        if self.state == State::Idle || self.suspended {
            return true;
        }
        self.suspend_pending = true;
        self.pause_pending = true;
        self.poll(drive, vblank_now());
        self.suspended
    }

    /// Continue a suspended song. Anything may have happened to the drive
    /// since the pause (a data read rewrites the mode, the head sits at the
    /// data), so every setting is sent again, in the order a start sends
    /// them, and the read is aimed at the saved position, not left to wherever
    /// the controller stopped. A refused step leaves the song suspended.
    fn resume(&mut self, drive: &mut impl Drive) -> Result<(), Error> {
        if self.suspended {
            if let Some(song) = self.song {
                Self::setup(drive, song)?;
                let at = if self.state == State::Streaming {
                    self.head_lba
                } else {
                    self.target_lba
                };
                self.begin_read_at(drive, self.start_lba, at, self.end_lba)?;
            }
            self.suspended = false;
        }
        // A refused Pause left the original read active. Cancel its retry
        // without starting another read or changing the pending seek.
        if self.suspend_pending {
            self.suspend_pending = false;
            self.pause_pending = false;
        }
        Ok(())
    }

    #[inline(never)]
    fn poll(&mut self, drive: &mut impl Drive, now: u32) -> Event {
        if !self.poll_stopping(drive) {
            return Event::Idle;
        }
        // A Pause that was refused is tried again: a stop's, or a suspension's, which is
        // settled by the head reading below (the one poll that does read the head of a
        // suspended song).
        let mut settled = false;
        if self.pause_pending {
            self.pause_pending = !drive.pause();
            if !self.pause_pending && self.suspend_pending {
                self.suspend_pending = false;
                self.suspended = true;
                settled = true;
            }
        }
        if self.state == State::Idle {
            return Event::Idle;
        }
        if self.suspend_pending || (self.suspended && !settled) {
            return Event::Playing;
        }
        let end = self.end_lba;
        let mut still = true;
        if let Some(head) = drive.head_lba() {
            if head != self.seen_lba {
                self.seen_lba = head;
                still = false;
            }
            let inside = head < end;
            if self.state == State::Seeking && inside && head >= self.target_lba {
                self.state = State::Streaming;
            }
            if self.state == State::Streaming {
                if inside {
                    self.head_lba = head;
                    self.head_serial = self.head_serial.wrapping_add(1);
                } else if !self.suspended {
                    return self.reach_end(drive);
                }
            }
        }
        if still && self.still {
            if now.wrapping_sub(self.still_since) >= STALLED_VBLANKS && !self.suspended {
                return self.restart_stalled(drive);
            }
        } else {
            self.still = still;
            self.still_since = now;
        }
        Event::Playing
    }

    /// Start the read again a little past where it stopped. A drive that refuses (the lid is
    /// open) is asked again after as long.
    #[cold]
    #[inline(never)]
    fn restart_stalled(&mut self, drive: &mut impl Drive) -> Event {
        self.still = false;
        let at = self.head_lba + STALL_SKIP;
        if at >= self.end_lba {
            return self.reach_end(drive);
        }
        if let Some(song) = self.song {
            let _ = Self::setup(drive, song)
                .and_then(|()| self.begin_read_at(drive, self.start_lba, at, self.end_lba));
        }
        Event::Playing
    }

    fn is_streaming(&self) -> bool {
        self.state == State::Streaming && !self.suspended && !self.suspend_pending
    }

    fn elapsed_millis(&self) -> u32 {
        let Some(song) = self.song else {
            return 0;
        };
        let sectors = self.head_lba.saturating_sub(self.start_lba);
        // `sectors * 1000 / sectors_per_second` (75 or 150) as a division by a constant.
        let thirds = match song.file.speed {
            DriveSpeed::Single => 40,
            DriveSpeed::Double => 20,
        };
        sectors * thirds / 3
    }

    fn head_sample(&self) -> Option<HeadSample> {
        if !self.is_streaming() {
            return None;
        }
        Some(HeadSample {
            epoch: self.epoch,
            serial: self.head_serial,
            sector: self.head_lba.saturating_sub(self.start_lba),
            sectors_per_second: self.song?.file.speed.sectors_per_second(),
        })
    }

    #[inline(never)]
    fn reach_end(&mut self, drive: &mut impl Drive) -> Event {
        // A loop starts the same song again: from the top of its file, to the same end.
        if self.looping
            && self
                .begin_read_at(drive, self.start_lba, self.start_lba, self.end_lba)
                .is_ok()
        {
            return Event::Looped;
        }
        self.stop_without_waiting(drive);
        Event::Finished
    }
}

/// Plays XA-ADPCM songs. Owns the CD token: nothing else drives the
/// controller while a player exists.
pub struct Player {
    cd: Cd,
    engine: Engine,
}

impl Player {
    /// A player with nothing playing. The SPU's CD input must be on and have
    /// a volume (`psx_spu::enable_cd_audio`, `psx_spu::set_cd_volume`), and
    /// the drive's own mixer must pass audio ([`set_volume`](Self::set_volume)).
    pub const fn new(cd: Cd) -> Self {
        Self {
            cd,
            engine: Engine::new(),
        }
    }

    /// Stop, waiting for the drive, and give the token back.
    pub fn release(mut self) -> Cd {
        self.stop_and_wait();
        self.cd
    }

    /// Start `song` from the top (or restart it). With `looping` it
    /// restarts by itself when [`poll`](Self::poll) sees it end. Blocks for
    /// the five drive commands, a few milliseconds on a warm drive.
    pub fn play(&mut self, song: Song, looping: bool) -> Result<(), Error> {
        self.engine.start(&mut self.cd, song, looping)
    }

    /// Stop the song without waiting for the drive: the song is silenced at the drive's mixer
    /// at once, Pause is sent and the call returns. A Pause out of a read completes 1.2 to 3.9
    /// million clocks later on the console, several frames in which a game must keep polling
    /// its pad and presenting, so nothing here waits for it.
    ///
    /// The Pause is completed by [`poll`](Self::poll) (or [`poll_stop`](Self::poll_stop), which
    /// does only that): call one once per frame while [`is_stopping`](Self::is_stopping) holds.
    /// Meanwhile:
    ///
    /// * the player reports [`Event::Idle`] and is not playing;
    /// * a second `stop` is a no-op (it only cancels a song `play` queued);
    /// * [`play`](Self::play) queues its song, returns `Ok`, and the poll that sees the Pause
    ///   complete starts it;
    /// * [`suspend`](Self::suspend) and [`with_cd_suspended`](Self::with_cd_suspended) report
    ///   the drive as not quiet yet;
    /// * anything else that drives the controller (a data read through a token of your own)
    ///   must wait for `is_stopping` to turn false, or call
    ///   [`stop_and_wait`](Self::stop_and_wait) instead of this.
    ///
    /// A song that ends by itself ([`Event::Finished`]) is stopped this way too. A Pause the
    /// drive does not complete within 60 polls is finished by the blocking protocol.
    pub fn stop(&mut self) {
        self.engine.stop_without_waiting(&mut self.cd);
    }

    /// Pause the drive and forget the song, waiting for the drive to settle: the blocking form
    /// of [`stop`](Self::stop), for a boot or a load screen, where a data read follows and
    /// nothing is presenting. Also completes a [`stop`](Self::stop) still pending (dropping a
    /// song `play` queued behind it). A Pause the drive refuses (the head is mid-seek, up to a
    /// third of a second after a start) is sent again until it is accepted and completes.
    pub fn stop_and_wait(&mut self) {
        self.engine.stop(&mut self.cd);
    }

    /// Whether a [`stop`](Self::stop) has been sent and the drive has not yet confirmed it.
    #[must_use]
    pub fn is_stopping(&self) -> bool {
        self.engine.stopping != 0
    }

    /// Look at a pending [`stop`](Self::stop) once, without asking the drive anything else:
    /// the per-frame call for a game that polls [`poll`](Self::poll) only near a song's end.
    /// Returns true while the stop is still pending.
    pub fn poll_stop(&mut self) -> bool {
        !self.engine.poll_stopping(&mut self.cd)
    }

    /// Suspend the current song without releasing the CD token or forgetting
    /// its filter, looping policy or elapsed position. Returns false when the
    /// drive refuses Pause during a seek; keep polling to retry it.
    /// An idle player or an already suspended song returns true.
    pub fn suspend(&mut self) -> bool {
        self.engine.suspend(&mut self.cd)
    }

    /// Continue a suspended song where it stopped. Safe after the drive was
    /// used for something else in between (see
    /// [`with_cd_suspended`](Self::with_cd_suspended)): it sends Demute,
    /// Setmode (XA, filter and the file's speed), Setfilter (the file and
    /// channel) and Setloc to the position the pause left, then ReadS, the
    /// same steps [`play`](Self::play) takes except that it aims at the saved
    /// position and not at the top. Costs a short seek.
    ///
    /// The position is the head at the pause, read back from the drive, so
    /// the music continues within about one sector of where it stopped. A
    /// channel gets one of its sectors every few sectors of the file (every
    /// fourth for four 37.8 kHz stereo songs, 53 ms of sound each), so the
    /// first sector after a resume can repeat or skip up to that much sound.
    /// This is not a sample-exact cursor.
    ///
    /// A refused step returns its [`Error`] and leaves the song suspended for
    /// an explicit retry. Cancels a still-pending suspension; idle and
    /// running players are no-ops.
    pub fn resume(&mut self) -> Result<(), Error> {
        self.engine.resume(&mut self.cd)
    }

    /// Lend the drive to `f` while the song is suspended, for a data read
    /// (a level load) that must not run on top of the music. Suspends the
    /// song first; if the drive refuses the pause (it does during the seek
    /// at the start of a read), `f` is not called and the error says to keep
    /// calling [`poll`](Self::poll) and try again. `f` gets the token and
    /// hands it back with its result. Afterwards call
    /// [`resume`](Self::resume) to continue the song, or [`play`](Self::play)
    /// to start another.
    ///
    /// ```ignore
    /// let loaded = player.with_cd_suspended(|cd| {
    ///     let mut reader = SectorReader::with_cd(cd);
    ///     let ok = load_level(&mut reader);
    ///     (reader.release(), ok)
    /// })?;
    /// player.resume()?;
    /// ```
    pub fn with_cd_suspended<R>(
        &mut self,
        f: impl FnOnce(Cd) -> (Cd, R),
    ) -> Result<R, PauseRefused> {
        if !self.engine.suspend(&mut self.cd) {
            return Err(PauseRefused);
        }
        // SAFETY: a token is a logic guard, not a memory-safety one (see
        // `crate::periph`). The stand-in sits in the player for the length of
        // `f` and nothing can reach it: the player is mutably borrowed.
        let cd = core::mem::replace(&mut self.cd, unsafe { Cd::steal() });
        let (cd, result) = f(cd);
        self.cd = cd;
        Ok(result)
    }

    /// Whether the drive has acknowledged suspension. False while Pause is
    /// still being retried. The retained song still counts as `is_playing`.
    pub fn is_suspended(&self) -> bool {
        self.engine.suspended
    }

    /// Call about once per frame: notices the end of the song and loops or
    /// stops (without waiting for the drive, see [`stop`](Self::stop)), or
    /// retries a pending suspension, or looks at a pending stop and returns
    /// [`Event::Idle`] until the drive confirms it. A suspended song returns
    /// `Event::Playing` without querying or advancing the head.
    pub fn poll(&mut self) -> Event {
        self.engine.poll(&mut self.cd, vblank_now())
    }

    /// Whether a song is started and has not finished (a song queued behind a pending
    /// [`stop`](Self::stop) counts as started).
    pub fn is_playing(&self) -> bool {
        self.engine.state != State::Idle
    }

    /// Whether the head has been seen inside the song file since the last
    /// start, so the audio is flowing and not still seeking.
    pub fn is_streaming(&self) -> bool {
        self.engine.is_streaming()
    }

    /// The song being played.
    pub fn song(&self) -> Option<Song> {
        self.engine.song
    }

    /// Time since the start of the song file at the last poll, in
    /// milliseconds (the head runs a sector or two ahead of the sound). The
    /// value only moves when [`poll`](Self::poll) reads the head; for a time
    /// that advances every frame see [`SongClock`](super::xa_clock::SongClock).
    pub fn elapsed_millis(&self) -> u32 {
        self.engine.elapsed_millis()
    }

    /// The newest head reading, while the song is streaming (`None` while
    /// it seeks, is suspended or is not playing). The input of
    /// [`SongClock`](super::xa_clock::SongClock).
    pub fn head_sample(&self) -> Option<HeadSample> {
        self.engine.head_sample()
    }

    /// Set the level of the drive's audio output (CD-DA too). `0x80` is
    /// unity, `0xFF` about twice that; `(left, right)` feed the left and
    /// right outputs of a stereo song.
    pub fn set_volume(&mut self, left: u8, right: u8) {
        self.engine.volume = (left, right);
        // While a stop is out the mixer stays silent; the stop's end gives the level back.
        if self.engine.stopping == 0 {
            set_mixer(&mut self.cd, (left, right));
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::string::{String, ToString};
    use std::vec::Vec;
    use std::{format, vec};

    #[test]
    fn head_sample_milliseconds_match_the_wide_form() {
        let wide_start =
            |sector: u32, rate: u32| (u64::from(sector) * 1000 / u64::from(rate)) as u32;
        let wide_centre =
            |sector: u32, rate: u32| ((2 * u64::from(sector) + 1) * 500 / u64::from(rate)) as u32;
        let check = |sector: u32, rate: u32| {
            let head = HeadSample {
                epoch: 0,
                serial: 0,
                sector,
                sectors_per_second: rate,
            };
            assert_eq!(
                head.millis(),
                wide_start(sector, rate),
                "{sector} at {rate}"
            );
            assert_eq!(
                head.centre_millis(),
                wide_centre(sector, rate),
                "{sector} at {rate}"
            );
        };
        for rate in [75, 150] {
            // Miri covers every remainder on both sides of the one-second
            // boundary. Native tests sweep the full disc at both rates.
            let sectors = if cfg!(miri) { 2 * rate } else { 400_000 };
            for sector in 0..sectors {
                check(sector, rate);
            }
            for sector in [u32::MAX, u32::MAX - 1, u32::MAX / 2, 1 << 31, (1 << 31) - 1] {
                check(sector, rate);
            }
            let mut state = 0x9e37_79b9u32;
            // Keep both sides of the point where the millisecond count wraps.
            let wrap = ((1u64 << 32) * u64::from(rate) / 1000) as u32;
            for sector in [wrap - 1, wrap, wrap + 1, 399_999] {
                check(sector, rate);
            }
            let cases = if cfg!(miri) { 256 } else { 200_000 };
            for _ in 0..cases {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                check(state, rate);
            }
        }
    }

    #[test]
    fn an_idle_player_owns_the_token_and_hands_it_back() {
        // SAFETY: a test-local token on the host; an idle player sends the
        // drive nothing.
        let player = Player::new(unsafe { Cd::steal() });
        assert!(!player.is_playing());
        let _token: Cd = player.release();
    }

    /// What a look at a pending Pause shows.
    #[derive(Copy, Clone)]
    enum PauseLook {
        /// Nothing final yet.
        Waiting,
        /// The second answer: the drive has stopped.
        Complete,
        /// Refused (the head is mid-seek): the read carries on, the player sends it again.
        Refused,
    }

    /// Records commands; `heads` is what GetlocP answers, one per poll.
    #[derive(Default)]
    struct Fake {
        log: Vec<String>,
        fail_at: Option<&'static str>,
        heads: Vec<Option<u32>>,
        pause_refusals: u32,
        /// What each look at a pending Pause shows, first to last; `Complete` once spent.
        looks: Vec<PauseLook>,
        /// The drive never answers: once `looks` is spent, a look shows `Waiting`.
        stuck: bool,
        /// Count repeated waits without allocating one log entry per spin.
        stuck_looks: u32,
    }

    impl Fake {
        fn step(&mut self, name: &str) -> bool {
            self.log.push(name.to_string());
            self.fail_at
                != Some(match name {
                    n if n.starts_with("unmute") => "unmute",
                    n if n.starts_with("mode") => "mode",
                    n if n.starts_with("filter") => "filter",
                    n if n.starts_with("target") => "target",
                    _ => "read",
                })
        }
    }

    impl Drive for Fake {
        fn unmute(&mut self) -> bool {
            self.step("unmute")
        }
        fn set_mode(&mut self, mode: u8) -> bool {
            self.step(&format!("mode {mode:#04x}"))
        }
        fn set_filter(&mut self, file: u8, channel: u8) -> bool {
            self.step(&format!("filter {file} {channel}"))
        }
        fn set_target(&mut self, lba: u32) -> bool {
            self.step(&format!("target {lba}"))
        }
        fn start_streaming(&mut self) -> bool {
            self.step("read")
        }
        fn pause(&mut self) -> bool {
            self.log.push("pause".into());
            if self.pause_refusals > 0 {
                self.pause_refusals -= 1;
                return false;
            }
            true
        }
        fn begin_stop(&mut self) -> u8 {
            self.log.push("begin_stop".into());
            0x1f
        }
        fn look_pause(&mut self) -> bool {
            if self.stuck && self.looks.is_empty() {
                self.stuck_looks += 1;
                return false;
            }
            self.log.push("look".into());
            let look = if self.looks.is_empty() {
                PauseLook::Complete
            } else {
                self.looks.remove(0)
            };
            if let PauseLook::Refused = look {
                self.log.push("begin_stop".into());
            }
            matches!(look, PauseLook::Complete)
        }
        fn end_stop(&mut self, saved: u8, (left, right): (u8, u8)) {
            self.log
                .push(format!("end_stop {saved:#04x} {left} {right}"));
        }
        fn head_lba(&mut self) -> Option<u32> {
            if self.heads.is_empty() {
                None
            } else {
                self.heads.remove(0)
            }
        }
    }

    /// 100 sectors of songs plus the guard, at LBA 1000.
    fn song(speed: DriveSpeed) -> Song {
        File::new(1000, 100 + END_GUARD_SECTORS, 3, speed).song(2)
    }

    #[test]
    fn suspension_retains_song_and_resumes_without_seek() {
        let mut drive = Fake::default();
        let mut engine = Engine::new();
        let original = song(DriveSpeed::Single);
        engine.start(&mut drive, original, true).unwrap();
        drive.heads = vec![Some(1040)];
        engine.poll(&mut drive, 0);
        let elapsed = engine.elapsed_millis();
        drive.log.clear();
        assert!(engine.suspend(&mut drive));
        assert!(!engine.is_streaming());
        drive.heads = vec![Some(1105)];
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert_eq!(engine.elapsed_millis(), elapsed);
        assert_eq!(
            drive.heads.len(),
            1,
            "suspended polls must not read the head"
        );
        assert!(engine.looping);
        assert_eq!(engine.song, Some(original));
        assert!(engine.suspend(&mut drive));
        engine.resume(&mut drive).unwrap();
        // Every setting again, aimed at the head the pause left (1040), not
        // the top of the file and not wherever the controller happens to be.
        assert_eq!(
            drive.log,
            [
                "pause",
                "unmute",
                "mode 0x48",
                "filter 3 2",
                "target 1040",
                "read"
            ]
        );
        assert_eq!(engine.elapsed_millis(), elapsed);
        assert_eq!(engine.state, State::Seeking);
        drive.heads = vec![Some(1050), Some(1100)];
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert!(engine.is_streaming());
        assert_eq!(engine.poll(&mut drive, 0), Event::Looped);
    }

    #[test]
    fn refused_suspend_retries_without_advancing_or_looping() {
        let mut drive = Fake {
            pause_refusals: 2,
            ..Fake::default()
        };
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Double), true)
            .unwrap();
        drive.log.clear();
        assert!(!engine.suspend(&mut drive));
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert!(!engine.suspended);
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert!(engine.suspended);
        assert_eq!(drive.log, ["pause", "pause", "pause"]);
        engine.resume(&mut drive).unwrap();
        assert_eq!(engine.state, State::Seeking);
        drive.heads = vec![Some(2000), Some(1010)];
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert!(!engine.is_streaming());
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert!(engine.is_streaming());
    }

    #[test]
    fn resume_cancels_refused_pause_without_duplicate_read() {
        let mut drive = Fake {
            pause_refusals: 1,
            ..Fake::default()
        };
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        drive.log.clear();
        assert!(!engine.suspend(&mut drive));
        engine.resume(&mut drive).unwrap();
        engine.poll(&mut drive, 0);
        assert_eq!(drive.log, ["pause"]);
        assert!(!engine.suspend_pending);
    }

    #[test]
    fn refused_resume_keeps_suspension_for_explicit_retry() {
        let mut drive = Fake::default();
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        assert!(engine.suspend(&mut drive));
        drive.fail_at = Some("read");
        assert_eq!(engine.resume(&mut drive), Err(Error::Read));
        assert!(engine.suspended);
        drive.log.clear();
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert!(drive.log.is_empty());
        drive.fail_at = None;
        engine.resume(&mut drive).unwrap();
        assert!(!engine.suspended);
    }

    #[test]
    fn replacement_song_and_stop_cancel_old_suspension() {
        for pending in [false, true] {
            let mut drive = Fake::default();
            let mut engine = Engine::new();
            engine
                .start(&mut drive, song(DriveSpeed::Single), true)
                .unwrap();
            drive.pause_refusals = u32::from(pending);
            engine.suspend(&mut drive);
            let replacement = song(DriveSpeed::Double);
            engine.start(&mut drive, replacement, false).unwrap();
            drive.log.clear();
            engine.resume(&mut drive).unwrap();
            assert_eq!(engine.song, Some(replacement));
            assert!(!engine.looping);
            assert!(drive.log.is_empty());
            engine.suspend(&mut drive);
            engine.stop(&mut drive);
            drive.log.clear();
            engine.resume(&mut drive).unwrap();
            assert_eq!(engine.poll(&mut drive, 0), Event::Idle);
            assert!(engine.song.is_none());
            assert!(drive.log.is_empty());
        }
    }

    #[test]
    fn start_sets_up_the_filter_before_the_read() {
        let mut drive = Fake::default();
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), true)
            .unwrap();
        assert_eq!(
            drive.log,
            ["unmute", "mode 0x48", "filter 3 2", "target 1000", "read"]
        );
        let mut drive = Fake::default();
        engine
            .start(&mut drive, song(DriveSpeed::Double), true)
            .unwrap();
        assert_eq!(drive.log[1], "mode 0xc8");
    }

    #[test]
    fn each_refused_step_is_reported_and_leaves_the_player_idle() {
        for (at, error) in [
            ("unmute", Error::Unmute),
            ("mode", Error::SetMode),
            ("filter", Error::SetFilter),
            ("target", Error::Seek),
            ("read", Error::Read),
        ] {
            let mut drive = Fake {
                fail_at: Some(at),
                ..Fake::default()
            };
            let mut engine = Engine::new();
            let result = engine.start(&mut drive, song(DriveSpeed::Single), false);
            assert_eq!(result, Err(error));
            assert_eq!(engine.poll(&mut drive, 0), Event::Idle);
        }
    }

    #[test]
    fn an_old_head_position_does_not_end_a_fresh_start() {
        let mut drive = Fake::default();
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Double), true)
            .unwrap();
        drive.log.clear();
        // Past the end (where the previous run stopped), then inside the file.
        drive.heads = vec![Some(1105), None, Some(1003), Some(1050)];
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert!(!engine.is_streaming());
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert!(engine.is_streaming());
        assert_eq!(engine.elapsed_millis(), 3 * 1000 / 150);
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert_eq!(engine.elapsed_millis(), 50 * 1000 / 150);
        assert!(
            drive.log.is_empty(),
            "no command beyond GetlocP: {:?}",
            drive.log
        );
    }

    #[test]
    fn a_loop_restarts_at_the_top_and_waits_for_the_head_again() {
        let mut drive = Fake::default();
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), true)
            .unwrap();
        drive.log.clear();
        drive.heads = vec![Some(1010), Some(1100), Some(1103), Some(1020)];
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert_eq!(engine.poll(&mut drive, 0), Event::Looped);
        assert_eq!(drive.log, ["target 1000", "read"]);
        // The drive still reports the guard region until the seek lands.
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert_eq!(drive.log.len(), 2);
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert!(engine.is_streaming());
    }

    #[test]
    fn a_one_shot_pauses_at_the_end_and_goes_idle() {
        let mut drive = Fake::default();
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        drive.log.clear();
        drive.heads = vec![Some(1099), Some(1101)];
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert_eq!(engine.poll(&mut drive, 0), Event::Finished);
        // The Pause is sent and not waited for.
        assert_eq!(drive.log, ["begin_stop"]);
        assert_ne!(engine.stopping, 0);
        drive.log.clear();
        assert_eq!(engine.poll(&mut drive, 0), Event::Idle);
        assert_eq!(drive.log, ["look", "end_stop 0x1f 128 128"]);
        assert_eq!(engine.stopping, 0);
    }

    #[test]
    fn stop_pauses_only_a_running_player() {
        let mut drive = Fake::default();
        let mut engine = Engine::new();
        engine.stop(&mut drive);
        assert!(drive.log.is_empty());
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        drive.log.clear();
        engine.stop(&mut drive);
        assert_eq!(drive.log, ["begin_stop", "look", "end_stop 0x1f 128 128"]);
        assert_eq!(engine.poll(&mut drive, 0), Event::Idle);
        assert_eq!(drive.log.len(), 3);
    }

    #[test]
    fn a_stop_on_an_idle_player_keeps_a_refused_pause_retry() {
        let mut drive = Fake {
            stuck: true,
            // The fallback's Pause and the retry the same poll makes.
            pause_refusals: 2,
            ..Fake::default()
        };
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        engine.stop_without_waiting(&mut drive);
        for _ in 0..STOP_POLLS {
            engine.poll(&mut drive, 0);
        }
        assert!(engine.pause_pending, "the fallback Pause was refused");
        engine.stop_without_waiting(&mut drive);
        assert!(engine.pause_pending, "the retry of the refused Pause stays");
        drive.log.clear();
        assert_eq!(engine.poll(&mut drive, 0), Event::Idle);
        assert_eq!(drive.log, ["pause"]);
    }

    #[test]
    fn the_blocking_stop_waits_out_a_refused_pause() {
        let mut drive = Fake {
            looks: vec![PauseLook::Refused, PauseLook::Refused, PauseLook::Waiting],
            ..Fake::default()
        };
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        drive.log.clear();
        engine.stop(&mut drive);
        assert_eq!(
            drive.log,
            [
                "begin_stop",
                "look",
                "begin_stop",
                "look",
                "begin_stop",
                "look",
                "look",
                "end_stop 0x1f 128 128"
            ]
        );
        assert_eq!(engine.stopping, 0);
        assert!(!engine.pause_pending);
        assert_eq!(engine.poll(&mut drive, 0), Event::Idle);
        assert_eq!(drive.log.len(), 8);
    }

    #[test]
    fn starting_a_song_cancels_a_pending_pause() {
        let mut drive = Fake {
            pause_refusals: 5,
            ..Fake::default()
        };
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        engine.stop(&mut drive);
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        drive.log.clear();
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert!(drive.log.is_empty());
    }

    /// Poll every `step` VBlanks from `from` until the drive is asked to read again, for at most
    /// a minute: the VBlank of that poll.
    fn restarted_at(engine: &mut Engine, drive: &mut Fake, from: u32, step: u32) -> Option<u32> {
        drive.log.clear();
        let mut now = from;
        while now.wrapping_sub(from) < 3600 {
            let _ = engine.poll(drive, now);
            if drive.log.iter().any(|l| l.starts_with("target")) {
                return Some(now.wrapping_sub(from));
            }
            now = now.wrapping_add(step);
        }
        None
    }

    #[test]
    fn a_song_that_stands_still_goes_on_past_the_bad_sector_however_seldom_it_is_polled() {
        // The last start is a counter about to wrap.
        for (step, from) in [
            (1, 500),
            (2, 500),
            (6, 500),
            (60, 500),
            (60, u32::MAX - 100),
        ] {
            let mut engine = Engine::new();
            let mut drive = Fake::default();
            engine
                .start(&mut drive, song(DriveSpeed::Single), false)
                .unwrap();
            let top = engine.start_lba;
            drive.heads = vec![Some(top + 5)];
            engine.poll(&mut drive, from.wrapping_sub(step));
            assert!(engine.is_streaming());
            // The read has ended: the same position, then no answer at all.
            drive.heads = vec![Some(top + 5); 3];
            let epoch = engine.epoch;
            let took = restarted_at(&mut engine, &mut drive, from, step);
            assert_eq!(took, Some(STALLED_VBLANKS), "a poll every {step}");
            let target = format!("target {}", top + 5 + STALL_SKIP);
            assert!(drive.log.contains(&target));
            assert_eq!(drive.log.last().unwrap(), "read");
            assert_ne!(engine.epoch, epoch);
            // An open lid refuses the start: the player asks again, no sooner than before.
            drive.fail_at = Some("target");
            let from = from.wrapping_add(1000);
            let took = restarted_at(&mut engine, &mut drive, from, step);
            assert_eq!(took, Some(STALLED_VBLANKS));
            let from = from.wrapping_add(1000);
            drive.fail_at = None;
            assert!(restarted_at(&mut engine, &mut drive, from, step).is_some());
            assert_eq!(drive.log.last().unwrap(), "read");
        }
    }

    #[test]
    fn a_head_that_moves_between_rare_polls_is_no_stall() {
        let mut engine = Engine::new();
        let mut drive = Fake::default();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        let top = engine.start_lba;
        // Ten seconds between polls, one of them without an answer.
        for (i, head) in [Some(top), Some(top + 9), None, Some(top + 20)]
            .into_iter()
            .enumerate()
        {
            drive.heads = vec![head];
            drive.log.clear();
            assert_eq!(engine.poll(&mut drive, 600 * i as u32), Event::Playing);
            assert!(!drive.log.iter().any(|l| l.starts_with("target")));
        }
    }

    #[test]
    fn a_stall_at_the_end_of_a_song_ends_it() {
        let mut engine = Engine::new();
        let mut drive = Fake::default();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        drive.heads = vec![Some(engine.end_lba - 2)];
        engine.poll(&mut drive, 0);
        assert_eq!(engine.poll(&mut drive, 1), Event::Playing);
        let last = engine.poll(&mut drive, 1 + STALLED_VBLANKS);
        assert_eq!(last, Event::Finished);
    }

    #[test]
    fn a_suspended_song_never_counts_as_stalled() {
        let mut engine = Engine::new();
        let mut drive = Fake::default();
        engine
            .start(&mut drive, song(DriveSpeed::Single), true)
            .unwrap();
        assert!(engine.suspend(&mut drive));
        drive.log.clear();
        for now in 0..1000 {
            engine.poll(&mut drive, now);
        }
        assert!(drive.log.is_empty());
    }

    #[test]
    fn a_failed_loop_restart_finishes_the_song() {
        let mut drive = Fake::default();
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), true)
            .unwrap();
        drive.heads = vec![Some(1010), Some(1100)];
        drive.fail_at = Some("target");
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert_eq!(engine.poll(&mut drive, 0), Event::Finished);
        assert_eq!(drive.log.last().unwrap(), "begin_stop");
    }

    /// A stopping song's Pause: sent once, never waited for, completed by the polls.
    #[test]
    fn a_stop_silences_at_once_and_completes_over_the_polls() {
        let mut drive = Fake {
            looks: vec![PauseLook::Waiting, PauseLook::Waiting],
            ..Fake::default()
        };
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        drive.log.clear();
        engine.stop_without_waiting(&mut drive);
        assert_eq!(drive.log, ["begin_stop"]);
        assert_ne!(engine.stopping, 0);
        assert!(!engine.is_streaming());
        // Two looks show nothing final: the player reports idle, no command is sent.
        assert_eq!(engine.poll(&mut drive, 0), Event::Idle);
        assert_eq!(engine.poll(&mut drive, 0), Event::Idle);
        assert_eq!(drive.log, ["begin_stop", "look", "look"]);
        assert_ne!(engine.stopping, 0);
        // The third shows the second answer: the controller is handed back, the mixer too.
        assert_eq!(engine.poll(&mut drive, 0), Event::Idle);
        assert_eq!(&drive.log[3..], ["look", "end_stop 0x1f 128 128"]);
        assert_eq!(engine.stopping, 0);
    }

    #[test]
    fn a_second_stop_while_one_is_pending_sends_nothing() {
        let mut drive = Fake::default();
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        engine.stop_without_waiting(&mut drive);
        drive.log.clear();
        engine.stop_without_waiting(&mut drive);
        assert!(drive.log.is_empty());
    }

    #[test]
    fn a_song_started_while_stopping_waits_in_the_state_machine() {
        let mut drive = Fake {
            looks: vec![PauseLook::Waiting],
            ..Fake::default()
        };
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        engine.stop_without_waiting(&mut drive);
        drive.log.clear();
        engine
            .start(&mut drive, song(DriveSpeed::Double), true)
            .unwrap();
        assert!(drive.log.is_empty(), "queued, nothing sent");
        assert_eq!(engine.state, State::Queued);
        assert_eq!(engine.poll(&mut drive, 0), Event::Idle);
        assert!(drive.log.len() == 1 && drive.log[0] == "look");
        // The Pause completes: the song starts in the same poll.
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert_eq!(
            &drive.log[1..],
            [
                "look",
                "end_stop 0x1f 128 128",
                "unmute",
                "mode 0xc8",
                "filter 3 2",
                "target 1000",
                "read"
            ]
        );
        assert!(engine.looping);
        assert_ne!(engine.state, State::Queued);
    }

    #[test]
    fn a_stop_cancels_a_song_queued_behind_a_stop() {
        let mut drive = Fake {
            looks: vec![PauseLook::Waiting],
            ..Fake::default()
        };
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        engine.stop_without_waiting(&mut drive);
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        engine.stop_without_waiting(&mut drive);
        assert_ne!(engine.state, State::Queued);
        drive.log.clear();
        assert_eq!(engine.poll(&mut drive, 0), Event::Idle);
        assert_eq!(engine.poll(&mut drive, 0), Event::Idle);
        assert_eq!(drive.log.last().unwrap(), "end_stop 0x1f 128 128");
        assert_eq!(engine.state, State::Idle);
    }

    #[test]
    fn a_refused_stopping_pause_is_sent_again() {
        let mut drive = Fake {
            looks: vec![PauseLook::Refused, PauseLook::Waiting, PauseLook::Complete],
            ..Fake::default()
        };
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        engine.stop_without_waiting(&mut drive);
        drive.log.clear();
        assert_eq!(engine.poll(&mut drive, 0), Event::Idle);
        // Sent again with the controller's enable kept, not handed back and taken again.
        assert_eq!(drive.log, ["look", "begin_stop"]);
        assert_eq!(engine.poll(&mut drive, 0), Event::Idle);
        assert_eq!(engine.poll(&mut drive, 0), Event::Idle);
        assert_eq!(engine.stopping, 0);
    }

    #[test]
    fn a_pause_that_never_completes_falls_back_to_the_blocking_protocol() {
        let mut drive = Fake {
            stuck: true,
            ..Fake::default()
        };
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        engine.stop_without_waiting(&mut drive);
        for _ in 1..STOP_POLLS {
            assert_eq!(engine.poll(&mut drive, 0), Event::Idle);
            assert_ne!(engine.stopping, 0);
        }
        drive.log.clear();
        assert_eq!(engine.poll(&mut drive, 0), Event::Idle);
        assert_eq!(engine.stopping, 0);
        // One look per poll, then exactly the final spin budget before
        // returning the controller and issuing a blocking Pause.
        assert_eq!(drive.stuck_looks, u32::from(STOP_POLLS - 1) + PAUSE_SPINS);
        assert_eq!(drive.log, ["end_stop 0x1f 128 128", "pause"]);
        assert!(!engine.pause_pending);
    }

    #[test]
    fn the_blocking_stop_finishes_a_pending_stop_and_drops_the_queued_song() {
        let mut drive = Fake {
            looks: vec![PauseLook::Waiting],
            ..Fake::default()
        };
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        engine.stop_without_waiting(&mut drive);
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        drive.log.clear();
        engine.stop(&mut drive);
        assert_eq!(engine.stopping, 0);
        assert_eq!(engine.state, State::Idle);
        assert_eq!(drive.log, ["look", "look", "end_stop 0x1f 128 128"]);
    }

    #[test]
    fn a_suspended_song_stops_without_a_pause() {
        let mut drive = Fake::default();
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        assert!(engine.suspend(&mut drive));
        drive.log.clear();
        engine.stop_without_waiting(&mut drive);
        assert!(drive.log.is_empty());
        assert_eq!(engine.state, State::Idle);
    }

    #[test]
    fn suspension_waits_for_a_pending_stop() {
        let mut drive = Fake {
            looks: vec![PauseLook::Waiting],
            ..Fake::default()
        };
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        engine.stop_without_waiting(&mut drive);
        assert!(!engine.suspend(&mut drive));
        assert!(engine.suspend(&mut drive));
    }

    /// The head the drive reports after the pause wins over a poll that is
    /// long out of date; without an answer the last poll does; a song that
    /// never got past the seek resumes at its seek target.
    #[test]
    fn resume_aims_at_the_best_position_known() {
        // The pause-time reading beats a stale poll.
        let mut drive = Fake::default();
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        drive.heads = vec![Some(1010)];
        engine.poll(&mut drive, 0);
        drive.heads = vec![Some(1070)];
        assert!(engine.suspend(&mut drive));
        drive.log.clear();
        engine.resume(&mut drive).unwrap();
        assert_eq!(drive.log.last().unwrap(), "read");
        assert_eq!(drive.log[drive.log.len() - 2], "target 1070");
        assert_eq!(engine.elapsed_millis(), 70 * 1000 / 75);

        // No answer after the pause: the last poll.
        let mut drive = Fake::default();
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        drive.heads = vec![Some(1010)];
        engine.poll(&mut drive, 0);
        assert!(engine.suspend(&mut drive));
        drive.log.clear();
        engine.resume(&mut drive).unwrap();
        assert!(drive.log.contains(&"target 1010".to_string()));

        // Never seen streaming and no answer: the seek target (the top). A
        // reading outside the file (the old position) is not believed.
        let mut drive = Fake::default();
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Single), false)
            .unwrap();
        drive.heads = vec![Some(9000)];
        assert!(engine.suspend(&mut drive));
        drive.log.clear();
        engine.resume(&mut drive).unwrap();
        assert!(drive.log.contains(&"target 1000".to_string()));
        assert_eq!(engine.state, State::Seeking);
    }

    /// The data read that motivated the rework: a reader leaves the mode with
    /// no XA bits, the filter maybe elsewhere and the head at the data. The
    /// resume must send all of it again, in the order a start does, aimed at
    /// the song, and the first stale head readings must not look like music.
    #[test]
    fn resume_after_a_data_read_restores_mode_filter_and_position() {
        let mut drive = Fake::default();
        let mut engine = Engine::new();
        engine
            .start(&mut drive, song(DriveSpeed::Double), true)
            .unwrap();
        drive.heads = vec![Some(1030)];
        engine.poll(&mut drive, 0);
        assert!(engine.suspend(&mut drive));
        // ... a data read happens here; the fake does not model it ...
        drive.log.clear();
        engine.resume(&mut drive).unwrap();
        assert_eq!(
            drive.log,
            ["unmute", "mode 0xc8", "filter 3 2", "target 1030", "read"]
        );
        // The head is still at the data (LBA 300), then lands on the song.
        drive.heads = vec![Some(300), Some(1031)];
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert!(!engine.is_streaming());
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert!(engine.is_streaming());
        assert_eq!(engine.elapsed_millis(), 31 * 1000 / 150);
    }

    #[test]
    fn each_refused_resume_step_is_reported_and_keeps_the_suspension() {
        for (at, error) in [
            ("unmute", Error::Unmute),
            ("mode", Error::SetMode),
            ("filter", Error::SetFilter),
            ("target", Error::Seek),
            ("read", Error::Read),
        ] {
            let mut drive = Fake::default();
            let mut engine = Engine::new();
            engine
                .start(&mut drive, song(DriveSpeed::Single), false)
                .unwrap();
            assert!(engine.suspend(&mut drive));
            drive.fail_at = Some(at);
            assert_eq!(engine.resume(&mut drive), Err(error), "{at}");
            assert!(engine.suspended, "{at}");
            drive.fail_at = None;
            engine.resume(&mut drive).unwrap();
            assert!(!engine.suspended);
        }
    }

    #[test]
    fn the_epoch_changes_with_every_read_and_the_serial_with_every_reading() {
        let mut drive = Fake::default();
        let mut engine = Engine::new();
        let looped = song(DriveSpeed::Single);
        engine.start(&mut drive, looped, true).unwrap();
        assert!(engine.head_sample().is_none(), "not streaming yet");
        let first = engine.epoch;
        drive.heads = vec![Some(1010), Some(1020)];
        engine.poll(&mut drive, 0);
        let a = engine.head_sample().unwrap();
        engine.poll(&mut drive, 0);
        let b = engine.head_sample().unwrap();
        assert_eq!((a.epoch, b.epoch), (first, first));
        assert_ne!(a.serial, b.serial);
        assert_eq!((a.sector, b.sector), (10, 20));
        assert_eq!(b.sectors_per_second, 75);
        // A loop, a resume and a restart each start a new epoch, and a
        // suspended song has no sample.
        drive.heads = vec![Some(1100)];
        assert_eq!(engine.poll(&mut drive, 0), Event::Looped);
        assert_ne!(engine.epoch, first);
        let looped_epoch = engine.epoch;
        assert!(engine.suspend(&mut drive));
        assert!(engine.head_sample().is_none());
        engine.resume(&mut drive).unwrap();
        assert_ne!(engine.epoch, looped_epoch);
    }

    #[test]
    fn the_drive_lent_for_a_read_comes_back_and_the_song_resumes() {
        // SAFETY: a test-local token on the host; the closure sends nothing.
        let mut player = Player::new(unsafe { Cd::steal() });
        // Idle: lending still works, nothing to suspend.
        let seen = player.with_cd_suspended(|cd| (cd, 7)).unwrap();
        assert_eq!(seen, 7);
        assert!(!player.is_suspended());
    }

    #[test]
    fn a_song_with_its_own_span_loops_at_its_own_end() {
        let mut drive = Fake::default();
        let mut engine = Engine::new();
        // 100 sectors of file span, this song's audio ends at 40.
        let short =
            File::new(1000, 100 + END_GUARD_SECTORS, 3, DriveSpeed::Single).song_with_span(2, 40);
        engine.start(&mut drive, short, true).unwrap();
        drive.heads = vec![Some(1010), Some(1039), Some(1040)];
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        assert_eq!(engine.poll(&mut drive, 0), Event::Looped);
        // The same song through `song` runs to the file's end instead.
        let whole = File::new(1000, 100 + END_GUARD_SECTORS, 3, DriveSpeed::Single).song(2);
        engine.start(&mut drive, whole, true).unwrap();
        drive.heads = vec![Some(1010), Some(1040), Some(1099), Some(1100)];
        for _ in 0..3 {
            assert_eq!(engine.poll(&mut drive, 0), Event::Playing);
        }
        assert_eq!(engine.poll(&mut drive, 0), Event::Looped);
    }

    #[test]
    fn a_span_is_clamped_to_the_file() {
        let file = File::new(0, 100 + END_GUARD_SECTORS, 1, DriveSpeed::Single);
        assert_eq!(file.song_with_span(0, 5000), file.song(0));
        assert_eq!(file.song_with_span(0, 100), file.song(0));
        assert_ne!(file.song_with_span(0, 99), file.song(0));
    }

    #[test]
    fn the_file_span_excludes_the_guard() {
        let file = File::from_directory_entry(7, 2048 * 116, 1, DriveSpeed::Single);
        assert_eq!(file.span_sector_count(), 100);
        assert_eq!(
            File::new(0, 4, 0, DriveSpeed::Double).span_sector_count(),
            0
        );
    }
}
