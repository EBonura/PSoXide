# PSoXide project checks

Use the same action after checkout on hosted Linux, before running a project's own tests or uploading a release. Pin the action to a reviewed SDK commit. This pin versions the checker independently of the SDK revision built by the game. A project adopting a new SDK does not need to copy this implementation.

* Default `test` reads the component lock, SDK lock or legacy SDK pin, checks revision syntax, and validates the repository identity, named builds, install and performance references and baseline schema. A historical reference made from a dirty checkout emits a warning. Changing SDK revisions never rewrites a baseline.
* `component` accepts projects with no test plan yet. If one is present it is still checked.
* `package` adds a check of single-track MODE2/2352 packages under release. A cue must name its actual image. Check sector alignment, ISO identifier, expected documentation and file list, then record both SHA-256 digests. Use after packaging. Keep project-specific version, provenance, boot and publication gates.
* `path` defaults to the checkout root. For a nested checkout pass its path relative to GITHUB_WORKSPACE.

The action needs no secrets, write permissions, private games or emulator. Use read-only permissions, disable checkout credential persistence and cancel superseded checks for the same branch or PR. Keep uploads serialized and separate. Existing game tests belong in the same job when possible. Keep credentials scoped to the publishing step.

## Run locally

From this directory with a stable Rust toolchain and Bash, run `cargo +stable test --locked`, `bash test-package.sh` and `cargo +stable run --locked -- /path/to/game OWNER/REPO test`. For package mode also run `bash package.sh /path/to/game`.

A successful run verifies the definitions on disk. Run the SDK's existing `psoxide-test run --repo /path/to/game --tier full` on a configured host with the required original inputs for runtime measurements, build and install evidence. Confirm the actual disc on a console before making hardware claims.
