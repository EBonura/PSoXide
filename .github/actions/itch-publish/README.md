# Verified itch.io publisher

This composite action is the common publication boundary for Bonnie Studios
repositories. Each caller keeps its own build and packaging steps, then passes
one flat staged directory here.

The action validates the repository-to-channel mapping, version, package path,
contents and symlink policy before it installs Butler. `publish: false` performs
all package checks without needing a credential or contacting itch.io.

Consumers must pin this action by its full commit SHA and provide
`BUTLER_API_KEY` through the caller job environment only when publishing.

## Delivery rules

Only VoXide, NitroXide, PSXcel, Celeste Classic Collection and Quake have
standalone channels here: `psx` for the bin/cue package and `psx-chd` for its
CHD twin, which the `chd` action makes from the same staged package in the
same job. A `psx-chd` package must hold exactly one `.chd` and no bin or cue. Each build validates the final files again after
staging. The single data track, ISO signature, version files and expected
filename must match. Quake retains its shareware checks and license files.
The caller decides when to publish and must serialize uploads per channel.

Source-only ports use the verify action and local builds with user-owned
files. Do not send disc images or extracted assets to a hosted artifact or
to itch.io. Games released through the demo disc use its public inventory
and build procedure. Private builds stay local. A passing source check
does not mean a playable package was produced.

Run `bash .github/actions/itch-publish/tests/test.sh` to exercise the
five package layouts and rejected inputs with a mock uploader.
