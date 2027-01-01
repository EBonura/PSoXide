// SPDX-License-Identifier: GPL-2.0-or-later
//! The save writer and the delete as they were before [`WriteSteps`](super::WriteSteps): one pass
//! over the card.
//! Kept for the tests, which hold the stepped writer to it frame for frame.

use super::*;

/// The directory entries that belong to one file name, one bit per entry.
struct Owned {
    first_entries: u16,
    all_entries: u16,
    /// Continuation entries that carry the name and that no file reaches: a save or a delete of
    /// this name was cut off between two entries.
    stranded: u16,
}

impl<D: Block> Fs<'_, D> {
    fn put(&mut self, bytes: &[u8]) -> Result<()> {
        for &b in bytes {
            self.frame[self.at % FRAME_SIZE] = b;
            self.at += 1;
            if self.at.is_multiple_of(FRAME_SIZE) {
                self.flush()?;
            }
        }
        Ok(())
    }

    /// Write the payload frame holding the last byte put, and start the next one zeroed.
    fn flush(&mut self) -> Result<()> {
        let frame = self.payload_frame(self.at - 1, Error::NoSpace)?;
        self.store(frame)?;
        self.frame.fill(0);
        Ok(())
    }

    /// The entries of every file called `name`, and the ones a cut-off save or delete of it left
    /// behind. Normally one file, but a card pulled during a replacement can leave the old and
    /// new copies both.
    fn entries_of(&mut self, name: &[u8]) -> Result<Owned> {
        let mut owned = Owned {
            first_entries: 0,
            all_entries: 0,
            stranded: 0,
        };
        for i in 0..block_count() {
            self.load_dir(i)?;
            match self.frame[E_STATE] {
                ST_FIRST if dir::entry_matches(name, &self.frame, E_NAME, false) => {
                    self.load_chain(i)?;
                    owned.first_entries |= 1 << i;
                    owned.all_entries |= self.chain_mask();
                }
                ST_MIDDLE | ST_LAST if dir::entry_matches(name, &self.frame, E_OWNER, false) => {
                    owned.stranded |= 1 << i;
                }
                _ => {}
            }
        }
        owned.stranded &= !owned.all_entries;
        if owned.stranded == 0 {
            return Ok(owned);
        }
        // The name alone is not proof. Another file may reach the block, and a chain that cannot
        // be followed may too, so with one of those on the card nothing is reclaimed.
        for i in 0..block_count() {
            self.unreached(i, &mut owned.stranded)?;
        }
        Ok(owned)
    }

    /// Mark every directory entry in `mask` free, lowest index first.
    fn free_blocks_in(&mut self, mask: u16) -> Result<()> {
        for i in 0..block_count() {
            if mask & (1 << i) != 0 {
                self.store_free(i)?;
            }
        }
        Ok(())
    }

    fn reference_delete(dev: &mut D, name: &[u8]) -> Result<()> {
        let mut fs = Fs::new(dev);
        let owned = fs.entries_of(name)?;
        fs.free_blocks_in(owned.first_entries)?;
        fs.free_blocks_in((owned.all_entries | owned.stranded) & !owned.first_entries)
    }

    fn reference_write(
        dev: &mut D,
        name: &[u8],
        title: &[u8],
        stored: &[u8],
        // The payload's length before compression, when `stored` is compressed.
        compressed_from: Option<u32>,
        icon: &SaveIcon,
    ) -> Result<()> {
        validate_name(name)?;
        validate_title(title)?;

        let need = blocks_for(CONTAINER_LEN + stored.len());
        if need > DATA_BLOCKS {
            return Err(Error::NoSpace);
        }

        // An existing same-name file stays on the card, untouched, until the
        // new one is complete. Remember its blocks so they can be released last.
        let mut fs = Fs::new(dev);
        let mut old = fs.entries_of(name)?;

        // Allocate `need` blocks: first the ones a cut-off save of this name
        // stranded, reused in place so recovering them costs no extra write,
        // then those free now. The old file's blocks are not free, so a
        // replacement needs room for both copies, and one that does not fit is
        // refused before any write.
        fs.chain.len = 0;
        for i in 0..block_count() {
            if old.stranded & (1 << i) != 0 && fs.chain.len < need {
                fs.chain.blocks[fs.chain.len] = i as u8 + 1;
                fs.chain.len += 1;
                old.stranded &= !(1 << i);
            }
        }
        for i in 0..block_count() {
            if fs.chain.len == need {
                break;
            }
            fs.load_dir(i)?;
            if is_free(fs.frame[E_STATE]) {
                fs.chain.blocks[fs.chain.len] = i as u8 + 1;
                fs.chain.len += 1;
            }
        }
        if fs.chain.len < need {
            return Err(Error::NoSpace);
        }

        // Title + icon frames in the first block.
        fs.write_title(title, icon)?;

        // Container header + payload across the chain.
        let stored_len = stored.len() as u32;
        let (flags, raw_len) = match compressed_from {
            Some(raw_len) => (FLAG_COMPRESSED as u32, raw_len),
            None => (0, stored_len),
        };
        fs.frame.fill(0);
        for word in [
            u32::from_le_bytes(CONTAINER_MAGIC),
            flags,
            raw_len,
            stored_len,
        ] {
            fs.put(&word.to_le_bytes())?;
        }
        fs.put(stored)?;
        if !fs.at.is_multiple_of(FRAME_SIZE) {
            fs.flush()?; // the final partial frame, zero-padded
        }

        // Directory entries with the link chain, name + size in the first. The
        // first entry goes last: a file appears only once its whole chain is
        // in place, so a card pulled before then still holds the old save.
        let mut link = LINK_NONE; // the NEXT block's directory index
        for k in (0..need).rev() {
            fs.frame.fill(0);
            fs.frame[E_STATE] = if k == 0 {
                ST_FIRST // a single-block file is FIRST with a terminal link
            } else if link == LINK_NONE {
                ST_LAST
            } else {
                ST_MIDDLE
            };
            fs.frame[E_LINK] = link as u8;
            fs.frame[E_LINK + 1] = (link >> 8) as u8;
            if k == 0 {
                // Sony's directory field is allocated file size, not payload
                // length: one 0x2000-byte unit for every linked card block.
                fs.frame[E_SIZE..E_SIZE + 4]
                    .copy_from_slice(&((need * BLOCK_CAP) as u32).to_le_bytes());
                fs.frame[E_NAME..E_NAME + name.len()].copy_from_slice(name);
            } else {
                fs.frame[E_OWNER..E_OWNER + name.len()].copy_from_slice(name);
            }
            link = fs.chain.blocks[k] as u16 - 1;
            fs.store_dir(link as usize)?;
        }

        // The new save is whole. Release the old one, first entry first so it
        // disappears in one frame write.
        fs.free_blocks_in(old.first_entries)?;
        fs.free_blocks_in((old.all_entries | old.stranded) & !old.first_entries)
    }
}

impl<B: Block> Card<B> {
    pub(crate) fn reference_write(&mut self, name: &str, title: &str, stored: &[u8]) -> Result<()> {
        let (name, title) = (name.as_bytes(), title.as_bytes());
        Fs::reference_write(&mut self.dev, name, title, stored, None, &DEFAULT_ICON)
    }

    pub(crate) fn reference_delete(&mut self, name: &str) -> Result<()> {
        Fs::reference_delete(&mut self.dev, name.as_bytes())
    }
}
