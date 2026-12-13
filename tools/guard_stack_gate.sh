#!/bin/sh
# Gate: the call tree of a direct GPU write holds no call through a register.
#
# hello-present uses the three-word draw target path. With recording disabled,
# the single-word slow path can disappear completely. Verify the whole frame
# entry and the shared out-of-line guard separately. An indirect call through
# a registered function pointer would make the stack bound unprovable.
#
# Run as: sh tools/guard_stack_gate.sh   Needs the pinned nightly (rust-toolchain.toml) and its rust-src.
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
TARGET=mipsel-sony-psx
cd "$ROOT"
make -s -f tools/sdk-examples.mk example EXAMPLE=hello-present BUILD="$WORK/build" >"$WORK/build.log" 2>&1 || {
    cat "$WORK/build.log" >&2
    echo "guard-stack-gate: FAIL: the hello-present build failed" >&2
    exit 1
}
MAP="$(ls -t "$WORK"/build/$TARGET/psoxide-pgo-maps/*.map | head -n 1)"
cargo build -q --release --locked -p psoxide-hazard --bin stack-guard
GUARD="$(ls "${CARGO_TARGET_DIR:-target}/release/stack-guard")"
check_tree() {
    root=$1
    if ! "$GUARD" "$WORK/build/$TARGET/release/hello-present.exe" "$MAP" \
        --root "$root" --budget 4096 >"$WORK/guard.txt" 2>&1; then
        cat "$WORK/guard.txt" >&2
        echo "guard-stack-gate: FAIL: cannot bound $root" >&2
        exit 1
    fi
    if ! grep -q '__psx_rt_wait_idle' "$WORK/guard.txt"; then
        cat "$WORK/guard.txt" >&2
        echo "guard-stack-gate: FAIL: $root does not reach the guard's wait" >&2
        exit 1
    fi
}
check_tree '<psx_rt::present::Presenter>::begin_frame'
check_tree 'psx_io::gpu::handoff::run_armed_guard'
echo "guard-stack-gate: PASS (frame entry and the direct-access guard are bounded and reach the wait)"
