# `sdk/` (PSX SDK)

Bare-metal PlayStation 1 SDK: typed wrappers over the hardware with no
engine framework on top. This is the layer you use to write a PS1 program
directly (`_start`, GPU/SPU/GTE access, controller polling) without the
Scene/App machinery in the separate engine component.

The SDK is its own Cargo workspace (`sdk/Cargo.toml`). Code here targets
MIPS (`mipsel-sony-psx`); the GTE crates additionally build for the host so
the editor and emulator share one simulation.

## Crates

| Crate | Purpose |
|-------|---------|
| [`psx-rt`](crates/psx-rt) | Bare-metal runtime: `_start`, BIOS calls, panic, heap, VBlank IRQ counter, corrected i64 builtins, scratchpad regions and scratchpad stacks. |
| [`psx-io`](crates/psx-io) | Volatile MMIO primitives for target code, plus the CD-ROM command surface and the lookup of a file on the disc by name (`psx_io::iso`). |
| [`psx-gpu`](crates/psx-gpu) | High-level GPU API: init, primitives, framebuffers, display-window shifting. What each kind of drawing costs on a console: [DRAWING-COST](docs/DRAWING-COST.md). |
| [`psx-vram`](crates/psx-vram) | Typed VRAM layout primitives: color, rect, tpage, CLUT, upload helpers. |
| [`psx-spu`](crates/psx-spu) | High-level SPU API: typed voices, volume, pitch, ADSR, ADPCM upload, key-on/off, loop chaining, noise. |
| [`psx-sfx`](crates/psx-sfx) | SPU effects: sample banks, the length-based one-shot cutoff, a host-testable voice mixer (lanes, priorities, handles, virtual loops), spatial gains and master volumes. |
| [`psx-seq`](crates/psx-seq) | Sequenced music on the SPU: a script interpreter (sequence, channel, layer), software envelopes, vibrato and portamento, and a note allocator over `psx-sfx`'s hardware seam. |
| [`psx-settings`](crates/psx-settings) | Versioned game preferences with optional memory-card persistence. |
| [`psx-segments`](crates/psx-segments) | Bounded segment selection and launch requests using game-owned state and controls. |
| [`psx-display`](crates/psx-display) | Picture options: the BRIGHTNESS stepper (`DEFAULT`, `DARKER n`, `BRIGHTER n`) with its one-packet GPU overlay, and the SCREEN X/Y stepper, each with row text and a save byte. Host-tested, no heap ([adoption guide](docs/DISPLAY-OPTIONS.md)). |
| [`psx-loading`](crates/psx-loading) | An animated LOADING indicator for blocking loads: a label with stepping dots or a dot spinner and a breathing ink, drawn as plain GP0 rectangles from any `BitmapFont` (no VRAM, no atlas, no heap). Polled from a load loop, redraws only when the picture changes. Host-tested ([adoption guide](docs/LOADING-INDICATOR.md)). |
| [`psx-splash`](crates/psx-splash) | The boot splash every PSoXide game opens with: the Bonnie Studios mark and one line of text (`Built with PSoXide`, say) with a sweeping sheen, faded in, held and faded out over 150 frames, skipped by a fresh Cross, Circle or Start press. One call, `psx_splash::show`, with the pad read through the caller's own closure; a program that does not call it links none of it. Host-tested. |
| [`psx-intro`](crates/psx-intro) | An animated opening for a game: the Bonnie Studios mark as light under water, drawn and played in real time with nothing read from the disc. One call; work memory comes from the caller. |
| [`psx-gte`](crates/psx-gte) | GTE (COP2) wrappers. MIPS emits inline-asm coprocessor ops; host routes through `psx-gte-core`. |
| [`psx-gte-core`](crates/psx-gte-core) | Pure-Rust GTE state machine and fixed-point math. Shared by `psx-gte` and the emulator; bit-exact against a real-console conformance corpus. |
| [`psx-math`](crates/psx-math) | Fixed-point math: Q0.12 angles + sin/cos/atan2, int32 helpers, decimal text formatting. |
| [`psx-pad`](crates/psx-pad) | SIO0 controller polling: digital + DualShock analog, `PadTracker` edges/repeat, diagnostic pacing. One synchronous driver for every game ([PAD](docs/PAD.md)). |
| [`psx-tick`](crates/psx-tick) | Fixed-timestep game clock: per-game tick rate and catch-up policy, a render phase for interpolation, and consistency counters. Callers pass the VBlank count, so every rule is host-testable. |
| [`psx-font`](crates/psx-font) | Bitmap-font atlas: 1bpp source → 4bpp CLUT VRAM texture, GP0 textured-rect draw path. |
| [`psx-fx`](crates/psx-fx) | Arcade-style visual effects: particle pools, screen shake, deterministic RNG. |
| [`psx-asset`](crates/psx-asset) | Runtime parsers for cooked-asset blobs. Consumes `psxed-format` layouts produced by the editor. |
| [`psx-cache`](crates/psx-cache) | Generic no_std slot cache: keyed residency pool with LRU eviction and pinning. |
| [`psx-mc`](crates/psx-mc) | Memory-card driver: SIO0 transport, on-card filesystem format interoperable with the console's card manager, optional LZSS compression. |
| [`psx-osk`](crates/psx-osk) | On-screen keyboard for pad-driven text entry: QWERTY/symbols pages, shift, PS4-style boxed keys. |
| [`psx-pack`](crates/psx-pack) | Guest-side WORLD.PAK parsing + in-place HLZC/LZ4 decompression (reader half of `psx-iso`). |
| [`psx-cdstream`](crates/psx-cdstream) | Interrupt-driven CD streaming: a queue of read requests drained one sector per drive interrupt, seek-first, abortable at the next sector, contiguous requests chained without a seek, and a drive arbiter for CD-DA. The state machine is host-tested against a scripted drive. |
| [`psx-residency`](crates/psx-residency) | Residency policy for streamed data: contiguous page pools with generation handles, priority classes, pinning, distance-then-LRU eviction, retry backoff, and a fixed-slot policy. It decides what to load and what to evict and never touches the drive; reads go out through a trait. Host-tested, no heap. |
| [`psx-residency-sim`](crates/psx-residency-sim) | Host-only route simulator for `psx-residency`: replays a route through a region graph against the real policy and a drive model built from the silicon seek and read measurements, and reports deadline slack and misses. |
| [`psx-telemetry`](crates/psx-telemetry) | Shared guest/host telemetry id tables for the emulator profiling hooks. |
| [`psx-fmv`](crates/psx-fmv) | FMV playback building blocks: STR sector demux, BS v2 bitstream to MDEC run-length decode, MDEC upload/decode via DMA0/DMA1 (guest only). |
| [`psx-core`](crates/psx-core) | The scene core: the resident code at 0x801FDF00..0x801FFF00 that owns the CD drive, the scene table, scene and program switches and the handoff block while one program on a disc hands over to the next; programs embed its prebuilt image (feature `link`) and call its fixed jump-table slots. |
| [`psx-scene-abi`](crates/psx-scene-abi) | The scene core's fixed layout shared by the guest, the disc tools, the post-link checks and the harness: core window, handoff block, slot addresses and the `SCENES.TBL` wire format. |

There is no umbrella crate: games depend on the subsystem crates they use.
A standalone game should use the pinned bootstrap workflow described in the
root README, rather than copying SDK directories by hand; several shared
dependencies still live outside `sdk/`.

## Examples

Bare-metal programs in [`examples/`](examples), each its own workspace.
Build and run them via the top-level `Makefile` (see the
[root README](../README.md#build-a-triangle)).

| Example | Shows |
|---------|-------|
| `hello-tri` | A single GPU triangle. |
| `hello-tex` | Textured primitives + CLUT upload. |
| `hello-ot` | Ordering-table depth sorting. |
| `hello-input` | Controller polling via `psx-pad`. |
| `sfxbench` | Cycles the `psx-sfx` bookkeeping costs: placement gains, the mixer's level update, an idle tick and a stealing `play`. |
| `hello-seq` | Plays a song cooked by `psx-seq-cook` from the player's own cartridge through `psx-seq` and reports what the sequencer costs. |
| `pollbench` | Cycles one `Controllers` poll costs: port 1, an empty port 2, both. |
| `hello-splash` | The boot splash at every brightness step, then with another line; the frame-identity and size harness for `psx-splash`. |
| `hello-gte` | GTE-accelerated transforms. |
| `hello-audio` | SPU voice playback. |
| `hello-cdda` | CD-DA audio tracks. |
| `hello-xa` | XA-ADPCM music: four generated songs interleaved in one file, played through `psx_io::cd::xa` with a pad-driven switch (`make hello-xa-disc`). |
| `hello-xa-resume` | An XA song surviving a data read: suspends it, reads sectors through the polled reader, resumes, and checks the head, the song clock, the drive command log and the audio (`make hello-xa-resume-gate`). |
| `hello-spstack` | A call tree run on a scratchpad stack under VBlank IRQs, checked against the RAM stack; `stack-guard` (`tools/psoxide-hazard`) proves it fits. |
| `hello-gteirq` | RTPS run under VBlank IRQs, checking that psx-rt's handler never runs a GTE command twice. The emulator models this since its commit c7e3ea8; a console run remains the reference. |
| `hello-spu-upload` | Samples sent with `Spu::begin_upload` while the program copies RAM, clears a table by DMA and switches the CD input, read back from sound RAM and compared with `Spu::upload_adpcm` (`make hello-spu-upload-gate`). The emulator only so far; the drain at the end of a transfer is a console's to prove. |
| `hello-present` | Frames drawn through the GP0 port and handed to `psx_rt::present::Presenter::present_drawn`, mixed with chain frames: each flips once, only after its closing GP0(1Fh) set GPUSTAT bit 24, never sooner than the cap. |
| `hello-diag` | The console stop-panel (`psx-rt` feature `console-diag`) shown on purpose: a stall, a fault, a panic, a failed CD read, an oversized GPU list node or a jump to nowhere (`wild`), chosen by `HELLO_DIAG_MODE`. See [CONSOLE-STOP-PANEL](docs/CONSOLE-STOP-PANEL.md). |
| `hello-fault` | Panics on purpose (an out-of-range index) so `tools/abort_gate.sh` can prove a `panic=immediate-abort` guest records the `break` in `__psx_rt_fault_*` and that `psoxide-size faults` names `main`; the shared panic policy lives in `tools/psoxide-size`. |
| `hello-present-queue` | The one present path (`psx_rt::present`, [PRESENT](docs/PRESENT.md)) at 60, 30 and 20 fps and under a varying load, frames of one chain and of two, each frame's kick and flip checked edge by edge from a VBlank hook (`make hello-present-queue-gate`). |
| `hello-present-cd` | The one present path while the drive delivers sectors (polled reads and a `psx-cdstream` stream) and across instruction-cache flushes, against the same reads with presenting off (`make hello-present-cd-gate`). |
| `hello-fmv` | FMV console test: streams a 2x STR with XA audio, decodes it with `psx-fmv`, and shows sector counts (LOST/BAD) over the video. |
| `hello-memcard` | Non-destructive memory-card diagnostic: reads and hashes all 1024 frames, then (L1+R1+Cross) writes and verifies one test save. |
| `hello-card-beside` | A verified save, a read and a delete on the memory card moved beside a program that keeps drawing (`psx_mc::FrameTransfer`, `CardJob::step_beside`), against the blocking path (`make hello-card-beside-gate`). The emulator only so far. |
| `hello-memprobe` | Checks psx-rt's `memcpy`/`memset`/`memcmp` against reference loops for every size and alignment; prints `MEMPROBE PASS` or `FAIL`. |
| `hello-asmprobe` | Differential test and cycle benchmark for the the console's tagged-stream link loop (`psx-gpu`) and the hand-scheduled `clip_lanes8_plane` kernel (`psx-math`): bit-identical against their portable definitions on random and edge inputs, then timed; prints `ASMPROBE PASS` or `FAIL` and `BENCH` lines. |
| `hello-pack` | `psx_pack::cd` smoke test: streams raw and compressed WORLD.PAK chunks off the disc and checks them. |
| `pack-bench` | Times `psx_pack::cd`'s load paths (`load_chunk` per chunk against `find_entry_bounced` plus `load_run`) on a real level change from a game's WORLD.PAK, and checks every chunk's FNV. |
| `hello-cdstream` | `psx-cdstream` on a disc: single, chained, prioritised, aborted-and-resumed and sustained reads of a known file checked byte for byte, an audio lease taken mid-read, and the foreground cost of a long read (`make hello-cdstream-disc`, `make hello-cdstream-gate`). |
| `hello-cddrain` | `psx_cdstream::drain` popping sectors from the CD interrupt while the polled reader runs: one read, a partial last sector, thirty back-to-back reads, a cancel and the watchdog, every byte checked (`make hello-cddrain-disc`, `make hello-cddrain-gate`). |
| `hello-cdsingle` | `psx_cdstream::single`, the transport for one request at a time: a second request refused while one runs, the cheap progress counter under a main loop that looks every six VBlanks, a cancel, a park with the submissions counter, an exact byte bound, the CD source open only while busy with a polled read between requests, a hand-off of the controller to polled code, and an unreadable sector (`make hello-cdsingle-disc`, `make hello-cdsingle-gate`). |
| `hello-cdchunk` | The smallest user of `psx_cdstream::single` and the size probe of a game that streams one chunk at a time: a chunk with an exact byte bound, a cancel, and a polled read, with no screen output (`make hello-cdchunk-disc`, `make hello-cdchunk-gate`). |
| `hello-cdlean` | The smallest transport, `psx_cdstream::lean` (no counters, no tickets): a chunk with an exact byte bound looked at every six VBlanks, a refused second submit, a cancel, and a polled read, with no screen output (`make hello-cdlean-disc`, `make hello-cdlean-gate`). |
| `hello-cdcount` | `psx_cdstream::counted`, the lean transport plus the handler's sector count: the count read while a request is in flight (every announced sector already in the destination), an exact byte bound, a park, a cancel read as `Failed` with error 0, an unreadable sector with its failure code, and a polled read, gated on real, mister and mister with `gpu-irq=never` (`make hello-cdcount-disc`, `make hello-cdcount-gate`). |
| `hello-cdpause` | The console's two-response Pause against `SectorReader::stop_proved`: the second response 1.2 to 3.9 million clocks after the first, a Pause refused during a seek and sent again (`make hello-cdpause-disc`, `make hello-cdpause-gate`; needs an emulator with the silicon Pause model). |
| `hello-scene` | Two programs and two overlays on the scene core: in-RAM scene switches, overlay loads and evictions and a program switch, each checked against the handoff block (`hello-scene: B PASS`). |
| `hello-boot` | A program on the scene core with boot-only memory: the splash and the film player run from `.boot`, then the program writes over that memory and draws again, proving nothing resident was placed there. |
| `hello-core-overlay` | A fixed-address overlay of a program on the core (`psoxide-overlay.ld`, `psx-exe --overlay`), loaded, written over and loaded again: volatile, tail and hosted overlays reload, a swap overlay reports STALE. |
| `hello-modular` | A member disc of two programs on the core whose scenes declare the images they need (`needs=`): carried, service, volatile, tailed and hosted overlays, alone or nested under a launcher; its soak switches between the programs hundreds of times; each program prints its entry state (the scene-core gate, `tools/scene_core_gate.sh`). |
| `hello-called` | A program that calls another program twice and gets its machine back: the called one is built with psx-rt's `called-program`, so its `_start` returns and its entry state leaves the caller's VRAM, display and CD mixer alone (Hollow Knight's intro blob; the scene-core gate). |
| `hello-anchor` | A title, a load after Start (20 or 50 VBlanks, feature `long-load`) and a Cross counted from the load's end: the speed window anchored after presses, where the post-anchor press lands on the same frame whatever the load's length (tools/anchor_tape_gate.sh, in the scene-core gate). |
| `hello-flipcap` | The presentation cap: no display flip within two VBlanks of the last (30 fps NTSC), queued and direct, and an explicit opt-out for 60 fps; prints `FLIPCAP PASS` or `FAIL` (`make hello-flipcap-disc`, `make hello-flipcap-gate`). |
| `hello-wide` | Every `psx_math::Wide` / `WideU` / `Mask64` operation against a reference built from 32-bit arithmetic only, on the target; prints `WIDE PASS` or `FAIL`. Its link map must pass the symbol gate (`make hello-wide-gate`). |
| `hello-wide-div` | Every `psx_math::wide_div` operation (division of a `Wide` / `WideU`, 128-bit product, ratio compare) against a bit-by-bit 32-bit reference, on the target; prints `WIDEDIV PASS` or `FAIL` and the cycles per call of each. Its link map must pass the symbol gate (`make hello-wide-gate`). |
| `hello-i64probe` | Runs software 64-bit multiply/divide/modulo on the target and checks the results; covers psx-rt's `__divdi3`/`__moddi3` overrides. |
| `hello-fnv` | `psx_pack::Fnv32` (`update`, `update_bulk`, `push`, `fnv1a32`) against plain FNV-1a on the target, for every length 0..=67 at every alignment and every two- and three-way split; prints `FNV PASS` or `FNV FAIL`. |
| `hello-icache` | Rewrites a function in cached RAM and checks that `psx_rt::cache::flush_instruction_cache` makes the CPU run the new code; prints `ICACHE PASS`, `INCONCLUSIVE` (nothing was stale) or `FAIL`. |
| `hello-overlay` | Same-compilation Rust cold entry and resident service, caller-owned arena, scoped static-call binding and unload/re-admit generation checks. Uses its own checked packaging recipe; see [the example](examples/hello-overlay/README.md). |
| `cdda-read-contention` | CD-ROM conformance probe: issues a data read while CD-DA is playing and records which IRQ the drive raises. |

## See also

- [Root README](../README.md): builds, example discs and downstream use.
- [Editor, engine and Cortex](https://github.com/EBonura/PSoXide-editor).
- [Emulator](https://github.com/EBonura/PSoXide-emulator).
