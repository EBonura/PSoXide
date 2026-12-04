#!/bin/sh
# Style ratchet for the lints of Google's Rust style guide. Lints with a backlog are
# `allow` in the workspace manifests (so `-D warnings` stays green) and measured here with
# `-W`; lints that are clean are measured too, so they stay at zero even in crates that
# have not opted into the workspace lints. A count may go down, never up:
#
#   tools/style-ratchet.sh            fail when any count exceeds the baseline
#   tools/style-ratchet.sh --update   rewrite the baseline to today's counts
#   tools/style-ratchet.sh --report   print the counts, never fail
#
# Counted: library and binary targets only (tests may unwrap and panic, as the
# guide allows), host workspaces plus the SDK on the PS1 target, because the
# guest-only code is compiled out of a host build. Needs jq.
set -eu
cd "$(dirname "$0")/.."

BASELINE=tools/style-ratchet.baseline
MODE=${1:-check}

# Lints that are clean today (baseline 0 everywhere they are measured, so they
# bind even in crates that have not opted into the workspace lints) ...
CLEAN="clippy::wrong_self_convention clippy::should_implement_trait
clippy::len_without_is_empty clippy::borrowed_box clippy::ptr_arg
clippy::new_without_default clippy::new_ret_no_self clippy::missing_safety_doc
clippy::undocumented_unsafe_blocks clippy::unnecessary_unwrap clippy::from_over_into
clippy::inherent_to_string clippy::enum_glob_use clippy::rc_buffer clippy::rc_mutex
clippy::get_first"
# ... and the ones with a backlog.
BACKLOG="clippy::must_use_candidate clippy::unwrap_used clippy::exhaustive_enums
clippy::exhaustive_structs clippy::missing_errors_doc clippy::missing_panics_doc
clippy::wildcard_imports clippy::string_add clippy::string_add_assign
clippy::fn_params_excessive_bools clippy::needless_for_each
clippy::disallowed_types clippy::disallowed_methods missing_docs"
LINTS="$CLEAN $BACKLOG"

CONTENT="psxed psxed-audio psxed-gltf psxed-obj psxed-project psxed-tex psoxide-dev psoxide-hwtest psoxide-perf"
CONTENT_EXCLUDE=""
CONTENT_PACKAGES=""
for c in $CONTENT; do
	CONTENT_EXCLUDE="$CONTENT_EXCLUDE --exclude $c"
	CONTENT_PACKAGES="$CONTENT_PACKAGES -p $c"
done

WARN=""
for l in $LINTS; do WARN="$WARN -W $l"; done

# codes CARGO_ARGS...  prints the code of every ratchet lint clippy reports, one per line.
# A clippy that fails (a crate that does not build) reports fewer lints, not none: say so and
# mark the run failed, since this runs in a command substitution and cannot exit the script.
codes() {
	if ! cargo clippy --locked "$@" --message-format=json -- $WARN >"$CONF/clippy.json" 2>"$CONF/clippy.err"; then
		echo "style-ratchet: cargo clippy $* failed, so its counts are not measured:" >&2
		tail -n 20 "$CONF/clippy.err" >&2
		: >"$CONF/failed"
	fi
	jq -r 'select(.reason == "compiler-message") | .message.code.code // empty' "$CONF/clippy.json" || true
}

# count CONTEXT CODES  prints "CONTEXT LINT COUNT" for every ratchet lint
count() {
	ctx=$1
	out=$2
	for l in $LINTS; do
		n=$(printf '%s\n' "$out" | grep -c -x -F "$l" || true)
		echo "$ctx $l $n"
	done
}

# measure CONTEXT CARGO_ARGS...  count for one cargo invocation
measure() {
	ctx=$1
	shift
	count "$ctx" "$(codes "$@")"
}

NOW=$(mktemp)
CONF=$(mktemp -d)
trap 'rm -rf "$NOW" "$CONF"' EXIT
# clippy.toml plus the Rc/Arc and catch_unwind lists, for this run only
cat clippy.toml tools/style-ratchet-clippy.toml >"$CONF/clippy.toml"
export CLIPPY_CONF_DIR="$CONF"
{
	# `content` is what came in from PSoXide-editor (the psxed cookers and project model and
	# the host tools); `engine` is the engine workspace. Each has its own baseline so the
	# older scopes keep their meaning and the newer ones can only go down.
	# tools/psoxide-duel is its own workspace (the games' sparse SDK checkouts leave it out)
	# but was counted in `root` before it moved, so it still is.
	count root "$(codes --workspace $CONTENT_EXCLUDE --lib --bins --all-features)
$(codes --manifest-path tools/psoxide-duel/Cargo.toml --workspace --lib --bins --all-features)"
	measure content $CONTENT_PACKAGES --lib --bins --all-features
	measure engine --manifest-path engine/Cargo.toml --workspace --lib --bins --all-features
	measure sdk --manifest-path sdk/Cargo.toml --workspace --lib --bins --all-features
	measure sdk-guest --manifest-path sdk/Cargo.toml --workspace --lib --target mipsel-sony-psx \
		-Zbuild-std=core,alloc -Zbuild-std-features=compiler-builtins-mem
} >"$NOW"
if [ -e "$CONF/failed" ]; then
	echo "style-ratchet: clippy failed (above); fix the build before the counts mean anything" >&2
	exit 1
fi

case $MODE in
--update)
	cp "$NOW" "$BASELINE"
	echo "style-ratchet: baseline rewritten ($BASELINE)"
	exit 0
	;;
--report)
	cat "$NOW"
	exit 0
	;;
esac

fail=0
while read -r ctx lint n; do
	base=$(awk -v c="$ctx" -v l="$lint" '$1 == c && $2 == l { print $3 }' "$BASELINE")
	base=${base:-0}
	if [ "$n" -gt "$base" ]; then
		echo "style-ratchet: $ctx $lint rose from $base to $n" >&2
		fail=1
	elif [ "$n" -lt "$base" ]; then
		echo "style-ratchet: $ctx $lint fell from $base to $n; run tools/style-ratchet.sh --update"
	fi
done <"$NOW"
exit $fail
