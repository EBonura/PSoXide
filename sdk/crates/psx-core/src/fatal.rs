// SPDX-License-Identifier: GPL-2.0-or-later
//! The fatal screen: red, with the stage code drawn as eight bars (most significant bit on the
//! left, a set bit tall and white, a clear bit short and grey; GP0(02h) fills snap to 16 pixels,
//! so the bars sit on 32-pixel steps). No font, no VRAM upload, nothing
//! that depends on the program that ran before.

const GP0: u32 = psx_hw::gpu::GP0;
const GP1: u32 = psx_hw::gpu::GP1;
/// GPUSTAT bit 26: ready to receive a command word.
const READY_FOR_COMMAND: u32 = 1 << 26;

#[inline(never)]
fn gp0(word: u32) {
    // Bounded: a wedged GPU must not hang the fatal screen itself before it halts.
    let mut spins = 0x1_0000u32;
    // SAFETY: GPUSTAT is a fixed MMIO register.
    while unsafe { core::ptr::read_volatile(GP1 as *const u32) } & READY_FOR_COMMAND == 0
        && spins != 0
    {
        spins -= 1;
    }
    // SAFETY: GP0 is a fixed MMIO register.
    unsafe { core::ptr::write_volatile(GP0 as *mut u32, word) };
}

#[inline(always)]
fn gp1(word: u32) {
    // SAFETY: GP1 is a fixed MMIO register.
    unsafe { core::ptr::write_volatile(GP1 as *mut u32, word) };
}

/// A GP0(02h) fill: `colour` is 0xBBGGRR, `at` and `size` hold y or height in the upper half.
#[inline(never)]
fn fill(colour: u32, at: u32, size: u32) {
    gp0(0x0200_0000 | colour);
    gp0(at);
    gp0(size);
}

/// Paint the fatal screen for `stage`. Interrupts must be off; the caller halts after it.
#[inline(never)]
pub fn paint(stage: u32) {
    gp1(0x0000_0000); // reset: display off, FIFO cleared
    gp1(0x0800_0001); // 320 x 240, NTSC, 15-bit
    gp1(0x06c6_0260); // horizontal display range
    gp1(0x0704_0010); // vertical display range, lines 16..256
    gp1(0x0500_0000); // display starts at VRAM (0, 0)
    fill(0x00_00c0, 0, (240 << 16) | 320);
    let mut bits = stage << 24;
    let mut x = 32;
    while x != 288 {
        // A set bit: white from line 80; a clear one: grey from line 140; both down to 160.
        let (colour, top) = if (bits as i32) < 0 {
            (0xff_ffff, 80 << 16)
        } else {
            (0x60_6060, 140 << 16)
        };
        fill(colour, top + x, ((160 << 16) | 16) - top);
        bits <<= 1;
        x += 32;
    }
    gp1(0x0300_0000); // display on
}
