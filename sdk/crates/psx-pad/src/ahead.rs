// SPDX-License-Identifier: GPL-2.0-or-later
//! [`AheadControllers`]: a pad read whose waits pass while the game works.
//!
//! A poll of an analog pad takes about 23,000 cycles, and nearly all of it is waiting: the setup
//! time after `/CS` and nine bytes of 1,360 cycles each with an `/ACK` behind them. The port
//! needs the CPU only to hand over the next byte. A game calls [`pump`](AheadControllers::pump)
//! from code it runs anyway, between two actors or two rooms, and every call does one step of the
//! next read if it is due and returns at once if it is not. [`poll`](AheadControllers::poll)
//! then finishes what is left.
//!
//! * A step never waits and never looks for the `/ACK` pulse, which is far shorter than the time
//!   between two calls. It goes by time instead: a byte leaves [`PAD_BYTE_CYCLES`] after the one
//!   before it at the earliest, when its reply is in and `/ACK` is released. A console's pad
//!   accepted pauses of up to 60 lines before every byte (hardware test 3.2, records `0x1C50` to
//!   `0x1C55`), so a late call does no harm.
//! * The last two bytes always wait for `poll`, which sends them as every poll does. The first
//!   of them must be acknowledged, and a pad that lost its place in the packet acknowledges
//!   nothing until it is selected again, so a packet that broke between two steps can't pass for
//!   one with every button released.
//! * A read made ahead that fails is thrown away and `poll` makes an ordinary one. After
//!   [`STRIKES`] failures in a row every read is an ordinary one, so a pad or a port that
//!   doesn't get on with this is read as it was before.
//! * `/CS` is high for [`PAD_CS_HIGH_CYCLES`] before the select, as between two ordinary polls.
//! * Only a pad that has settled is read ahead: the first answer, the analog handshake, its
//!   retries and an empty port go through [`Controllers`] unchanged.
//!
//! The buttons are read when their bytes are sent, so [`new`](AheadControllers::new) returns
//! buttons a little older than `poll` alone would, by as long as the game took from there to
//! `poll`. [`fresh`](AheadControllers::fresh) stops ahead of the button bytes: less of the wait
//! is saved and the buttons are as new as ever.
//!
//! ```text
//! let mut pads = psx_pad::AheadControllers::new();
//! loop {
//!     let one = *pads.poll(&mut port, Port::One);
//!     for actor in actors { actor.tick(&one); pads.pump(&mut port, Port::One); }
//! }
//! ```

use crate::{
    mode_from_id_low, pad_exchange, AnalogSticks, Controllers, PadMode, PadState, Port, RawPoll,
    Rumble,
};
use psx_hw::sio::sio0;
use psx_io::controller_port::{Timing, Transport, PAD_CS_HIGH_CYCLES, PAD_SETUP_CYCLES};

/// The shortest time from one byte sent ahead to the next, in system-clock cycles: the byte
/// itself (1,360) and the 100 microseconds (3,387) after which the BIOS gives up on an `/ACK`,
/// rounded up. A pad that acknowledges at all has done it by then.
pub const PAD_BYTE_CYCLES: u16 = 5_120;

/// Reads made ahead that may fail in a row before every read is an ordinary one again.
pub const STRIKES: u8 = 4;

/// Where a read made ahead stands.
#[derive(Copy, Clone, PartialEq, Eq)]
enum Stage {
    /// Nothing known about how long `/CS` has been high.
    New,
    /// `/CS` is high.
    Idle,
    /// The port is selected and this many bytes are out.
    Sent(u8),
}

/// [`Controllers`] with the next read made ahead. See the module documentation.
#[derive(Copy, Clone)]
pub struct AheadControllers<const ANALOG: bool = true> {
    pads: Controllers<ANALOG>,
    stage: Stage,
    port: Port,
    /// Bytes that may leave before `poll`, at most.
    limit: u8,
    strikes: u8,
    /// The clock at the last select or byte, or when the time below was last added to.
    at: u16,
    /// Cycles `/CS` is known to have been high.
    high: u16,
    replies: [u8; 9],
}

impl AheadControllers<true> {
    /// Two ports that have seen nothing yet, read ahead up to the last two bytes.
    #[must_use]
    pub const fn new() -> Self {
        Self::with(7)
    }

    /// Two ports that have seen nothing yet, read ahead up to the button bytes.
    #[must_use]
    pub const fn fresh() -> Self {
        Self::with(3)
    }

    /// [`Controllers::set_rumble`]. Its first call for a pad sends packets of its own, so a read
    /// under way is given up.
    pub fn set_rumble<T: Transport>(&mut self, bus: &mut T, port: Port, rumble: Rumble) {
        if self.pads.maps_motors_next(port) {
            self.abandon(bus);
            self.stage = Stage::New;
        }
        self.pads.set_rumble(bus, port, rumble);
    }
}

impl AheadControllers<false> {
    /// [`Controllers::digital`], read ahead up to the last two bytes.
    #[must_use]
    pub const fn digital() -> Self {
        Self::with(7)
    }
}

impl Default for AheadControllers<true> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const ANALOG: bool> AheadControllers<ANALOG> {
    const fn with(limit: u8) -> Self {
        Self {
            pads: Controllers::<ANALOG>::NEW,
            stage: Stage::New,
            port: Port::One,
            limit,
            strikes: 0,
            at: 0,
            high: 0,
            replies: [0; 9],
        }
    }

    /// The pads as the last polls left them.
    #[must_use]
    pub const fn pads(&self) -> &Controllers<ANALOG> {
        &self.pads
    }

    /// Do one step of the next read of `port` if one is due. Never waits.
    ///
    /// A read takes a select and up to seven bytes, so call it ten times or more between two
    /// polls, no closer than [`PAD_BYTE_CYCLES`] to gain from each. Fewer calls leave more
    /// for `poll`, nothing else.
    #[inline(never)]
    pub fn pump<T: Transport>(&mut self, bus: &mut T, port: Port) {
        let now = bus.clock();
        // A 16-bit difference is never more than the time that passed.
        let passed = now.wrapping_sub(self.at);
        let sent = match self.stage {
            Stage::New => {
                self.at = now;
                self.high = 0;
                self.stage = Stage::Idle;
                return;
            }
            Stage::Idle => {
                self.at = now;
                self.high = self.high.saturating_add(passed);
                if self.high >= PAD_CS_HIGH_CYCLES
                    && self.strikes < STRIKES
                    && self.pads.settled(port).is_some()
                    && !bus.pad_ack_irq(port)
                    // Free: no card frame runs beside the program.
                    && bus.control() & sio0::ctrl::DTR == 0
                {
                    self.at = bus.open(port);
                    self.port = port;
                    self.stage = Stage::Sent(0);
                }
                return;
            }
            Stage::Sent(sent) => sent,
        };
        let due = if sent == 0 {
            PAD_SETUP_CYCLES
        } else {
            PAD_BYTE_CYCLES
        };
        if passed < due || self.port != port {
            return;
        }
        let Some((mode, rumble)) = self.pads.settled(port) else {
            return;
        };
        if sent >= self.limit.min(length(mode) - 2) {
            return;
        }
        if !self.is_selected(bus) {
            // Someone else used the port.
            self.stage = Stage::New;
            return;
        }
        if sent == 0 {
            bus.drain_receive();
            if bus.status() & sio0::stat::DSR_LEVEL != 0 {
                return;
            }
        } else if !self.take_reply(bus, sent) {
            return;
        }
        bus.transmit(command(sent, mode, rumble));
        self.at = bus.clock();
        self.stage = Stage::Sent(sent + 1);
    }

    /// Read `port` once, finishing the read [`pump`](Self::pump) began, and return its latest
    /// clean state.
    ///
    /// A game that reads both ports polls the one it pumps first: a poll of the other port gives
    /// up the read under way, which counts as one of the [`STRIKES`].
    #[inline(never)]
    pub fn poll<T: Transport>(&mut self, bus: &mut T, port: Port) -> &PadState {
        if !self.is_ours(bus) {
            self.stage = Stage::New;
        }
        if let Stage::Sent(sent) = self.stage {
            let state = if self.port == port {
                self.finish(bus, port, sent)
            } else {
                None
            };
            bus.finish(state.is_some());
            if let Some(state) = state {
                self.strikes = 0;
                self.pads.accept(port, state);
                self.released(bus);
                return self.pads.last(port);
            }
            self.strikes = self.strikes.saturating_add(1);
            // An ordinary poll selects at once.
            bus.cs_high_gap();
        }
        self.pads.poll(bus, port);
        self.released(bus);
        self.pads.last(port)
    }

    /// Give up a read under way and release the port, before other work on it. The next `poll` is
    /// an ordinary one if no read was begun since.
    ///
    /// `psx-mc` does this itself when a card frame begins, so a memory card needs no call. Code
    /// with a protocol of its own on the port does.
    pub fn abandon<T: Transport>(&mut self, bus: &mut T) {
        if matches!(self.stage, Stage::Sent(_)) && self.is_ours(bus) {
            bus.finish(false);
            self.released(bus);
        }
    }

    fn released<T: Transport>(&mut self, bus: &mut T) {
        self.stage = Stage::Idle;
        self.at = bus.clock();
        self.high = 0;
    }

    /// `false` once something else, such as a card frame, has taken the port from a read under way.
    fn is_ours<T: Transport>(&self, bus: &mut T) -> bool {
        !matches!(self.stage, Stage::Sent(_)) || self.is_selected(bus)
    }

    fn is_selected<T: Transport>(&self, bus: &mut T) -> bool {
        bus.control() == sio0::selected_ctrl(self.port.is_two(), false)
    }

    /// Keep the reply to the last byte out, if it is in and its `/ACK` is over.
    #[inline(always)]
    fn take_reply<T: Transport>(&mut self, bus: &mut T, sent: u8) -> bool {
        if bus.status() & (sio0::stat::RX_NOT_EMPTY | sio0::stat::DSR_LEVEL)
            != sio0::stat::RX_NOT_EMPTY
        {
            return false;
        }
        self.replies[usize::from(sent - 1)] = bus.receive();
        true
    }

    /// The rest of the packet, each byte paced by its `/ACK`; `None` unless every byte came and
    /// the pad is still the one that was polled last.
    #[inline(always)]
    fn finish<T: Transport>(&mut self, bus: &mut T, port: Port, sent: u8) -> Option<PadState> {
        let (mode, rumble) = self.pads.settled(port)?;
        if sent == 0 {
            if !bus.begin_pad(port, Some(self.at)) {
                return None;
            }
        } else {
            // Bounded, so a stopped counter can't hang a poll: as many readings as an ordinary
            // byte waits for its `/ACK` take longer than the byte needs.
            let mut spins = Timing::PAD.ack_spins;
            while bus.clock().wrapping_sub(self.at) < PAD_BYTE_CYCLES && spins != 0 {
                spins -= 1;
                core::hint::spin_loop();
            }
            if !self.take_reply(bus, sent) {
                return None;
            }
        }
        let length = length(mode);
        for i in sent..length {
            let tx = command(i, mode, rumble);
            self.replies[usize::from(i)] =
                pad_exchange(bus, port, tx, i + 1 == length, Timing::PAD).ok()?;
        }
        let [_, id_low, id_high, buttons_low, buttons_high, right_x, right_y, left_x, left_y] =
            self.replies;
        if id_high != 0x5a || mode_from_id_low(id_low) != mode {
            return None;
        }
        let state = RawPoll {
            id_low,
            id_high,
            buttons_low,
            buttons_high,
            sticks: if length == 9 {
                AnalogSticks {
                    right_x,
                    right_y,
                    left_x,
                    left_y,
                }
            } else {
                AnalogSticks::CENTERED
            },
            mode,
            ack_seen: if length == 9 { 0xff } else { 0x0f },
            exchanges: length,
        }
        .to_state();
        (state.mode == mode).then_some(state)
    }
}

/// Bytes of a poll of a pad in `mode`.
const fn length(mode: PadMode) -> u8 {
    if mode.has_axes() {
        9
    } else {
        5
    }
}

/// Byte `index` of a poll.
#[inline(always)]
fn command(index: u8, mode: PadMode, rumble: Rumble) -> u8 {
    let (small, large) = if matches!(mode, PadMode::Analog) {
        rumble.bytes()
    } else {
        (0, 0)
    };
    match index {
        0 => 0x01,
        1 => 0x42,
        3 => small,
        4 => large,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::button;
    use crate::mock_sio::{self as mock, Fault, MockBus, Model};

    const ONE: Port = Port::One;

    fn pad(id: u8, buttons: u16) -> Model {
        Model {
            id,
            buttons,
            dualshock: id == 0x73,
            axes: [1, 2, 3, 4],
            ..Model::default()
        }
    }

    /// Pump until a call sends nothing more, with the wait between calls a game's work makes.
    fn pump_through(pads: &mut AheadControllers, calls: usize) {
        for _ in 0..calls {
            pads.pump(&mut MockBus, ONE);
            mock::with(|m| m.now += u64::from(PAD_BYTE_CYCLES) + 3_000);
        }
    }

    /// A settled pad with its next read made ahead by `calls` pumps.
    fn ahead(model: Model, mut pads: AheadControllers, calls: usize) -> AheadControllers {
        mock::reset(model);
        pads.poll(&mut MockBus, ONE);
        pads.poll(&mut MockBus, ONE);
        mock::with(|m| {
            (m.sends, m.attempts, m.early, m.min_setup_gap) = (0, 0, 0, u64::MAX);
            m.cs_high.clear();
        });
        pump_through(&mut pads, calls);
        pads
    }

    #[test]
    fn every_number_of_pumps_reads_the_same_state_on_the_same_wire() {
        for (id, bytes) in [(0x41, 5), (0x73, 9), (0x23, 9)] {
            for start in [AheadControllers::new(), AheadControllers::fresh()] {
                for calls in 0..30 {
                    let model = pad(id, button::CROSS | button::LEFT);
                    let mut plain = Controllers::new();
                    mock::reset(pad(id, button::CROSS | button::LEFT));
                    plain.poll(&mut MockBus, ONE);
                    let want = *plain.poll(&mut MockBus, ONE);
                    let mut pads = ahead(model, start, calls);
                    let got = *pads.poll(&mut MockBus, ONE);
                    assert_eq!(got, want, "id {id:02x} calls {calls}");
                    mock::with(|m| {
                        assert_eq!((m.sends, m.attempts), (bytes, 1), "{id:02x} {calls}");
                        assert_eq!((m.early, m.tx_errors), (0, 0), "{id:02x} {calls}");
                        assert!(m.min_setup_gap >= u64::from(PAD_SETUP_CYCLES));
                        assert!(!m.is_selected());
                        if calls > 9 {
                            assert!(m.cs_high[0] >= u64::from(PAD_CS_HIGH_CYCLES));
                        }
                    });
                }
            }
        }
    }

    #[test]
    fn pumps_send_all_but_two_bytes_or_stop_ahead_of_the_buttons() {
        for (id, start, sent) in [
            (0x73, AheadControllers::new(), 7),
            (0x73, AheadControllers::fresh(), 3),
            (0x41, AheadControllers::new(), 3),
        ] {
            let mut pads = ahead(pad(id, 0), start, 40);
            mock::with(|m| assert_eq!(m.sends, sent));
            // Buttons pressed now are in the packet only if their bytes are still to come.
            mock::with(|m| m.buttons = button::START);
            let seen = pads.poll(&mut MockBus, ONE).buttons.bits();
            assert_eq!(seen != 0, sent == 3);
        }
    }

    #[test]
    fn calls_in_a_row_wait_for_nothing_and_send_nothing_early() {
        let mut pads = ahead(pad(0x73, 0), AheadControllers::new(), 0);
        for _ in 0..200 {
            let before = mock::with(|m| m.now);
            pads.pump(&mut MockBus, ONE);
            // Fewer accesses than one spin of any wait would add up to.
            assert!(mock::with(|m| m.now) - before < 64 * 4);
        }
        mock::with(|m| assert_eq!((m.sends, m.attempts), (0, 0)));
    }

    #[test]
    fn a_packet_that_breaks_ahead_never_reads_as_released_buttons() {
        for fault in [Fault::Rx, Fault::Ack] {
            for byte in 0..9 {
                if fault == Fault::Ack && byte < 7 {
                    // A pad that acknowledged nothing dropped out: no byte after it is answered.
                    continue;
                }
                let mut pads = ahead(pad(0x73, button::CROSS), AheadControllers::new(), 0);
                mock::with(|m| {
                    m.fault = fault;
                    m.fault_byte = byte;
                    m.fault_attempt = 1;
                });
                pump_through(&mut pads, 40);
                let got = *pads.poll(&mut MockBus, ONE);
                assert_eq!(got.buttons.bits(), button::CROSS, "{fault:?} {byte}");
                assert!(got.is_analog());
            }
        }
    }

    #[test]
    fn a_pad_that_drops_out_between_two_pumps_is_read_again() {
        let mut pads = ahead(pad(0x73, button::CROSS), AheadControllers::new(), 13);
        mock::with(|m| {
            assert!(m.sends > 1 && m.sends < 7);
            // Deaf until the next select: replies of 0xFF, no `/ACK`.
            m.sequence = std::vec![(0x73, Fault::None, 0); 2];
            m.id = 0xff;
        });
        pump_through(&mut pads, 20);
        let got = *pads.poll(&mut MockBus, ONE);
        assert_eq!(got.buttons.bits(), button::CROSS);
        mock::with(|m| assert_eq!(m.attempts, 2));
    }

    #[test]
    fn four_failures_in_a_row_turn_it_off() {
        let mut pads = ahead(pad(0x73, button::CROSS), AheadControllers::new(), 0);
        for n in 0..8 {
            mock::with(|m| {
                m.fault = Fault::Ack;
                m.fault_byte = 7;
                m.fault_attempt = m.attempts + 1;
                if n >= 4 {
                    m.fault = Fault::None;
                }
                m.sends = 0;
            });
            pump_through(&mut pads, 40);
            mock::with(|m| assert_eq!(m.sends != 0, n < 4, "read {n}"));
            let got = *pads.poll(&mut MockBus, ONE);
            assert_eq!(got.buttons.bits(), button::CROSS);
        }
    }

    #[test]
    fn a_port_used_by_someone_else_is_selected_afresh() {
        for calls in [10, 12, 14, 30] {
            let mut pads = ahead(pad(0x73, button::CROSS), AheadControllers::new(), calls);
            MockBus.set_control(0);
            let got = *pads.poll(&mut MockBus, ONE);
            assert_eq!(got.buttons.bits(), button::CROSS);
            mock::with(|m| assert!(!m.is_selected() && m.early == 0));
        }
    }

    #[test]
    fn card_frames_between_reads_never_turn_it_off() {
        let mut pads = ahead(pad(0x73, button::CROSS), AheadControllers::new(), 0);
        for _ in 0..usize::from(STRIKES) + 4 {
            pump_through(&mut pads, 12);
            // What a card frame leaves: the read ended, the port free.
            assert!(MockBus.end_held());
            let got = *pads.poll(&mut MockBus, ONE);
            assert_eq!(got.buttons.bits(), button::CROSS);
        }
        mock::with(|m| m.sends = 0);
        pump_through(&mut pads, 40);
        mock::with(|m| assert_eq!(m.sends, 7));
    }

    #[test]
    fn a_port_a_card_frame_holds_is_left_alone() {
        let mut pads = ahead(pad(0x73, button::CROSS), AheadControllers::new(), 5);
        let card = sio0::selected_ctrl(false, true);
        MockBus.set_control(card);
        mock::with(|m| m.sends = 0);
        pump_through(&mut pads, 12);
        pads.abandon(&mut MockBus);
        assert_eq!(MockBus.control(), card);
        mock::with(|m| assert_eq!(m.sends, 0));
    }

    #[test]
    fn a_pad_with_its_handshake_to_come_and_an_empty_port_are_left_alone() {
        for id in [0x73, 0xff] {
            mock::reset(pad(id, 0));
            let mut pads = AheadControllers::new();
            if id == 0xff {
                pads.poll(&mut MockBus, ONE);
            }
            let sends = mock::with(|m| m.sends);
            pump_through(&mut pads, 40);
            mock::with(|m| assert!(m.sends == sends && !m.is_selected()));
        }
    }

    #[test]
    fn the_motors_ride_a_read_made_ahead() {
        let mut pads = ahead(pad(0x73, 0), AheadControllers::new(), 0);
        pads.set_rumble(&mut MockBus, ONE, Rumble::new(true, 200));
        pump_through(&mut pads, 40);
        pads.poll(&mut MockBus, ONE);
        mock::with(|m| assert_eq!(m.motors, (true, 200)));
    }

    #[test]
    fn a_change_of_mode_goes_through_an_ordinary_poll() {
        let mut pads = ahead(pad(0x73, 0), AheadControllers::new(), 0);
        mock::with(|m| m.id = 0x41);
        pump_through(&mut pads, 40);
        assert!(pads.poll(&mut MockBus, ONE).is_analog(), "asked again");
    }
}
