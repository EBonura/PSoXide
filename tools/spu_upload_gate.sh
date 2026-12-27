#!/bin/sh
# Headless gate for psx_spu's background upload: run hello-spu-upload in the emulator. It sends
# samples of several lengths with `Spu::upload_adpcm` and with `Spu::begin_upload`, reads sound
# RAM back, compares every word, and prints its verdict.
#
# Run as: sh tools/spu_upload_gate.sh <frontend> <hello-spu-upload.cue> [steps]
# Build the disc with `make hello-spu-upload-disc`; <steps> (default 3 billion CPU instructions)
# is only a hang guard, and a run that reaches it without a verdict fails.
set -eu
FRONTEND="${1:?usage: spu_upload_gate.sh <frontend> <hello-spu-upload.cue> [steps]}"
CUE="${2:?missing cue}"
STEPS="${3:-3000000000}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

"$FRONTEND" --config-dir "$WORK/config" launch --path "$CUE" --steps "$STEPS" \
    --stop-on-tty 'SPU UPLOAD PASS' --stop-on-tty 'SPU UPLOAD FAIL' >"$WORK/out.txt" 2>"$WORK/err.txt" || {
    echo "spu-upload-gate: FAIL: the emulator exited with an error" >&2
    cat "$WORK/err.txt" >&2
    exit 1
}
grep '^SPU UPLOAD' "$WORK/out.txt" || true
if grep -q '^SPU UPLOAD PASS' "$WORK/out.txt"; then
    echo "spu-upload-gate: PASS"
else
    cat "$WORK/out.txt" "$WORK/err.txt" >&2
    echo "spu-upload-gate: FAIL (or no verdict within the step ceiling)" >&2
    exit 1
fi
