// SPDX-License-Identifier: GPL-2.0-or-later
//! Taking a sector out of the drive's data FIFO: by DMA channel 3 where the bus allows it, by
//! CPU reads otherwise.
//!
//! On the console (hardware test 3.2, records `0x1C60` to `0x1C67`, 12 sectors each way, all
//! byte-correct) the 2,048 bytes of a buffered sector took, in units of 8 clocks:
//!
//! | Way | Console | Emulator |
//! |---|---|---|
//! | bytes, as the SDK's loop | 3,405 | 2,981 |
//! | bytes, unrolled | 2,840 | 2,547 |
//! | DMA 3, one piece | 1,572 | 4,381 |
//!
//! So DMA saves about 1,833 x 8 = 14,664 clocks (0.43 ms) a sector against the byte loop, which
//! at double speed (150 sectors a second) is about 6.5 percent of the CPU while a read runs. The
//! emulator makes DMA the slowest way, which is wrong; the console is the reference.
//!
//! The transfer is the one the console ran: sync mode 0 (one piece, CPU stalled while it runs),
//! `CHCR_START | CHCR_TRIGGER`, from the device, **never chopped**. Chopped CD DMA
//! (`CHCR_CHOPPING_ENABLE`, the `0x1140_0100` form) can latch its start bit and stay busy for
//! good on a console while moving nothing (the CL1/CL2 probes); nothing here ever sets it.
//!
//! [`Cd::fetch_sector`] uses DMA only when all of these hold, and the CPU byte loop otherwise:
//!
//! - [`sector_dma`] is on (the default; [`set_sector_dma`] turns it off for the whole program),
//! - the whole sector is wanted (a partial last sector or a dropped one goes by CPU, so DMA
//!   never writes past what the caller asked for),
//! - the destination is word-aligned main RAM (DMA cannot reach the scratchpad),
//! - channel 3 is not latched busy, and no channel runs that the console has not shown beside
//!   it. Hardware test 3.3 (records `0x2238` to `0x223F`, eight sectors each) had DMA 3 fetch a
//!   sector beside a GPU drawing list, a sound upload and both: every sector correct, every
//!   upload whole, 1,572, 1,576 and 1,581 units against 1,568 on an idle bus. Beside the MDEC,
//!   an image upload by DMA, a sound memory read or a table clear it is unmeasured, so the CPU
//!   loop takes those sectors.
//!
//! A transfer that does not finish within a bound far past the console's time is aborted, the
//! sector is reported as not fetched (the caller's usual failure path then recovers the read),
//! and DMA is switched off for the rest of the program: from then on every sector goes by CPU.

use crate::dma::{self, Channel};
use crate::periph::Cd;
use psx_hw::dma::{
    CHCR_CHOPPING_ENABLE, CHCR_START, CHCR_SYNC_BLOCK, CHCR_SYNC_LINKED, CHCR_TO_DEVICE,
    CHCR_TRIGGER,
};
use psx_hw::memory::{ram, to_physical};

/// One sector's user data in words.
pub const SECTOR_WORDS: usize = 512;

/// Status reads of channel 3's busy bit before a DMA fetch is given up. The CPU is stalled while
/// a one-piece transfer runs, so the reads only start counting once the bus is back; the
/// console's 12,576 clocks would be a handful of them. The bound is the one the hardware test
/// used.
const DMA_SPINS: u32 = 100_000;

/// Whether sectors may be fetched by DMA: 1 yes, 0 no (switched off, or after a wedge).
static mut SECTOR_DMA: u8 = 1;

/// Let [`Cd::fetch_sector`] use DMA channel 3 where the bus allows it (`true`, the default) or
/// never (`false`). A program that wants the CPU loop everywhere (to compare, or because it
/// runs DMA of its own from an interrupt) turns it off once at start.
pub fn set_sector_dma(on: bool) {
    // SAFETY: one byte, written whole; readers only compare it with 0.
    unsafe { (&raw mut SECTOR_DMA).write_volatile(u8::from(on)) }
}

/// Whether [`Cd::fetch_sector`] may use DMA: off after [`set_sector_dma`]`(false)` or after a
/// transfer that never finished.
#[must_use]
pub fn sector_dma() -> bool {
    // SAFETY: one byte, read whole.
    unsafe { (&raw const SECTOR_DMA).read_volatile() != 0 }
}

/// Whether DMA may write `store_words` words of a sector at `destination`: the whole sector, to
/// word-aligned main RAM (KUSEG, KSEG0 or KSEG1 below 8 MB, which covers the 2 MB of RAM and its
/// mirrors), never the scratchpad or an I/O address.
#[must_use]
pub const fn dma_can_write(destination: usize, store_words: usize) -> bool {
    let physical = to_physical(destination as u32) as usize;
    store_words == SECTOR_WORDS
        && destination & 3 == 0
        && physical + SECTOR_WORDS * 4 <= ram::MIRROR_END as usize
}

/// Whether a channel with this control word keeps DMA 3 off the bus: it is running, and not in
/// the form the console ran beside a sector (a drawing list to the GPU, blocks to sound memory).
const fn keeps_sector_waiting(channel: Channel, control: u32) -> bool {
    const FORM: u32 = CHCR_TO_DEVICE | CHCR_CHOPPING_ENABLE | CHCR_SYNC_BLOCK | CHCR_SYNC_LINKED;
    let proven = match channel {
        Channel::Gpu => control & FORM == CHCR_TO_DEVICE | CHCR_SYNC_LINKED,
        Channel::Spu => control & FORM == CHCR_TO_DEVICE | CHCR_SYNC_BLOCK,
        _ => false,
    };
    control & CHCR_START != 0 && !proven
}

/// Whether any channel keeps DMA 3 off the bus, channel 3 itself among them.
fn bus_taken() -> bool {
    [
        Channel::Cd,
        Channel::MdecIn,
        Channel::MdecOut,
        Channel::Gpu,
        Channel::Spu,
        Channel::Expansion,
        Channel::OrderingTableClear,
    ]
    .into_iter()
    .any(|channel| keeps_sector_waiting(channel, dma::control(channel)))
}

impl Cd {
    /// Take the sector that waits in the data FIFO: the first `store_words` of its 512
    /// little-endian words to `destination`, the rest dropped (the FIFO is emptied either way).
    /// The data request must be armed and the FIFO must have reported data
    /// ([`request_data`](Self::request_data), [`is_data_fifo_ready`](Self::is_data_fifo_ready)).
    ///
    /// By DMA channel 3 where the bus allows it, by CPU reads otherwise; see the
    /// [module](self) for when and why. `false` only when a DMA transfer never finished: the
    /// sector did not all land, the channel was aborted, DMA is off for the rest of the program,
    /// and the caller fails the sector as it would a FIFO that never filled.
    ///
    /// # Safety
    ///
    /// `destination` must be valid for `store_words` word writes (unused when `store_words` is
    /// 0), and nothing else may write it while the call runs.
    #[must_use]
    pub unsafe fn fetch_sector(&mut self, destination: *mut u32, store_words: usize) -> bool {
        if sector_dma() && dma_can_write(destination as usize, store_words) && !bus_taken() {
            // SAFETY: the caller's contract; `dma_can_write` checked that the whole sector is
            // wanted, so DMA writes nothing the caller did not offer.
            return unsafe { self.fetch_sector_by_dma(destination) };
        }
        // SAFETY: the caller's contract.
        unsafe { self.fetch_sector_by_cpu(destination, store_words) };
        true
    }

    /// The DMA way: one unchopped piece of 512 words.
    ///
    /// # Safety
    ///
    /// `destination` is word-aligned main RAM valid for 512 word writes.
    #[inline(never)]
    unsafe fn fetch_sector_by_dma(&mut self, destination: *mut u32) -> bool {
        dma::enable_channel(Channel::Cd);
        // SAFETY: the caller vouches for the 2,048 bytes at `destination`; the transfer reads
        // the drive's FIFO, which holds the sector, and is never chopped.
        unsafe {
            dma::raw::set_address(Channel::Cd, destination as u32);
            dma::raw::set_size(Channel::Cd, dma::size_words(SECTOR_WORDS as u16));
            dma::raw::set_control(Channel::Cd, CHCR_START | CHCR_TRIGGER);
        }
        if dma::wait_or_abort(Channel::Cd, DMA_SPINS) {
            return true;
        }
        set_sector_dma(false);
        false
    }

    /// The CPU way: four byte reads a word, as the SDK always did.
    ///
    /// # Safety
    ///
    /// As [`fetch_sector`](Self::fetch_sector).
    #[inline(never)]
    unsafe fn fetch_sector_by_cpu(&mut self, destination: *mut u32, store_words: usize) {
        for word in 0..SECTOR_WORDS {
            let b0 = u32::from(self.read_data_byte());
            let b1 = u32::from(self.read_data_byte());
            let b2 = u32::from(self.read_data_byte());
            let b3 = u32::from(self.read_data_byte());
            if word < store_words {
                // SAFETY: the caller's contract covers `store_words` words.
                unsafe {
                    destination
                        .add(word)
                        .write_volatile(b0 | b1 << 8 | b2 << 16 | b3 << 24);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dma_takes_only_whole_sectors_to_aligned_main_ram() {
        for base in [0x0001_0000usize, 0x8001_0000, 0xa001_0000, 0x801f_f800] {
            assert!(dma_can_write(base, SECTOR_WORDS), "{base:#x}");
        }
        // A partial or dropped sector goes by CPU, so DMA never writes past the request.
        assert!(!dma_can_write(0x8001_0000, SECTOR_WORDS - 1));
        assert!(!dma_can_write(0x8001_0000, 0));
        // Not word-aligned.
        assert!(!dma_can_write(0x8001_0002, SECTOR_WORDS));
        // The scratchpad, BIOS and I/O are out of DMA's reach, and so is a sector that would
        // run past the end of RAM's mirrors.
        let scratchpad = psx_hw::memory::scratchpad::BASE as usize;
        assert!(!dma_can_write(scratchpad, SECTOR_WORDS));
        assert!(!dma_can_write(scratchpad | 0x8000_0000, SECTOR_WORDS));
        assert!(!dma_can_write(0xbfc0_0000, SECTOR_WORDS));
        assert!(!dma_can_write(
            psx_hw::cd::reg::INDEX as usize,
            SECTOR_WORDS
        ));
        assert!(!dma_can_write(0x807f_fc00, SECTOR_WORDS));
        assert!(dma_can_write(0x807f_f800, SECTOR_WORDS));
    }

    #[test]
    fn the_switch_turns_dma_off_and_on() {
        assert!(sector_dma(), "on by default");
        set_sector_dma(false);
        assert!(!sector_dma());
        set_sector_dma(true);
        assert!(sector_dma());
    }

    #[test]
    fn a_sector_goes_beside_a_drawing_list_and_a_sound_upload_only() {
        use psx_hw::dma::CHCR_LINKED_LIST_TO_DEVICE;
        let blocks = CHCR_TO_DEVICE | CHCR_SYNC_BLOCK | CHCR_START;
        assert!(!keeps_sector_waiting(
            Channel::Gpu,
            CHCR_LINKED_LIST_TO_DEVICE
        ));
        assert!(!keeps_sector_waiting(Channel::Spu, blocks));
        // An image upload, a read of sound memory, a chopped list.
        assert!(keeps_sector_waiting(Channel::Gpu, blocks));
        assert!(keeps_sector_waiting(
            Channel::Spu,
            CHCR_SYNC_BLOCK | CHCR_START
        ));
        assert!(keeps_sector_waiting(
            Channel::Gpu,
            CHCR_LINKED_LIST_TO_DEVICE | CHCR_CHOPPING_ENABLE
        ));
        for channel in [
            Channel::Cd,
            Channel::MdecIn,
            Channel::MdecOut,
            Channel::Expansion,
            Channel::OrderingTableClear,
        ] {
            assert!(keeps_sector_waiting(channel, blocks));
            assert!(!keeps_sector_waiting(channel, blocks & !CHCR_START), "idle");
        }
        // A finished transfer leaves its form behind, not its start bit.
        assert!(!keeps_sector_waiting(Channel::Gpu, blocks & !CHCR_START));
    }

    #[test]
    fn nothing_here_ever_chops_a_cd_transfer() {
        let control = CHCR_START | CHCR_TRIGGER;
        assert_eq!(control & psx_hw::dma::CHCR_CHOPPING_ENABLE, 0);
        assert_eq!(control & psx_hw::dma::CHCR_TO_DEVICE, 0, "from the drive");
        assert_eq!(control, 0x1100_0000, "the form the console ran");
    }
}
