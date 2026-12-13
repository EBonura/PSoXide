# psoxide-pgo

Profile-guided optimisation for PS1 guests, driven by the emulator instead of
an instrumented build. PSoXide counts every guest instruction, so a replay of
an input tape gives an exact PC histogram; this tool maps it through the
guest's DWARF into an LLVM sample profile (AutoFDO text) and rebuilds the
guest with `-Zprofile-sample-use`.

hl-psx measured +9.3% rendered FPS on the route that trained the profile and
+5.9% on one that shared no map with it. On VoXide (`hot=500`, 2026-11-27) the
profile ran 1.24% fewer instructions than the plain build on both tapes, but
where the code lands in the I-cache moves work per frame by about 1% either
way, and a profile can also turn hot copies into calls (see
"Troubleshooting"), so PGO is not a free win: every game picks its variant
with `choose`, and `off` is always one of the candidates.

`order` is a second lever: it lays functions out for the R3000's 4 KB
direct-mapped I-cache from exact per-word counts, and any variant takes it
as `+order` (see "order"). Its gains are small and per game, so it is one
more candidate for `choose`, never a default.

## What a game adds

One profile file in the repository and three Makefile targets. Everything else
(build flags, the ELF twin, replays, conversion, renaming, the link map, the
hazard patcher and scanner, the stack guard) lives here, so a fix reaches
every game with its next SDK pin.

```make
# The guest's cargo arguments, exactly as its normal build passes them.
GAME_CARGO  = build --release --features "$(FEATURES)"
PGO         = cargo run -q --release --locked --manifest-path "$(PSOXIDE)/Cargo.toml" -p psoxide-pgo --
# Committed, portable.
PGO_PROFILE = pgo/mygame.prof
# The winner from `make pgo-choose`, or off.
PGO_VARIANT = default
# Gameplay windows in port-1 polls, read once from a --route-log of each replay.
TRAIN_POLLS  = <from>..<to>
SECOND_POLLS = <from>..<to>
UNSEEN_POLLS = <from>..<to>

# Every build: CI, itch, demo disc.
compile:
	$(PGO) apply --crate game --profile "$(PGO_PROFILE)" --variant "$(PGO_VARIANT)" -- $(GAME_CARGO)

# Regenerate the committed profile.
pgo-collect:
	$(PGO) collect --crate game --frontend "$(FRONTEND)" \
		--tape tapes/route-a.pxtape --polls $(TRAIN_POLLS) \
		--tape tapes/route-b.pxtape --polls $(SECOND_POLLS) \
		--pack 'make pack EXE="$$PSOXIDE_PGO_EXE" OUT="$$PSOXIDE_PGO_DISC"' \
		--launch-arg --embedded-playtest \
		--out "$(PGO_PROFILE)" -- $(GAME_CARGO)

# Record the source of a committed profile that has none (once; see "Edits move the profile").
pgo-stamp:
	$(PGO) stamp --crate game --profile "$(PGO_PROFILE)" -- $(GAME_CARGO)

# Build every variant and gate it.
pgo-choose:
	$(PGO) choose --crate game --profile "$(PGO_PROFILE)" \
		--variant off --variant default --variant accurate --variant hot=1000 \
		--pack 'make pack EXE="$$PSOXIDE_PGO_EXE" OUT="$$PSOXIDE_PGO_DISC"' \
		--gate '"$$PSOXIDE_PGO" measure --frontend "$(FRONTEND)" --image "$$PSOXIDE_PGO_IMAGE" \
			--launch-arg --embedded-playtest --tape tapes/route-a.pxtape --polls $(TRAIN_POLLS) --name train \
		&& "$$PSOXIDE_PGO" measure --frontend "$(FRONTEND)" --image "$$PSOXIDE_PGO_IMAGE" \
			--launch-arg --embedded-playtest --tape tapes/unseen.pxtape --polls $(UNSEEN_POLLS) --name unseen' \
		-- $(GAME_CARGO)
```

**Judge gameplay, not loading.** Every tape above carries a `--polls FROM..TO`
window: the port-1 polls between the end of the loads and the end of the
route, found once from a `--route-log` of the replay (its `port1_polls`
column against the CD activity or the screen). A poll is one simulation tick,
so the same window covers the same gameplay in builds of any speed, which a
route-tick window would not. Training on it keeps CD polling loops and menus
out of the profile; gating on it keeps load times out of the verdict.

`apply` leaves the patched executable where cargo always puts it, so the
game's pack step does not change. With `--variant off` it is the plain build
plus the post-link tools, so a game can route its build through `apply`
before it has a profile.

Every link the driver makes writes its ld.lld map (`-Clink-arg=-Map`, which
does not change the emitted bytes) to
`<target>/mipsel-sony-psx/psoxide-pgo-maps/<hash>.map`, the hash naming the
crate, the cargo arguments and the rustflags, so a build cargo finds fresh
still has the map of its own link. The patcher and scanner get it as
`--map`, which proves every jump table instead of guessing from the
dispatch's block and bounds both tools to the map's `.text`: nothing in
`.data`, `.rodata` or an asset is read as code or rewritten (a static slice
of length 8 decodes as `jr zero`, and a table like that was once patched into
jumps). The stack guard gets the map to prove every scratchpad stack call
tree fits its region. A `-Map` the guest's own `build.rs` adds comes later on
the link line and wins; the driver then warns, and the patcher refuses to
run without `.text` bounds (and the stack guard refuses an image that
switches to a scratchpad stack). The guest's `build.rs` must hand the driver
the map it asks the link for.

Two conventions the guest must follow:

- **Rustflags live in `[target.mipsel-sony-psx] rustflags`** (in
  `.cargo/config.toml`, or passed with `--config` in the cargo arguments).
  The driver appends its flags with `--config`, which joins that list.
  `RUSTFLAGS` replaces every config list, so the driver refuses to run when it
  is set, and `build.rustflags` is ignored whenever a target list exists, so a
  guest that keeps its flags there loses them. If the profiling flags never
  reach rustc, the driver stops: the twin has no line tables.
- **The ELF twin.** The driver links one build as an ELF to read its DWARF.
  It appends `-Clink-arg=--oformat=elf` and sets `PSOXIDE_LINK_ELF=1`. If the
  guest's `--oformat=binary` comes from rustflags, the later flag wins and
  nothing is needed. Cargo passes build-script link arguments after rustflags,
  so a `build.rs` that adds it must skip it when the variable is set:

  ```rust
  println!("cargo:rerun-if-env-changed=PSOXIDE_LINK_ELF");
  if std::env::var_os("PSOXIDE_LINK_ELF").is_none() {
      println!("cargo:rustc-link-arg=--oformat=binary");
  }
  ```

  The driver checks the output and says so if the guest forgot.

A guest whose link writes an ELF rather than a flat binary (one with sections
stored apart from where they run: `sdk/psoxide-core.ld`, `sdk/psoxide-boot.ld`)
gets its EXE written by load address (`psx-exe`, tools/psoxide-hazard), and the
ELF kept beside it as `NAME.elf`.

A third applies only to a game that tries `+order`:

- **The link order.** An `+order` variant relinks with an ordering file the
  driver names in `PSOXIDE_LINK_ORDER`, set only for that link. It changes
  no rustflags, so only the final crate relinks, and the guest's `build.rs`
  passes it to ld.lld, in place of any ordering file of its own (ld.lld
  keeps only the last):

  ```rust
  println!("cargo:rerun-if-env-changed=PSOXIDE_LINK_ORDER");
  if let Some(order) = std::env::var_os("PSOXIDE_LINK_ORDER") {
      println!("cargo:rustc-link-arg=--symbol-ordering-file={}", order.to_string_lossy());
  }
  ```

  The file's name holds a hash of its contents, so a new order is a new
  value and cargo reruns the build script. The driver reads the relinked
  map and stops if the order was not followed, which is what a guest
  without the hook gets.

Nothing needs ignoring in git: the work directory is
`<target>/mipsel-sony-psx/release/psoxide-pgo` unless `--work` says otherwise.

## Modes

```text
psoxide-pgo collect [GUEST] --frontend PATH [--tape PATH [--polls A..B]]...
                    [--launch-arg ARG]... [--pack CMD] --out PROFILE -- CARGO-ARGS...
psoxide-pgo order   [GUEST] --frontend PATH (--tape PATH --polls A..B)... [--launch-arg ARG]...
                    [--pack CMD] [--profile PROFILE] [--variant V] --out LAYOUT -- CARGO-ARGS...
psoxide-pgo stamp   [GUEST] --profile PROFILE -- CARGO-ARGS...
psoxide-pgo bind    PROFILE TWIN.elf [--exact] [--min-bound PERCENT] [--allow-unbound]
psoxide-pgo apply   [GUEST] [--profile PROFILE] [--layout LAYOUT] [--variant V] -- CARGO-ARGS...
psoxide-pgo choose  [GUEST] --profile PROFILE [--layout LAYOUT] --gate CMD [--variant V]...
                    [--pack CMD] [--frame-budget VBLANKS] [--rank deadline|work]
                    [--ram-floor BYTES] -- CARGO-ARGS...
psoxide-pgo measure --frontend PATH --image PATH [--tape PATH] --polls A..B
                    [--launch-arg ARG]... [--name NAME] [--wait-range START..END]... [--save-logs DIR]
psoxide-pgo measure --read-logs DIR [--name NAME] [--wait-range START..END]...
psoxide-pgo search  IN.layout LINK.map IMAGE.exe LINKER-SCRIPT OUT.layout
                    (--trace NAME MAP EXE TRACE)... [--weight NAME=W]... [--threads N]
                    [--start greedy|link|recorded|resume|refill] [--share F] [--passes N] [--top N] [--offsets N]
                    [--overlays MANIFEST]
psoxide-pgo icache  LINK.map IMAGE.exe LINKER-SCRIPT (--trace NAME MAP EXE TRACE)...
                    [--order FILE]... [--at MAP EXE]... [--layout FILE]... [--functions]
                    [--overlays MANIFEST]
GUEST: [--crate DIR] [--work DIR] [--patcher PATH] [--scanner PATH] [--stack-guard PATH]
       [--linker-script PATH]
```

`CARGO-ARGS` is what follows `cargo` in the guest's own build, starting with
`build`. `--crate` is where cargo runs (default: the current directory).
The patcher, scanner and stack guard are this SDK's `tools/psoxide-hazard`
(`hazard-patch`, `hazard-scan`, `stack-guard`), run in-process: no Python or
objdump. `--patcher`, `--scanner` and `--stack-guard` swap one for a program
run as `PROGRAM EXE --map MAP` (`PROGRAM EXE MAP` for the stack guard): a
game with its own copy, or a wrapper that hands
the tool the map its own `build.rs` asks the link for, passes it here. Every tool refuses a map that
does not match the image. `--linker-script` (default: this SDK's
`sdk/psoxide.ld`, which is the one a game's `.psoxide` links) tells `+order`
which sections the script places ahead of its catch-all `*(.text .text.*)`,
where no ordering file can move them. Paths may contain spaces; `--pack` and `--gate` are shell commands, quoted by the caller.

### collect

1. Builds the guest once with `-Cdebuginfo=1 -Zdebug-info-for-profiling
   -Cstrip=none` as an ELF, keeps it as `<work>/<name>.elf`, and cuts the flat
   PSX-EXE from it (the same bytes `ld.lld --oformat=binary` writes, so every
   sampled PC is an address in the ELF by construction). The profiling flags
   do not change the code; the flat image runs and measures like a plain
   build.
2. Hazard-patches and scans the image and runs the stack guard, all with the
   twin's link map, and runs `--pack` if given, with
   `PSOXIDE_PGO_EXE` (the image) and `PSOXIDE_PGO_DISC` (a `.bin` path to
   write; the driver launches its `.cue` sibling when there is one).
3. Replays each `--tape` with `frontend launch --pc-sample-log
   --pc-sample-instructions 61` (a prime interval, so the sampler cannot fall
   into step with a loop) plus every `--launch-arg`. A tape replay stops when
   the tape runs out; the driver adds `--steps 40000000000` as a cap unless a
   launch argument sets `--steps`. With no tape, one run uses the launch
   arguments alone.

   A `--polls FROM..TO` after a tape (or on its own, for the tapeless run)
   keeps only gameplay samples. The frontend cannot start `--pc-sample-log`
   late, so the driver samples in 30-route-tick windows
   (`--pc-sample-window-log`), maps ticks to polls through a `--route-log` of
   the same replay, keeps the windows wholly inside the poll range, and stops
   the replay at `TO`. Up to one window at each end is lost to the rounding.
4. Sums the histograms, converts them, writes the portable profile to `--out`
   with the record of the source it describes (see "Edits move the profile"),
   and deletes the PC and route logs, the collect image and the disc.

After `collect` the exe at cargo's path is the ELF twin, which does not boot;
run `apply` (or the game's normal build) next.

### order

Collects the layout profile an `+order` variant places from, on the variant
it will join:

1. Builds `--variant` as `apply` does, without any `+order`, with its link
   map, and packs it if `--pack` is given.
2. Replays each `--tape` over its `--polls` window with a count for every
   word (`--pc-log-words --pc-line-log`), located as `measure` locates its
   window, and sums the counts. The frontend must list `--pc-log-words`.
3. Writes `--out` (commit it as `pgo/<game>.layout`): the features and
   variant it was collected on, then per function that ran its portable name
   (the one `rebind` uses, free of crate hashes), a hash of its code, its
   size, the count of every word that ran, and its direct calls: each
   `jal` or `j` word that ran and lands in another function (through a hazard
   trampoline, too) with its count. A `jalr` calls through a register, so
   indirect calls are invisible; the summary line counts how many ran.
   Before writing (here and in `layout`), it names every function that ran 0.05% or more of the
   instructions outside the laid-out text (a `.psx_cold.*` or data section,
   which the layout cannot place), and refuses the profile when one ran 0.5%
   or more: such a function lands wherever its section does, so whether it
   shares I-cache lines with a hot loop is luck (Half-Life's brightness curve,
   1.4% of a window, cost 3.5% of its frames that way).

The code hash masks what the linker fills in (`j`/`jal` targets, `lui`
halves and the low halves added to them), so linking in another order keeps
every hash, and a change to an instruction's opcode, registers, branch
offset or other immediates changes it.

Placement (`src/layout.rs`, ported from the study's conflict model): a
caller keeps the lines of the innermost loop around its call sites live
across every call, and each callee line is live for its own count over the
calls. Where the two share an I-cache set they refill each other; two
callees of one caller conflict the same way. Functions in the most conflict
go first, each at the word offset within the next 4 KB that costs least
against the ones already placed, the gap in front filled with the largest
cold functions that fit. Then the executed functions without call edges,
densest first, then the cold ones. Naive hot-first order and a `.text.hot`
linker-script rule both measured slower than the plain link, so neither is
offered.

```make
PGO_LAYOUT = pgo/mygame.layout
# Regenerate after code, feature, SDK or PGO_VARIANT changes (apply refuses a
# stale one), then run pgo-choose with --layout.
pgo-order:
	$(PGO) order --crate game --frontend "$(FRONTEND)" \
		--tape tapes/route-a.pxtape --polls $(TRAIN_POLLS) \
		--pack 'make pack EXE="$$PSOXIDE_PGO_EXE" OUT="$$PSOXIDE_PGO_DISC"' \
		--profile "$(PGO_PROFILE)" --variant "$(PGO_VARIANT)" --out "$(PGO_LAYOUT)" -- $(GAME_CARGO)
```

`choose` with `--layout` then decides per game, on the training polls and
on unseen ones, and `PGO_VARIANT` takes `+order` only where it wins. Give
`compile` `--layout "$(PGO_LAYOUT)"` as well; only an `+order` variant reads
it. What it did in validation, work cycles from
`measure` (frozen frontend dc3e8352, emulator d7686e6), display and VRAM
hashes equal within each game:

| game, gate polls | variant | work cycles, train | second window |
|------------------|---------|-------------------:|--------------:|
| VoXide 72ea127, `lockstep`; train and unseen tapes, polls 252..1200 | `hot=500+profi` | 896,748,060 | 711,274,599 |
| | `hot=500+profi+order` | 888,685,594 (-0.90%) | 703,015,745 (-1.16%) |
| | `off+order` | refused: 0.9% of the profile bound | |
| NitroXide b1bdd75; train tape polls 396..1200, then held-out polls 1200..1600 | `off` | 222,433,080 | 57,822,030 |
| | `hot=500+profi` | 220,804,984 | 57,236,508 |
| | `hot=500+profi+order` | 219,303,086 (-0.68%) | 57,008,541 (-0.40%) |

Each layout profile came from the training window alone and bound 100% of
its instructions; every placed function (102 on VoXide, 62 on NitroXide)
linked where the model put it. The ordered images are the size of their
variant's plain link (491,520 and 550,912 bytes) and scan clean. The
study's prototype measured -0.92%/-1.20% and -0.66%/-0.40% with the older
frontend. I-cache refill stalls were 4.8% to 11% of the study's window
cycles, so the ceiling is low.

A layout profile does not carry across builds whose code differs. In the
study, Quake's order trained on E1M1 alone measured +0.2% and +0.8% work on
E1M1 and E1M2, and its chain-route order reused on the monster-route feature
build +1.2%. The chain-route profile binds 94.4% of its instructions onto
that build (13 functions changed), so `apply` refuses it; the E1M1 one binds
fully, and only the gate can reject it (`choose` ranks it below its variant).

### search

`order`'s placement scores a layout with a model of who calls whom. It
cannot see the order in which code runs, and a direct-mapped cache misses on
exactly that: a line refills when another line of its set was fetched since
it last ran. Two placements the model scores alike can differ by several
percent of a frame. `search` scores placements by the cache itself instead: it
replays the order of every fetch through a model of the R3000's I-cache at any
set of function addresses, builds the placement from the conflicts that
replay finds and refines it. Its result is recorded in the layout profile, and
the build only reads it: no trace and no emulator are involved after the
search.

What it reads:

- **Fetch traces**, one per gameplay window: the emulator's
  `frontend launch --fetch-trace-log PATH --fetch-trace-start-route-tick N`
  (or `psoxide-gate run --fetch-trace PATH FROM..TO` for a journey). Each
  records every retired instruction as sequential runs. Trace the disc the
  layout profile was collected for, or any later link of the same code (the
  trace binds by portable name and code hash, so an ordered build serves).
- **The layout profile** the search starts from and writes back (its
  greedy placement, `--start greedy`, is the starting point), and **the link
  being placed**: the map and patched image of the build's first, unordered
  link, which is the one `place` sees.

The model is the emulator's: 256 sets of 16 bytes, a valid bit per word,
4-word fills that stream (a word every two clocks, the core running each as
it lands, a wait when execution jumps out of a line before its fill is
done). It leaves out write-buffer and DRAM-refresh waits ahead of a fill, so
it predicts about 0.85 to 0.91 of the stalls the emulator measures, at a
stable ratio. On Half-Life's 30 weight-mix draws it ranked the c4a3 and
c0a0 benchmarks in the order their measured frame rates put them (Spearman
0.99 and 0.96).

The search keeps every traced function at a target offset in the cache and
fills the gap in front of it with code no window ran, largest first. Its
objective is the sum over windows of `weight * stalls / stalls at the start`,
where the start is the `--start` placement laid out the same way.

```make
# Once per code change that moves the hot code; commit the layout it writes.
pgo-search:
	$(PGO) search pgo/mygame.layout "$(FIRST_MAP)" "$(FIRST_EXE)" "$(PSOXIDE)/sdk/psoxide.ld" \
		pgo/mygame.layout \
		--trace c4a3 "$(TRACED_MAP)" "$(TRACED_EXE)" traces/c4a3.trace \
		--trace c0a0 "$(TRACED_MAP)" "$(TRACED_EXE)" traces/c0a0.trace
```

`--threads` is how many replays run at once (all cores by default; the result
does not depend on it). The search prints each window's stalls before and
after. `--start recorded` continues from the placement a layout already
records, which is how to iterate: search, build, trace the new disc, search
again from it. `icache` scores the link as linked, an ordering file
(`--order`), another link of the same code (`--at MAP EXE`) or a layout's
placement (`--layout`) against the same traces, and `--functions` lists the
instructions each function ran in each window, which says when two runs did
different work.

For a quick additional pass on the same linked code and traces, use
`--start resume --passes 1`. This skips construction and refines the saved
order directly, including its exact gap fillers. The construction setting
`--share` has no effect here. If the traced sections no longer fit the saved
order, use `--start recorded` to reconstruct it. If only cold fillers changed,
try `--start refill`. It requires full profile binding and an unchanged
start address. It keeps matching entries in place and tries one or two
unused cold sections per gap, including linker alignment. Every traced
movable section must retain its address in the seed. Refinement can then
move sections and scores the result against the repaired seed. This
bounded search can miss a feasible fill. Fall back to a fresh greedy
search if repair fails. Always verify the final link and benchmark it.

The traces are working files (Half-Life: 105 to 125 MB each, 700 to 780
million instructions per window): delete them once the layout is committed.

How it places (`src/search/conflict.rs`). A direct-mapped set misses on a
fetch exactly when another line of that set ran since the line last did, so
against code whose addresses are known, one pass over a window counts the
stall cycles a function would add at each of the 256 line offsets: its own
fetches that some placed line of their set got in front of, and the placed
fetches that hit without it and would not with it, each at the refill cost
the fetch would pay. A test checks the pass against a full replay at every
offset.

1. **Construct.** Rank the traced functions by the refill cost of every line
   they fetch (a function cannot miss, or make another miss, more often than
   it fetches lines). The ones that carry `--share` of it (default 0.999) are
   placed, heaviest first, each at its cheapest line offset against the code
   at fixed addresses and the ones placed before it; ties go to the offset
   right after the previous one, so functions with nothing between them pack.
   The rest of the traced code leads the ordered code, packed, so its
   addresses are known from the start and no later move shifts it. The placed
   functions are then linked in the order that reaches each one's offset with
   the least cold fill: each step takes the function that lands on its offset
   (or off it by under 1% of its own fetch cost) with the shortest gap.
2. **Refine.** `--passes` times (default 4, stopping early when a pass keeps
   nothing), take the `--top` functions (default 64) by the stalls a replay
   charges them now and run the same pass for each against everything else as
   it lies, once per word phase: that predicts what each of the 1024 word
   offsets would cost. Replay the `--offsets` (default 6) it says gain most,
   none when it says nothing gains, and keep the best when the replay lowers
   the objective. A move refills only the gaps beside the function it moves,
   so the rest of the layout stays put.

The search compares the refined order with the exact greedy or recorded
start and the start rebuilt with cold gap fillers. It writes the recordable
order with the lowest weighted objective, preferring the original on ties.
A raw `--start link` has no ordering file, so only its rebuilt order competes
with the refinement. The rebuilt start still supplies the normalization
denominators. The log shows each window from the actual start to the chosen
order. Individual windows may regress even when the weighted result improves.
Weights must be finite and nonnegative with at least one positive window.

Nothing is drawn at random: the same traces and layout give the same file on
any thread count. It cannot split a function's hot and cold parts, which the
ordering file cannot do either: it places whole input sections.

Measured against the 600-round random search it replaced: Half-Life's
predicted-stall objective 1.557 against 1.628 (about 1,700 window replays
against 28,802) and a real build at 1,300,268 work per frame on c4a3 against
1,315,724 with the same picture hashes; WipEout 5.938 against 5.967 in 30
minutes against 146.

What to commit: the layout file. `search` writes the profile's own lines
unchanged, two comment lines saying how the placement was found, and the
placement: an `s` line (where the ordered sections start) and one `o` line per
listed section (code hash, size in words, the address the search scored,
portable name), in link order. `place` and `apply` link that list exactly and
print `recorded placement: N sections listed`. They refuse it, naming the
sections, when any of them is missing or its code changed, or when the code
ahead of the ordered sections changed size: the addresses are the point, so
search again. A layout without these lines places exactly as before.

The search stamp. `search` also writes one header line, right after the
profile's first line, saying the layout was searched and with what:

```text
# psoxide-pgo layout 1
# psoxide-pgo searched: method conflict passes 4
```

The method is the conflict search (the only one) and the number its
refinement passes. Layouts stamped before 2026-12-01 carry the older form
`rounds N seed N`: seed 0 is a conflict search with its passes as the rounds,
a seed above 0 the removed random search's rounds and seed. Both forms are
read the same way; `search` writes only the first. It is a comment: `place`, `apply`, `layout`,
`icache` and `search` read a stamped profile exactly as the same profile
without it (a test proves the placement identical). A second search replaces
it. `order` and `layout` write fresh counts without it, so a stamp always
means the placement in the file came from `search`. The SDK's harness reads
the same line (exact prefix `# psoxide-pgo searched: `, then either form, in
the leading comment lines): `psoxide-test install` refuses a game whose
committed layout has no stamp. A layout searched before stamps existed has its
`# placement: psoxide-pgo search, ...` comment but no stamp: search it again
to install.

A script that still passes `--rounds`, `--seed` or `--batch` (the removed
random search's options) fails with a message naming the options `search`
takes now.

**Limits.** The gap filler is code no traced window ran, and there may not
be much of it. Half-Life traces 514 KB of functions against 242 KB of cold
code, and its greedy start already spends 223 KB of that on gaps; past the
pool's end a function lands wherever the code before it ends, and a move
early in the list shifts everything after it, which the search then scores
by full replays (slower). The ordering file cannot insert padding, so a game
with little cold code gets less freedom, not a bigger image. The trace is
also only as fixed as the workload: a journey whose legs end on video frames
plays different gameplay on builds of different speed. Use poll-bound tapes
and `sync = "poll"` steps for the windows you trace and gate on.

### Code overlays

A program with code overlays (`sdk/psoxide-overlay.ld`, or an OVERLAY of its
own) links them with itself: the map lists each overlay as an output section
at the address it runs at, with its functions as sized symbols. Overlays that
are never loaded together share addresses, so one PC is different code in
different windows, and the host buffer they run over is a data symbol whose
range covers all of them. Without help, `layout` charges overlay code to that
symbol (and refuses it as unplaced), and `search` counts it as code that did
not bind, or binds it to whichever tenant the map lists first.

The game's build writes an overlay manifest next to its map, naming every
overlay by its output sections and, per profiled window, the overlays that
window runs with:

```text
# psoxide-pgo overlays 1
# overlay NAME OUTPUT-SECTION...
overlay kit.a .overlay.kit.a
overlay kit.b .overlay.kit.b
overlay menu .overlay.1
# window NAME OVERLAY...  (a bare `window NAME` loads none)
window level1 kit.a
window level2 kit.b
window title
```

The overlays are named by output section rather than by image and load
address because the map already holds every overlay function at its run
address; a name cannot drift from the link. Every declared section must be in
the map. Declare every overlay the program has, including the ones no window
loads: declared code leaves the resident sections, so no placement lists it,
moves it or fills a gap with it.

- `layout ... --window NAME LOG ... --overlays MANIFEST`: each named log's
  counts in an overlay its window loads go to that overlay's functions (the
  summary line prints instructions per overlay); the unplaced check sees only
  what is left, so the host buffer's symbol is charged only with code no
  overlay explains. Every log is named by its window (a bare `window NAME`
  line for one that loads none). Counts in a declared overlay a window does
  not load are stray: named on stderr from 0.05% of that window's
  instructions, and the window is refused when its stray counts reach 0.5%,
  like unplaced code. The layout file's format is unchanged: it lists
  resident functions only.
- `search` and `icache` with `--overlays MANIFEST`: the manifest is bound to
  the placed link and to every traced build's map, and each `--trace NAME`
  looks up `window NAME` (a name the manifest lacks is an error). A traced run
  in a loaded overlay replays at the address it ran at, a fixed occupant of
  its cache sets that the construction and refinement place resident code
  around, and is counted apart (`in its loaded overlays`); a run in an
  overlay the window does not load joins the code that did not bind, under
  the same 1% limit. Overlays a window does not load cost it nothing, and two
  windows that load different overlays at one address each see their own.

Prefer a single map per window. A route crossing a load can use one window
only if each executed overlay occupies a distinct fixed address range for
the entire trace. Declare the union, including the loader if it executes.
If two overlays reuse any address, split the trace at the change. Overlays the
program relocates at run time (loaded at an address chosen while it plays)
are not covered: the manifest names fixed run addresses.

The SDK's `.overlay.*` output sections are always fixed, even without a
manifest. Placement, search and relink checks exclude their code from the
resident ordering. This also covers an overlay whose run address overlaps
unrelated bytes stored in the EXE. Execution in an undeclared overlay range
counts as unbound in a trace. Word-count collection warns and refuses a
log if at least 0.5% of its instructions are in those ranges. Use
`layout --overlays` with named logs to identify the loaded code.

`psoxide-test layout` passes the manifest when the build names it
(`overlays`, a file inside `out`), naming each window's counts by its
`[[speed]]` or `[[trace]]` name.

### apply

Builds the ELF twin in *this* checkout, rebinds the portable profile onto its
symbols (`rebind` prints how many names bound and how many are missing), then
builds with the collect flags, `-Zprofile-sample-use=<rebound>` and the
variant's flags, and runs the hazard patcher, scanner and stack guard with
the link map. Their output is never piped, and a non-zero exit stops the
build: a swallowed failure once shipped an unpatched hl-psx exe.

Variants, joined with `+` to combine (`accurate+hot=1000`):

| variant    | extra flags                                   |
|------------|-----------------------------------------------|
| `off`      | none, and no profile: the plain build         |
| `default`  | the profile alone                             |
| `accurate` | `-Cllvm-args=-profile-sample-accurate`: code the profile never saw is treated as cold |
| `hot=N`    | `-Cllvm-args=-hot-callsite-threshold=N`: the inline budget of a call the profile calls hot (LLVM's default is 3000) |
| `noreplay` | `-Cllvm-args=-disable-sample-loader-inlining`: do not replay the profiled build's inlining; inlinee samples merge into their own functions |
| `nopgso`   | `-Cllvm-args=-pgso=false`: do not optimise profile-cold code for size |
| `profi`    | `-Cllvm-args=-sample-profile-use-profi`: infer block counts where samples are missing |
| `hotcount=N` | `-Cllvm-args=-profile-summary-hot-count=N`: a fixed count above which the profile calls code hot, in place of the one derived from the profile's own samples (see "Troubleshooting") |
| `llvm=-F`  | `-Cllvm-args=-F`, any other LLVM option (`llvm=-sample-profile-inline-size`) |

A variant that fails to build shows as a failed row in `choose` instead of
stopping it.

`+order` joins any variant, `off` included (`hot=500+profi+order`,
`off+order`), and needs `--layout`. It links the variant as above, then:

1. Binds the layout profile (see "order") onto that link by portable name
   and code hash, and prints how much bound. A function whose code differs
   gets no counts: they belong to other instructions. Below 98% of the
   profile's instructions the build stops, because a changed function is
   placed as cold, anywhere, a gap in the hot code included. A single
   function of more than 1% of the profile that does not bind stops the build
   too, however well the rest does (a hot loop placed as cold code costs
   speed with no other message). The error lists the functions that fell out,
   hottest first, with the share each had and whether its code changed.
   Regenerate the profile with `order` after code, feature or variant changes.
2. Places the functions (see "order"), writes the ordering file to the work
   directory and relinks with it (`PSOXIDE_LINK_ORDER`, above).
3. Reads the new map and stops unless every listed function is linked in the
   listed order. ld.lld ignores a name it cannot find, silently under
   `--no-warn-symbol-ordering`, and a guest without the hook links as before,
   so the map is the only proof. It also reports how many placed functions
   start where the model put them.
4. Runs the hazard patcher, scanner and stack guard on the relinked image
   with its own map.

**RAM floor.** Profile-guided inlining is chaotic in size: on hl-psx a
profile that differed by under 1% per function inlined one more call site
and cost 3.5 KB, and one final-7 source left 5,500 B free at `hot=1000`,
17,788 B at `hot=500` and 28,028 B at `hot=250`. A game that must keep RAM
free passes `--ram-floor BYTES` and a ladder of `--ram-fallback` variants:

```make
compile:
	$(PGO) apply --crate game --profile "$(PGO_PROFILE)" --variant accurate+hot=1000 \
		--ram-floor 16384 --ram-fallback accurate+hot=500 --ram-fallback accurate+hot=250 \
		-- $(GAME_CARGO)
```

`apply` reads `__bss_end` from each link's map (free = `STACK_INIT - STACK_RESERVE`, as
the map assigns them and the lowest address the stack may reach, minus
`__bss_end`; 0x801F7F00 in psoxide.ld, 256 bytes under the end of its RAM
region), ships the first variant that
keeps the floor, prints which, and writes it to `shipped-variant.txt` in the
work directory. When none does, the build stops. Record the shipped variant
with the build: a later profile can land on another rung.

### choose

Builds each `--variant` in turn, packs it if `--pack` is given, and runs
`--gate` with `PSOXIDE_PGO_VARIANT`, `PSOXIDE_PGO_EXE`, `PSOXIDE_PGO_IMAGE`
(the disc when packed, else the exe) and `PSOXIDE_PGO` (this tool, for
`measure`). The gate's exit status is pass or fail; every `key=value` line it
prints (no spaces in the value) becomes a column.

With no `--variant`, the candidates are `off`, `default`, `hot=500`,
`hot=500+profi`, `hot=500+profi+hotcount=80`, `accurate+nopgso+hot=1000` and
`accurate+nopgso+hot=1500`:
the winners so far were `hot=500+profi` on VoXide 895cb60 (see the table
under `measure`), `hot=1000` on hl-psx and cs-psx, and `accurate` with
`-pgso=false` and `hot=1500` on Cortex (see "Troubleshooting"). With
`--layout` every variant can take `+order`; with no `--variant` the
candidates add the variant the layout was collected on and that variant
with `+order`.

When the gate prints what `measure` does, `choose` ranks the passing rows
by the frames that miss their deadline. A game locked to the display shows
every frame for a whole number of vblanks, and a frame whose work overruns
the budget stays up a vblank longer, so the average work per frame is the
wrong objective: a variant can lower it and still slow the heavy frames,
which are the ones that miss. The deadline ranking orders the rows by

1. `missed`: the frames each `NAME.vblanks` column shows for longer than the
   frame budget, as a share of the frames presented;
2. `p95`, then `p99`: the gate's `frame_work_p95` and `frame_work_p99`, the
   work of the heavy frames;
3. `work`: the gate's `work_cycles`, the average.

The relative columns are against the `off` row (or the first passing row
with every ranked column), and each is averaged over the gate's replays so
every tape counts the same. The frame budget is the vblanks a frame may
take: `--frame-budget 1` for 60 fps, 2 for 30. Without it each replay's
budget is the `off` row's most common pacing, which is the rate the game is
built for, and `choose` says which it used. A game that never misses (every
row's `missed` equal) is ranked by its heavy frames, and only rows that tie
on those fall to the average.

`--rank work` orders the table by `work` alone, the ranking `choose` used
before, and `choose` prints both rankings under the table either way.
Failed rows and rows missing a ranked column go last, unranked. A gate
without `vblanks` is ranked by `work`, and one with neither stays in build
order.

**RAM.** Every row shows `free_ram`, the bytes between `__bss_end` and
`STACK_INIT - STACK_RESERVE` in that variant's link map (the figure `apply
--ram-floor` and `ram` use), and each line of the rankings ends with it. The
ranking itself does not use it: a variant that wins by a few frames and gives
up kilobytes still ranks first. A game that must keep RAM free says how much
with `--ram-floor BYTES`: a variant that links under it is listed as `refused`
with its `free_ram`, is not run through the gate, is not ranked and so never
the winner, and a line under the rankings names it. Set the floor to the free
RAM (`ram MAP`) of the build being replaced, linked with the cargo arguments `choose`
uses, to ask for a variant that is no worse in RAM.
(`--ram-fallback` belongs to `apply`; `choose` stops if given it.)

NitroXide 13f7c0e shows why (its `pgo-choose`: the six variants, the train
tape over polls 396..1200, discs with the four CD-DA songs; the frame budget
came out as 1 vblank from `off`'s pacing):

| variant                    | frames at 60 | `missed` | frame work p95 | p99     | `work`  |
|----------------------------|-------------:|---------:|---------------:|--------:|--------:|
| `off`                      | 748 of 775   | 3.48%    | 551,458        | 626,608 | 323,407,463 cycles |
| `hot=500+profi`            | 676 of 739   | 8.53%    | 561,066        | 617,028 | -4.74%  |
| `accurate+nopgso+hot=1000` | 670 of 736   | 8.97%    | 561,789        | 613,121 | -5.90%  |
| `accurate+nopgso+hot=1500` | 650 of 726   | 10.47%   | 562,868        | 617,027 | -6.75%  |
| `hot=500`                  | 646 of 724   | 10.77%   | 565,134        | 619,411 | -6.55%  |
| `default`                  | 606 of 704   | 13.92%   | 569,268        | 632,913 | -8.22%  |

Ranked by average work, `default` won by 8.22%, and it shows the fewest
frames at 60. Every profiled variant does less work on average and more on
the frames at p95, and those decide which frames make the vblank (at p99,
past the frames that miss, most do a little less).

The gate is the game's own judgement, so it should replay a training tape
*and* one the profile never saw, and check correctness (hashes, poll-bound
state) as well as speed. PSoXide-editor's
`docs/measuring-guest-performance-2026-09-17.md` explains why final-frame
hashes alone mislead. Commit the winner as the game's `PGO_VARIANT`, `off`
included.

### measure

For quick iterations, `measure` and `order` accept `--single-pass` with
frontends that list `--profile-start-poll` in `launch --help`. Counting
starts at the first route tick reaching the requested poll. The default
still runs a separate locating replay and checks that the two runs agree
at that tick. Use the default for repeatability checks. A single-pass
capture records version 2 and omits the independent locating log.

For repeated analysis, append `--save-logs DIR` to a normal measurement.
Use a new local directory per image, tape and phase. The directory holds
raw RAM, route logs, counts, samples, and a manifest.
Keep it out of source control. A 948-frame VoXide run used 106 MiB. A failed capture can leave an incomplete
directory. Only a successful run writes the manifest.

```sh
psoxide-pgo measure --frontend "$frontend" --image "$image" --tape "$tape" \
    --polls 252..1200 --name scene --save-logs target/scene-0
psoxide-pgo measure --read-logs target/scene-0 --name scene
```

The second command checks the saved files and recomputes scores without
running the emulator. Supply any `--wait-range` arguments again to use
them. The saved window and final hashes are fixed. This is analysis of
one prior replay. A different image, tape, configuration or phase needs
fresh measurement. The checksums detect accidental changes. They cannot establish provenance.

Replays `--image` and prints `NAME.key=value` lines for a gate. The first
group covers the route ticks that ran wholly inside the `--polls` window
(one route tick of resolution at each end):

| key      | meaning |
|----------|---------|
| `ticks`  | route ticks (vblanks) the window took: lower is faster for a guest that never waits on vblank |
| `flips`  | ticks in which the display start changed: rendered frames, for a guest that renders at most once per tick |
| `cycles` | bus cycles in those ticks |
| `icache` | I-cache refill stall cycles in those ticks |
| `frame_p50`, `frame_p95` | bus cycles from one flip to the next (the median and 95th percentile): how long each frame stayed on screen, which is what a player sees |
| `vblanks` | how many route ticks each frame stayed on screen, as `vblanks:frames` pairs (`2:937,3:6` is 937 frames at 30 fps and 6 at 20): the deadline `choose` ranks by |
| `vram`, `display` | the frontend's `--dump-hash` at the stop: equal across builds only when the guest's simulation does not depend on its own speed (VoXide's `lockstep` feature, for example) |

A game locked to the display (every frame two vblanks, like VoXide or
NitroXide) spends its slack spinning in `wait_vblank`, `draw_sync` or a DMA
poll, so `ticks` and `cycles` come out the same for a faster and a slower
build. The second group subtracts the waiting. It covers everything from the
start of the window's first tick to the stop (the first flip after poll `TO`):

| key      | meaning |
|----------|---------|
| `work_cycles` | bus cycles spent outside wait loops: the average `choose` breaks its last ties with |
| `work_instr` | instructions retired outside wait loops |
| `wait_cycles` | cycles inside wait loops: their instructions plus every I-cache, RAM-load and MMIO stall charged to them |
| `wait_share` | `wait_cycles` as a share of all cycles in that span |
| `work_per_frame` | `work_cycles` over the frames presented in that span |
| `frame_work_p50`, `frame_work_p95`, `frame_work_p99` | work cycles of the frames the window presented (the median, 95th and 99th percentile): what a frame costs before its wait, the heavy ones deciding which frames miss |

A frame's work is the work of the route ticks after one flip up to and
including the tick of the next. A flip lands late in its route tick, so the
little that follows it there is the start of the next frame: in NitroXide's
30 fps stretches a flip tick is about 15% work and the tick after it about
94%. Waiting is split between ticks by PC samples, one every
61 instructions, each standing for 61 instructions at its address and
waiting what the exact counts say an instruction there waits on average; a
spell of waiting is one run, so a tick is off by at most 61 instructions a
spell. stderr compares the samples' total with the exact `wait_cycles`. On
NitroXide 13f7c0e every frame that stayed up two vblanks had more than one
vblank of work, and every other frame less.

Wait loops are found in the code itself, not by name, so psx-rt's waits, a
game's own (Quake's `gpu_end_frame`, VoXide's `frame_present`, HL's `play`)
and every PGO layout of either are covered by one rule: a small loop, closed
by a backward branch or a `j`, with no store, call or GTE work in it, whose
loads all read an address the loop never changes (LLVM would have hoisted a
plain load, so these are volatile: a hardware register or a counter an
interrupt writes), and whose branches depend only on those loads, on values
fixed for the loop or on a spin counter. A loop that is a piece of a larger
one, holds an inner loop, or branches on a register it carries round in any
other way is work. The rule and its tests are in `src/work.rs`. Everything
else is work, interrupt handlers included. Each wait loop above 0.1% of the
span's instructions is listed on stderr, so a new game's first run can be
checked against its source. At the same threshold, a poll counted as work
because later code can jump back into it is reported with the branch address.
A rare recovery path can change this classification between runs. With
16-byte counts the branch may merely share an executed line. Check word
counts and both disassemblies before comparing active cycles.

The rule reads a site the hazard patcher rerouted as the instruction it
replaced: `j TRAMP` into `bXX +3 ; nop ; j NEXT ; nop ; j T ; nop` is the
branch `bXX T`, and `j`/`jal` into `nop ; j T ; nop` is `j`/`jal T`. The
trampoline's words run once per iteration and count as wait with the loop.
Read as written, a loop whose exit branch had its slot load rerouted leaves
its span and never comes back: NitroXide's flip wait in its PGO build at
SDK 8adf4b14f went unseen, and `measure` put `hot=500+profi` at +36.6% work
against `off` on the training polls. Seen through, the same builds measure
-4.9% (315,733,754 against 332,039,002 work cycles, display hashes equal).

Some waits are beyond the rule. HK's present loop (the `loop` after
`presentation::begin` in its `main.rs`) spins until the next vblank calling
`input::checkpoint` twice and `presentation::service`, keeps its clock in a
stack slot and branches on a flag it clears, so it counts as work. Name such
a loop with `--wait-range START..END` (hex, end exclusive, repeatable: a PGO
layout can move a loop's pieces apart, so pass each). The addresses belong to
one build, so read them from that build's disassembly; a range that ran
nothing is refused. A range counts what it ran itself as waiting, except a
word (or line) holding a store outside the stack, a coprocessor write or a
GTE command, and stderr lists each range's share.

A range's calls count only with per-word counts, which `measure` asks for
(`--pc-log-words`) whenever `frontend launch --help` lists it. A callee is
usually shared (`checkpoint` also runs from inside rendering), and the counts
cannot say whose call ran an instruction, so `measure` counts a lower bound.
If a callee was entered `N` times, `n` of them from the range, an instruction
on a quiet path that ran `c` times ran at least `c - (N - n)` times for the
range, because one call runs it at most once. A quiet path goes from the
entry to `jr ra` with no store outside the stack, no coprocessor or GTE work,
no loop, and only calls with quiet paths of their own, which get the same
bound in turn; code that any other executed branch or call also jumps into
is left out. Whatever only some calls do stays work: on HK that is the pad
poll `checkpoint` makes once a vblank, a DMA kick, an audio refill. Stalls
on a partly waiting word are split in proportion to its count. Without
per-word counts the calls stay work and stderr says so. The rule and its
tests are in `src/work.rs` (`split`, `attribute`).

On HK's kings climb (polls 100..4790, a frontend with `--pc-log-words`),
naming the present loop's pieces moved it out of work:

| build                | spins a frame | wait share, rule only | named  | work per frame, rule only | named     |
|----------------------|--------------:|----------------------:|-------:|--------------------------:|----------:|
| plain                | 403           | 1.37%                 | 10.80% | 1,584,777                 | 1,433,206 |
| PGO (a later commit) | 503           | 1.37%                 | 19.08% | 1,359,079                 | 1,114,999 |

The loop itself was 22,344 and 34,903 cycles a frame; its calls added
129,318 and 209,303, against at most 133,909 and 214,150 had every
instruction those calls could have run in `checkpoint` and `service` been
waiting. The pad poll (22,480 and 19,303 cycles a frame) stays work. Without
per-word counts only the loop's own instructions move (wait share 2.77%
and 3.90%).

This costs a second replay: the per-line logs can only start at a route tick,
so a short first replay (to 30 polls past `FROM`) finds the tick in which
poll `FROM` lands, and the full one logs every retired instruction per
16-byte I-cache line (`--pc-line-log`), or per word, with the I-cache,
RAM-load and MMIO stalls on the same key and a PC sample every 61
instructions per route tick, then dumps RAM for the code. A frontend without
`--icache-stall-line-log` leaves the wait loops' I-cache stalls in work and
says so. `measure`
stops if the two replays disagree at that tick. The frontend's own output
goes to stderr so it cannot land in the table.

One approximation, small next to the differences a variant makes: per line,
a line the loop touches counts as wait in full (the instructions sharing it
run once per call, not once per iteration; per word it is gone). The GTE,
multiply and DMA-contention stalls have no per-line log, so they stay work
wherever they fall; a spin loop does no GTE or multiply work.

A spin loop's I-cache refills are waiting, too. A layout can put a wait loop
in the same I-cache set as the hazard trampoline it jumps through, and then
every spin refills both lines, as the flip wait at 0x80017d18 and its
trampoline at 0x8008fd14 did in NitroXide builds made while tuning its
60 fps path. Those refills end when the vblank comes, like the spin, so they
are waiting. Two of those builds (36e9fa5 with two different `draw.rs`
experiments, train polls 396..1200) kept the same pacing, 574 frames at 60
and 114 at 30:

| build                      | I-cache stalls | work per frame, refills as work | refills as waiting |
|----------------------------|---------------:|--------------------------------:|-------------------:|
| wait loop and trampoline apart | 13,232,661 | 420,929 | 420,881 |
| in one I-cache set         | 50,701,974     | 535,552                         | 437,503            |

A guest that
renders a different number of frames per build (NitroXide without a
lockstep build drew 394 to 396 in the same polls) does more work for the
extra frames; compare `work_per_frame` there too.

On VoXide 895cb60 (lockstep, polls 252..1200 of both tapes), `measure` ranked
the five variants of the hand-built loop-body harness (telemetry builds,
`frame_present`'s waits excluded) in the same order on both tapes:

| variant           | work cycles, train | loop body, train | work cycles, unseen | loop body, unseen |
|-------------------|-------------------:|-----------------:|--------------------:|------------------:|
| off               | 918,203,048        | 974,573          | 729,358,977         | 778,546           |
| default           | +0.60%             | +0.65%           | +1.68%              | +1.87%            |
| hot=500           | -0.28%             | -0.33%           | +0.33%              | +0.35%            |
| hot=500+profi     | -2.35%             | -2.59%           | -2.50%              | -2.69%            |
| accurate+hot=500  | -0.82%             | -0.86%           | -0.44%              | -0.42%            |

`ticks` and `cycles` could not tell them apart on the training tape (1,913
or 1,914 ticks each).

### What the knobs did on VoXide

VoXide at 29117ac (delay-slot flags on) with its `lockstep` feature, so every
build reaches the same state at every poll (display hashes matched in every
row). Profile from the recorded tape's gameplay polls 252..1200; work
instructions are everything executed after route tick 600 except
`frame_present`'s vblank wait, counted exactly (`--pc-sample-instructions 1`).
The unseen tape is a different walk the profile never saw.

| variant         | work instr, train | work instr, unseen | I-cache stalls, train | exe bytes |
|-----------------|------------------:|-------------------:|----------------------:|----------:|
| off             | 489,506,085       | 484,544,541        | 84,176,815            | 483,328   |
| default         | 504,901,379       | 499,651,874        | 79,727,602            | 516,096   |
| hot=225         | 502,387,481       | 496,702,726        | 76,157,506            | 471,040   |
| hot=500         | 501,930,820       | 496,213,814        | 76,905,048            | 479,232   |
| hot=1000        | 506,490,617       | 501,107,607        | 77,352,944            | 485,376   |
| nopgso+hot=225  | 501,775,828       | 496,093,825        | 80,650,454            | 473,088   |
| hot=500+profi   | 498,891,678       | 493,996,539        | (not recorded)        | 491,520   |

LLVM's hot-callsite budget of 3000 is what grows the image (+32 KB here; on
Cortex it overflowed RAM), and 225-500 takes all of that back and cuts
I-cache stalls below the plain build's. It does not take back the extra
executed instructions: every profiled variant still ran 1.9-3.1% more. In
the face loop (a third of the frame) the profiled build executed the same
ALU work plus 6.7M more nops, 6.0M more stack loads and stores and 1.6M more
jumps: layout and register allocation spending the profile's block counts
badly. `profi` recovers about a third of it. memcpy calls rose from 3,822 to
5,642 in the window, about two per frame, and are not the cost. On VoXide
`off` still wins, and `choose` exists to say so per game.

## Why the committed profile is portable

Profile names are the build's mangled symbols, and every Rust symbol carries
its crate's disambiguator. Cargo derives that from the absolute path of each
path dependency outside the workspace (a game's `.psoxide/sdk` crates), so the
same commit checked out somewhere else names every function differently and
LLVM would match none of a raw profile. `collect` therefore writes names
without disambiguators (`hello_gte::step_entity`, with ` @crate` appended for a
generic instance), and `apply` maps them back onto the local build. That is
what lets CI, itch and the demo disc (which rebuilds every game against one
SDK with `psoxide-link --from`) apply the profile a developer committed.

Cargo features change the disambiguators too (they feed the same hash), and
portable names drop them the same way: a profile collected without a feature
binds every name in a build with it. The code behind those names can differ,
though, so `collect` writes the features it trained with as the profile's
first line (`# psoxide-pgo features: ...`, a comment to LLVM), and `apply`
warns when the build's features differ. Keep one committed profile per
shipped feature set (`pgo/mygame.prof`, `pgo/mygame-monsters.prof`).

A profile goes stale as code changes: renamed or removed functions show up as
`missing` in `rebind`'s count. Edits inside a function are carried across by
the profile's source record (below); regenerate after large changes, and
whenever the game repins onto a different SDK.

### Names are the key, and it is not the symbol

A profile's function names are looked up by exact symbol, and a Rust v0 symbol spells out
the disambiguator of every crate on its path. Cargo derives that from `-C metadata`, a hash of
the package id, its features, its profile and the metadata of every dependency, so a change
to one crate's dependency edges or features re-hashes that crate and every crate above it, the
game included. Measured on three profiles of one game committed at three SDK revisions
(`psoxide-pgo bind PROFILE TWIN.elf --exact`, against one later build): 25.7%, 28.1% and 99.1%
of the samples sat in functions whose spelling the build still had. Normalised (below) the same
three bind 98.6%, 98.6% and 99.1%, and `rebind` writes the same file it wrote before.

So the damage is confined to a profile that reaches LLVM spelled as the build that produced it:

- `collect` writes portable names, and `apply`, `choose` and `ladder` rebind them onto the
  local build, so a game that drives this tool needs no new collection when its SDK pin moves.
- The plain converter (`psoxide-pgo ELF pc.csv OUT`, run by a game's own build driver) writes
  the build's raw symbols. A game that gives that file straight to `-Zprofile-sample-use`
  gets an empty profile after any pin that re-hashes its crates, and LLVM says nothing: the
  measured case was 59 KB free instead of 3 KB and 12% more instructions per frame. Such a
  driver commits `psoxide-pgo portable RAW PORTABLE` (or the raw file; both read the same),
  and before each build links, runs
  `psoxide-pgo rebind PORTABLE TWIN.elf OUT` in the game's directory and passes `OUT` to
  `-Zprofile-sample-use`. `TWIN.elf` is any build of the same code with `-Cdebuginfo=1
  -Zdebug-info-for-profiling -Cstrip=none` (the profiled build's own ELF serves: the flags
  do not change the symbols).

A driver that links by itself, and so cannot use `collect` or `stamp --crate ... -- build`
(this tool's own twin build lacks the driver's environment), stamps and rebinds with no override:

1. When it collects the profile: `psoxide-pgo stamp PROFILE --elf TWIN.elf [--crate DIR]`.
   `TWIN.elf` is the ELF it built with `-Cdebuginfo=1 -Zdebug-info-for-profiling -Cstrip=none`
   from the tree it collected on, and `DIR` is any directory of the git repository holding
   that tree (default: the current directory). It records, as comments LLVM skips, the commit
   the tree was at, the git blob id of every tracked source file that holds a function of the
   profile, and for each such function its declaration line and last line in that build.
2. At each build: `psoxide-pgo rebind PROFILE TWIN.elf OUT` in the game's directory, with the
   twin of the tree being built. `rebind` hashes the recorded files. Where every one is as
   recorded it rewrites names only. Where a file was edited since (a stale stamp) it carries
   the profile's line keys across the edit, using the twin's DWARF for where each function
   went, and prints how many functions moved and how many samples sat on lines that are gone.
   It stops, naming the functions, when one holding more than 1% of the samples is not in the
   build, or when a blob the stamp names is not in the clone. A profile with no stamp stops it
   too, with the command to run; `PSOXIDE_PGO_ALLOW_UNSTAMPED=1` applies an unstamped profile
   unchecked and is not for a shipping driver. Stamp again (step 1) whenever the profile is
   collected again; a stamp that was never collected from the tree it describes records that
   tree's lines and fixes nothing that had already drifted.

The key is `rustc_demangle`'s hash-free alternate output (`{:#}`) with ` @crate` appended for
a generic instance, as `portable_name` writes it. It was chosen over deleting the hash from
the string, which does not give equal strings (hashes have different lengths, and v0
back-references are byte offsets that shift with them), and over a parser of our own for the
v0 grammar, which would need no new key for any form seen so far and would change every
committed portable profile and `func:` record. The printer expands back-references, so one
function has one key in any build; closures print as `{closure#N}`, shims as `{shim:..}`,
impls by their self type, const generics by value, and the instantiating crate (which v0
keeps once per instantiating crate, and the printer drops) is recovered from the symbol and
appended. Legacy `_ZN...17h<hash>E` names lose their hash in the same printer. Names already
in this form pass through unchanged, which is how an old raw profile and a new portable one
are both read.

Two different symbols can share a key: two items of one name in one scope (the `s_` after a
path segment is an item counter the printer drops, as in `core`'s two `do_panic`), or a
generic instance that moved to another instantiating crate. They are never merged. Writing a
portable profile that would hold two records under one key fails and names both. Binding to
a build in which two symbols share a key binds neither: both count as unbound, as
`ambiguous`, and `bind` prints the keys. A generic instance that moves to a different
instantiating crate between two SDK revisions is a different key and shows up unbound.

#### The unbound gate

`rebind` (so every `apply`, `choose` and `ladder`) and `bind` print how much of the profile
has a symbol in the build, measured per function record weighted by its samples, before
anything else, and fail below 90%:

```text
profile bind (names normalised): 98.6% of samples bound; no symbol for 1.4% of samples (538639 of 39077392) and 7 of 368 functions (0 ambiguous)
  unbound  0.94%  psx_rt::present::wait_idle
  ...
psoxide-pgo: UNBOUND PROFILE: only 25.7% of the profile's samples sit in functions this build has a symbol for (under 90%), so LLVM would apply almost none of it and say nothing. Collect it again on this build, or pass --allow-unbound (PSOXIDE_PGO_ALLOW_UNBOUND=1) to continue
```

A function that is legitimately gone after a pin (renamed, deleted, or inlined everywhere) is
normal and needs no action: the first two real profiles above had 7 of 368 functions with no
symbol, 1.4% of their samples, and bound 98.6%, well above the line. The list tells you whether
the unbound functions were hot; collect again only when the gate fails or a function holding a
large share is on it.

Which flows keep a raw profile away from the compiler: `collect` writes the portable profile, and
`apply`, `choose`, `ladder` and `order` build through `rebind`, which hands LLVM a file spelled for
the local build. `search` works on layout profiles, which bind by portable name and never reach
LLVM. A game that drives its own build and calls the plain converter must call `rebind` itself
(above); using `collect` plus `apply` (or `ladder` without `--link`) needs nothing more.

The ten largest unbound functions are listed, under their portable keys. `--allow-unbound`
or `PSOXIDE_PGO_ALLOW_UNBOUND=1` continues (and says so), `--min-bound PERCENT` moves the line
(`rebind` and `bind` take both). The threshold comes from the measurements above: 98% or more
when the names are normalised, under 30% when a re-hashed profile is given as it is. Unlike the
line-key figure below it applies to a profile whichever tool wrote it. `bind --exact` compares
names as spelled, which is what LLVM does with a raw file: run it on a profile and a build to
see whether a driver that skips `rebind` is applying anything.

### Line shifts do not move the profile

LLVM keys a profile line by `line - the function's declaration line`, so
adding lines above a function changes no key, with one exception. When LLVM
hoists or sinks the instructions of two call sites of one inlined function it
gives the merged code a line-0 location, and the key it computes for that is
`0 - declaration line` (mod 65536): a number that depends on where the
function sits in its file, not on the code. The DWARF of such code says
`DW_AT_call_line 0`. `collect` used to write that key. In hl-psx the function
`play` had one such entry; seven blank lines at the top of `main.rs` made
LLVM look up another key, find no weights for the inlined callee's blocks,
and compile `play` 8 bytes smaller and different, which ran 1% to 5% slower on
eight maps with no code change (the layout then bound 85% of its profile and
the link fell back to the default order). `collect` now drops samples inside
code inlined at a call site with no line (`inlined at no line` in the
unmapped summary). Those blocks have no weights on any build, before or after
an edit, so adding or removing lines elsewhere changes neither the profile nor
the code. Only an edit inside a function changes that function's own keys.

### Edits move the profile

The offset of a line is measured from its function's declaration, so an edit
inside a function moves every key below it, and an edit inside a function that
is inlined elsewhere moves the keys under every caller. LLVM cannot tell. A game
deleted eight lines of `main` above its hot loop with the committed profile
unchanged: every key below the deletion matched other code, free RAM fell from
88,460 B to 43,596 B and text grew by 43 KB. A comment as long as the deleted
code held the profile for a while; the next edit would have broken it again.

`collect` therefore writes the source the profile describes, as comments LLVM
skips, below the feature line:

```text
# psoxide-pgo source: <the commit the tree was at>
# psoxide-pgo file: <git blob id> <path in the repository>
# psoxide-pgo func: <declaration line> <last line> <file number> <portable name>
```

A file is the blob git holds for it (the working copy is hashed with
`git hash-object -w`, so a tree that was never committed can still be read
back), and a function is where its code sat in the profiled build, from the
DWARF. Only functions in files git tracks are recorded; the SDK and the
standard library are not the game's to diff, and their keys stay as they were.

`apply` (so `choose` and `ladder`) first hashes the recorded files. When every
one is as it was, nothing more happens: the profile and the build are the same
as before this record existed. For any file that changed, each function in it
is carried to the build in front of it:

1. The function's old lines (`git cat-file blob`) and its new lines (the working
   file, from the declaration line and last line the twin ELF's DWARF gives it
   in this build, wherever the function moved to, in any file) are aligned as a
   longest common subsequence of lines, indentation ignored.
2. Between two aligned lines, a run that was rewritten pairs by position, so a
   changed line keeps its samples. A line with no partner was deleted: its
   samples are dropped, not folded into a neighbour, since the code they counted
   no longer exists and a neighbour's count would describe other code. A function
   that only moved down its file needs no change at all, because keys are
   relative to the declaration.
3. Every key of the function takes its new offset, and so does every inlined
   call site in it (the call line moves with the caller's edit), and the body of
   every inlined callee takes the callee's own map, under every caller.

It prints how many functions moved lines and how many samples sat on lines
that are gone. A function the profile names that this build does not have (a
rename, a move into another crate) cannot be carried; its entries keep their old
keys, which nothing looks up, and are listed. If such a function holds more than
1% of the samples, the build stops, because its counts reach no code: collect
again (`PSOXIDE_PGO_ALLOW_STALE=1` builds anyway).

The build also stops, with what to run, when:

- the profile has no record (a profile made before this existed, or by another
  tool). If the profile describes the tree you are in, record it:
  `make pgo-stamp` (`psoxide-pgo stamp --crate game --profile PROFILE -- CARGO-ARGS`).
  That adopts the profile as it is: it fixes nothing that already drifted, and
  `apply`'s bind report says how stale it is. Otherwise collect again.
  `PSOXIDE_PGO_ALLOW_UNSTAMPED=1` applies it unchecked, as before.
- the clone lacks a blob the profile names (a shallow clone): fetch the history,
  or collect again.
- one function is too large to align (more than 16 million line pairs).

Commit the stamped profile with the source it was collected from, or any later
commit whose files are what the profile names. A profile collected on edits that
are never committed carries blobs that only this checkout has.

Measured on one profile-guided game (`hot=500+profi`, SDK 3b7ef1256): the comment that
padded `main` deleted, the stamped profile carried across, free RAM 88,460 B and
text 689,164 B as before the edit (43,596 B and 732,512 B without the carry),
the executable the same size with identical code; what differs is 37 words of
`.rodata`, each the line number of a panic location in `main.rs` below the
deleted lines, lower by exactly 8, and the 32-byte receipt hash over them. Both
bench tapes measure the same work cycles.

## One guest from any directory (`psoxide-rustc`, `repro-gate`)

Portable names make a profile usable anywhere, but the disambiguator still
decides the build itself. rustc and LLVM order items by symbol name, so the
same commit built from two directories gives two executables of the same size
and different layout: two OoT checkouts differed in 85,544 bytes of the exe
and one measured window moved 0.6 percent on the path alone, which pollutes
every A/B between lane clones and makes a library disc reproducible only at
the path it was gated at.

Where the path enters: Cargo hashes a path package by its path relative to the
workspace root when it is under it, and by its absolute path otherwise. That
hash is `-C metadata`, and rustc derives each crate's disambiguator from it. A
game whose workspace root is `game/` and whose SDK is `../.psoxide` (OoT, the
editor's staged guest, where the stage root is a parameter) hashes absolute
paths. A game whose workspace root is the repository root (hl-psx, with
`trim-paths = "all"`) does not, and needs nothing.

`psoxide-rustc` fixes the first kind without touching any manifest. It is a
`RUSTC_WRAPPER` that rewrites only the `-C metadata` value to a hash of the
crate name, edition, target, crate types, `--cfg` set (features) and the source
path relative to `PSOXIDE_REPRO_ROOT`. Rustflags, profile-guided flags, debug
info and output paths stay out of it, as they stay out of Cargo's own hash, so
the DWARF twin and the profile-guided build still share symbol names. Set it
for the guest compile only:

```sh
export RUSTC_WRAPPER=<psoxide-rustc>            # cargo build -p psoxide-pgo --bin psoxide-rustc
export PSOXIDE_REPRO_ROOT=<checkout, or the stage root>
export PSOXIDE_REPRO_INNER=<sccache>            # optional: the cache to run the compiler under
```

A missing root, or a source path outside the root, the Cargo registry and the
toolchain's `rust-src`, stops the build: a wrapper that quietly did nothing
would look reproducible and not be. The committed profile and layout need no
re-collection: both bind by portable name and code hash, and the build rebinds
the profile onto its own twin every time. Adopting the wrapper moves the
layout once, to a canonical one.

`repro-gate` proves it for a game. It clones the tree twice (APFS clones,
different depth and name length, no `target/`), gives each clone its own output
and stage directories, runs the same build in both and compares the named
artifacts byte for byte (exit 0 identical, 1 different, 2 failure):

```sh
repro-gate --source <checkout> --work <scratch dir> \
  --build 'zsh tools/qualified/build-disc.sh "$PSOXIDE_REPRO_CHECKOUT" "$PSOXIDE_REPRO_OUT"' \
  --artifact '{out}/disc/oot-psx.bin' --artifact '{out}/publication/final/runtime.exe'
```

The build sees `PSOXIDE_REPRO_CHECKOUT`, `PSOXIDE_REPRO_OUT` and
`PSOXIDE_GUEST_STAGE_ROOT`. Run it before landing a build-script change and
after every SDK repin.

**`apply` pins by itself.** `psoxide-pgo apply|collect|order|choose` read `cargo metadata` for the guest.
When a path dependency lies outside the workspace root they run cargo with `psoxide-pgo` itself as the
`RUSTC_WRAPPER` (it behaves as `psoxide-rustc` when `PSOXIDE_PGO_AS_RUSTC` is set; `PSOXIDE_REPRO_ROOT`
is the common directory of the workspace and those dependencies, a `RUSTC_WRAPPER` already set, such as
sccache, becomes `PSOXIDE_REPRO_INNER`). A guest whose workspace root holds every path dependency (the
`.psoxide` tree inside a repo-root workspace: voxide, hl-psx, hk-psx, quake-psx, nitroxide, cs-psx,
wipeout-psx) is left exactly as it was, so its executable does not change. A caller that already runs
under `psoxide-rustc` is left alone. `tools/build_guest_staged.sh` has no unpinned mode: without
`psoxide-rustc` it stops.

**Per-game check.** Every game gets a `repro-check` target that runs the gate on its own disc build.
Not part of lint (two full builds); it is a step of the fleet repin's gate list. For a game Makefile that
builds with `make compile` and hydrates `.psoxide` in the checkout (the clones carry it):

```make
repro-check:
	cargo run -q --release --locked --manifest-path "$(PSOXIDE)/tools/psoxide-pgo/Cargo.toml" \
		--bin repro-gate -- --source "$(CURDIR)" --build 'make compile' \
		--artifact '{checkout}/game/target/mipsel-sony-psx/release/<game>.exe'
```

The SDK's own `make repro-check` runs the gate on `editor-playtest` and `hello-engine`.

## Profile quality notes

- **Head samples** (a function's entry count) come from the samples at its
  first instruction. Until 2026-09-22 the line-table lookup gave that address
  to the end of the previous function's sequence, so every head was 0.
- **Unrolled copies.** A loop body the unroller copied N times carries
  duplication factor N in its discriminator, and each copy runs N times less
  often than its source line. Counts are scaled by it, as AutoFDO does; the
  summary line reports how many samples that touched (none on VoXide or the
  SDK bench, whose builds unroll nothing hot).
- **Unmapped samples** are reported by cause, with the functions they sit in,
  and none of them can reach LLVM usefully:
  - *Line 0* is code the compiler made up or merged (loop counters, hoisted
    common code). On a CPU-bound SDK guest it was 4.8% of samples, on VoXide
    15.5%, mostly inside its face loop. Emitting it under its own key built a
    byte-identical bench exe; carrying each line-0 sample forward to the
    previous line made VoXide execute 1.7% *more* instructions than dropping
    them, so they stay dropped.
  - *No DWARF* is psx-rt's assembly `memcpy`/`memset` and the hazard
    trampolines (2.8% on the bench, 0.2% on VoXide). The sample loader only
    annotates functions it compiles from IR; adding records for the assembly
    built a byte-identical exe.
- **The scene core's window** (`psx_scene_abi::CORE_WINDOW`) holds the
  prebuilt core, which a hosting program calls with `jal` (its CD reader loop
  among others). The program's build does not compile that code, so samples
  there are counted apart (`scene core: N samples (P%) in its window` from
  `collect`, `in the scene core's window` from `order` and `search`): they
  write no profile record, the core's sections are never laid out or ordered,
  and they count toward no unbound or unplaced gate. Anything outside both the
  program's text and the window is reported as before.

## Troubleshooting

- **A profiled build loses, and it calls memcpy more.** With a profile, LLVM
  optimises the code the profile calls cold for size (profile-guided size
  optimisation, PGSO), and one thing it does there is turn fixed-size struct
  copies into `memcpy` calls. On Cortex, under `accurate` (which calls
  everything the profile never saw cold), that made 346 memcpy call sites
  against 115 with no profile, for copies of 20 to 96 bytes. Only `nopgso`
  (`-pgso=false`) took them back out; `-pgso-cold-code-only` and the PGSO
  cutoff options changed nothing. Cortex's winner was
  `accurate+nopgso+hot=1500` trained on gameplay polls: +1.9% fps, 1.2% fewer
  work instructions and 15% fewer I-cache stalls. Count `jal` to memcpy in the
  disassembly of the two builds before blaming the profile.

  Measured across games (2026-11-27 to 12-01, each variant with its own
  `search` layout except VoXide's): `nopgso` removes most of those calls
  wherever PGSO made them, and the instructions drop with them, but the work
  cycles do not follow, and the code it brings back costs RAM. It is a
  candidate for `choose`, not a default.

  | game | shipped variant | `+nopgso`: mem* calls, instructions | work cycles (train / unseen) | free RAM |
  |------|-----------------|-------------------------------------|------------------------------|----------|
  | VoXide | `hot=500` | ~20,000 memmove calls per window removed | -0.20% / -0.09% (no search) | -13.4 KB |
  | WipEout | `profi` | memcpy -4%, memmove unchanged; +0.21% | +0.16% / +0.20% | -2.4 KB |
  | cs-psx | `accurate`, hot 1000 | memcpy -63%; -0.9% to -1.8% | +0.05% / +0.02%, +0.10% | -11.4 KB |
  | hl-psx | `accurate`, hot 600 | at hot 400 and 300 it does not link (3.0 to 5.2 KB over); at hot 60, memcpy -77%, -1.5% against hot 60 without it | -0.02% / -0.03% (hot 60 against hot 60) | -10.1 KB |

  `profi+hotcount=80`, the other fix measured, did -0.34% / -0.18% on
  VoXide, +0.25% / +0.38% on WipEout, did not compile on cs-psx (LLVM's
  out-of-range PC16 fixup, a branch past the 16-bit offset) and overflowed
  hl-psx's RAM by 20 KB at hot 600.
- **A profile collected again builds bigger than the one it replaces.** One
  profile-guided game at SDK 3b7ef1256 (`hot=500+profi`): the profile committed for an older SDK left 88,460 B
  free and one collected again on the tree left 68,796 B, with the same work on
  every window (within 0.25%), so 19.7 KB bought nothing. The collections were
  alike: same tape and polls, the sampler's 61 instructions, 1.4% more samples,
  the twelve hottest functions within 1% to 3.5% of each other. The extra bytes
  were about a hundred call sites in `main`, chains into code that has no sample
  in either profile (sound and crafting calls), which LLVM's remarks show inlined
  at its locally-hot threshold (525) in one build and kept cold (45) in the other.
  It needs `profi` (without it both profiles make the same decisions there) and
  the sample loader's replay of the profile's inlining (with `noreplay` both
  profiles leave 59 KB free). Jittering `main`'s counts by 5% or scaling them
  by 0.85 or 1.2 did not move it, and swapping `main`'s record between the two profiles made
  both worse (62 to 66 KB), so no one record is to blame. A hot count that does
  not depend on the profile's own distribution flattens it:
  `hot=500+profi+hotcount=80` left the new profile 87,916 B
  and the old one 95,724 B at the same work. Gate such a variant like any other,
  and give `choose` the RAM the build being replaced leaves (`--ram-floor`), so a
  collection that inlines more is refused instead of committed.
- **`ticks` and `cycles` are the same for every variant.** The game is locked
  to the display; `vblanks` says how many frames missed, and `choose` ranks
  by those, then by the heavy frames' work, then by `work_cycles`.
- **`choose` picks a variant with more work on average.** It lost fewer
  frames: the variant with the lower average made the heavy frames slower
  (see "choose"). `--rank work` gives the old order.
- **`measure` reports a wait loop that is not one, or misses one.** Its
  addresses are on stderr; look them up in the link map. The rule is in
  `src/work.rs` with a test per pattern it accepts or rejects; add the new
  shape there. A loop that calls out, stores or carries state (HK's present
  loop) can be named with `--wait-range` instead.

## Lower-level commands

```text
psoxide-pgo <elf-with-dwarf> <pc.csv>... <out.prof>        convert (sums several logs)
psoxide-pgo portable <in.prof> <out.prof>                  strip disambiguators
psoxide-pgo rebind <in.prof> <target-elf-with-dwarf> <out.prof>  [--min-bound PERCENT] [--allow-unbound]
psoxide-pgo hottest <in.prof> <out.prof> --coverage PERMILLE [--cold NAME]...   keep the hottest functions
psoxide-pgo bind <profile> <target-elf-with-dwarf> [--exact] [--min-bound PERCENT] [--allow-unbound]
psoxide-pgo layout <link.map> <image.exe> (<words.csv> | --window NAME <words.csv>)... [--overlays MANIFEST] <out.layout>
                                                           layout profile from per-word logs
psoxide-pgo place <in.layout> <link.map> <image.exe> <linker-script> <out.order>
psoxide-pgo followed <in.order> <relinked.map>             prove a relink followed the order
psoxide-pgo ram <link.map> [--floor BYTES]                  free RAM; fails under the floor
```

`ram` is the floor check on its own, for a game whose build driver makes its
PGO links itself (hl-psx's `hl-build pgo`): link, check, and step the
hot-callsite threshold down while it fails.

`layout` reads `--pc-log-words --pc-line-log` logs of replays of that
image; `place` binds, places and writes the ordering file without linking.
`place` exits with status 1 and prints the functions that did not bind when the
layout does not (see `apply` above); a driver that links by itself must fail on
that status instead of falling back to the default order, or a stale layout
ships silently. `place` also writes `<out.order>.placed` (the address the model
gave each placed function), which `followed` reads to check the relinked map:
every listed function in the listed order, and how many start where the model
put them.

## Link order for editor projects

Editor projects build one guest (`engine/examples/editor-playtest`) through
`tools/build_guest_staged.sh`, not through `apply`, so they take the order by
file instead of by variant. A project that wants its hot code laid out
deliberately commits `link-order.layout` next to its `project.ron`:

1. The cook copies it to `generated/link-order.layout` (and removes another
   project's when this one has none).
2. `build_guest_staged.sh` links and patches the guest as always, runs `place`
   on that link with the project's layout, relinks with the ordering file
   (`PSOXIDE_LINK_ORDER`, through the guest's `build.rs`), runs `followed`,
   and patches and proves the relinked image. Code the profile never ran
   links after the placed functions, so cold code growing or shrinking no
   longer moves the hot code. Each ordered build links the guest twice.
3. `PSOXIDE_GUEST_LAYOUT=off` links in plain order; `PSOXIDE_GUEST_LAYOUT=<file>`
   uses another layout.

When the layout no longer binds (the code its counts came from changed: see
`apply` for the 98% and 1% rules) the build prints the functions that fell out
and links in plain order with a warning, because an edit to a level changes
the cooked tables the guest compiles against and Play must keep working while
a level is edited. Proof and release builds set
`PSOXIDE_GUEST_LAYOUT_REQUIRED=1`, which fails the build instead.

Regenerate a project's layout after code, feature or cook changes that make
the build warn:

1. Build the project's disc with `PSOXIDE_GUEST_LAYOUT=off` and the features
   the layout is for (a layout binds only onto builds of the same features),
   and keep the patched image and its link map.
2. Replay each representative tape on it with
   `--pc-log-words --pc-line-log <words.csv> --pc-line-start-route-tick <tick>`
   (start after boot and loading) and `--stop-at-poll <poll>`.
3. `psoxide-pgo layout <link.map> <image.exe> <words.csv>... <project>/link-order.layout`.

The counts must come from the plain link of the same code, features and cook:
`place` binds on that link.

The same hl-psx commit built from two checkout paths differed by about 0.4%
in FPS, because the path changes the code layout. Build every candidate from
one directory, and treat smaller differences as unproven without a cycle
breakdown.

## ladder: how far to inline

Profile-guided inlining is steered by one number, the hot call-site threshold,
and it moves free RAM by kilobytes. Taking the first threshold of a coarse
ladder that fits the RAM floor (1000, 500, 250...) loses 2-3% to a few hundred
bytes, and a higher threshold is not always faster. `ladder` replaces that:

```
psoxide-pgo ladder --profile P [--layout L] --ram-floor BYTES \
    [--from 1000] [--to 250] [--step 50] [--candidates 4] [--tie 0.3] [--scan] [--margin 0] \
    [--link CMD] [--pack CMD] --bench CMD [--out ladder.txt] -- CARGO-ARGS...
```

It binary-searches the grid for the highest threshold whose link leaves
`--ram-floor` free (and, through `apply`'s post-link checks, a safe stack),
links the `--candidates` highest fitting grid points so each one is verified,
benches them, and leaves the pick linked. `--scan` links every grid point
instead (use it when the profile is suspect).

Cost: about log2(grid) links to find the edge, then per candidate one link,
one pack and one bench (a game whose bench needs a layout collects it inside
the bench hook, since a layout never survives a rung change). K = 4 is about
four times the cost of one `apply`. `--candidates 1` takes the highest fit with
no bench, for quick local iteration.

`--margin BYTES` (default 0) asks every candidate for that much more free RAM than the floor: a
link fits when its free RAM is at least `floor + margin`. Exactly at the requirement fits and one
byte under does not.

Free RAM is `psoxide-size ram`'s figure and nothing else: `psoxide_size::ram::free_ram` for the
number, `psoxide_size::ram::fits` for the comparison, called by `ram`, `apply --ram-floor`,
`choose --ram-floor` and the ladder alike. It stops at `STACK_INIT - STACK_RESERVE`. A game's
own RAM report has over-reported by 256 B (the link's `RAM` region ends that far above the
stack's reach), so a game must not print its own `free N`: its `--link` hook should print what
`psoxide-pgo ram MAP` or `psoxide-size ram MAP` prints, or print nothing and leave the map. The
ladder measures the map the hook leaves at `$PSOXIDE_PGO_MAP` and warns when the hook's printed
`free N` disagrees; it uses the printed figure only when the hook left no map.

The bench hook runs with `PSOXIDE_PGO_THRESHOLD`, `_FREE`, `_EXE` and `_IMAGE`
(the packed disc when `--pack` is given) and prints `score NAME VALUE` lines,
higher is better, one per window or tape. A game that links through its own
tool passes `--link CMD` instead of cargo arguments: the command links at
`$PSOXIDE_PGO_THRESHOLD`, leaves its map at `$PSOXIDE_PGO_MAP` (or prints `free N` as
`psoxide-pgo ram` does) and exits non-zero when the link fails or the stack is
unsafe.

Selection: each candidate's score on a metric is divided by the best
candidate's, the candidate's rating is the geometric mean of those ratios, and
the best rating wins. Candidates within `--tie` percent (0.3) of the best tie,
and the tie goes to the one with the most free RAM. A pick more than 1% under
the best candidate on any single metric is flagged in the output. The whole
table (threshold, free RAM, fit, every metric, rating, worst ratio) is written
to `--out` and `shipped-variant.txt`; paste it in the game's commit message.

## Keeping a collection only when it is faster (`psoxide-perf adopt-pgo`)

A collection is a draw. Two profiles of one tree that differ by under 2% on any
function can put a few call sites on opposite sides of the hot threshold: on
Counter-Strike at SDK fce1f6855bc1 a fresh profile flipped the inlining of
`Arsenal::try_fire` and `cs_weapons::spread` into its 120 KB `play` and ran
de_airstrip 4.4% slower than the profile it replaced, same code, same rung.
Half-Life's greedy layout collected the same day was 1.09% slower than its
searched one. The ladder's `--baseline` does not catch this: it compares
thresholds of the new profile with stored scores at a 1% tolerance, and is
skipped at `--candidates 1`.

So every collection flow ends with one more step, whichever tool collected:

```sh
psoxide-perf adopt-pgo --repo . \
  --file game/pgo/cs-psx.prof --file game/pgo/hot-callsite-threshold --file game/pgo/cs-psx.layout \
  --build 'cargo cs-build pack --half-life "$CS_GAMEDIR"' --image dist/cs-psx.cue \
  --frontend "$FRONTEND" --launch-arg --embedded-playtest --launch-arg --no-memcard \
  --tape tests/pgo/tapes/de_dust2.pxtape --polls 500..1950 \
  --tape tests/pgo/tapes/cs_italy.pxtape --polls 500..1860 \
  --tape tests/pgo/tapes/de_airstrip.pxtape --polls 500..1800 \
  --record game/pgo/adoption.txt
```

The candidate is what the collection left in the working tree; the incumbent is
the same files at `--rev` (default `HEAD`). Each is built with `--build` and
measured with this tool's `measure` on every window at every `--offsets` shift
(default -48, -24, 0, 24 polls), and the score of a window is the mean
`work_per_frame` over the shifts: a window edge can fall on either side of a
vblank bucket, and the shifted windows average that out where one run or a p99
does not. The candidate stays only when no window is slower than the `--tie`
band (default 0.25%) and the geometric mean of the windows is faster than it;
otherwise the incumbent's files are put back (a tie keeps the incumbent). An
incumbent that no longer builds or benches on the tree (a stale profile after
a repin) gives way, and the record says so. The record (both sides' scores per
window and shift, the decision, why, the commit, the file hashes and the
frontend's hash) has no times or paths, so the same comparison writes the same
bytes; commit it beside the ticket.

It lives in `psoxide-perf` because this directory is part of the SDK's guest
tree (`psoxide-test`'s pin rule): a change here forces every game to repin.
The cost is two builds and `2 x windows x shifts` replays of `measure`, two at
a time (`--jobs`).

## Stale profiles

`rebind` (so every `apply`, `choose` and `ladder`) reports how much of the
sample profile still describes the code: the share of its samples whose
(function, line offset, discriminator) exists in the build, the functions
missing and changed, and the functions that lost the most. It warns below 98%
and, for a profile `collect` wrote, refuses below 90% (`PSOXIDE_PGO_ALLOW_STALE=1` builds
anyway). The report says `STALE PROFILE` only when the build refuses; with the override it says it
is building anyway, and for a profile made another way it says `low bind, not enforced`. (The name-level gate under "The unbound gate" applies to every profile.) A profile made another way is only reported: the comparison assumes the profile and
the twin were built with the same optimisation, and oot-psx, which collects from its
profile-applied build and rebinds onto an unprofiled twin, reads 76.7% on a fresh profile. LLVM has no
way to notice a stale AutoFDO profile (pseudo-probes would, but this rustc has
no flag for them), so it inlines by the wrong numbers and free RAM jumps by
tens of KB. hl-psx's committed profiles read, against one build: same commit
100%, next commit 99.3%, four commits on 95.5%, ten on 91%, a week of HUD work
88.9%. Thresholds are provisional.

`--baseline FILE` takes the scores (`score NAME VALUE` lines, the bench's own
format) of the build being replaced. A candidate more than
`--baseline-tolerance` percent (default 1) under it on any metric is not
eligible, the table shows each score's delta against the baseline, and the
ladder fails, printing the table, when no candidate qualifies.

The pick's scores are written to `scores.txt` in the work directory in the same format, ready to commit as the next run's baseline.

### Dropping what no longer binds: `rebind --prune`

`psoxide-pgo rebind IN ELF OUT --prune` (run in the guest's directory, on the unprofiled twin) writes `OUT` under portable names without the profile lines that cannot bind onto the build: lines of a function the build does not have (or inlined callees it does not have) and lines whose (offset, discriminator) it does not have. Lines that bind keep their counts exactly; a block that lost lines gets its total rewritten to the sum of what is left, and a block with nothing left goes. A profile that binds in full comes back byte for byte. Use it when a repin replaced code the profile had samples on (a new pad poll, a moved driver): the dead lines are what holds the bind share under the 90% gate, and LLVM ignores them anyway, so pruning is the honest alternative to `PSOXIDE_PGO_ALLOW_STALE`. The profile is carried across edits first, so run `stamp` on the result to record the tree it now describes.

### Keeping the hottest functions: `hottest` and `rebind --coverage`

`psoxide-pgo hottest IN OUT --coverage PERMILLE [--cold NAME]...` writes `IN` with only the functions that hold `PERMILLE` of its samples, in their original order, names untouched. Functions are taken by descending samples (ties in file order); a function whose name contains a `--cold` fragment is never taken and does not count towards the share (the CD driver and stream readers top the histogram while the CPU waits for the drive, and do not run in a frame). `--cold` repeats. Lines under a kept function (inlined callees included) travel with it, and the `#` record `stamp` wrote stays, so the result still rebinds. It prints how many functions it kept and the share of the counted samples they hold.

Why: a build with `-profile-sample-accurate` treats every function the profile does not name as cold and optimises it for size, and a profile naming everything the replays touched makes LLVM inline hot callees into dozens of callers. Half-Life measured +47 KB of `.text` and `play()` from 56 KB to 128 KB with the whole profile, against 750 permille of the frame samples with the CD and stream functions cold (its `PGO_HOT_COVERAGE_PERMILLE` and `PGO_COLD_FUNCTIONS`). A game that drives its own `collect` calls this after `stamp` instead of keeping a private copy of the job.

`rebind IN ELF OUT --coverage PERMILLE [--cold NAME]...` does the same cut on the profile before it binds (after `--rename`), so the bind share it reports is the share of the profile that is applied, and `--prune` still works on what is left. Without `--coverage`, `--cold` is an error. The output equals Half-Life's former `profile_prune::prune` on the same input (unit test `matches_half_lifes_own_prune_on_a_profile_of_its_shape` keeps a copy of that function as the oracle).

### Following a moved function: `rebind --rename OLD=NEW`

`psoxide-pgo rebind IN ELF OUT --rename psx_asset::read_u32=psx_asset::le::read_u32` renames every function the profile names `OLD` (portable name, as `bind` prints it, as a header or as an inlined callee) to `NEW` before it binds. Without it a function that moved between modules or crates is `missing`, its samples are dropped, and any inline decision that depended on them goes with them. The flag repeats; two profile names that rename onto one are an error.
