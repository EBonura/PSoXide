//! Host-side stand-in for `psx_io`, compiled only under `cfg(test)`.
//!
//! The driver reaches SIO0 through `psx_io::{read_u8, read_u32, write_u8,
//! write_u16}`. Declared as `mod psx_io` at the crate root in test builds,
//! this module shadows the real crate and replaces the registers with a
//! deterministic controller model, so the real driver source runs unchanged
//! under `cargo test` and Miri.
//!
//! Time is abstract: every register access is one tick. The ACK and RX delays
//! below are not calibrated to any physical controller; they only put the
//! events the driver must wait for in a fixed order. The model holds one
//! controller per test thread.

extern crate std;

use core::cell::RefCell;
use psx_hw::sio::sio0::{BAUD, CTRL, DATA, MODE, STAT};
use std::vec::Vec;

/// A transport fault injected at one byte index of a packet.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fault {
    None,
    /// STAT never reports TX ready at the byte.
    Tx,
    /// The byte's reply never arrives.
    Rx,
    /// The byte is never acknowledged.
    Ack,
    /// ACK stays asserted after the byte.
    AckHeld,
    /// ACK is already asserted when the port is selected.
    Acquire,
    /// The reply arrives long after the transaction is abandoned.
    LateRx,
}

#[derive(Debug)]
pub struct Model {
    // psx-numeric-allow-next-line: host-only controller model, compiled under cfg(test)
    pub now: u64,
    pub selected: bool,
    pub step: usize,
    pub final_step: usize,
    pub cmd: u8,
    pub last_rx: u8,
    // psx-numeric-allow-next-line: host-only controller model, compiled under cfg(test)
    pub ack_at: u64,
    // psx-numeric-allow-next-line: host-only controller model, compiled under cfg(test)
    pub ack_end: u64,
    // psx-numeric-allow-next-line: host-only controller model, compiled under cfg(test)
    pub pending: Vec<(u8, u64)>,
    /// ID the pad reports now: 0x41, 0x73, 0xF3, or 0xFF for an empty port.
    pub id: u8,
    /// Active-high buttons the pad reports.
    pub buttons: u16,
    pub axes: [u8; 4],
    /// Honors the DualShock configuration commands (0x43, 0x44).
    pub dualshock: bool,
    /// Analog requested by a 0x44 command, applied when config mode exits.
    pub analog_requested: bool,
    pub locked: bool,
    /// The motors are mapped to the poll bytes (command 0x4D in config mode).
    pub rumble_mapped: bool,
    /// What the motors are doing: small on, large level. Set by a poll that
    /// reaches a mapped pad in analog mode.
    pub motors: (bool, u8),
    /// The two motor bytes of every 0x42 poll: `(ID answered, byte 3, byte 4)`.
    pub motor_tx: Vec<(u8, u8, u8)>,
    /// Command byte of every transaction, in order.
    pub cmd_log: Vec<u8>,
    /// Mapping parameter bytes of every 0x4D, as sent.
    pub map_params: Vec<[u8; 6]>,
    pub pending_small: u8,
    /// Exit-config commands to ignore, the SCPH-110 failure that parks the
    /// pad answering ID 0xF3.
    pub ignore_exits: u32,
    /// `(byte, delay)`: the ACK after packet byte `byte` arrives `delay`
    /// ticks late, and a host that clocks the next byte before that ACK
    /// ended gets `byte`'s reply again instead of a fresh one: the packet
    /// slips.
    // psx-numeric-allow-next-line: host-only controller model, compiled under cfg(test)
    pub slow_ack: Option<(usize, u64)>,
    // psx-numeric-allow-next-line: host-only controller model, compiled under cfg(test)
    pub rx_delay: u64,
    // psx-numeric-allow-next-line: host-only controller model, compiled under cfg(test)
    pub ack_delay: u64,
    // psx-numeric-allow-next-line: host-only controller model, compiled under cfg(test)
    pub ack_width: u64,
    /// The port shows no live DSR level and reports each ACK only as the
    /// latched interrupt bit (PCSX-ReARMed).
    pub latch_only: bool,
    /// The port shows the live level and also latches (when armed).
    pub latch_too: bool,
    /// Packet bytes, counted from the first, whose ACK latches without the
    /// interrupt being armed (ReARMed: 2, then it needs CTRL bit 12).
    pub latch_free_bytes: usize,
    /// An empty socket (id 0xFF) still latches the address byte, as ReARMed does:
    /// the reply is 0xFF, nothing follows.
    pub empty_latches: bool,
    /// The last value written to CTRL.
    pub ctrl: u16,
    pub armed: bool,
    pub latched: bool,
    pub latch_done_for: u64,
    pub ack_index: usize,
    pub fault: Fault,
    pub fault_byte: usize,
    /// Apply the fault to the first select only.
    pub fault_once: bool,
    /// Apply the fault to the transaction opened by this select only, counted from 1
    /// (0: every select): one packet hit by an interrupt that hid its `/ACK`.
    pub fault_attempt: usize,
    /// A DualShock that ignores the analog request (0x44) and so never leaves digital.
    pub refuse_analog: bool,
    /// Per-select `(id, fault, byte)` overrides, indexed by attempt.
    pub sequence: Vec<(u8, Fault, usize)>,
    // Observations.
    pub early: usize,
    pub sends: usize,
    pub attempts: usize,
    pub mid_ctrl: usize,
    pub resets: usize,
    pub tx_errors: usize,
    // Timing observations, in model ticks (a clock reading moves 64).
    // psx-numeric-allow-next-line: host-only controller model, compiled under cfg(test)
    pub min_ack_gap: u64,
    // psx-numeric-allow-next-line: host-only controller model, compiled under cfg(test)
    pub min_setup_gap: u64,
    // psx-numeric-allow-next-line: host-only controller model, compiled under cfg(test)
    pub min_last_gap: u64,
    // psx-numeric-allow-next-line: host-only controller model, compiled under cfg(test)
    pub cs_high: Vec<u64>,
    // psx-numeric-allow-next-line: host-only controller model, compiled under cfg(test)
    pub selected_at: u64,
    // psx-numeric-allow-next-line: host-only controller model, compiled under cfg(test)
    pub deselected_at: Option<u64>,
    // psx-numeric-allow-next-line: host-only controller model, compiled under cfg(test)
    pub last_ready: u64,
}

impl Model {
    pub fn pending_replies(&self) -> usize {
        self.pending.len()
    }

    pub fn is_selected(&self) -> bool {
        self.selected
    }

    pub fn in_config(&self) -> bool {
        self.id == 0xf3
    }
}

impl Default for Model {
    fn default() -> Self {
        Self {
            now: 0,
            selected: false,
            step: 0,
            final_step: 8,
            cmd: 0,
            last_rx: 0xff,
            ack_at: 0,
            ack_end: 0,
            pending: Vec::new(),
            id: 0x73,
            buttons: 0,
            axes: [0x80; 4],
            dualshock: true,
            analog_requested: false,
            locked: false,
            rumble_mapped: false,
            motors: (false, 0),
            motor_tx: Vec::new(),
            cmd_log: Vec::new(),
            map_params: Vec::new(),
            pending_small: 0,
            ignore_exits: 0,
            slow_ack: None,
            latch_only: false,
            latch_too: false,
            latch_free_bytes: 0,
            empty_latches: false,
            ctrl: 0,
            armed: false,
            latched: false,
            latch_done_for: 0,
            ack_index: 0,
            rx_delay: 3,
            ack_delay: 12,
            ack_width: 5,
            fault: Fault::None,
            fault_byte: 3,
            fault_once: false,
            fault_attempt: 0,
            refuse_analog: false,
            sequence: Vec::new(),
            early: 0,
            sends: 0,
            attempts: 0,
            mid_ctrl: 0,
            resets: 0,
            tx_errors: 0,
            min_ack_gap: u64::MAX,
            min_setup_gap: u64::MAX,
            min_last_gap: u64::MAX,
            cs_high: Vec::new(),
            selected_at: 0,
            deselected_at: None,
            last_ready: 0,
        }
    }
}

std::thread_local! {
    static MODEL: RefCell<Model> = RefCell::new(Model::default());
}

/// Run `f` on this thread's controller model.
pub fn with<R>(f: impl FnOnce(&mut Model) -> R) -> R {
    MODEL.with(|m| f(&mut m.borrow_mut()))
}

/// Replace this thread's controller model.
pub fn reset(model: Model) {
    with(|m| *m = model);
}

fn faulted(m: &Model, kind: Fault, index: usize) -> bool {
    m.fault == kind
        && m.fault_byte == index
        && (!m.fault_once || m.attempts == 1)
        && (m.fault_attempt == 0 || m.fault_attempt == m.attempts)
}

/// 16-bit register write. MODE and BAUD are accepted and ignored; on CTRL,
/// DTR selects the pad and RESET cancels a late reply.
pub unsafe fn write_u16(addr: u32, value: u16) {
    if addr != CTRL {
        assert!(addr == MODE || addr == BAUD, "unmodelled 16-bit write");
        return;
    }
    with(|m| {
        m.now += 1;
        let selected = value & psx_hw::sio::sio0::ctrl::DTR != 0;
        m.ctrl = value;
        if value & psx_hw::sio::sio0::ctrl::RESET != 0 {
            // The UART keeps a late reply across deselection; only RESET
            // cancels it.
            assert!(!selected);
            m.pending.clear();
            m.resets += 1;
        }
        if selected && m.selected {
            m.mid_ctrl += 1;
        }
        if selected && !m.selected {
            if let Some(at) = m.deselected_at.take() {
                let high = m.now - at;
                m.cs_high.push(high);
            }
            m.selected_at = m.now;
            select(m);
        }
        if !selected && m.selected {
            if m.step > 0 {
                let gap = m.now.saturating_sub(m.last_ready);
                m.min_last_gap = m.min_last_gap.min(gap);
            }
            m.deselected_at = Some(m.now);
        }
        m.armed = selected && value & psx_hw::sio::sio0::ctrl::ACK_IRQ_EN != 0;
        if value & psx_hw::sio::sio0::ctrl::ACK != 0 && (m.latch_only || m.latch_too) {
            let level_high =
                !m.latch_only && m.ack_at != 0 && m.now >= m.ack_at && m.now < m.ack_end;
            if !level_high {
                m.latched = false;
                m.latch_done_for = m.ack_at;
                if m.latch_only {
                    m.ack_at = 0;
                    m.ack_end = 0;
                }
            }
        }
        if !selected {
            m.ack_at = 0;
            m.ack_end = 0;
            m.latched = false;
        }
        m.selected = selected;
    });
}

fn select(m: &mut Model) {
    m.attempts += 1;
    m.latched = false;
    m.latch_done_for = 0;
    m.step = 0;
    m.ack_at = 0;
    m.ack_end = 0;
    if let Some(&(id, kind, byte)) = m.sequence.get(m.attempts - 1) {
        m.id = id;
        m.fault = kind;
        m.fault_byte = byte;
    }
    if faulted(m, Fault::Acquire, 0) {
        m.ack_at = m.now;
        m.ack_end = m.now + 100_000;
    }
}

/// STAT read: TX ready, RX not empty, live ACK level.
pub unsafe fn read_u32(addr: u32) -> u32 {
    assert_eq!(addr, STAT, "only STAT is modelled for 32-bit reads");
    with(|m| {
        m.now += 1;
        let mut stat = if faulted(m, Fault::Tx, m.step) { 0 } else { 1 };
        if m.pending.iter().any(|&(_, ready)| m.now >= ready) {
            stat |= 2;
        }
        let latching = m.latch_only || m.latch_too;
        if latching
            && m.ack_at != 0
            && m.now >= m.ack_at
            && m.latch_done_for != m.ack_at
            && (m.armed || m.ack_index < m.latch_free_bytes)
        {
            m.latched = true;
        }
        if m.latched {
            stat |= psx_hw::sio::sio0::stat::IRQ;
        }
        if !m.latch_only && m.ack_at != 0 && m.now >= m.ack_at && m.now < m.ack_end {
            stat |= 1 << 7;
        }
        stat
    })
}

/// DATA read: pops the oldest reply that has arrived.
pub unsafe fn read_u8(addr: u32) -> u8 {
    assert_eq!(addr, DATA, "only DATA is modelled for 8-bit reads");
    with(|m| {
        m.now += 1;
        let now = m.now;
        let (i, _) = m
            .pending
            .iter()
            .enumerate()
            .filter(|(_, (_, ready))| now >= *ready)
            .min_by_key(|(_, (_, ready))| *ready)
            .expect("read of an empty RX FIFO");
        m.pending.remove(i).0
    })
}

/// DATA write: clocks one byte to the controller and queues its reply.
pub unsafe fn write_u8(addr: u32, value: u8) {
    assert_eq!(addr, DATA, "only DATA is modelled for 8-bit writes");
    with(|m| {
        m.now += 1;
        assert!(m.selected, "DATA sent while deselected");
        let index = m.step;
        if index == 0 {
            let gap = m.now - m.selected_at;
            m.min_setup_gap = m.min_setup_gap.min(gap);
        } else if m.ack_end != 0 {
            let gap = m.now.saturating_sub(m.ack_end);
            m.min_ack_gap = m.min_ack_gap.min(gap);
        }
        let early = index != 0 && m.now < m.ack_end;
        if early {
            m.early += 1;
        }
        if index == 1 {
            m.cmd = value;
            m.cmd_log.push(value);
            m.final_step = if m.id == 0x41 { 4 } else { 8 };
        }
        let expected = match index {
            0 => Some(0x01),
            1 => None,
            _ if m.cmd == 0x42 => Some(0x00),
            _ => None,
        };
        if expected.is_some_and(|e| e != value) {
            m.tx_errors += 1;
        }
        let fresh = reply(m, index);
        apply_command(m, index, value);
        note_motors(m, index, value);
        let slipped = early && m.slow_ack.is_some_and(|(byte, _)| byte + 1 == index);
        let rx = if slipped { m.last_rx } else { fresh };
        m.last_rx = rx;
        if !faulted(m, Fault::Rx, index) {
            let late = faulted(m, Fault::LateRx, index);
            let ready = m.now + if late { 33_820 } else { m.rx_delay };
            m.pending.push((rx, ready));
            m.last_ready = ready;
        }
        let acked = (m.id != 0xff || (m.empty_latches && index == 0))
            && index < m.final_step
            && !faulted(m, Fault::Ack, index);
        (m.ack_at, m.ack_end) = if acked {
            {
                let delay = match m.slow_ack {
                    Some((byte, slow)) if byte == index => slow,
                    _ => m.ack_delay,
                };
                (m.now + delay, m.now + delay + m.ack_width)
            }
        } else {
            (0, 0)
        };
        m.ack_index = index;
        if faulted(m, Fault::AckHeld, index) && index < m.final_step {
            m.ack_end = m.now + 100_000;
        }
        m.step += 1;
        m.sends += 1;
    });
}

/// The reply byte for packet byte `index`.
fn reply(m: &Model, index: usize) -> u8 {
    match index {
        _ if m.id == 0xff => 0xff,
        0 => 0xff,
        1 => m.id,
        2 => 0x5a,
        3 if m.cmd == 0x42 => !(m.buttons as u8),
        4 if m.cmd == 0x42 => !((m.buttons >> 8) as u8),
        5..=8 if m.cmd == 0x42 => m.axes[index - 5],
        _ => 0x00,
    }
}

/// Track the motor bytes of a poll and the mapping of a 0x4D.
fn note_motors(m: &mut Model, index: usize, value: u8) {
    if m.id == 0xff {
        return;
    }
    match (m.cmd, index) {
        (0x42, 3) => m.pending_small = value,
        (0x42, 4) => {
            m.motor_tx.push((m.id, m.pending_small, value));
            if m.rumble_mapped && m.id == 0x73 {
                m.motors = (m.pending_small & 1 != 0, value);
            }
        }
        (0x4d, 3) => m.map_params.push([value, 0xff, 0xff, 0xff, 0xff, 0xff]),
        (0x4d, 4..=8) if m.id == 0xf3 && m.dualshock => {
            if let Some(last) = m.map_params.last_mut() {
                last[index - 3] = value;
                if index == 4 {
                    m.rumble_mapped = last[0] == 0x00 && last[1] == 0x01;
                }
            }
        }
        _ => {}
    }
}

/// A DualShock's response to the configuration commands the driver sends.
fn apply_command(m: &mut Model, index: usize, value: u8) {
    if !m.dualshock || m.id == 0xff {
        return;
    }
    match (m.cmd, index) {
        (0x43, 3) if value == 1 => m.id = 0xf3,
        (0x43, 3) if value == 0 && m.id == 0xf3 => {
            if m.ignore_exits > 0 {
                m.ignore_exits -= 1;
            } else {
                m.id = if m.analog_requested { 0x73 } else { 0x41 };
            }
        }
        (0x44, 3) => m.analog_requested = value == 1 && !m.refuse_analog,
        (0x44, 4) => m.locked = value == 3,
        _ => {}
    }
}

/// The modelled registers as the port the driver borrows.
pub struct MockBus;

impl psx_io::controller_port::Transport for MockBus {
    fn delay(&mut self, spins: u32) {
        // A discarded STAT read only advances time and can set the ACK
        // latch. Its condition stays true once reached until a write, even
        // after the live pulse ends. The last read sees every such crossing.
        if spins != 0 {
            with(|m| m.now += u64::from(spins - 1));
            let _ = self.status();
        }
    }

    fn status(&mut self) -> u32 {
        // SAFETY: the mock reads its own model; no hardware is involved.
        unsafe { read_u32(STAT) }
    }
    fn receive(&mut self) -> u8 {
        // SAFETY: as above.
        unsafe { read_u8(DATA) }
    }
    fn transmit(&mut self, byte: u8) {
        // SAFETY: as above.
        unsafe { write_u8(DATA, byte) }
    }
    fn set_mode(&mut self, value: u16) {
        // SAFETY: as above.
        unsafe { write_u16(MODE, value) }
    }
    fn set_baud(&mut self, value: u16) {
        // SAFETY: as above.
        unsafe { write_u16(BAUD, value) }
    }
    fn set_control(&mut self, value: u16) {
        // SAFETY: as above.
        unsafe { write_u16(CTRL, value) }
    }
    fn control(&mut self) -> u16 {
        with(|m| m.ctrl)
    }
    fn clock(&mut self) -> u16 {
        // Root counter 0 moves 64 model ticks a reading, so the setup wait is
        // about a hundred readings rather than seven thousand.
        with(|m| {
            m.now += 64;
            m.now as u16
        })
    }
}

#[test]
fn delay_matches_individual_status_reads_across_ack_edges() {
    use psx_io::controller_port::Transport;
    for spins in [0, 1, 2, 3, 4, 5, 6, 17] {
        for (armed, cleared) in [(true, false), (false, false), (true, true)] {
            let observe = |fast: bool| {
                reset(Model {
                    ack_at: 3,
                    ack_end: 5,
                    latch_too: true,
                    armed,
                    latch_done_for: if cleared { 3 } else { 0 },
                    ..Model::default()
                });
                if fast {
                    MockBus.delay(spins);
                } else {
                    for _ in 0..spins {
                        let _ = MockBus.status();
                    }
                }
                let state = with(|m| (m.now, m.latched));
                (state, MockBus.status())
            };
            assert_eq!(observe(true), observe(false));
        }
    }
}
