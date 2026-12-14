#!/bin/sh
# Build the MIPS guest (engine/examples/editor-playtest) from a canonical
# staging path so the artifact does not depend on where the repository is
# checked out.
#
# Why this exists: cargo derives per-crate metadata from the absolute
# workspace path. Two worktrees with byte-identical sources AND byte-identical
# cooked `generated/` content produced same-size guest binaries differing in
# 312,194 bytes, because the differing metadata hash reorders codegen
# (docs/quake-psoxide-convergence-handoff.md section 0.20.2). Gameplay was
# unaffected, but VRAM pins in the replay gates became per-checkout, which
# makes them useless as shared regression evidence.
#
# The fix is the one Quake already uses (host/quake-build/main.rs): mirror the
# guest source closure into a fixed path, build there with an isolated Cargo
# home, and copy the artifact back. The stage is a single canonical directory
# rather than a content-addressed one on purpose: the cooked `generated/` tree
# changes on every Play, and content addressing would mean a full LTO rebuild
# each time. One stage plus cargo's own fingerprints keeps the edit loop
# incremental while still building at a fixed path.
#
# Environment:
#   PSOXIDE_GUEST_STAGE=0          build in-tree, exactly as before (escape hatch)
#   PSOXIDE_GUEST_STAGE_ROOT=<dir> override the canonical root
#   PSOXIDE_GUEST_CARGO_HOME=<dir> override the isolated Cargo home
#   PSOXIDE_RUSTC=<path>           psoxide-rustc binary (default: built from the hydrated SDK)
#   PSOXIDE_GUEST_OPT=speed|size   speed (default, unchanged): the guest crate builds at the
#                                  profile's opt-level 2. size: only the editor-playtest crate
#                                  builds at opt-level s (the engine and SDK crates keep their
#                                  level). About 130 KB less .text on a one-enemy level for
#                                  +0.2% route cycles, but a different frame-time distribution,
#                                  so it is the owner's call and never the default.
#   PSOXIDE_GUEST_LAYOUT=<file>|off the I-cache layout profile to order the link from. Default:
#                                  generated/link-order.layout, which the cook copies from the
#                                  project's own link-order.layout when it has one. off: plain
#                                  link order. See "Link order" below.
#   PSOXIDE_GUEST_LAYOUT_REQUIRED=1 fail the build when the layout no longer binds, instead of
#                                  warning and linking in plain order.
#
# Every argument is forwarded verbatim to `cargo build --release`; the
# Makefile passes the target/build-std flags and the feature selection, and
# lets its own recipe shell do the quote removal.
#
# Run as: make build-editor-playtest
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
case "${PSOXIDE_GUEST_OPT:-speed}" in
    speed) ;;
    size) set -- "$@" --config 'profile.release.package.editor-playtest.opt-level="s"' ;;
    *) echo "[guest-build] PSOXIDE_GUEST_OPT must be speed or size, not '$PSOXIDE_GUEST_OPT'" >&2; exit 1 ;;
esac
GUEST_DIR="engine/examples/editor-playtest"
EXE_RELATIVE="build/examples/mipsel-sony-psx/release/editor-playtest.exe"
# The linker script is reached relative to the guest crate directory, so the
# stage has to mirror the repository layout rather than flatten it.
# Crate identity that does not depend on where the guest is built. Cargo hashes the absolute path of a path
# dependency outside the workspace root, rustc seeds every symbol disambiguator from it, and the stage root is a
# parameter (PSOXIDE_GUEST_STAGE_ROOT), so two stage roots gave different guests. psoxide-rustc (SDK
# tools/psoxide-pgo) replaces that one value with a hash of the crate name, features and stage-relative path.
# Read before the build below sets RUSTC_WRAPPER for the command: this sh applies prefix assignments in order.
inner_wrapper="${RUSTC_WRAPPER:-}"
repro_rustc="${PSOXIDE_RUSTC:-}"
if [ -z "$repro_rustc" ] && [ -f "$ROOT/tools/psoxide-pgo/src/bin/psoxide-rustc.rs" ]; then
    (cd "$ROOT" && cargo build -q --release --locked -p psoxide-pgo --bin psoxide-rustc \
        --target-dir "${CARGO_TARGET_DIR:-$ROOT/target}") || {
        echo "[guest-build] could not build psoxide-rustc" >&2
        exit 1
    }
    repro_rustc="${CARGO_TARGET_DIR:-$ROOT/target}/release/psoxide-rustc"
fi
# The staged guest is its own workspace (engine/examples/editor-playtest) and its path dependencies sit above
# it, so Cargo hashes their absolute paths. Without the wrapper the executable differs by stage root and
# checkout (110,061 bytes between two stage roots on SDK 8bbdbcc), so there is no unpinned staged build: a
# missing wrapper stops it instead of producing an executable nobody can reproduce.
if [ ! -x "$repro_rustc" ]; then
    echo "[guest-build] no psoxide-rustc (PSOXIDE_RUSTC='${PSOXIDE_RUSTC:-}', source tools/psoxide-pgo/src/bin/psoxide-rustc.rs under $ROOT)." >&2
    echo "[guest-build] refusing an unpinned build: its layout would depend on the stage root and checkout path." >&2
    exit 1
fi

# Delay-slot filling. LLVM's MipsDelaySlotFiller can move a load into a
# branch delay slot whose consumer is the first instruction at the branch
# target or fall-through. The R3000A has no load interlock, so that consumer
# reads the stale register, silently, on hardware and in any faithful
# emulator (it once broke CollisionHull::trace_into and point_leaf_index).
# The old cure was -disable-mips-df-backward-search, which fills those slots
# with nops instead. The guest no longer passes it: every filler search stays
# ON and the SDK's hazard-patch reroutes each hazardous branch through psx-rt's
# HAZARD_TRAMPOLINES after the link, then rescans (below). The SDK owns the
# flag set (tools/sdk-examples.mk PSX_DELAY_SLOT_FLAGS, hydrated from the
# locked SDK), so it is read from there rather than copied. The SDK writes it
# as TOML list items for cargo --config ("-Ca","-Cb"); RUSTFLAGS wants the
# same flags space-separated, so the quotes and commas are dropped.
DELAY_SLOT_FLAGS="$(sed -n 's/^PSX_DELAY_SLOT_FLAGS := //p' "$ROOT/tools/sdk-examples.mk" | sed -e 's/","/ /g' -e 's/"//g')"
[ -n "$DELAY_SLOT_FLAGS" ] || {
    echo "[guest-build] PSX_DELAY_SLOT_FLAGS not found in tools/sdk-examples.mk; run make bootstrap" >&2
    exit 1
}
RUSTFLAGS_VALUE="-Zunstable-options -Cpanic=immediate-abort $DELAY_SLOT_FLAGS -Clink-arg=-T../../../sdk/psoxide.ld -Clink-arg=--oformat=binary"
# Raw PS-X EXE builds have no symbol table. Ask lld for an optional side map
# without changing the output image, so an exact profiled binary can be
# attributed instead of rebuilt through a layout-changing diagnostic path.
if [ -n "${PSOXIDE_GUEST_LINK_MAP:-}" ]; then
    mkdir -p "$(dirname "$PSOXIDE_GUEST_LINK_MAP")"
    RUSTFLAGS_VALUE="$RUSTFLAGS_VALUE -Clink-arg=-Map=$PSOXIDE_GUEST_LINK_MAP"
fi
# Extra rustc flags for layout experiments (symbol ordering files, linker
# diagnostics, profile-guided builds). Empty in every default build.
if [ -n "${PSOXIDE_GUEST_EXTRA_RUSTFLAGS:-}" ]; then
    RUSTFLAGS_VALUE="$RUSTFLAGS_VALUE $PSOXIDE_GUEST_EXTRA_RUSTFLAGS"
fi
# PSOXIDE_GUEST_LINK_ELF=<path>: link the same code as an ELF that keeps its
# DWARF and copy it to <path>, for psoxide-pgo to symbolize a PC histogram
# (tools/cortex_pgo.sh). The shipping executable is left untouched.
if [ -n "${PSOXIDE_GUEST_LINK_ELF:-}" ]; then
    RUSTFLAGS_VALUE="$(printf '%s' "$RUSTFLAGS_VALUE" | sed 's/ -Clink-arg=--oformat=binary//')"
fi

# Everything the guest link closure reads. Directories are mirrored with
# --delete so a removed source file cannot survive in the stage. A file the guest build reads
# that is missing here fails the staged build; crates/psx-gate/tests/staged_closure.rs checks the
# list against the files the closure sources pull in (#[path], include!, include_str!).
CLOSURE="rust-toolchain.toml
crates/psx-hw
crates/psxed-format
crates/psx-gate/src
sdk/profile.toml
sdk/psoxide.ld
sdk/Cargo.toml
assets/audio/freesfx/psau/footstep.psau
assets/audio/freesfx/psau/explosion_short.psau
assets/audio/freesfx/psau/hit_metal.psau
sdk/crates
engine/Cargo.toml
engine/crates
$GUEST_DIR"

# The directory that holds the SDK's post-link tools and the gate. PSOXIDE_HAZARD_DIR names a
# directory that already has them; otherwise they build here from tools/psoxide-hazard in the
# locked SDK. Sets hazard_dir.
find_hazard_tools() {
    if [ -n "${PSOXIDE_HAZARD_DIR:-}" ]; then
        hazard_dir="$PSOXIDE_HAZARD_DIR"
    else
        hazard_dir="${CARGO_TARGET_DIR:-$ROOT/target}/release"
        (cd "$ROOT" && cargo build -q --release --locked -p psoxide-hazard \
            --target-dir "${CARGO_TARGET_DIR:-$ROOT/target}") || {
            echo "[guest-build] could not build the SDK's post-link checks (tools/psoxide-hazard)" >&2
            exit 1
        }
    fi
}

# The architecture gate (sdk/docs/GATE.md) over this program, with the cargo arguments the
# build will use: refuses before anything compiles, as `psoxide-pgo apply` does.
gate_check() {
    find_hazard_tools
    "$hazard_dir/psx-gate" --sdk "$ROOT" --crate "$ROOT/$GUEST_DIR" -- build --release "$@" || {
        echo "[guest-build] the architecture gate refused editor-playtest; nothing was built" >&2
        exit 1
    }
}

# Write the gate receipt into the finished executable ($1; the rest are the cargo arguments), the
# same receipt `psoxide-pgo apply` writes: shipping, or diag when a diagnostic feature is on.
gate_receipt() {
    exe="$1"
    shift
    find_hazard_tools
    "$hazard_dir/psx-gate" --sdk "$ROOT" --crate "$ROOT/$GUEST_DIR" --receipt "$exe" \
        -- build --release "$@" || {
        echo "[guest-build] could not write the gate receipt into $exe" >&2
        exit 1
    }
}

# Post-link proof shared by both build paths: reroute load-delay hazards and
# prove the scratchpad stacks. $1 = executable, $2 = link map, $3 = directory
# for the reports. An unpatched image runs differently from a patched one
# (the souls gate's second layout diverged at its first sword swing), so the
# in-tree escape hatch has to get the same treatment as the canonical stage.
patch_and_prove() {
    # LLVM's delay-slot filler leaves loads in branch delay slots whose
    # consumer runs inside the R3000 load delay. Rather than disabling the
    # filler (tens of kilobytes of nops), reroute those branches through the
    # guest's HAZARD_TRAMPOLINES array post-link and prove the image clean
    # (the SDK's hazard-patch).
    find_hazard_tools
    "$hazard_dir/hazard-patch" --map "$2" "$1" >"$3/hazard-patch.txt" 2>&1 || {
        cat "$3/hazard-patch.txt" >&2
        echo "[guest-build] load-delay hazards remain in $EXE_RELATIVE; refusing to stage it" >&2
        exit 1
    }
    # Every psx_rt::scratchpad::ScratchpadStack call tree must fit its
    # region. An inlining change can deepen one with no source change, so
    # this is proved on the patched image after every link, never assumed.
    "$hazard_dir/stack-guard" "$1" "$2" >"$3/stack-guard.txt" 2>&1 || {
        cat "$3/stack-guard.txt" >&2
        echo "[guest-build] a scratchpad stack call tree is unproven in $EXE_RELATIVE; refusing to stage it" >&2
        exit 1
    }
    # The level's heap need (written by the cook next to the manifest) against the heap the link
    # left: a level that cannot fit stops here with the numbers, not at runtime as a failed
    # allocation. A hazard directory built before heap-guard existed simply has none to run.
    if [ -x "$hazard_dir/heap-guard" ]; then
        "$hazard_dir/heap-guard" "$2" "$ROOT/$GUEST_DIR/generated" >"$3/heap-guard.txt" 2>&1 || {
            cat "$3/heap-guard.txt" >&2
            echo "[guest-build] the heap of $EXE_RELATIVE cannot hold this level; refusing to stage it" >&2
            exit 1
        }
        cat "$3/heap-guard.txt"
    fi
}

gate_check "$@"

# Link order. The R3000's I-cache is 4 KB and direct mapped, so where the
# linker happens to put a hot function decides which other hot code it evicts;
# every few KB of code moved anywhere above it used to swing Cortex duel frame
# counts by about 1.5%. A project that commits a layout profile
# (link-order.layout next to its project.ron, made by the SDK's
# `psoxide-pgo layout` from per-word counts of representative replays; see
# tools/psoxide-pgo/README.md, "Link order for editor projects") gets its
# functions placed by psoxide-pgo's conflict model on every build: the plain
# link is bound to the profile by portable name and code hash, `place` writes
# an ordering file for it, and the guest relinks with it (its build.rs passes
# PSOXIDE_LINK_ORDER to ld.lld). Code the profile never ran links after the
# placed functions, so growing it no longer moves the hot code.
unset PSOXIDE_LINK_ORDER
LAYOUT="${PSOXIDE_GUEST_LAYOUT:-$ROOT/$GUEST_DIR/generated/link-order.layout}"
if [ "$LAYOUT" = "off" ]; then
    LAYOUT=""
elif [ ! -f "$LAYOUT" ]; then
    if [ -n "${PSOXIDE_GUEST_LAYOUT:-}" ]; then
        echo "[guest-build] PSOXIDE_GUEST_LAYOUT names no file: $LAYOUT" >&2
        exit 1
    fi
    LAYOUT=""
fi
if [ -n "$LAYOUT" ] && [ -n "${PSOXIDE_GUEST_LINK_ELF:-}" ]; then
    LAYOUT=""
fi

if [ "${PSOXIDE_GUEST_STAGE:-1}" = "0" ]; then
    echo "[guest-build] PSOXIDE_GUEST_STAGE=0: building in-tree (artifact is checkout-specific)"
    if [ -n "$LAYOUT" ]; then
        echo "[guest-build] WARNING: the link order needs the canonical stage; linking in plain order" >&2
    fi
    # Relative to the guest crate directory, like the linker script, so a
    # checkout path with spaces cannot split the RUSTFLAGS word list.
    in_tree_map="build/examples/editor-playtest.map"
    if [ -z "${PSOXIDE_GUEST_LINK_MAP:-}" ]; then
        RUSTFLAGS_VALUE="$RUSTFLAGS_VALUE -Clink-arg=-Map=../../../$in_tree_map"
    else
        in_tree_map="$PSOXIDE_GUEST_LINK_MAP"
    fi
    (
        cd "$ROOT/$GUEST_DIR"
        PSX_GATE_PROGRAM=editor-playtest PSX_HAZARD_TRAMPOLINE_WORDS=256 CARGO_TARGET_DIR="$ROOT/build/examples" RUSTFLAGS="$RUSTFLAGS_VALUE" \
            cargo build --release "$@"
    )
    if [ -n "${PSOXIDE_GUEST_LINK_ELF:-}" ]; then
        mkdir -p "$(dirname "$PSOXIDE_GUEST_LINK_ELF")"
        cp "$ROOT/$EXE_RELATIVE" "$PSOXIDE_GUEST_LINK_ELF"
        echo "[guest-build] DWARF ELF -> $PSOXIDE_GUEST_LINK_ELF"
        exit 0
    fi
    cd "$ROOT"
    patch_and_prove "$ROOT/$EXE_RELATIVE" "$in_tree_map" "$ROOT/build/examples"
    gate_receipt "$ROOT/$EXE_RELATIVE" "$@"
    echo "[guest-build] $(shasum -a 256 "$EXE_RELATIVE")"
    exit 0
fi

STAGE_ROOT="${PSOXIDE_GUEST_STAGE_ROOT:-/tmp/psoxide-psx-guest-v1}"
STAGE="$STAGE_ROOT/stage"
LOCK="$STAGE_ROOT/lock"
GUEST_CARGO_HOME="${PSOXIDE_GUEST_CARGO_HOME:-$STAGE_ROOT/cargo-home}"

mkdir -p "$STAGE_ROOT"

# stack-guard (below) needs the link map to prove the guest's
# scratchpad stacks, so a build that did not ask for one still writes one.
GUEST_MAP="${PSOXIDE_GUEST_LINK_MAP:-$STAGE_ROOT/editor-playtest.map}"
if [ -z "${PSOXIDE_GUEST_LINK_MAP:-}" ]; then
    RUSTFLAGS_VALUE="$RUSTFLAGS_VALUE -Clink-arg=-Map=$GUEST_MAP"
fi

# mkdir is the portable atomic lock: macOS has no flock(1). A concurrent
# build from another checkout waits rather than corrupting the shared stage.
waited=0
until mkdir "$LOCK" 2>/dev/null; do
    if [ "$waited" -ge 600 ]; then
        echo "[guest-build] stage lock $LOCK held for 10 minutes; remove it if stale" >&2
        exit 1
    fi
    [ "$waited" -eq 0 ] && echo "[guest-build] waiting for the canonical stage lock"
    sleep 1
    waited=$((waited + 1))
done
trap 'rmdir "$LOCK" 2>/dev/null || true' EXIT HUP INT TERM

for entry in $CLOSURE; do
    source="$ROOT/$entry"
    [ -e "$source" ] || { echo "[guest-build] missing guest source: $source" >&2; exit 1; }
    destination="$STAGE/$entry"
    if [ -d "$source" ]; then
        mkdir -p "$destination"
        # Cargo fingerprints use mtimes. `rsync -a` preserved a checkout's
        # older source time, so changing the canonical stage from a newer
        # worktree to older-dated DIFFERENT content could leave a newer guest
        # artifact falsely fresh. Compare content, retain untouched files, but
        # give every changed destination the current copy time.
        rsync -rlp --checksum --delete --exclude '/target/' "$source/" "$destination/"
    else
        mkdir -p "$(dirname "$destination")"
        rsync -lp --checksum "$source" "$destination"
    fi
done

# The repository root is a workspace whose members are the HOST crates; the
# guest closure needs only two of them, and staging the rest would mean
# staging the emulator and editor as well. Rewrite the member list and keep
# every other line byte-identical, so the inherited [workspace.package],
# [workspace.lints] and [workspace.dependencies] values cannot drift from the
# real manifest the way a hand-copied stub would.
staged_manifest="$(mktemp)"
awk '
    !done && /^members = \[/ {
        print "members = ["
        print "    \"crates/psx-hw\","
        print "    \"crates/psxed-format\","
        skipping = 1
    }
    skipping {
        if ($0 ~ /\]/) { print "]"; skipping = 0; done = 1 }
        next
    }
    { print }
' "$ROOT/Cargo.toml" > "$staged_manifest"
if ! cmp -s "$staged_manifest" "$STAGE/Cargo.toml"; then
    cp "$staged_manifest" "$STAGE/Cargo.toml"
fi
rm -f "$staged_manifest"

mkdir -p "$GUEST_CARGO_HOME"
cd "$STAGE/$GUEST_DIR"
# Cargo caches a binary per set of features, but lld writes one shared
# side map. A -> B -> A can restore A's binary without relinking, leaving
# B's map for the hazard, stack and placement checks. Invalidate just the
# staged guest crate when the link request changes. Keep the marker outside
# the mirrored sources and publish it only after a successful proof.
request="$STAGE/guest-link.request"
previous="$STAGE/guest-link.proven"
printf '%s\0' "$RUSTFLAGS_VALUE" "$@" > "$request"
if [ ! -s "$GUEST_MAP" ] || ! cmp -s "$previous" "$request"; then
    touch src/main.rs
fi
: > "$previous"
# One link of the guest; the ordering file in $link_order when it is set.
link_order=""
link_guest() {
    if [ -n "$link_order" ]; then
        export PSOXIDE_LINK_ORDER="$link_order"
    else
        unset PSOXIDE_LINK_ORDER
    fi
    CARGO_HOME="$GUEST_CARGO_HOME" \
    CARGO_TARGET_DIR="$STAGE/build/examples" \
    PSX_GATE_PROGRAM=editor-playtest \
    PSX_HAZARD_TRAMPOLINE_WORDS=256 \
    RUSTFLAGS="$RUSTFLAGS_VALUE" \
    RUSTC_WRAPPER="$repro_rustc" \
    PSOXIDE_REPRO_ROOT="$STAGE" \
    PSOXIDE_REPRO_INNER="$inner_wrapper" \
        cargo build --release "$@"
}
link_guest "$@"

staged_exe="$STAGE/$EXE_RELATIVE"
[ -f "$staged_exe" ] || { echo "[guest-build] staged build produced no $EXE_RELATIVE" >&2; exit 1; }
if [ -n "${PSOXIDE_GUEST_LINK_ELF:-}" ]; then
    # An ELF for the symbolizer, not an executable: nothing to patch or stage.
    mkdir -p "$(dirname "$PSOXIDE_GUEST_LINK_ELF")"
    cp "$staged_exe" "$PSOXIDE_GUEST_LINK_ELF"
    echo "[guest-build] DWARF ELF -> $PSOXIDE_GUEST_LINK_ELF"
    exit 0
fi
patch_and_prove "$staged_exe" "$GUEST_MAP" "$STAGE"
if [ -n "$LAYOUT" ]; then
    # Bind the profile to the patched plain link (the image its counts were
    # collected on was patched the same way), place, relink, prove the relink
    # followed the order, and patch and prove the ordered image.
    (cd "$ROOT" && cargo build -q --release --locked -p psoxide-pgo --bin psoxide-pgo \
        --target-dir "${CARGO_TARGET_DIR:-$ROOT/target}") || {
        echo "[guest-build] could not build psoxide-pgo for the link order" >&2
        exit 1
    }
    pgo="${CARGO_TARGET_DIR:-$ROOT/target}/release/psoxide-pgo"
    rm -f "$STAGE_ROOT"/link-order-*.order "$STAGE_ROOT"/link-order-*.order.placed
    placing="$STAGE_ROOT/link-order-new.order"
    if "$pgo" place "$LAYOUT" "$GUEST_MAP" "$staged_exe" "$STAGE/sdk/psoxide.ld" "$placing" \
        >"$STAGE/link-order.txt" 2>&1; then
        sed 's/^/[guest-build] link order: /' "$STAGE/link-order.txt"
        # The name carries the order's hash, so a new order is a new value of
        # PSOXIDE_LINK_ORDER and cargo reruns the guest's build script.
        link_order="$STAGE_ROOT/link-order-$(shasum -a 256 "$placing" | cut -c1-16).order"
        mv "$placing" "$link_order"
        mv "$placing.placed" "$link_order.placed"
        link_guest "$@"
        "$pgo" followed "$link_order" "$GUEST_MAP" >"$STAGE/link-order-followed.txt" 2>&1 || {
            cat "$STAGE/link-order-followed.txt" >&2
            exit 1
        }
        sed 's/^/[guest-build] link order: /' "$STAGE/link-order-followed.txt"
        patch_and_prove "$staged_exe" "$GUEST_MAP" "$STAGE"
        echo "[guest-build] linked in the order placed from $LAYOUT"
    else
        cat "$STAGE/link-order.txt" >&2
        if [ "${PSOXIDE_GUEST_LAYOUT_REQUIRED:-0}" = "1" ]; then
            echo "[guest-build] $LAYOUT no longer binds this build; regenerate it" >&2
            exit 1
        fi
        echo "[guest-build] WARNING: $LAYOUT no longer binds this build, so it links in plain" \
            "order and its frame counts move with every code change again; regenerate the" \
            "project's link-order.layout (tools/psoxide-pgo/README.md, Link order for editor" \
            "projects)" >&2
    fi
fi
gate_receipt "$staged_exe" "$@"
mv "$request" "$previous"
mkdir -p "$ROOT/$(dirname "$EXE_RELATIVE")"
cp "$staged_exe" "$ROOT/$EXE_RELATIVE"
echo "[guest-build] canonical stage $STAGE"
echo "[guest-build] $(cd "$ROOT" && shasum -a 256 "$EXE_RELATIVE")"
