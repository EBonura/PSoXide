# psoxide-size

Where the bytes of a PS1 guest image go, and the panic policy every guest build shares.

```
psoxide-size audit MAP [--exe EXE] [--top N] [--json] [--list CLASS] [--budget CLASS=BYTES]...
psoxide-size diff BEFORE.map AFTER.map
psoxide-size panic-flags [--toml]
psoxide-size faults MAP RAM.bin
psoxide-size ram MAP [--items|--json] [--floor BYTES|FILE]
psoxide-size block EXE MAGIC:VERSION:LEN:NAME...
```

`audit` reads the lld link map a guest build writes (and the PS-X EXE when given, for strings,
`core::panic::Location` records and duplicated constants) and prints bytes per class and section kind:

| class | what it is |
| --- | --- |
| `fmt`, `panic`, `str_char` | `core::fmt`, `core::panicking`, `unwrap_failed`, bounds-check panics, `from_utf8` |
| `panic_location`, `file_name` | 16-byte `Location` records and the `src/foo.rs` strings they point at (needs `--exe`) |
| `string`, `anon_const` | other string literals; promoted constants, jump tables, vtables |
| `debug_impl` | `Debug`/`Display` impls the game or SDK derived |
| `alloc_grow` | `Vec`/`RawVec` growth paths |
| `sdk`, `game`, `builtins` | `psx_*` crates, the game's own code and statics, `compiler_builtins` |

It also lists the largest input sections and statics, bytes per crate, alignment padding between input
sections, generic functions that exist in 2 or more instantiations, duplicated read-only constants and
all-zero `.data`. `heap_free` is `__heap_end - __heap_start`, the figure builders report.
`--budget panic_machinery=2048` (or any class name) exits 1 when the class is over, for a CI size line.
The classifier works on a map alone; `--exe` only sharpens strings, locations and duplicates.

Both `audit` and `ram` identify overlays by the **output section**. Names containing
`overlay` and names starting with `.mod_` include loadable code and read-only data,
even when input sections have ordinary names like `.text.tick` and `.rodata.table`.
`audit --json` sums their input bytes in `overlay` and excludes their alignment gaps
from resident `padding`. A reserved module pool counts separately in `ram --json`,
since multiple modules can reuse the same memory.

Both JSON reports put shared `.overlay.host` and `.overlay.loadhost` reservations
in `overlay_host`, including padding. These buffers occupy RAM in addition to
the three ordinary resident sections. The overlays reuse that space.
The linker already accounts for the buffers in reported heap headroom.

## Panic policy

A shipping guest has nowhere to print a panic message, so it is built with `-Cpanic=immediate-abort`:
every panic, bounds check and overflow check is a bare `break` at the faulting instruction, and
`core::fmt`, the panic locations and their file names stay out of the image (12.8 KB on Quake).
psx-rt's exception handler (`install_vblank_counter`) records Cause, EPC and BadVAddr in
`__psx_rt_fault_*`, so a fault is still located: `faults` reads them from a `--dump-ram` image, exits 1
when `__psx_rt_fault_count` is not zero and names the function around EPC. A gate that runs a shipping
image should call it. `PSOXIDE_PANIC_MESSAGES=1` restores the formatted panic. `panic-flags` prints the
rustflags for the chosen policy (`--toml` for a cargo `--config` array body).

`tools/sdk-examples.mk` builds every example this way, and `tools/abort_gate.sh FRONTEND` proves the
path: `hello-fault` panics on purpose and must be recorded as a break in `main`, `hello-present` must run
clean and be smaller than its message build.

## Free RAM and the budget gate

`ram` is the number a game's RAM budget gate reads and the table that says where the rest went.
The first line gives `heap region N B` using the map's own heap boundaries.
An explicit `__heap_end = POOL_BASE` excludes the module pool below the stack.
`audit --json` carries the same `heap_free` and `stack_reserve`. The report continues with stack reserve,
the image split into `.text`, `.data` (with the read-only data) and `.bss`, and per output section
the bytes by crate, by module (the first two path segments of the symbol; the link is fat-LTO, so
the symbol path, not the object file, says where code came from) and the 30 largest symbols.
Overlay sections are listed apart, since they do not occupy the resident
image. `--items` prints every placed input section as `kind size crate name`, largest first, for
diffing two links. `--floor` takes a byte count or a file whose first number on its first
non-comment line is the floor, prints the margin and exits 1 when the link is under it.

Every `psoxide-pgo apply` build (so every SDK example and every game built through it) ends with
one line from `psoxide_size::ram::summary`, read from the map it just linked:

```
psoxide-pgo: size: code 16556 B, data 1672 B, bss 4072 B, stack reserve 32768 B, heap left 1976288 B (94.2% of 2 MB)
```

Overlay buffers and a module pool appear when the link has them, and a link over the budget says
`OVER the RAM budget by N B`. How much of the stack and the pools a run used is the program's
own report (`psx_rt::watch`, feature `mem-watch`).

### Machine-readable RAM report

Run `psoxide-size ram game.map --json` to read a single schema 1 JSON object even
when the linker wrote a map for an oversized image. Addresses are unsigned integers.
Sizes are bytes. An unavailable boundary or measurement is `null`.

* `resident.total` sums the `text`, `data` and `bss` output section sizes, including
  padding and all ranges if a script splits one class into multiple output sections
  with the same name. It excludes overlays, gaps between sections and reserved pools.
  `by_owner` breaks down those same bytes by crate. `resident.unattributed`
  is the remainder, including alignment within each section.
* `largest_symbols` lists up to 30 resident input sections in descending size order.
  Aliases of one input share a single row. An unnamed input uses its section name.
* `headroom` is the signed difference `heap_end - heap_start`. A negative value
  reports a link deficit. `heap_free` is available only for a known nonnegative span.
* `stack_bottom` is `stack_init - stack_reserve`. `pool_reserved` counts the
  bytes from `heap_end` to `stack_bottom`, including any other reservations in
  this gap. The map measures capacity only, with no runtime usage data.

Without a floor JSON output is diagnostic. Add `--floor BYTES|FILE` to enforce
a minimum. Exit status is 0 for a fit, 1 below the floor, or 2 for an unresolved
boundary or invalid input. Diagnostics go to stderr.

`psoxide-size ram` is the measure of free RAM, and the only one: the floor a game commits is
compared with this number, exactly at the floor fits and one byte under does not
(`psoxide_size::ram::fits`). The stock heap stops at `STACK_INIT - STACK_RESERVE`, the lowest address
the stack may reach and the one the link asserts against. A RAM report a game wrote itself has
over-reported by 256 B, because the linker script's `RAM` region ends 256 B above that address, so
a build it called fine could be under the floor. A game's budget gate and its link hook for
`psoxide-pgo ladder` must call `psoxide-size ram MAP --floor BYTES` (or `psoxide-pgo ram MAP
--floor BYTES`, which runs the same function and prints `free N B`), or link against the library
function `psoxide_size::ram::free_ram`, and print nothing computed by itself. `psoxide-pgo
ladder` measures the map a `--link` hook leaves with that function and ignores a different `free
N` the hook printed (it says so).

`block` finds the one statically initialised state block a gate reads from emulator RAM: four
magic bytes, a version word, the block's own length and zero padding. Each `MAGIC:VERSION:LEN:NAME`
prints `0xADDRESS NAME`; it exits 1 when a block is missing, ambiguous or the file is not a PS-X EXE
with its whole declared payload.
