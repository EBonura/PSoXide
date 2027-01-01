#!/usr/bin/env bash
set -euo pipefail

action_dir="$(cd "$(dirname "$0")/.." && pwd -P)"
validate="${action_dir}/scripts/validate-package.sh"
publish="${action_dir}/scripts/publish.sh"
scratch="$(mktemp -d "${TMPDIR:-/tmp}/itch-publish-test.XXXXXX")"
trap 'rm -rf "${scratch}"' EXIT

workspace="${scratch}/workspace"
package="${workspace}/package"
mkdir -p "${package}"
dd if=/dev/zero of="$package/voxide.bin" bs=2352 count=24 2>/dev/null
printf CD001 | dd of="$package/voxide.bin" bs=1 seek=$((16*2352+25)) conv=notrunc 2>/dev/null
printf 'FILE "voxide.bin" BINARY\n TRACK 01 MODE2/2352\n INDEX 01 00:00:00\n' > "$package/voxide.cue"
echo readme > "$package/README.txt"

run_validate() {
  GITHUB_WORKSPACE="${workspace}" \
  GITHUB_REPOSITORY="${1}" \
  ITCH_SOURCE_DIR="${2}" \
  ITCH_TARGET="${3}" \
  ITCH_USER_VERSION="${4}" \
    "${validate}"
}

expect_failure() {
  if "$@" >/dev/null 2>&1; then
    printf 'expected failure: %s\n' "$*" >&2
    exit 1
  fi
}

run_validate EBonura/voxide "${package}" bonnie-studios/voxide:psx 1.2.3
for repo in hl-psx oot-psx hk-psx wipeout-psx cs-psx; do
  expect_failure run_validate "EBonura/$repo" "$package" "bonnie-studios/$repo:psx" 1.2.3
done
for pair in nitroxide:NitroXide psxcel:psxcel celeste-collection-psx:celeste-collection quake-psx:quake-psx; do
  repo=${pair%:*}; name=${pair#*:}; slug=$repo
  dir="$workspace/$repo"; mkdir -p "$dir"
  cp "$package/voxide.bin" "$dir/$name.bin"
  sed "s/voxide/$name/" "$package/voxide.cue" > "$dir/$name.cue"
  cp "$package/README.txt" "$dir/"
  case "$repo" in
    nitroxide|quake-psx) echo 1.2.3 > "$dir/VERSION.txt" ;;
    celeste-collection-psx) slug=celeste-classic-collection-psx; echo credits > "$dir/CREDITS.txt" ;;
  esac
  if [[ $repo == quake-psx ]]; then
    for file in quake-psx.exe quake-psx.provenance.json SLICNSE.TXT LICENSE THIRD_PARTY_NOTICES.md; do echo fixture > "$dir/$file"; done
  fi
  run_validate "EBonura/$repo" "$dir" "bonnie-studios/$slug:psx" 1.2.3
  # The CHD twin: the same files with the cue and bin replaced by one .chd.
  chd_dir="$workspace/$repo-chd"; mkdir -p "$chd_dir"
  cp "$dir"/* "$chd_dir/"; rm "$chd_dir/$name.bin" "$chd_dir/$name.cue"
  printf 'MComprHD\0\0\0\x7c\0\0\0\x05' > "$chd_dir/$name.chd"
  run_validate "EBonura/$repo" "$chd_dir" "bonnie-studios/$slug:psx-chd" 1.2.3
  expect_failure run_validate "EBonura/$repo" "$chd_dir" "bonnie-studios/$slug:psx" 1.2.3
  expect_failure run_validate "EBonura/$repo" "$dir" "bonnie-studios/$slug:psx-chd" 1.2.3
  cp "$dir/$name.bin" "$chd_dir/"
  expect_failure run_validate "EBonura/$repo" "$chd_dir" "bonnie-studios/$slug:psx-chd" 1.2.3
  rm "$chd_dir/$name.bin"; mv "$chd_dir/$name.chd" "$chd_dir/other.chd"
  expect_failure run_validate "EBonura/$repo" "$chd_dir" "bonnie-studios/$slug:psx-chd" 1.2.3
  touch "$dir/extra"
  expect_failure run_validate "EBonura/$repo" "$dir" "bonnie-studios/$slug:psx" 1.2.3
done
for repo in hl-psx oot-psx hk-psx wipeout-psx cs-psx; do
  expect_failure run_validate "EBonura/$repo" "$workspace/nitroxide-chd" "bonnie-studios/$repo:psx-chd" 1.2.3
done
expect_failure run_validate EBonura/voxide "${package}" bonnie-studios/nitroxide:psx 1.2.3
expect_failure run_validate EBonura/voxide "${package}" bonnie-studios/voxide:psx v1.2.3

empty="${workspace}/empty"
mkdir -p "${empty}"
expect_failure run_validate EBonura/voxide "${empty}" bonnie-studios/voxide:psx 1.2.3

outside="${scratch}/outside"
mkdir -p "${outside}"
printf 'outside\n' > "${outside}/file"
expect_failure run_validate EBonura/voxide "${outside}" bonnie-studios/voxide:psx 1.2.3

ln -s "${package}/voxide.bin" "${package}/linked.bin"
expect_failure run_validate EBonura/voxide "${package}" bonnie-studios/voxide:psx 1.2.3
rm "${package}/linked.bin"

fake_butler="${scratch}/butler"
butler_log="${scratch}/butler.log"
cat > "${fake_butler}" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${BUTLER_TEST_LOG}"
EOF
chmod +x "${fake_butler}"

expect_failure env -u BUTLER_API_KEY \
  BUTLER_BIN="${fake_butler}" ITCH_SOURCE_DIR="${package}" \
  ITCH_TARGET=bonnie-studios/voxide:psx ITCH_USER_VERSION=1.2.3 \
  "${publish}"

BUTLER_API_KEY=test-only BUTLER_BIN="${fake_butler}" \
BUTLER_TEST_LOG="${butler_log}" ITCH_SOURCE_DIR="${package}" \
ITCH_TARGET=bonnie-studios/voxide:psx ITCH_USER_VERSION=1.2.3 \
  "${publish}"

grep -Fxq 'status bonnie-studios/voxide' "${butler_log}"
grep -Fxq "push ${package} bonnie-studios/voxide:psx --userversion 1.2.3" "${butler_log}"
printf 'itch publisher tests: PASS\n'
