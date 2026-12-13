# Comparing shared Rust code

Run the scan from the SDK checkout. Give it two or more independent directories
or Rust files. Optional labels distinguish worktrees with the same folder name.

```sh
cargo run --locked -p xtask -- duplication SDK=. HL=../hl-psx CS=../cs-psx
cargo run --locked -p xtask -- duplication --json --min-tokens 100 ../voxide ../nitroxide
```

The text report ranks pairs by total matched body tokens, then shows the ten
largest matching bodies per pair with file paths, line numbers and function names.
JSON schema 1 includes all matches in `pairs[].matches[]`. Each match has a token
count and lists of occurrences for the left and right roots. One matching body
counts once per pair, even if a project has multiple copies. A body in three
projects appears in three pairs, so adding pair totals overstates the fleet total.

## What the scan measures

The scanner compares the parsed bodies of free functions, methods and default
trait methods. It drops signatures, including function names. Ordinary comments
and formatting have no effect. A changed local name, literal or expression
can break a match. The default cutoff is 64 tokens per body, excluding group
delimiters. These are source-level candidates for review. Identical tokens may
rely on different types, imports or compile-time settings. Verify any guest size
change against the linked maps with `psoxide-size ram MAP --json`.

The scan reads the current working files, including untracked Rust source.
Directory traversal skips symlinks, hidden directories (including `.git` and
`.psoxide`), build outputs, test and fixture directories, vendor trees, third_party, third-party, cleanup-preserved, and
conventional generated and test file names. A leading `// @generated` marker
also excludes a file. Direct `#[test]` and `#[cfg(test)]` items are excluded.
Other feature combinations are scanned together. Macros are not expanded and
nested functions are part of their enclosing body. A read or syntax error
fails the scan so a partial result cannot look complete.
