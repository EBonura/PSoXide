# Miri

`make miri` runs every SDK crate's host tests, and psx-hw's, under Miri with
Stacked Borrows and again with Tree Borrows, on the nightly pinned in
`rust-toolchain.toml`. It needs `rustup component add miri`. CI runs
`make miri-stacked` and `make miri-tree` in parallel. A newer push to the
same branch or update to the same pull request supersedes its previous
Miri jobs, separately for each borrow model. Native checks and tagged
releases still run on every revision. A Miri report is a bug.

The `psx-hw` arithmetic tests use smaller deterministic inputs under Miri.
Both encoder comparisons still check every output byte and the predictor
history. The filter search tests all five filters and all thirteen shifts,
using isolated peaks to reach the rare shifts. GPU coordinates include both
endpoints and the sign transition. RAM address tests sample all three segments.
`make test` retains the full native sweeps, including one million audio blocks.

In `psx-math`, Miri takes the first 256 cases of the large seeded wide
arithmetic, division and angle sweeps. It keeps the edge tables, all 4096
octant slopes and adjacent samples across every octant boundary. The
formatter checks both sides of each digit and minute-width change.
Native tests retain the full ranges, grids and both replay hashes.
Miri checks the frozen replay vectors directly.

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
