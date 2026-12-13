# GoldSrc runtime contracts

`Hsfx<N, HEALTH, SUIT>` owns resident-bank metadata, map dialogue, 15 rotating one-shot voices, charger voice 16 and seven owner-addressed map voices. Each game owns its sole state instance and authored IDs. There is no dynamic dispatch, allocation or second audio driver.

`play_voice_owned` and `play_voice_world_owned` take a stable speaker ID below `SPEECH_OWNER_SHARED`. A second speaker may borrow the last idle one-shot voice while voice 15 is busy. The pool keeps at least one voice, respects `reserve_pool_tail`, and reclaims the borrowed voice on END. When no spare voice is available, a new speaker replaces the line on voice 15. Legacy dialogue always uses voice 15.

Read `speech_voice()` immediately after a nonzero duration to retune that line. Use `stop_speech(owner)` to mute one speaker. Replacing the dialogue bank silences both lines before upload.

All calls must be serialized with map replacement and the caller's SPU users. Playback preserves the previous SDK register sequence, gain arithmetic, stop-before-upload ordering and valid-prefix behavior. A truncated HSFX directory still panics as in the frozen source; this extraction does not claim to harden malformed inputs.

Validation from the editor root:

```sh
cargo test --manifest-path engine/Cargo.toml -p psx-goldsrc
cargo test --manifest-path engine/Cargo.toml -p psx-goldsrc --test hsfx_oracle
```

The oracle compiles frozen HL70072 and CS988f implementations and the actual shared source, using the actual pinned SDK Voice/OneShot register-lowering code. Only MMIO/transfer endpoints are replaced with recorders. Synthetic banks exercise both resident capacities, truncation, invalid payloads, SPU bounds, voice rotation, dialogue duration, map-loop ownership and stop-before-replacement. Frozen code is test-only and has no production callers.

`texture_animation` owns the 20 Hz-to-texture-chain clock, chain membership and
PVS-local change generations used by HL and CS. It borrows the ports' existing
state; display-row writes stay with their map decoders. The simulation driver is
outlined once per caller type, with no heap, vtable or additional resident array.
`PacketRetarget` lets a port keep a stationary view's built world packets across
a chain step: `packets_retargetable` checks once per map that a packet's window,
CLUT and page name exactly one texture and that chain frames differ in nothing
else the packet builders read, then each step stages the changed frames and the
port rewrites those three words in every packet it replays, after its DMA fence.
The unit tests compare every retargeted packet with a fresh build for every
clock pair, row and blend mode.
`model_variant::lookup` decodes their generated sorted three-byte variant rows;
map IDs, model IDs and generated tables stay in each game.

`tests/asset_contract.rs` compares the included frozen pre-extraction texture
driver across every u16 simulation tick, primary/alternate/empty/overlapping
chains and clock wrap. Its lookup oracle preserves the old function with only
generated table references changed to parameters. Original source and line/hash
provenance are retained under `tests/oracles/ASSET-PROVENANCE.json`.

## Shared gameplay modules

`pushable`, `semantic_input`, `route_follow`, `telemetry`, `visibility_logic`,
`hitbox_logic`, `pickup_logic`, `ladder_logic`, `ordering` and `ground_logic`
moved here verbatim from the two ports, which had carried identical or
near-identical copies. They hold no state and no statics; each port keeps its
policy. `ordering` takes the port's ordering-table length as the `OT_LEN`
const parameter (320 for HL, 512 for CS), and `ground_logic` leaves
`prop_spawn_floor_mode` / `prop_uses_occlusion_probe` to each game.
`telemetry` writes the emulator event ports only when the port forwards its
`emulator-telemetry` or `performance-telemetry` feature to this crate.
Small functions that were previously intra-crate carry `#[inline]` so the
games' LTO builds keep their previous inlining.

## Viewmodel

`viewmodel` draws the held weapon for both ports. `build_static` decodes the
pose-invariant half of every triangle (vertex indices, texture, shade, cull
exemption) once per weapon and brightness level; each pose change only
rejects and bucket-sorts (`sort`). `write_chain` writes the sorted triangles,
wrapped in the port's two draw-offset words, as one DMA linked list whose last
node links wherever the port says, so the weapon can sit inside a longer
overlay list; `emit_immediate` writes the same GP0 words directly when the
port's packet storage is short. Storage, shade, cull and depth rules stay with
each port. The unit tests compare the chain with the per-sort decoder both
ports carried before, word for word. `build_static` and `emit_immediate` run
once per weapon and on the storage fallback, so they are optimized for size.
