# psoxide-test

One test harness for every program on the SDK. A repo declares what to build and check in
`psoxide-test.toml` at its root; the harness decides how: stage order, content receipts, the
emulator budget, pass and fail against the committed baseline (`psoxide-test.baseline.toml`), one
result file per run, the clean-clone proof and the install.

## The one command

```
psoxide-test run --tier full      # everything a landing needs; exit 0 only on LANDING: COMPLETE PASS
psoxide-test run                  # the quick pre-check (build, size, one window, precheck journeys)
psoxide-test run --stage journeys # one stage (the build always runs first, usually as a receipt)
psoxide-test bless [--keep-speed] # measure the reference build, write the baseline (speed rows
                                  # record their layouts' sha256 and search stamp and the window
                                  # identity; --keep-speed keeps them, only when every row came
                                  # from searched layouts or none and its identity is unchanged)
psoxide-test lint                 # load the file and every journey; pads and open-loop counts
psoxide-test install [--rebase-facts] # copy bytes a complete full PASS judged into the library
psoxide-test install-check ...    # the install guarantee for a script's install (see Gate profiles)
psoxide-test pin [--write]        # the SDK pin rule for this repo
```

Machine-local paths (gate, frontend, ReARMed core, Redux, library, original game files, the
budget) live in the user config, never in the repo: `~/.config/psoxide-test/config.toml` or
`PSOXIDE_TEST_CONFIG`; `config.example.toml` lists every key.

## Fast iteration

```sh
psoxide-test plan                         # preview local quick routes without building
psoxide-test run --journey boot --journey shop
psoxide-test plan --changed-since HEAD
psoxide-test run --changed-since origin/main
```

Use file stems without `.toml`. Named runs default to build and journeys and skip parsing
unselected routes. A template name selects all its instances. Plans count local files, so
generate build outputs first if they are missing. The built run checks each requested name.

`--changed-since` keeps the regular quick checks and adds journeys whose files, tapes, card
fixtures or golden images changed. It compares the working tree to the given commit, including
staged changes and untracked files outside ignore rules. It can read every route to find inputs.
Map additional repository paths to affected journeys in `psoxide-test.toml` as needed.

```toml
[journeys.impact]
"src/inventory" = ["shop", "pickup"]
"src/title.rs" = ["boot"]
```

These rules match whole path components. They cannot infer arbitrary code dependencies.
Use full runs for release evidence. Full runs, bless and install reject both selectors.

## What a repo declares

| Section | Says |
|---|---|
| `[[build]]` | a build: `commands` (the repo's own entry points, `{out}` is its output dir), `collect`ed files, the `disc` cue, the link `map`; `env` with `{input:NAME}` original files and `{tool:NAME}`; `inputs` path prefixes for a build keyed on its sources alone (a cook); `members` for a disc image's manifest; `images` for other programs it links beside its own map (the scene core, a boot scene), whose symbols the harness writes as `<image>:<name>` into `images.sym`; `exe` names the executable `map` is of on a disc with more than one, and the install records it (`artifacts.exe`) with every image's map and executable (`artifacts.images`) |
| `[[size]]` | the build whose map is judged: text, data, bss and free RAM against the baseline (tolerance 0 unless a `reason` is given); `image` judges one of its `images` instead (baseline entry `<build>:<image>`); `max_bytes` is an absolute ceiling on text + data + bss |
| `[[speed]]` | a window on a poll-bound tape (`tape` + `polls`) or between two game-state conditions (`from` + `until`), measured at phase `offsets`; `models = ["mister"]` adds a row per model; `anchor` (RAM conditions) with `anchor_max_polls` counts the tape and the window from the poll the game's own state first holds at instead of from power-on, so a splash or boot core in front moves neither (`psoxide-test tape-anchor` re-anchors a power-on tape); `anchor_tape` (a tape fed from power-on, the presses that reach the anchored state) lets the anchor come after presses: the anchor must first hold after its last press, and the window's `tape` is counted from it (`tape-anchor --before-out` splits a recording, `tape-join` shows what a disc replays) |
| `[[load]]` | load time on the PSoXide frontend, in VBlanks (and bus cycles): from power-on (no `from`) or a game state `from` to the state `until` (the game's first own frame for a boot, the next scene's first state for a scene load), one input-free or taped replay stopped at `max_polls`; never more VBlanks than the baseline (`max_growth` needs a `reason`) and, at install, never more than the installed build's facts (`--accept-slower` with the owner's words, or `--rebase-facts` for a row that measures something else). Measured in the speed stage |
| `[journeys]` | gate journeys (`files`), the quick tier's `precheck`, enforced conformance rules, `hw`, `only_on`, `instances` (templates played once per required member) |
| `[cross]` | smoke journeys replayed on PCSX-ReARMed and PCSX-Redux, RAM checkpoints only; `boot` of a shipping disc with no input. `boot.until` (RAM conditions on the build's map) with `boot.after` proves the game itself started: the run waits up to `frames` for them, reports the frame they held at, and counts `min_distinct` over the `after` frames only, so a splash or boot core in front cannot pass it alone |
| `[[host]]` | host checks: a command that exits 0, optionally a `metric`; `inputs` and `uses` key it on what it reads |
| `[[clean]]` | a fresh clone of the pushed commit rebuilds these files byte for byte |
| `[[install]]` | the library entry a build becomes |
| `[[requires]]` | results this verdict stands on (a disc image's members): each a complete full PASS of the bytes the image carries |

Unknown keys are errors. A tolerance or an exception needs its reason in the file (a human changes
a bar by editing the file, never the baseline). Journeys say `pad` explicitly and wait on game
state, not on time: open-loop steps are a ratchet in the baseline that only goes down.

When journeys are selected, both tiers check source files before building. A missing pad,
undeclared disc, missing fixture or raised open-loop count can stop the run immediately.
Generated inputs and templates are checked against the build. After the first failed journey,
active jobs finish and unclaimed rows appear as skips, including dependent hardware models.
Use `run --keep-going` to defer validation to the journeys stage and collect every runnable
result. `bless` always stops on failure.

Set `journey_timeout_s` in the local `[budget]` to limit each gate process (positive seconds,
default 7200). The clock starts after a worker acquires an emulator slot. A timeout fails the
row and leaves the gate log for diagnosis.

When a shared slot directory is configured, `queue_timeout_s` limits the wait for slots
(default 1800 seconds). An unusable directory fails the job. The timing file records
`queue:emu` and `queue:redux` inside job durations so contention can be measured separately.

## RAM checks count only once the program has started

Until psx-rt's `_start` has cleared `.bss`, a `.bss` symbol holds whatever RAM held before the
program: on a program of the scene core, the bytes of its stored `.boot` and core image, which the
EXE puts where `.bss` will be. A check such as `wait_until = { sym = "HITS", op = "ge", value = 1 }`
read in those first instructions can hold before the program has run a line. psx-rt therefore keeps
`__psx_rt_started` in `.data`: `"pre_"` (0x5F657270) as the EXE stores it, `"run_"` (0x5F6E7572) once
`.bss` is clear. Every condition set psoxide-test resolves carries `__psx_rt_started eq run_` beside
its own when the build's map has the symbol (`journey::with_started`): every journey step
(`journey::plan`, the `[cross]` smokes), `[[speed]]` window ends and anchors, `[[load]]` `from` (a
non-empty one; an empty `from` is power-on) and `until`, and `[cross]` boot `until`. So no sample taken
before the start can satisfy one. The marker is per map: a run that lists several programs' maps (a
launcher and the game that replaces it, an intro and its game, a member disc's two programs) checks each
condition against the marker of the map its own symbol comes from, so a check of the game waits for the
game's start. Only a condition whose own symbol is ambiguous (in two maps at different addresses) is
refused, as any ambiguous symbol is.

Not covered here: `[journeys]` handed to the PSoXide emulator's `psoxide-gate` (its own runner; the
change it needs is an emulator-repo item), and any tool of a game that reads a route log or RAM itself
(a tape anchor, a replay cue): each applies the same rule, a row before the marker reads `run_` is not
the program's state. Until psoxide-gate has it, a journey adds the condition by hand: first step
`wait_until = { kind = "ram", sym = "__psx_rt_started", op = "eq", value = 0x5F6E7572 }`.

A program that starts through another runtime (the psyq layer of 360X and QD Up) has the rule only if
it defines the same marker: a `u32` named `__psx_rt_started`, `#[no_mangle]`, in `.data` (never
`.bss`), stored as 0x5F657270 and written 0x5F6E7572 right after its own `.bss` clear, before anything
else runs. Without it psoxide-test cannot tell its tick-0 rows from its own state.

## Reading the verdict

```
NitroXide at 1d85d7a618c1 (SDK aaf06b0ffa5d, guest tree equals main 297f088666fe, gate f280c6e711d9, tier full)
  sdk       PASS        1 pass   0 fail   0 skip  run             1 s
  build     PASS        4 pass   0 fail   0 skip  receipt         0 s
  journeys  PASS      166 pass   0 fail   8 skip  receipt         0 s
      pass journey rows  164 row(s): 0 gate process(es) ..., 164 harness receipt(s), 0 carried ...
  ...
  skips: 8 (journeys 8)
VERDICT PASS
LANDING: COMPLETE PASS (every required tier ran on these bytes and passed)
```

- One line per stage: verdict, check counts, `run` / `receipt` / `run+receipt` (where the answer
  came from) and wall time. A red stage prints every check with the file, the condition and the
  value it read.
- `RECEIPT HIT` lines above the table name each stage or row answered from a receipt: same bytes,
  same verdict, nothing started. `journey rows` says how many gate processes ran and how many rows
  came from receipts or were carried from an older gate (carried rows are never a fresh PASS).
- `STANDS ON REAL` lines and the `standing on real` check list the rows of another model that were
  not played: the journey's `real` row passed and its gate's `SIGNALS` line shows none of the events
  that model treats differently (no GP0(1Fh) executed or written for `mister` and `gpu-irq`, no
  broken CD acknowledge for `cd-ack=strict`, no MDEC command for `mdec-req=hidden`), and the journey
  names no `golden_on`. The emulator's docs/conformance.md ("Model equivalence") gives the reason;
  `run --all-models` plays every model of every journey (the audit).
- Every skip is a check with its reason, counted per stage on the `skips:` line.
- `LANDING: COMPLETE PASS` needs `--tier full` on one set of bytes with every declared section;
  otherwise the last line lists what is missing.
- The result is `<work>/<game>/results/<sha256>.json`, named by its content; wall times are in
  `<sha256>.timing.json` beside it. `install` and `[[requires]]` name results by that hash.

## Gate profiles and the install guarantee

**Needs the owner's approval before any lane uses `--profile landing`.** Without `--profile` a full
tier is exactly what it was before profiles existed (the result file is byte-identical: an
install-profile result writes no `profile` key).

```
psoxide-test run --tier full                     # = --profile install: the strict full tier
psoxide-test run --tier full --profile landing   # lighter, opt-in, never installable
```

| | `install` (default) | `landing` |
|---|---|---|
| journeys | every model in `FULL_MODELS` | `real` only; every other model is a skip row naming the landing profile (never a pass) |
| speed rows | every row: the window (the console model, `real`) and each `models` row | the window's `real` row only; each `<name>@<model>` row is a skip naming the landing profile, not measured |
| speed: work per frame, frames presented | mean worse-by over the offsets <= the blessed phase spread | the same, plus `landing_work_slack_permille` thousandths of the blessed mean (per `[[speed]]` window, default 50 = 5%): work may rise and flips may drop by that much |
| speed: p99 | judged as above | reported as a skip (value and baseline kept), not judged |
| frames by vblank count | reported, judged when `frame_budget` is set | the same |
| result JSON | `"schema": 1`, no `profile` key (byte-identical to results before profiles) | `"schema": 2`, `"profile": "landing"`; the verdict line reads `LANDING-PROFILE PASS ... NOT an install pass` |

For a hard pacing limit, add `frame_budget = { vblanks = 2, max_late = 1 }` to a
`[[speed]]` window. This example allows one interval longer than two VBlanks per
measured model and phase offset. Set `max_late = 0` for a strict deadline. The
budget is checked independently of the mean work tolerance. It uses the raw
histogram even on a receipt hit, so changing the limit requires no new replay.
Missing or inconsistent intervals fail the check. A window with N flips must
report N − 1 complete intervals. Leave the field out to report timing without enforcing a budget.

Every complete histogram also reports presentation FPS normalized to 60 Hz,
the 99th-percentile interval and the longest interval in VBlanks, separately
for each offset. The rate is 60 times the number of intervals divided by
the total VBlanks they span. For 50 Hz multiply the reported rate by 5/6.
Display changes measure presentation cadence. Simulation, controller polls
and emulator wall time can all run at different rates. Keep loads in their
own windows to distinguish a slow transition from a slow gameplay frame.

`--profile landing` is refused outside `run --tier full`, and with `--all-models`. A disc image run
on the install profile refuses a `[[requires]]` member whose result is landing-profile.

The install guarantee (`install`, and `install-check` for installs made by a script) refuses
unless the result is a complete, clean, full PASS on the install profile, with a result
`schema` this harness knows (a newer one is refused), and refuses a result slower than the build
installed before it. Only a psoxide-test from this revision on may install: older binaries
ignore the `profile` key and would install a landing result.

Never slower: for every speed row the installed build was judged on whose identity matches, over
the offsets both measured, mean work per frame and p99 not above and mean frames presented not
below the installed build's, within its own phase spread (the strict tolerance, no slack). Such
a row the new result lacks is refused. The facts live beside the installed disc as
`<Name>.speed-facts.json`, bound to the disc they describe:

```
{"schema": 2, "result_sha256": "<hex>", "bin_sha256": "<hex>", "map_sha256": "<hex>"|null,
 "windows": {"<row>": {"offsets": [-12, 0, 12], "flips": [...], "work_per_frame": [...],
   "frame_work_p99": [...],
   "identity": {"tape": "<path>", "tape_sha256": "<hex>", "window": "polls A..B",
                "offsets": [-12, 0, 12], "launch_args": [...], "gate_revision": "<sha>"}}}}
```

`window` is `polls A..B`, or `located from <cond> until <cond>` for a window found by
conditions (an anchored window is `anchored at <cond>; ...`); the tape is hashed at the result's
commit. A state-anchored window (conditions or an anchor) is named by what locates and bounds it:
its `launch_args` (the presses and pad flags that reach the state) and polling budgets
(`max_polls`, `anchor_max_polls`) stay out of its identity, except the tape hold, so a new front
end does not move it. Identities recorded before that rule named both; they are compared in the
same form, so the same conditions still match. A power-on window keeps its launch arguments. A result does not carry the frontend's or
psoxide-pgo's sha256, so the emulator is named by the gate revision. The facts are compared only
when they describe the library's bin (`bin_sha256`) and the row's identity is unchanged. When they
cannot be compared (a disc in the library without facts, schema-1 facts, facts of another bin, a
moved window, a new tape or gate) the install is refused; `--rebase-facts` takes the strict PASS
as the new reference instead and says so loudly. It never waives a comparison that can be made.

`install` reads the library's own facts: none and no disc of that name is the first install;
a disc without facts is refused. A script's install runs `install-check`:

```
psoxide-test install-check --result RESULT.json --repo GAME_CLONE --bin BIN [--map MAP]
    (--facts LIBRARY/<Name>.speed-facts.json --library-bin LIBRARY/<Name>.bin | --first-install)
    [--rebase-facts] [--write-facts OUT.json] [--stamp OUT.json]
```

- `--result`: a result file named `<sha256 of its content>.json`, as `run` writes it; any other
  name is refused.
- `--repo`: a clone of the game holding the result's commit; the game file, layouts and tapes are
  read there, at that commit.
- `--bin`, `--map`: the files about to be installed. The bin must be an `[[install]]` build's bin
  as the result's build stage recorded it, the map that build's recorded map (`--map` is needed
  exactly when the build declares a map).
- `--facts`, `--library-bin`: the library's facts and bin. Missing facts are refused (a typo must
  not disable never-slower) unless `--first-install` says there are none; `--first-install` is
  itself refused when either path exists.
- `--write-facts` writes the new facts; `--stamp` writes, on success only, the marker a deploy
  script checks before it copies a bin (it copies only a bin whose sha256 is the stamp's):

```
{"schema": 1, "result_sha256": "<hex>", "bin_sha256": "<hex>", "map_sha256": "<hex>"|null,
 "profile": "install", "checked_at": "2026-11-22T12:34:56Z", "facts": {<the new facts>}}
```

Exit 0 only on PASS.

A build slower than the installed one goes in only with the owner's approval in words:
`install --accept-slower "<who approved, and what>"` (and the same flag on `install-check`).
It waives only the never-slower comparisons that were made and failed; each one, with its
numbers, goes into the install record with the text (`owner_approval` in the provenance and the
stamp) and is printed loudly. Every other refusal stands, and an approval nothing needed is not
recorded. With `--rebase-facts` on facts that cannot be compared, the text is recorded with why
nothing was measured.

The install also needs a searched layout. Every committed psoxide-pgo layout profile of the
installed builds must carry the search stamp that `psoxide-pgo search` writes as its second
line (format defined in tools/psoxide-pgo, README "The search stamp"):

```
# psoxide-pgo layout 1
# psoxide-pgo searched: method conflict passes <N>
```

Layouts stamped before 2026-12-01 carry the older form `rounds <N> seed <N>` and are accepted
too: seed 0 is a conflict search (its passes as the rounds), which passes at any count. A seed
other than 0 comes from the removed random search and needs at least 600 rounds
(`MIN_SEARCH_ROUNDS`): a search stopped after a round or two carried the same stamp and placed
like no search. A baseline records the stamp as `method`/`passes` (or, blessed before then,
`rounds`/`seed`; both load).

The layouts are read at the result's commit: a `[[build]]`'s `layout_files` (paths in the repo),
or when it names none every tracked `*.layout` file whose first line is `# psoxide-pgo layout
1`. A game with no layout profile passes; a build with `layout = false` has none. A layout from
`order` or `layout` (greedy), or one searched before the stamp existed, is refused: run
`psoxide-test layout` on the commit, commit the layout, bless, and run the full tier on that
commit.

The stamp says where the search placed the code; the build stage proves the ship link put it
there. A `[[build]]` may name `order`, the ordering file its link followed, inside `out`, with
the `<order>.placed` sidecar `psoxide-pgo place` writes collected beside it. On every run the
build stage runs `psoxide-pgo followed <order> <map>` (the psoxide-pgo of the game's pin) and
fails unless every ordered function is in order; the check reports how many placed functions
start where the model put them. The install build (`[[install]] build`) of a game whose
committed layouts include a searched one must name `order`: a driver that links by itself and
falls back to plain order would otherwise ship a stamp the disc does not follow.

## The layout search: `psoxide-test layout`

One command searches every game's I-cache layout, the same way for every game:
`psoxide-test layout [--repo DIR] [--build NAME]` (stage/layout.rs). For each build that names
`layout_files` (one file per build):

1. The unordered first link: the build's own commands with its `unordered_env`, the variables
   that make it link without the layout (`{ HLPSX_NO_LAYOUT = "1" }`, `{ PGO_VARIANT = "off" }`).
2. The seed: the committed layout when it places on that link, else greedy counts
   (`psoxide-pgo layout`) from the same replays as the traces.
3. On the first-link disc, collect one fetch trace for each `[[speed]]` window except holdouts,
   plus each `[[trace]]` window. Frontends with `--profile-start-poll` start the trace and
   optional word counts together in one run. Older frontends first run a locating replay.
   A trace can run on `launch_args` alone with `polls` and no tape.
4. `psoxide-pgo search` (the game's pin) over them, written over the layout file; the log must
   show the conflict search and the file a `method conflict passes N` stamp.
5. The relink, its `order` check, and an independent proof: the order `place` gives the first
   link from the new layout, followed by the relink's map with every placed function where the
   search scored it, and the relink's map not equal to the first link's. Every other build naming
   the same layout file must still link.

The fields it reads besides `layout_files`, `map`, `exe`, `order` and `disc` (each optional, each
only on a build with `layout_files`): `unordered_env` (needed), `link_script` (the script the
ship link places with, default `.psoxide/sdk/psoxide.ld`; a game with its own, a menus region,
names it), `place_map` and `place_exe` (inside `out`: the link `place` sees when it is not
`map`/`exe`, a scene core's resident link), `overlays` (inside `out`: the overlay manifest
of a program with code overlays, psoxide-pgo README "Code overlays"; passed to `layout` with each
window's counts named by the window, and to `search`), and `weight` on a window (default 1).
A wrong script or image shows as placed functions away from their scored address, and the
command fails naming the fields. It commits nothing: commit the layout, then `bless` and the tiers.

### Keeping a speed window out of layout search

Set `holdout = true` in a `[[speed]]` window to reserve it for validation. The default is false.
The window still participates in timing, blessing, regression checks and installation under
the usual tier rules. Quick still samples only the first speed window at offset zero.
Layout search skips the holdout when collecting traces and greedy seed counts. Each searched
build needs at least one other speed window eligible for search or a `[[trace]]` window.
Omit `weight` on holdouts. Only `[[speed]]` accepts `holdout`.

For an independent check, choose a fresh scene. A committed seed may already reflect earlier
runs. Keep the scene out of other traces and external compiler profile collection too.

## Receipts and the SDK pin

Every stage keys a receipt on what it reads (artifacts, journey files, tapes, tool binaries,
declared inputs), never on paths or the clock, so a pin move that leaves the bytes identical
re-runs only the build and the clean clone. A repo may pin any SDK commit whose guest tree equals
SDK main's: the `sdk` stage checks it first (`psoxide-test pin`).

Original game files (`{input:NAME}`) enter keys by content (a git checkout by commit plus its
dirty files). Every child the harness starts leads its own process group and is killed when its
job returns, on a signal, or by a small reaper if the harness itself is killed.

### Naming a wait loop in a speed window

When the automatic wait detector misses a verified idle loop, add a declaration
inside the existing `[[speed]]` window. For example, to name three instructions
starting 16 bytes into a function in the build's main link map, use

```toml
wait_ranges = [{ sym = "game::poll_ready", offset = 16, bytes = 12 }]
```

Use the full symbol name from the map. Add `image = "core"` inside the inline
table to select a named build image. Offsets default to zero. Both counts must
be multiples of four and the length must be positive. Each span must fit in
one unambiguous `.text` symbol. Overlapping spans fail before replay.

The runner resolves addresses once per window and passes each half-open
`--wait-range START..END` to `psoxide-pgo measure` at every offset and model.
The classifier still checks the instructions and fails if the range never
executes. Review the disassembly after changing the loop, especially if code
moves within a function or overlays share addresses. A change in classified
work alone does not establish a frame rate improvement.

Run a fresh `psoxide-test bless` when adding, changing or removing declarations.
Window identity includes the declarations. Replay receipts also include the
resolved addresses. Windows without annotations keep their existing keys.

## Compare pauses without replaying the journey

Use two existing gate `--tick-log` CSVs from the same journey, model and pad settings.
From the SDK root, run

```sh
cargo run --release -p psoxide-perf --bin tick-gaps -- before.csv after.csv --min-ticks 40
```

Add `--scene S` if both logs include a watched scene column named `S`. The tool
compares runs of ticks without a display flip and reports each change, including
longer pauses hidden by a faster total. Exit code 1 means at least one pause
grew. Exit code 2 means invalid or incomparable inputs. A pause can be an
intentional hold. Verify suspected load regressions with the game's load rows.
