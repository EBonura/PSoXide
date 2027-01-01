//! Sequenced music for the PS1 SPU.
//!
//! `psx-seq` plays songs written in the bytecode that Nintendo 64 games such
//! as Ocarina of Time use for their music: one *sequence* script starts up to
//! sixteen *channel* scripts, each channel starts up to four *layer* scripts,
//! and the layers hold the notes. Scripts branch, loop, call, read and write
//! IO ports the game also reads and writes, and so can follow the player:
//! mute a channel, change the tune with the time of day, fade a part in with
//! distance. That interactivity is why the bytecode runs at play time instead
//! of being flattened to a list of notes.
//!
//! The engine is `no_std`, has no heap, no floating point and no 64-bit
//! arithmetic. Sound goes out through [`psx_sfx::hw::Hw`], the same seam the
//! sound-effect mixer uses, so on a host a `Recorder` captures every register
//! write in order.
//!
//! # Time
//!
//! The engine advances in *updates* at [`UPDATE_HZ`] (180 per second). The
//! caller owns the clock: [`Sequencer::pump`] takes the number of updates
//! that have elapsed on whatever clock it has (a timer interrupt, the
//! HBlank counter polled from a wait loop) and runs the ones that are due.
//! After a long stall it runs at most [`MAX_CATCH_UP`] and drops the rest, so
//! a slow frame sounds like a gap in the music, not a stampede of notes.
//!
//! # Fixed point
//!
//! Gains are Q15 (32768 = 1.0), pitch multipliers Q16 (65536 = 1.0), the
//! envelope Q24. The original squares most volume terms (note velocity,
//! channel volume, envelope level); that curve is kept because it is what
//! shapes the dynamics.
//!
//! # Example
//!
//! A one-channel song (a hand-assembled sequence: `initchan`, `ldchan`,
//! `tempo`, `vol`, then a channel that picks instrument 0, plays a note on
//! layer 0 and ends) over an empty bank plays no sound but runs without error:
//!
//! ```
//! use psx_seq::Sequencer;
//! use psx_sfx::hw::Recorder;
//!
//! let mut hw = Recorder::<64>::new();
//! let mut seq: Sequencer<'_, 1, 4> = Sequencer::new(0b1111);
//! seq.update(&mut hw);
//! assert!(hw.events().is_empty());
//! ```

#![cfg_attr(not(test), no_std)]
#![warn(missing_docs)]
// The engine functions are marked `#[optimize(size)]`: at full speed LLVM inlined them into one
// 28.8 KB `update` for OoT; size-optimised it is 3.6 KB smaller and the average update costs 0.9%
// fewer cycles (hello-seq, 14 voices).
//
// The deepest call chain is the script interpreter (`update` > `process_sequence` > `process_layer` >
// `layer_alloc` > `alloc_note` > `init_for_layer`), and a game may run `update` from an interrupt on a
// small stack (psx-rt's dispatcher gives a handler 400 bytes: a game's music pump). Inlined into `update` the
// whole chain was one 328-byte frame plus a 136-byte `init_for_layer`; the stages the chain passes through are
// `#[inline(never)]` so each has a frame of its own, and the by-value copies of `Layer`, `Note`, `Adsr`
// and `Instrument` that sat in those frames are borrows or single fields. Keep new per-stage code out
// of the frames on that chain, and check a change with `stack-guard --root <the caller> --budget 400`.
#![feature(optimize_attribute)]

mod engine;
pub mod format;
mod live;
mod note;
mod script;
pub mod tables;
mod types;

pub use live::NoteHandle;
pub use types::{CHANNELS, IO_NONE, IO_PORTS, LAYERS};

use format::{Bank, FormatError, SongHeader, NONE16};
use psx_sfx::hw::Hw;
use types::*;

/// Updates per second.
pub const UPDATE_HZ: u32 = 180;

/// Largest number of updates [`Sequencer::pump`] runs in one call.
pub const MAX_CATCH_UP: u32 = 12;

/// Tempo accumulator ceiling: updates per minute. A player at `bpm` runs
/// `bpm * 48 / 60` script ticks per second.
pub(crate) const MAX_TEMPO: u16 = (UPDATE_HZ * 60) as u16;

/// Why a song would not start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartError {
    /// No bank is loaded.
    NoBank,
    /// The song container is malformed.
    BadSong(FormatError),
    /// There is no such player.
    NoSuchPlayer,
}

/// The sequencer: `P` players sharing `N` voices.
///
/// Players are independent songs (background music, a fanfare over it, an
/// overlay); each has its own tempo, IO ports and fade, and they compete for
/// the same `N` voices by note priority.
pub struct Sequencer<'a, const P: usize, const N: usize> {
    pub(crate) players: [Player; P],
    pub(crate) codes: [&'a mut [u8]; P],
    pub(crate) notes: [Note; N],
    pub(crate) voice_of: [u8; N],
    pub(crate) bank: Option<Bank<'a>>,
    pub(crate) spu_base: u32,
    pub(crate) master_q12: u16,
    pub(crate) rng: u32,
    pub(crate) order: u32,
    pub(crate) pos_min: i32,
    pub(crate) pos_max: i32,
    pub(crate) unsupported: u32,
    clock: Option<u32>,
}

impl<'a, const P: usize, const N: usize> Sequencer<'a, P, N> {
    /// A sequencer over the voices set in `voice_mask`, which must have
    /// exactly `N` bits set.
    ///
    /// The sequencer is several kilobytes: a game that keeps one in a
    /// `static` should build it in place with [`Sequencer::init_at`] and not
    /// pass this return value through its stack.
    ///
    /// # Panics
    ///
    /// If `voice_mask` does not have `N` bits set.
    pub fn new(voice_mask: u32) -> Self {
        let mut slot = core::mem::MaybeUninit::<Self>::uninit();
        // SAFETY: `init_at` writes every field of the sequencer it is given.
        unsafe {
            Self::init_at(slot.as_mut_ptr(), voice_mask);
            slot.assume_init()
        }
    }

    /// Build a sequencer over the voices set in `voice_mask` (exactly `N`
    /// bits) directly in `slot`, field by field, without a copy of it on the
    /// stack.
    ///
    /// # Safety
    ///
    /// `slot` must be valid for writes of a `Sequencer` and aligned for one;
    /// whatever it held is overwritten without being read or dropped.
    ///
    /// # Panics
    ///
    /// If `voice_mask` does not have `N` bits set.
    pub unsafe fn init_at(slot: *mut Self, voice_mask: u32) {
        use core::ptr::addr_of_mut;
        assert_eq!(
            voice_mask.count_ones() as usize,
            N,
            "voice mask must have N bits"
        );
        // SAFETY: the caller guarantees `slot` is valid and aligned; every field is written once
        // through a raw place, without forming a reference to the uninitialised sequencer.
        unsafe {
            let mut k = 0;
            for v in 0..24u8 {
                if voice_mask & (1 << v) != 0 {
                    addr_of_mut!((*slot).voice_of[k]).write(v);
                    k += 1;
                }
            }
            for p in 0..P {
                Player::init_at(addr_of_mut!((*slot).players[p]));
                (*slot).players[p].enabled = false;
                addr_of_mut!((*slot).codes[p]).write(<&mut [u8]>::default());
            }
            for n in 0..N {
                addr_of_mut!((*slot).notes[n]).write(Note::INIT);
            }
            addr_of_mut!((*slot).bank).write(None);
            addr_of_mut!((*slot).spu_base).write(0);
            addr_of_mut!((*slot).master_q12).write(4096);
            addr_of_mut!((*slot).rng).write(0x1234_5678);
            addr_of_mut!((*slot).order).write(0);
            addr_of_mut!((*slot).pos_min).write(0);
            addr_of_mut!((*slot).pos_max).write(0);
            addr_of_mut!((*slot).unsupported).write(0);
            addr_of_mut!((*slot).clock).write(None);
        }
    }

    /// Use `bank` for instruments. `spu_base` is where its ADPCM region was
    /// uploaded in SPU RAM.
    pub fn set_bank(&mut self, bank: Bank<'a>, spu_base: u32) {
        self.bank = Some(bank);
        self.spu_base = spu_base;
    }

    /// The font index in the bank whose id is `id`.
    pub(crate) fn font_index(&self, id: u8) -> Option<u8> {
        self.bank?.font_index(id)
    }

    /// Start `song` on `player`. `song` is the whole container as loaded;
    /// songs that patch themselves need it in RAM.
    pub fn start(&mut self, player: usize, song: &'a mut [u8]) -> Result<(), StartError> {
        if player >= P {
            return Err(StartError::NoSuchPlayer);
        }
        if self.bank.is_none() {
            return Err(StartError::NoBank);
        }
        let header = SongHeader::parse(song).map_err(StartError::BadSong)?;
        self.disable_player(player);
        let code = header.code_mut(song);
        self.codes[player] = code;
        let n_fonts = header.n_fonts;
        let fonts = header.font_ids;
        let last = fonts[n_fonts.saturating_sub(1) as usize];
        let default_font = if n_fonts > 0 {
            self.font_index(last).unwrap_or(NONE8)
        } else {
            NONE8
        };
        // SAFETY: the slot is a valid, aligned `Player` owned by `self`; `init_at` overwrites it
        // without reading it. Built in place: a `Player` is seven kilobytes, and a copy of it on
        // the stack costs the caller that much for the whole call.
        unsafe { Player::init_at(&raw mut self.players[player]) };
        let pl = &mut self.players[player];
        pl.n_fonts = n_fonts;
        pl.fonts = fonts;
        pl.default_font = default_font;
        pl.enabled = true;
        pl.state = 1;
        for c in 0..CHANNELS {
            self.players[player].channels[c].font = default_font;
            // notes of the last song may still ring, and follow the channel's targets
            self.wake_vibrato(player, c);
        }
        Ok(())
    }

    /// Stop `player`, fading its volume to nothing over `fade_updates`
    /// updates first (0 stops now; held notes release at their own rate).
    pub fn stop(&mut self, player: usize, fade_updates: u16) {
        if player >= P || !self.players[player].enabled {
            return;
        }
        if fade_updates == 0 {
            self.disable_player(player);
            return;
        }
        let pl = &mut self.players[player];
        pl.fade_timer = fade_updates;
        pl.state = 2;
        pl.fade_vel_q24 = -pl.fade_q24 / fade_updates as i32;
    }

    /// Is `player` still running its song?
    pub fn is_playing(&self, player: usize) -> bool {
        player < P && self.players[player].enabled
    }

    /// Voices that are not free.
    pub fn voices_in_use(&self) -> u32 {
        self.notes
            .iter()
            .filter(|n| n.list != NoteList::Disabled)
            .count() as u32
    }

    /// Opcodes met so far that this engine does not implement.
    pub fn unsupported_ops(&self) -> u32 {
        self.unsupported
    }

    /// Write a sequence-level IO port (what `ldio` in the song reads).
    pub fn set_player_io(&mut self, player: usize, port: usize, value: u8) {
        if player < P && port < IO_PORTS {
            self.players[player].io[port] = value;
        }
    }

    /// Read back a sequence-level IO port (what `stio` in the song wrote).
    pub fn player_io(&self, player: usize, port: usize) -> Option<u8> {
        let v = *self.players.get(player)?.io.get(port)?;
        (v != IO_NONE).then_some(v)
    }

    /// Write a channel IO port.
    pub fn set_channel_io(&mut self, player: usize, channel: usize, port: usize, value: u8) {
        if player < P && channel < CHANNELS && port < IO_PORTS {
            self.players[player].channels[channel].io[port] = value;
        }
    }

    /// Read back a channel IO port.
    pub fn channel_io(&self, player: usize, channel: usize, port: usize) -> Option<u8> {
        let v = *self
            .players
            .get(player)?
            .channels
            .get(channel)?
            .io
            .get(port)?;
        (v != IO_NONE).then_some(v)
    }

    /// Mute (set bits) or unmute channels of `player`. Muted channels start no
    /// new notes.
    pub fn set_channel_mute(&mut self, player: usize, mask: u16) {
        if player < P {
            for c in 0..CHANNELS {
                self.players[player].channels[c].muted = mask & (1 << c) != 0;
            }
        }
    }

    /// Fade `player`'s volume to `target_q15` (32768 = full) over `updates`.
    pub fn fade_to(&mut self, player: usize, target_q15: u16, updates: u16) {
        if player >= P {
            return;
        }
        let pl = &mut self.players[player];
        let target = (target_q15 as i32) << 9;
        if updates == 0 {
            pl.fade_q24 = target;
            pl.fade_timer = 0;
        } else {
            pl.fade_timer = updates;
            pl.fade_vel_q24 = (target - pl.fade_q24) / updates as i32;
        }
        pl.recalc_volume = true;
    }

    /// Set the output gain applied to every voice (`4096` = 1.0). The game
    /// passes the music volume times the duck gain from `psx_sfx::master`.
    pub fn set_master(&mut self, q12: u16) {
        self.master_q12 = q12;
    }

    /// Mute or unmute a whole player (what the pause menu does). Behaviour
    /// follows the song's mute settings: by default notes stop and the rest is
    /// softened.
    pub fn set_player_muted(&mut self, player: usize, muted: bool) {
        if player < P {
            self.players[player].muted = muted;
            self.players[player].recalc_volume = true;
        }
    }

    /// Run the updates due at `now` (a count of [`UPDATE_HZ`] updates on the
    /// caller's clock). The first call only sets the clock.
    pub fn pump(&mut self, hw: &mut impl Hw, now: u32) {
        let Some(last) = self.clock else {
            self.clock = Some(now);
            return;
        };
        let due = now.wrapping_sub(last);
        if due == 0 || due > u32::MAX / 2 {
            return;
        }
        let run = due.min(MAX_CATCH_UP);
        self.clock = Some(now);
        for _ in 0..run {
            self.update(hw);
        }
    }

    /// Run exactly one update.
    pub fn update(&mut self, hw: &mut impl Hw) {
        self.next_random();
        for p in 0..P {
            if self.players[p].enabled {
                self.step_player(p);
            }
        }
        self.process_notes(hw);
    }

    /// Key off every voice and forget all notes (before overwriting the
    /// sample region in SPU RAM).
    pub fn silence(&mut self, hw: &mut impl Hw) {
        for p in 0..P {
            self.disable_player(p);
        }
        for n in 0..N {
            let v = self.voice_of[n];
            if self.notes[n].keyed {
                hw.set_volume(v, 0, 0);
                hw.key_off(1 << v);
            }
            self.notes[n] = Note::INIT;
        }
    }

    /// Whether the song header says `flag`.
    pub fn song_flags(bytes: &[u8]) -> Result<u16, FormatError> {
        SongHeader::parse(bytes).map(|h| h.flags)
    }
}

#[allow(dead_code)]
const _: u16 = NONE16;

#[cfg(test)]
mod tests;
