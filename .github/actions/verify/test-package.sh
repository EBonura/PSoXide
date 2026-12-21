#!/usr/bin/env bash
set -euo pipefail
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
mkdir "$root/release"
dir="$root/release"
echo 'Synthetic media' >"$dir/README.txt"
printf 'FILE "a.bin" BINARY\n  TRACK 01 MODE2/2352\n    INDEX 01 00:00:00\n' >"$dir/a.cue"
dd if=/dev/zero of="$dir/a.bin" bs=2352 count=24 2>/dev/null
printf CD001 | dd of="$dir/a.bin" bs=1 seek=$((16*2352+25)) conv=notrunc 2>/dev/null
bash package.sh "$root"
reject() { if bash package.sh "$root" >/dev/null 2>&1; then echo "Accepted $1"; exit 1; fi; }
ln -s README.txt "$dir/CREDITS.txt"
reject symlink
unlink "$dir/CREDITS.txt"
touch "$dir/.hidden"
reject extra
unlink "$dir/.hidden"
printf x >>"$dir/a.bin"
reject truncated
