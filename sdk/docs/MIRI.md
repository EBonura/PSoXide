# Miri

`make miri` runs every SDK crate's host tests, and psx-hw's, under Miri with
Stacked Borrows and again with Tree Borrows, on the nightly pinned in
`rust-toolchain.toml`. It needs `rustup component add miri`.

Pushes and pull requests run the native suite and `make miri-fast`. Both
models check psx-hw and four focused frame presentation cases. These
checks do not certify the full SDK under Miri.

At 02:23 UTC the SDK workflow runs both full models in sequence if the
default branch differs from the last successful scheduled run. Failures
retry on the next night. A new push only cancels stale push checks.

Before publishing, use **Actions → SDK → Run workflow** on the release
candidate. Verify the exact commit passed the native job and both full
models. Tag pushes also run all three jobs unconditionally. Publishing
is manual. A Miri report is a bug.

The presentation model checks all single-event positions under both interpreters.
For event pairs Miri checks simultaneous and adjacent positions at every boundary,
including both orders for GPU and VBlank events. Native tests keep every pair,
including events separated by multiple steps.

The `psx-hw` arithmetic tests use smaller deterministic inputs under Miri.
Both encoder comparisons still check every output byte and the predictor
history. The filter search tests all five filters and all thirteen shifts,
using isolated peaks to reach the rare shifts. GPU coordinates include both
endpoints and the sign transition. RAM address tests sample all three segments.
`make test` retains the full native sweeps, including one million audio blocks.

The `psx-pad` mock advances discarded status reads in a single step. Only
time and the ACK latch change during a delay. Its final status read catches
the latch even if the pulse has already ended. A regression test compares
each edge with individual reads. The hardware transport is unchanged.

In `psx-pack`, the CD seek tests keep all 200 entries and the three payloads
they load. Miri uses one byte for each unread payload. FNV tests keep every
alignment, length and two-way split. For any three-way split at a and b,
the test at length b checks the hash state after the first two pieces.
The split at b on the full length checks the final piece from that same
state. Native tests also run the literal three calls through length 67.
The word decoder compares the first 24 seeded streams under Miri and all
400 natively, with four margins and six corruption trials per stream.

The psx-rt source-tree audit runs in native tests because Miri isolation
blocks directory reads. Runtime cache tests run under both models.

In `psx-math`, Miri takes the first 256 cases of the large seeded wide
arithmetic, division and angle sweeps. It keeps the edge tables, all 4096
octant slopes and adjacent samples across every octant boundary. The
formatter checks both sides of each digit and minute-width change.
Native tests retain the full ranges, grids and both replay hashes.
Miri checks the frozen replay vectors directly.

The host tests keep the full arithmetic sweeps. In the interpreter these
tests use smaller deterministic inputs without changing the guest code.

- The XA clock compares every sector remainder across two consecutive
  seconds at both speeds. It also checks the disc endpoint, the millisecond
  wrap, the 32-bit edges and 256 pseudo-random sectors per rate.
- XA stop tests count every wait while the fake drive is stuck. The
  interpreter keeps all 60 polls and uses 64 spins on the last poll.
  Native tests and the console keep the full two million spins.
- The effect generators and FNV prime calculation use 256 steps. The
  signed spread checks and explicit FNV edge cases still run in full.
- Polygon clipping uses 256 polygons in both traversal directions, with
  both checked and unchecked writes compared against the copying version.
- Panning keeps every sampled level at 17 bearings including both endpoints
  and centre. Distance attenuation keeps both input distributions for each
  mode and checks the five distances around each cutoff in five directions.

The GTE normalization replay checks a shared 256-vector prefix digest.
The native run continues to the original 40,000-vector digest. The memory
card directory comparison runs all 2,000 seeded images natively. Miri uses
the first 16 and the first image with all checksums intact. Both paths
require clean, damaged and unformatted images and compare every lookup
pattern, entry and chain on each formatted card.

Two flags apply to both models:

- `-Zmiri-permissive-provenance`: a DMA link is a 24-bit integer on the
  console, so the ordering-table and chain code turns addresses into
  integers and back on purpose.
- `-Zmiri-ignore-leaks`: tests leak boxes on purpose to get the
  `&'static [u8]` blobs the asset parsers take. A leak is not undefined
  behaviour.

## Skipped under Miri

Exhaustive sweeps (every Q11 code, every shift, hundreds of thousands of
random oracle inputs) take minutes to tens of minutes each when interpreted.
They carry `#[cfg_attr(miri, ignore = "...")]`, so Miri reports them as
ignored and `make test` still runs them natively. They check arithmetic over
a domain; the memory accesses they share are covered by smaller tests that
Miri does run.

Add the attribute only to a sweep whose memory behaviour another test
already covers, and keep the reason string.
