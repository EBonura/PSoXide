#!/usr/bin/env bash
# The existing single-track itch packages contain two disc files and documentation.
set -euo pipefail
dir=${2:-"$1/release"}
[[ -d "$dir" && ! -L "$dir" ]]
cd "$dir"
shopt -s dotglob nullglob
cues=(*.cue)
[[ ${#cues[@]} == 1 ]]
cue=${cues[0]}
[[ $cue =~ ^[a-zA-Z0-9][a-zA-Z0-9_-]*\.cue$ ]]
bin=${cue%.cue}.bin
for file in *; do
  [[ -f "$file" && ! -L "$file" ]]
  case "$file" in
    "$cue"|"$bin"|README.txt) ;;
    CREDITS.txt) [[ ${GITHUB_REPOSITORY:-} == EBonura/celeste-collection-psx || $# == 1 ]] ;;
    VERSION.txt)
      [[ ${GITHUB_REPOSITORY:-} == EBonura/nitroxide || ${GITHUB_REPOSITORY:-} == EBonura/quake-psx ]]
      [[ $(cat VERSION.txt) == "$ITCH_USER_VERSION" ]] ;;
    quake-psx.exe|quake-psx.provenance.json|SLICNSE.TXT|LICENSE|THIRD_PARTY_NOTICES.md)
      [[ ${GITHUB_REPOSITORY:-} == EBonura/quake-psx && -s "$file" ]] ;;
    *) echo "Unexpected release file" >&2; exit 1 ;;
  esac
done
[[ -s "$bin" && -s README.txt ]]
diff -u <(printf 'FILE "%s" BINARY\nTRACK 01 MODE2/2352\nINDEX 01 00:00:00\n' "$bin") \
  <(sed -E 's/^[[:space:]]+//;s/[[:space:]]+$//;/^$/d' "$cue")
bytes=$(wc -c < "$bin")
((bytes >= 17 * 2352 && bytes % 2352 == 0))
[[ $(dd if="$bin" bs=1 skip=$((16*2352+25)) count=5 2>/dev/null) == CD001 ]]
if [[ $# == 2 ]]; then
  case "$GITHUB_REPOSITORY" in
    EBonura/voxide) expected=voxide ;;
    EBonura/nitroxide) expected=NitroXide; test -s VERSION.txt ;;
    EBonura/psxcel) expected=psxcel ;;
    EBonura/celeste-collection-psx) expected=celeste-collection; test -s CREDITS.txt ;;
    EBonura/quake-psx)
      expected=quake-psx
      for f in quake-psx.exe quake-psx.provenance.json SLICNSE.TXT LICENSE THIRD_PARTY_NOTICES.md VERSION.txt; do test -s "$f"; done ;;
    *) exit 1 ;;
  esac
  [[ $bin == "$expected.bin" ]]
fi
sha256sum "$cue" "$bin"
