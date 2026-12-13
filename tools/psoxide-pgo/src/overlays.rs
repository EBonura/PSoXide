//! Code overlays: code a program loads over memory it also uses for something else, at fixed
//! addresses, a different image on different maps.
//!
//! A program on the SDK's overlay scripts (`sdk/psoxide-overlay.ld`, or an OVERLAY of its own)
//! links every overlay with itself, so its ld.lld map lists each one as an output section at the
//! address it runs at, with its functions as sized symbols. Several overlays share those
//! addresses (that is the point), so one PC means different code in different windows, and the
//! host buffer they run over (`.bss.overlay_host`, a data symbol) holds every one of those PCs.
//! Without help, the layout charges overlay code to that symbol, or to whichever tenant the map
//! lists first.
//!
//! The overlay manifest says which overlays each profiled window ran with. The game's build
//! writes it next to its map:
//!
//! ```text
//! # psoxide-pgo overlays 1
//! # overlay NAME OUTPUT-SECTION...: an overlay of the program, by its output sections in the map
//! overlay kit.a .overlay.kit.a
//! overlay menu .overlay.1
//! # window NAME OVERLAY...: the overlays loaded through a profiled window (none: a bare name)
//! window level2 kit.a
//! window level1
//! ```
//!
//! With it, `layout` attributes each window's samples in a loaded overlay to that overlay's
//! functions, and the unplaced check sees only what is left. `search` and `icache` keep the
//! overlays' code out of what a layout can move and replay it at the addresses it ran at, so the
//! resident placement is scored against it: a fixed-address occupant of the cache in the windows
//! that load it. A sample in a declared overlay its window does not load is stray (the manifest
//! is wrong for that window) and refused like unplaced code. A window spanning loads must declare all executed overlays
//! and their address ranges must be disjoint across the whole window. A run without a manifest reads exactly as before.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use crate::Result;

/// First line of an overlay manifest.
pub const MAGIC: &str = "# psoxide-pgo overlays 1";

/// One `overlay` line: a name and the output sections the overlay is linked as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Declared {
    pub name: String,
    pub sections: Vec<String>,
}

/// An overlay manifest: every overlay of the program and, per profiled window, the ones loaded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Manifest {
    pub overlays: Vec<Declared>,
    /// Window name to the names of the overlays loaded through it.
    pub windows: BTreeMap<String, Vec<String>>,
}

impl Manifest {
    /// Parse the text form (see the module documentation).
    pub fn parse(text: &str) -> Result<Self> {
        let mut lines = text.lines();
        if lines.next() != Some(MAGIC) {
            return Err(format!("not an overlay manifest (no `{MAGIC}` line)").into());
        }
        let mut manifest = Manifest::default();
        let mut windows: Vec<(String, Vec<String>, usize)> = Vec::new();
        for (number, line) in lines.enumerate() {
            let number = number + 2;
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut fields = line.split_whitespace();
            let bad = |why: &str| format!("overlay manifest line {number}: {why}: {line:?}");
            match (fields.next(), fields.next()) {
                (Some("overlay"), Some(name)) => {
                    let sections: Vec<String> = fields.map(str::to_string).collect();
                    if sections.is_empty() {
                        return Err(bad("an overlay needs at least one output section").into());
                    }
                    if manifest.overlays.iter().any(|o| o.name == name) {
                        return Err(bad("the overlay is declared twice").into());
                    }
                    let taken =
                        |s: &String| manifest.overlays.iter().any(|o| o.sections.contains(s));
                    if sections
                        .iter()
                        .enumerate()
                        .any(|(i, s)| sections[..i].contains(s) || taken(s))
                    {
                        return Err(bad("an output section belongs to one overlay, once").into());
                    }
                    manifest.overlays.push(Declared {
                        name: name.to_string(),
                        sections,
                    });
                }
                (Some("window"), Some(name)) => {
                    if windows.iter().any(|(w, _, _)| w == name) {
                        return Err(bad("the window is listed twice").into());
                    }
                    windows.push((
                        name.to_string(),
                        fields.map(str::to_string).collect(),
                        number,
                    ));
                }
                _ => {
                    return Err(
                        bad("expected `overlay NAME SECTION...` or `window NAME ...`").into(),
                    )
                }
            }
        }
        for (window, loaded, number) in windows {
            if let Some(unknown) = loaded
                .iter()
                .find(|name| !manifest.overlays.iter().any(|o| &o.name == *name))
            {
                return Err(format!(
                    "overlay manifest line {number}: window {window} loads {unknown}, which no \
                     `overlay` line declares"
                )
                .into());
            }
            manifest.windows.insert(window, loaded);
        }
        Ok(manifest)
    }

    /// Read and parse a manifest file.
    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        Self::parse(&text).map_err(|error| format!("{}: {error}", path.display()).into())
    }
}

/// One function of an overlay: a sized symbol of its output section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Function {
    pub start: u32,
    pub size: u32,
    /// As the map prints it (demangled).
    pub name: String,
}

/// One declared output section as the map places it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    /// Index of its overlay in the manifest.
    pub overlay: usize,
    pub section: String,
    pub start: u32,
    pub end: u32,
    /// Its sized symbols, in address order.
    pub functions: Vec<Function>,
}

impl Region {
    fn holds(&self, pc: u32) -> bool {
        self.start <= pc && pc < self.end
    }

    fn function(&self, pc: u32) -> Option<&Function> {
        let index = self
            .functions
            .partition_point(|function| function.start <= pc)
            .checked_sub(1)?;
        let function = &self.functions[index];
        (pc < function.start + function.size).then_some(function)
    }
}

/// A manifest bound to one link map: where each overlay's sections run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Overlays {
    pub manifest: Manifest,
    pub regions: Vec<Region>,
}

/// One ld.lld map line: VMA, size, how deep its name is indented and the name.
fn map_line(line: &str) -> Option<(u32, u32, usize, &str)> {
    if line.len() < 34 || line.as_bytes()[8] != b' ' {
        return None;
    }
    let hex = |range: std::ops::Range<usize>| u32::from_str_radix(line.get(range)?.trim(), 16).ok();
    let (start, size, rest) = (hex(0..8)?, hex(18..26)?, line.get(33..)?);
    let body = rest.trim_start_matches(' ');
    Some((start, size, rest.len() - body.len(), body.trim_end()))
}

impl Overlays {
    /// Bind `manifest` to the link map `map`: each declared output section's addresses and
    /// sized symbols. Every declared section must be in the map (empty sections are kept and
    /// hold nothing).
    pub fn resolve(manifest: Manifest, map: &str) -> Result<Self> {
        let mut found: HashMap<String, Region> = HashMap::new();
        let mut current: Option<String> = None;
        for line in map.lines() {
            let Some((start, size, depth, name)) = map_line(line) else {
                continue;
            };
            if depth == 0 {
                current = None;
                let declared = manifest
                    .overlays
                    .iter()
                    .position(|o| o.sections.iter().any(|s| s == name));
                if let Some(overlay) = declared {
                    found.insert(
                        name.to_string(),
                        Region {
                            overlay,
                            section: name.to_string(),
                            start,
                            end: start.wrapping_add(size),
                            functions: Vec::new(),
                        },
                    );
                    current = Some(name.to_string());
                }
            } else if depth >= 16 && size > 0 && !name.contains(" = ") {
                if let Some(region) = current.as_ref().and_then(|section| found.get_mut(section)) {
                    region.functions.push(Function {
                        start,
                        size,
                        name: name.to_string(),
                    });
                }
            }
        }
        let mut regions = Vec::new();
        let mut missing = Vec::new();
        for declared in &manifest.overlays {
            for section in &declared.sections {
                match found.remove(section.as_str()) {
                    Some(mut region) => {
                        region.functions.sort_by_key(|function| function.start);
                        regions.push(region);
                    }
                    None => missing.push(section.as_str()),
                }
            }
        }
        if !missing.is_empty() {
            return Err(format!(
                "the overlay manifest names output sections the link map does not have: {}",
                missing.join(", ")
            )
            .into());
        }
        Ok(Self { manifest, regions })
    }

    /// Whether `pc` lies in a declared overlay, loaded or not.
    pub fn covers(&self, pc: u32) -> bool {
        self.regions.iter().any(|region| region.holds(pc))
    }

    /// The overlays loaded through the window `name` (`None`: a window the manifest does not
    /// name, which loads none). Two loaded overlays must not share an address.
    pub fn window(&self, name: Option<&str>) -> Result<Window<'_>> {
        let loaded: Vec<usize> = match name {
            None => Vec::new(),
            Some(name) => {
                let names = self.manifest.windows.get(name).ok_or_else(|| {
                    format!(
                        "the overlay manifest has no `window {name}` line: list the overlays \
                         that window runs with (a bare `window {name}` when none)"
                    )
                })?;
                (0..self.regions.len())
                    .filter(|&r| {
                        let overlay = &self.manifest.overlays[self.regions[r].overlay].name;
                        names.contains(overlay)
                    })
                    .collect()
            }
        };
        for (i, &a) in loaded.iter().enumerate() {
            for &b in &loaded[i + 1..] {
                let (a, b) = (&self.regions[a], &self.regions[b]);
                if a.start < b.end && b.start < a.end {
                    return Err(format!(
                        "window {}: the overlays it loads share addresses ({} and {}), so its \
                         samples there cannot be told apart",
                        name.unwrap_or("?"),
                        a.section,
                        b.section
                    )
                    .into());
                }
            }
        }
        Ok(Window {
            overlays: self,
            loaded,
        })
    }
}

/// The overlays one window ran with.
pub struct Window<'a> {
    overlays: &'a Overlays,
    loaded: Vec<usize>,
}

/// What a PC is in one window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place<'a> {
    /// Outside every declared overlay: the resident program's.
    Resident,
    /// In an overlay the window loads, and in this function of it when one is sized there.
    Loaded(&'a Region, Option<&'a Function>),
    /// In a declared overlay the window does not load.
    Stray(&'a Region),
}

impl<'a> Window<'a> {
    pub fn place(&self, pc: u32) -> Place<'a> {
        let regions = &self.overlays.regions;
        if let Some(&r) = self.loaded.iter().find(|&&r| regions[r].holds(pc)) {
            return Place::Loaded(&regions[r], regions[r].function(pc));
        }
        match regions.iter().find(|region| region.holds(pc)) {
            Some(region) => Place::Stray(region),
            None => Place::Resident,
        }
    }

    /// The end of the run from `pc` that `place` answers the same for: the end of its loaded
    /// overlay, or for code outside one the next address where some declared overlay starts or
    /// ends. A run replayed past it is split there, so no word is counted with the wrong place.
    pub fn extent(&self, pc: u32) -> u32 {
        let regions = &self.overlays.regions;
        if let Some(&r) = self.loaded.iter().find(|&&r| regions[r].holds(pc)) {
            return regions[r].end;
        }
        regions
            .iter()
            .flat_map(|region| [region.start, region.end])
            .filter(|&edge| edge > pc)
            .min()
            .unwrap_or(u32::MAX)
    }
}

/// Per-word counts split between the resident program and the overlays, over every window.
#[derive(Debug, Default)]
pub struct Attribution {
    /// Counts outside every declared overlay.
    pub resident: HashMap<u32, u64>,
    /// Instructions per overlay and function (`""`: in the overlay outside every sized symbol).
    pub functions: BTreeMap<(String, String), u64>,
    /// Instructions per window and declared output section the window does not load.
    pub stray: BTreeMap<(String, String), u64>,
    /// Every instruction counted.
    pub instructions: u64,
    /// Instructions counted per window.
    pub per_window: BTreeMap<String, u64>,
}

impl Attribution {
    /// Add one window's counts; `name` labels its stray samples.
    pub fn add(&mut self, window: &Window<'_>, name: &str, counts: &HashMap<u32, u64>) {
        let overlays = &window.overlays.manifest.overlays;
        *self.per_window.entry(name.to_string()).or_default() += counts.values().sum::<u64>();
        for (&pc, &count) in counts {
            self.instructions += count;
            match window.place(pc) {
                Place::Resident => *self.resident.entry(pc).or_default() += count,
                Place::Loaded(region, function) => {
                    let key = (
                        overlays[region.overlay].name.clone(),
                        function.map_or_else(String::new, |f| f.name.clone()),
                    );
                    *self.functions.entry(key).or_default() += count;
                }
                Place::Stray(region) => {
                    *self
                        .stray
                        .entry((name.to_string(), region.section.clone()))
                        .or_default() += count;
                }
            }
        }
    }

    /// Instructions in loaded overlays.
    pub fn in_overlays(&self) -> u64 {
        self.functions.values().sum()
    }

    /// Instructions per overlay, the most first.
    pub fn per_overlay(&self) -> Vec<(String, u64)> {
        let mut sums: BTreeMap<&str, u64> = BTreeMap::new();
        for ((overlay, _), &count) in &self.functions {
            *sums.entry(overlay).or_default() += count;
        }
        let mut sums: Vec<(String, u64)> = sums
            .into_iter()
            .map(|(overlay, count)| (overlay.to_string(), count))
            .collect();
        sums.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        sums
    }

    /// Name every window and overlay section that took 0.05% or more of that window's
    /// instructions while not loaded (on stderr), and refuse a window whose stray code adds up to
    /// `maximum` or more of its instructions, as `search` does: the manifest does not describe
    /// that window, so its samples there belong to no known code.
    pub fn check_stray(&self, maximum: f64) -> Result<()> {
        let share = |window: &str, part: u64| {
            100.0 * part as f64 / self.per_window.get(window).copied().unwrap_or(0).max(1) as f64
        };
        let mut stray: Vec<(&(String, String), &u64)> = self.stray.iter().collect();
        stray.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let mut per_window: BTreeMap<&str, u64> = BTreeMap::new();
        for ((window, section), &count) in &stray {
            *per_window.entry(window).or_default() += count;
            if share(window, count) >= 0.05 {
                eprintln!(
                    "psoxide-pgo: {:.2}% of window {window}'s instructions ran in {section}, \
                     which its manifest line does not load",
                    share(window, count)
                );
            }
        }
        match per_window
            .into_iter()
            .find(|&(window, count)| share(window, count) >= 100.0 * maximum)
        {
            Some((window, count)) => Err(format!(
                "window {window} ran {:.2}% of its instructions in overlays its `window {window}` \
                 line does not load (over the {:.1}% allowed; the sections are named above): \
                 add them to the line, or keep the window inside one load",
                share(window, count),
                100.0 * maximum
            )
            .into()),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = "# psoxide-pgo overlays 1\n\
        # two kits at one address, and a menu\n\
        overlay kit.a .overlay.kit.a\n\
        overlay kit.b .overlay.kit.b\n\
        overlay menu .overlay.1\n\
        window m1 kit.a\n\
        window m2 kit.b\n\
        window bare\n";

    /// A link map: resident text at 0x80010000, a host buffer at 0x80020000 with kit a, kit b
    /// and the menu over its start, as ld.lld writes an OVERLAY.
    fn map() -> String {
        let mut map = String::from("     VMA      LMA     Size Align Out     In      Symbol\n");
        let mut line = |vma: u32, size: u32, depth: usize, name: &str| {
            map.push_str(&format!(
                "{vma:08x} {vma:08x} {size:8x}     4 {}{name}\n",
                " ".repeat(depth)
            ));
        };
        line(0x8001_0000, 0x100, 0, ".text");
        line(0x8001_0000, 0x100, 8, "a.o:(.text.main)");
        line(0x8001_0000, 0x100, 16, "main");
        line(0x8002_0000, 0x1000, 0, ".overlay.host");
        line(0x8002_0000, 0x1000, 8, "a.o:(.bss.overlay_host)");
        line(0x8002_0000, 0x1000, 16, "game::ARENA");
        line(0x8002_0000, 0x80, 0, ".overlay.kit.a");
        line(0x8002_0000, 0x40, 8, "a.o:(.text.kit.a.think)");
        line(0x8002_0000, 0x40, 16, "game::a::think");
        line(0x8002_0040, 0x40, 8, "a.o:(.text.kit.a.fire)");
        line(0x8002_0040, 0x40, 16, "game::a::fire");
        line(0x8002_0000, 0x40, 0, ".overlay.kit.b");
        line(0x8002_0000, 0x40, 8, "a.o:(.text.kit.b.swim)");
        line(0x8002_0000, 0x40, 16, "game::b::swim");
        line(0x8002_0000, 0x0, 16, "__kit_b_end = .");
        line(0x8002_0000, 0x200, 0, ".overlay.1");
        line(0x8002_0000, 0x200, 8, "a.o:(.text.overlay.1.menu)");
        line(0x8002_0000, 0x200, 16, "game::menu::draw");
        map
    }

    fn overlays() -> Overlays {
        Overlays::resolve(Manifest::parse(MANIFEST).unwrap(), &map()).unwrap()
    }

    #[test]
    fn a_manifest_parses_and_refuses_what_it_cannot_mean() {
        let manifest = Manifest::parse(MANIFEST).unwrap();
        assert_eq!(manifest.overlays.len(), 3);
        assert_eq!(manifest.overlays[0].sections, vec![".overlay.kit.a"]);
        assert_eq!(manifest.windows["m1"], vec!["kit.a"]);
        assert!(manifest.windows["bare"].is_empty());
        let refused = |text: &str| Manifest::parse(text).unwrap_err().to_string();
        assert!(refused("overlay a .x\n").contains("not an overlay manifest"));
        assert!(refused(&format!("{MAGIC}\nwindow w kit\n")).contains("no `overlay` line"));
        assert!(refused(&format!("{MAGIC}\noverlay a\n")).contains("at least one"));
        assert!(refused(&format!("{MAGIC}\noverlay a .x\noverlay a .y\n")).contains("twice"));
        assert!(refused(&format!("{MAGIC}\nwindow w\nwindow w\n")).contains("twice"));
        assert!(refused(&format!("{MAGIC}\nload a\n")).contains("expected"));
        assert!(refused(&format!("{MAGIC}\noverlay a .x\noverlay b .x\n")).contains("once"));
        assert!(refused(&format!("{MAGIC}\noverlay a .x .x\n")).contains("once"));
    }

    #[test]
    fn regions_come_from_the_map_with_their_sized_symbols() {
        let overlays = overlays();
        assert_eq!(overlays.regions.len(), 3);
        let a = &overlays.regions[0];
        assert_eq!(
            (a.section.as_str(), a.start, a.end),
            (".overlay.kit.a", 0x8002_0000, 0x8002_0080)
        );
        let names: Vec<&str> = a.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, vec!["game::a::think", "game::a::fire"]);
        // The symbol assignment is not a function.
        assert_eq!(overlays.regions[1].functions.len(), 1);
        assert!(overlays.covers(0x8002_01fc));
        assert!(!overlays.covers(0x8002_0200));
        assert!(!overlays.covers(0x8001_0000));
        let missing = Manifest::parse(&format!("{MAGIC}\noverlay x .overlay.x\n")).unwrap();
        let error = Overlays::resolve(missing, &map()).unwrap_err().to_string();
        assert!(error.contains(".overlay.x"), "{error}");
    }

    #[test]
    fn one_pc_is_each_windows_own_overlay_code() {
        let overlays = overlays();
        let m1 = overlays.window(Some("m1")).unwrap();
        let m2 = overlays.window(Some("m2")).unwrap();
        let pc = 0x8002_0010;
        match (m1.place(pc), m2.place(pc)) {
            (Place::Loaded(a, Some(fa)), Place::Loaded(b, Some(fb))) => {
                assert_eq!(
                    (a.section.as_str(), fa.name.as_str()),
                    (".overlay.kit.a", "game::a::think")
                );
                assert_eq!(
                    (b.section.as_str(), fb.name.as_str()),
                    (".overlay.kit.b", "game::b::swim")
                );
            }
            other => panic!("{other:?}"),
        }
        // Kit b is shorter: past its end, m2 runs nothing it loads there.
        assert!(matches!(m2.place(0x8002_0050), Place::Stray(_)));
        // A run is split where the answer can change: its loaded overlay's end, else the next
        // declared edge.
        assert_eq!(m2.extent(pc), 0x8002_0040);
        assert_eq!(m2.extent(0x8002_0050), 0x8002_0080);
        assert_eq!(m1.extent(0x8001_0000), 0x8002_0000);
        assert_eq!(m1.extent(0x8002_0200), u32::MAX);
        assert_eq!(m1.place(0x8001_0000), Place::Resident);
        let bare = overlays.window(Some("bare")).unwrap();
        assert!(matches!(bare.place(pc), Place::Stray(_)));
        assert!(overlays.window(Some("nowhere")).is_err());
        assert_eq!(
            overlays.window(None).unwrap().place(0x8001_0000),
            Place::Resident
        );
    }

    #[test]
    fn a_window_cannot_load_two_overlays_at_one_address() {
        let text = format!("{MANIFEST}window both kit.a menu\n");
        let overlays = Overlays::resolve(Manifest::parse(&text).unwrap(), &map()).unwrap();
        let error = overlays.window(Some("both")).err().unwrap().to_string();
        assert!(error.contains("share addresses"), "{error}");
    }

    #[test]
    fn attribution_splits_counts_and_refuses_stray_code() {
        let overlays = overlays();
        let counts = HashMap::from([(0x8001_0000, 900), (0x8002_0010, 50), (0x8002_0044, 50)]);
        let mut attribution = Attribution::default();
        attribution.add(&overlays.window(Some("m1")).unwrap(), "m1", &counts);
        attribution.add(&overlays.window(Some("m2")).unwrap(), "m2", &counts);
        assert_eq!(attribution.instructions, 2000);
        assert_eq!(attribution.resident, HashMap::from([(0x8001_0000, 1800)]));
        assert_eq!(
            attribution.functions[&("kit.a".into(), "game::a::think".into())],
            50
        );
        assert_eq!(
            attribution.functions[&("kit.a".into(), "game::a::fire".into())],
            50
        );
        assert_eq!(
            attribution.functions[&("kit.b".into(), "game::b::swim".into())],
            50
        );
        assert_eq!(attribution.in_overlays(), 150);
        assert_eq!(
            attribution.per_overlay(),
            vec![("kit.a".to_string(), 100), ("kit.b".to_string(), 50)]
        );
        // m2 ran 50 of its 1000 (5%) past kit b's end, where only overlays it did not load lie
        // (charged to the first declared one there).
        assert_eq!(
            attribution.stray[&("m2".into(), ".overlay.kit.a".into())],
            50
        );
        let error = attribution.check_stray(0.005).unwrap_err().to_string();
        assert!(error.contains("window m2 ran 5.00%"), "{error}");
        assert!(attribution.check_stray(0.06).is_ok());
    }

    #[test]
    fn stray_code_adds_up_per_window_over_its_sections() {
        let overlays = overlays();
        // 0.3% in kit a's range and 0.3% in the menu's past it: neither alone reaches 0.5% of
        // the window, together they do. Another window's clean counts do not dilute them.
        let stray = HashMap::from([(0x8001_0000, 994), (0x8002_0010, 3), (0x8002_0100, 3)]);
        let mut attribution = Attribution::default();
        attribution.add(&overlays.window(Some("bare")).unwrap(), "bare", &stray);
        let clean = HashMap::from([(0x8001_0000, 1_000_000)]);
        attribution.add(&overlays.window(Some("m1")).unwrap(), "m1", &clean);
        let error = attribution.check_stray(0.005).unwrap_err().to_string();
        assert!(error.contains("window bare ran 0.60%"), "{error}");
        assert!(attribution.check_stray(0.007).is_ok());
    }

    #[test]
    fn the_unplaced_check_charges_the_host_only_with_unattributed_code() {
        let overlays = overlays();
        let map = map();
        // 1% in kit a's think, which the host buffer's symbol spans.
        let counts = HashMap::from([(0x8001_0000, 990), (0x8002_0010, 10)]);
        let error = crate::layout::check_unplaced(&map, &counts, 1000)
            .unwrap_err()
            .to_string();
        assert!(error.contains("game::ARENA"), "{error}");
        let mut attribution = Attribution::default();
        attribution.add(&overlays.window(Some("m1")).unwrap(), "m1", &counts);
        crate::layout::check_unplaced(&map, &attribution.resident, attribution.instructions)
            .unwrap();
        // Code in the host past every overlay is still nobody's: refused as before.
        let past = HashMap::from([(0x8001_0000, 990), (0x8002_0800, 10)]);
        let mut attribution = Attribution::default();
        attribution.add(&overlays.window(Some("m1")).unwrap(), "m1", &past);
        let error =
            crate::layout::check_unplaced(&map, &attribution.resident, attribution.instructions)
                .unwrap_err()
                .to_string();
        assert!(error.contains("game::ARENA"), "{error}");
    }
}
