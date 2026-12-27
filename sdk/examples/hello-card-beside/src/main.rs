// SPDX-License-Identifier: GPL-2.0-or-later
//! `hello-card-beside` -- a save, a read and a delete on the memory card in
//! port 1, moved beside a program that keeps drawing, against the blocking path.
//!
//! Every picture draws, then gives the card one `FrameTransfer::pump` of at most
//! [`BUDGET`] clocks and one `CardJob::step_beside`. The save is planned with
//! `CardJob::plan_write`, [`PLAN_BUDGET`] units a picture. Three operations run that
//! way:
//!
//! 1. a verified save of [`PAYLOAD`] bytes under [`NAME`];
//! 2. a read of the first three blocks (directory and the save), frame by frame;
//! 3. a verified delete of the save.
//!
//! The reference for each is the blocking path: the whole card is read with
//! `HardwareCard` before and after, and the same `Card::write` and
//! `Card::delete` run on an image in RAM of the card as it was before. The card
//! must come out byte for byte as that image, the frames read beside the program
//! must be the ones the blocking read returns, and `Card::read` of the save must
//! give the payload back. The verdict goes to the TTY (`CARD BESIDE PASS ...` or
//! `CARD BESIDE FAIL ...`) after one line an operation with the pictures it took
//! and the most scanlines the card's calls took out of one picture (`most_lines`;
//! the picture that runs the job's plan, CPU work with no port, is
//! `plan_lines`). Numbers are hexadecimal.
//!
//! Run headless with a fresh card: the emulator formats a missing `--memcard`
//! file. The emulator's card answers sooner than a console's, so the pictures an
//! operation takes are its own; the budget per picture holds on both.

#![no_std]
#![no_main]

extern crate psx_rt;

use psx_gpu::display::{DisplayConfig, DoubleBuffer, Resolution, VideoMode};
use psx_gpu::prim::TriGouraud;
use psx_gpu::Gpu;
use psx_io::timers::{self, Timer};
use psx_mc::{
    queue_frames, Block, Card, CardJob, ControllerPort, FrameTransfer, HardwareCard, Progress,
    Result, Slot, Step, CARD_SIZE, FRAME_SIZE,
};
use psx_rt::{interrupts, tty};

const NAME: &str = "BESLES-00000BESIDE1";
const TITLE: &str = "CARD BESIDE";
/// Two blocks of data with the container's header.
const PAYLOAD: usize = 9_500;
/// System clocks the card may take from one picture: about 20 lines.
const BUDGET: u16 = 43_000;
/// Units of the save's plan (a directory entry looked at, or a frame queued)
/// a picture: `CardJob::plan_write`.
const PLAN_BUDGET: u32 = 12;
/// Frames read beside the program: the directory and the two blocks of the save.
const READ_FRAMES: usize = 3 * 64;
/// Pictures an operation may take before it counts as stuck.
const MOST_PICTURES: u32 = 20_000;
const HBLANK_CLOCK: u16 = 0x100;

type Job = CardJob<{ queue_frames(PAYLOAD) }>;

static mut JOB: Job = CardJob::new();
static mut BEFORE: [u8; CARD_SIZE] = [0; CARD_SIZE];
static mut MODEL: [u8; CARD_SIZE] = [0; CARD_SIZE];
static mut CARD: [u8; CARD_SIZE] = [0; CARD_SIZE];
static mut DATA: [u8; PAYLOAD] = [0; PAYLOAD];
static mut BACK: [u8; PAYLOAD + 64] = [0; PAYLOAD + 64];
static mut BESIDE: [u8; READ_FRAMES * FRAME_SIZE] = [0; READ_FRAMES * FRAME_SIZE];

/// A card image in RAM, borrowed.
struct Image<'a>(&'a mut [u8; CARD_SIZE]);

impl Block for Image<'_> {
    fn read_frame(&mut self, frame: u16, out: &mut [u8; FRAME_SIZE]) -> Result<()> {
        let at = usize::from(frame) * FRAME_SIZE;
        out.copy_from_slice(&self.0[at..at + FRAME_SIZE]);
        Ok(())
    }
    fn write_frame(&mut self, frame: u16, data: &[u8; FRAME_SIZE]) -> Result<()> {
        let at = usize::from(frame) * FRAME_SIZE;
        self.0[at..at + FRAME_SIZE].copy_from_slice(data);
        Ok(())
    }
}

/// The whole card, read with the blocking path. Whether every frame read.
fn read_card(port: &mut ControllerPort, into: &mut [u8; CARD_SIZE]) -> bool {
    let mut card = HardwareCard::on_port(port, Slot::One);
    let mut right = true;
    for (frame, out) in into.chunks_exact_mut(FRAME_SIZE).enumerate() {
        let out: &mut [u8; FRAME_SIZE] = out.try_into().unwrap();
        right &= card.read_frame(frame as u16, out).is_ok();
    }
    right
}

fn number(name: &str, value: u32) {
    tty::print(" ");
    tty::print(name);
    tty::print("=");
    tty::print_hex_u32(value);
}

/// The program's own picture: something to draw every frame.
struct Screen {
    gpu: Gpu,
    fb: DoubleBuffer,
    picture: u32,
}

impl Screen {
    fn draw(&mut self) {
        self.fb.clear(&mut self.gpu, (0, 0, 64));
        let wobble = (((self.picture % 60) as i16) - 30).abs();
        let verts = [(160, 40 + wobble), (60, 200 - wobble), (260, 200 - wobble)];
        self.gpu.draw(&TriGouraud::new(
            verts,
            [(255, 64, 64), (64, 255, 64), (64, 64, 255)],
        ));
        self.gpu.wait_idle();
        interrupts::wait_vblank();
        self.fb.swap(&mut self.gpu);
        self.picture += 1;
    }
}

/// What one operation cost: pictures, and the most lines the card took from one.
#[derive(Default)]
struct Cost {
    pictures: u32,
    most_lines: u32,
    /// Lines of the picture that ran the plan (the filesystem's work on the
    /// staged card, no port), which `most_lines` leaves out.
    plan_lines: u32,
}

impl Cost {
    /// Time `run` against the HBlank counter.
    fn take(&mut self, run: impl FnOnce() -> bool) {
        let from = timers::counter(Timer::Timer1);
        let planned = run();
        let lines = u32::from(timers::counter(Timer::Timer1).wrapping_sub(from));
        if planned {
            self.plan_lines = self.plan_lines.max(lines);
        } else {
            self.most_lines = self.most_lines.max(lines);
        }
        self.pictures += 1;
    }

    fn print(&self, what: &str, ok: bool) {
        tty::print("CARD BESIDE ");
        tty::print(what);
        number("ok", ok as u32);
        number("pictures", self.pictures);
        number("most_lines", self.most_lines);
        number("plan_lines", self.plan_lines);
        tty::println("");
    }
}

/// Run the job begun on `job` once a picture beside the drawing, until it is
/// done or fails. `plan` runs when it asks for one.
fn run_job(
    screen: &mut Screen,
    port: &mut ControllerPort,
    io: &mut FrameTransfer,
    job: &mut Job,
    mut plan: impl FnMut(&mut Job) -> Result<bool>,
    cost: &mut Cost,
) -> bool {
    job.begin();
    loop {
        screen.draw();
        let mut outcome = None;
        cost.take(|| {
            let now = interrupts::vblank_count();
            io.pump(port, now, BUDGET);
            match job.step_beside(io, now, true) {
                Ok(Step::NeedsPlan) => {
                    if plan(job).is_err() {
                        outcome = Some(false);
                    }
                    return true;
                }
                Ok(Step::Done) => outcome = Some(true),
                Ok(_) => {}
                Err(_) => outcome = Some(false),
            }
            false
        });
        if let Some(ok) = outcome {
            return ok;
        }
        if cost.pictures > MOST_PICTURES {
            return false;
        }
    }
}

#[no_mangle]
fn main() {
    interrupts::install_vblank_counter();
    timers::set_mode(Timer::Timer1, HBLANK_CLOCK);
    let Some(peripherals) = psx_rt::Peripherals::take() else {
        return;
    };
    let mut port = peripherals.controller_port;
    let mut screen = Screen {
        gpu: Gpu::new(
            peripherals.gpu_dma,
            DisplayConfig::new(VideoMode::Ntsc, Resolution::R320X240),
        ),
        fb: DoubleBuffer::new(Resolution::R320X240),
        picture: 0,
    };
    screen.gpu.set_draw_area((0, 0), (319, 239));
    screen.gpu.set_draw_offset((0, 0));

    // SAFETY: single thread; each static is used only here, one borrow at a time.
    let (job, before, model, card, data, back, beside) = unsafe {
        (
            &mut *(&raw mut JOB),
            &mut *(&raw mut BEFORE),
            &mut *(&raw mut MODEL),
            &mut *(&raw mut CARD),
            &mut *(&raw mut DATA),
            &mut *(&raw mut BACK),
            &mut *(&raw mut BESIDE),
        )
    };
    let mut seed = 0x2468_ace1u32;
    for byte in data.iter_mut() {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *byte = (seed >> 24) as u8;
    }
    let data: &[u8; PAYLOAD] = data;
    let mut io = FrameTransfer::new(Slot::One);
    let mut failures = 0u32;
    let mut check = |right: bool, what: &str| {
        if !right {
            failures += 1;
            tty::print("CARD BESIDE wrong: ");
            tty::println(what);
        }
    };

    // The card as it is, and the blocking path's save on a copy of it.
    check(read_card(&mut port, before), "read before");
    model.copy_from_slice(before);
    check(
        Card::new(Image(model)).write(NAME, TITLE, data).is_ok(),
        "blocking save on the image",
    );

    // 1. The save, beside the drawing.
    let mut cost = Cost::default();
    let saved = run_job(
        &mut screen,
        &mut port,
        &mut io,
        job,
        |job| job.plan_write(NAME, TITLE, data, PLAN_BUDGET),
        &mut cost,
    );
    cost.print("SAVE", saved);
    check(saved, "save beside");
    check(read_card(&mut port, card), "read after the save");
    check(
        card[..] == model[..],
        "card after the save differs from the blocking save",
    );
    let read = Card::new(Image(card)).read(NAME, back);
    check(
        read == Ok(PAYLOAD) && back[..PAYLOAD] == data[..],
        "the save does not read back",
    );

    // 2. The directory and the save read beside the drawing, frame by frame.
    let mut cost = Cost::default();
    let mut frame = 0usize;
    let mut read_ok = true;
    while frame < READ_FRAMES && cost.pictures <= MOST_PICTURES {
        screen.draw();
        cost.take(|| {
            let now = interrupts::vblank_count();
            if io.progress() == Progress::Idle {
                read_ok &= io.start_read(frame as u16).is_ok();
            }
            if io.pump(&mut port, now, BUDGET) == Progress::Finished {
                let out: &mut [u8; FRAME_SIZE] = (&mut beside
                    [frame * FRAME_SIZE..(frame + 1) * FRAME_SIZE])
                    .try_into()
                    .unwrap();
                read_ok &= io.take_read(frame as u16, out).is_ok();
                frame += 1;
            }
            false
        });
    }
    read_ok &= frame == READ_FRAMES;
    cost.print("READ", read_ok);
    check(read_ok, "read beside");
    check(
        beside[..] == card[..READ_FRAMES * FRAME_SIZE],
        "frames read beside differ from the blocking read",
    );

    // 3. The delete, beside the drawing, against the blocking delete on the image.
    check(
        Card::new(Image(model)).delete(NAME).is_ok(),
        "blocking delete on the image",
    );
    let mut cost = Cost::default();
    let deleted = run_job(
        &mut screen,
        &mut port,
        &mut io,
        job,
        |job| job.plan(|c| c.delete(NAME)).map(|()| true),
        &mut cost,
    );
    cost.print("DELETE", deleted);
    check(deleted, "delete beside");
    check(read_card(&mut port, card), "read after the delete");
    check(
        card[..] == model[..],
        "card after the delete differs from the blocking delete",
    );

    tty::print(if failures == 0 {
        "CARD BESIDE PASS"
    } else {
        "CARD BESIDE FAIL"
    });
    number("failures", failures);
    tty::println("");
    loop {
        screen.draw();
    }
}
