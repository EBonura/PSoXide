//! Turn an emulator PC histogram into an LLVM sample profile (AutoFDO text).
//!
//! The emulator knows exactly how often every guest instruction ran, so a PS1
//! program can be profile-guided with no instrumentation in the guest:
//!
//! 1. Build the guest with `-Cdebuginfo=1 -Zdebug-info-for-profiling
//!    -Cstrip=none`, once as the usual flat image and once more without
//!    `--oformat=binary` so the ELF keeps its DWARF. Both hold the same code at
//!    the same addresses.
//! 2. Run the flat image with `frontend launch --pc-sample-log pc.csv
//!    --pc-sample-instructions 61` over a representative input tape.
//! 3. `psoxide-pgo game.elf pc.csv game.prof`
//! 4. Rebuild with `-Zprofile-sample-use=game.prof` added to the same flags.
//!
//! hl-psx measured +9.3% rendered FPS on the route that produced the profile
//! and +5.9% on one that shared no map with it.
//!
//! Profile names are the build's mangled symbols, and every Rust symbol
//! carries its crate's disambiguator. Cargo derives that from the absolute
//! path of each path dependency outside the workspace (a game's
//! `../.psoxide/sdk` crates), so the same commit checked out somewhere else
//! names every function differently and LLVM matches none of the profile. To
//! use a profile made elsewhere:
//!
//! - `psoxide-pgo portable game.prof portable.prof` rewrites the names
//!   without disambiguators. This is the form to commit.
//! - `psoxide-pgo rebind portable.prof target.elf game.prof` maps them back
//!   onto the symbols of a DWARF ELF built where the profile will be used,
//!   with the same features and profile settings. Adding
//!   `-Zprofile-sample-use` does not change the disambiguators, so the ELF
//!   from step 1 in that checkout serves.
//!
//! Games do not run these steps by hand: `collect`, `apply` and `choose`
//! (pipeline.rs) drive the whole build. See README.md.
//!
//! `order` and the `+order` variants lay functions out for the I-cache from
//! exact per-word counts instead (layout.rs).

use std::borrow::Cow;
use std::collections::HashMap;
use std::error::Error;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::{env, fs};

mod bind;
mod coverage;
mod ladder;
mod layout;
mod overlays;
mod pipeline;
mod ram;
mod remap;
mod search;
mod stale;
mod work;

// `psoxide-pgo` is also its own `RUSTC_WRAPPER` (see `pipeline::AS_RUSTC_VAR`): the same code as the
// standalone `psoxide-rustc` binary, so `apply` pins a build without a second binary to build.
#[path = "bin/psoxide-rustc.rs"]
mod rustc_wrap;

use gimli::{AttributeValue, DebuggingInformationEntry, EndianSlice, RunTimeEndian, UnitOffset};
use object::{Object, ObjectSection, ObjectSymbol};

type Reader<'a> = EndianSlice<'a, RunTimeEndian>;
type Dwarf<'a> = gimli::Dwarf<Reader<'a>>;
type Unit<'a> = gimli::Unit<Reader<'a>>;
type Die<'a> = DebuggingInformationEntry<Reader<'a>>;
type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// `DILocation::getBaseDiscriminatorFromDiscriminator`: the base component of
/// LLVM's prefix-encoded discriminator.
fn base_discriminator(raw: u64) -> u32 {
    if raw & 1 != 0 {
        return 0;
    }
    let d = (raw >> 1) as u32;
    if d & 0x20 != 0 {
        ((d >> 1) & 0xfe0) | (d & 0x1f)
    } else {
        d & 0x1f
    }
}

/// `DILocation::getDuplicationFactorFromDiscriminator`: how many copies of
/// this code the loop unroller or vectoriser made. Each copy runs that many
/// times less often than the source line it came from.
fn duplication_factor(raw: u64) -> u64 {
    let next = if raw & 1 == 0 {
        raw >> if raw & 0x40 != 0 { 14 } else { 7 }
    } else {
        raw >> 1
    };
    u64::from(base_discriminator(next)).max(1)
}

/// Linkage name and declaration line of one function.
#[derive(Clone)]
struct Func {
    name: Option<String>,
    line: u64,
    /// The declaration file as the line table spells it.
    file: Option<String>,
}

/// An inlined call: where it sits, what it calls, and what it inlines in turn.
struct Inlined {
    ranges: Vec<(u64, u64)>,
    func: Func,
    call_line: u64,
    call_discriminator: u32,
    children: Vec<Inlined>,
}

struct Subprogram {
    ranges: Vec<(u64, u64)>,
    func: Func,
    children: Vec<Inlined>,
}

/// One function body in the profile: max sample per (line offset,
/// discriminator), and the inlined callees under their call sites.
#[derive(Default)]
struct Node {
    body: HashMap<(u32, u32), u64>,
    calls: HashMap<(u32, u32, String), Node>,
    head: u64,
}

impl Node {
    fn total(&self) -> u64 {
        self.body.values().sum::<u64>() + self.calls.values().map(Node::total).sum::<u64>()
    }

    /// LLVM's text sample format: one space of indent per inline level.
    fn emit(&self, depth: usize, out: &mut String) {
        let mut items: Vec<(u32, u32, &str, Option<&Node>, u64)> = self
            .body
            .iter()
            .map(|(&(offset, disc), &count)| (offset, disc, "", None, count))
            .collect();
        items.extend(self.calls.iter().map(|((offset, disc, callee), node)| {
            (*offset, *disc, callee.as_str(), Some(node), 0)
        }));
        items.sort_by(|a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));
        for (offset, disc, callee, node, count) in items {
            let _ = write!(out, "{:depth$}{offset}", "");
            if disc != 0 {
                let _ = write!(out, ".{disc}");
            }
            match node {
                None => {
                    let _ = writeln!(out, ": {count}");
                }
                Some(node) => {
                    let _ = writeln!(out, ": {callee}:{}", node.total());
                    node.emit(depth + 1, out);
                }
            }
        }
    }
}

struct Symbols<'a> {
    dwarf: &'a Dwarf<'a>,
    units: Vec<Unit<'a>>,
    funcs: HashMap<usize, Func>,
}

impl<'a> Symbols<'a> {
    /// The DIE an `abstract_origin` or `specification` attribute points at,
    /// which under LTO is often in another unit.
    fn follow(
        &self,
        unit: usize,
        value: AttributeValue<Reader<'a>>,
    ) -> Option<(usize, UnitOffset)> {
        match value {
            AttributeValue::UnitRef(offset) => Some((unit, offset)),
            AttributeValue::DebugInfoRef(offset) => {
                self.units.iter().enumerate().find_map(|(index, unit)| {
                    offset
                        .to_unit_offset(&unit.header)
                        .map(|offset| (index, offset))
                })
            }
            _ => None,
        }
    }

    fn string(&self, unit: usize, value: AttributeValue<Reader<'a>>) -> Option<String> {
        let text = self.dwarf.attr_string(&self.units[unit], value).ok()?;
        Some(text.to_string_lossy().into_owned())
    }

    /// A file of the unit's line table as a path (directory and name joined).
    fn file_path(&self, unit: usize, index: u64) -> Option<String> {
        let unit = &self.units[unit];
        let header = unit.line_program.as_ref()?.header();
        let entry = header.file(index)?;
        let text = |value| {
            self.dwarf
                .attr_string(unit, value)
                .ok()
                .map(|text| text.to_string_lossy().into_owned())
        };
        let name = text(entry.path_name())?;
        match entry.directory(header).and_then(text) {
            Some(dir) if !name.starts_with('/') && !dir.is_empty() => Some(format!("{dir}/{name}")),
            _ => Some(name),
        }
    }

    fn section_offset(&self, unit: usize, offset: UnitOffset) -> usize {
        offset
            .to_debug_info_offset(&self.units[unit].header)
            .map_or(0, |offset| offset.0)
    }

    /// First linkage name and first declaration line along the chain of
    /// abstract origins and specifications.
    fn resolve(&mut self, unit: usize, offset: UnitOffset) -> Result<Func> {
        let key = self.section_offset(unit, offset);
        if let Some(func) = self.funcs.get(&key) {
            return Ok(func.clone());
        }
        let (mut name, mut line, mut file) = (None, None, None);
        let mut at = Some((unit, offset));
        for _ in 0..8 {
            let Some((u, o)) = at else { break };
            let die = self.units[u].entry(o)?;
            if name.is_none() {
                for attr in [gimli::DW_AT_linkage_name, gimli::DW_AT_MIPS_linkage_name] {
                    if let Some(value) = die.attr_value(attr) {
                        name = self.string(u, value);
                        break;
                    }
                }
            }
            if line.is_none() {
                line = die
                    .attr_value(gimli::DW_AT_decl_line)
                    .and_then(|v| v.udata_value());
                file = die
                    .attr_value(gimli::DW_AT_decl_file)
                    .and_then(|v| match v {
                        AttributeValue::FileIndex(index) => Some(index),
                        other => other.udata_value(),
                    })
                    .and_then(|index| self.file_path(u, index));
            }
            at = None;
            for attr in [gimli::DW_AT_abstract_origin, gimli::DW_AT_specification] {
                if let Some(value) = die.attr_value(attr) {
                    at = self.follow(u, value);
                    break;
                }
            }
        }
        if name.is_none() {
            // No linkage name anywhere: fall back to the plain one.
            let mut at = Some((unit, offset));
            while let Some((u, o)) = at {
                let die = self.units[u].entry(o)?;
                if let Some(value) = die.attr_value(gimli::DW_AT_name) {
                    name = self.string(u, value);
                    break;
                }
                at = match die.attr_value(gimli::DW_AT_abstract_origin) {
                    Some(value) => self.follow(u, value),
                    None => None,
                };
            }
        }
        let func = Func {
            name,
            line: line.unwrap_or(0),
            file,
        };
        self.funcs.insert(key, func.clone());
        Ok(func)
    }

    fn ranges(&self, unit: usize, die: &Die<'a>) -> Result<Vec<(u64, u64)>> {
        let mut out = Vec::new();
        let mut ranges = self.dwarf.die_ranges(&self.units[unit], die)?;
        while let Some(range) = ranges.next()? {
            if range.end > range.begin {
                out.push((range.begin, range.end));
            }
        }
        Ok(out)
    }

    /// Inlined calls directly under `offset`, looking through lexical blocks.
    fn inlined(&mut self, unit: usize, offset: UnitOffset) -> Result<Vec<Inlined>> {
        let mut found = Vec::new();
        let children: Vec<(UnitOffset, gimli::DwTag)> = {
            let mut tree = self.units[unit].entries_tree(Some(offset))?;
            let mut iter = tree.root()?.children();
            let mut list = Vec::new();
            while let Some(child) = iter.next()? {
                list.push((child.entry().offset(), child.entry().tag()));
            }
            list
        };
        for (child, tag) in children {
            if tag == gimli::DW_TAG_inlined_subroutine {
                let (ranges, call_line, call_discriminator) = {
                    let die = self.units[unit].entry(child)?;
                    let call_line = die
                        .attr_value(gimli::DW_AT_call_line)
                        .and_then(|v| v.udata_value())
                        .unwrap_or(0);
                    let disc = die
                        .attr_value(gimli::DW_AT_GNU_discriminator)
                        .and_then(|v| v.udata_value())
                        .map_or(0, base_discriminator);
                    (self.ranges(unit, &die)?, call_line, disc)
                };
                found.push(Inlined {
                    ranges,
                    func: self.resolve(unit, child)?,
                    call_line,
                    call_discriminator,
                    children: self.inlined(unit, child)?,
                });
            } else if tag == gimli::DW_TAG_lexical_block {
                found.extend(self.inlined(unit, child)?);
            }
        }
        Ok(found)
    }

    /// Every out-of-line function with code, through namespaces and types.
    fn subprograms(
        &mut self,
        unit: usize,
        offset: Option<UnitOffset>,
        out: &mut Vec<Subprogram>,
    ) -> Result<()> {
        let children: Vec<(UnitOffset, gimli::DwTag)> = {
            let mut tree = self.units[unit].entries_tree(offset)?;
            let mut iter = tree.root()?.children();
            let mut list = Vec::new();
            while let Some(child) = iter.next()? {
                list.push((child.entry().offset(), child.entry().tag()));
            }
            list
        };
        for (child, tag) in children {
            match tag {
                gimli::DW_TAG_subprogram => {
                    let ranges = {
                        let die = self.units[unit].entry(child)?;
                        self.ranges(unit, &die)?
                    };
                    if !ranges.is_empty() {
                        out.push(Subprogram {
                            ranges,
                            func: self.resolve(unit, child)?,
                            children: self.inlined(unit, child)?,
                        });
                    }
                }
                gimli::DW_TAG_namespace
                | gimli::DW_TAG_structure_type
                | gimli::DW_TAG_enumeration_type
                | gimli::DW_TAG_union_type => self.subprograms(unit, Some(child), out)?,
                _ => {}
            }
        }
        Ok(())
    }
}

/// Line-table rows as (address, line, raw discriminator, end of sequence),
/// sorted so the last row at or below a PC is the one that covers it.
fn line_rows(units: &[Unit<'_>]) -> Result<Vec<(u64, u64, u32, bool)>> {
    let mut rows = Vec::new();
    for unit in units {
        let Some(program) = unit.line_program.clone() else {
            continue;
        };
        let mut iter = program.rows();
        while let Some((_, row)) = iter.next_row()? {
            let end = row.end_sequence();
            let line = if end {
                0
            } else {
                row.line().map_or(0, |line| line.get())
            };
            rows.push((
                row.address(),
                line,
                u32::try_from(row.discriminator()).unwrap_or(0),
                end,
            ));
        }
    }
    sort_rows(&mut rows);
    Ok(rows)
}

/// Order rows by address, and at one address put end-of-sequence rows
/// first. A function whose code directly follows another's starts at the
/// address where the previous sequence ends; with the end row last, every
/// sample at a function's first instruction (its head) read as unmapped.
fn sort_rows(rows: &mut [(u64, u64, u32, bool)]) {
    rows.sort_by_key(|row| (row.0, !row.3));
}

/// The row covering `pc`: the last one at or below it, unless that one
/// ends a sequence.
fn row_at(rows: &[(u64, u64, u32, bool)], pc: u64) -> Option<(u64, u64, u32, bool)> {
    let index = rows.partition_point(|row| row.0 <= pc).checked_sub(1)?;
    Some(rows[index]).filter(|row| !row.3)
}

/// Whether `pc` sits in code inlined at a call site with no line.
///
/// LLVM merges the locations of instructions it hoists or sinks from two call
/// sites of one inlined function into a line-0 location. The sample-profile
/// key LLVM computes for it is `0 - the function's declaration line`, which is
/// not a position in the source: it changes whenever the function moves down
/// or up its file, with nothing else changed. A profile that kept it
/// would describe other code after the next unrelated edit above the function
/// (hl-psx `play`: seven blank lines at the top of `main.rs` took the
/// inlined callee's block weights away, `play` came out different, and eight
/// maps ran 1% to 5% slower). Such samples get no key, so no build has weights
/// for that code, which is the same one before and after the edit.
fn floats(mut children: &[Inlined], pc: u64) -> bool {
    while let Some(hit) = children.iter().find(|child| contains(&child.ranges, pc)) {
        if hit.call_line == 0 {
            return true;
        }
        children = &hit.children;
    }
    false
}

/// Samples the profile cannot carry, by why. None of them can reach LLVM:
///
/// - Line 0 marks code the compiler made up (a merged tail, a loop counter)
///   inside a function that does have DWARF. LLVM weighs a block by its
///   hottest located instruction, so the block still gets its count from its
///   neighbours; emitting line-0 records gave a byte-identical build.
/// - Code with no DWARF, named by its ELF symbol, is hand-written assembly
///   (psx-rt's memcpy and memset) and the hazard patcher's trampolines in
///   `HAZARD_TRAMPOLINES`. LLVM only annotates functions it compiles from
///   IR, so records named after the assembly gave a byte-identical build,
///   and a trampoline stands in for a branch whose block is already counted
///   at its other instructions.
/// - Code outside every symbol is the BIOS.
#[derive(Default)]
struct Unmapped {
    line_zero: HashMap<String, u64>,
    no_dwarf: HashMap<String, u64>,
    no_symbol: u64,
    /// Inlined at a call site with no line (see [`floats`]).
    floating: u64,
}

/// The largest few entries of a per-symbol count, as `name count, ...`.
fn top_symbols(counts: &HashMap<String, u64>, limit: usize) -> String {
    let mut symbols: Vec<(&u64, &String)> =
        counts.iter().map(|(name, count)| (count, name)).collect();
    symbols.sort_unstable_by(|a, b| b.cmp(a));
    let named: Vec<String> = symbols
        .iter()
        .take(limit)
        .map(|(count, name)| format!("{} {count}", portable_name(name)))
        .collect();
    named.join(", ")
}

impl Unmapped {
    fn add(&mut self, in_dwarf: bool, symbols: &[(u64, u64, &str)], pc: u64, count: u64) {
        let symbol = match symbols
            .partition_point(|symbol| symbol.0 <= pc)
            .checked_sub(1)
        {
            Some(index) if pc < symbols[index].0 + symbols[index].1 => symbols[index].2,
            _ if in_dwarf => "?",
            _ => {
                self.no_symbol += count;
                return;
            }
        };
        let bucket = if in_dwarf {
            &mut self.line_zero
        } else {
            &mut self.no_dwarf
        };
        *bucket.entry(symbol.to_string()).or_default() += count;
    }

    fn total(&self) -> u64 {
        self.line_zero.values().sum::<u64>()
            + self.no_dwarf.values().sum::<u64>()
            + self.no_symbol
            + self.floating
    }
}

impl std::fmt::Display for Unmapped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (label, counts, limit) in [
            ("line 0", &self.line_zero, 3),
            ("  no DWARF", &self.no_dwarf, 6),
        ] {
            write!(f, "{label} {}", counts.values().sum::<u64>())?;
            if !counts.is_empty() {
                write!(f, " ({})", top_symbols(counts, limit))?;
            }
        }
        write!(f, "  inlined at no line {}", self.floating)?;
        write!(f, "  outside any symbol {}", self.no_symbol)
    }
}

fn contains(ranges: &[(u64, u64)], pc: u64) -> bool {
    ranges.iter().any(|&(lo, hi)| lo <= pc && pc < hi)
}

/// The DWARF sections of an ELF, decompressed where needed, and its byte order.
fn dwarf_sections<'d>(
    object: &object::File<'d>,
) -> Result<(gimli::DwarfSections<Cow<'d, [u8]>>, RunTimeEndian)> {
    let endian = if object.is_little_endian() {
        RunTimeEndian::Little
    } else {
        RunTimeEndian::Big
    };
    let load = |id: gimli::SectionId| -> std::result::Result<Cow<'d, [u8]>, object::Error> {
        match object.section_by_name(id.name()) {
            Some(section) => section.uncompressed_data(),
            None => Ok(Cow::Borrowed(&[])),
        }
    };
    Ok((gimli::DwarfSections::load(load)?, endian))
}

fn dwarf_units<'a>(dwarf: &Dwarf<'a>) -> Result<Vec<Unit<'a>>> {
    let mut units = Vec::new();
    let mut headers = dwarf.units();
    while let Some(header) = headers.next()? {
        units.push(dwarf.unit(header)?);
    }
    Ok(units)
}

/// Sum PC histograms from several replays, keeping first-seen order.
fn read_histograms(paths: &[PathBuf]) -> Result<Vec<(u64, u64)>> {
    let mut samples: Vec<(u64, u64)> = Vec::new();
    let mut index: HashMap<u64, usize> = HashMap::new();
    for path in paths {
        let text =
            fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
        for record in text.lines().skip(1) {
            let mut fields = record.split(',');
            let (Some(pc), Some(count)) = (fields.next(), fields.next()) else {
                continue;
            };
            let Ok(pc) = u64::from_str_radix(pc.trim().trim_start_matches("0x"), 16) else {
                continue;
            };
            let Ok(count) = count.trim().parse::<u64>() else {
                continue;
            };
            let slot = *index.entry(pc).or_insert_with(|| {
                samples.push((pc, 0));
                samples.len() - 1
            });
            samples[slot].1 += count;
        }
    }
    Ok(samples)
}

fn convert(elf_path: &Path, pc_paths: &[PathBuf], out_path: &Path) -> Result<()> {
    let (profile, _) = convert_histogram(elf_path, read_histograms(pc_paths)?, true)?;
    fs::write(out_path, profile)?;
    Ok(())
}

/// Every instruction word of the executable sections once: the profile of
/// this build with every line key it can have, for the staleness check.
fn uniform_histogram(elf_path: &Path) -> Result<Vec<(u64, u64)>> {
    let data = fs::read(elf_path)?;
    let object = object::File::parse(&*data)?;
    let mut words = Vec::new();
    for section in object.sections() {
        if section.kind() == object::SectionKind::Text {
            let start = section.address();
            words.extend((0..section.size() / 4).map(|word| (start + 4 * word, 1)));
        }
    }
    Ok(words)
}

/// The profile text for a histogram of the ELF's addresses, and where each
/// function it touched sits in the source (see [`remap::Facts`]).
fn convert_histogram(
    elf_path: &Path,
    histogram: Vec<(u64, u64)>,
    verbose: bool,
) -> Result<(String, remap::Facts)> {
    let data = fs::read(elf_path)?;
    let object = object::File::parse(&*data)?;
    let (sections, endian) = dwarf_sections(&object)?;
    let dwarf = sections.borrow(|section| EndianSlice::new(section, endian));
    let units = dwarf_units(&dwarf)?;
    let rows = line_rows(&units)?;

    let mut symbols = Symbols {
        dwarf: &dwarf,
        units,
        funcs: HashMap::new(),
    };
    let mut tops = Vec::new();
    for unit in 0..symbols.units.len() {
        symbols.subprograms(unit, None, &mut tops)?;
    }
    let mut flat: Vec<(u64, u64, usize)> = tops
        .iter()
        .enumerate()
        .flat_map(|(index, top)| top.ranges.iter().map(move |&(lo, hi)| (lo, hi, index)))
        .collect();
    flat.sort_unstable();
    let flat_lo: Vec<u64> = flat.iter().map(|entry| entry.0).collect();

    // Functions in first-seen order, so equal totals print in a stable order.
    let mut order: Vec<String> = Vec::new();
    let mut profile: HashMap<String, Node> = HashMap::new();
    let (mut mapped, mut duplicated) = (0u64, 0u64);
    let mut unmapped = Unmapped::default();
    let mut facts = remap::Facts::new();
    let mut elf_symbols: Vec<(u64, u64, &str)> = object
        .symbols()
        .filter(|symbol| symbol.size() > 0)
        .filter_map(|symbol| Some((symbol.address(), symbol.size(), symbol.name().ok()?)))
        .collect();
    elf_symbols.sort_unstable();
    if histogram.is_empty() {
        return Err("the PC sample logs hold no samples".into());
    }
    let mut core = 0u64;
    for (pc, count) in histogram {
        // The prebuilt scene core: not this program's code, and no record LLVM could apply.
        if u32::try_from(pc).is_ok_and(layout::in_core_window) {
            core += count;
            continue;
        }
        let top = match flat_lo.partition_point(|&lo| lo <= pc).checked_sub(1) {
            Some(index) if pc < flat[index].1 => Some(&tops[flat[index].2]),
            _ => None,
        };
        let row = row_at(&rows, pc);
        let (Some(top), Some((_, line, raw_discriminator, _))) =
            (top.filter(|_| row.is_some()), row)
        else {
            unmapped.add(top.is_some(), &elf_symbols, pc, count);
            continue;
        };
        let Some(name) = top.func.name.as_ref().filter(|_| line != 0) else {
            unmapped.add(true, &elf_symbols, pc, count);
            continue;
        };
        if floats(&top.children, pc) {
            unmapped.floating += count;
            continue;
        }
        mapped += count;
        if !profile.contains_key(name) {
            order.push(name.clone());
        }
        let mut node = profile.entry(name.clone()).or_default();
        if top.ranges.iter().any(|&(lo, _)| lo == pc) {
            node.head = node.head.max(count);
        }
        let mut current = &top.func;
        let mut children = &top.children;
        while let Some(hit) = children.iter().find(|child| contains(&child.ranges, pc)) {
            let Some(callee) = hit.func.name.as_ref() else {
                break;
            };
            facts.reach(current, hit.call_line);
            let offset = (hit.call_line.wrapping_sub(current.line) & 0xffff) as u32;
            node = node
                .calls
                .entry((offset, hit.call_discriminator, callee.clone()))
                .or_default();
            current = &hit.func;
            children = &hit.children;
        }
        facts.reach(current, line);
        let offset = (line.wrapping_sub(current.line) & 0xffff) as u32;
        // An unrolled copy runs once per `duplication` iterations of the
        // source loop, so its count stands for that many (AutoFDO scales the
        // same way). Unscaled, every unrolled hot loop reads as colder than
        // the straight-line code around it.
        let duplication = duplication_factor(u64::from(raw_discriminator));
        if duplication > 1 {
            duplicated += count;
        }
        let key = (offset, base_discriminator(u64::from(raw_discriminator)));
        let slot = node.body.entry(key).or_default();
        *slot = (*slot).max(count * duplication);
    }

    order.sort_by_key(|name| std::cmp::Reverse(profile[name].total()));
    let mut out = String::new();
    for name in &order {
        let node = &profile[name];
        let _ = writeln!(out, "{name}:{}:{}", node.total(), node.head);
        node.emit(1, &mut out);
    }
    if verbose {
        println!(
            "functions {}  mapped samples {mapped}  unmapped {}  in unrolled copies {duplicated}",
            order.len(),
            unmapped.total()
        );
        if unmapped.total() > 0 {
            println!("unmapped: {unmapped}");
        }
        if core > 0 {
            let all = mapped + unmapped.total() + core;
            println!(
                "scene core: {core} samples ({:.1}%) in its window, prebuilt code left out of \
                 the profile",
                100.0 * core as f64 / all as f64
            );
        }
    }
    Ok((out, facts))
}

/// The crate name of the v0 crate root (`C [s<base-62>_] <len> [_] <name>`)
/// at `at`, and the offset just past it.
fn crate_root(symbol: &str, at: usize) -> Option<(&str, usize)> {
    let bytes = symbol.as_bytes();
    let mut at = at;
    if bytes.get(at) != Some(&b'C') {
        return None;
    }
    at += 1;
    if bytes.get(at) == Some(&b's') {
        at += 1 + bytes[at + 1..].iter().position(|&b| b == b'_')? + 1;
    }
    let digits = bytes[at..]
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .count();
    let len: usize = symbol.get(at..at + digits)?.parse().ok()?;
    at += digits;
    if bytes.get(at) == Some(&b'_') {
        at += 1;
    }
    Some((symbol.get(at..at + len)?, at + len))
}

/// The crate a v0 symbol's generic instance was instantiated in, if it
/// names one. rustc-demangle parses it but never prints it.
fn instantiating_crate(symbol: &str, printed: &str) -> Option<String> {
    // The instantiating crate is the trailing path after the item's own. It
    // starts where a shorter prefix of the symbol still demangles, alone, to
    // the same text; it is short, so only the last few bytes are tried.
    let end = symbol.find(['.', '$']).unwrap_or(symbol.len());
    let start = (end.saturating_sub(64)..end).rev().find(|&cut| {
        symbol.is_char_boundary(cut)
            && rustc_demangle::try_demangle(&symbol[..cut])
                .is_ok_and(|shorter| format!("{shorter:#}") == printed)
    })?;
    let tail = &symbol[start..end];
    if let Some(rest) = tail.strip_prefix('B') {
        // A back-reference to a crate root earlier in the symbol, as a
        // base-62 byte offset from just after `_R`.
        let digits = rest.strip_suffix('_')?;
        let offset = if digits.is_empty() {
            0
        } else {
            digits.bytes().try_fold(0u64, |value, b| {
                let digit = match b {
                    b'0'..=b'9' => b - b'0',
                    b'a'..=b'z' => b - b'a' + 10,
                    b'A'..=b'Z' => b - b'A' + 36,
                    _ => return None,
                };
                value.checked_mul(62)?.checked_add(u64::from(digit))
            })? + 1
        };
        let at = 2 + usize::try_from(offset).ok()?;
        return crate_root(symbol, at).map(|(name, _)| name.to_string());
    }
    match crate_root(tail, 0) {
        Some((name, used)) if used == tail.len() => Some(name.to_string()),
        _ => None,
    }
}

/// A name for `symbol` that does not depend on where the guest was built.
///
/// The demangled path without crate disambiguators (`{:#}`) names the same
/// item in any checkout. v0 mangling keeps one copy of a generic instance per
/// crate that instantiates it, and the demangled path drops that crate, so it
/// is appended after `@`. Non-Rust names (`main`, `memcpy`) are returned
/// unchanged, and so are names already in this form.
fn portable_name(symbol: &str) -> Cow<'_, str> {
    let Ok(demangled) = rustc_demangle::try_demangle(symbol) else {
        return Cow::Borrowed(symbol);
    };
    let printed = format!("{demangled:#}");
    match instantiating_crate(symbol, &printed) {
        Some(krate) => Cow::Owned(format!("{printed} @{krate}")),
        None => Cow::Owned(printed),
    }
}

/// Rewrite every function name in a text profile written by this tool.
///
/// Headers are `name:total:head`, inlined call sites
/// `offset[.discriminator]: name:total`, and body lines
/// `offset[.discriminator]: count`. Portable names may contain `:` and
/// spaces, so the numbers are split off from the right.
fn rename_profile(text: &str, mut rename: impl FnMut(&str) -> Result<String>) -> Result<String> {
    let mut out = String::with_capacity(text.len());
    let mut headers = HashMap::new();
    for line in text.lines() {
        if line.starts_with('#') {
            // A comment, which LLVM skips too.
            out.push_str(line);
            out.push('\n');
            continue;
        }
        let indent = line.len() - line.trim_start_matches(' ').len();
        if indent == 0 {
            let mut fields = line.rsplitn(3, ':');
            let (Some(head), Some(total), Some(name)) =
                (fields.next(), fields.next(), fields.next())
            else {
                return Err(format!("not a profile header: {line}").into());
            };
            let renamed = rename(name)?;
            if let Some(previous) = headers.insert(renamed.clone(), name.to_string()) {
                return Err(format!("{previous} and {name} both become {renamed}").into());
            }
            let _ = writeln!(out, "{renamed}:{total}:{head}");
            continue;
        }
        let Some((location, rest)) = line.split_once(": ") else {
            return Err(format!("not a profile line: {line}").into());
        };
        match rest.parse::<u64>() {
            Ok(_) => out.push_str(line),
            Err(_) => {
                let Some((callee, total)) = rest.rsplit_once(':') else {
                    return Err(format!("not a profile call site: {line}").into());
                };
                let _ = write!(out, "{location}: {}:{total}", rename(callee)?);
            }
        }
        out.push('\n');
    }
    Ok(out)
}

fn portable(in_path: &Path, out_path: &Path) -> Result<()> {
    let text = fs::read_to_string(in_path)?;
    fs::write(
        out_path,
        rename_profile(&text, |name| Ok(portable_name(name).into_owned()))?,
    )?;
    Ok(())
}

/// Facts about a build's functions under their portable names, which is what a
/// committed profile uses.
fn portable_facts(facts: &remap::Facts) -> remap::Facts {
    let mut out = remap::Facts::new();
    for (name, fact) in &facts.0 {
        out.0
            .entry(portable_name(name).into_owned())
            .or_insert_with(|| fact.clone());
    }
    out
}

/// Whether an environment switch is on (set and not empty or `0`).
fn switch(name: &str) -> bool {
    env::var_os(name).is_some_and(|value| !value.is_empty() && value != "0")
}

/// Record the source `profile` describes: the repository files and function lines of the
/// tree `elf_path` was built from, which the profile's keys are measured against. `collect`
/// does it for the profile it writes. For a profile stamped from an older tree (a restamp after
/// an edit), the keys are first carried across the edit as `rebind` carries them, so the record
/// never names a tree the keys were not moved to; a hot function the build lacks stops it.
fn stamp(profile: &Path, elf_path: &Path, crate_dir: &Path) -> Result<()> {
    let (_, facts) = convert_histogram(elf_path, uniform_histogram(elf_path)?, false)?;
    let repo = remap::Repo::open(&[crate_dir])
        .ok_or_else(|| format!("{} is not in a git repository", crate_dir.display()))?;
    let text = fs::read_to_string(profile)?;
    let (stamped, report) =
        remap::restamp_text(&text, &portable_facts(&facts), &repo, &repo.head())?;
    if report.files > 0 {
        println!("psoxide-pgo: {report}");
        if let Some(refusal) = report.refusal() {
            if !switch("PSOXIDE_PGO_ALLOW_STALE") {
                return Err(format!("{refusal} (PSOXIDE_PGO_ALLOW_STALE=1 stamps anyway)").into());
            }
        }
    }
    fs::write(profile, stamped)?;
    println!("psoxide-pgo: recorded the source of {}", profile.display());
    Ok(())
}

/// `stamp PROFILE --elf TWIN.elf [--crate DIR]`: [`stamp`] for a driver that builds the twin
/// itself. `TWIN.elf` is the ELF it built with `-Cdebuginfo=1 -Zdebug-info-for-profiling
/// -Cstrip=none` from the tree the profile was collected on; `--crate` is any directory of the
/// git repository that holds that tree (default: the current directory).
fn stamp_elf(profile: &Path, elf: &Path, flags: &[String]) -> Result<()> {
    let crate_dir = match flags {
        [] => env::current_dir()?,
        [flag, dir] if flag == "--crate" => PathBuf::from(dir),
        other => return Err(format!("stamp --elf: unknown arguments {other:?}").into()),
    };
    stamp(profile, elf, &crate_dir)
}

/// Every linker symbol of `object` and every linkage name its DWARF records (inlined
/// functions have no symbol of their own), keyed for [`bind`].
fn build_symbols(object: &object::File, dwarf: &Dwarf, units: &[Unit]) -> Result<bind::Available> {
    let mut available = bind::Available::default();
    for symbol in object.symbols() {
        if let Ok(name) = symbol.name() {
            available.add(name);
        }
    }
    for unit in units {
        let mut entries = unit.entries();
        while let Some(entry) = entries.next_dfs()? {
            for attr in [gimli::DW_AT_linkage_name, gimli::DW_AT_MIPS_linkage_name] {
                if let Some(value) = entry.attr_value(attr) {
                    available.add(&dwarf.attr_string(unit, value)?.to_string_lossy());
                }
            }
        }
    }
    Ok(available)
}

/// `rebind IN ELF OUT [--min-bound PERCENT] [--allow-unbound] [--rename OLD=NEW]...` in the guest's
/// directory. `--rename` follows a function the profile names OLD to where the build has it as
/// NEW (portable names, as `bind` prints them), for an item that moved between modules or crates.
fn rebind_with_flags(input: &Path, elf: &Path, output: &Path, flags: &[String]) -> Result<()> {
    let (renames, flags) = take_renames(flags)?;
    let (coverage, flags) = coverage::take_flags(&flags)?;
    let (gate, rest) = bind::Gate::from_args(&flags)?;
    let (prune, rest): (bool, Vec<&str>) = (
        rest.contains(&"--prune"),
        rest.into_iter().filter(|flag| *flag != "--prune").collect(),
    );
    if !rest.is_empty() {
        return Err(format!("rebind: unknown arguments {rest:?}").into());
    }
    rebind(
        input,
        elf,
        output,
        &env::current_dir()?,
        gate,
        &renames,
        &Trim { prune, coverage },
    )
}

/// What `rebind` removes from the profile it writes.
#[derive(Default)]
struct Trim {
    /// `--prune`: the lines that cannot bind onto the build.
    prune: bool,
    /// `--coverage`: every function but the hottest ones.
    coverage: Option<coverage::Selection>,
}

/// `hottest IN OUT --coverage PERMILLE [--cold NAME]...`: write `IN` with only the functions that
/// hold `PERMILLE` of its samples (see `coverage.rs`), names untouched.
fn hottest(input: &Path, output: &Path, flags: &[String]) -> Result<()> {
    let (selection, rest) = coverage::take_flags(flags)?;
    let Some(selection) = selection else {
        return Err("hottest: --coverage PERMILLE is required".into());
    };
    if !rest.is_empty() {
        return Err(format!("hottest: unknown arguments {rest:?}").into());
    }
    let (text, kept) = coverage::keep_hottest(&fs::read_to_string(input)?, &selection);
    println!("{}", coverage::report(&kept));
    fs::write(output, text)?;
    Ok(())
}

/// `--rename` pairs: portable name the profile has, portable name the build has.
type Renames = Vec<(String, String)>;

/// The `--rename OLD=NEW` pairs of `flags`, and the flags left.
fn take_renames(flags: &[String]) -> Result<(Renames, Vec<String>)> {
    let (mut renames, mut rest) = (Vec::new(), Vec::new());
    let mut flags = flags.iter();
    while let Some(flag) = flags.next() {
        if flag != "--rename" {
            rest.push(flag.clone());
            continue;
        }
        let pair = flags.next().and_then(|pair| pair.split_once('='));
        match pair {
            Some((old, new)) if !old.is_empty() && !new.is_empty() => {
                renames.push((old.to_string(), new.to_string()));
            }
            _ => return Err("--rename wants OLD=NEW".into()),
        }
    }
    Ok((renames, rest))
}

/// `profile` with every function named as a `renames` key (by portable name) named as its value.
fn apply_renames(profile: &str, renames: &[(String, String)]) -> Result<String> {
    if renames.is_empty() {
        return Ok(profile.to_string());
    }
    rename_profile(profile, |name| {
        let key = portable_name(name);
        Ok(match renames.iter().find(|(old, _)| old == key.as_ref()) {
            Some((_, new)) => new.clone(),
            None => name.to_string(),
        })
    })
}

/// `bind PROFILE ELF [--exact] [--min-bound PERCENT] [--allow-unbound]`: print how much of
/// `profile` finds a symbol in `elf_path` and fail below the threshold. `--exact` compares
/// names as spelled, which is what LLVM does with a profile it is given as it is.
fn bind_check(profile: &Path, elf_path: &Path, args: &[String]) -> Result<()> {
    let (gate, rest) = bind::Gate::from_args(args)?;
    let matching = match rest.as_slice() {
        [] => bind::Matching::Normalised,
        ["--exact"] => bind::Matching::Exact,
        other => return Err(format!("bind: unknown arguments {other:?}").into()),
    };
    let data = fs::read(elf_path)?;
    let object = object::File::parse(&*data)?;
    let (sections, endian) = dwarf_sections(&object)?;
    let dwarf = sections.borrow(|section| EndianSlice::new(section, endian));
    let units = dwarf_units(&dwarf)?;
    let available = build_symbols(&object, &dwarf, &units)?;
    let collisions = available.collisions();
    if !collisions.is_empty() {
        println!(
            "{} portable keys are shared by two symbols of the build and bind to neither, e.g. {}",
            collisions.len(),
            collisions[0]
        );
    }
    let report = bind::measure(&fs::read_to_string(profile)?, &available, matching);
    println!("{report}");
    gate.check(&report)
}

/// Map a profile's names, portable or from another checkout, onto the
/// symbols of `elf_path`, which must carry DWARF for its inlined functions.
/// `crate_dir` is where the guest builds, whose repository holds the profile's source.
fn rebind(
    in_path: &Path,
    elf_path: &Path,
    out_path: &Path,
    crate_dir: &Path,
    gate: bind::Gate,
    renames: &[(String, String)],
    trim: &Trim,
) -> Result<()> {
    let data = fs::read(elf_path)?;
    let object = object::File::parse(&*data)?;
    let (sections, endian) = dwarf_sections(&object)?;
    let dwarf = sections.borrow(|section| EndianSlice::new(section, endian));
    let units = dwarf_units(&dwarf)?;
    if units.is_empty() {
        return Err(format!(
            "{} has no DWARF; build it with -Cdebuginfo=1",
            elf_path.display()
        )
        .into());
    }

    let available = build_symbols(&object, &dwarf, &units)?;
    // What this build's own code covers: its key set (to say how much of the profile
    // still binds) and where each function sits in the source (to carry the profile
    // across edits).
    let (keys, facts) = convert_histogram(elf_path, uniform_histogram(elf_path)?, false)?;
    let text = apply_renames(&fs::read_to_string(in_path)?, renames)?;
    // `--coverage`: name only the hottest functions, so the bind share below is the share of the
    // profile that is applied.
    let text = match &trim.coverage {
        Some(selection) => {
            let (kept, report) = coverage::keep_hottest(&text, selection);
            println!("{}", coverage::report(&report));
            kept
        }
        None => text,
    };
    // Before anything else: a profile whose functions are not in this build is not
    // applied, and LLVM would not say so.
    let bind = bind::measure(&text, &available, bind::Matching::Normalised);
    println!("{bind}");
    gate.check(&bind)?;
    let collected_here = text.starts_with(pipeline::FEATURES_TAG);
    let profile_dir = in_path.parent().unwrap_or(Path::new("."));
    let carried = match remap::Repo::open(&[crate_dir, profile_dir]) {
        Some(repo) => remap::carry(&text, &portable_facts(&facts), &repo),
        None => Err(format!(
            "{} is not in a git repository",
            crate_dir.display()
        )),
    };
    let text = match carried {
        Ok((carried, report)) => {
            if carried != text {
                println!("{report}");
                if let Some(refusal) = report.refusal() {
                    if !switch("PSOXIDE_PGO_ALLOW_STALE") {
                        return Err(
                            format!("{refusal} (PSOXIDE_PGO_ALLOW_STALE=1 builds anyway)").into(),
                        );
                    }
                    println!("psoxide-pgo: {refusal}; building anyway (PSOXIDE_PGO_ALLOW_STALE)");
                }
            }
            carried
        }
        Err(error) if switch("PSOXIDE_PGO_ALLOW_UNSTAMPED") => {
            println!("psoxide-pgo: {error}; building anyway (PSOXIDE_PGO_ALLOW_UNSTAMPED)");
            text
        }
        Err(error) => {
            return Err(format!(
                "{}: {error} (PSOXIDE_PGO_ALLOW_UNSTAMPED=1 applies the profile as it is)",
                in_path.display()
            )
            .into())
        }
    };

    let (mut kept, mut bound, mut missing, mut ambiguous) = (0, 0, 0, 0);
    let rebound = rename_profile(&text, |name| {
        Ok(match available.resolve(name) {
            bind::Lookup::Kept => {
                kept += 1;
                name.to_string()
            }
            bind::Lookup::Bound(symbol) => {
                bound += 1;
                symbol
            }
            bind::Lookup::Ambiguous => {
                ambiguous += 1;
                name.to_string()
            }
            bind::Lookup::Missing => {
                missing += 1;
                name.to_string()
            }
        })
    })?;
    println!("rebound {bound}  missing {missing}  ambiguous {ambiguous}  non-Rust kept {kept}");
    if bound == 0 && missing + ambiguous > 0 {
        return Err(format!("no profile name matched a symbol in {}", elf_path.display()).into());
    }
    // `--prune`: write the profile without the lines that cannot bind onto this build, under
    // the portable names a committed profile uses.
    let rebound = if trim.prune {
        let (kept, pruned) = stale::prune(&rebound, &keys);
        println!(
            "pruned {} line(s) holding {} sample(s) and {} function block(s) that do not bind",
            pruned.lines, pruned.samples, pruned.functions
        );
        fs::write(
            out_path,
            rename_profile(&kept, |name| Ok(portable_name(name).into_owned()))?,
        )?;
        kept
    } else {
        fs::write(out_path, &rebound)?;
        rebound
    };
    // How much of the profile still describes this code.
    let mut report = stale::compare(&rebound, &keys).enforced_for(collected_here);
    for (name, _) in &mut report.worst {
        *name = portable_name(name).into_owned();
    }
    println!("{report}");
    report.gate_for(collected_here)
}

const USAGE: &str = "usage: psoxide-pgo <elf-with-dwarf> <pc.csv>... <out.prof>
       psoxide-pgo portable <in.prof> <out.prof>
       psoxide-pgo rebind <in.prof> <target-elf-with-dwarf> <out.prof> [--min-bound PERCENT] [--allow-unbound] [--rename OLD=NEW]... [--prune] [--coverage PERMILLE [--cold NAME]...]
                                                                       (run in the guest's directory)
       psoxide-pgo hottest <in.prof> <out.prof> --coverage PERMILLE [--cold NAME]...
       psoxide-pgo stamp <profile> --elf <twin-elf-with-dwarf> [--crate DIR]
       psoxide-pgo bind <profile> <target-elf-with-dwarf> [--exact] [--min-bound PERCENT] [--allow-unbound]
       psoxide-pgo layout <link.map> <image.exe> (<words.csv> | --window NAME <words.csv>)... [--overlays MANIFEST] <out.layout>
       psoxide-pgo place <in.layout> <link.map> <image.exe> <linker-script> <out.order>
       psoxide-pgo followed <in.order> <relinked.map>
       psoxide-pgo ram <link.map> [--floor BYTES]";

const MODES: [&str; 17] = [
    "portable", "hottest", "rebind", "bind", "layout", "place", "followed", "collect", "order",
    "apply", "choose", "measure", "ram", "ladder", "stamp", "search", "icache",
];

/// One per-word log `layout` reads, and the window it counts when named (`--window NAME LOG`).
#[derive(Debug, PartialEq)]
struct WindowLog<'a> {
    name: Option<&'a str>,
    path: &'a str,
}

/// What `layout` was given: the link, the logs, the overlay manifest and the output.
#[derive(Debug, PartialEq)]
struct LayoutArgs<'a> {
    map: &'a str,
    exe: &'a str,
    logs: Vec<WindowLog<'a>>,
    overlays: Option<&'a str>,
    out: &'a str,
}

/// `layout MAP EXE (LOG | --window NAME LOG)... [--overlays MANIFEST] OUT`.
fn layout_args<'a>(args: &[&'a str]) -> Result<LayoutArgs<'a>> {
    let mut positional = Vec::new();
    let mut logs = Vec::new();
    let mut overlays = None;
    let mut at = 0;
    while at < args.len() {
        match args[at] {
            "--window" => {
                let (Some(&name), Some(&path)) = (args.get(at + 1), args.get(at + 2)) else {
                    return Err("--window wants NAME LOG".into());
                };
                logs.push(WindowLog {
                    name: Some(name),
                    path,
                });
                at += 3;
            }
            "--overlays" => {
                overlays = Some(*args.get(at + 1).ok_or("--overlays wants a manifest")?);
                at += 2;
            }
            flag if flag.starts_with("--") => {
                return Err(format!("layout: unknown option {flag}").into())
            }
            plain => {
                positional.push(plain);
                at += 1;
            }
        }
    }
    let [map, exe, plain @ .., out] = positional.as_slice() else {
        return Err(format!("usage:\n{USAGE}").into());
    };
    logs.extend(plain.iter().map(|&path| WindowLog { name: None, path }));
    if logs.is_empty() {
        return Err(format!("usage:\n{USAGE}").into());
    }
    if overlays.is_none() && logs.iter().any(|log| log.name.is_some()) {
        return Err("--window names a window of an overlay manifest: give --overlays".into());
    }
    if let (Some(_), Some(log)) = (overlays, logs.iter().find(|log| log.name.is_none())) {
        // A window is named, as in `search`: an unnamed log could have loaded anything.
        return Err(format!(
            "{}: with --overlays every log is `--window NAME LOG`, named by a `window` line",
            log.path
        )
        .into());
    }
    Ok(LayoutArgs {
        map,
        exe,
        logs,
        overlays,
        out,
    })
}

/// A layout profile from one link and per-word logs (`--pc-log-words
/// --pc-line-log`) of replays of its image. With an overlay manifest
/// (overlays.rs), each window's counts in the overlays it loads go to their
/// functions, the overlays' code leaves the resident sections, and the
/// unplaced check sees only the rest.
fn layout_profile(
    map: &Path,
    exe: &Path,
    logs: &[WindowLog<'_>],
    overlays: Option<&Path>,
    out: &Path,
) -> Result<()> {
    let map_text = fs::read_to_string(map)?;
    let (mut sections, code) = layout::placement_map(&map_text);
    let image = layout::Image::parse(&fs::read(exe)?)?;
    let mut counts: HashMap<u32, u64> = HashMap::new();
    let mut attribution = None;
    match overlays {
        None => {
            for log in logs {
                let words = pipeline::read_line_log(Path::new(log.path))?;
                code.check(log.path, &words, None)?;
                for (pc, count) in words {
                    *counts.entry(pc).or_default() += count;
                }
            }
        }
        Some(manifest) => {
            let resolved =
                overlays::Overlays::resolve(overlays::Manifest::read(manifest)?, &map_text)?;
            sections.retain(|section| !resolved.covers(section.start));
            let mut split = overlays::Attribution::default();
            for log in logs {
                let name = log.name.ok_or("--overlays: an unnamed log")?;
                let window = resolved.window(Some(name))?;
                let words = pipeline::read_line_log(Path::new(log.path))?;
                code.check(name, &words, Some(&resolved))?;
                split.add(&window, name, &words);
            }
            counts = std::mem::take(&mut split.resident);
            attribution = Some(split);
        }
    }
    let collected = layout::collect(&sections, &image, &counts);
    let instructions = attribution
        .as_ref()
        .map_or(collected.instructions, |split| split.instructions);
    if let Some(split) = &attribution {
        split.check_stray(layout::MAX_UNPLACED)?;
    }
    layout::check_unplaced(&map_text, &counts, instructions)?;
    fs::write(out, collected.layout.to_text())?;
    println!(
        "functions {}  instructions {}  outside them {}  indirect calls {}",
        collected.layout.functions.len(),
        collected.instructions,
        collected.outside,
        collected.indirect
    );
    if collected.core > 0 {
        println!("in the scene core's window {}", collected.core);
    }
    if let Some(split) = &attribution {
        let per: Vec<String> = split
            .per_overlay()
            .iter()
            .map(|(overlay, count)| format!("{overlay} {count}"))
            .collect();
        println!(
            "in overlays {} (fixed-address code, not laid out){}{}",
            split.in_overlays(),
            if per.is_empty() { "" } else { ": " },
            per.join(", ")
        );
    }
    Ok(())
}

/// The ordering file a layout profile gives one link.
fn place_order(
    layout_path: &Path,
    map: &Path,
    exe: &Path,
    script: &Path,
    out: &Path,
) -> Result<()> {
    let profile = layout::Layout::parse(&fs::read_to_string(layout_path)?)?;
    let sections = layout::placement_sections(&fs::read_to_string(map)?);
    let image = layout::Image::parse(&fs::read(exe)?)?;
    let bound = layout::bind(&profile, &sections, &image);
    println!("{}", bound.coverage);
    bound.coverage.gate()?;
    let fixed = layout::fixed_patterns(&fs::read_to_string(script)?);
    let placement = match &profile.placement {
        Some(recorded) => {
            let placement = layout::recorded_order(recorded, &sections, &image, &fixed)?;
            println!(
                "recorded placement: {} sections listed as `search` placed them",
                placement.order.len()
            );
            placement
        }
        None => {
            let placement = layout::place(&sections, &image, &bound, &fixed);
            println!(
                "placed {}  gap {} B  predicted refills {:.0} -> {:.0}",
                placement.placed.len(),
                placement.gap,
                placement.before,
                placement.after
            );
            placement
        }
    };
    fs::write(out, layout::order_file(&sections, &placement))?;
    // Where the model put each placed function, for `followed` to check the relink against.
    let mut placed = String::new();
    for &(index, address) in &placement.placed {
        if let Some(symbol) = &sections[index].symbol {
            let _ = writeln!(placed, "{address:08x} {symbol}");
        }
    }
    fs::write(placed_path(out), placed)?;
    Ok(())
}

/// The sidecar `place` writes next to an ordering file: `address symbol` per
/// placed function.
fn placed_path(order: &Path) -> PathBuf {
    let mut name = order.as_os_str().to_owned();
    name.push(".placed");
    PathBuf::from(name)
}

/// Prove a relink followed the ordering file `place` wrote (ld.lld drops a
/// name it cannot find without a word, and a guest without the build.rs hook
/// links as before), and report how many placed functions start where the
/// model put them.
fn followed(order_path: &Path, map: &Path) -> Result<()> {
    let order = fs::read_to_string(order_path)?;
    let placed = fs::read_to_string(placed_path(order_path))?
        .lines()
        .map(|line| {
            let (address, symbol) = line
                .split_once(' ')
                .ok_or_else(|| format!("bad placed line {line:?}"))?;
            Ok((symbol.to_string(), u32::from_str_radix(address, 16)?))
        })
        .collect::<Result<Vec<(String, u32)>>>()?;
    let followed = layout::check_order(
        &order,
        &placed,
        &layout::placement_sections(&fs::read_to_string(map)?),
    )?;
    println!(
        "followed: all {} ordered functions in order; {} of the {} placed start where the model \
         put them",
        followed.listed,
        placed.len() - followed.drifted,
        placed.len()
    );
    Ok(())
}

/// Print a link's free RAM; below `floor`, fail, so a game driving its own
/// PGO builds can step its inlining down (as `apply --ram-fallback` does).
fn ram_report(map: &Path, floor: Option<u32>) -> Result<()> {
    let text = fs::read_to_string(map)?;
    let free = ram::required_free(&text, map)?;
    println!("free {free} B");
    match floor {
        Some(floor) if !ram::fits(free, floor) => Err(format!(
            "{} leaves {free} B of RAM free, under the {floor} B floor",
            map.display()
        )
        .into()),
        _ => Ok(()),
    }
}

fn main() -> ExitCode {
    if env::var_os(pipeline::AS_RUSTC_VAR).is_some_and(|value| !value.is_empty()) {
        return rustc_wrap::main();
    }
    let args: Vec<String> = env::args().skip(1).collect();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match words.as_slice() {
        ["stamp", profile, "--elf", elf, flags @ ..] => {
            let flags: Vec<String> = flags.iter().map(ToString::to_string).collect();
            stamp_elf(Path::new(profile), Path::new(elf), &flags)
        }
        [mode @ ("collect" | "order" | "apply" | "choose" | "measure" | "ladder" | "stamp"), ..] => {
            pipeline::main(mode, &args[1..])
        }
        ["followed", order, map] => followed(Path::new(order), Path::new(map)),
        [mode @ ("search" | "icache"), ..] => search::main(mode, &args[1..]),
        ["ram", map] => ram_report(Path::new(map), None),
        ["ram", map, "--floor", floor] => match floor.parse() {
            Ok(floor) => ram_report(Path::new(map), Some(floor)),
            Err(_) => Err(format!("--floor wants a byte count, not {floor:?}").into()),
        },
        ["portable", input, output] => portable(Path::new(input), Path::new(output)),
        ["hottest", input, output, flags @ ..] => {
            let flags: Vec<String> = flags.iter().map(ToString::to_string).collect();
            hottest(Path::new(input), Path::new(output), &flags)
        }
        ["rebind", input, elf, output, ..] => rebind_with_flags(
            Path::new(input),
            Path::new(elf),
            Path::new(output),
            &args[4..],
        ),
        ["bind", input, elf, ..] => bind_check(Path::new(input), Path::new(elf), &args[3..]),
        ["layout", rest @ ..] if rest.iter().any(|arg| arg.starts_with("--")) => layout_args(rest)
            .and_then(|parsed| {
                layout_profile(
                    Path::new(parsed.map),
                    Path::new(parsed.exe),
                    &parsed.logs,
                    parsed.overlays.map(Path::new),
                    Path::new(parsed.out),
                )
            }),
        ["layout", map, exe, logs @ .., output] if !logs.is_empty() => {
            let logs: Vec<WindowLog<'_>> = logs
                .iter()
                .map(|&path| WindowLog { name: None, path })
                .collect();
            layout_profile(
                Path::new(map),
                Path::new(exe),
                &logs,
                None,
                Path::new(output),
            )
        }
        ["place", input, map, exe, script, output] => place_order(
            Path::new(input),
            Path::new(map),
            Path::new(exe),
            Path::new(script),
            Path::new(output),
        ),
        [elf, pcs @ .., output] if !pcs.is_empty() && !MODES.contains(elf) => {
            let pcs: Vec<PathBuf> = pcs.iter().map(PathBuf::from).collect();
            convert(Path::new(elf), &pcs, Path::new(output))
        }
        _ => {
            eprintln!("{USAGE}\n{}\n{}", pipeline::USAGE, search::USAGE);
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("psoxide-pgo: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_takes_named_windows_and_an_overlay_manifest() {
        let parsed = layout_args(&[
            "m.map",
            "e.exe",
            "--window",
            "level1",
            "a.csv",
            "--window",
            "title",
            "b.csv",
            "--overlays",
            "o.txt",
            "out",
        ])
        .unwrap();
        assert_eq!(
            parsed,
            LayoutArgs {
                map: "m.map",
                exe: "e.exe",
                logs: vec![
                    WindowLog {
                        name: Some("level1"),
                        path: "a.csv"
                    },
                    WindowLog {
                        name: Some("title"),
                        path: "b.csv"
                    },
                ],
                overlays: Some("o.txt"),
                out: "out",
            }
        );
        let refused = |args: &[&str]| layout_args(args).unwrap_err().to_string();
        assert!(refused(&["m", "e", "--window", "w", "a.csv", "out"]).contains("--overlays"));
        assert!(refused(&["m", "e", "--overlays", "o.txt", "out"]).contains("usage"));
        assert!(refused(&["m", "e", "a.csv", "out", "--window", "w"]).contains("NAME LOG"));
        assert!(refused(&[
            "m",
            "e",
            "--window",
            "w",
            "a.csv",
            "b.csv",
            "--overlays",
            "o",
            "out"
        ])
        .contains("b.csv: with --overlays"));
        assert!(refused(&["m", "e", "a.csv", "--rounds", "3", "out"]).contains("unknown option"));
    }

    #[test]
    fn duplication_factor_decodes_the_second_component() {
        // No duplication component: factor 1.
        assert_eq!(duplication_factor(0), 1);
        assert_eq!(duplication_factor(3 << 1), 1);
        // Base 3 (seven bits, low bit 0), then duplication factor 4.
        assert_eq!(duplication_factor((4 << 1 << 7) | (3 << 1)), 4);
        // No base (low bit 1), then duplication factor 2.
        assert_eq!(duplication_factor((2 << 1 << 1) | 1), 2);
        assert_eq!(base_discriminator((4 << 1 << 7) | (3 << 1)), 3);
    }

    #[test]
    fn base_discriminator_decodes_the_prefix_encoding() {
        assert_eq!(base_discriminator(0), 0);
        assert_eq!(base_discriminator(1), 0); // odd: no base component
        assert_eq!(base_discriminator(3 << 1), 3);
        // Bases above 0x1f: low five bits, a flag, then the rest.
        let encoded = ((0x25 & 0xfe0) << 1) | (0x25 & 0x1f) | 0x20;
        assert_eq!(base_discriminator(encoded << 1), 0x25);
    }

    // Symbols from the same guest built in two checkouts: only the crate
    // disambiguators differ.
    const STEP_A: &str = "_RNvCs17CBFHtzUmz_9hello_gte11step_entity";
    const STEP_B: &str = "_RNvCskfeMIapBdWl_9hello_gte11step_entity";
    const NEXT_A: &str = "_RNvXs4_NtNtCs9xyZLwYLJOW_4core4iter5rangeINtNtNtB9_3ops5range5RangejENtNtNtB7_6traits8iterator8Iterator4nextCs17CBFHtzUmz_9hello_gte";
    const NEXT_B: &str = "_RNvXs4_NtNtCs9xyZLwYLJOW_4core4iter5rangeINtNtNtB9_3ops5range5RangejENtNtNtB7_6traits8iterator8Iterator4nextCskfeMIapBdWl_9hello_gte";
    const NEXT: &str =
        "<core::ops::range::Range<usize> as core::iter::traits::iterator::Iterator>::next";

    #[test]
    fn portable_names_drop_crate_disambiguators() {
        assert_eq!(portable_name(STEP_A), "hello_gte::step_entity");
        assert_eq!(portable_name(STEP_A), portable_name(STEP_B));
        assert_eq!(portable_name("main"), "main");
        // Already portable: unchanged.
        assert_eq!(
            portable_name("hello_gte::step_entity"),
            "hello_gte::step_entity"
        );
    }

    #[test]
    fn portable_names_keep_the_instantiating_crate() {
        assert_eq!(portable_name(NEXT_A), format!("{NEXT} @hello_gte"));
        assert_eq!(portable_name(NEXT_A), portable_name(NEXT_B));
        // The same instance copied into another crate stays distinct.
        let in_gpu = NEXT_A.replace("Cs17CBFHtzUmz_9hello_gte", "Cs17CBFHtzUmz_7psx_gpu");
        assert_eq!(portable_name(&in_gpu), format!("{NEXT} @psx_gpu"));
        // Instantiating crate given as a back-reference (`B3_`).
        assert_eq!(
            portable_name("_RNCNvCsb9SZb48y33G_6hl_psx25classic_native_patch_masks0_0B3_"),
            "hl_psx::classic_native_patch_mask::{closure#2} @hl_psx"
        );
    }

    #[test]
    fn a_rename_follows_a_function_that_moved_between_modules() {
        let profile = "psx_asset::read_u32:10:1\n 1: 10\nhl::play:5:0\n 2: psx_asset::read_u32:4\n  1: 4\n 3: 1\n";
        let renames = [(
            "psx_asset::read_u32".to_string(),
            "psx_asset::le::read_u32".to_string(),
        )];
        let moved = apply_renames(profile, &renames).expect("rename");
        assert_eq!(
            moved,
            "psx_asset::le::read_u32:10:1\n 1: 10\nhl::play:5:0\n 2: psx_asset::le::read_u32:4\n  1: 4\n 3: 1\n"
        );
        assert_eq!(apply_renames(profile, &[]).expect("none"), profile);
        let flags: Vec<String> = [
            "--allow-unbound",
            "--rename",
            "a::b=c::b",
            "--min-bound",
            "90",
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        let (pairs, rest) = take_renames(&flags).expect("flags");
        assert_eq!(pairs, [("a::b".to_string(), "c::b".to_string())]);
        assert_eq!(rest, ["--allow-unbound", "--min-bound", "90"]);
        assert!(take_renames(&["--rename".to_string(), "nope".to_string()]).is_err());
    }

    #[test]
    fn profiles_rename_through_portable_names_and_back() {
        let profile = format!("{STEP_A}:10:1\n 6.1: {NEXT_A}:7\n  1: 7\n 7: 3\nmain:1:0\n 1: 1\n");
        let portable = rename_profile(&profile, |name| Ok(portable_name(name).into_owned()))
            .expect("portable");
        assert_eq!(
            portable,
            format!(
                "hello_gte::step_entity:10:1\n 6.1: {NEXT} @hello_gte:7\n  1: 7\n 7: 3\nmain:1:0\n 1: 1\n"
            )
        );
        let targets: HashMap<String, &str> = [STEP_B, NEXT_B]
            .into_iter()
            .map(|symbol| (portable_name(symbol).into_owned(), symbol))
            .collect();
        let rebound = rename_profile(&portable, |name| {
            Ok(targets.get(name).map_or(name, |symbol| symbol).to_string())
        })
        .expect("rebind");
        assert_eq!(
            rebound,
            profile.replace(STEP_A, STEP_B).replace(NEXT_A, NEXT_B)
        );
    }

    #[test]
    fn comment_lines_survive_renaming() {
        let profile = format!("# psoxide-pgo features: a,b\n{STEP_A}:1:0\n 1: 1\n");
        let portable = rename_profile(&profile, |name| Ok(portable_name(name).into_owned()))
            .expect("portable");
        assert_eq!(
            portable,
            "# psoxide-pgo features: a,b\nhello_gte::step_entity:1:0\n 1: 1\n"
        );
    }

    #[test]
    fn two_records_with_one_portable_name_are_refused() {
        let profile = format!("{STEP_A}:1:0\n 1: 1\n{STEP_B}:1:0\n 1: 1\n");
        assert!(rename_profile(&profile, |name| Ok(portable_name(name).into_owned())).is_err());
    }

    #[test]
    fn a_function_head_is_covered_by_its_own_sequence() {
        // Sequence one covers 0x100..0x110 and ends where sequence two,
        // the next function, begins; both rows sit at 0x110.
        let mut rows = vec![
            (0x110, 7, 0, false),
            (0x120, 0, 0, true),
            (0x100, 3, 0, false),
            (0x110, 0, 0, true),
        ];
        sort_rows(&mut rows);
        assert_eq!(row_at(&rows, 0x10c).map(|row| row.1), Some(3));
        assert_eq!(row_at(&rows, 0x110).map(|row| row.1), Some(7));
        assert_eq!(row_at(&rows, 0x11c).map(|row| row.1), Some(7));
        assert_eq!(row_at(&rows, 0x120), None);
        assert_eq!(row_at(&rows, 0xfc), None);
    }

    #[test]
    fn unmapped_samples_are_split_by_cause() {
        let symbols = [(0x100, 0x20, "memcpy"), (0x200, 0x40, "HAZARD_TRAMPOLINES")];
        let mut unmapped = Unmapped::default();
        unmapped.add(true, &symbols, 0x104, 5);
        unmapped.add(false, &symbols, 0x104, 7);
        unmapped.add(false, &symbols, 0x11c, 1);
        unmapped.add(false, &symbols, 0x120, 2);
        unmapped.add(false, &symbols, 0x230, 3);
        assert_eq!(unmapped.total(), 18);
        assert_eq!(
            unmapped.to_string(),
            "line 0 5 (memcpy 5)  no DWARF 11 (memcpy 8, HAZARD_TRAMPOLINES 3)  inlined at no line 0  outside any symbol 2"
        );
    }

    #[test]
    fn code_inlined_at_no_line_has_no_key() {
        let func = Func {
            name: Some("callee".into()),
            line: 10,
            file: None,
        };
        let at = |call_line, ranges, children| Inlined {
            ranges,
            func: func.clone(),
            call_line,
            call_discriminator: 0,
            children,
        };
        // 0x100..0x140 inlined at line 7, and inside it 0x120..0x130 inlined
        // at line 0 (a merged location).
        let tree = vec![at(
            7,
            vec![(0x100, 0x140)],
            vec![at(0, vec![(0x120, 0x130)], vec![])],
        )];
        assert!(!floats(&tree, 0x104));
        assert!(floats(&tree, 0x124));
        assert!(!floats(&tree, 0x130));
        assert!(!floats(&tree, 0x200));
    }

    #[test]
    fn inlined_callsites_nest_one_space_per_level() {
        let mut top = Node::default();
        top.body.insert((2, 0), 10);
        top.calls
            .entry((5, 1, "callee".into()))
            .or_default()
            .body
            .insert((1, 0), 7);
        let mut out = String::new();
        top.emit(1, &mut out);
        assert_eq!(top.total(), 17);
        assert_eq!(out, " 2: 10\n 5.1: callee:7\n  1: 7\n");
    }

    /// Every spelling of one function in builds whose crates hash differently must give one
    /// key, and that key must be the one a committed profile holds. The spellings are
    /// symbols of the SDK's own crates and of `core`, as three real builds named them (the
    /// hashes differ in digits and in length), with the forms rustc v0 has: plain and
    /// nested paths, inherent and trait impls (impl disambiguators, back-references),
    /// closures, generic instances with the instantiating crate given as a back-reference
    /// or spelled out, and const generics.
    #[test]
    fn one_function_has_one_key_whatever_the_crate_hashes() {
        let forms: [(&[&str], &str); 8] = [
            (
                &[
                    "_RNvNtCsakW6tY9fQm5_11psx_goldsrc12chunk_stream14report_sectors",
                    "_RNvNtCsc8FXrSERXDU_11psx_goldsrc12chunk_stream14report_sectors",
                    "_RNvNtCs1_11psx_goldsrc12chunk_stream14report_sectors",
                ],
                "psx_goldsrc::chunk_stream::report_sectors",
            ),
            (
                &[
                    "_RNvMNtCsakW6tY9fQm5_11psx_goldsrc12affine_edgesNtB2_10EdgePolicy11begin_frame",
                    "_RNvMNtCslVZixn0QU4y_11psx_goldsrc12affine_edgesNtB2_10EdgePolicy11begin_frame",
                ],
                "<psx_goldsrc::affine_edges::EdgePolicy>::begin_frame",
            ),
            (
                &[
                    "_RNvXNtCsakW6tY9fQm5_11psx_goldsrc12chunk_streamNtNtNtCscgyhKdNuKvv_6psx_io2cd6reader12SectorReaderNtB2_11ChunkReader10start_read",
                    "_RNvXNtCsc8FXrSERXDU_11psx_goldsrc12chunk_streamNtNtNtCs3_6psx_io2cd6reader12SectorReaderNtB2_11ChunkReader10start_read",
                ],
                "<psx_io::cd::reader::SectorReader as psx_goldsrc::chunk_stream::ChunkReader>::start_read",
            ),
            (
                &[
                    "_RNvXs0_NtCs6HN5p3ZHQ13_6psx_rt5cacheNtB5_5HwBusNtB5_3Bus11irq_restore",
                    "_RNvXs0_NtCs4_6psx_rt5cacheNtB5_5HwBusNtB5_3Bus11irq_restore",
                ],
                "<psx_rt::cache::HwBus as psx_rt::cache::Bus>::irq_restore",
            ),
            (
                &[
                    "_RNCNvNtCsakW6tY9fQm5_11psx_goldsrc6render10guard_clip0B5_",
                    "_RNCNvNtCsc8FXrSERXDU_11psx_goldsrc6render10guard_clip0B5_",
                ],
                "psx_goldsrc::render::guard_clip::{closure#0} @psx_goldsrc",
            ),
            (
                &[
                    "_RINvNtCsbh2AbiOuVML_7psx_gpu3gpu4drawNtNtB4_4prim8FillRectEB4_",
                    "_RINvNtCs1_7psx_gpu3gpu4drawNtNtB4_4prim8FillRectEB4_",
                ],
                "psx_gpu::gpu::draw::<psx_gpu::prim::FillRect> @psx_gpu",
            ),
            (
                &[
                    "_RINvCsaFmROvEVfWL_7psx_pad10poll_stateNtNtCscgyhKdNuKvv_6psx_io6periph14ControllerPortECs2RILYqUnlV4_10psx_engine",
                    "_RINvCs2_7psx_pad10poll_stateNtNtCs7_6psx_io6periph14ControllerPortECs7_10psx_engine",
                ],
                "psx_pad::poll_state::<psx_io::periph::ControllerPort> @psx_engine",
            ),
            (
                &[
                    "_RINvMs_NtCs5hzxbyFmMX7_7psx_gpu5frameINtB5_7OtFrameKj1_E3addNtNtB7_4prim8RectFlatECs2RILYqUnlV4_10psx_engine",
                    "_RINvMs_NtCs9_7psx_gpu5frameINtB5_7OtFrameKj1_E3addNtNtB7_4prim8RectFlatECs1_10psx_engine",
                ],
                "<psx_gpu::frame::OtFrame<1>>::add::<psx_gpu::prim::RectFlat> @psx_engine",
            ),
        ];
        for (spellings, key) in forms {
            for spelling in spellings {
                assert_eq!(portable_name(spelling), key, "{spelling}");
            }
        }
    }

    #[test]
    fn a_generic_instance_in_another_crate_is_another_key() {
        let in_pad =
            "_RINvCs2_7psx_pad10poll_stateNtNtCs7_6psx_io6periph14ControllerPortECs3_7psx_pad";
        let in_engine =
            "_RINvCs2_7psx_pad10poll_stateNtNtCs7_6psx_io6periph14ControllerPortECs3_10psx_engine";
        assert_eq!(
            portable_name(in_pad),
            "psx_pad::poll_state::<psx_io::periph::ControllerPort> @psx_pad"
        );
        assert_eq!(
            portable_name(in_engine),
            "psx_pad::poll_state::<psx_io::periph::ControllerPort> @psx_engine"
        );
    }

    #[test]
    fn legacy_names_lose_their_hash_and_statics_keep_their_suffix() {
        let legacy = "_ZN4core3fmt5Write9write_fmt17h0123456789abcdefE";
        let other = "_ZN4core3fmt5Write9write_fmt17hfedcba9876543210E";
        assert_eq!(portable_name(legacy), "core::fmt::Write::write_fmt");
        assert_eq!(portable_name(legacy), portable_name(other));
        // A linker suffix after the symbol (ThinLTO promotion) is not part of the name.
        assert_eq!(
            portable_name("_RNvNtCs1_6psx_rt3tty5print.llvm.12345"),
            portable_name("_RNvNtCs2_6psx_rt3tty5print")
        );
    }

    #[test]
    fn same_named_items_of_one_scope_share_a_key_and_are_never_merged() {
        // `s_` is the item's own disambiguator (two `do_panic` in one scope); the portable
        // path drops it, so both map to one key and the tool binds neither.
        let first = "_RNvNvNtNtCs1_4core5slice5index16slice_index_fail8do_panic";
        let second = "_RNvNvNtNtCs1_4core5slice5index16slice_index_fails_8do_panic";
        assert_eq!(portable_name(first), portable_name(second));
        let mut available = bind::Available::default();
        available.add(first);
        available.add(second);
        assert_eq!(
            available.collisions(),
            ["core::slice::index::slice_index_fail::do_panic"]
        );
        assert_eq!(available.resolve(first), bind::Lookup::Ambiguous);
        // Writing a portable profile that would merge two records is an error.
        let profile = format!("{first}:5:1\n 1: 5\n{second}:7:1\n 1: 7\n");
        let error = rename_profile(&profile, |name| Ok(portable_name(name).into_owned()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("both become"), "{error}");
    }

    /// The (printed name, key) pairs the emulator repository's `stall-tools` joins functions
    /// by (`KEY_VECTORS` in its `functions.rs`, copied verbatim; that tool has no demangler and
    /// cannot depend on this repository). Here each key must also be what this tool gives the
    /// mangled spelling of the same name, and a name that is already a key must pass through.
    #[test]
    fn the_stall_tools_keys_are_the_portable_names_of_the_mangled_spellings() {
        let mangled: [(&str, &str); 2] = [
            ("_ZN4core3fmt5write17h0123456789abcdefE", "core::fmt::write"),
            (
                "_ZN53_$LT$core..fmt..Error$u20$as$u20$core..fmt..Debug$GT$3fmt17h0123456789abcdefE",
                "<core::fmt::Error as core::fmt::Debug>::fmt",
            ),
        ];
        for (symbol, key) in mangled {
            assert_eq!(portable_name(symbol), key, "{symbol}");
        }
        for key in [
            "core::fmt::write",
            "<[u8]>::len",
            "psx_gpu::gpu::draw::<psx_gpu::prim::FillRect>",
            "<T>::beta::<closure#0, U>",
        ] {
            assert_eq!(portable_name(key), key);
        }
    }

    #[test]
    fn stamp_elf_takes_only_an_optional_crate_directory() {
        let error = stamp_elf(
            Path::new("p.prof"),
            Path::new("t.elf"),
            &["--profile".to_string(), "x".to_string()],
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("unknown arguments"), "{error}");
    }
}
