// SPDX-License-Identifier: GPL-2.0-or-later
//! An animated opening for a game: the Bonnie Studios mark as light
//! coming up through dark water, four and a half seconds at 60 pictures a second, picture and
//! sound made as they play. Nothing is read from the disc.
//!
//! [`show`] is called where `psx_splash::show` is, with the same pad closure and brightness, and
//! two things more: the [`Spu`], and work memory ([`Memory`], about 122 KB) that nothing else uses
//! until it returns. All of its timing is in timing.rs.
//!
//! * **Skip.** A fresh press of Cross, Circle or Start, after the first 8 pictures, cuts to black;
//!   the sound goes in 8 more pictures.
//! * **After it.** Both buffers are black, every voice, the noise and the reverb are off (the main
//!   and disc volumes are the caller's and untouched), the presentation cap is as it was, and
//!   VRAM x 320..640, y 0..240, where its picture was, is black.
//! * **Needs.** A 320x240 [`DoubleBuffer`], the [`Gpu`] and the VBlank counter
//!   (`psx_rt::interrupts::install_vblank_counter`), all set up by the caller.

#![no_std]
#![warn(missing_docs)]

mod art;
#[allow(missing_docs)]
mod data;
mod list;
mod scene;
mod sound;
mod timing;

use psx_display::Brightness;
use psx_gpu::display::{DoubleBuffer, Resolution};
use psx_gpu::Gpu;
use psx_pad::{button, ButtonState};
use psx_rt::{interrupts, present};
use psx_spu::Spu;

pub use timing::FRAMES;

/// Pictures before a press can skip, so a button still down from boot does not.
const SKIP_GRACE: i32 = 8;
/// Buttons that skip.
const SKIP: u16 = button::CROSS | button::CIRCLE | button::START;

/// The work memory. Any contents will do: it is cleared first.
#[repr(C)]
pub struct Memory {
    sides: [list::Side; 2],
    scene: scene::Scene,
}

/// What one picture took, for a program that measures: called when it has been built (`Built`,
/// with its packets and words), when the GPU is through with the one before (`Drawn`), and when it
/// is about to be shown (`Shown`).
#[derive(Clone, Copy)]
#[allow(missing_docs)]
pub enum Mark {
    Start,
    Built { packets: u16, words: u16 },
    Drawn,
    Shown,
}

/// Play after a console display mode change. Allow 120 vertical blanks for
/// display lock on the two cleared buffers, before sampling the initial pad
/// state or starting the animation. Games that already wait should call
/// [`show`] instead. A core switch skips both the opening and this wait.
///
/// # Safety
/// As [`show`].
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_only.psx_intro.lib.show_after_mode_change"
)]
pub unsafe fn show_after_mode_change(
    gpu: &mut Gpu,
    buffers: &mut DoubleBuffer,
    spu: &mut Spu,
    memory: *mut Memory,
    brightness: Brightness,
    mut buttons: impl FnMut() -> ButtonState,
) {
    let mut settle = 120u8;
    // SAFETY: the caller supplies the same scratch region as for show.
    unsafe {
        show(gpu, buffers, spu, memory, brightness, || {
            while settle > 0 {
                interrupts::wait_vblank();
                settle -= 1;
            }
            buttons()
        });
    }
}

/// Play it, and return when it has run or been skipped.
///
/// `buttons` is called once a picture and returns the pad's buttons as the caller reads them.
/// `brightness` is the player's setting (`Brightness::DEFAULT` draws nothing extra).
///
/// # Safety
/// `memory` is writable for the size of [`Memory`], aligned to 4, below 2 MB in the cached mirror,
/// and nothing else uses it until this returns.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_only.psx_intro.lib.show"
)]
pub unsafe fn show(
    gpu: &mut Gpu,
    buffers: &mut DoubleBuffer,
    spu: &mut Spu,
    memory: *mut Memory,
    brightness: Brightness,
    mut buttons: impl FnMut() -> ButtonState,
) {
    // SAFETY: the caller's promise.
    unsafe {
        show_measured(
            gpu,
            buffers,
            spu,
            memory,
            brightness,
            &mut buttons,
            &mut |_, _| {},
        )
    }
}

/// [`show`], telling `mark` how each picture goes. The callbacks are specialised at the call
/// site so the boot stack analyser can follow their calls.
///
/// # Safety
/// As [`show`].
#[inline(never)]
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.lib.show_measured"
)]
pub unsafe fn show_measured(
    gpu: &mut Gpu,
    buffers: &mut DoubleBuffer,
    spu: &mut Spu,
    memory: *mut Memory,
    brightness: Brightness,
    buttons: &mut impl FnMut() -> ButtonState,
    mark: &mut impl FnMut(i32, Mark),
) {
    if entered_by_core_switch() {
        return;
    }
    debug_assert_eq!(buffers.size(), (320, 240), "laid out for 320x240");
    // SAFETY: the caller's memory; all zero is a valid `Memory`.
    let memory = unsafe {
        memory.write_bytes(0, 1);
        &mut *memory
    };
    let cap = present::cap();
    present::set_cap(present::PresentCap::UNCAPPED);
    art::draw_art(gpu);
    memory.scene.setup();
    sound::setup(spu);
    black(gpu, buffers);

    let mut held = buttons().is_held(SKIP);
    let mut skipped = false;
    let mut last = interrupts::vblank_count();
    for f in 0..=FRAMES {
        mark(f, Mark::Start);
        if f < FRAMES {
            let now = buttons().is_held(SKIP);
            skipped = f > SKIP_GRACE && now && !held;
            held = now;
            if !skipped {
                let mut list = list::List::new(&mut memory.sides[f as usize & 1]);
                scene::frame(&mut memory.scene, &mut list, f);
                let (packets, words) = (list.packets, list.at as u16);
                sound::frame(f);
                mark(f, Mark::Built { packets, words });
            }
        }
        // The GPU has been drawing the picture before this one meanwhile.
        psx_gpu::chain::wait(gpu.dma_mut());
        gpu.wait_idle();
        mark(f, Mark::Drawn);
        if skipped {
            break;
        }
        if f > 0 {
            if let Some(overlay) = brightness.overlay(Resolution::R320X240) {
                gpu.draw(&overlay);
                gpu.wait_idle();
            }
        }
        if interrupts::vblank_count() == last {
            interrupts::wait_vblank();
        }
        last = interrupts::vblank_count();
        mark(f, Mark::Shown);
        if f > 0 {
            buffers.swap(gpu);
        } else {
            buffers.apply_draw_target(gpu);
        }
        if f < FRAMES {
            buffers.clear(gpu, (0, 0, 0));
            let head = memory.sides[f as usize & 1].head();
            // SAFETY: the list stays as it is until the walk has been waited for above.
            unsafe { psx_gpu::chain::submit_async_raw(gpu.dma_mut(), head) };
        }
    }
    black(gpu, buffers);
    if skipped {
        for left in (0..8).rev() {
            sound::fade(left);
            interrupts::wait_vblank();
        }
    }
    sound::silence();
    art::discard(gpu);
    present::set_cap(cap);
}

/// Both buffers black.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.lib.black"
)]
fn black(gpu: &mut Gpu, buffers: &mut DoubleBuffer) {
    for _ in 0..2 {
        buffers.clear(gpu, (0, 0, 0));
        gpu.wait_idle();
        interrupts::wait_vblank();
        buffers.swap(gpu);
    }
}

/// Whether this program was entered by a scene-core switch: then it is not the disc's first, and
/// the opening has played (as `psx_splash` has it).
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.lib.entered_by_core_switch"
)]
fn entered_by_core_switch() -> bool {
    use psx_scene_abi::block;
    let at = |offset: usize| {
        // SAFETY: the handoff block's span is mapped RAM; a volatile read of an aligned word.
        unsafe {
            core::ptr::read_volatile(
                (psx_scene_abi::HANDOFF_BLOCK.start as usize + offset) as *const u32,
            )
        }
    };
    at(block::OFF_MAGIC) == block::MAGIC
        && at(block::OFF_MAGIC_INV) == block::MAGIC_INV
        && at(block::OFF_FLAGS) & block::FLAG_CORE_ENTRY != 0
}
