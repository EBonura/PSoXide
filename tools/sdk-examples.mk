ROOT := $(CURDIR)
TARGET := mipsel-sony-psx
BUILD ?= $(ROOT)/build/examples
EXAMPLE ?= hello-tri
FRONTEND ?=
# LLVM's MIPS delay-slot filler searches backwards only by default. Searching
# the successor block and past calls as well fills most of the remaining
# slots: hl-psx measured 7% of executed instructions as delay-slot nops, and
# +2.3% rendered FPS with 10.9 KB less .text from these two switches. Every
# search can leave a load in a slot whose consumer runs inside the load delay,
# so the link is always followed by hazard-patch (tools/psoxide-hazard), which
# reroutes those branches through psx-rt's HAZARD_TRAMPOLINES and rescans. The
# PGO driver runs it, hazard-scan and stack-guard in-process with the link
# map it has the link write, so every jump table is proven from the map and
# every scratchpad stack call tree is proven to fit its region.
# The load delay is filled by the post-RA list scheduler alone: LLVM's MIPS
# branch expansion pass then puts a nop after every load whose next
# instruction reads it, without moving anything. Register reuse (one
# temporary for everything) leaves that scheduler little to move, so it is
# allowed to rename registers to break anti-dependences
# (-break-anti-dependencies=all) and to reorder memory accesses alias
# analysis proves independent (-enable-aa-sched-mi; volatile accesses keep
# their order). Half-Life retail link: 23% fewer load-use nops, .text -8.9 KB.
PSX_DELAY_SLOT_FLAGS := "-Cllvm-args=-disable-mips-df-succbb-search=false","-Cllvm-args=-disable-mips-df-forward-search=false","-Cllvm-args=-break-anti-dependencies=all","-Cllvm-args=-enable-aa-sched-mi"
# Panics are a bare `break` at the faulting instruction (-Cpanic=immediate-abort),
# the shared policy of tools/psoxide-size (policy.rs): core::fmt, the panic
# locations and their file names stay out of the image, and psx-rt records
# Cause/EPC/BadVAddr for `psoxide-size faults`. PSOXIDE_PANIC_MESSAGES=1 builds
# with the formatted panic instead.
PSX_PANIC_ABORT_FLAGS := "-Zunstable-options","-Cpanic=immediate-abort"
ifneq ($(filter-out 0,$(PSOXIDE_PANIC_MESSAGES)),)
PSX_PANIC_FLAGS :=
else
PSX_PANIC_FLAGS := $(PSX_PANIC_ABORT_FLAGS),
endif
# BOOT=1 links the example with boot-only memory (sdk/psoxide-boot.ld: the splash and the film
# player run from the start of the heap and are stored after .data). That link writes an ELF,
# and the PGO driver writes the EXE from its load addresses (psx-exe); every other link writes
# the EXE itself.
ifneq ($(filter-out 0,$(BOOT)),)
PSX_LINK_FLAGS := "-Clink-arg=-T../../psoxide-boot.ld","-Clink-arg=-T../../psoxide.ld"
else
PSX_LINK_FLAGS := "-Clink-arg=-T../../psoxide.ld","-Clink-arg=--oformat=binary"
endif
# The example's cargo invocation. Flags go in through --config rather than
# RUSTFLAGS so the PGO driver can append its own (RUSTFLAGS would replace them).
EXAMPLE_CARGO = build --release --target $(TARGET) -Zbuild-std=core -Zbuild-std-features=compiler-builtins-mem \
	--target-dir "$(BUILD)" \
	--config 'target.$(TARGET).rustflags=[$(PSX_PANIC_FLAGS)$(PSX_DELAY_SLOT_FLAGS),$(PSX_LINK_FLAGS)]'
# Profile-guided builds (tools/psoxide-pgo/README.md). `example` applies
# PGO_PROFILE when it exists, as variant PGO_VARIANT, and builds plainly
# otherwise; either way the driver runs the patcher, scanner and stack guard.
PGO = cargo run -q --release --locked -p psoxide-pgo --
PGO_PROFILE ?= sdk/examples/$(EXAMPLE)/pgo.prof
PGO_VARIANT ?= default
# Extra collect arguments, placed after the tape: `--polls FROM..TO` keeps only
# gameplay samples from it, `--launch-arg ARG` passes ARG to the frontend.
PGO_ARGS ?=
PGO_VARIANTS ?= --variant off --variant default --variant hot=500 --variant hot=500+profi
GATE ?=

.PHONY: example disc hello-tri hello-tri-disc run-tri examples pgo-collect pgo-choose hello-xa-disc hello-xa-gate hello-xa-stop-gate hello-xa-resume-disc hello-xa-resume-gate hello-cdstream-disc hello-cdstream-gate hello-cdsingle-disc hello-cdsingle-gate hello-cdchunk-disc hello-cdchunk-gate hello-cdlean-disc hello-cdlean-gate hello-cdcount-disc hello-cdcount-gate hello-cddrain-disc hello-cddrain-gate hello-gteirq-disc hello-gteirq-gate hello-spu-upload-disc hello-spu-upload-gate hello-card-beside-disc hello-card-beside-gate hello-cdpause-disc hello-cdpause-gate hello-present-queue-disc hello-present-queue-gate hello-present-cd-disc hello-present-cd-gate hello-wide-gate
examples:
	@set -e; for example in hello-tri hello-input hello-ot hello-gte hello-tex hello-memcard hello-spstack hello-gteirq hello-present hello-present-queue hello-asmprobe; do $(MAKE) -f tools/sdk-examples.mk disc EXAMPLE=$$example; done

example:
	@test -f "sdk/examples/$(EXAMPLE)/Cargo.toml"
	$(PGO) apply --crate "sdk/examples/$(EXAMPLE)" --profile "$(PGO_PROFILE)" \
		--variant "$$(test -f "$(PGO_PROFILE)" && echo "$(PGO_VARIANT)" || echo off)" -- $(EXAMPLE_CARGO)
disc: example
	cargo run --locked --release -p mkisopsx -- --diag --exe "$(BUILD)/$(TARGET)/release/$(EXAMPLE).exe" --out "$(BUILD)/$(TARGET)/release/$(EXAMPLE).bin" --volume PSOXIDESDK
# make pgo-collect EXAMPLE=x TAPE=route.pxtape FRONTEND=frontend [PGO_ARGS="--polls 100..1400"]
pgo-collect:
	@test -n "$(FRONTEND)" -a -n "$(TAPE)" || (echo "Set FRONTEND and TAPE"; exit 1)
	$(PGO) collect --crate "sdk/examples/$(EXAMPLE)" --frontend "$(FRONTEND)" --tape "$(TAPE)" $(PGO_ARGS) \
		--out "$(PGO_PROFILE)" -- $(EXAMPLE_CARGO)
# make pgo-choose EXAMPLE=x GATE='script printing key=value lines for $$PSOXIDE_PGO_IMAGE'
# (`$$PSOXIDE_PGO measure` prints gameplay-window totals for one tape)
pgo-choose:
	@test -n '$(GATE)' || (echo "Set GATE"; exit 1)
	$(PGO) choose --crate "sdk/examples/$(EXAMPLE)" --profile "$(PGO_PROFILE)" --gate '$(GATE)' $(PGO_VARIANTS) \
		-- $(EXAMPLE_CARGO)
# hello-xa plays four generated songs from SONGS.XA: synthesise the WAVs, encode
# them as one interleaved XA file, build the example and put both on a disc.
XA_DIR := $(BUILD)/hello-xa-songs
hello-xa-disc:
	cargo run -q --release --locked -p psx-audio-cook --example xa_demo_songs -- "$(XA_DIR)"
	cargo run -q --release --locked -p psx-audio-cook -- xa-encode "$(XA_DIR)/SONGS.XA" \
		"$(XA_DIR)/song0_pad.wav" "$(XA_DIR)/song1_high.wav" "$(XA_DIR)/song2_blips.wav" "$(XA_DIR)/song3_whistle.wav" \
		--manifest "$(XA_DIR)/songs.json"
	$(MAKE) example EXAMPLE=hello-xa
	cargo run --locked --release -p mkisopsx -- --diag --exe "$(BUILD)/$(TARGET)/release/hello-xa.exe" \
		--out "$(BUILD)/$(TARGET)/release/hello-xa.bin" --volume PSOXIDESDK --xa-file "$(XA_DIR)/SONGS.XA"
# Plays hello-xa headless and checks the audio capture: make hello-xa-gate FRONTEND=/path/to/frontend
hello-xa-gate: hello-xa-disc
	@test -n "$(FRONTEND)" || (echo "Set FRONTEND to the PSoXide-emulator executable"; exit 1)
	cargo build -q --release --locked -p psx-audio-cook
	sh tools/xa_gate.sh "$(FRONTEND)" "$(BUILD)/$(TARGET)/release/hello-xa.cue" $(or $(CARGO_TARGET_DIR),target)/release/psx-audio-cook
# Stops hello-xa's songs while it keeps polling: make hello-xa-stop-gate FRONTEND=/path/to/frontend
hello-xa-stop-gate: hello-xa-disc
	@test -n "$(FRONTEND)" || (echo "Set FRONTEND to the PSoXide-emulator executable"; exit 1)
	cargo build -q --release --locked -p psx-audio-cook
	sh tools/xa_stop_gate.sh "$(FRONTEND)" "$(BUILD)/$(TARGET)/release/hello-xa.cue" $(or $(CARGO_TARGET_DIR),target)/release/psx-audio-cook
# hello-xa-resume plays one song, reads data sectors while it is suspended,
# resumes it and checks the player, the song clock, the drive command log and
# the audio capture. The songs run 24 s so the pause and the resume both land
# well inside them.
XA_RESUME_DIR := $(BUILD)/hello-xa-resume-songs
hello-xa-resume-disc:
	cargo run -q --release --locked -p psx-audio-cook --example xa_demo_songs -- "$(XA_RESUME_DIR)" 24
	cargo run -q --release --locked -p psx-audio-cook -- xa-encode "$(XA_RESUME_DIR)/SONGS.XA" \
		"$(XA_RESUME_DIR)/song0_pad.wav" "$(XA_RESUME_DIR)/song1_high.wav" "$(XA_RESUME_DIR)/song2_blips.wav" "$(XA_RESUME_DIR)/song3_whistle.wav" \
		--manifest "$(XA_RESUME_DIR)/songs.json"
	$(MAKE) example EXAMPLE=hello-xa-resume
	cargo run --locked --release -p mkisopsx -- --diag --exe "$(BUILD)/$(TARGET)/release/hello-xa-resume.exe" \
		--out "$(BUILD)/$(TARGET)/release/hello-xa-resume.bin" --volume PSOXIDESDK --xa-file "$(XA_RESUME_DIR)/SONGS.XA"
# Runs hello-xa-resume headless and checks it: make hello-xa-resume-gate FRONTEND=/path/to/frontend
hello-xa-resume-gate: hello-xa-resume-disc
	@test -n "$(FRONTEND)" || (echo "Set FRONTEND to the PSoXide-emulator executable"; exit 1)
	cargo build -q --release --locked -p psx-audio-cook
	sh tools/xa_resume_gate.sh "$(FRONTEND)" "$(BUILD)/$(TARGET)/release/hello-xa-resume.cue" $(or $(CARGO_TARGET_DIR),target)/release/psx-audio-cook
# hello-gteirq: a GTE command under dispatched interrupts, the dispatcher's order, and `$28` across a hook and a handler.
hello-gteirq-disc:
	$(MAKE) disc EXAMPLE=hello-gteirq
# Runs hello-gteirq headless and checks its verdict: make hello-gteirq-gate FRONTEND=/path/to/frontend
hello-gteirq-gate: hello-gteirq-disc
	@test -n "$(FRONTEND)" || (echo "Set FRONTEND to the PSoXide-emulator executable"; exit 1)
	sh tools/gteirq_gate.sh "$(FRONTEND)" "$(BUILD)/$(TARGET)/release/hello-gteirq.cue"
hello-spu-upload-disc:
	$(MAKE) disc EXAMPLE=hello-spu-upload
# Runs hello-spu-upload headless and checks its verdict: make hello-spu-upload-gate FRONTEND=/path/to/frontend
hello-spu-upload-gate: hello-spu-upload-disc
	@test -n "$(FRONTEND)" || (echo "Set FRONTEND to the PSoXide-emulator executable"; exit 1)
	sh tools/spu_upload_gate.sh "$(FRONTEND)" "$(BUILD)/$(TARGET)/release/hello-spu-upload.cue"
hello-card-beside-disc:
	$(MAKE) disc EXAMPLE=hello-card-beside
# Runs hello-card-beside headless with a fresh card and checks its verdict: make hello-card-beside-gate FRONTEND=/path/to/frontend
hello-card-beside-gate: hello-card-beside-disc
	@test -n "$(FRONTEND)" || (echo "Set FRONTEND to the PSoXide-emulator executable"; exit 1)
	sh tools/card_beside_gate.sh "$(FRONTEND)" "$(BUILD)/$(TARGET)/release/hello-card-beside.cue"
# hello-cdstream streams CDTEST.BIN, the deterministic file mkisopsx writes with
# --cdtest-sectors, through psx-cdstream and checks every byte. 960 sectors is
# nearly all the boot area has room for after the executable.
CDSTREAM_SECTORS ?= 960
hello-cdstream-disc:
	$(MAKE) example EXAMPLE=hello-cdstream
	cargo run --locked --release -p mkisopsx -- --diag --exe "$(BUILD)/$(TARGET)/release/hello-cdstream.exe" \
		--out "$(BUILD)/$(TARGET)/release/hello-cdstream.bin" --volume PSOXIDESDK --cdtest-sectors $(CDSTREAM_SECTORS)
# Runs hello-cdstream headless and checks its verdict: make hello-cdstream-gate FRONTEND=/path/to/frontend
hello-cdstream-gate: hello-cdstream-disc
	@test -n "$(FRONTEND)" || (echo "Set FRONTEND to the PSoXide-emulator executable"; exit 1)
	sh tools/cdstream_gate.sh "$(FRONTEND)" "$(BUILD)/$(TARGET)/release/hello-cdstream.cue"
# hello-cdsingle streams CDTEST.BIN through the single-transfer transport (psx_cdstream::single):
# one request at a time, the cheap progress counter, cancel, park, the byte bound, the source closed
# between requests, a hand-off to polled code.
hello-cdsingle-disc:
	$(MAKE) example EXAMPLE=hello-cdsingle
	cargo run --locked --release -p mkisopsx -- --diag --exe "$(BUILD)/$(TARGET)/release/hello-cdsingle.exe" \
		--out "$(BUILD)/$(TARGET)/release/hello-cdsingle.bin" --volume PSOXIDESDK --cdtest-sectors $(CDSTREAM_SECTORS)
# Runs hello-cdsingle headless and checks its verdict: make hello-cdsingle-gate FRONTEND=/path/to/frontend
hello-cdsingle-gate: hello-cdsingle-disc
	@test -n "$(FRONTEND)" || (echo "Set FRONTEND to the PSoXide-emulator executable"; exit 1)
	sh tools/cdsingle_gate.sh "$(FRONTEND)" "$(BUILD)/$(TARGET)/release/hello-cdsingle.cue"
# hello-cdchunk is the smallest user of psx_cdstream::single: one chunk with an exact byte bound,
# a cancel, then a polled read (no screen output; its image is the size probe of such a game).
hello-cdchunk-disc:
	$(MAKE) example EXAMPLE=hello-cdchunk
	cargo run --locked --release -p mkisopsx -- --diag --exe "$(BUILD)/$(TARGET)/release/hello-cdchunk.exe" \
		--out "$(BUILD)/$(TARGET)/release/hello-cdchunk.bin" --volume PSOXIDESDK --cdtest-sectors $(CDSTREAM_SECTORS)
# Runs hello-cdchunk headless and checks its verdict: make hello-cdchunk-gate FRONTEND=/path/to/frontend
hello-cdchunk-gate: hello-cdchunk-disc
	@test -n "$(FRONTEND)" || (echo "Set FRONTEND to the PSoXide-emulator executable"; exit 1)
	sh tools/cdchunk_gate.sh "$(FRONTEND)" "$(BUILD)/$(TARGET)/release/hello-cdchunk.cue"
# hello-cdlean is the smallest transport, psx_cdstream::lean: no counters, no tickets; one chunk with an
# exact byte bound, a refused second submit, a cancel, then a polled read.
hello-cdlean-disc:
	$(MAKE) example EXAMPLE=hello-cdlean
	cargo run --locked --release -p mkisopsx -- --diag --exe "$(BUILD)/$(TARGET)/release/hello-cdlean.exe" \
		--out "$(BUILD)/$(TARGET)/release/hello-cdlean.bin" --volume PSOXIDESDK --cdtest-sectors $(CDSTREAM_SECTORS)
# Runs hello-cdlean headless and checks its verdict: make hello-cdlean-gate FRONTEND=/path/to/frontend
hello-cdlean-gate: hello-cdlean-disc
	@test -n "$(FRONTEND)" || (echo "Set FRONTEND to the PSoXide-emulator executable"; exit 1)
	sh tools/cdlean_gate.sh "$(FRONTEND)" "$(BUILD)/$(TARGET)/release/hello-cdlean.cue"
# hello-cdcount is psx_cdstream::counted, the lean transport plus the sector count the handler keeps: the count read
# while a request is in flight, a byte bound, a park, a cancel and an unreadable sector. The gate runs it on real,
# mister and mister,gpu-irq=never.
hello-cdcount-disc:
	$(MAKE) example EXAMPLE=hello-cdcount
	cargo run --locked --release -p mkisopsx -- --diag --exe "$(BUILD)/$(TARGET)/release/hello-cdcount.exe" \
		--out "$(BUILD)/$(TARGET)/release/hello-cdcount.bin" --volume PSOXIDESDK --cdtest-sectors $(CDSTREAM_SECTORS)
# Runs hello-cdcount headless and checks its verdict: make hello-cdcount-gate FRONTEND=/path/to/frontend
hello-cdcount-gate: hello-cdcount-disc
	@test -n "$(FRONTEND)" || (echo "Set FRONTEND to the PSoXide-emulator executable"; exit 1)
	sh tools/cdcount_gate.sh "$(FRONTEND)" "$(BUILD)/$(TARGET)/release/hello-cdcount.cue"
# hello-cddrain reads CDTEST.BIN with the polled reader while psx_cdstream::drain pops the sectors
# from the CD interrupt, and checks every byte.
hello-cddrain-disc:
	$(MAKE) example EXAMPLE=hello-cddrain
	cargo run --locked --release -p mkisopsx -- --diag --exe "$(BUILD)/$(TARGET)/release/hello-cddrain.exe" \
		--out "$(BUILD)/$(TARGET)/release/hello-cddrain.bin" --volume PSOXIDESDK --cdtest-sectors $(CDSTREAM_SECTORS)
# Runs hello-cddrain headless and checks its verdict: make hello-cddrain-gate FRONTEND=/path/to/frontend
hello-cddrain-gate: hello-cddrain-disc
	@test -n "$(FRONTEND)" || (echo "Set FRONTEND to the PSoXide-emulator executable"; exit 1)
	sh tools/cddrain_gate.sh "$(FRONTEND)" "$(BUILD)/$(TARGET)/release/hello-cddrain.cue"
# hello-cdpause plays the console's two-response Pause (second response 1.2 to 3.9 million clocks later,
# refused during a seek) against psx_io::cd::reader::SectorReader::stop_proved on the emulator's model of it.
hello-cdpause-disc:
	$(MAKE) example EXAMPLE=hello-cdpause
	cargo run --locked --release -p mkisopsx -- --diag --exe "$(BUILD)/$(TARGET)/release/hello-cdpause.exe" \
		--out "$(BUILD)/$(TARGET)/release/hello-cdpause.bin" --volume PSOXIDESDK --cdtest-sectors 960
# hello-flipcap checks the presentation cap (no flip within 2 VBlanks of the last, an explicit opt-out for 60 fps).
hello-flipcap-disc:
	$(MAKE) example EXAMPLE=hello-flipcap
	cargo run --locked --release -p mkisopsx -- --diag --exe "$(BUILD)/$(TARGET)/release/hello-flipcap.exe" --out "$(BUILD)/$(TARGET)/release/hello-flipcap.bin" --volume PSOXIDESDK
hello-flipcap-gate: hello-flipcap-disc
	@test -n "$(FRONTEND)" || (echo "Set FRONTEND to the PSoXide-emulator executable"; exit 1)
	sh tools/flipcap_gate.sh "$(FRONTEND)" "$(BUILD)/$(TARGET)/release/hello-flipcap.cue"
# hello-present-queue presents 240 frames through the one present path at 60, 30 and 20 fps and under a
# varying load, and checks each frame's kick and flip edge by edge.
hello-present-queue-disc:
	$(MAKE) example EXAMPLE=hello-present-queue
	cargo run --locked --release -p mkisopsx -- --diag --exe "$(BUILD)/$(TARGET)/release/hello-present-queue.exe" --out "$(BUILD)/$(TARGET)/release/hello-present-queue.bin" --volume PSOXIDESDK
hello-present-queue-gate: hello-present-queue-disc
	@test -n "$(FRONTEND)" || (echo "Set FRONTEND to the PSoXide-emulator executable"; exit 1)
	sh tools/present_gate.sh "$(FRONTEND)" "$(BUILD)/$(TARGET)/release/hello-present-queue.cue"
# hello-present-cd presents chain and drawn frames while the drive delivers sectors (polled and
# interrupt-driven) and across instruction-cache flushes, against the same reads with presenting off.
hello-present-cd-disc:
	$(MAKE) example EXAMPLE=hello-present-cd
	cargo run --locked --release -p mkisopsx -- --diag --exe "$(BUILD)/$(TARGET)/release/hello-present-cd.exe" \
		--out "$(BUILD)/$(TARGET)/release/hello-present-cd.bin" --volume PSOXIDESDK --cdtest-sectors 960
hello-present-cd-gate: hello-present-cd-disc
	@test -n "$(FRONTEND)" || (echo "Set FRONTEND to the PSoXide-emulator executable"; exit 1)
	sh tools/present_cd_gate.sh "$(FRONTEND)" "$(BUILD)/$(TARGET)/release/hello-present-cd.cue"
hello-cdpause-gate: hello-cdpause-disc
	@test -n "$(FRONTEND)" || (echo "Set FRONTEND to the PSoXide-emulator executable"; exit 1)
	sh tools/cdpause_gate.sh "$(FRONTEND)" "$(BUILD)/$(TARGET)/release/hello-cdpause.cue"
# hello-wide and hello-wide-div run every psx_math::Wide / WideU operation and every
# division of them against a 32-bit reference; their link maps must pass the symbol gate: make hello-wide-gate [FRONTEND=/path/to/frontend]
hello-wide-gate:
	sh tools/wide_gate.sh "$(FRONTEND)"
hello-tri:
	$(MAKE) example EXAMPLE=hello-tri
hello-tri-disc:
	$(MAKE) disc EXAMPLE=hello-tri
run-tri: hello-tri-disc
	@test -n "$(FRONTEND)" || (echo "Set FRONTEND to the PSoXide-emulator executable"; exit 1)
	"$(FRONTEND)" launch --path "$(BUILD)/$(TARGET)/release/hello-tri.cue"
