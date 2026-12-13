//! Function order for the R3000's I-cache, from exact per-word counts.
//!
//! The PS1's I-cache is 4 KB, direct-mapped, 256 lines of 16 bytes: a line's
//! set is bits 4..12 of its address, so a caller and a callee 4 KB apart
//! evict each other on every call. The link order decides which functions
//! share sets, and ld.lld takes that order from `--symbol-ordering-file`.
//!
//! `order` (pipeline.rs) replays a build with a count for every word and
//! writes a layout profile ([`Layout`]): for each function that ran, its
//! portable name, a hash of its code, the count of every word, and the
//! direct calls it made (`jal` and `j` words that land in another function).
//! A `jalr` calls through a register, so indirect calls are not in the
//! graph. `apply --variant ...+order` binds the profile onto its own link
//! ([`bind`]): a function whose code hash differs gets no heat, because its
//! counts belong to other instructions. [`place`] lays the hot functions out
//! and the pipeline relinks with the order it returns.
//!
//! The cost model (the prototype's `cap2.py`): a caller `x` that calls `y`
//! `n` times keeps the lines of the innermost loop around its call sites
//! live across every call, and the rest of its lines once per entry; each of
//! `y`'s lines is live for at most its own count over `n` of those calls.
//! Where both land in one set they refill each other, `2 n` times the
//! product of their use of that set. Two callees of one caller conflict the
//! same way, `min(n_g, n_h)` times when their call sites share a loop, and
//! at most once per entry of the caller when they do not.
//!
//! Placement: the functions in the most conflict terms go first, each at the
//! word offset within the next 4 KB that costs least against the functions
//! already placed. The gap in front of it is filled with the largest cold
//! functions that fit. Then come the executed functions with no call edges,
//! densest first, and the cold ones, largest first. Naive hot-first order
//! and a `.text.hot` script rule both measured slower than the plain link on
//! VoXide, so they are not offered.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use crate::{portable_name, Result};

/// I-cache sets (lines) and size.
const SETS: usize = 256;
const CACHE: u32 = 4096;

/// Offsets tried for a function: every word within one cache size.
const STEP: u32 = 4;

/// The least share of a layout profile's instructions that must bind onto
/// the build before `apply` places anything. A function whose code changed
/// is placed as cold, anywhere (a gap in the hot code included), so the
/// profile has to describe nearly all of the hot code. Stale and
/// cross-feature orders measured as losses on Quake; its chain-route
/// profile binds 94.4% onto its monster-route feature build.
pub const MIN_BOUND: f64 = 0.98;

/// The most of a layout profile's instructions one function may run outside
/// the laid-out text (a `.psx_cold.*` or data section) before `order` refuses
/// the profile. Such a function is invisible to the placement, so where it
/// lands against the hot loops is luck: Half-Life's brightness curve, in
/// `.psx_cold`, took 1.4% of a gameplay window and shared I-cache lines with
/// the viewmodel's triangle loop once unrelated text moved (3.5% fewer frames).
pub const MAX_UNPLACED: f64 = 0.005;

/// The largest share of a layout profile's instructions one function may
/// have and still not bind. The total above would let a hot function slip
/// through: one `play` loop at 1.5% of the profile is placed as cold code, in
/// a gap among the hot functions, and the build is slower with no message. So
/// every function this hot that fails to bind is an error by itself.
pub const MAX_UNBOUND_HOT: f64 = 0.01;

/// Whether `pc` lies in the scene core's window (`psx_scene_abi::CORE_WINDOW`). The core is
/// prebuilt and links at the same addresses in every program that hosts it, so its code is not
/// the program's to profile or lay out: samples there are counted apart (neither the program's
/// nor unbound), and its sections are left out of every layout.
pub fn in_core_window(pc: u32) -> bool {
    let window = psx_scene_abi::CORE_WINDOW;
    window.start <= pc && pc < window.end
}

/// Input-section name prefixes in front of a function's symbol.
const PREFIXES: [&str; 5] = [
    ".text.hot.",
    ".text.unlikely.",
    ".text.startup.",
    ".text.split.",
    ".text.",
];

/// First line of a layout profile.
const MAGIC: &str = "# psoxide-pgo layout 1";
const FEATURES_TAG: &str = "# features: ";
const VARIANT_TAG: &str = "# variant: ";

/// The search stamp: the header line `search` writes right after the first line of every layout
/// profile it places, so a reader can tell a searched layout from a greedy one.
///
/// ```text
/// # psoxide-pgo layout 1
/// # psoxide-pgo searched: method conflict passes <N>
/// ```
///
/// Layouts stamped before 2026-12-01 carry the older form `rounds <N> seed <N>`: a conflict
/// search wrote its passes as the rounds and seed 0, the removed random search its rounds and a
/// seed above 0. Both forms are read; `search` writes only the first.
///
/// It is a comment, so every reader of the profile (`place`, `layout`, `apply`, `search`)
/// parses a stamped profile exactly as the same profile without it. `order` and `layout` write
/// new counts with no stamp: their output is not a searched placement. The SDK's harness
/// (psoxide-test, `install`) reads the same line, by this exact prefix, in the profile's leading
/// comment lines, to refuse installing a game whose committed layout was never searched.
pub const SEARCHED_TAG: &str = "# psoxide-pgo searched: ";

/// How a stamped layout's placement was searched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SearchMethod {
    /// The conflict search, the only one `search` runs (`method conflict`, or an older stamp's
    /// seed 0).
    Conflict,
    /// The removed random-round search, read from an older stamp (a seed above 0).
    Random {
        /// Its `--seed`.
        seed: u64,
    },
}

/// What a search stamp records: the method and how many refinement passes it ran (an older
/// random-search layout: its rounds).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SearchStamp {
    pub method: SearchMethod,
    /// The conflict search's `--passes` (a random-search layout: its `--rounds`).
    pub passes: usize,
}

impl SearchStamp {
    /// The stamp `search` writes for a conflict search of `passes` refinement passes.
    #[must_use]
    pub fn conflict(passes: usize) -> SearchStamp {
        SearchStamp {
            method: SearchMethod::Conflict,
            passes,
        }
    }

    /// The stamp line, without its newline. A conflict search's is the current form; a random
    /// search's (only ever read from an older layout) keeps the form it was written in.
    #[must_use]
    pub fn line(&self) -> String {
        match self.method {
            SearchMethod::Conflict => {
                format!("{SEARCHED_TAG}method conflict passes {}", self.passes)
            }
            SearchMethod::Random { seed } => {
                format!("{SEARCHED_TAG}rounds {} seed {seed}", self.passes)
            }
        }
    }

    /// The stamp of a layout profile's text: read from its leading comment lines, in either
    /// form; `None` when it has none (a greedy layout, or one written before stamps existed) or
    /// it is malformed.
    #[must_use]
    pub fn read(text: &str) -> Option<SearchStamp> {
        let rest = text
            .lines()
            .take_while(|line| line.starts_with('#'))
            .find_map(|line| line.strip_prefix(SEARCHED_TAG))?;
        let fields: Vec<&str> = rest.split(' ').collect();
        match fields.as_slice() {
            ["method", "conflict", "passes", passes] => {
                Some(SearchStamp::conflict(passes.parse().ok()?))
            }
            ["rounds", rounds, "seed", seed] => {
                let passes = rounds.parse().ok()?;
                let method = match seed.parse().ok()? {
                    0 => SearchMethod::Conflict,
                    seed => SearchMethod::Random { seed },
                };
                Some(SearchStamp { method, passes })
            }
            _ => None,
        }
    }

    /// `text` (a layout profile) with this stamp as its second line, any older stamp dropped.
    #[must_use]
    pub fn apply(&self, text: &str) -> String {
        let mut out = String::new();
        let mut lines = text.lines().filter(|line| !line.starts_with(SEARCHED_TAG));
        if let Some(first) = lines.next() {
            out.push_str(first);
            out.push('\n');
        }
        out.push_str(&self.line());
        out.push('\n');
        for line in lines {
            out.push_str(line);
            out.push('\n');
        }
        out
    }
}

/// One input section of the link's `.text`.
#[derive(Clone, Debug, PartialEq)]
pub struct Section {
    pub start: u32,
    pub size: u32,
    /// The input section's name, such as `.text._RNvCs..._4game4tick`.
    pub name: String,
    /// The symbol an ordering file names it by, when it has a usable one.
    pub symbol: Option<String>,
}

impl Section {
    fn end(&self) -> u32 {
        self.start + self.size
    }
}

fn hex(field: Option<&str>) -> Option<u32> {
    u32::from_str_radix(field?.trim(), 16).ok()
}

/// The input section an ld.lld map line names (`path:(.text.foo)`).
fn input_section(body: &str) -> Option<&str> {
    let inner = body.strip_suffix(')')?;
    let at = inner.rfind(":(")?;
    Some(&inner[at + 2..]).filter(|name| name.starts_with(".text"))
}

/// Whether an input-section line names a `.psx_hot` section (placed by the program in
/// `psoxide.ld`, ahead of the laid-out text).
fn program_placed(body: &str) -> bool {
    body.strip_suffix(')')
        .and_then(|inner| inner.rfind(":(").map(|at| &inner[at + 2..]))
        .is_some_and(|name| name.starts_with(".psx_hot"))
}

/// A plain linker name, as opposed to a demangled path from the map's
/// symbol column (which an ordering file cannot name).
fn plain(symbol: &str) -> bool {
    !symbol.is_empty()
        && symbol
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '$'))
}

/// The symbol an ordering file names a section by: the mangled name in the
/// section's own name (the map prints symbols demangled), or its first
/// symbol when that is a plain name.
fn ordering_symbol(section: &str, symbols: &[String]) -> Option<String> {
    let candidate = PREFIXES
        .iter()
        .find_map(|prefix| section.strip_prefix(prefix))
        .unwrap_or("");
    if candidate.starts_with("_R")
        || candidate.starts_with("_ZN")
        || (!candidate.is_empty() && symbols.iter().any(|symbol| symbol == candidate))
    {
        return Some(candidate.to_string());
    }
    symbols.first().filter(|symbol| plain(symbol)).cloned()
}

/// Union of fixed SDK overlay code ranges, including tenants omitted from
/// a manifest. The same VMAs can hold unrelated bytes in the resident EXE.
#[derive(Debug, Default)]
pub struct OverlayCode(Vec<std::ops::Range<u32>>);

impl OverlayCode {
    /// Whether pc is inside an overlay and where this answer can next change.
    pub fn span(&self, pc: u32) -> (bool, u32) {
        let i = self.0.partition_point(|r| r.end <= pc);
        match self.0.get(i) {
            Some(r) if pc >= r.start => (true, r.end),
            Some(r) => (false, r.start),
            None => (false, u32::MAX),
        }
    }

    /// Keep unmanifested overlay execution visible even without a named
    /// .bss host symbol. Declared ranges have their own per-window check.
    pub fn check(
        &self,
        name: &str,
        counts: &HashMap<u32, u64>,
        declared: Option<&crate::overlays::Overlays>,
    ) -> Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let unknown: u64 = counts
            .iter()
            .filter_map(|(&pc, &n)| {
                (self.span(pc).0 && !declared.is_some_and(|m| m.covers(pc))).then_some(n)
            })
            .sum();
        if unknown > 0 {
            let total: u64 = counts.values().sum();
            let share = unknown as f64 / total as f64;
            let message = format!("{name}: {unknown} instructions ({:.2}%) in undeclared overlay code; provide --overlays with its sections and windows", 100.0 * share);
            if share >= MAX_UNPLACED {
                return Err(message.into());
            }
            eprintln!("psoxide-pgo: {message}");
        }
        Ok(())
    }
}

/// Resident inputs for every placement, including the relink check.
pub fn placement_sections(text: &str) -> Vec<Section> {
    placement_map(text).0
}

/// Read all resident .text* inputs, including games' own output regions
/// such as WipEout's .race. Separate fixed .overlay.* code before resolving
/// shared VMAs and exclude the scene core. The map lists resident tenants first.
/// ELF32 map columns: VMA, LMA, size, alignment, output section in column
/// 33, input section eight columns in and its symbols sixteen in.
pub fn placement_map(text: &str) -> (Vec<Section>, OverlayCode) {
    let mut ranges = Vec::new();
    let mut overlay = false;
    let mut found: Vec<(Section, Vec<String>)> = Vec::new();
    let mut current = false;
    for line in text.lines() {
        if line.len() < 34 || line.as_bytes()[8] != b' ' {
            continue;
        }
        let (Some(start), Some(size), Some(rest)) =
            (hex(line.get(0..8)), hex(line.get(18..26)), line.get(33..))
        else {
            continue;
        };
        let body = rest.trim_start_matches(' ');
        let depth = rest.len() - body.len();
        let body = body.trim_end();
        if depth == 0 {
            overlay = body.starts_with(".overlay.");
            current = false;
        } else if depth == 8 {
            current = false;
            if let Some(name) = input_section(body).filter(|_| size > 0) {
                if overlay {
                    ranges.push((start, start.saturating_add(size)));
                    continue;
                }
                let section = Section {
                    start,
                    size,
                    name: name.to_string(),
                    symbol: None,
                };
                found.push((section, Vec::new()));
                current = true;
            }
        } else if depth >= 16 && current {
            if let Some(last) = found.last_mut() {
                last.1.push(body.to_string());
            }
        }
    }
    let mut sections: Vec<Section> = found
        .into_iter()
        .map(|(mut section, symbols)| {
            section.symbol = ordering_symbol(&section.name, &symbols);
            section
        })
        .collect();
    sections.retain(|section| !in_core_window(section.start));
    // Stable: at one address the map's first (resident) tenant stays first.
    sections.sort_by_key(|section| section.start);
    let mut end = 0u32;
    sections.retain(|section| {
        let keep = section.start >= end;
        if keep {
            end = section.start.wrapping_add(section.size);
        }
        keep
    });
    ranges.sort_unstable();
    let mut code = OverlayCode::default();
    for (start, end) in ranges {
        if let Some(prev) = code.0.last_mut().filter(|r| r.end >= start) {
            prev.end = prev.end.max(end);
        } else {
            code.0.push(start..end);
        }
    }
    (sections, code)
}

/// The sized symbols of an ld.lld `-Map` that lie in an input section nothing places
/// (anything not `.text*` or `.psx_hot*`: `.psx_cold.*`, data), as (start, size, name) in
/// address order. `.psx_hot.<NN>_<name>` is placed by the program itself, at the front of the
/// text in name order, so where it lands is not luck. Symbols in the scene core's window
/// ([`in_core_window`]) are not the program's and are left out.
pub fn read_unplaced(text: &str) -> Vec<(u32, u32, String)> {
    let mut found = Vec::new();
    let mut placed = true;
    for line in text.lines() {
        if line.len() < 34 || line.as_bytes()[8] != b' ' {
            continue;
        }
        let (Some(start), Some(size), Some(rest)) =
            (hex(line.get(0..8)), hex(line.get(18..26)), line.get(33..))
        else {
            continue;
        };
        let body = rest.trim_start_matches(' ');
        let depth = rest.len() - body.len();
        let body = body.trim_end();
        if depth == 0 {
            placed = true;
        } else if depth == 8 {
            placed = body
                .strip_suffix(')')
                .and_then(|inner| inner.rfind(":("))
                .is_none()
                || input_section(body).is_some()
                || program_placed(body);
        } else if depth >= 16
            && !placed
            && size > 0
            && !body.contains(" = ")
            && !in_core_window(start)
        {
            found.push((start, size, body.to_string()));
        }
    }
    found.sort_by_key(|&(start, _, _)| start);
    found
}

/// The instructions `counts` holds in each of `unplaced` (from
/// [`read_unplaced`]), the most first; functions that never ran are left out.
pub fn unplaced_counts(
    unplaced: &[(u32, u32, String)],
    counts: &HashMap<u32, u64>,
) -> Vec<(String, u64)> {
    let mut ran: Vec<(String, u64)> = unplaced
        .iter()
        .map(|(start, size, name)| {
            let count = (0..size / 4)
                .filter_map(|word| counts.get(&(start + 4 * word)))
                .sum();
            (name.clone(), count)
        })
        .filter(|&(_, count)| count > 0)
        .collect();
    ran.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ran
}

/// Name every function that ran 0.05% or more of `instructions` outside the
/// laid-out text (on stderr), and refuse when one ran [`MAX_UNPLACED`] or more.
/// Such a function lands wherever its section does, so whether it shares
/// I-cache lines with a hot loop is luck.
pub fn check_unplaced(map: &str, counts: &HashMap<u32, u64>, instructions: u64) -> Result<()> {
    let share = |part: u64| 100.0 * part as f64 / instructions.max(1) as f64;
    let unplaced = unplaced_counts(&read_unplaced(map), counts);
    for (name, count) in unplaced.iter().filter(|(_, count)| share(*count) >= 0.05) {
        eprintln!(
            "psoxide-pgo: {:.2}% of the instructions ran in {name}, outside the laid-out text \
             (a .psx_cold or data section): the layout cannot place it",
            share(*count)
        );
    }
    match unplaced.first() {
        Some((name, count)) if share(*count) >= 100.0 * MAX_UNPLACED => Err(format!(
            "{name} ran {:.2}% of the profiled instructions outside the laid-out text, over the \
             {:.1}% one function may: move it into .text (drop its .psx_cold link_section) or off \
             the hot path, then collect again",
            share(*count),
            100.0 * MAX_UNPLACED
        )
        .into()),
        _ => Ok(()),
    }
}

/// Each section's portable name, or `None` when it has no symbol or shares
/// its name with another section (a profile could not say which it meant).
pub fn keys(sections: &[Section]) -> Vec<Option<String>> {
    let names: Vec<Option<String>> = sections
        .iter()
        .map(|section| {
            let symbol = section.symbol.as_deref()?;
            Some(portable_name(symbol).into_owned())
        })
        .collect();
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for name in names.iter().flatten() {
        *seen.entry(name).or_default() += 1;
    }
    names
        .iter()
        .map(|name| name.clone().filter(|name| seen[name.as_str()] == 1))
        .collect()
}

/// A flat PSX-EXE: the load address and the bytes after the 2 KB header.
pub struct Image {
    load: u32,
    body: Vec<u8>,
}

impl Image {
    pub fn parse(data: &[u8]) -> Result<Self> {
        if data.len() < 0x800 || !data.starts_with(b"PS-X EXE") {
            return Err("not a PSX-EXE".into());
        }
        let load = u32::from_le_bytes(data[0x18..0x1c].try_into()?);
        Ok(Self {
            load,
            body: data[0x800..].to_vec(),
        })
    }

    pub fn word(&self, pc: u32) -> Option<u32> {
        let at = usize::try_from(pc.checked_sub(self.load)?).ok()?;
        let bytes = self.body.get(at..at.checked_add(4)?)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    }

    /// A section's words, or `None` when it lies outside the image.
    pub(crate) fn words(&self, section: &Section) -> Option<Vec<u32>> {
        (0..section.size / 4)
            .map(|index| self.word(section.start + 4 * index))
            .collect()
    }
}

/// Where a branch or `j` at `pc` goes (`jal` is a call, not a loop edge).
fn branch_target(word: u32, pc: u32) -> Option<u32> {
    let op = word >> 26;
    let rt = (word >> 16) & 31;
    if matches!(op, 4..=7) || (op == 1 && rt <= 1) {
        let offset = ((word & 0xffff) as u16 as i16 as i32) << 2;
        return Some(pc.wrapping_add(4).wrapping_add(offset as u32));
    }
    (op == 2).then(|| jump_target(word, pc))
}

fn jump_target(word: u32, pc: u32) -> u32 {
    (pc & 0xf000_0000) | ((word & 0x03ff_ffff) << 2)
}

/// A hash of a function's code that neither the link order nor the size of
/// the code before its data changes.
///
/// Moving a function, or growing the code ahead of `.rodata` and `.data`,
/// rewrites the fields the linker fills in: `j`/`jal` targets, `lui` halves
/// of addresses, and the low half an instruction adds to an address
/// register. Those are masked (so are constants built the same way, such as
/// MMIO addresses); opcodes, registers, branch offsets and every other
/// immediate stay, so a function that gained, lost or reordered an
/// instruction hashes differently and its counts are not used.
///
/// An address register is one some `lui` in the function writes, or an
/// `addu` of one (an indexed table: `lui t6, %hi(t)`, `addu t5, t5, t6`,
/// `lw t5, %lo(t)(t5)`). The set is taken over the whole function, not along
/// its paths: the compiler keeps a `lui` half live across blocks, so a block
/// that uses it can follow one that overwrote the register on another path.
/// That can mask a real offset off a register that a `lui` also loaded
/// somewhere else; the cost is only that two such versions of a function
/// share counts, which steers placement, never the code. [`code_hash_v1`]
/// tracked the `lui` halves in program order and missed both cases, so any
/// growth of `.text` unbound switch-heavy functions (WipEout's `play::run`).
///
/// `sp` is never an address register (its offsets are frame slots), except
/// that where a `lui` writes it, `addiu sp, sp, imm` and `ori sp, sp, imm`
/// are that address's low half and are masked: an interrupt trampoline that
/// switches to a stack in `.bss` hashes the same wherever the stack lands.
/// [`code_hash_v2`] kept that half.
pub fn code_hash(words: &[u32]) -> u64 {
    hash_masked(words, true)
}

/// [`code_hash`] before it masked the `%lo` that completes a stack address
/// (`lui sp, %hi(stack)`, `addiu sp, sp, %lo(stack)`, as an interrupt
/// trampoline switches stacks). Bind and `place` still accept it, so layouts
/// and profiles recorded with it keep binding until they are searched again;
/// it must not drift.
pub fn code_hash_v2(words: &[u32]) -> u64 {
    hash_masked(words, false)
}

fn hash_masked(words: &[u32], stack_address: bool) -> u64 {
    // A `lui` writes `sp` only to build an address: then `addiu sp, sp, imm`
    // and `ori sp, sp, imm` add its low half. Loads and stores off `sp` stay
    // frame slots either way.
    let sp_loaded = stack_address
        && words
            .iter()
            .any(|&word| word >> 26 == 0x0f && (word >> 16) & 31 == 29);
    let mut address = 0u32;
    for &word in words {
        if word >> 26 == 0x0f {
            address |= 1 << ((word >> 16) & 31);
        }
    }
    loop {
        let before = address;
        for &word in words {
            let (rs, rt, rd) = ((word >> 21) & 31, (word >> 16) & 31, (word >> 11) & 31);
            let addu = word >> 26 == 0 && word & 0x3f == 0x21;
            if addu && address & (1 << rs | 1 << rt) != 0 {
                address |= 1 << rd;
            }
        }
        if address == before {
            break;
        }
    }
    // $zero is never an address, and $sp offsets are frame slots.
    address &= !(1 | 1 << 29);
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for &word in words {
        let op = word >> 26;
        let rs = (word >> 21) & 31;
        let masked = match op {
            2 | 3 => word & 0xfc00_0000,
            0x0f => word & 0xffff_0000,
            _ if is_low_half_op(op) && address & (1 << rs) != 0 => word & 0xffff_0000,
            0x09 | 0x0d if sp_loaded && rs == 29 && (word >> 16) & 31 == 29 => word & 0xffff_0000,
            _ => word,
        };
        bytes.extend_from_slice(&masked.to_le_bytes());
    }
    crate::pipeline::fnv1a(&bytes)
}

/// `addiu`, `ori` and the loads and stores: the instructions whose 16-bit
/// immediate can be a `%lo` the linker fills in.
fn is_low_half_op(op: u32) -> bool {
    matches!(op, 0x09 | 0x0d | 0x20..=0x26 | 0x28..=0x2e | 0x32 | 0x3a)
}

/// The hash layout profiles written before [`code_hash`] took address
/// registers over the whole function. [`bind`] still accepts it, so those
/// profiles bind as well as they did until they are regenerated.
pub fn code_hash_v1(words: &[u32]) -> u64 {
    // Registers holding a `lui` half.
    let mut high: u32 = 0;
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for &word in words {
        let op = word >> 26;
        let rs = (word >> 21) & 31;
        let rt = (word >> 16) & 31;
        let rd = (word >> 11) & 31;
        let low_half = is_low_half_op(op) && high & (1 << rs) != 0;
        let masked = match op {
            2 | 3 => word & 0xfc00_0000,
            0x0f => word & 0xffff_0000,
            _ if low_half => word & 0xffff_0000,
            _ => word,
        };
        bytes.extend_from_slice(&masked.to_le_bytes());
        let written = match op {
            0x0f => {
                high |= 1 << rt;
                continue;
            }
            0 => Some(rd),
            1 if rt & 0x10 != 0 => Some(31), // bltzal, bgezal
            3 => Some(31),
            0x08..=0x0e | 0x20..=0x26 => Some(rt),
            0x10..=0x13 if rs == 0 || rs == 2 => Some(rt), // mfcN, cfcN
            _ => None,
        };
        if let Some(register) = written {
            high &= !(1 << register);
        }
    }
    crate::pipeline::fnv1a(&bytes)
}

/// A direct call edge: how often the caller's `jal`/`j` words to the callee
/// ran, at which of its words, and the callee's portable name.
#[derive(Clone, Debug, PartialEq)]
pub struct Call {
    pub count: u64,
    pub sites: Vec<u32>,
    pub callee: String,
}

/// One executed function in a layout profile.
#[derive(Clone, Debug, PartialEq)]
pub struct Profiled {
    pub key: String,
    pub hash: u64,
    /// Its size in words.
    pub words: u32,
    /// `(word index, count)` for every word that ran.
    pub counts: Vec<(u32, u64)>,
    pub calls: Vec<Call>,
}

impl Profiled {
    fn instructions(&self) -> u64 {
        self.counts.iter().map(|&(_, count)| count).sum()
    }
}

/// A layout profile: what `order` writes and `apply ...+order` reads.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layout {
    /// The cargo features and the variant the counts came from.
    pub features: String,
    pub variant: String,
    pub functions: Vec<Profiled>,
    /// The order `search` found, when it ran; [`recorded_order`] links it
    /// instead of [`place`].
    pub placement: Option<Recorded>,
}

/// A placement `search` recorded in a layout profile: where the ordered
/// sections start and every listed section, in order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Recorded {
    pub start: u32,
    pub entries: Vec<RecordedEntry>,
}

/// One listed section of a [`Recorded`] placement.
#[derive(Clone, Debug, PartialEq)]
pub struct RecordedEntry {
    pub hash: u64,
    pub words: u32,
    /// The address the search placed it at.
    pub address: u32,
    pub key: String,
}

impl RecordedEntry {
    pub(crate) fn matches(&self, section: &Section, image: &Image) -> bool {
        section.size / 4 == self.words
            && image.words(section).is_some_and(|words| {
                code_hash(&words) == self.hash || code_hash_v2(&words) == self.hash
            })
    }
}

const START_TAG: &str = "s";
const ENTRY_TAG: &str = "o";

/// What a replay's counts held beyond the functions.
#[derive(Debug, Default)]
pub struct Collected {
    pub layout: Layout,
    pub instructions: u64,
    /// Instructions outside every named function (the BIOS, psx-rt's
    /// trampolines, a function two sections share a name with).
    pub outside: u64,
    /// Instructions in the scene core's window ([`in_core_window`]): prebuilt
    /// code, counted apart from `outside` and from every function.
    pub core: u64,
    /// `jalr` words executed: calls the graph cannot see.
    pub indirect: u64,
}

/// The section holding `pc`, by binary search over address-ordered sections.
fn find(sections: &[Section], pc: u32) -> Option<usize> {
    let index = sections
        .partition_point(|section| section.start <= pc)
        .checked_sub(1)?;
    (pc < sections[index].end()).then_some(index)
}

/// The function a `jal`/`j` to `target` enters. A hazard trampoline
/// (`nop; j F; nop`, outside `.text`) stands for its own jump's target.
fn callee(sections: &[Section], image: &Image, target: u32) -> Option<usize> {
    if let Some(index) = find(sections, target) {
        return Some(index);
    }
    image.word(target)?;
    (0..4).find_map(|index| {
        let pc = target + 4 * index;
        let word = image.word(pc)?;
        matches!(word >> 26, 2 | 3).then(|| find(sections, jump_target(word, pc)))?
    })
}

/// Build a layout profile from one link's sections and image and the
/// per-word counts of replays of that image.
pub fn collect(sections: &[Section], image: &Image, counts: &HashMap<u32, u64>) -> Collected {
    let keys = keys(sections);
    let mut collected = Collected::default();
    let mut executed: Vec<(u32, u64)> = counts
        .iter()
        .filter(|&(_, &count)| count > 0)
        .map(|(&pc, &count)| (pc, count))
        .collect();
    executed.sort_unstable();
    let mut calls: BTreeMap<(usize, usize), Call> = BTreeMap::new();
    for &(pc, count) in &executed {
        collected.instructions += count;
        if in_core_window(pc) {
            collected.core += count;
            continue;
        }
        let from = find(sections, pc).filter(|&index| keys[index].is_some());
        if from.is_none() {
            collected.outside += count;
        }
        let Some(word) = image.word(pc) else {
            continue;
        };
        let op = word >> 26;
        if op == 0 && word & 0x3f == 9 {
            collected.indirect += count;
            continue;
        }
        if !matches!(op, 2 | 3) {
            continue;
        }
        let to = callee(sections, image, jump_target(word, pc));
        let (Some(from), Some(to)) = (from, to.filter(|&to| keys[to].is_some())) else {
            continue;
        };
        if from == to {
            continue;
        }
        let call = calls.entry((from, to)).or_insert_with(|| Call {
            count: 0,
            sites: Vec::new(),
            callee: keys[to].clone().expect("filtered to named callees"),
        });
        call.count += count;
        call.sites.push((pc - sections[from].start) / 4);
    }
    for (index, section) in sections.iter().enumerate() {
        let Some(key) = &keys[index] else {
            continue;
        };
        let counted: Vec<(u32, u64)> = (0..section.size / 4)
            .filter_map(|word| {
                let count = *counts.get(&(section.start + 4 * word))?;
                (count > 0).then_some((word, count))
            })
            .collect();
        if counted.is_empty() {
            continue;
        }
        let Some(words) = image.words(section) else {
            continue;
        };
        let mut edges: Vec<Call> = calls
            .range((index, 0)..(index + 1, 0))
            .map(|(_, call)| call.clone())
            .collect();
        edges.sort_by(|a, b| a.callee.cmp(&b.callee));
        collected.layout.functions.push(Profiled {
            key: key.clone(),
            hash: code_hash(&words),
            words: section.size / 4,
            counts: counted,
            calls: edges,
        });
    }
    collected.layout.functions.sort_by(|a, b| a.key.cmp(&b.key));
    collected
}

impl Layout {
    /// The text form: one `f` line per function (hash, words, key), `w`
    /// lines of `index:count`, and one `c` line per callee (count, sites,
    /// key). Keys go last on their lines because they may hold spaces.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "{MAGIC}");
        let _ = writeln!(out, "{FEATURES_TAG}{}", self.features);
        let _ = writeln!(out, "{VARIANT_TAG}{}", self.variant);
        out.push_str(
            "# Per-word counts over the gameplay polls (w index:count) and the direct\n\
             # calls from executed jal and j words (c count sites callee). Indirect calls\n\
             # (jalr) are not seen. A function binds by portable name and code hash.\n",
        );
        for function in &self.functions {
            let _ = writeln!(
                out,
                "f {:016x} {} {}",
                function.hash, function.words, function.key
            );
            for chunk in function.counts.chunks(16) {
                let pairs: Vec<String> = chunk
                    .iter()
                    .map(|(word, count)| format!("{word}:{count}"))
                    .collect();
                let _ = writeln!(out, "w {}", pairs.join(" "));
            }
            for call in &function.calls {
                let sites: Vec<String> = call.sites.iter().map(u32::to_string).collect();
                let _ = writeln!(out, "c {} {} {}", call.count, sites.join(","), call.callee);
            }
        }
        if let Some(placement) = &self.placement {
            out.push_str(&placement.to_text());
        }
        out
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut lines = text.lines();
        if lines.next() != Some(MAGIC) {
            return Err(format!("not a layout profile (no `{MAGIC}` line)").into());
        }
        let mut layout = Layout::default();
        for (number, line) in lines.enumerate() {
            let bad = || format!("layout profile line {}: {line:?}", number + 2);
            if let Some(features) = line.strip_prefix(FEATURES_TAG) {
                layout.features = features.to_string();
                continue;
            }
            if let Some(variant) = line.strip_prefix(VARIANT_TAG) {
                layout.variant = variant.to_string();
                continue;
            }
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            let (tag, rest) = line.split_once(' ').ok_or_else(bad)?;
            if tag == START_TAG {
                let start = u32::from_str_radix(rest, 16).map_err(|_| bad())?;
                layout.placement.get_or_insert_with(Recorded::default).start = start;
                continue;
            }
            if tag == ENTRY_TAG {
                let mut fields = rest.splitn(4, ' ');
                let (Some(hash), Some(words), Some(address), Some(key)) =
                    (fields.next(), fields.next(), fields.next(), fields.next())
                else {
                    return Err(bad().into());
                };
                let entry = RecordedEntry {
                    hash: u64::from_str_radix(hash, 16).map_err(|_| bad())?,
                    words: words.parse().map_err(|_| bad())?,
                    address: u32::from_str_radix(address, 16).map_err(|_| bad())?,
                    key: key.to_string(),
                };
                layout
                    .placement
                    .get_or_insert_with(Recorded::default)
                    .entries
                    .push(entry);
                continue;
            }
            if layout.placement.is_some() {
                // The placement comes last: a function after it would take
                // its `w` and `c` lines from the wrong place.
                return Err(bad().into());
            }
            if tag == "f" {
                let mut fields = rest.splitn(3, ' ');
                let (Some(hash), Some(words), Some(key)) =
                    (fields.next(), fields.next(), fields.next())
                else {
                    return Err(bad().into());
                };
                layout.functions.push(Profiled {
                    key: key.to_string(),
                    hash: u64::from_str_radix(hash, 16).map_err(|_| bad())?,
                    words: words.parse().map_err(|_| bad())?,
                    counts: Vec::new(),
                    calls: Vec::new(),
                });
                continue;
            }
            let function = layout.functions.last_mut().ok_or_else(bad)?;
            match tag {
                "w" => {
                    for pair in rest.split(' ') {
                        let (word, count) = pair.split_once(':').ok_or_else(bad)?;
                        let word: u32 = word.parse().map_err(|_| bad())?;
                        if word >= function.words {
                            return Err(bad().into());
                        }
                        function
                            .counts
                            .push((word, count.parse().map_err(|_| bad())?));
                    }
                }
                "c" => {
                    let mut fields = rest.splitn(3, ' ');
                    let (Some(count), Some(sites), Some(callee)) =
                        (fields.next(), fields.next(), fields.next())
                    else {
                        return Err(bad().into());
                    };
                    let sites = sites
                        .split(',')
                        .map(|site| site.parse::<u32>().ok().filter(|&s| s < function.words))
                        .collect::<Option<Vec<u32>>>()
                        .ok_or_else(bad)?;
                    function.calls.push(Call {
                        count: count.parse().map_err(|_| bad())?,
                        sites,
                        callee: callee.to_string(),
                    });
                }
                _ => return Err(bad().into()),
            }
        }
        Ok(layout)
    }
}

/// A function of a layout profile that did not bind, and why.
#[derive(Clone, Debug, PartialEq)]
pub struct Unbound {
    pub key: String,
    pub instructions: u64,
    /// The name is in the build but its code differs; otherwise the build has
    /// no function of that name (or two share it).
    pub changed: bool,
}

/// How much of a layout profile bound onto a build.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Coverage {
    pub functions: usize,
    pub bound: usize,
    /// Found by name, but the code differs.
    pub changed: usize,
    pub missing: usize,
    pub instructions: u64,
    pub bound_instructions: u64,
    /// Every function that did not bind, hottest first.
    pub unbound: Vec<Unbound>,
}

impl Coverage {
    pub fn share(&self) -> f64 {
        if self.instructions == 0 {
            return 0.0;
        }
        self.bound_instructions as f64 / self.instructions as f64
    }

    /// The `limit` hottest functions that did not bind, as `name (share of
    /// the profile, why)`.
    pub fn worst(&self, limit: usize) -> String {
        let total = self.instructions.max(1) as f64;
        self.unbound
            .iter()
            .take(limit)
            .map(|function| {
                format!(
                    "{} ({:.2}%, {})",
                    function.key,
                    100.0 * function.instructions as f64 / total,
                    if function.changed {
                        "code changed"
                    } else {
                        "not in this build"
                    }
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Refuse a profile that binds less than `minimum` of its instructions.
    pub fn check(&self, minimum: f64) -> Result<()> {
        if self.share() < minimum {
            return Err(format!(
                "the layout profile binds {:.1}% of its instructions onto this build, under \
                 the {:.0}% it needs ({self}); unbound, hottest first: {}; regenerate it with \
                 `order` on this code, features and variant",
                100.0 * self.share(),
                100.0 * minimum,
                self.worst(5)
            )
            .into());
        }
        Ok(())
    }

    /// Refuse a profile with a function of more than `maximum` of its
    /// instructions that did not bind, however well the rest does.
    pub fn check_hot(&self, maximum: f64) -> Result<()> {
        let total = self.instructions.max(1) as f64;
        let hot: Vec<&Unbound> = self
            .unbound
            .iter()
            .filter(|function| function.instructions as f64 / total > maximum)
            .collect();
        if hot.is_empty() {
            return Ok(());
        }
        Err(format!(
            "{} hot function(s) of the layout profile did not bind onto this build and would be \
             placed as cold code: {}; regenerate it with `order` on this code, features and \
             variant",
            hot.len(),
            Coverage {
                unbound: hot.into_iter().cloned().collect(),
                instructions: self.instructions,
                ..Coverage::default()
            }
            .worst(8)
        )
        .into())
    }

    /// The gate every user of a layout runs before placing anything: enough
    /// of the profile binds ([`MIN_BOUND`]) and no hot function is left out
    /// ([`MAX_UNBOUND_HOT`]).
    pub fn gate(&self) -> Result<()> {
        self.check(MIN_BOUND)?;
        self.check_hot(MAX_UNBOUND_HOT)
    }
}

impl std::fmt::Display for Coverage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "bound {} of {} functions, {:.1}% of the profile's instructions; {} changed, {} \
             missing",
            self.bound,
            self.functions,
            100.0 * self.share(),
            self.changed,
            self.missing
        )
    }
}

/// A layout profile's counts and calls on one build's sections.
#[derive(Debug, Default)]
pub struct Bound {
    /// Per section: the count of every word, or empty (cold, changed or
    /// not in the profile).
    pub counts: Vec<Vec<u64>>,
    /// `(caller, callee, count, sites)` between bound sections.
    pub calls: Vec<(usize, usize, u64, Vec<u32>)>,
    pub coverage: Coverage,
}

/// Bind `layout` onto a build by portable name, keeping only the functions
/// whose code hashes the same.
pub fn bind(layout: &Layout, sections: &[Section], image: &Image) -> Bound {
    let keys = keys(sections);
    let index: HashMap<&str, usize> = keys
        .iter()
        .enumerate()
        .filter_map(|(at, key)| Some((key.as_deref()?, at)))
        .collect();
    let mut bound = Bound {
        counts: vec![Vec::new(); sections.len()],
        ..Bound::default()
    };
    let mut bound_at: HashMap<&str, usize> = HashMap::new();
    for function in &layout.functions {
        let instructions = function.instructions();
        let coverage = &mut bound.coverage;
        coverage.functions += 1;
        coverage.instructions += instructions;
        let Some(&at) = index.get(function.key.as_str()) else {
            coverage.missing += 1;
            coverage.unbound.push(Unbound {
                key: function.key.clone(),
                instructions,
                changed: false,
            });
            continue;
        };
        let same = sections[at].size / 4 == function.words
            && image.words(&sections[at]).is_some_and(|words| {
                code_hash(&words) == function.hash
                    || code_hash_v2(&words) == function.hash
                    || code_hash_v1(&words) == function.hash
            });
        if !same {
            coverage.changed += 1;
            coverage.unbound.push(Unbound {
                key: function.key.clone(),
                instructions,
                changed: true,
            });
            continue;
        }
        coverage.bound += 1;
        coverage.bound_instructions += instructions;
        let mut counts = vec![0; function.words as usize];
        for &(word, count) in &function.counts {
            counts[word as usize] = count;
        }
        bound.counts[at] = counts;
        bound_at.insert(&function.key, at);
    }
    for function in &layout.functions {
        let Some(&from) = bound_at.get(function.key.as_str()) else {
            continue;
        };
        for call in &function.calls {
            if let Some(&to) = bound_at.get(call.callee.as_str()) {
                if to != from {
                    bound.calls.push((from, to, call.count, call.sites.clone()));
                }
            }
        }
    }
    bound.calls.sort_by_key(|call| (call.0, call.1));
    bound
        .coverage
        .unbound
        .sort_by_key(|function| std::cmp::Reverse(function.instructions));
    bound
}

/// `*` and `?` glob match, as the linker script's patterns use them.
pub(crate) fn glob(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some((p, t));
            p += 1;
        } else if let Some((sp, st)) = star {
            p = sp + 1;
            t = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&b| b == b'*')
}

/// The `.text` input-section patterns a linker script places by name, ahead of
/// its catch-all (`KEEP(*(.text._start))`, `*(.text.*hot_leaf*)`) or after it
/// (`*(.text_entry .text_entry.*)`, once-only entry code kept last): an
/// ordering file cannot move what they match, so neither the search nor the
/// placement lists it. A line may name several patterns; only the catch-all's
/// own `.text` and `.text.*` are not fixed.
pub fn fixed_patterns(script: &str) -> Vec<String> {
    let mut text = String::with_capacity(script.len());
    let mut rest = script;
    while let Some(open) = rest.find("/*") {
        text.push_str(&rest[..open]);
        rest = rest[open..]
            .find("*/")
            .map_or("", |close| &rest[open + close + 2..]);
    }
    text.push_str(rest);
    let mut fixed = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("KEEP(").unwrap_or(line);
        let Some(inner) = line.strip_prefix("*(") else {
            continue;
        };
        let Some(close) = inner.find(')') else {
            continue;
        };
        if !matches!(inner[close + 1..].trim(), "" | ";" | ")" | ");") {
            continue;
        }
        fixed.extend(
            inner[..close]
                .split_whitespace()
                .filter(|pattern| {
                    pattern.starts_with(".text") && !matches!(*pattern, ".text" | ".text.*")
                })
                .map(str::to_string),
        );
    }
    fixed
}

/// A conflict term: `x` (with the loop around its call sites, if any)
/// against `y`, `n` interactions.
struct Term {
    x: usize,
    region: Option<(u32, u32)>,
    y: usize,
    n: f64,
}

struct Model {
    counts: Vec<Vec<f64>>,
    instructions: Vec<f64>,
    entries: Vec<f64>,
    terms: Vec<Term>,
    /// The terms each section is in.
    part: Vec<Vec<usize>>,
}

impl Model {
    /// Uses of each set by function `k`'s lines per interaction, for a start
    /// address `offset` bytes into a line, indexed from its first line.
    fn fold(&self, k: usize, offset: u32, n: f64, region: Option<(u32, u32)>) -> [f64; SETS] {
        let mut folded = [0.0; SETS];
        let counts = &self.counts[k];
        if self.instructions[k] == 0.0 {
            return folded;
        }
        let once = region.map(|_| (self.entries[k] / n).min(1.0));
        // (line, largest count, largest use) for each line with a counted word.
        let mut lines: Vec<(usize, f64, f64)> = Vec::new();
        for (word, &count) in counts.iter().enumerate() {
            if count <= 0.0 {
                continue;
            }
            let at = (offset as usize + 4 * word) >> 4;
            let used = match (region, once) {
                (Some((from, to)), Some(once)) if !(from as usize..to as usize).contains(&word) => {
                    once
                }
                _ => 1.0,
            };
            match lines.last_mut() {
                Some(line) if line.0 == at => {
                    line.1 = line.1.max(count);
                    line.2 = line.2.max(used);
                }
                _ => lines.push((at, count, used)),
            }
        }
        for (at, most, cap) in lines {
            folded[at % SETS] += cap.min(most / n);
        }
        folded
    }

    /// [`Self::fold`] rotated onto the sets of a start address.
    fn uses(&self, k: usize, address: u32, n: f64, region: Option<(u32, u32)>) -> [f64; SETS] {
        let folded = self.fold(k, address % 16, n, region);
        let first = (address >> 4) as usize % SETS;
        let mut sets = [0.0; SETS];
        for (line, value) in folded.iter().enumerate() {
            sets[(first + line) % SETS] = *value;
        }
        sets
    }

    fn term_cost(&self, term: &Term, x: u32, y: u32) -> f64 {
        let a = self.uses(term.x, x, term.n, term.region);
        let b = self.uses(term.y, y, term.n, None);
        2.0 * term.n * a.iter().zip(&b).map(|(a, b)| a * b).sum::<f64>()
    }

    /// Predicted refills between the functions that have an address.
    fn cost(&self, addresses: &[Option<u32>]) -> f64 {
        self.terms
            .iter()
            .filter_map(|term| Some(self.term_cost(term, addresses[term.x]?, addresses[term.y]?)))
            .sum()
    }
}

/// Backward branches and jumps in `words` as `(target, branch + 1)` word
/// ranges: the loops a call site can sit in.
fn loops(words: &[u32], start: u32) -> Vec<(u32, u32)> {
    words
        .iter()
        .enumerate()
        .filter_map(|(index, &word)| {
            let pc = start + 4 * index as u32;
            let target = branch_target(word, pc)?;
            (start <= target && target <= pc).then(|| ((target - start) / 4, index as u32 + 1))
        })
        .collect()
}

/// The innermost loop holding every one of `sites`.
fn region(loops: &[(u32, u32)], sites: &[u32]) -> Option<(u32, u32)> {
    loops
        .iter()
        .filter(|&&(from, to)| sites.iter().all(|&site| from <= site && site < to))
        .min_by_key(|&&(from, to)| to - from)
        .copied()
}

fn model(sections: &[Section], image: &Image, bound: &Bound) -> Model {
    let counts: Vec<Vec<f64>> = bound
        .counts
        .iter()
        .map(|counts| counts.iter().map(|&count| count as f64).collect())
        .collect();
    let instructions: Vec<f64> = counts.iter().map(|counts| counts.iter().sum()).collect();
    let loops: Vec<Vec<(u32, u32)>> = sections
        .iter()
        .zip(&instructions)
        .map(|(section, &instructions)| match image.words(section) {
            Some(words) if instructions > 0.0 => loops(&words, section.start),
            _ => Vec::new(),
        })
        .collect();
    let mut entries = vec![0.0; sections.len()];
    for &(_, to, count, _) in &bound.calls {
        entries[to] += count as f64;
    }
    for (entry, counts) in entries.iter_mut().zip(&counts) {
        if let Some(&first) = counts.first() {
            *entry = entry.max(first);
        }
    }
    let mut terms = Vec::new();
    // Per caller, its callees as (callee, count, sites).
    type Callees<'a> = Vec<(usize, f64, &'a [u32])>;
    let mut out: BTreeMap<usize, Callees<'_>> = BTreeMap::new();
    for (from, to, count, sites) in &bound.calls {
        let count = *count as f64;
        terms.push(Term {
            x: *from,
            region: region(&loops[*from], sites),
            y: *to,
            n: count,
        });
        out.entry(*from).or_default().push((*to, count, sites));
    }
    for (caller, callees) in &out {
        for (i, &(g, count_g, sites_g)) in callees.iter().enumerate() {
            for &(h, count_h, sites_h) in &callees[i + 1..] {
                let both: Vec<u32> = sites_g.iter().chain(sites_h).copied().collect();
                let n = if region(&loops[*caller], &both).is_some() {
                    count_g.min(count_h)
                } else {
                    count_g.min(count_h).min(entries[*caller])
                };
                if n > 0.0 {
                    terms.push(Term {
                        x: g,
                        region: None,
                        y: h,
                        n,
                    });
                }
            }
        }
    }
    let mut part = vec![Vec::new(); sections.len()];
    for (index, term) in terms.iter().enumerate() {
        part[term.x].push(index);
        part[term.y].push(index);
    }
    Model {
        counts,
        instructions,
        entries,
        terms,
        part,
    }
}

/// An ordering for one link.
#[derive(Debug, PartialEq)]
pub struct Placement {
    /// Section indices, in the order to link them.
    pub order: Vec<usize>,
    /// The placed functions and the addresses the model gave them.
    pub placed: Vec<(usize, u32)>,
    /// Cold bytes moved into gaps in front of placed functions.
    pub gap: u32,
    /// Predicted refills between the placed functions, at their current
    /// addresses and at the placed ones.
    pub before: f64,
    pub after: f64,
}

/// Order a link's `.text` from bound counts. `fixed` are the linker
/// script's patterns ahead of its catch-all ([`fixed_patterns`]).
pub fn place(sections: &[Section], image: &Image, bound: &Bound, fixed: &[String]) -> Placement {
    let model = model(sections, image, bound);
    let is_fixed: Vec<bool> = sections
        .iter()
        .map(|section| {
            fixed
                .iter()
                .any(|pattern| glob(pattern.as_bytes(), section.name.as_bytes()))
        })
        .collect();
    let free = |k: usize| sections[k].symbol.is_some() && !is_fixed[k];
    let mut at = ordered_start(sections, fixed);
    let mut weight = vec![0.0; sections.len()];
    for term in &model.terms {
        weight[term.x] += term.n;
        weight[term.y] += term.n;
    }
    let mut hot: Vec<usize> = (0..sections.len())
        .filter(|&k| weight[k] > 0.0 && free(k) && model.instructions[k] > 0.0)
        .collect();
    hot.sort_by(|&a, &b| weight[b].total_cmp(&weight[a]));
    let mut is_hot = vec![false; sections.len()];
    for &k in &hot {
        is_hot[k] = true;
    }
    let density = |k: usize| model.instructions[k] / f64::from(sections[k].size.max(1));
    let mut rest: Vec<usize> = (0..sections.len())
        .filter(|&k| model.instructions[k] > 0.0 && !is_hot[k] && free(k))
        .collect();
    rest.sort_by(|&a, &b| density(b).total_cmp(&density(a)));
    let mut pool: Vec<usize> = (0..sections.len())
        .filter(|&k| model.instructions[k] == 0.0 && free(k))
        .collect();
    pool.sort_by_key(|&k| std::cmp::Reverse(sections[k].size));
    let mut used = vec![false; sections.len()];

    let mut addresses: Vec<Option<u32>> = vec![None; sections.len()];
    let mut order = Vec::new();
    let mut placed = Vec::new();
    let mut gap = 0;
    for &f in &hot {
        let mut want = 0;
        // Per term with a placed partner: its weight, f's uses folded for
        // each start offset within a line, and the partner's uses by set.
        let prepared: Vec<(f64, [[f64; SETS]; 4], [f64; SETS])> = model.part[f]
            .iter()
            .filter_map(|&index| {
                let term = &model.terms[index];
                let (own, partner, partner_region) = if term.x == f {
                    (term.region, term.y, None)
                } else {
                    (None, term.x, term.region)
                };
                let partner_at = addresses[partner]?;
                let folds = [0, 4, 8, 12].map(|offset| model.fold(f, offset, term.n, own));
                let uses = model.uses(partner, partner_at, term.n, partner_region);
                Some((term.n, folds, uses))
            })
            .collect();
        if !prepared.is_empty() {
            let mut best: Option<(f64, u32)> = None;
            for d in (0..CACHE).step_by(STEP as usize) {
                let address = at + d;
                let offset = (address % 16 / 4) as usize;
                let first = (address >> 4) as usize % SETS;
                let mut cost = 0.0;
                for (n, folds, uses) in &prepared {
                    let fold = &folds[offset];
                    let dot: f64 = (0..SETS)
                        .map(|line| fold[line] * uses[(first + line) % SETS])
                        .sum();
                    cost += 2.0 * n * dot;
                }
                cost += 1e-6 * f64::from(d);
                if best.is_none_or(|(least, _)| cost < least) {
                    best = Some((cost, d));
                }
            }
            want = best.map_or(0, |(_, d)| d);
        }
        let mut filled = 0;
        if want > 0 {
            for &k in &pool {
                if used[k] {
                    continue;
                }
                if sections[k].size <= want - filled {
                    used[k] = true;
                    order.push(k);
                    filled += sections[k].size;
                    if want - filled < 4 {
                        break;
                    }
                }
            }
        }
        gap += filled;
        at += filled;
        addresses[f] = Some(at);
        placed.push((f, at));
        order.push(f);
        at += sections[f].size;
    }
    order.extend(rest);
    order.extend(pool.into_iter().filter(|&k| !used[k]));

    let current: Vec<Option<u32>> = sections
        .iter()
        .enumerate()
        .map(|(k, section)| is_hot[k].then_some(section.start))
        .collect();
    Placement {
        order,
        placed,
        gap,
        before: model.cost(&current),
        after: model.cost(&addresses),
    }
}

impl Recorded {
    /// The `s` line and one `o` line per entry (hash, words, address, key).
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "{START_TAG} {:08x}", self.start);
        for entry in &self.entries {
            let _ = writeln!(
                out,
                "{ENTRY_TAG} {:016x} {} {:08x} {}",
                entry.hash, entry.words, entry.address, entry.key
            );
        }
        out
    }
}

/// Where the catch-all's sections start: after the linker script's fixed
/// rules, or at the first section when there are none.
pub fn ordered_start(sections: &[Section], fixed: &[String]) -> u32 {
    let is_fixed = |section: &&Section| {
        fixed
            .iter()
            .any(|pattern| glob(pattern.as_bytes(), section.name.as_bytes()))
    };
    // Fixed sections after the catch-all (`.text_entry.*`, kept last) lie above the
    // ordered code and do not move where it starts.
    let first_free = sections
        .iter()
        .filter(|section| !is_fixed(section))
        .map(|section| section.start)
        .min()
        .unwrap_or(u32::MAX);
    sections
        .iter()
        .filter(is_fixed)
        .filter(|section| section.start < first_free)
        .map(Section::end)
        .max()
        .or_else(|| sections.iter().map(|section| section.start).min())
        .unwrap_or(0)
}

/// The placement `search` recorded, bound onto a link: the listed sections in
/// their order, each with the address the search gave it. Every entry must be
/// in the link with the same code, and the ordered sections must start where
/// they started for the search, or the addresses (which are the point) would
/// not be the ones it scored; the error says to search again.
pub fn recorded_order(
    recorded: &Recorded,
    sections: &[Section],
    image: &Image,
    fixed: &[String],
) -> Result<Placement> {
    let keys = keys(sections);
    let index: HashMap<&str, usize> = keys
        .iter()
        .enumerate()
        .filter_map(|(at, key)| Some((key.as_deref()?, at)))
        .collect();
    let mut differ = Vec::new();
    let mut order = Vec::with_capacity(recorded.entries.len());
    let mut placed = Vec::with_capacity(recorded.entries.len());
    for entry in &recorded.entries {
        let same = index
            .get(entry.key.as_str())
            .copied()
            .filter(|&k| entry.matches(&sections[k], image));
        match same {
            Some(k) => {
                order.push(k);
                placed.push((k, entry.address));
            }
            None => differ.push(entry.key.as_str()),
        }
    }
    if !differ.is_empty() {
        return Err(format!(
            "the layout's recorded placement lists {} section(s) this link does not have with \
             the same code ({}); run `search` again on this code",
            differ.len(),
            differ
                .iter()
                .take(5)
                .copied()
                .collect::<Vec<_>>()
                .join(", ")
        )
        .into());
    }
    let start = ordered_start(sections, fixed);
    if start != recorded.start {
        return Err(format!(
            "the layout's recorded placement starts at {:#010x} and this link's ordered code at \
             {start:#010x}: the code ahead of it changed size; run `search` again",
            recorded.start
        )
        .into());
    }
    Ok(Placement {
        order,
        placed,
        gap: 0,
        before: 0.0,
        after: 0.0,
    })
}

/// The ordering file for a placement: one symbol per line.
pub fn order_file(sections: &[Section], placement: &Placement) -> String {
    let mut out = String::new();
    for &k in &placement.order {
        if let Some(symbol) = &sections[k].symbol {
            out.push_str(symbol);
            out.push('\n');
        }
    }
    out
}

/// How the relinked map followed an ordering file.
#[derive(Debug, PartialEq)]
pub struct Followed {
    pub listed: usize,
    /// Placed functions not at the address the model gave them.
    pub drifted: usize,
}

/// Check that the relink put every listed symbol in the listed order, and
/// count the placed functions that did not land where the model put them.
/// ld.lld skips a name it cannot find without a word under
/// `--no-warn-symbol-ordering`, and a guest whose build.rs never passes the
/// order links as before, so this is the only proof the order was used.
pub fn check_order(
    order: &str,
    placed: &[(String, u32)],
    relinked: &[Section],
) -> Result<Followed> {
    let mut starts: HashMap<&str, u32> = HashMap::new();
    for section in relinked {
        if let Some(symbol) = &section.symbol {
            starts.entry(symbol).or_insert(section.start);
        }
    }
    let mut previous: Option<(&str, u32)> = None;
    let mut listed = 0;
    for symbol in order.lines() {
        let start = *starts
            .get(symbol)
            .ok_or_else(|| format!("{symbol} from the order file is not in the relinked map"))?;
        if let Some((before, at)) = previous.filter(|&(_, at)| at >= start) {
            return Err(format!(
                "the relink did not follow the order file: {symbol} is at {start:#010x}, not \
                 after {before} at {at:#010x}. Does the guest's build.rs pass \
                 PSOXIDE_LINK_ORDER to the link (see README.md)?"
            )
            .into());
        }
        previous = Some((symbol, start));
        listed += 1;
    }
    let drifted = placed
        .iter()
        .filter(|(symbol, at)| starts.get(symbol.as_str()) != Some(at))
        .count();
    Ok(Followed { listed, drifted })
}

#[cfg(test)]
mod tests {
    /// The guard's window in `psoxide.ld` is a fixed placement the search must know about, or it
    /// would reorder `wait_idle` out of it.
    #[test]
    fn the_sdk_script_fixes_the_direct_access_guard_window() {
        let fixed = fixed_patterns(include_str!("../../../sdk/psoxide.ld"));
        assert!(
            fixed.iter().any(|p| p == ".text.__psx_rt_wait_idle"),
            "{fixed:?}"
        );
    }

    use super::*;

    const OBJ: &str = "/g/deps/game-0123.game.o";

    fn map_line(start: u32, size: u32, depth: usize, body: &str) -> String {
        format!(
            "{start:8x} {start:8x} {size:8x} {:5} {}{body}\n",
            4,
            " ".repeat(depth)
        )
    }

    /// A map with `_start` fixed first and `(section, symbol, size)` after.
    fn map(functions: &[(&str, &str, u32)]) -> String {
        let mut text = String::from("     VMA      LMA     Size Align Out     In      Symbol\n");
        let mut at = 0x8001_0000;
        let total: u32 = 0x10 + functions.iter().map(|f| f.2).sum::<u32>();
        text += &map_line(at, total, 0, ".text");
        text += &map_line(at, 0, 8, "__text_start = .");
        text += &map_line(at, 0x10, 8, &format!("{OBJ}:(.text._start)"));
        text += &map_line(at, 0x10, 16, "_start");
        at += 0x10;
        for (section, symbol, size) in functions {
            text += &map_line(at, *size, 8, &format!("{OBJ}:({section})"));
            text += &map_line(at, *size, 16, symbol);
            at += size;
        }
        text += &map_line(at, 0x20, 0, ".data");
        text += &map_line(at, 0x20, 8, &format!("{OBJ}:(.data.HAZARD_TRAMPOLINES)"));
        text
    }

    #[test]
    fn functions_outside_the_laid_out_text_are_named_with_their_counts() {
        let mut text = String::from("     VMA      LMA     Size Align Out     In      Symbol\n");
        text += &map_line(0x8001_0000, 0x10, 0, ".text");
        text += &map_line(0x8001_0000, 0x10, 8, &format!("{OBJ}:(.text.{TICK_A})"));
        text += &map_line(0x8001_0000, 0x10, 16, "game::tick");
        text += &map_line(0x8001_0000, 0x10, 8, &format!("{OBJ}:(.psx_hot.01_sky)"));
        text += &map_line(0x8001_0000, 0x10, 16, "game::sky");
        text += &map_line(0x8001_0010, 0x18, 0, ".psx_cold");
        text += &map_line(
            0x8001_0010,
            0x18,
            8,
            &format!("{OBJ}:(.psx_cold.brightness)"),
        );
        text += &map_line(0x8001_0010, 0x08, 16, "game::cold_once");
        text += &map_line(0x8001_0018, 0x10, 16, "game::curve");
        text += &map_line(0x8001_0028, 0, 16, "__marker");
        let unplaced = read_unplaced(&text);
        assert_eq!(
            unplaced,
            vec![
                (0x8001_0010, 0x08, "game::cold_once".to_string()),
                (0x8001_0018, 0x10, "game::curve".to_string()),
            ]
        );
        let mut counts = HashMap::new();
        counts.insert(0x8001_0000, 50); // game::tick: placed, not listed
        counts.insert(0x8001_0018, 30);
        counts.insert(0x8001_0024, 30);
        counts.insert(0xbfc0_0000, 7); // the BIOS: no symbol
        assert_eq!(
            unplaced_counts(&unplaced, &counts),
            vec![("game::curve".to_string(), 60)]
        );
        // 60 of 10,000 instructions (0.6%) is over the bar; of 20,000 (0.3%) it is not.
        assert!(check_unplaced(&text, &counts, 10_000).is_err());
        assert!(check_unplaced(&text, &counts, 20_000).is_ok());
    }

    #[test]
    fn code_outside_text_is_read_and_overlay_tenants_do_not_overlap() {
        // `.race` before `.text`, as WipEout links its race loop, with a
        // second tenant (`.race_split`) at the same addresses.
        let mut text = String::from("     VMA      LMA     Size Align Out     In      Symbol\n");
        text += &map_line(0x8001_0000, 0x40, 0, ".race");
        text += &map_line(0x8001_0000, 0x40, 8, &format!("{OBJ}:(.text.{TICK_A})"));
        text += &map_line(0x8001_0000, 0x40, 16, "game::tick");
        text += &map_line(0x8001_0000, 0x30, 0, ".race_split");
        text += &map_line(0x8001_0000, 0x30, 8, &format!("{OBJ}:(.text.{TICK_B})"));
        text += &map_line(0x8001_0000, 0x30, 16, "game::tick");
        text += &map_line(0x8001_0040, 0x10, 0, ".text");
        text += &map_line(0x8001_0040, 0x10, 8, &format!("{OBJ}:(.text._start)"));
        text += &map_line(0x8001_0040, 0x10, 16, "_start");
        text += &map_line(0x8001_0050, 0x20, 0, ".data");
        text += &map_line(
            0x8001_0050,
            0x20,
            8,
            &format!("{OBJ}:(.data.HAZARD_TRAMPOLINES)"),
        );
        let sections = placement_sections(&text);
        let names: Vec<(u32, Option<&str>)> = sections
            .iter()
            .map(|s| (s.start, s.symbol.as_deref()))
            .collect();
        assert_eq!(
            names,
            vec![(0x8001_0000, Some(TICK_A)), (0x8001_0040, Some("_start"))]
        );
    }

    // One function in two checkouts: only the crate disambiguator differs.
    const TICK_A: &str = "_RNvCs17CBFHtzUmz_4game4tick";
    const TICK_B: &str = "_RNvCskfeMIapBdWl_4game4tick";

    #[test]
    fn placement_excludes_overlay_fillers_but_keeps_resident_regions() {
        let mut text = map_line(0x801b_0000, 0x30, 0, ".overlay.load");
        text += &map_line(
            0x801b_0000,
            0x30,
            8,
            &format!("{OBJ}:(.text.unlikely.validate)"),
        );
        text += &map_line(0x8001_0000, 0x10, 0, ".race_split");
        text += &map_line(0x8001_0000, 0x10, 8, &format!("{OBJ}:(.text.tick)"));
        assert_eq!(
            placement_map(&text).1.span(0x801b_0000),
            (true, 0x801b_0030)
        );
        let sections = placement_sections(&text);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].name, ".text.tick");
    }

    #[test]
    fn fixed_overlay_coverage_unions_overlapping_tenants_and_preserves_gaps() {
        let mut map = String::new();
        for (i, start) in [0x8001_0010, 0x8001_0000, 0x8001_0040]
            .into_iter()
            .enumerate()
        {
            map += &map_line(start, 0x20, 0, &format!(".overlay.kit.{i}"));
            map += &map_line(start, 0x20, 8, &format!("{OBJ}:(.text.{TICK_A})"));
        }
        let (sections, code) = placement_map(&map);
        assert!(sections.is_empty());
        assert_eq!(code.span(0x8001_0014), (true, 0x8001_0030));
        assert_eq!(code.span(0x8001_0030), (false, 0x8001_0040));
        let counts = HashMap::from([(0x8001_0014, 5), (0x8001_0030, 995)]);
        assert!(code.check("t", &counts, None).is_err());
        let manifest = crate::overlays::Manifest::parse(
            "# psoxide-pgo overlays 1\noverlay kit .overlay.kit.0\nwindow t kit\n",
        )
        .unwrap();
        let declared = crate::overlays::Overlays::resolve(manifest, &map).unwrap();
        code.check("t", &counts, Some(&declared)).unwrap();
        assert!(code
            .check("t", &HashMap::from([(0x8001_0040, 1)]), Some(&declared))
            .is_err());
    }

    #[test]
    fn maps_name_sections_by_their_mangled_symbol() {
        let text = map(&[
            (&format!(".text.{TICK_A}"), "game::tick", 0x20),
            (".text", "memcpy", 0x10),
            (".text.anon", "<game::X as core::Trait>::f", 0x8),
        ]);
        let sections = placement_sections(&text);
        let names: Vec<(u32, Option<&str>)> = sections
            .iter()
            .map(|s| (s.start, s.symbol.as_deref()))
            .collect();
        assert_eq!(
            names,
            vec![
                (0x8001_0000, Some("_start")),
                (0x8001_0010, Some(TICK_A)),
                (0x8001_0030, Some("memcpy")),
                // A demangled path is no name an ordering file can use.
                (0x8001_0040, None),
            ]
        );
    }

    #[test]
    fn keys_translate_across_checkouts_and_drop_shared_names() {
        let a = placement_sections(&map(&[(&format!(".text.{TICK_A}"), "game::tick", 8)]));
        let b = placement_sections(&map(&[(&format!(".text.{TICK_B}"), "game::tick", 8)]));
        assert_eq!(keys(&a), keys(&b));
        assert_eq!(keys(&a)[1].as_deref(), Some("game::tick"));
        // Two sections one name: neither can carry counts.
        let twice = placement_sections(&map(&[
            (&format!(".text.{TICK_A}"), "game::tick", 8),
            (&format!(".text.{TICK_B}"), "game::tick", 8),
        ]));
        assert_eq!(keys(&twice)[1..], [None, None]);
    }

    const LUI_AT: u32 = 0x3c01_0000; // lui at, 0
    const LW_T0_AT: u32 = 0x8c28_0000; // lw t0, 0(at)
    const JAL: u32 = 0x0c00_0000;
    const ADDU: u32 = 0x0109_4021; // addu t0, t0, t1
    const LW_T0_SP: u32 = 0x8fa8_0010; // lw t0, 16(sp)

    #[test]
    fn code_hashes_ignore_what_the_linker_fills_in() {
        let base = [LUI_AT | 0x8002, LW_T0_AT | 0x1234, JAL | 0x4000, ADDU];
        let moved = [LUI_AT | 0x8003, LW_T0_AT | 0x0010, JAL | 0x4321, ADDU];
        assert_eq!(code_hash(&base), code_hash(&moved));
        // A different register, stack offset or instruction is other code.
        assert_ne!(
            code_hash(&base),
            code_hash(&[base[0], base[1], base[2], ADDU ^ 0x800])
        );
        assert_ne!(code_hash(&[LW_T0_SP]), code_hash(&[LW_T0_SP + 4]));
        assert_ne!(code_hash(&base), code_hash(&base[..3]));
        // Offsets off a register no `lui` writes stay real.
        let lw_t0_a0 = 0x8c88_0000; // lw t0, 0(a0)
        assert_ne!(code_hash(&[lw_t0_a0 | 4]), code_hash(&[lw_t0_a0 | 8]));
    }

    #[test]
    fn an_indexed_table_hashes_the_same_wherever_the_table_lands() {
        // lui t6, %hi(t); addu t5, t5, t6; lw t5, %lo(t)(t5), as a switch's
        // jump table or a lookup array compiles. .rodata follows .text, so
        // a few more words of code anywhere move the table.
        let table = |hi: u32, lo: u32| [0x3c0e_0000 | hi, 0x01ae_6821, 0x8dad_0000 | lo];
        let (here, moved) = (table(0x8007, 0x9d9c), table(0x8007, 0x9dac));
        assert_eq!(code_hash(&here), code_hash(&moved));
        // The program-order hash missed this one.
        assert_ne!(code_hash_v1(&here), code_hash_v1(&moved));
    }

    #[test]
    fn a_lui_half_kept_live_across_blocks_is_still_an_address() {
        // The block at word 3 uses `at` as loaded by the lui at word 0, but
        // in program order it follows a block that overwrote `at` (word 2).
        let code = |lo: u32| [LUI_AT | 0x8007, 0x1000_0002, 0x0000_0821, 0x2422_0000 | lo];
        assert_eq!(code_hash(&code(0x8594)), code_hash(&code(0x85a4)));
        assert_ne!(code_hash_v1(&code(0x8594)), code_hash_v1(&code(0x85a4)));
    }

    #[test]
    fn stack_offsets_stay_real_even_where_a_lui_writes_sp() {
        let lui_sp = 0x3c1d_8020; // lui sp, 0x8020
        let lw_t0_sp = |offset: u32| 0x8fa8_0000 | offset;
        assert_ne!(
            code_hash(&[lui_sp, lw_t0_sp(16)]),
            code_hash(&[lui_sp, lw_t0_sp(20)])
        );
    }

    #[test]
    fn a_stack_address_hashes_the_same_wherever_the_stack_lands() {
        // An interrupt trampoline: lui sp, %hi(stack); addiu sp, sp, %lo(stack);
        // sw at, 32(sp). The stack is in .bss, so data ahead of it moves it.
        let tramp =
            |hi: u32, lo: u32, slot: u32| [0x3c1d_0000 | hi, 0x27bd_0000 | lo, 0xafa1_0000 | slot];
        assert_eq!(
            code_hash(&tramp(0x801e, 0x8ca0, 32)),
            code_hash(&tramp(0x801e, 0x8d20, 32))
        );
        // The frame slot stays real.
        assert_ne!(
            code_hash(&tramp(0x801e, 0x8ca0, 32)),
            code_hash(&tramp(0x801e, 0x8ca0, 36))
        );
        // The old hash told them apart, and is unchanged where no lui writes sp.
        assert_ne!(
            code_hash_v2(&tramp(0x801e, 0x8ca0, 32)),
            code_hash_v2(&tramp(0x801e, 0x8d20, 32))
        );
        let frame = [0x27bd_ffe0, 0xafbf_001c]; // addiu sp, sp, -32; sw ra, 28(sp)
        assert_eq!(code_hash(&frame), code_hash_v2(&frame));
        assert_ne!(code_hash(&frame), code_hash(&[0x27bd_ffd8, 0xafbf_001c]));
    }

    #[test]
    fn the_old_hash_is_kept_as_it_was() {
        // bind still accepts it, so committed profiles keep their heat until
        // they are regenerated; it must not drift.
        let base = [LUI_AT | 0x8002, LW_T0_AT | 0x1234, JAL | 0x4000, ADDU];
        let moved = [LUI_AT | 0x8003, LW_T0_AT | 0x0010, JAL | 0x4321, ADDU];
        assert_eq!(code_hash_v1(&base), code_hash_v1(&moved));
        let reloaded = [LUI_AT, 0x2401_0000, LW_T0_AT | 4]; // li at, 0; lw t0, 4(at)
        let other = [LUI_AT, 0x2401_0000, LW_T0_AT | 8];
        assert_ne!(code_hash_v1(&reloaded), code_hash_v1(&other));
    }

    fn image(words: &[(u32, u32)]) -> Image {
        let mut data = vec![0u8; 0x800 + 0x2000];
        data[..8].copy_from_slice(b"PS-X EXE");
        data[0x18..0x1c].copy_from_slice(&0x8001_0000u32.to_le_bytes());
        for &(pc, word) in words {
            let at = 0x800 + (pc - 0x8001_0000) as usize;
            data[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
        Image::parse(&data).unwrap()
    }

    fn jal(target: u32) -> u32 {
        JAL | ((target >> 2) & 0x03ff_ffff)
    }

    /// `main` (0x40 bytes) calls `a` and `b` in a loop; `c` is cold.
    fn game() -> (Vec<Section>, Image, HashMap<u32, u64>) {
        let text = map(&[
            (".text.main", "main", 0x40),
            (".text.a", "a", 0x40),
            (".text.b", "b", 0x40),
            (".text.c", "c", 0x100),
        ]);
        let sections = placement_sections(&text);
        let main = 0x8001_0010;
        let (a, b) = (0x8001_0050, 0x8001_0090);
        // Loop: jal a; nop; jal b; nop; bne ... back to the first jal.
        let image = image(&[
            (main + 8, jal(a)),
            (main + 16, jal(b)),
            (main + 24, 0x1500_fffb), // bne t0, zero, main+8
            (a, ADDU),
            (b, ADDU),
        ]);
        let mut counts = HashMap::new();
        for word in 0..16 {
            counts.insert(
                main + 4 * word,
                if (2..8).contains(&word) { 100 } else { 1 },
            );
        }
        for word in 0..4 {
            counts.insert(a + 4 * word, 100);
            counts.insert(b + 4 * word, 100);
        }
        counts.insert(0xbfc0_0000, 7); // the BIOS
        (sections, image, counts)
    }

    #[test]
    fn layouts_round_trip_through_their_text() {
        let (sections, image, counts) = game();
        let mut collected = collect(&sections, &image, &counts);
        collected.layout.features = "(default)".into();
        collected.layout.variant = "hot=500+profi".into();
        assert_eq!(collected.outside, 7);
        let main = &collected.layout.functions[2];
        assert_eq!(main.key, "main");
        assert_eq!(
            main.calls,
            vec![
                Call {
                    count: 100,
                    sites: vec![2],
                    callee: "a".into()
                },
                Call {
                    count: 100,
                    sites: vec![4],
                    callee: "b".into()
                },
            ]
        );
        let text = collected.layout.to_text();
        assert_eq!(Layout::parse(&text).unwrap(), collected.layout);
    }

    #[test]
    fn coverage_counts_changed_code_as_unbound() {
        let (sections, image, counts) = game();
        let layout = collect(&sections, &image, &counts).layout;
        let bound = bind(&layout, &sections, &image);
        assert_eq!(bound.coverage.bound, 3);
        assert_eq!(bound.coverage.share(), 1.0);
        assert_eq!(bound.calls.len(), 2);
        assert!(bound.coverage.check(MIN_BOUND).is_ok());

        // `main` changed: its 610 of 1410 instructions no longer bind, and
        // neither do its calls.
        let (_, mut changed, _) = game();
        changed.body[0x10 + 12..0x10 + 16].copy_from_slice(&ADDU.to_le_bytes());
        let bound = bind(&layout, &sections, &changed);
        assert_eq!((bound.coverage.bound, bound.coverage.changed), (2, 1));
        assert!(bound.calls.is_empty());
        assert!((bound.coverage.share() - 800.0 / 1410.0).abs() < 1e-9);
        assert!(bound.coverage.check(MIN_BOUND).is_err());
        assert!(bound.coverage.check(0.5).is_ok());
        // The gate names the function that fell out, hottest first.
        let message = bound.coverage.gate().unwrap_err().to_string();
        assert!(message.contains("main (43.26%, code changed)"), "{message}");
    }

    #[test]
    fn one_hot_function_failing_to_bind_fails_the_gate_alone() {
        let hot = |key: &str, instructions| Unbound {
            key: key.into(),
            instructions,
            changed: true,
        };
        // 99.0% bound overall, but `play` is 1.5% of the profile and not bound.
        let coverage = Coverage {
            functions: 3,
            bound: 2,
            changed: 1,
            instructions: 1000,
            bound_instructions: 985,
            unbound: vec![hot("play", 15)],
            ..Coverage::default()
        };
        assert!(coverage.check(MIN_BOUND).is_ok());
        let message = coverage.gate().unwrap_err().to_string();
        assert!(message.contains("play (1.50%, code changed)"), "{message}");
        // A cold straggler (0.5%) is fine.
        let cold = Coverage {
            instructions: 1000,
            bound_instructions: 995,
            unbound: vec![hot("cold", 5)],
            ..Coverage::default()
        };
        assert!(cold.gate().is_ok());
    }

    #[test]
    fn placement_is_deterministic_and_keeps_callees_apart() {
        let (sections, image, counts) = game();
        let layout = collect(&sections, &image, &counts).layout;
        let bound = bind(&layout, &sections, &image);
        let fixed = fixed_patterns("KEEP(*(.text._start));\n*(.text .text.*);\n");
        assert_eq!(fixed, vec![".text._start"]);
        let first = place(&sections, &image, &bound, &fixed);
        assert_eq!(first, place(&sections, &image, &bound, &fixed));
        // Every orderable section once; `_start` stays where the script puts it.
        let mut listed = first.order.clone();
        listed.sort_unstable();
        assert_eq!(listed, vec![1, 2, 3, 4]);
        // Here the plain order already keeps all three in their own sets.
        assert_eq!(first.before, 0.0);
        assert_eq!(first.after, 0.0);
        assert_eq!(first.placed.len(), 3);
        let symbols: Vec<(String, u32)> = first
            .placed
            .iter()
            .map(|&(k, at)| (sections[k].symbol.clone().unwrap(), at))
            .collect();
        let order = order_file(&sections, &first);
        // The link as the model predicts it follows the order.
        let mut relinked = sections.clone();
        for (symbol, at) in &symbols {
            let section = relinked
                .iter_mut()
                .find(|s| s.symbol.as_ref() == Some(symbol))
                .unwrap();
            section.start = *at;
        }
        let cold = relinked.iter_mut().find(|s| s.name == ".text.c").unwrap();
        cold.start = 0x8002_0000;
        let followed = check_order(&order, &symbols, &relinked).unwrap();
        assert_eq!(
            followed,
            Followed {
                listed: 4,
                drifted: 0
            }
        );
        // The link as it was does not, unless the order is the old one.
        let reversed: String = order
            .lines()
            .rev()
            .map(|line| format!("{line}\n"))
            .collect();
        assert!(check_order(&reversed, &symbols, &sections).is_err());
    }

    /// A program on the scene core: psoxide.ld keeps its once-only entry code (`__core_boot`, the
    /// boot mover) last, after the catch-all, in one two-pattern line. That code is cold, so a
    /// placement that did not know it is fixed offered it as a gap filler and the ship relink,
    /// which keeps it last whatever the order file says, broke the order (NitroXide, 11-24).
    #[test]
    fn a_core_programs_entry_code_is_never_placed_and_the_relink_follows_the_order() {
        let fixed = fixed_patterns(include_str!("../../../sdk/psoxide.ld"));
        for pattern in [".text._start", ".text_entry", ".text_entry.*"] {
            assert!(fixed.iter().any(|p| p == pattern), "{pattern}: {fixed:?}");
        }
        assert!(
            !fixed.iter().any(|p| p == ".text" || p == ".text.*"),
            "{fixed:?}"
        );
        assert_eq!(
            fixed_patterns("*(.text .text.*);\n  *(.text_entry .text_entry.*);\n"),
            vec![".text_entry", ".text_entry.*"]
        );

        let (_, image, counts) = game();
        let text = map(&[
            (".text.main", "main", 0x40),
            (".text.a", "a", 0x40),
            (".text.b", "b", 0x40),
            (".text.c", "c", 0x100),
            (".text_entry.__core_boot", "__core_boot", 0x20),
            (".text_entry.__core_boot_rs", "__core_boot_rs", 0x140),
            (".text_entry.__boot_entry_rs", "__boot_entry_rs", 0x80),
        ]);
        let sections = placement_sections(&text);
        let is_entry = |k: usize| sections[k].name.starts_with(".text_entry");
        // The ordered code starts after `_start`, not after the entry code at the end.
        assert_eq!(ordered_start(&sections, &fixed), 0x8001_0010);

        let layout = collect(&sections, &image, &counts).layout;
        let bound = bind(&layout, &sections, &image);
        let placement = place(&sections, &image, &bound, &fixed);
        assert!(
            !placement.order.iter().any(|&k| is_entry(k)),
            "{placement:?}"
        );
        let order = order_file(&sections, &placement);
        assert!(
            !order.contains("__core_boot") && !order.contains("__boot_entry"),
            "{order}"
        );

        // The ship relink as ld.lld makes it: the listed sections from the ordered start in the
        // file's order, then the rest of the catch-all, then the entry code, still last.
        let mut relinked = sections.clone();
        let mut at = ordered_start(&sections, &fixed);
        for &k in &placement.order {
            relinked[k].start = at;
            at += sections[k].size;
        }
        for (k, section) in relinked.iter_mut().enumerate() {
            if is_entry(k) {
                section.start = at;
                at += section.size;
            }
        }
        let symbols: Vec<(String, u32)> = placement
            .placed
            .iter()
            .map(|&(k, at)| (sections[k].symbol.clone().unwrap(), at))
            .collect();
        let followed = check_order(&order, &symbols, &relinked).unwrap();
        assert_eq!(followed.drifted, 0);
        assert_eq!(at, sections.iter().map(Section::end).max().unwrap());
    }

    #[test]
    fn a_callee_a_cache_size_away_moves_off_its_callers_sets() {
        // `a` sits 4 KB after `main`'s loop: the plain order conflicts on
        // every call, the placement does not.
        let text = map(&[
            (".text.main", "main", 0x40),
            (".text.pad", "pad", 0x1000 - 0x40),
            (".text.a", "a", 0x40),
        ]);
        let sections = placement_sections(&text);
        let (main, a) = (0x8001_0010, 0x8001_1010);
        let image = image(&[(main + 8, jal(a)), (main + 16, 0x1500_fffd)]);
        let mut counts = HashMap::new();
        for word in 0..16 {
            counts.insert(main + 4 * word, 100);
            counts.insert(a + 4 * word, 100);
        }
        let bound = bind(
            &collect(&sections, &image, &counts).layout,
            &sections,
            &image,
        );
        let placement = place(&sections, &image, &bound, &[".text._start".to_string()]);
        assert!(placement.before > 0.0);
        assert_eq!(placement.after, 0.0);
    }

    #[test]
    fn fixed_patterns_skip_comments_and_the_catch_all() {
        let script = "/* *(.text.in_a_comment); */\n.text : {\n KEEP(*(.text._start));\n \
                      *(.text.*hot_leaf*)\n *(.text .text.*);\n}\n";
        // `*(.text.*hot_leaf*)` has no `;`, as in psoxide.ld: it still counts.
        assert_eq!(
            fixed_patterns(script),
            vec![".text._start", ".text.*hot_leaf*"]
        );
        assert!(glob(b".text.*hot_leaf*", b".text._RNv4game8hot_leaf3run"));
        assert!(!glob(b".text.*hot_leaf*", b".text._RNv4game4cold"));
    }

    #[test]
    fn a_recorded_placement_round_trips_and_binds_only_to_the_same_code() {
        let (sections, image, counts) = game();
        let mut layout = collect(&sections, &image, &counts).layout;
        let words = |k: usize| image.words(&sections[k]).unwrap();
        // List b, then a; main and c follow in link order.
        let entry = |k: usize, address| RecordedEntry {
            hash: code_hash(&words(k)),
            words: sections[k].size / 4,
            address,
            key: keys(&sections)[k].clone().unwrap(),
        };
        let at = |name: &str| {
            keys(&sections)
                .iter()
                .position(|key| key.as_deref() == Some(name))
                .unwrap()
        };
        let (a, b) = (at("a"), at("b"));
        let start = ordered_start(&sections, &[]);
        layout.placement = Some(Recorded {
            start,
            entries: vec![entry(b, start), entry(a, start + 0x40)],
        });
        let text = layout.to_text();
        assert!(text.ends_with(&format!(
            "s {start:08x}\no {:016x} 16 {:08x} b\no {:016x} 16 {:08x} a\n",
            code_hash(&words(b)),
            start,
            code_hash(&words(a)),
            start + 0x40
        )));
        let parsed = Layout::parse(&text).unwrap();
        assert_eq!(parsed, layout);
        let recorded = parsed.placement.unwrap();
        let placement = recorded_order(&recorded, &sections, &image, &[]).unwrap();
        assert_eq!(placement.order, vec![b, a]);
        assert_eq!(order_file(&sections, &placement), "b\na\n");

        // A layout without the block writes and reads exactly as before.
        let mut plain = layout.clone();
        plain.placement = None;
        assert!(!plain.to_text().contains("\ns "));
        assert_eq!(Layout::parse(&plain.to_text()).unwrap(), plain);

        // Changed code, or code ahead of the ordered sections that moved, is refused.
        let (_, mut changed, _) = game();
        changed.body[0x50 + 0x10..0x50 + 0x14].copy_from_slice(&ADDU.to_le_bytes());
        changed.body[0x90 + 0x10..0x90 + 0x14].copy_from_slice(&ADDU.to_le_bytes());
        assert!(recorded_order(&recorded, &sections, &changed, &[]).is_err());
        let moved = Recorded {
            start: start + 4,
            ..recorded.clone()
        };
        assert!(recorded_order(&moved, &sections, &image, &[]).is_err());
        // A function line after the placement is refused, not misattributed.
        assert!(Layout::parse(&format!("{text}f 0000000000000000 1 late\n")).is_err());
    }

    #[test]
    fn a_search_stamp_reads_back_and_places_exactly_as_the_unstamped_layout() {
        let (sections, image, counts) = game();
        let mut layout = collect(&sections, &image, &counts).layout;
        let stamp = SearchStamp::conflict(4);

        // Greedy: no recorded placement, `place` lays it out from the counts.
        let plain = layout.to_text();
        let stamped = stamp.apply(&plain);
        assert_eq!(SearchStamp::read(&plain), None);
        assert_eq!(SearchStamp::read(&stamped), Some(stamp));
        let mut lines = stamped.lines();
        assert_eq!(lines.next(), Some(MAGIC), "the magic line stays first");
        assert_eq!(
            lines.next(),
            Some("# psoxide-pgo searched: method conflict passes 4")
        );
        assert_eq!(
            stamped.replacen(&format!("{}\n", stamp.line()), "", 1),
            plain,
            "the stamp is the only added line"
        );
        let (a, b) = (
            Layout::parse(&plain).unwrap(),
            Layout::parse(&stamped).unwrap(),
        );
        assert_eq!(a, b);
        let fixed = [".text._start".to_string()];
        let greedy = |l: &Layout| place(&sections, &image, &bind(l, &sections, &image), &fixed);
        assert_eq!(greedy(&a), greedy(&b));
        assert_eq!(
            order_file(&sections, &greedy(&a)),
            order_file(&sections, &greedy(&b))
        );

        // Recorded: a placement `search` wrote binds to the same order with or without it.
        let start = ordered_start(&sections, &[]);
        let at = |name: &str| {
            keys(&sections)
                .iter()
                .position(|key| key.as_deref() == Some(name))
                .unwrap()
        };
        let entry = |k: usize, address| RecordedEntry {
            hash: code_hash(&image.words(&sections[k]).unwrap()),
            words: sections[k].size / 4,
            address,
            key: keys(&sections)[k].clone().unwrap(),
        };
        layout.placement = Some(Recorded {
            start,
            entries: vec![entry(at("b"), start), entry(at("a"), start + 0x40)],
        });
        let plain = layout.to_text();
        let stamped = stamp.apply(&plain);
        let (a, b) = (
            Layout::parse(&plain).unwrap(),
            Layout::parse(&stamped).unwrap(),
        );
        assert_eq!(a, b);
        let recorded = |l: &Layout| {
            recorded_order(l.placement.as_ref().unwrap(), &sections, &image, &[]).unwrap()
        };
        assert_eq!(recorded(&a), recorded(&b));

        // A second search replaces the stamp; a stamp below the header, or malformed, is none.
        let again = SearchStamp::conflict(6).apply(&stamped);
        assert_eq!(again.matches(SEARCHED_TAG).count(), 1);
        assert_eq!(SearchStamp::read(&again).unwrap().passes, 6);
        assert_eq!(
            SearchStamp::read(&format!("{MAGIC}\nf 0 1 a\n{}\n", stamp.line())),
            None
        );
        for bad in [
            "rounds 6",
            "rounds x seed 1",
            "seed 1 rounds 6",
            "rounds 6 seed 1 more",
            "method conflict",
            "method conflict passes x",
            "method random passes 4",
            "passes 4 method conflict",
            "method conflict passes 4 more",
        ] {
            assert_eq!(
                SearchStamp::read(&format!("{MAGIC}\n{SEARCHED_TAG}{bad}\n")),
                None,
                "{bad}"
            );
        }
    }

    #[test]
    fn an_older_rounds_and_seed_stamp_still_reads() {
        let read = |rest: &str| SearchStamp::read(&format!("{MAGIC}\n{SEARCHED_TAG}{rest}\n"));
        // A conflict search wrote its passes as the rounds and seed 0.
        assert_eq!(read("rounds 4 seed 0"), Some(SearchStamp::conflict(4)));
        // The removed random search wrote a seed above 0; its line is kept as written.
        let random = read("rounds 600 seed 1").unwrap();
        assert_eq!(random.method, SearchMethod::Random { seed: 1 });
        assert_eq!(random.passes, 600);
        assert_eq!(random.line(), format!("{SEARCHED_TAG}rounds 600 seed 1"));
        // Read either way, a conflict stamp is written in the current form.
        assert_eq!(
            read("rounds 4 seed 0").unwrap().line(),
            format!("{SEARCHED_TAG}method conflict passes 4")
        );
    }

    use psx_scene_abi::CORE_WINDOW;

    /// The `game()` fixture's layout profile and ordering file, as the tool
    /// wrote them before the scene core's window was told apart.
    const GAME_LAYOUT: &str = "# psoxide-pgo layout 1\n# features: \n# variant: \n\
# Per-word counts over the gameplay polls (w index:count) and the direct\n\
# calls from executed jal and j words (c count sites callee). Indirect calls\n\
# (jalr) are not seen. A function binds by portable name and code hash.\n\
f 560c97a273600c22 16 a\nw 0:100 1:100 2:100 3:100\n\
f 560c97a273600c22 16 b\nw 0:100 1:100 2:100 3:100\n\
f 07e58d069c82a228 16 main\n\
w 0:1 1:1 2:100 3:100 4:100 5:100 6:100 7:100 8:1 9:1 10:1 11:1 12:1 13:1 14:1 15:1\n\
c 100 2 a\nc 100 4 b\n";
    const GAME_ORDER: &str = "main\na\nb\nc\n";

    #[test]
    fn the_core_window_is_the_abi_constant_half_open() {
        assert!(in_core_window(CORE_WINDOW.start));
        assert!(in_core_window(CORE_WINDOW.end - 4));
        assert!(!in_core_window(CORE_WINDOW.start - 4));
        assert!(!in_core_window(CORE_WINDOW.end));
    }

    #[test]
    fn a_sample_in_the_core_window_counts_as_core_and_not_outside() {
        let (sections, image, mut counts) = game();
        let plain = collect(&sections, &image, &counts);
        counts.insert(CORE_WINDOW.start, 40);
        counts.insert(CORE_WINDOW.end - 4, 2);
        let collected = collect(&sections, &image, &counts);
        assert_eq!(collected.core, 42);
        assert_eq!(collected.outside, plain.outside);
        assert_eq!(collected.instructions, plain.instructions + 42);
        assert_eq!(collected.layout, plain.layout);
    }

    #[test]
    fn a_sample_just_outside_the_window_and_the_text_is_still_outside() {
        let (sections, image, mut counts) = game();
        let plain = collect(&sections, &image, &counts);
        // The last word below the window, and the handoff block's first.
        counts.insert(CORE_WINDOW.start - 4, 5);
        counts.insert(CORE_WINDOW.end, 3);
        let collected = collect(&sections, &image, &counts);
        assert_eq!(collected.core, 0);
        assert_eq!(collected.outside, plain.outside + 8);
    }

    /// `game()`'s map with the core linked in its window: `core_read` as
    /// `.text` (an orderable section) and `core_idle` in a section nothing
    /// places, the way the core's own link names them.
    fn map_with_core() -> String {
        let mut text = map(&[
            (".text.main", "main", 0x40),
            (".text.a", "a", 0x40),
            (".text.b", "b", 0x40),
            (".text.c", "c", 0x100),
        ]);
        let core = CORE_WINDOW.start;
        text += &map_line(core, 0x40, 0, ".core");
        text += &map_line(core, 0x20, 8, "core.o:(.text.core_read)");
        text += &map_line(core, 0x20, 16, "core_read");
        text += &map_line(core + 0x20, 0x20, 8, "core.o:(.core_text)");
        text += &map_line(core + 0x20, 0x20, 16, "core_idle");
        text
    }

    #[test]
    fn the_core_is_left_out_of_the_layout_and_passes_the_unplaced_gate() {
        let text = map_with_core();
        let (plain, image, mut counts) = game();
        // The core's sections are neither laid out nor unplaced.
        assert_eq!(placement_sections(&text), plain);
        assert!(read_unplaced(&text)
            .iter()
            .all(|&(start, _, _)| !in_core_window(start)));
        // A fifth of the instructions in the core, every one of them out of
        // the program's text: no gate trips.
        let core = CORE_WINDOW.start;
        for word in 0..16 {
            counts.insert(core + 4 * word, 100);
        }
        let collected = collect(&placement_sections(&text), &image, &counts);
        assert_eq!(collected.core, 1_600);
        assert!(collected.core * 5 > collected.instructions);
        assert!(check_unplaced(&text, &counts, collected.instructions).is_ok());
        let bound = bind(&collected.layout, &placement_sections(&text), &image);
        assert!(bound.coverage.gate().is_ok());
        // The same counts outside both the text and the window are still
        // refused when a section nothing places holds them.
        let mut cold = String::from("     VMA      LMA     Size Align Out     In      Symbol\n");
        cold += &map_line(core - 0x40, 0x40, 0, ".psx_cold");
        cold += &map_line(core - 0x40, 0x40, 8, &format!("{OBJ}:(.psx_cold.wait)"));
        cold += &map_line(core - 0x40, 0x40, 16, "game::wait");
        let mut below = HashMap::new();
        for word in 0..16 {
            below.insert(core - 0x40 + 4 * word, 100);
        }
        assert!(check_unplaced(&cold, &below, 8_000).is_err());
    }

    #[test]
    fn with_nothing_in_the_window_the_layout_and_order_are_unchanged() {
        let (sections, image, counts) = game();
        let collected = collect(&sections, &image, &counts);
        assert_eq!(collected.core, 0);
        assert_eq!(collected.outside, 7);
        assert_eq!(collected.layout.to_text(), GAME_LAYOUT);
        let bound = bind(&collected.layout, &sections, &image);
        let fixed = fixed_patterns("KEEP(*(.text._start));\n*(.text .text.*);\n");
        let placement = place(&sections, &image, &bound, &fixed);
        assert_eq!(order_file(&sections, &placement), GAME_ORDER);
        assert_eq!(
            placement.placed,
            [(1, 0x8001_0010), (2, 0x8001_0050), (3, 0x8001_0090)]
        );
        // A map that also links a core changes neither.
        let with_core = placement_sections(&map_with_core());
        let collected = collect(&with_core, &image, &counts);
        assert_eq!(collected.layout.to_text(), GAME_LAYOUT);
        let bound = bind(&collected.layout, &with_core, &image);
        let placement = place(&with_core, &image, &bound, &fixed);
        assert_eq!(order_file(&with_core, &placement), GAME_ORDER);
    }
}
