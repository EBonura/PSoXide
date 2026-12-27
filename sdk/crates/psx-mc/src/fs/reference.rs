// SPDX-License-Identifier: GPL-2.0-or-later
//! The save writer as it was before [`WriteSteps`](super::WriteSteps): one
//! pass, the payload pushed a byte at a time. Kept for the tests, which hold
//! the stepped writer to it byte for byte.

use super::*;

impl<B: Block> Card<B> {
    pub(crate) fn reference_write(&mut self, name: &str, title: &str, stored: &[u8]) -> Result<()> {
        let (compressed, raw_len, icon) = (false, stored.len() as u32, None);
        let name = name.as_bytes();
        validate_name(name)?;
        validate_title(title)?;

        let total = CONTAINER_LEN + stored.len();
        let need = blocks_for(total);
        if need > DATA_BLOCKS {
            return Err(Error::NoSpace);
        }

        // An existing same-name file stays on the card, untouched, until the
        // new one is complete. Remember its blocks so they can be released last.
        let old = self.same_name_blocks(name)?;

        // Allocate `need` directory indices from blocks that are free now. The
        // old file's blocks are not free, so a replacement needs room for both
        // copies, and one that does not fit is refused before any write.
        let mut alloc = [0u8; DATA_BLOCKS];
        let mut got = 0;
        for i in 0..block_count() {
            if got == need {
                break;
            }
            if is_free(self.read_dir(i)?[E_STATE]) {
                alloc[got] = i as u8;
                got += 1;
            }
        }
        if got < need {
            return Err(Error::NoSpace);
        }

        // Physical block numbers (dir index + 1) for the data cursor.
        let mut phys = [0u8; DATA_BLOCKS];
        for k in 0..need {
            phys[k] = alloc[k] + 1;
        }

        // Title + icon frames in the first block.
        self.write_title(phys[0], title, need as u8, icon)?;

        // Container header + payload across the chain.
        let mut hdr = [0u8; CONTAINER_LEN];
        hdr[0..4].copy_from_slice(&CONTAINER_MAGIC);
        hdr[4] = if compressed { FLAG_COMPRESSED } else { 0 };
        write_u32(&mut hdr[8..], raw_len);
        write_u32(&mut hdr[12..], stored.len() as u32);

        let mut w = DataWriter::new(&phys[..need]);
        for &b in hdr.iter() {
            w.push(&mut self.dev, b)?;
        }
        for &b in stored.iter() {
            w.push(&mut self.dev, b)?;
        }
        w.finish(&mut self.dev)?;

        // Directory entries with the link chain, name + size in the first. The
        // first entry goes last: a file appears only once its whole chain is
        // in place, so a card pulled before then still holds the old save.
        for k in (0..need).rev() {
            let mut e = [0u8; FRAME_SIZE];
            e[E_STATE] = if k == 0 {
                ST_FIRST // a single-block file is FIRST with a terminal link
            } else if k == need - 1 {
                ST_LAST
            } else {
                ST_MIDDLE
            };
            // Link points at the NEXT block's directory index.
            let link = if k + 1 < need {
                alloc[k + 1] as u16
            } else {
                LINK_NONE
            };
            e[E_LINK] = link as u8;
            e[E_LINK + 1] = (link >> 8) as u8;
            if k == 0 {
                // Sony's directory field is allocated file size, not payload
                // length: one 0x2000-byte unit for every linked card block.
                write_u32(&mut e[E_SIZE..], (need * BLOCK_CAP) as u32);
                let n = name.len().min(MAX_NAME_LEN);
                e[E_NAME..E_NAME + n].copy_from_slice(&name[..n]);
            }
            self.write_dir(alloc[k] as usize, &mut e)?;
        }

        // The new save is whole. Release the old one, first entry first so it
        // disappears in one frame write.
        self.free_blocks_in(old.first_entries)?;
        self.free_blocks_in(old.all_entries & !old.first_entries)
    }
}

struct DataWriter<'a> {
    blocks: &'a [u8],
    li: usize,
    fib: usize,
    off: usize,
    frame: [u8; FRAME_SIZE],
}

impl<'a> DataWriter<'a> {
    fn new(blocks: &'a [u8]) -> Self {
        DataWriter {
            blocks,
            li: 0,
            fib: 2,
            off: 0,
            frame: [0; FRAME_SIZE],
        }
    }

    fn push<B: Block>(&mut self, dev: &mut B, byte: u8) -> Result<()> {
        self.frame[self.off] = byte;
        self.off += 1;
        if self.off == FRAME_SIZE {
            self.flush_frame(dev)?;
        }
        Ok(())
    }

    fn flush_frame<B: Block>(&mut self, dev: &mut B) -> Result<()> {
        if self.li >= self.blocks.len() {
            return Err(Error::NoSpace);
        }
        let phys = self.blocks[self.li] as u16 * FRAMES_PER_BLOCK as u16 + self.fib as u16;
        dev.write_frame(phys, &self.frame)?;
        self.off = 0;
        self.frame = [0; FRAME_SIZE];
        self.fib += 1;
        if self.fib == FRAMES_PER_BLOCK {
            self.fib = 0;
            self.li += 1;
        }
        Ok(())
    }

    fn finish<B: Block>(&mut self, dev: &mut B) -> Result<()> {
        if self.off > 0 {
            self.flush_frame(dev)?;
        }
        Ok(())
    }
}
