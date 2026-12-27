// SPDX-License-Identifier: GPL-2.0-or-later
//! Host tests for the filesystem, run against an in-memory [`RamCard`] so the
//! whole directory/allocation/container logic is exercised without hardware.

extern crate std;

use crate::{
    dir, queue_frames, Block, Card, CardJob, DirOptions, Entry, Error, RamCard, SaveIcon, Step,
    DATA_BLOCKS, FRAMES_PER_BLOCK, FRAME_SIZE,
};

const NAME: &str = "BASLUS-99999SHEET01";
const NAME2: &str = "BASLUS-99999SHEET02";

fn fresh() -> Card<RamCard> {
    let mut c = Card::new(RamCard::new());
    c.format().unwrap();
    c
}

#[test]
fn format_makes_a_valid_empty_card() {
    let mut c = fresh();
    assert!(c.is_formatted().unwrap());
    c.validate_filesystem().unwrap();
    assert_eq!(c.free_blocks().unwrap(), DATA_BLOCKS);
    let mut list = [blank_entry(); 15];
    assert_eq!(c.list(&mut list).unwrap(), 0);
}

#[test]
fn unformatted_card_is_detected() {
    let mut c = Card::new(RamCard::new());
    assert!(!c.is_formatted().unwrap());
}

#[test]
fn write_read_roundtrip() {
    let mut c = fresh();
    let data = b"cell A1=hello,B2=42,=SUM(A1:A9)";
    c.write(NAME, "SPREADSHEET", data).unwrap();

    let mut buf = [0u8; 256];
    let n = c.read(NAME, &mut buf).unwrap();
    assert_eq!(&buf[..n], data);
    assert_eq!(c.free_blocks().unwrap(), DATA_BLOCKS - 1);
    c.validate_filesystem().unwrap();
}

#[test]
fn directory_size_is_allocated_in_bios_block_units() {
    let mut c = fresh();
    c.write(NAME, "SMALL", b"x").unwrap();
    let image = c.into_inner();
    assert_eq!(directory_size(image.image(), 0), 0x2000);

    let mut c = fresh();
    c.write(NAME, "BIG", &[0x5a; 10_000]).unwrap();
    let image = c.into_inner();
    assert_eq!(directory_size(image.image(), 0), 0x4000);
}

#[test]
fn strict_validation_rejects_payload_byte_size() {
    let mut c = fresh();
    c.write(NAME, "LEGACY", &[0x5a; 64]).unwrap();
    let mut image = c.into_inner().image().to_vec();
    set_directory_size(&mut image, 0, 16 + 64);

    let mut c = Card::new(RamCard::from_image(&image).unwrap());
    assert_eq!(c.validate_filesystem(), Err(Error::Corrupt));
}

#[test]
fn custom_icon_is_written_in_native_frames() {
    let mut c = fresh();
    let mut palette = [0u16; 16];
    palette[1] = 0x7fff;
    palette[2] = 0x03e0;
    let pixels = [0x21u8; FRAME_SIZE];
    let icon = SaveIcon::new(palette, pixels);
    c.write_with_icon(NAME, "ICON", b"x", &icon).unwrap();

    let base = FRAMES_PER_BLOCK as u16;
    let mut header = [0u8; FRAME_SIZE];
    let mut stored_pixels = [0u8; FRAME_SIZE];
    c.device().read_frame(base, &mut header).unwrap();
    c.device().read_frame(base + 1, &mut stored_pixels).unwrap();
    // Sony's save header stores these as two independent bytes:
    // icon display type (0x11 = one frame), then allocated block count.
    assert_eq!(header[2], 0x11);
    assert_eq!(header[3], 0x01);
    assert_eq!(&header[0x60..0x64], &[0x00, 0x00, 0xff, 0x7f]);
    assert_eq!(stored_pixels, pixels);
}

#[test]
fn the_title_on_the_card_is_double_width_shift_jis() {
    let title_of = |title: &str| {
        let mut c = fresh();
        c.write("BESLES-00000TITLE", title, b"payload").unwrap();
        let mut frame = [0; FRAME_SIZE];
        c.device().read_frame(64, &mut frame).unwrap();
        assert_eq!(&frame[..2], b"SC");
        frame[4..68].to_vec()
    };
    let title = title_of("Az-09 !");
    assert_eq!(
        title[..14],
        [0x82, 0x60, 0x82, 0x9a, 0x81, 0x7c, 0x82, 0x4f, 0x82, 0x58, 0x81, 0x40, 0x81, 0x40]
    );
    assert!(title[14..].iter().all(|&b| b == 0));
    // A game's whole title, as its own encoder used to write it.
    let title = title_of("HOLLOW KNIGHT PSX");
    let codes: std::vec::Vec<_> = title.chunks(2).map(|c| [c[0], c[1]]).collect();
    assert_eq!(codes[..3], [[0x82, 0x67], [0x82, 0x6e], [0x82, 0x6b]]);
    assert_eq!(codes[5..8], [[0x82, 0x76], [0x81, 0x40], [0x82, 0x6a]]);
    assert_eq!(codes[16..18], [[0x82, 0x77], [0, 0]]);
    // The longest title fills the field to its last byte.
    assert_eq!(
        title_of("ABCDEFGHIJKLMNOPQRSTUVWXYZ012345")[62..],
        [0x82, 0x54]
    );
}

/// A device that changes a title on its way to the card, as a game's own wrapper might.
struct Retitler(RamCard);
impl Block for Retitler {
    fn read_frame(&mut self, frame: u16, out: &mut [u8; FRAME_SIZE]) -> crate::Result<()> {
        self.0.read_frame(frame, out)
    }
    fn write_frame(&mut self, frame: u16, data: &[u8; FRAME_SIZE]) -> crate::Result<()> {
        let mut data = *data;
        if frame == 64 {
            data[4] ^= 1;
        }
        self.0.write_frame(frame, &data)
    }
}

#[test]
fn a_device_that_changes_a_frame_fails_the_save() {
    let mut c = Card::new(Retitler(RamCard::new()));
    c.format().unwrap();
    assert_eq!(
        c.write("BESLES-00000TITLE", "TITLE", b"x"),
        Err(Error::BadChecksum)
    );
}

#[test]
fn filesystem_validation_rejects_bad_directory_checksum() {
    let mut image = *fresh().into_inner().image();
    image[FRAME_SIZE] ^= 1;
    let mut c = Card::new(RamCard::from_image(&image).unwrap());
    assert_eq!(c.validate_filesystem(), Err(Error::Corrupt));
}

#[test]
fn listing_reports_the_file() {
    let mut c = fresh();
    c.write(NAME, "SPREADSHEET", b"x").unwrap();
    c.write(NAME2, "SHEET TWO", b"yy").unwrap();
    let mut list = [blank_entry(); 15];
    let n = c.list(&mut list).unwrap();
    assert_eq!(n, 2);
    let names: [&str; 2] = [list[0].name(), list[1].name()];
    assert!(names.contains(&NAME));
    assert!(names.contains(&NAME2));
    assert_eq!(list[0].blocks, 1);
}

#[test]
fn overwrite_replaces_and_frees() {
    let mut c = fresh();
    c.write(NAME, "T", b"first version, longer").unwrap();
    c.write(NAME, "T", b"second").unwrap();
    let mut buf = [0u8; 64];
    let n = c.read(NAME, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"second");
    // Still only one block used (overwrite freed the old one).
    assert_eq!(c.free_blocks().unwrap(), DATA_BLOCKS - 1);
}

#[test]
fn delete_frees_blocks() {
    let mut c = fresh();
    c.write(NAME, "T", b"data").unwrap();
    assert_eq!(c.free_blocks().unwrap(), DATA_BLOCKS - 1);
    c.delete(NAME).unwrap();
    assert_eq!(c.free_blocks().unwrap(), DATA_BLOCKS);
    let mut buf = [0u8; 16];
    assert_eq!(c.read(NAME, &mut buf), Err(Error::NotFound));
    // Deleting a missing file is Ok.
    c.delete(NAME).unwrap();
}

#[test]
fn multi_block_file_spans_and_roundtrips() {
    let mut c = fresh();
    // > 7936 payload forces a second block.
    let mut data = [0u8; 10_000];
    for (i, b) in data.iter_mut().enumerate() {
        *b = (i as u8) ^ (i >> 8) as u8;
    }
    c.write(NAME, "BIG", &data).unwrap();
    assert_eq!(c.free_blocks().unwrap(), DATA_BLOCKS - 2);

    let mut list = [blank_entry(); 15];
    c.list(&mut list).unwrap();
    assert_eq!(list[0].blocks, 2);

    let mut buf = [0u8; 10_000];
    let n = c.read(NAME, &mut buf).unwrap();
    assert_eq!(n, data.len());
    assert_eq!(buf, data);
}

#[test]
fn no_space_when_too_large() {
    let mut c = fresh();
    // Bigger than the whole card's usable capacity.
    let huge = [7u8; 130_000];
    assert_eq!(c.write(NAME, "T", &huge), Err(Error::NoSpace));
    assert_eq!(c.free_blocks().unwrap(), DATA_BLOCKS);
}

#[test]
fn read_buffer_too_small() {
    let mut c = fresh();
    c.write(NAME, "T", b"0123456789").unwrap();
    let mut small = [0u8; 4];
    assert_eq!(c.read(NAME, &mut small), Err(Error::BufferTooSmall));
}

#[test]
fn bad_names_rejected() {
    let mut c = fresh();
    assert_eq!(c.write("", "T", b"x"), Err(Error::BadName));
    assert_eq!(c.write("HAS SPACE\n", "T", b"x"), Err(Error::BadName));
    assert_eq!(
        c.write("WAY-TOO-LONG-NAME-FOR-A-CARD", "T", b"x"),
        Err(Error::BadName)
    );
    assert_eq!(c.write(NAME, "", b"x"), Err(Error::BadName));
}

#[test]
fn image_survives_reopen() {
    // Persist the image, rebuild a fresh Card from it -> data still there.
    let image;
    {
        let mut c = fresh();
        c.write(NAME, "T", b"persist me").unwrap();
        image = *c.into_inner().image();
    }
    let mut c = Card::new(RamCard::from_image(&image).unwrap());
    assert!(c.is_formatted().unwrap());
    let mut buf = [0u8; 32];
    let n = c.read(NAME, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"persist me");
}

#[cfg(feature = "compress")]
#[test]
fn compressed_roundtrip() {
    let mut c = fresh();
    // Sparse, compressible payload.
    let mut data = [0u8; 4096];
    for k in 0..16 {
        data[256 * k] = k as u8;
        data[256 * k + 1] = 0xff;
    }
    let mut scratch = [0u8; 4096];
    c.write_compressed(NAME, "COMPRESSED", &data, &mut scratch)
        .unwrap();
    // It should have compressed to a single block (well under 7936).
    assert_eq!(c.free_blocks().unwrap(), DATA_BLOCKS - 1);

    let mut buf = [0u8; 4096];
    let n = c.read(NAME, &mut buf).unwrap();
    assert_eq!(n, data.len());
    assert_eq!(buf, data);
}

#[cfg(feature = "compress")]
#[test]
fn compressed_falls_back_when_incompressible() {
    let mut c = fresh();
    let mut data = [0u8; 512];
    for (i, b) in data.iter_mut().enumerate() {
        *b = (i * 131 + 7) as u8; // high-entropy-ish
    }
    let mut scratch = [0u8; 1024];
    c.write_compressed(NAME, "RAW", &data, &mut scratch)
        .unwrap();
    let mut buf = [0u8; 512];
    let n = c.read(NAME, &mut buf).unwrap();
    assert_eq!(&buf[..n], &data[..]);
}

#[test]
fn corrupt_stored_len_is_rejected_not_panicking() {
    // A corrupt container header whose stored_len exceeds both raw_len and the
    // caller's buffer used to slice out of bounds; it must surface as an error.
    let mut image;
    {
        let mut c = fresh();
        c.write(NAME, "T", b"0123456789").unwrap();
        image = *c.into_inner().image();
    }
    let at = image
        .windows(4)
        .position(|w| w == crate::CONTAINER_MAGIC)
        .unwrap();
    image[at + 12..at + 16].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut c = Card::new(crate::RamCard::from_image(&image).unwrap());
    let mut buf = [0u8; 10];
    assert_eq!(c.read(NAME, &mut buf), Err(Error::BadContainer));
}

fn blank_entry() -> Entry {
    Entry {
        name: [0; crate::MAX_NAME_LEN + 1],
        name_len: 0,
        blocks: 0,
    }
}

fn directory_size(image: &[u8], index: usize) -> u32 {
    let at = (1 + index) * FRAME_SIZE + 4;
    u32::from_le_bytes([image[at], image[at + 1], image[at + 2], image[at + 3]])
}

fn set_directory_size(image: &mut [u8], index: usize, size: usize) {
    let base = (1 + index) * FRAME_SIZE;
    image[base + 4..base + 8].copy_from_slice(&(size as u32).to_le_bytes());
    image[base + 127] = image[base..base + 127]
        .iter()
        .fold(0u8, |checksum, byte| checksum ^ byte);
}

#[test]
fn entry_name_reads_ascii_names_back() {
    let mut e = blank_entry();
    e.name[..4].copy_from_slice(b"SAVE");
    e.name_len = 4;
    assert_eq!(e.name(), "SAVE");
}

#[test]
fn entry_name_falls_back_for_corrupt_bytes_and_lengths() {
    // A corrupt card can hand back bytes that are not UTF-8.
    let mut e = blank_entry();
    e.name[..3].copy_from_slice(&[b'A', 0xff, 0xfe]);
    e.name_len = 3;
    assert_eq!(e.name(), "?");
    // A length past the buffer must not index out of it either.
    e.name_len = u8::MAX;
    assert_eq!(e.name(), "?");
}

/// A card that stops answering after a set number of frame writes, as when it
/// is pulled mid-save.
struct PullAfterWrites {
    inner: RamCard,
    left: usize,
}

impl Block for PullAfterWrites {
    fn read_frame(&mut self, frame: u16, out: &mut [u8; FRAME_SIZE]) -> crate::Result<()> {
        self.inner.read_frame(frame, out)
    }
    fn write_frame(&mut self, frame: u16, data: &[u8; FRAME_SIZE]) -> crate::Result<()> {
        if self.left == 0 {
            return Err(Error::NoCard);
        }
        self.left -= 1;
        self.inner.write_frame(frame, data)
    }
}

#[test]
fn overwrite_that_cannot_fit_keeps_the_old_save() {
    // Thirteen blocks belong to other saves and NAME holds one, so a 3-block
    // replacement has only two free blocks to land in. The old save used to be
    // freed before this was known.
    let mut c = fresh();
    for i in 0..13 {
        let mut other = *b"BASLUS-99999OTHER00";
        other[17] = b'0' + i / 10;
        other[18] = b'0' + i % 10;
        c.write(core::str::from_utf8(&other).unwrap(), "OTHER", b"o")
            .unwrap();
    }
    c.write(NAME, "T", b"the old save").unwrap();
    assert_eq!(c.free_blocks().unwrap(), 1);
    let before = *c.device().image();

    let big = [9u8; 20_000];
    assert_eq!(c.write(NAME, "T", &big), Err(Error::NoSpace));

    let mut buf = [0u8; 64];
    let n = c.read(NAME, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"the old save");
    assert_eq!(
        c.device().image(),
        &before,
        "a refused write touches nothing"
    );
}

#[test]
fn overwrite_survives_the_card_being_pulled_at_any_frame() {
    let old = [0x11u8; 9_000]; // two blocks
    let new = [0x22u8; 9_500]; // two blocks
    let mut base = fresh();
    base.write(NAME, "T", &old).unwrap();
    let image = *base.into_inner().image();

    let mut completed = false;
    for allowed in 0..400 {
        let dev = PullAfterWrites {
            inner: RamCard::from_image(&image).unwrap(),
            left: allowed,
        };
        let mut c = Card::new(dev);
        let result = c.write(NAME, "T", &new);

        let mut buf = [0u8; 10_000];
        let n = c
            .read(NAME, &mut buf)
            .unwrap_or_else(|e| panic!("after {allowed} writes the save is unreadable: {e:?}"));
        let got = &buf[..n];
        assert!(
            got == old || got == new,
            "after {allowed} writes the save is neither version"
        );
        if result.is_ok() {
            assert_eq!(got, new);
            completed = true;
            break;
        }
    }
    assert!(completed, "the write never completed inside 400 frames");
}

/// A card with two one-block saves, A in directory entry 0 and B in entry 1,
/// whose entry 0 link byte was flipped on its way to the card so that A claims
/// B's block as a continuation. The checksum byte no longer matches.
fn cross_linked_card() -> Card<RamCard> {
    let mut c = fresh();
    c.write(NAME, "A", b"save A").unwrap();
    c.write(NAME2, "B", b"save B").unwrap();
    set_first_link(&mut c, 0xffff, 1);
    c
}

// Change only the link, preserving the original checksum. Working with a
// single frame avoids stacking multiple 128 KiB card copies in debug builds.
fn set_first_link(c: &mut Card<RamCard>, expected: u16, link: u16) {
    let mut frame = [0; FRAME_SIZE];
    c.device().read_frame(1, &mut frame).unwrap();
    assert_eq!(&frame[8..10], &expected.to_le_bytes());
    frame[8..10].copy_from_slice(&link.to_le_bytes());
    c.device().write_frame(1, &frame).unwrap();
}

#[test]
fn a_directory_entry_with_a_bad_checksum_is_refused() {
    let mut c = cross_linked_card();
    let mut list = [blank_entry(); 15];
    assert_eq!(c.list(&mut list), Err(Error::Corrupt));
    assert_eq!(c.free_blocks(), Err(Error::Corrupt));
    let mut buf = [0u8; 16];
    assert_eq!(c.read(NAME, &mut buf), Err(Error::Corrupt));
    assert_eq!(c.write(NAME2, "B", b"new B"), Err(Error::Corrupt));
}

#[test]
fn deleting_through_a_cross_linked_entry_does_not_free_the_other_save() {
    let mut c = cross_linked_card();
    assert_eq!(c.delete(NAME), Err(Error::Corrupt));
    // B's entry is intact and still reads once the damaged entry is out of the way.
    set_first_link(&mut c, 1, 0xffff);
    let mut buf = [0u8; 16];
    let n = c.read(NAME2, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"save B");
}

/// A card that stops answering reads of one frame, as when it is pulled while
/// a save streams in.
#[cfg(feature = "compress")]
struct FailRead {
    inner: RamCard,
    frame: u16,
}

#[cfg(feature = "compress")]
impl Block for FailRead {
    fn read_frame(&mut self, frame: u16, out: &mut [u8; FRAME_SIZE]) -> crate::Result<()> {
        if frame == self.frame {
            return Err(Error::NoCard);
        }
        self.inner.read_frame(frame, out)
    }
    fn write_frame(&mut self, frame: u16, data: &[u8; FRAME_SIZE]) -> crate::Result<()> {
        self.inner.write_frame(frame, data)
    }
}

#[cfg(feature = "compress")]
#[test]
fn a_card_pulled_during_a_compressed_read_reports_the_transport_error() {
    let mut data = [0u8; 512];
    for (i, b) in data[..256].iter_mut().enumerate() {
        *b = (i * 131 + 7) as u8; // incompressible half, then zeros
    }
    let mut c = fresh();
    let mut scratch = [0u8; 1024];
    c.write_compressed(NAME, "T", &data, &mut scratch).unwrap();
    // Block 1 is frames 64..128: title, icon, then the payload from frame 66.
    // The stored bytes run past frame 66 into 67.
    let image = *c.into_inner().image();
    let mut c = Card::new(FailRead {
        inner: RamCard::from_image(&image).unwrap(),
        frame: 67,
    });
    let mut buf = [0u8; 512];
    assert_eq!(c.read(NAME, &mut buf), Err(Error::NoCard));
}

#[test]
fn the_inline_directory_checksum_is_the_call_form() {
    use crate::dir::{checksum, checksum_inline};
    let mut frame = [0u8; crate::FRAME_SIZE];
    for seed in 0..64u32 {
        for (i, b) in frame.iter_mut().enumerate() {
            *b = (i as u32).wrapping_mul(seed.wrapping_mul(31) + 7) as u8;
        }
        assert_eq!(checksum_inline(&frame), checksum(&frame));
    }
}

#[test]
fn bios_options_accept_a_directory_frame_with_a_bad_checksum() {
    let mut c = cross_linked_card();
    assert_eq!(c.read_dir_with(0, DirOptions::STRICT), Err(Error::Corrupt));
    let e = c
        .read_dir_with(0, DirOptions::STRICT.accepting_bad_checksum())
        .unwrap();
    assert_eq!(e[0], 0x51);
    assert_eq!(&e[8..10], &[1, 0]);
    // find passes the damaged entry 0 and still finds B; strict refuses the walk.
    assert_eq!(
        c.find_with(NAME2.as_bytes(), DirOptions::STRICT),
        Err(Error::Corrupt)
    );
    assert_eq!(
        c.find_with(
            NAME2.as_bytes(),
            DirOptions::STRICT.accepting_bad_checksum()
        ),
        Ok(Some(1))
    );
    assert_eq!(c.find_with(NAME.as_bytes(), DirOptions::BIOS), Ok(Some(0)));
}

#[test]
fn find_with_wildcards_matches_like_the_bios() {
    let mut c = fresh();
    c.write(NAME, "A", b"a").unwrap();
    c.write(NAME2, "B", b"b").unwrap();
    let w = DirOptions::STRICT.with_wildcards();
    assert_eq!(c.find_with(b"BASLUS-99999SHEET01", w), Ok(Some(0)));
    assert_eq!(c.find_with(b"BASLUS-99999SHEET0?", w), Ok(Some(0)));
    assert_eq!(c.find_with(b"BASLUS-99999SHEET02", w), Ok(Some(1)));
    assert_eq!(c.find_with(b"BASLUS-99999SHEET?2", w), Ok(Some(1)));
    assert_eq!(c.find_with(b"BASLUS*", w), Ok(Some(0)));
    assert_eq!(c.find_with(b"*", w), Ok(Some(0)));
    assert_eq!(c.find_with(b"BASLUS-99999SHEET0*", w), Ok(Some(0)));
    // `?` is one character, not zero and not two; the whole name must be consumed.
    assert_eq!(c.find_with(b"BASLUS-99999SHEET0", w), Ok(None));
    assert_eq!(c.find_with(b"BASLUS-99999SHEET0??", w), Ok(None));
    assert_eq!(c.find_with(b"BASLUS-99999SHEET001", w), Ok(None));
    assert_eq!(c.find_with(b"BASLUT*", w), Ok(None));
    // Without the option a pattern is a literal name.
    assert_eq!(c.find_with(b"BASLUS*", DirOptions::STRICT), Ok(None));
    assert_eq!(
        c.find_with(b"BASLUS-99999SHEET0?", DirOptions::STRICT),
        Ok(None)
    );
    assert_eq!(
        c.find_with(NAME.as_bytes(), DirOptions::STRICT),
        c.find(NAME.as_bytes())
    );
}

/// A two-block file whose second link points out of range (entry 0 first, link 1; entry 1
/// middle with link 0x0099).
fn bad_link_card(second_state: u8, second_link: u16) -> Card<RamCard> {
    let mut c = fresh();
    c.write(NAME, "A", &[7u8; 9000]).unwrap();
    assert_eq!(c.chain(0).unwrap().len, 2);
    let mut image = *c.into_inner().image();
    let e1 = 2 * FRAME_SIZE;
    image[e1] = second_state;
    image[e1 + 8..e1 + 10].copy_from_slice(&second_link.to_le_bytes());
    image[e1 + 127] = image[e1..e1 + 127].iter().fold(0, |a, &b| a ^ b);
    Card::new(RamCard::from_image(&image).unwrap())
}

#[test]
fn chain_with_stops_at_a_bad_link_instead_of_failing() {
    // Link out of range after the second block.
    let mut c = bad_link_card(0x52, 0x0099);
    assert_eq!(c.chain(0).err(), Some(Error::Corrupt));
    let stop = DirOptions::STRICT.stopping_at_bad_link();
    let ch = c.chain_with(0, stop).unwrap();
    assert_eq!((ch.len, &ch.blocks[..2]), (2, &[1u8, 2][..]));
    // A middle block with no link (FFFF) also ends the chain without error.
    let mut c = bad_link_card(0x52, 0xffff);
    let ch = c.chain_with(0, stop).unwrap();
    assert_eq!(ch.len, 2);
    // Strict chain_with is the old chain, error for error.
    assert_eq!(
        c.chain_with(0, DirOptions::STRICT).unwrap().len,
        c.chain(0).unwrap().len
    );
    let mut c = bad_link_card(0x52, 0x0099);
    assert_eq!(
        c.chain_with(0, DirOptions::STRICT).err(),
        Some(Error::Corrupt)
    );
}

#[test]
fn chain_with_stops_at_a_loop_after_fifteen_blocks() {
    // The second block links back to the first: strict is Corrupt, the BIOS form stops at 15.
    let mut c = bad_link_card(0x52, 0x0000);
    assert_eq!(c.chain(0).err(), Some(Error::Corrupt));
    let ch = c.chain_with(0, DirOptions::BIOS).unwrap();
    assert_eq!(ch.len, DATA_BLOCKS);
    assert_eq!(&ch.blocks[..4], &[1, 2, 1, 2]);
}

#[test]
fn chain_with_bad_checksum_option_is_independent_of_link_option() {
    let mut c = cross_linked_card();
    // Entry 0 has a bad checksum and links to entry 1 (a first-block state, link none).
    assert_eq!(
        c.chain_with(0, DirOptions::STRICT).err(),
        Some(Error::Corrupt)
    );
    let ch = c
        .chain_with(0, DirOptions::STRICT.accepting_bad_checksum())
        .unwrap();
    assert_eq!((ch.len, ch.blocks[0], ch.blocks[1]), (2, 1, 2));
    let ch = c.chain_with(0, DirOptions::BIOS).unwrap();
    assert_eq!(ch.len, 2);
}

/// A pseudo-random directory image: damaged checksums, broken links and loops, names with and
/// without a NUL, an optional unformatted header.
fn random_directory_card(seed: &mut u32) -> RamCard {
    use crate::dir::{E_CHK, E_LINK, E_NAME, E_STATE};
    let mut next = |m: u32| {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 17;
        *seed ^= *seed << 5;
        *seed % m
    };
    let mut image = [0u8; crate::CARD_SIZE];
    image[0] = b'M';
    image[1] = if next(9) == 0 { b'X' } else { b'C' };
    const NAMES: [&[u8]; 4] = [
        b"BASLUS-00000SAVE0",
        b"BASLUS-00000SAVE1",
        b"A",
        b"01234567890123456789",
    ];
    for i in 0..DATA_BLOCKS {
        let e = &mut image[(1 + i) * FRAME_SIZE..(2 + i) * FRAME_SIZE];
        e[E_STATE] = [0x51, 0x52, 0x53, 0xa0, 0x00][next(5) as usize];
        let link = [0xffffu16, next(15) as u16, next(30) as u16, i as u16][next(4) as usize];
        e[E_LINK..E_LINK + 2].copy_from_slice(&link.to_le_bytes());
        let name = NAMES[next(4) as usize];
        e[E_NAME..E_NAME + name.len()].copy_from_slice(name);
        if next(5) == 0 {
            e[E_NAME + 20] = b'Z';
        }
        e[E_CHK] = e[..E_CHK].iter().fold(0, |a, &b| a ^ b);
        if next(4) == 0 {
            e[E_CHK] ^= 1 + next(255) as u8;
        }
    }
    RamCard::from_image(&image).unwrap()
}

#[test]
fn the_borrowed_directory_forms_equal_the_card_forms() {
    use crate::dir::{chain_in, find_in, read_into, Directory};
    const PATTERNS: [&[u8]; 9] = [
        b"BASLUS-00000SAVE0",
        b"BASLUS-0000?SAVE?",
        b"BAS*",
        b"*",
        b"?",
        b"A",
        b"A?",
        b"",
        b"01234567890123456789",
    ];
    let mut seed = 0x1234_5678u32;
    // The first sixteen cases include an unformatted card and damaged directories.
    // Jump to case 147 (the first clean checksum set) for the final Miri sample.
    let cases = if cfg!(miri) { 17 } else { 2_000 };
    let (mut unformatted, mut damaged, mut clean) = (false, false, false);
    for case in 0..cases {
        if cfg!(miri) && case == 16 {
            seed = 0x0a35_0228;
        }
        let mut c = Card::new(random_directory_card(&mut seed));
        let mut dir: Directory = [[0; FRAME_SIZE]; DATA_BLOCKS];
        let read = read_into(c.device(), DirOptions::BIOS, &mut dir);
        if !c.is_formatted().unwrap() {
            unformatted = true;
            assert_eq!(read, Err(Error::NotFormatted));
            continue;
        }
        read.unwrap();
        for (i, entry) in dir.iter().enumerate() {
            assert_eq!(*entry, c.read_dir_with(i, DirOptions::BIOS).unwrap());
        }
        for opts in [
            DirOptions::BIOS,
            DirOptions::STRICT.accepting_bad_checksum(),
        ] {
            for p in PATTERNS {
                assert_eq!(find_in(&dir, p, opts), c.find_with(p, opts).unwrap());
            }
        }
        for first in 0..DATA_BLOCKS {
            let (a, b) = (
                chain_in(&dir, first),
                c.chain_with(first, DirOptions::BIOS).unwrap(),
            );
            assert_eq!((a.len, a.blocks), (b.len, b.blocks));
        }
        let strict = read_into(c.device(), DirOptions::STRICT, &mut dir);
        let any_bad = (0..DATA_BLOCKS).any(|i| c.read_dir(i).is_err());
        assert_eq!(strict.is_err(), any_bad);
        damaged |= any_bad;
        clean |= !any_bad;
    }
    assert!(unformatted && damaged && clean);
}

/// How [`FailingCard`] misbehaves at its chosen transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    /// Nothing answers from there on.
    Pulled,
    /// One transaction fails and the card then answers again.
    Glitch,
    /// The write is acknowledged and not kept.
    LostWrite,
    /// The write is acknowledged with one bit wrong.
    BadWrite,
}

/// A card that fails at transaction `at`, reads and writes counted alike.
struct FailingCard {
    inner: RamCard,
    fault: Fault,
    at: usize,
    count: usize,
    hit: bool,
}

impl FailingCard {
    fn new(image: &[u8], fault: Fault, at: usize) -> Self {
        FailingCard {
            inner: RamCard::from_image(image).unwrap(),
            fault,
            at,
            count: 0,
            hit: false,
        }
    }

    fn fails_now(&mut self, write: bool) -> bool {
        let n = self.count;
        self.count += 1;
        let fails = match self.fault {
            Fault::Pulled => n >= self.at,
            Fault::Glitch => n == self.at,
            // The first write at or after the chosen transaction.
            Fault::LostWrite | Fault::BadWrite => write && !self.hit && n >= self.at,
        };
        self.hit |= fails;
        fails
    }
}

impl Block for FailingCard {
    fn read_frame(&mut self, frame: u16, out: &mut [u8; FRAME_SIZE]) -> crate::Result<()> {
        if self.fails_now(false) {
            out.fill(0xff);
            return Err(Error::NoCard);
        }
        self.inner.read_frame(frame, out)
    }
    fn write_frame(&mut self, frame: u16, data: &[u8; FRAME_SIZE]) -> crate::Result<()> {
        if !self.fails_now(true) {
            return self.inner.write_frame(frame, data);
        }
        match self.fault {
            Fault::Pulled | Fault::Glitch => Err(Error::NoCard),
            Fault::LostWrite => Ok(()),
            Fault::BadWrite => {
                let mut data = *data;
                data[8] ^= 0x10;
                self.inner.write_frame(frame, &data)
            }
        }
    }
}

const OTHER_BEFORE: &str = "BASLUS-99999OTHER01";
const OTHER_AFTER: &str = "BASLUS-99999OTHER02";

/// NAME holds two blocks between two other games' saves. Directory entries: OTHER_BEFORE 0 and 1,
/// NAME 2 and 3, OTHER_AFTER 4.
fn shared_card(old: &[u8]) -> std::vec::Vec<u8> {
    let mut c = fresh();
    c.write(OTHER_BEFORE, "A", &[0xa1; 9_000]).unwrap();
    c.write(NAME, "T", old).unwrap();
    c.write(OTHER_AFTER, "B", &[0xb2; 700]).unwrap();
    c.into_inner().image().to_vec()
}

/// The other games' directory entries and blocks are the bytes they were.
fn assert_others_untouched(before: &[u8], after: &[u8], what: &str) {
    const BLOCK: usize = FRAMES_PER_BLOCK * FRAME_SIZE;
    assert_eq!(before[..FRAME_SIZE], after[..FRAME_SIZE], "{what}: header");
    for index in [0, 1, 4] {
        let entry = (1 + index) * FRAME_SIZE;
        assert_eq!(
            before[entry..entry + FRAME_SIZE],
            after[entry..entry + FRAME_SIZE],
            "{what}: entry {index}"
        );
        let block = (1 + index) * BLOCK;
        assert!(
            before[block..block + BLOCK] == after[block..block + BLOCK],
            "{what}: block {index}"
        );
    }
}

/// Run `operation` with the fault at every transaction until it finishes without meeting it.
/// `check` sees the result and the card image as it is left.
fn at_every_transaction(
    image: &[u8],
    fault: Fault,
    operation: impl Fn(&mut Card<FailingCard>) -> crate::Result<()>,
    check: impl Fn(crate::Result<()>, &[u8], &str),
) -> usize {
    for at in 0.. {
        let mut card = Card::new(FailingCard::new(image, fault, at));
        let result = operation(&mut card);
        let device = card.into_inner();
        let what = std::format!("{fault:?} at {at}");
        assert_others_untouched(image, device.inner.image(), &what);
        if !device.hit {
            assert_eq!(result, Ok(()), "{what}");
            return at;
        }
        check(result, device.inner.image(), &what);
    }
    unreachable!()
}

#[test]
fn a_card_failing_at_any_transaction_keeps_every_save() {
    let (old, new) = ([0x11u8; 9_000], [0x22u8; 10_000]);
    let image = shared_card(&old);
    for fault in [Fault::Pulled, Fault::Glitch] {
        let runs = at_every_transaction(
            &image,
            fault,
            |c| c.write(NAME, "T", &new),
            |result, after, what| {
                assert_eq!(result, Err(Error::NoCard), "{what}");
                let mut c = Card::new(RamCard::from_image(after).unwrap());
                let mut buf = [0u8; 10_000];
                let n = c.read(NAME, &mut buf).unwrap();
                assert!(buf[..n] == old || buf[..n] == new, "{what}");
                // The next attempt on the same card succeeds and leaves no block behind.
                c.write(NAME, "T", &new).unwrap();
                assert_eq!(c.free_blocks(), Ok(DATA_BLOCKS - 5), "{what}");
                assert_eq!(c.validate_filesystem(), Ok(()), "{what}");
            },
        );
        assert!(runs > 80, "{runs} transactions");
    }
}

#[test]
fn a_write_keeps_the_old_save_when_the_card_loses_a_frame() {
    let (old, new) = ([0x11u8; 9_000], [0x22u8; 10_000]);
    let image = shared_card(&old);
    for fault in [Fault::LostWrite, Fault::BadWrite] {
        at_every_transaction(
            &image,
            fault,
            |c| c.write(NAME, "T", &new),
            |result, after, what| {
                assert_eq!(result, Err(Error::BadChecksum), "{what}");
                let mut c = Card::new(RamCard::from_image(after).unwrap());
                let mut buf = [0u8; 10_000];
                match c.read(NAME, &mut buf) {
                    Ok(n) => assert!(buf[..n] == old || buf[..n] == new, "{what}"),
                    // A damaged directory entry stops every walk and is reported, never guessed at.
                    Err(e) => assert_eq!((fault, e), (Fault::BadWrite, Error::Corrupt), "{what}"),
                }
            },
        );
    }
}

#[test]
fn a_failed_delete_or_read_never_touches_another_save() {
    let old = [0x11u8; 9_000];
    let image = shared_card(&old);
    for fault in [Fault::Pulled, Fault::Glitch] {
        at_every_transaction(
            &image,
            fault,
            |c| c.delete(NAME),
            |result, _, what| assert_eq!(result, Err(Error::NoCard), "{what}"),
        );
        at_every_transaction(
            &image,
            fault,
            |c| {
                let mut buf = [0u8; 9_000];
                let n = c.read(NAME, &mut buf)?;
                assert_eq!(buf[..n], old);
                Ok(())
            },
            |result, after, what| {
                assert_eq!(result, Err(Error::NoCard), "{what}");
                assert!(after == image, "{what}: a read wrote");
            },
        );
    }
}

/// The card left when a save of NAME is cut off after each of its frame writes, the card then
/// answering again: one image per cut point, and last the finished save.
fn cut_saves(
    image: &[u8],
    save: impl Fn(&mut Card<CutCard>) -> crate::Result<()>,
) -> std::vec::Vec<std::vec::Vec<u8>> {
    let mut cards = std::vec::Vec::new();
    for writes in 0.. {
        let mut c = Card::new(CutCard(RamCard::from_image(image).unwrap(), writes));
        let result = save(&mut c);
        let after = c.into_inner().0.image().to_vec();
        assert_others_untouched(image, &after, "cut save");
        cards.push(after);
        if result.is_ok() {
            return cards;
        }
        assert_eq!(result, Err(Error::NoCard));
    }
    unreachable!()
}

/// A card that takes this many more frame writes.
struct CutCard(RamCard, usize);

impl Block for CutCard {
    fn read_frame(&mut self, frame: u16, out: &mut [u8; FRAME_SIZE]) -> crate::Result<()> {
        self.0.read_frame(frame, out)
    }
    fn write_frame(&mut self, frame: u16, data: &[u8; FRAME_SIZE]) -> crate::Result<()> {
        self.1 = self.1.checked_sub(1).ok_or(Error::NoCard)?;
        self.0.write_frame(frame, data)
    }
}

/// Entries that are continuations no first entry reaches.
fn stranded(image: &[u8]) -> std::vec::Vec<usize> {
    let mut c = Card::new(RamCard::from_image(image).unwrap());
    let mut reached = [false; DATA_BLOCKS];
    for i in 0..DATA_BLOCKS {
        if c.read_dir(i).unwrap()[dir::E_STATE] == dir::ST_FIRST {
            let chain = c.chain(i).unwrap();
            for &block in &chain.blocks[..chain.len] {
                reached[block as usize - 1] = true;
            }
        }
    }
    (0..DATA_BLOCKS)
        .filter(|&i| !reached[i] && !dir::is_free(c.read_dir(i).unwrap()[dir::E_STATE]))
        .collect()
}

fn assert_save_recovers(image: &[u8], card: &[u8], new: &[u8; 18_000], what: &str) {
    let mut c = Card::new(RamCard::from_image(card).unwrap());
    c.write(NAME, "T", new).unwrap();
    assert_eq!(c.validate_filesystem(), Ok(()), "{what}");
    assert_eq!(c.free_blocks(), Ok(DATA_BLOCKS - 6), "{what}");
    let mut buf = [0u8; 18_000];
    assert_eq!(c.read(NAME, &mut buf), Ok(new.len()), "{what}");
    assert!(buf == *new, "{what}");
    assert_others_untouched(image, c.device().image(), what);
}

fn assert_delete_recovers(image: &[u8], card: &[u8], what: &str) {
    let mut c = Card::new(RamCard::from_image(card).unwrap());
    c.delete(NAME).unwrap();
    assert_eq!(c.validate_filesystem(), Ok(()), "{what}");
    assert_eq!(c.free_blocks(), Ok(DATA_BLOCKS - 3), "{what}");
    assert_others_untouched(image, c.device().image(), what);
}

#[test]
fn blocks_stranded_at_any_cut_are_taken_back_even_when_the_recovery_is_cut_too() {
    // Two blocks replaced by three, so a cut can fall before, between and after two continuations.
    let (old, new) = ([0x11u8; 9_000], [0x22u8; 18_000]);
    let image = shared_card(&old);
    let mut seen = 0;
    let cut = cut_saves(&image, |c| c.write(NAME, "T", &new));
    for (at, card) in cut.iter().enumerate() {
        seen = seen.max(stranded(card).len());
        // A second save cut anywhere, a delete cut anywhere, then a save or delete that finishes.
        // Only the directory matters to what is taken back, so repeats of one are skipped.
        let mut again = cut_saves(card, |c| c.write(NAME, "T", &old));
        again.extend(cut_saves(card, |c| c.delete(NAME)));
        again.dedup_by(|a, b| a[..16 * FRAME_SIZE] == b[..16 * FRAME_SIZE]);
        for (then, card) in again.iter().enumerate() {
            let what = std::format!("cut at {at}, then at {then}");
            assert_save_recovers(&image, card, &new, &what);
            assert_delete_recovers(&image, card, &what);
        }
    }
    assert_eq!(seen, 2, "the cut points leave one and two blocks behind");
}

#[test]
fn a_stranded_block_that_is_not_this_files_is_left_alone() {
    let mut c = fresh();
    c.write(OTHER_BEFORE, "A", &[0xa1; 9_000]).unwrap();
    // Two continuations no file reaches: another file's, and one with no owner written.
    let lone = |c: &mut Card<RamCard>, index: usize, owner: &[u8]| {
        let mut e = [0u8; FRAME_SIZE];
        e[dir::E_STATE] = dir::ST_LAST;
        e[dir::E_LINK..dir::E_LINK + 2].fill(0xff);
        e[dir::E_OWNER..dir::E_OWNER + owner.len()].copy_from_slice(owner);
        e[dir::E_CHK] = dir::checksum(&e);
        c.device().write_frame(1 + index as u16, &e).unwrap();
        e
    };
    let theirs = lone(&mut c, 5, NAME2.as_bytes());
    let unknown = lone(&mut c, 6, b"");
    let longer = lone(&mut c, 7, std::format!("{NAME}X").as_bytes());
    let ours = lone(&mut c, 8, NAME.as_bytes());
    c.write(NAME, "T", &[1; 100]).unwrap();
    assert_eq!(c.find(NAME.as_bytes()), Ok(Some(8)), "reused in place");
    c.delete(NAME).unwrap();
    for (index, entry) in [(5, theirs), (6, unknown), (7, longer)] {
        assert_eq!(c.read_dir(index), Ok(entry));
    }
    // A block that carries our name but belongs to another file's chain is that file's.
    let mut c = fresh();
    c.write(OTHER_BEFORE, "A", &[0xa1; 9_000]).unwrap();
    assert_eq!(lone(&mut c, 1, NAME.as_bytes()), ours);
    let before = c.device().image().to_vec();
    c.write(NAME, "T", &[1; 100]).unwrap();
    c.delete(NAME).unwrap();
    assert_eq!(c.read_dir(1), Ok(ours));
    let mut buf = [0u8; 9_000];
    assert_eq!(c.read(OTHER_BEFORE, &mut buf), Ok(9_000));
    assert_eq!(
        before[..3 * FRAME_SIZE],
        c.device().image()[..3 * FRAME_SIZE]
    );
    // With a chain on the card that cannot be followed, nothing is taken back.
    let kept = lone(&mut c, 9, NAME.as_bytes());
    let mut broken = c.read_dir(0).unwrap();
    broken[dir::E_LINK] = 14; // a free entry
    broken[dir::E_CHK] = dir::checksum(&broken);
    c.device().write_frame(1, &broken).unwrap();
    c.write(NAME, "T", &[1; 100]).unwrap();
    c.delete(NAME).unwrap();
    assert_eq!(c.read_dir(9), Ok(kept));
}

/// How many files the card lists.
fn files_on(card: &[u8]) -> usize {
    let mut c = Card::new(RamCard::from_image(card).unwrap());
    c.list(&mut [blank_entry(); DATA_BLOCKS]).unwrap()
}

/// Save `new` as NAME with a job of `N` queue frames: the frames it queued and the card after.
fn save_by_job<const N: usize>(card: &[u8], new: &[u8]) -> (usize, std::vec::Vec<u8>) {
    let mut job = std::boxed::Box::new(CardJob::<N>::new());
    let mut device = RamCard::from_image(card).unwrap();
    let (mut now, mut queued) = (0, 0);
    job.begin();
    loop {
        now += 100;
        match job.step(&mut device, now).unwrap() {
            Step::NeedsPlan => {
                job.plan(|c| c.write(NAME, "T", new)).unwrap();
                queued = job.queued();
            }
            Step::Done => return (queued, device.image().to_vec()),
            _ => {}
        }
    }
}

#[test]
fn recovering_a_stranded_block_needs_no_longer_job_queue() {
    const QUEUE: usize = queue_frames(10_000);
    let (old, new) = ([0x11u8; 9_000], [0x22u8; 10_000]);
    let image = shared_card(&old);
    for card in cut_saves(&image, |c| c.write(NAME, "T", &new)) {
        let (queued, after) = save_by_job::<QUEUE>(&card, &new);
        // Only a cut right after the new save appears leaves a second whole copy to release.
        let second_copy = files_on(&card) - files_on(&image);
        assert!(queued <= QUEUE - 2 + 2 * second_copy, "{queued}");
        assert_eq!(stranded(&after), []);
        assert_eq!(files_on(&after), 3);
    }
}

/// `write` against the one-pass, byte-at-a-time writer it replaced, around
/// every frame and block edge, onto a fresh card and over an older copy.
#[test]
fn write_sends_what_the_one_pass_writer_sent() {
    extern crate std;
    let mut data = std::vec![0u8; 3 * 8192];
    for (i, b) in data.iter_mut().enumerate() {
        *b = (i * 7 + 1) as u8;
    }
    // Container header 16 bytes, two title frames, 128-byte frames, 8 KiB blocks.
    for len in [
        0,
        1,
        111,
        112,
        113,
        240,
        7920,
        7921,
        7936,
        16_112,
        16_113,
        3 * 8192,
    ] {
        for older in [None, Some(5_000usize)] {
            let mut stepped = std::boxed::Box::new(fresh());
            stepped.write(NAME2, "other", b"kept").unwrap();
            if let Some(n) = older {
                stepped.write(NAME, "T", &data[..n]).unwrap();
            }
            let mut reference =
                std::boxed::Box::new(Card::new(RamCard::from_image(stepped.dev.image()).unwrap()));
            stepped.write(NAME, "title", &data[..len]).unwrap();
            reference
                .reference_write(NAME, "title", &data[..len])
                .unwrap();
            assert!(
                stepped.dev.image() == reference.dev.image(),
                "{len} {older:?}"
            );
        }
    }
}

/// A card that keeps the frames written to it in order.
struct WriteLog(RamCard, std::vec::Vec<(u16, [u8; FRAME_SIZE])>);

impl Block for WriteLog {
    fn read_frame(&mut self, frame: u16, out: &mut [u8; FRAME_SIZE]) -> crate::Result<()> {
        self.0.read_frame(frame, out)
    }
    fn write_frame(&mut self, frame: u16, data: &[u8; FRAME_SIZE]) -> crate::Result<()> {
        self.1.push((frame, *data));
        self.0.write_frame(frame, data)
    }
}

/// The same frames in the same order as the one-pass forms, on the card every cut of a save
/// leaves: two copies, stranded blocks and none.
#[test]
fn write_and_delete_recover_a_cut_save_with_the_frames_of_the_one_pass_forms() {
    let (old, new) = ([0x11u8; 9_000], [0x22u8; 18_000]);
    let mut seen = 0;
    for card in cut_saves(&shared_card(&old), |c| c.write(NAME, "T", &new)) {
        seen = seen.max(stranded(&card).len());
        // `None` deletes the save.
        for data in [Some(&new[..]), Some(&old[..700]), None] {
            let log = |reference: bool| {
                let device = WriteLog(RamCard::from_image(&card).unwrap(), std::vec::Vec::new());
                let mut c = Card::new(device);
                match (data, reference) {
                    (Some(data), false) => c.write(NAME, "T", data),
                    (Some(data), true) => c.reference_write(NAME, "T", data),
                    (None, false) => c.delete(NAME),
                    (None, true) => c.reference_delete(NAME),
                }
                .unwrap();
                c.into_inner().1
            };
            assert!(log(false) == log(true));
        }
    }
    assert!(seen >= 2, "{seen} stranded");
}

/// A save cut off right after the new file appears leaves two whole copies. A job with the
/// queue `queue_frames` asks for must still be able to save, or the player never can again.
#[test]
fn the_plain_job_queue_saves_over_every_cut_off_save() {
    let (old, new) = ([0x11u8; 9_000], [0x22u8; 9_000]);
    let image = shared_card(&old);
    for (at, card) in cut_saves(&image, |c| c.write(NAME, "T", &new))
        .iter()
        .enumerate()
    {
        let (queued, after) = save_by_job::<{ queue_frames(9_000) }>(card, &new);
        assert!(queued <= queue_frames(9_000), "cut at {at}: {queued}");
        assert_eq!(files_on(&after), files_on(&image), "cut at {at}");
    }
}
