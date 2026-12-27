#!/bin/sh
# Headless gate for psx_mc's transfers beside the program: run hello-card-beside in the emulator
# with a fresh card in port 1. It saves, reads and deletes through CardJob::step_beside while it
# draws, compares the card byte for byte with the blocking path, and prints its verdict.
#
# Run as: sh tools/card_beside_gate.sh <frontend> <hello-card-beside.cue> [steps]
# Build the disc with `make hello-card-beside-disc`; <steps> (default 6 billion CPU instructions)
# is only a hang guard, and a run that reaches it without a verdict fails.
set -eu
FRONTEND="${1:?usage: card_beside_gate.sh <frontend> <hello-card-beside.cue> [steps]}"
CUE="${2:?missing cue}"
STEPS="${3:-6000000000}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

"$FRONTEND" --config-dir "$WORK/config" launch --path "$CUE" --steps "$STEPS" \
    --memcard "$WORK/card.mcd" \
    --stop-on-tty 'CARD BESIDE PASS' --stop-on-tty 'CARD BESIDE FAIL' >"$WORK/out.txt" 2>"$WORK/err.txt" || {
    echo "card-beside-gate: FAIL: the emulator exited with an error" >&2
    cat "$WORK/err.txt" >&2
    exit 1
}
grep '^CARD BESIDE' "$WORK/out.txt" || true
if grep -q '^CARD BESIDE PASS' "$WORK/out.txt"; then
    echo "card-beside-gate: PASS"
else
    cat "$WORK/out.txt" "$WORK/err.txt" >&2
    echo "card-beside-gate: FAIL (or no verdict within the step ceiling)" >&2
    exit 1
fi
