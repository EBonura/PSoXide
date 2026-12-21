#!/usr/bin/env bash
# The existing single-track itch packages contain two disc files and documentation.
set -euo pipefail
cd "$1"
[[ -d release && ! -L release ]]
cd release
shopt -s dotglob nullglob
cues=(*.cue)
[[ ${#cues[@]} == 1 ]]
cue=${cues[0]}
[[ $cue =~ ^[a-zA-Z0-9][a-zA-Z0-9_-]*\.cue$ ]]
bin=${cue%.cue}.bin
for file in *; do
  [[ -f "$file" && ! -L "$file" ]]
  case "$file" in
    "$cue"|"$bin"|README.txt|CREDITS.txt) ;;
    *) echo "Unexpected release file" >&2; exit 1 ;;
  esac
done
[[ -s "$bin" && -s README.txt ]]
diff -u <(printf 'FILE "%s" BINARY\nTRACK 01 MODE2/2352\nINDEX 01 00:00:00\n' "$bin") \
  <(sed -E 's/^[[:space:]]+//;s/[[:space:]]+$//;/^$/d' "$cue")
bytes=$(wc -c < "$bin")
((bytes >= 17 * 2352 && bytes % 2352 == 0))
[[ $(dd if="$bin" bs=1 skip=$((16*2352+25)) count=5 2>/dev/null) == CD001 ]]
sha256sum "$cue" "$bin"
