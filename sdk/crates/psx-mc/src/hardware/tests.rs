//! The card protocol against a model of a memory card on the shared SIO0
//! transport: the same `Transport` steps `psx-pad` polls a controller with.

extern crate std;

use super::*;
use psx_hw::sio::sio0;
use std::collections::VecDeque;
use std::vec;
use std::vec::Vec;

/// Ticks between a byte going out and its reply, and between the byte and the
/// card's `/ACK` pulse. Not calibrated to a real card; they only order the
/// events the driver waits for.
pub(crate) const REPLY_TICKS: u64 = 3;
const ACK_DELAY_TICKS: u64 = 8;
const ACK_WIDTH_TICKS: u64 = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Behaviour {
    Normal,
    /// No card: every byte reads 0xFF and nothing is acknowledged.
    Absent,
    /// A previous transaction left `/ACK` asserted for good.
    AckHeld,
    /// The checksum a read returns is wrong.
    BadReadChecksum,
}

/// A memory card, as the port sees it.
pub(crate) struct CardBus {
    pub(crate) image: Vec<u8>,
    behaviour: Behaviour,
    pub(crate) selected: bool,
    pub(crate) now: u64,
    /// Extra ticks before the `/ACK` of the byte at this packet position.
    pub(crate) slow_ack: Option<(usize, u64)>,
    /// Once the time reaches the first number, an interrupt takes the second from the program.
    pub(crate) interrupt_at: Option<(u64, u64)>,
    /// The clock reads this constant (a stopped root counter).
    pub(crate) clock_stopped: bool,
    index: usize,
    command: u8,
    msb: u8,
    lsb: u8,
    staged: [u8; FRAME_SIZE],
    staged_ok: bool,
    replies: VecDeque<(u8, u64)>,
    ack_from: u64,
    ack_until: u64,
    ack_edge_pending: bool,
    irq_latched: bool,
    control_reg: u16,
    interrupt_after_reply_at: Option<usize>,
    pub(crate) drop_ack_at: Option<usize>,
    /// Every control-register write, in order.
    control: Vec<u16>,
    /// Control writes made while a byte exchange was under way.
    control_between_bytes: usize,
    sent: usize,
}

impl CardBus {
    pub(crate) fn new(behaviour: Behaviour) -> Self {
        let mut image = vec![0u8; FRAME_COUNT * FRAME_SIZE];
        for (i, byte) in image.iter_mut().enumerate() {
            *byte = (i * 7 + i / 128) as u8;
        }
        let mut bus = CardBus {
            image,
            behaviour,
            selected: false,
            now: 0,
            slow_ack: None,
            interrupt_at: None,
            clock_stopped: false,
            index: 0,
            command: 0,
            msb: 0,
            lsb: 0,
            staged: [0; FRAME_SIZE],
            staged_ok: false,
            replies: VecDeque::new(),
            ack_from: 0,
            ack_until: 0,
            ack_edge_pending: false,
            irq_latched: false,
            control_reg: 0,
            interrupt_after_reply_at: None,
            drop_ack_at: None,
            control: Vec::new(),
            control_between_bytes: 0,
            sent: 0,
        };
        if behaviour == Behaviour::AckHeld {
            bus.ack_from = 1;
            bus.ack_until = u64::MAX;
        }
        bus
    }

    /// Every control-register write so far.
    pub(crate) fn control_log(&self) -> &[u16] {
        &self.control
    }

    pub(crate) fn frame(&self, frame: u16) -> &[u8] {
        let start = frame as usize * FRAME_SIZE;
        &self.image[start..start + FRAME_SIZE]
    }

    /// The reply to the byte at packet position `index`.
    fn reply(&self, index: usize) -> u8 {
        if self.behaviour == Behaviour::Absent {
            return 0xff;
        }
        let checksum = |data: &[u8]| data.iter().fold(self.msb ^ self.lsb, |a, b| a ^ b);
        match (self.command, index) {
            (_, 0) => 0xff,
            (_, 1) => 0x08,
            (_, 2) => ID1,
            (_, 3) => 0x5d,
            (_, 4) => 0x00,
            (_, 5) => self.msb,
            (CMD_READ, 6) => ACK1,
            (CMD_READ, 7) => 0x5d,
            (CMD_READ, 8) => self.msb,
            (CMD_READ, 9) => self.lsb,
            (CMD_READ, 10..=137) => {
                self.frame(u16::from_be_bytes([self.msb, self.lsb]))[index - 10]
            }
            (CMD_READ, 138) => {
                let sum = checksum(self.frame(u16::from_be_bytes([self.msb, self.lsb])));
                if self.behaviour == Behaviour::BadReadChecksum {
                    !sum
                } else {
                    sum
                }
            }
            (CMD_READ, 139) => END_GOOD,
            (CMD_WRITE, 6..=134) => 0x00,
            (CMD_WRITE, 135) => ACK1,
            (CMD_WRITE, 136) => 0x5d,
            (CMD_WRITE, 137) => {
                if self.staged_ok {
                    END_GOOD
                } else {
                    0x4e
                }
            }
            _ => 0x00,
        }
    }

    /// Index of the last byte of the current command's packet.
    fn last_index(&self) -> usize {
        if self.command == CMD_READ {
            139
        } else {
            137
        }
    }

    fn end_transaction(&mut self) {
        if self.command == CMD_WRITE && self.staged_ok {
            let start = u16::from_be_bytes([self.msb, self.lsb]) as usize * FRAME_SIZE;
            self.image[start..start + FRAME_SIZE].copy_from_slice(&self.staged);
        }
        self.index = 0;
        self.command = 0;
        self.staged_ok = false;
        self.ack_from = 0;
        self.ack_until = 0;
        self.ack_edge_pending = false;
        self.irq_latched = false;
    }
}

impl Transport for CardBus {
    fn status(&mut self) -> u32 {
        self.now += 1;
        if self.ack_edge_pending && self.now >= self.ack_from {
            if self.control_reg & sio0::ctrl::ACK_IRQ_EN != 0 {
                self.irq_latched = true;
            }
            self.ack_edge_pending = false;
        }
        let mut status = sio0::stat::TX_READY;
        if self.replies.front().is_some_and(|&(_, at)| self.now >= at) {
            status |= sio0::stat::RX_NOT_EMPTY;
        }
        if self.now >= self.ack_from && self.now < self.ack_until {
            status |= sio0::stat::DSR_LEVEL;
        }
        if self.irq_latched {
            status |= sio0::stat::IRQ;
        }
        status
    }

    fn receive(&mut self) -> u8 {
        self.now += 1;
        match self.replies.front() {
            Some(&(byte, at)) if self.now >= at => {
                self.replies.pop_front();
                if self.interrupt_after_reply_at == Some(self.index - 1) {
                    self.now = self.ack_until + 1;
                }
                byte
            }
            _ => panic!("read of an empty RX FIFO"),
        }
    }

    fn transmit(&mut self, byte: u8) {
        self.now += 1;
        assert!(self.selected, "byte sent while deselected");
        let index = self.index;
        match index {
            1 => self.command = byte,
            4 => self.msb = byte,
            5 => self.lsb = byte,
            6..=133 if self.command == CMD_WRITE => self.staged[index - 6] = byte,
            134 if self.command == CMD_WRITE => {
                let sum = self.staged.iter().fold(self.msb ^ self.lsb, |a, b| a ^ b);
                self.staged_ok = byte == sum;
            }
            _ => {}
        }
        let reply = self.reply(index);
        self.replies.push_back((reply, self.now + REPLY_TICKS));
        if self.behaviour != Behaviour::Absent
            && self.drop_ack_at != Some(index)
            && index < self.last_index().max(1)
        {
            let slow = match self.slow_ack {
                Some((at, extra)) if at == index => extra,
                _ => 0,
            };
            self.ack_from = self.now + ACK_DELAY_TICKS + slow;
            self.ack_until = self.ack_from + ACK_WIDTH_TICKS;
            self.ack_edge_pending = true;
        }
        self.index += 1;
        self.sent += 1;
    }

    fn set_mode(&mut self, _value: u16) {}
    fn set_baud(&mut self, _value: u16) {}

    fn control(&mut self) -> u16 {
        self.control_reg
    }

    fn clock(&mut self) -> u16 {
        // The blocking card path never waits on the clock; the pad driver and
        // the transfer beside the program do. A read takes time like any other.
        self.now += 1;
        if let Some((at, clocks)) = self.interrupt_at {
            if self.now >= at {
                self.now += clocks;
                self.interrupt_at = None;
            }
        }
        if self.clock_stopped {
            0
        } else {
            self.now as u16
        }
    }

    fn set_control(&mut self, value: u16) {
        self.now += 1;
        if value & sio0::ctrl::ACK != 0 {
            self.irq_latched = false;
        }
        self.control_reg = value & !sio0::ctrl::ACK;
        if self.selected && value & sio0::ctrl::DTR != 0 && self.index != 0 {
            self.control_between_bytes += 1;
        }
        self.control.push(value);
        if value & sio0::ctrl::RESET != 0 {
            self.replies.clear();
        }
        let selected = value & sio0::ctrl::DTR != 0;
        if self.selected && !selected {
            self.end_transaction();
        }
        self.selected = selected;
    }
}

pub(crate) fn read(
    bus: &mut CardBus,
    frame: u16,
) -> (Result<()>, [u8; FRAME_SIZE], TransportTrace) {
    let mut out = [0u8; FRAME_SIZE];
    let mut trace = TransportTrace::new();
    let result = read_transaction(
        bus,
        Slot::One,
        Timing::default(),
        &mut trace,
        frame,
        &mut out,
    );
    (result, out, trace)
}

fn write(bus: &mut CardBus, frame: u16, data: &[u8; FRAME_SIZE]) -> (Result<()>, TransportTrace) {
    let mut trace = TransportTrace::new();
    let result = write_transaction(
        bus,
        Slot::One,
        Timing::default(),
        &mut trace,
        frame,
        data,
        false,
    );
    (result, trace)
}

#[test]
fn a_frame_reads_back_what_the_card_holds() {
    let mut bus = CardBus::new(Behaviour::Normal);
    let (result, out, trace) = read(&mut bus, 0x123);
    assert_eq!(result, Ok(()));
    assert_eq!(&out[..], bus.frame(0x123));
    // 140 byte exchanges, every one but the terminator acknowledged.
    assert_eq!((trace.exchanges, trace.acknowledgements), (140, 139));
    assert_eq!(trace.fault, TransportFault::None);
    assert_eq!(&trace.response_prefix[..3], &[0xff, 0x08, ID1]);
}

#[test]
fn an_interrupt_can_hide_the_entire_ack_pulse_without_losing_a_card_byte() {
    let mut bus = CardBus::new(Behaviour::Normal);
    bus.interrupt_after_reply_at = Some(81);
    let (result, out, trace) = read(&mut bus, 0x123);
    assert_eq!(result, Ok(()));
    assert_eq!(&out[..], bus.frame(0x123));
    assert_eq!((trace.exchanges, trace.acknowledgements), (140, 139));
    assert_eq!(trace.fault, TransportFault::None);
}

#[test]
fn a_missing_ack_does_not_reuse_the_previous_byte_latch_and_recovers() {
    let mut bus = CardBus::new(Behaviour::Normal);
    bus.drop_ack_at = Some(81);
    let (result, _, trace) = read(&mut bus, 0x123);
    assert_eq!(result, Err(Error::Protocol));
    assert_eq!(trace.fault, TransportFault::AckTimeout);
    assert_eq!(trace.fault_exchange, 81);
    assert_eq!(trace.exchanges, 82);
    assert_eq!(
        &bus.control[bus.control.len() - 2..],
        &[0, sio0::ctrl::RESET]
    );

    bus.drop_ack_at = None;
    let (result, out, trace) = read(&mut bus, 0x123);
    assert_eq!(result, Ok(()));
    assert_eq!(&out[..], bus.frame(0x123));
    assert_eq!(trace.fault, TransportFault::None);
}

#[test]
fn the_card_uses_the_shared_transport_with_a_latched_ack() {
    let mut bus = CardBus::new(Behaviour::Normal);
    let (result, _, _) = read(&mut bus, 5);
    assert_eq!(result, Ok(()));
    // The card clears the latch before select, after setup, and after each acknowledged
    // byte. The final byte has no ACK and the release drops /CS.
    assert_eq!(bus.control.first(), Some(&sio0::ctrl::ACK));
    assert_eq!(bus.control.get(1), Some(&sio0::selected_ctrl(false, true)));
    assert_eq!(
        bus.control.get(2),
        Some(&(sio0::selected_ctrl(false, true) | sio0::ctrl::ACK))
    );
    assert_eq!(bus.control.last(), Some(&0));
    assert_eq!(bus.control_between_bytes, 139);
    assert_eq!(bus.control.len(), 143);
}

#[test]
fn a_stale_ack_during_select_does_not_acknowledge_the_first_byte() {
    let mut bus = CardBus::new(Behaviour::Normal);
    bus.ack_from = 3;
    bus.ack_until = 5;
    bus.ack_edge_pending = true;
    bus.drop_ack_at = Some(0);
    let (result, _, trace) = read(&mut bus, 5);
    assert_eq!(result, Err(Error::NoCard));
    assert_eq!(trace.fault, TransportFault::AckTimeout);
    assert_eq!(trace.fault_exchange, 0);
    assert_eq!(bus.sent, 1);
}

#[test]
fn a_written_frame_lands_on_the_card_and_reads_back() {
    let mut bus = CardBus::new(Behaviour::Normal);
    let data = core::array::from_fn(|i| (i as u8).wrapping_mul(3) ^ 0xa5);
    let (result, trace) = write(&mut bus, 0x2ff, &data);
    assert_eq!(result, Ok(()));
    assert_eq!((trace.exchanges, trace.acknowledgements), (138, 137));
    assert_eq!(bus.frame(0x2ff), &data[..]);
    let (result, out, _) = read(&mut bus, 0x2ff);
    assert_eq!(result, Ok(()));
    assert_eq!(out, data);
}

/// A frame write through the same entry point `HardwareCard` uses.
fn write_through(
    bus: &mut CardBus,
    frame: u16,
    data: &[u8; FRAME_SIZE],
    settle: bool,
) -> Result<()> {
    let mut trace = TransportTrace::new();
    write_transaction(
        bus,
        Slot::One,
        Timing::default(),
        &mut trace,
        frame,
        data,
        settle,
    )
}

#[test]
#[cfg_attr(
    miri,
    ignore = "the post-write settle is hundreds of thousands of interpreted reads"
)]
fn the_settled_write_spins_out_the_commit_and_the_unsettled_one_leaves_it_to_the_caller() {
    let data = core::array::from_fn(|i| (i as u8).wrapping_mul(5) ^ 0x3c);
    let mut settled = CardBus::new(Behaviour::Normal);
    assert_eq!(write_through(&mut settled, 0x40, &data, true), Ok(()));
    let mut unsettled = CardBus::new(Behaviour::Normal);
    assert_eq!(write_through(&mut unsettled, 0x40, &data, false), Ok(()));

    // Same bytes on the wire and on the card; the only difference is the
    // wait, one status read per spin.
    assert_eq!(unsettled.frame(0x40), &data[..]);
    assert_eq!(settled.frame(0x40), unsettled.frame(0x40));
    assert_eq!(settled.sent, unsettled.sent);
    assert_eq!(
        settled.now - unsettled.now,
        u64::from(POST_WRITE_SETTLE_SPINS)
    );
}

#[test]
fn a_frame_past_the_end_owes_no_commit_wait_either_way() {
    let data = [0u8; FRAME_SIZE];
    for settle in [false, true] {
        let mut bus = CardBus::new(Behaviour::Normal);
        let before = bus.now;
        assert_eq!(
            write_through(&mut bus, FRAME_COUNT as u16, &data, settle),
            Err(Error::OutOfRange)
        );
        assert_eq!((bus.now, bus.sent), (before, 0));
    }
}

#[test]
fn a_wrong_checksum_is_reported() {
    let mut bus = CardBus::new(Behaviour::BadReadChecksum);
    let (result, _, trace) = read(&mut bus, 9);
    assert_eq!(result, Err(Error::BadChecksum));
    assert_eq!(trace.fault, TransportFault::None);
}

#[test]
fn an_empty_slot_reports_no_card_and_resets_the_port() {
    let mut bus = CardBus::new(Behaviour::Absent);
    let (result, _, trace) = read(&mut bus, 0);
    assert_eq!(result, Err(Error::NoCard));
    assert_eq!(trace.fault, TransportFault::AckTimeout);
    assert_eq!(trace.fault_exchange, 0);
    // A failed transaction ends with a release and a UART reset.
    assert_eq!(
        &bus.control[bus.control.len() - 2..],
        [0, sio0::ctrl::RESET]
    );
}

#[test]
fn an_ack_left_asserted_by_an_earlier_transaction_fails_the_select() {
    let mut bus = CardBus::new(Behaviour::AckHeld);
    let (result, _, trace) = read(&mut bus, 0);
    assert_eq!(result, Err(Error::NoCard));
    assert_eq!(trace.fault, TransportFault::AckReleaseTimeout);
    assert_eq!(bus.sent, 0, "no byte may go out while the line is held");
}

#[test]
fn the_card_waits_longer_for_ack_than_a_pad_and_otherwise_matches_it() {
    let card = Timing::default().link();
    let pad = psx_io::controller_port::Timing::PAD;
    assert_eq!(card, psx_io::controller_port::Timing::CARD);
    assert_eq!(
        (card.setup_spins, card.byte_spins),
        (pad.setup_spins, pad.byte_spins)
    );
    assert!(card.ack_spins > pad.ack_spins);
}

#[test]
fn the_card_hands_the_port_back() {
    // SAFETY: a test-local token on the host; no register is touched.
    let token = unsafe { ControllerPort::steal() };
    let card = HardwareCard::on_port(token, Slot::Two);
    let _token: ControllerPort = card.release();

    // SAFETY: as above.
    let mut port = unsafe { ControllerPort::steal() };
    let card = HardwareCard::on_port(&mut port, Slot::One);
    let _borrow: &mut ControllerPort = card.release();
}

#[test]
fn a_frame_past_the_end_is_refused_before_the_port_is_touched() {
    // SAFETY: a test-local token on the host; the call below never reaches a
    // register because the range check comes first.
    let mut card = HardwareCard::on_port(unsafe { ControllerPort::steal() }, Slot::One);
    let mut out = [0u8; FRAME_SIZE];
    assert_eq!(
        card.read_frame(FRAME_COUNT as u16, &mut out),
        Err(Error::OutOfRange)
    );
    assert_eq!(card.write_frame(u16::MAX, &out), Err(Error::OutOfRange));
}

/// Hardware test 3.2's own card read gave up at the seventh and eighth byte
/// (records 0xA32, 0xA33) after a short fixed count of status reads, while the
/// pad was measured to accept pauses of up to 60 lines between bytes (0x1C50 to
/// 0x1C55). The blocking read waits `Timing::CARD.ack_spins` status reads for
/// each `/ACK`; the model counts a status read as one clock, far cheaper than a
/// console's, and a pause of 60 lines at those bytes is still waited for.
#[test]
fn a_pause_of_sixty_lines_before_an_ack_is_waited_for() {
    const LINE_CLOCKS: u64 = 2_152;
    for at in [6, 7, 8] {
        let mut bus = CardBus::new(Behaviour::Normal);
        bus.slow_ack = Some((at, 60 * LINE_CLOCKS));
        let (result, out, trace) = read(&mut bus, 0x40);
        assert_eq!(result, Ok(()), "pause before the ACK of byte {at}");
        assert_eq!(&out[..], bus.frame(0x40));
        assert_eq!(trace.fault, TransportFault::None);
    }
    assert!(u64::from(Timing::default().ack_spins) > 60 * LINE_CLOCKS);
}
