//! RAM accounting of a linked guest, read from its lld link map: the free RAM
//! a game keeps, per output section (`.text`, `.data` with the read-only data,
//! `.bss`), per crate, per module and the largest symbols. The overlay images
//! (including `.overlay.*` and `.mod_*` output sections) are listed
//! apart because they do not occupy the image.
//!
//! Free RAM is the heap the linker leaves after all reservations, including
//! any module pool below the stack.

use crate::map::{is_overlay, is_overlay_host, LinkMap, Section};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// The SDK's own stack reserve, used when a map names none.
pub const SDK_STACK_RESERVE: u32 = 0x8000;

/// How many of the largest symbols each section lists.
const TOP: usize = 30;

/// Which output section an input section was placed in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Kind {
    /// `.text`.
    Text,
    /// `.data`, which holds the read-only data too.
    Data,
    /// `.bss`.
    Bss,
    /// A shared RAM buffer which hosts overlays.
    OverlayHost,
    /// An overlay or loadable module.
    Overlay,
}

impl Kind {
    const ALL: [Kind; 5] = [
        Kind::Text,
        Kind::Data,
        Kind::Bss,
        Kind::OverlayHost,
        Kind::Overlay,
    ];

    fn of(out: &str) -> Option<Kind> {
        match out {
            ".text" => Some(Kind::Text),
            ".data" => Some(Kind::Data),
            ".bss" => Some(Kind::Bss),
            name if is_overlay_host(name) => Some(Kind::OverlayHost),
            name if is_overlay(name) => Some(Kind::Overlay),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Kind::Text => ".text (code)",
            Kind::Data => ".data (data + rodata)",
            Kind::Bss => ".bss (zeroed statics)",
            Kind::OverlayHost => "shared overlay buffers (RAM inputs)",
            Kind::Overlay => ".overlay (disc-resident code, not in the image)",
        }
    }

    fn short(self) -> &'static str {
        match self {
            Kind::Text => "text",
            Kind::Data => "data",
            Kind::Bss => "bss",
            Kind::OverlayHost => "overlay_host",
            Kind::Overlay => "overlay",
        }
    }
}

/// One input section placed in the image.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Item {
    /// The output section it was placed in.
    pub kind: Kind,
    /// Its size in bytes.
    pub size: u32,
    /// Crate the object file belongs to (`game_name`, `psx_gpu`, ...).
    pub krate: String,
    /// Demangled symbol when the map names one, else the input section name.
    pub name: String,
}

/// The sections of a link map as [`Item`]s, plus the figures the headline needs.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct Ram {
    /// Every placed input section of a known output section.
    pub items: Vec<Item>,
    /// Size of the `.text` output section, padding included.
    pub text_total: u32,
    /// Size of the `.data` output section.
    pub data_total: u32,
    /// Size of the `.bss` output section.
    pub bss_total: u32,
    /// Reserved overlay host bytes including internal padding.
    pub overlay_host: u64,
    /// First byte available after the image.
    pub heap_start: Option<u32>,
    /// Exclusive heap limit after the module pool and stack reservations.
    pub heap_end: Option<u32>,
    /// Bytes between `__heap_start` and `__heap_end`.
    pub free: Option<u32>,
    /// `STACK_RESERVE` from the map.
    pub stack_reserve: Option<u32>,
    /// Initial stack pointer from the link.
    pub stack_init: Option<u32>,
}

impl Ram {
    /// Signed bytes left, including deficits in a map emitted by a failed link.
    #[must_use]
    pub fn headroom(&self) -> Option<i64> {
        Some(i64::from(self.heap_end?) - i64::from(self.heap_start?))
    }
}

/// The crate an object file belongs to: `deps/game-<hash>.rcgu.o` is `game`,
/// `deps/libpsx_gpu-<hash>.rlib(member)` is `psx_gpu`.
fn crate_of(object: &str) -> String {
    let path = object.split(":(").next().unwrap_or(object);
    let file = path.rsplit('/').next().unwrap_or(path);
    let file = file.split('(').next().unwrap_or(file);
    let file = file.strip_prefix("lib").unwrap_or(file);
    file.split(['-', '.']).next().unwrap_or(file).to_string()
}

/// The name the map gives an input section: the first symbol under it that is
/// as large as the section and is not a script assignment, else the section name.
fn item_name(sec: &Section) -> String {
    sec.syms
        .iter()
        .find(|sym| {
            sym.size == sec.size
                && !sym.name.starts_with('.')
                && !sym.name.contains(" = ")
                && !sym.name.starts_with("PROVIDE")
        })
        .map_or_else(|| sec.name.clone(), |sym| sym.name.clone())
}

/// Read a map: placed input sections by output section, the section totals,
/// the stack reserve and the free RAM.
#[must_use]
pub fn read(map: &LinkMap) -> Ram {
    let mut ram = Ram::default();
    // A linker script can split one resident class across several output
    // sections with the same name (for example, a page-aligned race loop).
    for out in &map.outputs {
        match out.name.as_str() {
            ".text" => ram.text_total += out.size,
            ".data" => ram.data_total += out.size,
            ".bss" => ram.bss_total += out.size,
            _ => {}
        }
    }
    for sec in &map.sections {
        let Some(kind) = Kind::of(&sec.out) else {
            continue;
        };
        if sec.size == 0 {
            continue;
        }
        ram.items.push(Item {
            kind,
            size: sec.size,
            krate: crate_of(&sec.object),
            name: item_name(sec),
        });
    }
    ram.overlay_host = map.overlay_host_bytes();
    ram.heap_start = map.script_value("__heap_start");
    ram.heap_end = map.heap_end();
    ram.stack_init = map.stack_init().ok();
    ram.stack_reserve = map.stack_reserve();
    ram.free = map.heap_free();
    ram
}

/// A symbol name without the leading `<`, `& ` and `&mut ` of an impl path.
fn bare(name: &str) -> &str {
    let name = name.trim_start_matches('<');
    let name = name.strip_prefix("& ").unwrap_or(name);
    name.strip_prefix("&mut ").unwrap_or(name)
}

/// The module a symbol sits in: `game::entity::Scene::update` is
/// `game::entity`, a function directly under its crate is `game (root)`. The
/// link is fat-LTO, so the symbol path (not the object file) tells which
/// crate the code came from.
fn module_of(item: &Item) -> String {
    if item.name.starts_with('.') {
        return format!("{} (unnamed)", item.krate);
    }
    let parts: Vec<&str> = bare(&item.name).split("::").collect();
    match parts.len() {
        0 | 1 => item.krate.clone(),
        2 => format!("{} (root)", parts[0]),
        _ => format!("{}::{}", parts[0], parts[1]),
    }
}

/// The crate a symbol belongs to for the "by crate" table: the first path
/// segment when the map names the symbol, else the object file's crate.
fn origin_of(item: &Item) -> String {
    if item.name.starts_with('.') {
        return format!("{} (unnamed)", item.krate);
    }
    let name = bare(&item.name);
    match name.split("::").next() {
        Some(first) if name.contains("::") => first.to_string(),
        _ => item.krate.clone(),
    }
}

fn kb(bytes: u32) -> String {
    format!("{}.{} KB", bytes / 1024, (bytes % 1024) * 10 / 1024)
}

fn table(out: &mut String, title: &str, rows: BTreeMap<String, u32>, limit: usize) {
    let mut rows: Vec<(String, u32)> = rows.into_iter().collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let _ = writeln!(out, "  {title}");
    for (name, bytes) in rows.iter().take(limit) {
        let _ = writeln!(out, "    {bytes:>8}  {name}");
    }
    if rows.len() > limit {
        let rest: u32 = rows.iter().skip(limit).map(|row| row.1).sum();
        let _ = writeln!(out, "    {rest:>8}  ({} more)", rows.len() - limit);
    }
}

/// The full report. The first line is the number a budget gate reads.
#[must_use]
pub fn report(ram: &Ram) -> String {
    let mut out = String::new();
    let free = ram.free.unwrap_or(0);
    let _ = writeln!(
        out,
        "heap region {free} B (link time: __heap_end - __heap_start)"
    );
    let _ = writeln!(
        out,
        "stack reserve {} B (the link script's STACK_RESERVE)",
        ram.stack_reserve.unwrap_or(SDK_STACK_RESERVE)
    );
    let image = ram.text_total + ram.data_total + ram.bss_total;
    let _ = writeln!(
        out,
        "image {} B = .text {} + .data {} + .bss {}; RAM region {} B for the image, {} B free ({})",
        image,
        ram.text_total,
        ram.data_total,
        ram.bss_total,
        image + free,
        free,
        kb(free)
    );
    if ram.overlay_host != 0 {
        let _ = writeln!(
            out,
            "shared overlay RAM {} B outside image totals",
            ram.overlay_host
        );
    }
    for kind in Kind::ALL {
        if kind == Kind::OverlayHost && ram.overlay_host == 0 {
            continue;
        }
        let items: Vec<&Item> = ram.items.iter().filter(|i| i.kind == kind).collect();
        let total: u32 = items.iter().map(|i| i.size).sum();
        let _ = writeln!(
            out,
            "\n{} {} B ({}), {} items",
            kind.label(),
            total,
            kb(total),
            items.len()
        );
        let mut by_crate = BTreeMap::new();
        let mut by_module = BTreeMap::new();
        let mut by_symbol = BTreeMap::new();
        for item in &items {
            *by_crate.entry(origin_of(item)).or_insert(0) += item.size;
            *by_module.entry(module_of(item)).or_insert(0) += item.size;
            *by_symbol
                .entry(format!("{} [{}]", item.name, item.krate))
                .or_insert(0) += item.size;
        }
        table(&mut out, "by crate", by_crate, 12);
        table(&mut out, "by module", by_module, 24);
        table(&mut out, "largest symbols", by_symbol, TOP);
    }
    out
}

/// Machine-readable link-time accounting. Output section totals already
/// include the placed inputs. Owner totals and largest symbols describe the
/// same inputs and never add to the resident total.
#[must_use]
pub fn json_report(ram: &Ram) -> Value {
    let resident = u64::from(ram.text_total) + u64::from(ram.data_total) + u64::from(ram.bss_total);
    let stack_bottom = ram
        .stack_init
        .zip(ram.stack_reserve)
        .and_then(|(top, reserve)| top.checked_sub(reserve));
    let pool = stack_bottom
        .zip(ram.heap_end)
        .and_then(|(bottom, end)| bottom.checked_sub(end));
    let mut owners = BTreeMap::<String, u64>::new();
    let mut placed = Vec::new();
    for item in &ram.items {
        if !matches!(item.kind, Kind::Overlay | Kind::OverlayHost) {
            *owners.entry(origin_of(item)).or_default() += u64::from(item.size);
            placed.push(item);
        }
    }
    let attributed = owners.values().sum::<u64>();
    placed.sort_by(|a, b| b.size.cmp(&a.size).then(a.name.cmp(&b.name)));
    let largest: Vec<Value> = placed
        .into_iter()
        .take(TOP)
        .map(|item| {
            json!({
                "section": item.kind.short(),
                "bytes": item.size,
                "name": item.name,
                "owner": origin_of(item),
                "module": module_of(item),
            })
        })
        .collect();
    json!({
        "schema": 1,
        "resident": {
            "text": ram.text_total,
            "data": ram.data_total,
            "bss": ram.bss_total,
            "total": resident,
            "unattributed": resident.checked_sub(attributed),
        },
        "heap_start": ram.heap_start,
        "heap_end": ram.heap_end,
        "headroom": ram.headroom(),
        "heap_free": ram.headroom().and_then(|n| u32::try_from(n).ok()),
        "pool_reserved": pool,
        "overlay_host": ram.overlay_host,
        "stack_init": ram.stack_init,
        "stack_reserve": ram.stack_reserve,
        "stack_bottom": stack_bottom,
        "by_owner": owners,
        "largest_symbols": largest,
    })
}

/// Main RAM on every PS1: 2 MB.
pub const RAM_BYTES: u32 = 0x20_0000;

/// One line for the end of every build: code, data, zeroed statics, the
/// stack reserve, a module pool, the heap left and that figure as a share of
/// the 2 MB. The heap left is [`Ram::free`], the same number a floor gate
/// compares, or the deficit when the link overran. Everything comes from the
/// map; the runtime use of the stack and the pools is the program's own
/// report (`psx_rt::watch`).
#[must_use]
pub fn summary(ram: &Ram) -> String {
    let mut out = format!(
        "size: code {} B, data {} B, bss {} B",
        ram.text_total, ram.data_total, ram.bss_total
    );
    if ram.overlay_host != 0 {
        let _ = write!(out, ", overlay buffers {} B", ram.overlay_host);
    }
    let reserve = ram.stack_reserve.unwrap_or(SDK_STACK_RESERVE);
    let _ = write!(out, ", stack reserve {reserve} B");
    let pool = match (ram.stack_init, ram.heap_end) {
        (Some(init), Some(end)) => init.saturating_sub(reserve).saturating_sub(end),
        _ => 0,
    };
    if pool != 0 {
        let _ = write!(out, ", pool {pool} B");
    }
    match ram.headroom() {
        Some(left) if left >= 0 => {
            let tenths = left * 1000 / i64::from(RAM_BYTES);
            let _ = write!(
                out,
                ", heap left {left} B ({}.{}% of 2 MB)",
                tenths / 10,
                tenths % 10
            );
        }
        Some(left) => {
            let _ = write!(out, ", OVER the RAM budget by {} B", -left);
        }
        None => out.push_str(", heap left unknown (no __heap_start/__heap_end in the map)"),
    }
    out
}

/// Every placed input section, one per line: `kind size crate name`, largest
/// first, tab separated. For diffing two links or finding a symbol the report
/// folded away.
#[must_use]
pub fn items(ram: &Ram) -> String {
    let mut rows: Vec<&Item> = ram.items.iter().collect();
    rows.sort_by(|a, b| b.size.cmp(&a.size).then(a.name.cmp(&b.name)));
    let mut out = String::new();
    for item in rows {
        let _ = writeln!(
            out,
            "{}\t{}\t{}\t{}",
            item.kind.short(),
            item.size,
            item.krate,
            item.name
        );
    }
    out
}

/// Free RAM of a link map's text: the figure `psoxide-size ram` prints and every
/// gate compares with a floor. `None` when the link map does not specify a
/// usable heap range.
#[must_use]
pub fn free_ram(map_text: &str) -> Option<u32> {
    crate::map::parse(map_text).heap_free()
}

/// Whether `free` bytes meet `floor`. One comparison for `psoxide-size ram --floor`
/// and for `psoxide-pgo ladder`'s decision whether a link fits, so the two cannot
/// disagree at the boundary: exactly at the floor fits, one byte under does not.
#[must_use]
pub fn fits(free: u32, floor: u32) -> bool {
    free >= floor
}

/// A budget file: the first number on the first non-comment line is the floor.
#[must_use]
pub fn parse_floor(text: &str) -> Option<u32> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::map::parse;

    const MAP: &str = "\
     VMA      LMA     Size Align Out     In      Symbol
       0        0        0     1 STACK_INIT = RAM_BASE + 0x001FFF00
       0        0        0     1 RAM_BASE = 0x80000000
       0        0        0     1 STACK_RESERVE = 0xD000
80408000 80408000       40     4 .overlay.game_x.text
80408000 80408000       40     4         /r/game/target/deps/game-1.rcgu.o:(.overlay.game_x.text)
80408000 80408000       40     1                 game::monster_code::thing
80010000 80010000      100     4 .text
80010000 80010000       78     4         /r/game/target/deps/game-1.rcgu.o:(.text._start)
80010000 80010000       78     1                 _start
80010078 80010078       88     4         /r/game/target/deps/game-1.rcgu.o:(.text.pose)
80010078 80010078       88     1                 <game_core::entity::Scene>::pose
80010100 80010100       20     4 .data
80010100 80010100       10     4         /r/game/target/deps/game-1.rcgu.o:(.rodata..L__unnamed_3)
80010200 80010200      400     8 .bss
80010200 80010200      300     8         /r/game/target/deps/game-1.rcgu.o:(.bss._RNvCs_4game3BIG)
80010200 80010200      300     1                 game::asset::BIG (.0)
80010600 80010600        0     1         __bss_end = .
80010600 80010600        0     1 __heap_start = .
80010600 80010600        0     1 __heap_end = STACK_INIT - STACK_RESERVE
";

    #[test]
    fn attributes_sections_origins_and_modules() {
        let ram = read(&parse(MAP));
        assert_eq!(ram.text_total, 0x100);
        let sum = |kind| -> u32 {
            ram.items
                .iter()
                .filter(|i| i.kind == kind)
                .map(|i| i.size)
                .sum()
        };
        assert_eq!(sum(Kind::Overlay), 0x40);
        assert_eq!(sum(Kind::Text), 0x78 + 0x88);
        let find = |needle: &str| ram.items.iter().find(|i| i.name.contains(needle)).unwrap();
        let pose = find("pose");
        assert_eq!(origin_of(pose), "game_core");
        assert_eq!(module_of(pose), "game_core::entity");
        assert_eq!(module_of(find("BIG")), "game::asset");
        assert_eq!(module_of(find("unnamed")), "game (unnamed)");
    }

    #[test]
    fn split_text_keeps_both_ranges_and_the_first_ranges_padding() {
        let map = parse(
            "80022410 80022410    18000     4 .text
80022410 80022410    171e8     4         game.o:(.text.race)
8003a410 8003a410    46c54     4 .text
8003a410 8003a410    46c54     4         game.o:(.text.render)
",
        );
        let report = json_report(&read(&map));
        assert_eq!(report["resident"]["text"], 0x18000 + 0x46c54);
        assert_eq!(report["resident"]["unattributed"], 0xe18);
    }

    #[test]
    fn summary_names_every_part_and_the_share_of_ram_left() {
        let line = summary(&read(&parse(MAP)));
        let free = 0x801f_ff00u32 - 0xd000 - 0x8001_0600;
        assert_eq!(
            line,
            format!(
                "size: code 256 B, data 32 B, bss 1024 B, stack reserve 53248 B, heap left {free} B \
                 ({}.{}% of 2 MB)",
                free * 100 / RAM_BYTES,
                free * 1000 / RAM_BYTES % 10
            )
        );
        let over = MAP.replace("80010600", "801f3000");
        assert!(summary(&read(&parse(&over))).ends_with("OVER the RAM budget by 256 B"));
    }

    #[test]
    fn free_follows_the_maps_stack_reserve() {
        let ram = read(&parse(MAP));
        assert_eq!(ram.stack_reserve, Some(0xd000));
        assert_eq!(ram.free, Some(0x801f_ff00 - 0xd000 - 0x8001_0600));
    }

    #[test]
    fn json_counts_each_resident_input_once_and_keeps_padding_separate() {
        let alias = "80010200 80010200      300     1                 game::asset::ALIAS\n";
        let text = MAP.replace(
            "80010600 80010600        0     1         __bss_end",
            &format!("{alias}80010600 80010600        0     1         __bss_end"),
        );
        let report = json_report(&read(&parse(&text)));
        assert_eq!(
            report["resident"],
            json!({
                "text": 0x100, "data": 0x20, "bss": 0x400, "total": 0x520, "unattributed": 0x110,
            })
        );
        assert_eq!(report["by_owner"]["game"], 0x300 + 0x78);
        assert_eq!(report["by_owner"]["game_core"], 0x88);
        assert_eq!(report["largest_symbols"].as_array().unwrap().len(), 4);
        assert_eq!(
            report["largest_symbols"][0]["name"],
            "game::asset::BIG (.0)"
        );
        assert_eq!(report["largest_symbols"][0]["module"], "game::asset");
        assert_eq!(report["pool_reserved"], 0);
    }

    #[test]
    fn json_separates_module_pool_stack_headroom_and_unknowns() {
        let text = MAP
            .replace("STACK_RESERVE = 0xD000", "STACK_RESERVE = 0xc000")
            .replace(
                "__heap_end = STACK_INIT - STACK_RESERVE",
                "__heap_end = POOL_BASE",
            )
            .replace("80010600", "801d7b44");
        let pool = "       0        0        0     1 POOL_BYTES = 0x1b000\n       0        0        0     1 POOL_BASE = STACK_INIT - STACK_RESERVE - POOL_BYTES\n";
        let report = json_report(&read(&parse(&format!("{pool}{text}"))));
        assert_eq!(report["stack_init"], 0x801f_ff00u32);
        assert_eq!(report["stack_reserve"], 0xc000);
        assert_eq!(report["stack_bottom"], 0x801f_3f00u32);
        assert_eq!(report["pool_reserved"], 110592);
        assert_eq!(report["heap_start"], 0x801d_7b44u32);
        assert_eq!(report["heap_end"], 0x801d_8f00u32);
        assert_eq!(report["headroom"], 5052);
        assert_eq!(report["heap_free"], 5052);

        let overflow = format!("{pool}{text}").replace("801d7b44", "801d9000");
        let report = json_report(&read(&parse(&overflow)));
        assert_eq!(report["headroom"], -256);
        assert_eq!(report["heap_free"], Value::Null);

        let report = json_report(&read(&parse(&text)));
        for key in ["headroom", "heap_free", "heap_end", "pool_reserved"] {
            assert_eq!(report.get(key), Some(&Value::Null));
        }
    }

    #[test]
    fn free_ram_reads_a_map_text_and_fits_is_inclusive() {
        let map = "\
     VMA      LMA     Size Align Out     In      Symbol
       0        0        0     1 STACK_INIT = 0x801FFF00
       0        0        0     1 STACK_RESERVE = 0x8000
801f6a84 801f6a84        0     1 __heap_start = .
";
        // Up to the stack's reach, not to the end of the RAM region 256 B higher.
        assert_eq!(free_ram(map), Some(0x801f_7f00 - 0x801f_6a84));
        assert_eq!(free_ram("801f6a84 801f6a84 0 1 __bss_end = .\n"), None);
        assert!(fits(100, 100));
        assert!(!fits(99, 100));
        assert!(fits(0, 0));
    }

    #[test]
    fn floor_file_skips_comments() {
        assert_eq!(parse_floor("# floor\n\n12288  # bytes\n"), Some(12288));
        assert_eq!(parse_floor("# only a comment\n"), None);
    }
}
