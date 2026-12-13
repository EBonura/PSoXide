# Known issues

Defects found while working on something else, written down with what was
measured, so they are not lost. Each says whether it is fixed.

## psx-asset HMA1 playback beyond frame 512

Fixed in both packed and unpacked decoders. With a Q15 rate of `0x7fff`,
the old product first overflowed at `pos_q8 = 131,077`. Debug builds
panicked and release builds sampled an earlier segment.

Both readers now use `segment_position` in `sdk/crates/psx-asset/src/hma1.rs`.
It takes the segment index and fraction from the full `psx_math::WideU`
product. A host reference checks rates up to `0xffff` and positions through
`u32::MAX`. The decoder tests also check that both key formats hold the
last pose beyond the clip. Guest cycle and code size changes remain unmeasured.
