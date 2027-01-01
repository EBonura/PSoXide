#!/usr/bin/env bash
# The single-track itch packages contain two disc files and documentation; their
# CHD twins (channel psx-chd, made by the chd action) hold one .chd in their place.
set -euo pipefail
dir=${2:-"$1/release"}
[[ -d "$dir" && ! -L "$dir" ]]
cd "$dir"
shopt -s dotglob nullglob
chds=(*.chd)
if [[ ${#chds[@]} -gt 0 ]]; then
  [[ ${#chds[@]} == 1 ]]
  disc=${chds[0]}
  [[ $disc =~ ^[a-zA-Z0-9][a-zA-Z0-9_-]*\.chd$ ]]
  cue=""; bin=""; stem=${disc%.chd}
else
  cues=(*.cue)
  [[ ${#cues[@]} == 1 ]]
  cue=${cues[0]}
  [[ $cue =~ ^[a-zA-Z0-9][a-zA-Z0-9_-]*\.cue$ ]]
  bin=${cue%.cue}.bin
  disc=$bin; stem=${cue%.cue}
fi
for file in *; do
  [[ -f "$file" && ! -L "$file" ]]
  case "$file" in
    "$disc"|README.txt) ;;
    # The documents every release since 2026-12-30 carries (credits, licences, source, sums).
    RELEASE.txt|GAME-LICENSE.txt|SDK-LICENSE.txt|game-source.zip) [[ -s "$file" ]] ;;
    SHA256SUMS.txt) (sha256sum --check --quiet SHA256SUMS.txt) ;;
    "$cue") [[ -n "$cue" ]] ;;
    CREDITS.txt) [[ ${GITHUB_REPOSITORY:-} == EBonura/celeste-collection-psx || $# == 1 ]] ;;
    VERSION.txt)
      [[ ${GITHUB_REPOSITORY:-} == EBonura/nitroxide || ${GITHUB_REPOSITORY:-} == EBonura/quake-psx ]]
      # A repackaged release keeps its game version: 0.6.4 for 0.6.4-bonnie.20261230.2.
      [[ $ITCH_USER_VERSION == "$(cat VERSION.txt)" || $ITCH_USER_VERSION == "$(cat VERSION.txt)"-* ]] ;;
    quake-psx.exe|quake-psx.provenance.json|SLICNSE.TXT|LICENSE|THIRD_PARTY_NOTICES.md)
      [[ ${GITHUB_REPOSITORY:-} == EBonura/quake-psx && -s "$file" ]] ;;
    *) echo "Unexpected release file" >&2; exit 1 ;;
  esac
done
[[ -s "$disc" && -s README.txt ]]
if [[ -n "$cue" ]]; then
  diff -u <(printf 'FILE "%s" BINARY\nTRACK 01 MODE2/2352\nINDEX 01 00:00:00\n' "$bin") \
    <(sed -E 's/^[[:space:]]+//;s/[[:space:]]+$//;/^$/d' "$cue")
  bytes=$(wc -c < "$bin")
  ((bytes >= 17 * 2352 && bytes % 2352 == 0))
  [[ $(dd if="$bin" bs=1 skip=$((16*2352+25)) count=5 2>/dev/null) == CD001 ]]
else
  # A MAME CHD v5; its sectors were compared with the bin when it was made.
  [[ $(head -c 8 "$disc") == MComprHD ]]
  [[ $(od -An -tu1 -j15 -N1 "$disc" | tr -d ' ') == 5 ]]
fi
if [[ $# == 2 ]]; then
  case "$GITHUB_REPOSITORY" in
    EBonura/voxide) expected=voxide ;;
    EBonura/nitroxide) expected=NitroXide; test -s VERSION.txt ;;
    EBonura/psxcel) expected=psxcel ;;
    EBonura/celeste-collection-psx) expected=celeste-collection; test -s CREDITS.txt ;;
    EBonura/quake-psx)
      expected=quake-psx
      for f in quake-psx.exe quake-psx.provenance.json SLICNSE.TXT LICENSE THIRD_PARTY_NOTICES.md VERSION.txt; do test -s "$f"; done ;;
    # Two games from one repository: the released disc names which.
    EBonura/nms-restore) [[ $stem == 360x || $stem == qdup ]]; expected=$stem ;;
    *) exit 1 ;;
  esac
  [[ $stem == "$expected" ]]
fi
sha256sum $cue "$disc"
