//! The frame transfer beside the program against the same card model the
//! blocking transaction is tested on.

extern crate std;

use super::*;
use crate::hardware::tests::{read as blocking_read, Behaviour, CardBus};
use std::vec::Vec;

/// System clocks in one line and in one NTSC field, near enough.
const LINE: u64 = 2_152;
const FIELD: u64 = 564_480;

/// The card model, with every frame's data made to count in its checksum (the
/// model's pattern XORs to zero over most frames), so a sum that leaves the
/// data out cannot pass.
fn card(behaviour: Behaviour) -> CardBus {
    let mut bus = CardBus::new(behaviour);
    for frame in bus.image.chunks_mut(FRAME_SIZE) {
        if frame.iter().fold(0u8, |a, b| a ^ b) == 0 {
            frame[0] ^= 0x5a;
        }
    }
    bus
}

/// The VBlank count the model's time corresponds to.
fn vblanks(bus: &CardBus) -> u32 {
    (bus.now / FIELD) as u32
}

/// Service once a line, as from a line interrupt, until the frame ends; the
/// number of calls it took. Panics after `limit` calls.
fn run_lines(xfer: &mut FrameTransfer, bus: &mut CardBus, limit: u32) -> u32 {
    for call in 1..=limit {
        let vb = vblanks(bus);
        if xfer.service(bus, vb) == Progress::Finished {
            return call;
        }
        bus.now += LINE;
    }
    panic!("the frame did not end within {limit} calls");
}

#[test]
fn a_frame_read_beside_the_program_matches_the_blocking_read() {
    let mut bus = card(Behaviour::Normal);
    let mut xfer = FrameTransfer::new(Slot::One);
    xfer.start_read(0x123).unwrap();
    // Starting touches no register.
    assert!(!bus.selected);
    assert!(bus.control_log().is_empty());
    let calls = run_lines(&mut xfer, &mut bus, 2_000);
    let mut out = [0u8; FRAME_SIZE];
    assert_eq!(xfer.take_read(0x123, &mut out), Ok(()));
    assert_eq!(&out[..], bus.frame(0x123));
    let trace = xfer.trace();
    assert_eq!((trace.exchanges, trace.acknowledgements), (140, 139));
    assert_eq!(trace.fault, TransportFault::None);
    assert!(!bus.selected, "the port is released at the end");
    // A gap of about 28 lines, the setup and the settle, then a call a byte.
    assert!(calls < 200, "{calls} lines");
    assert_eq!(xfer.progress(), Progress::Idle);

    let (result, blocking, blocking_trace) = blocking_read(&mut bus, 0x123);
    assert_eq!(result, Ok(()));
    assert_eq!(out, blocking);
    assert_eq!(trace.response_prefix, blocking_trace.response_prefix);
}

#[test]
fn a_pad_read_left_on_the_port_does_not_spoil_a_frame() {
    use psx_io::controller_port::Port;
    for port in [Port::One, Port::Two] {
        // Selected, with two bytes of a pad's packet out.
        let held = |bus: &mut CardBus| {
            bus.set_control(sio0::selected_ctrl(port.is_two(), false));
            bus.transmit(0x01);
            bus.transmit(0x42);
        };
        let mut bus = card(Behaviour::Normal);
        held(&mut bus);
        let (result, blocking, _) = blocking_read(&mut bus, 0x123);
        assert_eq!(result, Ok(()));
        assert_eq!(&blocking[..], bus.frame(0x123));

        held(&mut bus);
        let mut xfer = FrameTransfer::new(Slot::One);
        xfer.start_read(0x123).unwrap();
        run_lines(&mut xfer, &mut bus, 2_000);
        let mut out = [0u8; FRAME_SIZE];
        assert_eq!(xfer.take_read(0x123, &mut out), Ok(()));
        assert_eq!(out, blocking);
    }
}

/// The helper's promise.
#[test]
fn the_frames_read_here_have_data_that_counts_in_the_sum() {
    let bus = card(Behaviour::Normal);
    for frame in 0..FRAME_COUNT as u16 {
        assert_ne!(
            bus.frame(frame).iter().fold(0u8, |a, b| a ^ b),
            0,
            "frame {frame}"
        );
    }
}

#[test]
fn a_frame_written_beside_the_program_lands() {
    let mut bus = card(Behaviour::Normal);
    let mut xfer = FrameTransfer::new(Slot::One);
    let data: [u8; FRAME_SIZE] = core::array::from_fn(|i| (i * 3 + 1) as u8);
    let mut copy = data;
    xfer.start_write(77, &copy).unwrap();
    // The bytes were copied at the start.
    copy.fill(0);
    run_lines(&mut xfer, &mut bus, 2_000);
    assert_eq!(xfer.take_write(77), Ok(()));
    assert_eq!(bus.frame(77), &data[..]);
    assert_eq!(xfer.trace().exchanges, 138);
}

/// Hardware test 3.2 gave up on the card at its seventh and eighth byte; the
/// pad was measured to accept 60 lines between bytes. A card that takes 60
/// lines for one `/ACK` is waited for.
#[test]
fn a_pause_of_sixty_lines_at_the_eighth_byte_is_waited_for() {
    for at in [6, 7, 8] {
        let mut bus = card(Behaviour::Normal);
        bus.slow_ack = Some((at, 60 * LINE));
        let mut xfer = FrameTransfer::new(Slot::One);
        xfer.start_read(5).unwrap();
        let calls = run_lines(&mut xfer, &mut bus, 2_000);
        let mut out = [0u8; FRAME_SIZE];
        assert_eq!(xfer.take_read(5, &mut out), Ok(()), "pause at byte {at}");
        assert_eq!(&out[..], bus.frame(5));
        assert!(calls > 60);
    }
}

/// The same, called as fast as a main loop can: the limit is time, so calling
/// more often does not end the wait sooner.
#[test]
fn calling_in_a_tight_loop_does_not_shorten_a_wait() {
    let mut bus = card(Behaviour::Normal);
    bus.slow_ack = Some((7, 60 * LINE));
    let mut xfer = FrameTransfer::new(Slot::One);
    xfer.start_read(5).unwrap();
    let mut calls = 0u64;
    while {
        let vb = vblanks(&bus);
        xfer.service(&mut bus, vb)
    } != Progress::Finished
    {
        calls += 1;
        assert!(calls < 10_000_000);
    }
    let mut out = [0u8; FRAME_SIZE];
    assert_eq!(xfer.take_read(5, &mut out), Ok(()));
    // Far more calls than any count of polls a fixed budget would allow.
    assert!(calls > 10_000, "{calls}");
}

#[test]
fn a_card_that_never_acknowledges_fails_after_the_patience_with_the_byte_named() {
    let mut bus = card(Behaviour::Normal);
    bus.drop_ack_at = Some(7);
    let mut xfer = FrameTransfer::new(Slot::One);
    xfer.start_read(5).unwrap();
    // Up to the byte that goes unanswered.
    while xfer.bytes_done() < 8 {
        {
            let vb = vblanks(&bus);
            xfer.service(&mut bus, vb)
        };
        bus.now += LINE;
    }
    let start = bus.now;
    run_lines(&mut xfer, &mut bus, 10_000);
    let waited = bus.now - start;
    let mut out = [0u8; FRAME_SIZE];
    assert_eq!(xfer.take_read(5, &mut out), Err(Error::Protocol));
    let trace = xfer.trace();
    assert_eq!(trace.fault, TransportFault::AckTimeout);
    assert_eq!(trace.fault_exchange, 7);
    assert_eq!(trace.exchanges, 8);
    // The patience: two fields' worth of clocks on the port's clock, or three
    // VBlank edges, whichever comes first.
    assert!(
        waited + LINE >= 2 * 560_000 && waited < 3 * FIELD,
        "{waited}"
    );
    assert!(!bus.selected);
    assert_eq!(*bus.control_log().last().unwrap(), sio0::ctrl::RESET);

    // The port is usable at once.
    bus.drop_ack_at = None;
    xfer.start_read(5).unwrap();
    run_lines(&mut xfer, &mut bus, 2_000);
    assert_eq!(xfer.take_read(5, &mut out), Ok(()));
}

#[test]
fn an_empty_slot_is_no_card_after_one_patience() {
    let mut bus = card(Behaviour::Absent);
    let mut xfer = FrameTransfer::new(Slot::Two);
    xfer.start_read(0).unwrap();
    run_lines(&mut xfer, &mut bus, 10_000);
    let mut out = [0u8; FRAME_SIZE];
    assert_eq!(xfer.take_read(0, &mut out), Err(Error::NoCard));
    assert_eq!(xfer.trace().fault_exchange, 0);
}

#[test]
fn an_ack_held_from_before_fails_instead_of_hanging() {
    let mut bus = card(Behaviour::AckHeld);
    let mut xfer = FrameTransfer::new(Slot::One);
    xfer.start_read(0).unwrap();
    run_lines(&mut xfer, &mut bus, 10_000);
    let mut out = [0u8; FRAME_SIZE];
    assert_eq!(xfer.take_read(0, &mut out), Err(Error::NoCard));
    assert_eq!(xfer.trace().fault, TransportFault::AckReleaseTimeout);
}

#[test]
fn a_bad_checksum_is_reported_as_such() {
    let mut bus = card(Behaviour::BadReadChecksum);
    let mut xfer = FrameTransfer::new(Slot::One);
    xfer.start_read(9).unwrap();
    run_lines(&mut xfer, &mut bus, 2_000);
    let mut out = [7u8; FRAME_SIZE];
    assert_eq!(xfer.take_read(9, &mut out), Err(Error::BadChecksum));
    assert_eq!(
        out, [7; FRAME_SIZE],
        "a failed read leaves the buffer alone"
    );
}

#[test]
fn a_stopped_port_clock_still_ends_every_wait_on_the_vblanks() {
    let mut bus = card(Behaviour::Normal);
    bus.clock_stopped = true;
    bus.drop_ack_at = Some(3);
    let mut xfer = FrameTransfer::new(Slot::One);
    xfer.start_read(1).unwrap();
    run_lines(&mut xfer, &mut bus, 100_000);
    let mut out = [0u8; FRAME_SIZE];
    assert_eq!(xfer.take_read(1, &mut out), Err(Error::Protocol));
    assert_eq!(xfer.trace().fault_exchange, 3);
}

#[test]
fn a_vblank_count_that_stands_still_still_ends_a_wait_on_the_clock() {
    let mut bus = card(Behaviour::Normal);
    bus.drop_ack_at = Some(3);
    let mut xfer = FrameTransfer::new(Slot::One);
    xfer.start_read(1).unwrap();
    let mut calls = 0u64;
    while xfer.service(&mut bus, 0) != Progress::Finished {
        bus.now += LINE;
        calls += 1;
        assert!(calls < 100_000);
    }
    let mut out = [0u8; FRAME_SIZE];
    assert_eq!(xfer.take_read(1, &mut out), Err(Error::Protocol));
    // Two fields' worth of clocks at least.
    assert!(calls * LINE >= 2 * 560_000);
}

#[test]
fn pump_returns_when_its_budget_is_spent() {
    let mut bus = card(Behaviour::Normal);
    let mut xfer = FrameTransfer::new(Slot::One);
    xfer.start_read(2).unwrap();
    let before = bus.now;
    assert_eq!(xfer.pump(&mut bus, 0, 20_000), Progress::Running);
    // The model's clock moves with every register access: the budget and one call.
    assert!(bus.now - before < 20_100, "{}", bus.now - before);
    let mut pumps = 1;
    while {
        let vb = vblanks(&bus);
        xfer.pump(&mut bus, vb, 20_000)
    } == Progress::Running
    {
        pumps += 1;
        assert!(pumps < 1_000);
    }
    let mut out = [0u8; FRAME_SIZE];
    assert_eq!(xfer.take_read(2, &mut out), Ok(()));
    assert_eq!(&out[..], bus.frame(2));
}

#[test]
fn cancel_frees_the_port_and_the_frame_ends_as_cancelled() {
    let mut bus = card(Behaviour::Normal);
    let mut xfer = FrameTransfer::new(Slot::One);
    let data = [0x55; FRAME_SIZE];
    let before: Vec<u8> = bus.frame(40).to_vec();
    xfer.start_write(40, &data).unwrap();
    while xfer.bytes_done() < 50 {
        {
            let vb = vblanks(&bus);
            xfer.service(&mut bus, vb)
        };
        bus.now += LINE;
    }
    assert!(bus.selected && xfer.is_running());
    xfer.cancel(&mut bus);
    assert!(!bus.selected);
    assert!(xfer.was_cancelled());
    assert_eq!(xfer.take_write(40), Err(Error::Protocol));
    assert_eq!(bus.frame(40), &before[..], "half a frame is not committed");
    // Cancelling an idle transfer does nothing.
    let writes = bus.control_log().len();
    xfer.cancel(&mut bus);
    assert_eq!(bus.control_log().len(), writes);
}

#[test]
fn one_frame_at_a_time_and_only_the_right_question_gets_the_answer() {
    let mut bus = card(Behaviour::Normal);
    let mut xfer = FrameTransfer::new(Slot::One);
    assert_eq!(xfer.start_read(FRAME_COUNT as u16), Err(Error::OutOfRange));
    xfer.start_read(3).unwrap();
    assert_eq!(xfer.start_read(4), Err(Error::Protocol));
    let mut out = [0u8; FRAME_SIZE];
    assert_eq!(
        xfer.take_read(3, &mut out),
        Err(Error::Protocol),
        "still running"
    );
    run_lines(&mut xfer, &mut bus, 2_000);
    assert_eq!(xfer.request(), Some((3, false)));
    assert_eq!(xfer.take_read(4, &mut out), Err(Error::Protocol));
    assert_eq!(xfer.take_write(3), Err(Error::Protocol));
    assert_eq!(xfer.start_read(4), Err(Error::Protocol), "result not taken");
    assert_eq!(xfer.take_read(3, &mut out), Ok(()));
    assert_eq!(xfer.request(), None);
}

/// The gap before select is measured from the first call, not from `start`.
#[test]
fn the_select_waits_out_the_pad_gap_from_the_first_call() {
    let mut bus = card(Behaviour::Normal);
    let mut xfer = FrameTransfer::new(Slot::One);
    xfer.start_read(0).unwrap();
    bus.now += 10 * FIELD;
    let first = bus.now;
    while !bus.selected {
        {
            let vb = vblanks(&bus);
            xfer.service(&mut bus, vb)
        };
        bus.now += 1_000;
    }
    assert!(bus.now - first >= u64::from(PAD_CS_HIGH_CYCLES));
}

/// An interrupt between two of the budget's clock reads can take more clocks than the 16-bit
/// clock has left above the budget. The time still counts, so the slice does not start over.
#[test]
fn an_interrupt_that_carries_the_clock_past_its_end_does_not_restart_the_budget() {
    const BUDGET: u16 = 43_000;
    const INTERRUPT: u64 = 27_240; // a CD sector by the byte loop
    let mut bus = card(Behaviour::Normal);
    let mut xfer = FrameTransfer::new(Slot::One);
    xfer.start_read(2).unwrap();
    let before = bus.now;
    bus.interrupt_at = Some((before + u64::from(BUDGET) - 1_000, INTERRUPT));
    assert_eq!(xfer.pump(&mut bus, 0, BUDGET), Progress::Running);
    let took = bus.now - before;
    assert!(took < u64::from(BUDGET) + INTERRUPT, "{took}");
}
