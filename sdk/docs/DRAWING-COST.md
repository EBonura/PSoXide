# What drawing costs on a console

Numbers from hardware test 3.2, run on one PAL SCPH-9002 in NTSC mode on 27 December 2026.
Every figure is the console's own count in CPU clocks (33.87 MHz) for a whole drawing list,
divided where it says so. The record number (four hex digits) is the test's own; the
full list of values is not in this repository. Anything that is only a reading of the numbers
is marked **guess**.

The GPU draws while the CPU builds the next frame, so GPU time only costs frame rate when the
frame waits for the GPU. Whole game views agree with the emulator to about 4 percent
(records 0x1196, 0x11A6, 0x11B6, 0x11C6), so the emulator's frame timings are good for
pictures as a whole. The cases below are the ones where it is not, or where a choice in the
code changes the cost.

## Lines: draw them across, not down

Sixty-four lines of each kind:

| Record | Line | Clocks | Per line |
|---|---|---|---|
| 0x115F | flat, 290 pixels across | 19,621 | 307 |
| 0x1161 | flat, 200 pixels down | 62,774 | 981 |
| 0x1163 | flat, slanted 290 by 200 | 64,941 | 1,015 |
| 0x1162 | shaded, 200 down | 62,869 | 982 |
| 0x1165 | flat, short (8 by 4) | 2,525 | 39 |
| 0x1169 | flat, all outside the picture | 2,382 | 37 |

A line across costs about one clock a pixel. A line that goes down costs about five clocks a
row, and a slanted line costs what its rows cost, so lines down or slanted are about three
times as dear as lines across of similar length. The emulator charges a slanted line like one
across (17,500 for both), so a debug overlay or wireframe that looks cheap there is not.
Where a line can be drawn as a thin rectangle or a strip of quads across, that is cheaper for
anything that runs mostly down.

## Slivers

A triangle 290 pixels long and four high (24 of them):

| Record | Face | Clocks | Per face | Emulator |
|---|---|---|---|---|
| 0x10D8 | flat sliver | 6,682 | 278 | 4,124 |
| 0x10D9 | Gouraud textured sliver | 13,015 | 542 | 7,886 |

The console takes 1.6 times what the emulator says. A sliver covers almost nothing but still
pays for every row and the long edge, so a mesh that leaves many slivers on screen (fans from
one corner, far T-junction fixes, the slivers of crack sealing) costs more than its pixel
count suggests.

## See-through rectangles and see-through textured faces

Twenty-four rectangles (GP0 60h to 66h):

| Size | Solid textured | See-through textured | Ratio |
|---|---|---|---|
| 16x16 | 4,551 (0x1151) | 7,866 (0x1153) | 1.73 |
| 64x64 | 55,753 (0x1156) | 88,744 (0x1158) | 1.59 |
| 255x200 | 1,458,736 (0x115B) | 1,818,770 (0x115D) | 1.25 |

A see-through rectangle has to read the picture under it, and on the console that costs
1.25 to 1.75 times a solid one; the emulator charges nothing for it on textured rectangles.
Untextured see-through rectangles cost about the same on both (0x1155: 88,779). Particles,
smoke and HUD panels drawn as see-through rectangles are the usual place this shows. Keep
them small, or few, or solid where the look allows.

Gouraud textured *polygons* seen through cost 4 to 5 percent more than solid ones when they
are square (0x10D3 against 0x10C3, 0x10D4 against 0x10C4), but a tall thin one, 8x200, costs
1.47 times as much (0x10D7: 89,441 against 0x10C7: 60,692).

## Faces cut at the edge of the picture

Twenty-four flat faces, each with 64x64 pixels inside the picture and 440 more past one edge:

| Record | Cut on | Clocks | Against all inside (0x1004: 59,639) |
|---|---|---|---|
| 0x100E | right | 58,191 | none |
| 0x1009 | left | 68,741 | +15 percent |
| 0x1013 | top | 70,498 | +18 percent |
| 0x101D | corner (left and top) | 74,024 | +24 percent |

The same with Gouraud textured faces: left +18 percent, corner +19, top +8, right none
(0x1044, 0x1058, 0x104E, 0x1049 against 0x103F). Up to 128 pixels past the edge costs
little (+3 percent at 128 on the left, 0x1007). **Guess:** the GPU skips what lies right of
the drawing area at no cost but walks rows above it and columns left of it. A floor or wall
that reaches far past the left or top of the screen is worth cutting on the CPU when its
part outside is large.

## Faces completely outside

Twenty-four faces wholly outside the drawing area:

| Record | Face | Clocks | Per face |
|---|---|---|---|
| 0x1088 | flat 16x16, right | 2,023 | 84 |
| 0x108F | flat 200x200, left | 15,026 | 626 |
| 0x1090 | flat 200x200, right | 10,237 | 427 |
| 0x1092 | flat 200x200, bottom | 6,088 | 254 |
| 0x10A2 to 0x10A9 | Gouraud textured 16x16 or 64x64, any side | 13,038 to 13,260 | about 545 |
| 0x10AA | Gouraud textured 200x200, left | 20,161 | 840 |

That is cheap but not free: a Gouraud textured face outside costs about what a visible 4x4
one does (0x10C0: 12,930 for 24, 539 each). Drop faces outside the screen when the test
costs next to nothing, typically when the projected corners are already in registers.

## State commands between faces: GP0(E1), GP0(E2), GP0(E6)

Sixty-four Gouraud textured quads with one command between each:

| Between | after 8x8 quads | per command | after 48x48 quads | per command |
|---|---|---|---|---|
| nothing | 34,288 (0x10DE) | | 167,079 (0x10F1) | |
| GP0(E1), same value | 36,430 (0x10E0) | 33 | 182,500 (0x10F3) | 241 |
| GP0(E1), other texture page | 38,651 (0x10E1) | 68 | 222,615 (0x10F4) | 868 |
| GP0(E2), window off | 36,433 (0x10E2) | 34 | 182,474 (0x10F5) | 241 |
| GP0(E6) | 36,430 (0x10E7) | 33 | 182,442 (0x10FA) | 240 |
| GP0(E3), GP0(E4) or GP0(E5) | about 35,300 | 16 | about 167,050 | none |
| an empty node | 34,949 (0x10E8) | 10 | 167,041 (0x10FB) | none |

The same test also put a GP0(E2) before each of sixteen 16x32 textured triangles:
about 100 clocks a command (0x103 against 0x146 to 0x14B). A word inside a packet that is not a
command costs under a clock (0x1174 against 0x1175).

So GP0(E1), GP0(E2) and GP0(E6) cost GPU time even when they change nothing, and the cost
grows with the face drawn before them. **Guess:** the GPU finishes that face before it takes
the command, so the cost is the overlap it loses. A changed texture page costs more again
(the texture cache starts over).

What that means for code:

- Don't put a GP0(E2) in front of every textured face. The SDK's `TriTextured`,
  `TriTexturedGouraud`, `QuadTexturedGouraud` and `QuadTexturedMaterial` do. The window
  convention in `psx_gpu::prim::window` drops it from every face without a window and keeps
  the picture right: compact packets (`ClassicTriTextured`, `ClassicTriTexturedGouraud`,
  `ClassicQuadTexturedGouraud`, `QuadTextured`) for faces without one, window-scoped packets
  for faces with one. Offsets for assembly are on each type (`BYTES`, `TAG_WORDS`, `OFFSET_*`).
- The engine's affine surfaces follow it when `SurfaceProfile::window_off_between_packets` is
  set; read its documentation before setting it.
- The `*Blended` packets carry a GP0(E1) per face, because the blend equation lives there.
  Group see-through faces of one blend mode where the ordering allows, and use the opaque
  packets for opaque faces.
- In a list drawn in order (a HUD, a menu), send state only when it changes.

## The rest

Of the test's 470 drawing lists, 332 are within 5 percent of the emulator and the middle
ratio is 0.991. Small fills are cheaper on the console than the emulator says and larger ones
dearer (16x16: 998 against 1,572, 0x1140; 64x64: 5,139 against 4,036, 0x1143). Faces of 2x2
pixels, 256 of them, take 18,055 clocks (0x112A), 71 each, so a face's own setup, not its
pixels, is what small faces cost.
