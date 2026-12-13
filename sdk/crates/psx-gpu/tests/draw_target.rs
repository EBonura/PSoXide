//! Keep this in its own process because the command recorder is global.
#![allow(
    deprecated,
    reason = "compare the legacy framebuffer with DoubleBuffer"
)]

use psx_gpu::display::{DoubleBuffer, Resolution};
use psx_gpu::framebuf::FrameBuffer;
use psx_io::gpu::start_recording_raw;

#[test]
fn both_swaps_record_the_same_three_words_as_the_queued_target() {
    let mut legacy = FrameBuffer::new_strided(320, 240, 256);
    let mut queued = DoubleBuffer::with_stride(Resolution::R320X240, 256);
    let mut words = [0u32; 7];
    // SAFETY: the aligned array stays exclusively available to the recorder
    // until end, and the recording is never submitted to DMA.
    let active = unsafe { start_recording_raw(words.as_mut_ptr(), words.len()) };
    assert_eq!(legacy.begin_swap(), queued.begin_deferred_swap());
    let second = queued.draw_target_words();
    assert_eq!(legacy.begin_swap(), queued.begin_deferred_swap());
    let first = queued.draw_target_words();
    let recording = active.end().unwrap().unwrap();
    assert_eq!(recording.len_words(), 7);
    assert_eq!(&words[1..4], &second);
    assert_eq!(&words[4..7], &first);
    assert_eq!(second, [0xe304_0000, 0xe407_bd3f, 0xe508_0000]);
    assert_eq!(first, [0xe300_0000, 0xe403_bd3f, 0xe500_0000]);

    // A tag and two payload words leave no room for the final offset.
    let mut short = [0u32; 3];
    // SAFETY: as above, the entire buffer is reserved until end.
    let active = unsafe { start_recording_raw(short.as_mut_ptr(), short.len()) };
    legacy.apply_draw_target();
    assert!(active.end().is_err());
}
