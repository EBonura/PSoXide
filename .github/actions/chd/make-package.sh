#!/usr/bin/env bash
# Copies a staged disc package to CHD_OUT_DIR with its cue and bin replaced by
# one verified CHD. psx-chd writes <stem>.chd.part, reopens it, compares the
# track table and every raw sector with the bin and only then renames it, so a
# CHD that is present is a CHD that matched.
set -euo pipefail
: "${PSX_CHD:?PSX_CHD is required}"
: "${CHD_PACKAGE_DIR:?CHD_PACKAGE_DIR is required}"
: "${CHD_OUT_DIR:?CHD_OUT_DIR is required}"
fail() { printf 'CHD package failed: %s\n' "$*" >&2; exit 1; }

src=$CHD_PACKAGE_DIR
out=$CHD_OUT_DIR
[[ -d "$src" && ! -L "$src" ]] || fail "package directory missing: $src"
if [[ -e "$out" ]]; then
  [[ -d "$out" && -z "$(ls -A "$out")" ]] || fail "output must be empty: $out"
fi
mkdir -p "$out"

shopt -s nullglob dotglob
cues=("$src"/*.cue)
[[ ${#cues[@]} == 1 ]] || fail "expected one cue in $src, found ${#cues[@]}"
cue=${cues[0]}
stem=$(basename "$cue" .cue)
for file in "$src"/*; do
  name=$(basename "$file")
  [[ -f "$file" && ! -L "$file" ]] || fail "not a plain file: $name"
  case "$name" in
    *.cue|*.bin) ;;
    *) cp -p "$file" "$out/$name" ;;
  esac
done
chd="$out/$stem.chd"
"$PSX_CHD" make "$cue" "$chd"
"$PSX_CHD" verify "$cue" "$chd"
RUNNER_TEMP_SUMS=$(mktemp)
# A package that lists its files keeps doing so, now with the .chd in place of the cue and bin.
if [[ -f "$out/SHA256SUMS.txt" ]]; then
  (cd "$out" && for f in *; do [[ $f == SHA256SUMS.txt ]] || printf '%s\n' "$f"; done | LC_ALL=C sort |
    while IFS= read -r f; do sha256sum "$f"; done > "$RUNNER_TEMP_SUMS" && mv "$RUNNER_TEMP_SUMS" SHA256SUMS.txt)
fi
sha256sum "$cue" "$chd"
echo "chd=$chd" >> "${GITHUB_OUTPUT:-/dev/null}"
