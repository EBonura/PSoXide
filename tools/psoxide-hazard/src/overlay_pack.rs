// SPDX-License-Identifier: GPL-2.0-or-later
//! Centralized same-compilation cold code/data packing for existing arenas.
//! Resident targets stay fixed; references to other cold modules reject.
use crate::overlay_elf::{Elf, Relocation, Symbol};
use psx_residency::overlay;
use std::collections::BTreeSet;
use std::ops::Range;

/// Words in the hazard-trampoline array every packed module image carries (after a
/// magic and a capacity word). panic=immediate-abort gives HK modules more load-delay
/// hazards than the 32 words the format first reserved; a game's builder must reserve
/// the same count (HK: host/code_modules.py TRAMP_WORDS).
pub const TRAMPOLINE_WORDS: u32 = 96;

#[cfg(test)]
#[path = "overlay_pack_fixture.rs"]
mod full_fixture;

/// A complete checked image, including all selected helpers and immutable data.
#[derive(Clone, Debug)]
pub struct PackedImage<'a> {
    /// Original linked address.
    pub linked: u32,
    /// Exclusive executable prefix boundary.
    pub code_end: u32,
    /// Existing five-word package, with image and self fixups.
    pub words: Vec<u32>,
    /// Every same-compilation callable export in the executable prefix.
    pub exports: Vec<Symbol<'a>>,
    /// Linked ranges passed to the existing hazard/module/stack tools.
    pub code_ranges: Vec<Range<u32>>,
    /// Exact typed resident callsites to trap and bind under live admission.
    pub incoming: Vec<IncomingCall<'a>>,
    /// Original sections selected for exclusion from the resident executable.
    pub sections: Vec<u16>,
    /// Hazard-trampoline words reserved at the end of the image.
    pub trampoline_words: u32,
}

/// One direct import emitted by the same compilation as its cold Rust entry.
#[derive(Clone, Debug)]
pub struct IncomingCall<'a> {
    /// 1 direct J26; 2/3/4 are explicitly declared legacy pinned HI/LO/W32.
    pub kind: u32,
    /// Declared caller/export pair index.
    pub selector: u32,
    /// Stable caller symbol selected by the application.
    pub caller: &'a str,
    /// Stable cold export symbol selected by the application.
    pub export: &'a str,
    /// Resident instruction address.
    pub site: u32,
    /// Entry offset in the installed image.
    pub offset: u32,
    /// Original linked J/JAL used by the guard dependency closure.
    pub instruction: u32,
}

/// A pre-existing pinned binding, outside the ordinary leased callable API.
/// The consumer must retain its original loaded/pinned lifetime discipline.
pub struct PinnedImport<'a> {
    /// Exact initialized resident function/object symbol containing the site.
    pub owner: &'a str,
    /// Word-aligned site offset within that symbol.
    pub site_offset: u32,
    /// Existing compact import kind: HI16=2, LO16=3, W32 callback=4.
    pub kind: u32,
    /// Exact original linked destination offset within this image.
    pub target_offset: u32,
}

fn range(address: u32, bytes: u32) -> Result<Range<u32>, String> {
    Ok(address..address.checked_add(bytes).ok_or("section overflow")?)
}
fn executable(ranges: &[Range<u32>], target: u32) -> bool {
    target & 3 == 0 && ranges.iter().any(|r| r.contains(&target))
}

fn validate_incoming_owner(
    source: u16,
    resident: &[(u16, Range<u32>)],
    cold: &[(u16, Range<u32>)],
    relocations: &[Relocation],
) -> Result<(), String> {
    if !resident.iter().any(|(i, _)| *i == source)
        && relocations
            .iter()
            .any(|r| cold.iter().any(|(i, _)| *i == r.target_section))
    {
        return Err("undeclared allocated section references cold image".into());
    }
    Ok(())
}

/// Select one linked executable output section plus its cold immutable output
/// sections. All are from the same ELF/compiler. `resident` explicitly names
/// the allowed fixed service/data sections; an undeclared target rejects.
pub fn pack<'a>(
    elf: &Elf<'a>,
    id: u32,
    code: &str,
    data: &[&str],
    resident: &[&str],
    calls: &[(&str, &str)],
) -> Result<PackedImage<'a>, String> {
    pack_pinned(elf, id, code, data, resident, calls, &[])
}

/// Legacy-only extraction with explicit pinned bindings. Ordinary `pack` still
/// rejects every address escape; this does not grant a new lifetime guarantee.
pub fn pack_pinned<'a>(
    elf: &Elf<'a>,
    id: u32,
    code: &str,
    data: &[&str],
    resident: &[&str],
    calls: &[(&str, &str)],
    pinned: &[PinnedImport<'_>],
) -> Result<PackedImage<'a>, String> {
    pack_sized(
        elf,
        id,
        code,
        data,
        resident,
        calls,
        pinned,
        TRAMPOLINE_WORDS,
    )
}

/// Smallest and largest hazard-trampoline reservation a package may carry.
pub const TRAMPOLINE_WORDS_RANGE: Range<u32> = 8..1025;

/// [`pack_pinned`] with an explicit hazard-trampoline reservation. The default
/// ([`TRAMPOLINE_WORDS`]) covers a panic=immediate-abort image with many load-delay
/// hazards; a size-bound consumer whose image needs fewer (the hazard patcher fails the
/// build when the reservation runs out) reserves only what it uses.
#[allow(clippy::too_many_arguments)]
pub fn pack_sized<'a>(
    elf: &Elf<'a>,
    id: u32,
    code: &str,
    data: &[&str],
    resident: &[&str],
    calls: &[(&str, &str)],
    pinned: &[PinnedImport<'_>],
    trampoline_words: u32,
) -> Result<PackedImage<'a>, String> {
    pack_placed(
        elf,
        id,
        code,
        data,
        resident,
        calls,
        pinned,
        trampoline_words,
        Placement::Window,
    )
}

/// [`pack_sized`] for a chosen [`Placement`]. A window package is byte for byte
/// what [`pack_sized`] gives; an anywhere package ([`overlay::MAGIC_ANYWHERE`])
/// carries its self `lui`s as groups and may be installed at any word address.
///
/// # Errors
/// Everything [`pack_sized`] refuses, and an anywhere image with a self `lui`
/// whose LO16s do not all target one word (it would need a coarser alignment
/// than the format carries).
#[allow(clippy::too_many_arguments)]
pub fn pack_placed<'a>(
    elf: &Elf<'a>,
    id: u32,
    code: &str,
    data: &[&str],
    resident: &[&str],
    calls: &[(&str, &str)],
    pinned: &[PinnedImport<'_>],
    trampoline_words: u32,
    placement: Placement,
) -> Result<PackedImage<'a>, String> {
    if !TRAMPOLINE_WORDS_RANGE.contains(&trampoline_words) {
        return Err("trampoline reservation out of range".into());
    }
    let (code_index, text) = elf.section(code)?;
    for (index, pair) in calls.iter().enumerate() {
        if calls[..index].contains(pair) {
            return Err("duplicate declared call pair".into());
        }
    }
    if text.kind != 1
        || text.flags & 6 != 6
        || text.size == 0
        || text.address & 3 != 0
        || text.size & 3 != 0
    {
        return Err("allocated word-aligned executable section required".into());
    }
    let code_range = range(text.address, text.size)?;
    let mut selected = vec![(code_index, text)];
    let mut image_end = code_range.end;
    for name in data {
        let (index, section) = elf.section(name)?;
        if selected.iter().any(|(i, _)| *i == index)
            || section.kind != 1
            || section.flags & 6 != 2
            || section.address < code_range.end
        {
            return Err("distinct allocated immutable cold data required after code".into());
        }
        let current = range(section.address, section.size)?;
        if selected.iter().any(|(_, s)| {
            s.address < current.end && current.start < s.address.saturating_add(s.size)
        }) {
            return Err("cold sections overlap".into());
        }
        image_end = image_end.max(current.end);
        selected.push((index, section));
    }
    let bytes = image_end
        .checked_sub(text.address)
        .and_then(|n| n.checked_add(3))
        .ok_or("image overflow")?
        & !3;
    let full_bytes = bytes
        .checked_add(4 * (trampoline_words + 2))
        .ok_or("trampoline overflow")?;
    if placement == Placement::Window {
        overlay::placement(text.address, full_bytes, true)
            .map_err(|e| format!("placement: {e:?}"))?;
    }
    let symbols = elf.symbols()?;
    let exports = symbols
        .iter()
        .copied()
        .filter(|s| s.section as usize == code_index && s.kind == 2 && s.bytes != 0)
        .collect::<Vec<_>>();
    if exports.is_empty()
        || exports.iter().any(|s| {
            s.address < code_range.start
                || s.address
                    .checked_add(s.bytes)
                    .is_none_or(|end| end > code_range.end)
        })
    {
        return Err("bounded cold function exports required".into());
    }
    let mut residents = Vec::new();
    for name in resident {
        let (index, section) = elf.section(name)?;
        if selected.iter().any(|(i, _)| *i == index)
            || residents.iter().any(|(i, _)| *i == index)
            || section.flags & 2 == 0
        {
            return Err("distinct allocated resident sections required".into());
        }
        residents.push((index, section));
    }
    let resident_code = residents
        .iter()
        .filter(|(_, section)| section.flags & 4 != 0)
        .map(|(_, section)| range(section.address, section.size))
        .collect::<Result<Vec<_>, _>>()?;
    // Cover the complete executable prefix, including linker thunks and
    // zero-sized assembly helpers, exactly as the module guards do.
    let cold_code = vec![code_range.clone()];
    let mut image = vec![0u32; full_bytes as usize / 4];
    let mut relocations = Vec::new();
    for &(index, section) in &selected {
        if section.bytes.len() != section.size as usize {
            return Err("cold section is not file-backed".into());
        }
        let offset = (section.address - text.address) as usize;
        for (i, &byte) in section.bytes.iter().enumerate() {
            let at = offset + i;
            image[at / 4] |= u32::from(byte) << ((at & 3) * 8);
        }
        relocations.extend(elf.relocations(index)?);
    }
    image[bytes as usize / 4] = 0x48415a54;
    image[bytes as usize / 4 + 1] = trampoline_words;
    let selected_ranges = selected
        .iter()
        .map(|(i, s)| Ok((*i as u16, range(s.address, s.size)?)))
        .collect::<Result<Vec<_>, String>>()?;
    let resident_ranges = residents
        .iter()
        .map(|(i, s)| Ok((*i as u16, range(s.address, s.size)?)))
        .collect::<Result<Vec<_>, String>>()?;
    let (fixups, align) = references_placed(
        text.address,
        &image,
        &cold_code,
        &resident_code,
        &selected_ranges,
        &resident_ranges,
        &relocations,
        placement,
    )?;
    // The format has no alignment field: an anywhere image installs at any word
    // address, so each of its `lui` groups must target one word.
    if align > 4 {
        return Err(format!(
            "anywhere placement: a self lui group needs {align}-byte alignment"
        ));
    }
    let mut incoming = Vec::new();
    let mut incoming_sites = BTreeSet::new();
    for (index, section) in elf.sections().filter(|(_, s)| s.flags & 2 != 0) {
        if selected.iter().any(|(i, _)| *i == index) {
            continue;
        }
        let relocations = elf.relocations(index)?;
        validate_incoming_owner(
            index as u16,
            &resident_ranges,
            &selected_ranges,
            &relocations,
        )?;
        for relocation in &relocations {
            if !selected
                .iter()
                .any(|(i, _)| *i == relocation.target_section as usize)
            {
                continue;
            }
            if relocation.kind != 4 || section.flags & 4 == 0 {
                let mut matches = pinned.iter().filter(|p| {
                    symbols.iter().any(|s| {
                        s.name == p.owner
                            && s.section as usize == index
                            && s.bytes != 0
                            && s.address.checked_add(p.site_offset) == Some(relocation.address)
                            && p.site_offset
                                .checked_add(4)
                                .is_some_and(|end| end <= s.bytes)
                    })
                });
                let declaration = matches
                    .next()
                    .ok_or("cold address escapes a typed direct call")?;
                if matches.next().is_some() {
                    return Err("ambiguous pinned import".into());
                }
                let owner = unique_symbol(&symbols, declaration.owner)?;
                let offset = relocation
                    .address
                    .checked_sub(section.address)
                    .ok_or("pinned site offset")? as usize;
                let word = u32::from_le_bytes(
                    section
                        .bytes
                        .get(offset..offset.checked_add(4).ok_or("pinned site overflow")?)
                        .ok_or("pinned site bounds")?
                        .try_into()
                        .unwrap(),
                );
                let target = text
                    .address
                    .checked_add(declaration.target_offset)
                    .ok_or("pinned target overflow")?;
                let target_section = selected
                    .iter()
                    .find(|(i, _)| *i == relocation.target_section as usize)
                    .ok_or("pinned target owner")?
                    .1;
                let actual = match declaration.kind {
                    2 | 3
                        if owner.kind == 2
                            && section.flags & 4 != 0
                            && relocation.kind == if declaration.kind == 2 { 5 } else { 6 }
                            && target_section.flags & 4 == 0 =>
                    {
                        let resident_words = section
                            .bytes
                            .chunks_exact(4)
                            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
                            .collect::<Vec<_>>();
                        hi_lo_address(section.address, &resident_words, relocation, &relocations)?
                    }
                    4 if owner.kind == 1
                        && section.flags & 4 == 0
                        && relocation.kind == 2
                        && executable(&cold_code, target) =>
                    {
                        vec![word]
                    }
                    _ => return Err("unsupported pinned import form".into()),
                };
                if actual.iter().any(|&address| address != target)
                    || target < target_section.address
                    || target >= target_section.address.saturating_add(target_section.size)
                    || !incoming_sites.insert(relocation.address)
                {
                    return Err("pinned target binding or duplicate site".into());
                }
                incoming.push(IncomingCall {
                    kind: declaration.kind,
                    selector: u32::MAX,
                    caller: owner.name,
                    export: target_section.name,
                    site: relocation.address,
                    offset: declaration.target_offset,
                    instruction: word,
                });
                continue;
            }
            let offset = relocation
                .address
                .checked_sub(section.address)
                .ok_or("incoming site")? as usize;
            let bytes = section
                .bytes
                .get(offset..offset.checked_add(4).ok_or("incoming overflow")?)
                .ok_or("incoming bounds")?;
            let word = u32::from_le_bytes(bytes.try_into().unwrap());
            if !matches!(word >> 26, 2 | 3) {
                return Err("incoming site is not J/JAL".into());
            }
            let target = (relocation.address.checked_add(4).ok_or("incoming PC")? & 0xf0000000)
                | ((word & 0x03ffffff) << 2);
            let caller = symbols
                .iter()
                .find(|s| {
                    s.kind == 2
                        && s.section as usize == index
                        && s.address <= relocation.address
                        && relocation.address < s.address.saturating_add(s.bytes)
                })
                .ok_or_else(|| {
                    format!(
                        "incoming caller owner missing in {} at {:#010x} targeting {target:#010x}",
                        section.name, relocation.address
                    )
                })?;
            let mut declarations = calls.iter().enumerate().filter(|(_, (c, e))| {
                *c == caller.name && exports.iter().any(|s| s.name == *e && s.address == target)
            });
            let (selector, (_, export_name)) = declarations.next().ok_or_else(|| {
                cold_call_error(
                    section.name,
                    caller.name,
                    relocation.address,
                    code,
                    target,
                    &exports,
                )
            })?;
            if declarations.next().is_some() {
                return Err("ambiguous aliased entries in one caller".into());
            }
            let export = exports
                .iter()
                .find(|s| s.name == *export_name && s.address == target)
                .ok_or("incoming export")?;
            if !incoming_sites.insert(relocation.address) {
                return Err("duplicate incoming callsite".into());
            }
            incoming.push(IncomingCall {
                kind: 1,
                selector: u32::try_from(selector).map_err(|_| "call selector overflow")?,
                caller: caller.name,
                export: export.name,
                site: relocation.address,
                offset: target - text.address,
                instruction: word,
            });
        }
    }
    if pinned.len() != incoming.iter().filter(|c| c.kind != 1).count() {
        return Err("unused or duplicate pinned declaration".into());
    }
    for &(caller, export) in calls {
        if incoming
            .iter()
            .filter(|c| c.caller == caller && c.export == export)
            .count()
            == 0
        {
            return Err("at least one site per declared typed call required".into());
        }
    }
    let magic = match placement {
        Placement::Window => overlay::MAGIC,
        Placement::Anywhere => overlay::MAGIC_ANYWHERE,
    };
    let mut words = vec![
        magic,
        id,
        image.len() as u32,
        fixups.len() as u32,
        text.size,
    ];
    words.extend(image);
    words.extend(fixups);
    overlay::Package::parse(&words).map_err(|e| format!("package: {e:?}"))?;
    Ok(PackedImage {
        linked: text.address,
        code_end: text.size,
        words,
        exports,
        code_ranges: vec![code_range, text.address + bytes..text.address + full_bytes],
        incoming,
        sections: selected.iter().map(|(i, _)| *i as u16).collect(),
        trampoline_words,
    })
}

/// Resident runtime bytes plus a dependency-complete module guard image.
pub struct ExecutableImages {
    /// Cold sections are excluded; imports are trapped until live admission.
    pub resident: Vec<u8>,
    /// Identical payload appended with linked direct imports restored.
    pub guard: Vec<u8>,
    /// Appended module image address for the existing --module tools.
    pub module_at: u32,
}

fn cold_call_error(
    section: &str,
    caller: &str,
    site: u32,
    code: &str,
    target: u32,
    exports: &[Symbol<'_>],
) -> String {
    let mut names: Vec<_> = exports
        .iter()
        .filter(|s| s.address == target)
        .map(|s| s.name)
        .collect();
    names.sort_unstable();
    names.dedup();
    let dest = if names.is_empty() {
        "<no entry symbol>".to_owned()
    } else {
        names.join(" | ")
    };
    format!("undeclared typed cold call at {site:#010x}: {section} {caller} -> {code} {dest} at {target:#010x}")
}

fn unique_symbol<'a>(symbols: &[Symbol<'a>], name: &str) -> Result<Symbol<'a>, String> {
    let mut matches = symbols.iter().filter(|s| s.name == name);
    let value = *matches.next().ok_or("missing metadata symbol")?;
    if matches.next().is_some() {
        return Err("duplicate metadata symbol".into());
    }
    Ok(value)
}
fn put_word(image: &mut [u8], base: u32, address: u32, word: u32) -> Result<(), String> {
    let offset = address
        .checked_sub(base)
        .and_then(|n| n.checked_add(2048))
        .ok_or("resident patch address")? as usize;
    image
        .get_mut(offset..offset.checked_add(4).ok_or("resident patch overflow")?)
        .ok_or("resident patch bounds")?
        .copy_from_slice(&word.to_le_bytes());
    Ok(())
}

/// Extract the complete allocated resident image from the same ELF, patch its
/// fixed-layout metadata in place, and trap every declared cold import. No
/// generated constants are compiled in a second link. All allocated sections
/// must be explicitly selected cold, resident or the header.
pub fn executable_images(
    elf: &Elf<'_>,
    package: &PackedImage<'_>,
    resident: &[&str],
    header: &str,
    descriptor: &str,
    sites: &str,
    trap: &str,
    veneers: Option<&str>,
) -> Result<ExecutableImages, String> {
    let image = resident_image(elf, &package.sections, resident, header)?;
    publish_image(
        elf, package, resident, descriptor, sites, trap, veneers, image,
    )
}

/// Extract resident bytes once after excluding the complete cold ownership set.
pub(crate) fn resident_image(
    elf: &Elf<'_>,
    cold_sections: &[u16],
    resident: &[&str],
    header: &str,
) -> Result<Vec<u8>, String> {
    let (header_index, head) = elf.section(header)?;
    if head.bytes.len() != 2048 || !head.bytes.starts_with(b"PS-X EXE") {
        return Err("complete PS-X EXE header required".into());
    }
    let base = u32::from_le_bytes(head.bytes[24..28].try_into().unwrap());
    if base & 3 != 0 || !(0x80010000..0x80200000).contains(&base) {
        return Err("PS1 load base".into());
    }
    let selected = resident
        .iter()
        .map(|name| elf.section(name))
        .collect::<Result<Vec<_>, _>>()?;
    let mut end = base;
    for (index, section) in elf
        .sections()
        .filter(|(_, s)| s.flags & 2 != 0 && s.size != 0)
    {
        if index == header_index || cold_sections.contains(&(index as u16)) {
            continue;
        }
        if !selected.iter().any(|(i, _)| *i == index) {
            return Err("allocated section omitted from resident/cold ownership".into());
        }
        let bounds = range(section.address, section.size)?;
        if bounds.start < base || bounds.end > 0x80200000 {
            return Err("resident PS1 bounds".into());
        }
        if section.kind != 8 {
            if section.kind != 1 || section.bytes.len() != section.size as usize {
                return Err("resident section file backing".into());
            }
            // Stored at its load address: a section linked with AT(...) (psoxide-boot.ld's
            // `.boot`, psoxide-core.ld's stored core image) runs elsewhere.
            let stored = range(section.load_address, section.size)?;
            if stored.start < base || stored.end > 0x80200000 {
                return Err("resident PS1 load bounds".into());
            }
            end = end.max(stored.end);
        }
    }
    let load = end
        .checked_sub(base)
        .and_then(|n| n.checked_add(2047))
        .ok_or("resident size")?
        & !2047;
    let mut image = vec![0u8; 2048 + load as usize];
    image[..2048].copy_from_slice(head.bytes);
    image[28..32].copy_from_slice(&load.to_le_bytes());
    for (_, section) in &selected {
        if section.kind == 8 {
            continue;
        }
        let at = section
            .load_address
            .checked_sub(base)
            .and_then(|n| n.checked_add(2048))
            .ok_or("resident section offset")? as usize;
        image
            .get_mut(
                at..at
                    .checked_add(section.bytes.len())
                    .ok_or("resident copy overflow")?,
            )
            .ok_or("resident copy bounds")?
            .copy_from_slice(section.bytes);
    }
    Ok(image)
}

/// With `veneers`, every shipped call site jumps to its own resident veneer
/// (`psx_residency::arena::PackedVeneer`) instead of straight to the trap; a lease then
/// only has to store the module entry into the veneer's data word and the trap back,
/// and nothing flushes the instruction cache per call. Without it the sites are
/// patched in place at run time as before.
pub(crate) fn publish_image(
    elf: &Elf<'_>,
    package: &PackedImage<'_>,
    resident: &[&str],
    descriptor: &str,
    sites: &str,
    trap: &str,
    veneers: Option<&str>,
    mut image: Vec<u8>,
) -> Result<ExecutableImages, String> {
    if package.incoming.iter().any(|call| call.kind != 1) {
        return Err("legacy pinned imports cannot use leased publication".into());
    }
    let base = u32::from_le_bytes(
        image
            .get(24..28)
            .ok_or("publish header")?
            .try_into()
            .unwrap(),
    );
    let load = u32::from_le_bytes(image.get(28..32).ok_or("publish load")?.try_into().unwrap());
    if image.len() != 2048 + load as usize {
        return Err("publish resident length".into());
    }
    let selected = resident
        .iter()
        .map(|name| elf.section(name))
        .collect::<Result<Vec<_>, _>>()?;
    let symbols = elf.symbols()?;
    let meta = unique_symbol(&symbols, descriptor)?;
    let table = unique_symbol(&symbols, sites)?;
    let trap = unique_symbol(&symbols, trap)?;
    let veneer_table = veneers
        .map(|name| unique_symbol(&symbols, name))
        .transpose()?;
    let writable = |symbol: Symbol<'_>| {
        selected.iter().any(|(i, s)| {
            *i == symbol.section as usize
                && s.kind == 1
                && s.flags & 7 == 3
                && symbol.address >= s.address
                && symbol
                    .address
                    .checked_add(symbol.bytes)
                    .is_some_and(|end| end <= s.address.saturating_add(s.size))
        })
    };
    if !writable(meta)
        || !writable(table)
        || meta.bytes != 20
        || table.bytes % 12 != 0
        || table.bytes as usize / 12 < package.incoming.len()
    {
        return Err("initialized descriptor/site capacity or layout".into());
    }
    if meta.address < table.address.saturating_add(table.bytes)
        && table.address < meta.address.saturating_add(meta.bytes)
    {
        return Err("metadata tables overlap".into());
    }
    if trap.kind != 2
        || trap.bytes == 0
        || !selected
            .iter()
            .any(|(i, s)| *i == trap.section as usize && s.flags & 4 != 0)
    {
        return Err("resident executable trap required".into());
    }
    if let Some(veneer) = veneer_table {
        let stride = psx_residency::arena::PackedVeneer::BYTES;
        let overlaps = |other: Symbol<'_>| {
            veneer.address < other.address.saturating_add(other.bytes)
                && other.address < veneer.address.saturating_add(veneer.bytes)
        };
        if !writable(veneer)
            || veneer.address & 3 != 0
            || veneer.bytes % stride != 0
            || ((veneer.bytes / stride) as usize) < package.incoming.len()
            || overlaps(meta)
            || overlaps(table)
        {
            return Err("initialized veneer table capacity, layout or overlap".into());
        }
        for i in (0..veneer.bytes).step_by(4) {
            put_word(&mut image, base, veneer.address + i, 0)?;
        }
    }
    for (i, word) in [
        package.words.len() as u32,
        package.words[1],
        package.linked,
        psx_residency::arena::checksum(&package.words),
        package.incoming.len() as u32,
    ]
    .into_iter()
    .enumerate()
    {
        put_word(&mut image, base, meta.address + i as u32 * 4, word)?;
    }
    for i in (0..table.bytes).step_by(4) {
        put_word(&mut image, base, table.address + i, 0)?;
    }
    for (i, call) in package.incoming.iter().enumerate() {
        for (field, word) in [call.selector, call.site, call.offset]
            .into_iter()
            .enumerate()
        {
            put_word(
                &mut image,
                base,
                table.address + i as u32 * 12 + field as u32 * 4,
                word,
            )?;
        }
        let target = match veneer_table {
            Some(veneer) => {
                let at = veneer.address + i as u32 * psx_residency::arena::PackedVeneer::BYTES;
                let record = psx_residency::arena::PackedVeneer::published(at, trap.address);
                for (n, word) in record.code.into_iter().chain([record.target]).enumerate() {
                    put_word(&mut image, base, at + n as u32 * 4, word)?;
                }
                if call.site >= veneer.address
                    && call.site < veneer.address.saturating_add(veneer.bytes)
                {
                    return Err("typed call site lies inside the veneer table".into());
                }
                at
            }
            None => trap.address,
        };
        let trapped = overlay::direct(call.instruction, 1, target, call.site)
            .map_err(|e| format!("trap: {e:?}"))?;
        put_word(&mut image, base, call.site, trapped)?;
    }
    let mut guard = image.clone();
    for call in &package.incoming {
        put_word(&mut guard, base, call.site, call.instruction)?;
    }
    for word in &package.words[5..5 + package.words[2] as usize] {
        guard.extend_from_slice(&word.to_le_bytes());
    }
    Ok(ExecutableImages {
        resident: image,
        guard,
        module_at: base.checked_add(load).ok_or("module staging")?,
    })
}

/// Finalize bytes written by the existing module-aware hazard patcher. It
/// rescans all executable J26 sites, including new hazard trampolines, before
/// refreshing checksums and same-final-link tables. Relocation-bearing HI/LO
/// moves and rerouted typed import sites reject rather than use stale offsets.
pub fn finalize_guard<'a>(
    elf: &Elf<'a>,
    original: &PackedImage<'a>,
    initial: &ExecutableImages,
    hardened: &[u8],
    resident: &[&str],
    descriptor: &str,
    sites: &str,
    trap: &str,
    veneers: Option<&str>,
) -> Result<(PackedImage<'a>, ExecutableImages), String> {
    let result = finalize_payload(elf, original, initial, hardened, resident)?;
    let published = publish_image(
        elf,
        &result,
        resident,
        descriptor,
        sites,
        trap,
        veneers,
        hardened[..initial.resident.len()].to_vec(),
    )?;
    Ok((result, published))
}

/// Shared hardened-payload validation independent of resident table layout.
pub(crate) fn finalize_payload<'a>(
    elf: &Elf<'a>,
    original: &PackedImage<'a>,
    initial: &ExecutableImages,
    hardened: &[u8],
    resident: &[&str],
) -> Result<PackedImage<'a>, String> {
    let (checked, rest) =
        overlay::Package::parse(&original.words).map_err(|e| format!("original package: {e:?}"))?;
    if !rest.is_empty()
        || checked.code_end != original.code_end
        || checked.image.len().checked_mul(4).is_none()
    {
        return Err("original package shape".into());
    }
    let initial_bytes = initial.guard.len();
    if hardened.len() < initial_bytes
        || hardened[initial_bytes..].iter().any(|&v| v != 0)
        || hardened.get(..2048) != initial.guard.get(..2048)
    {
        return Err("hardened guard layout/header changed".into());
    }
    let base = u32::from_le_bytes(hardened[24..28].try_into().unwrap());
    for call in &original.incoming {
        let at = call
            .site
            .checked_sub(base)
            .and_then(|v| v.checked_add(2048))
            .ok_or("hardened import site")? as usize;
        let word = u32::from_le_bytes(
            hardened
                .get(at..at + 4)
                .ok_or("hardened import bounds")?
                .try_into()
                .unwrap(),
        );
        if word != call.instruction {
            return Err("typed import rerouted by hardener; binding trace required".into());
        }
    }
    let at = initial.resident.len();
    let final_image = hardened[at..initial_bytes]
        .chunks_exact(4)
        .map(|v| u32::from_le_bytes(v.try_into().unwrap()))
        .collect::<Vec<_>>();
    let old_image = &original.words[5..5 + original.words[2] as usize];
    let final_fixups = hardened_fixups(
        original,
        old_image,
        &final_image,
        resident
            .iter()
            .map(|name| elf.section(name))
            .collect::<Result<Vec<_>, _>>()?
            .iter()
            .filter(|(_, s)| s.flags & 4 != 0)
            .map(|(_, s)| range(s.address, s.size))
            .collect::<Result<Vec<_>, _>>()?,
    )?;
    let mut result = original.clone();
    result.words = vec![
        original.words[0],
        original.words[1],
        final_image.len() as u32,
        final_fixups.len() as u32,
        original.code_end,
    ];
    result.words.extend(final_image);
    result.words.extend(final_fixups);
    overlay::Package::parse(&result.words).map_err(|e| format!("final package: {e:?}"))?;
    Ok(result)
}

fn hardened_fixups(
    original: &PackedImage<'_>,
    before: &[u32],
    after: &[u32],
    resident_code: Vec<Range<u32>>,
) -> Result<Vec<u32>, String> {
    let reserve = original.trampoline_words;
    if before.len() != after.len() || before.len() < reserve as usize + 2 {
        return Err("hardened image capacity changed".into());
    }
    let tramp = before.len() - (reserve as usize + 2);
    if after[tramp..tramp + 2] != [0x48415a54, reserve] {
        return Err("hardened trampoline header changed".into());
    }
    let old_fixups = &original.words[5 + before.len()..];
    // An anywhere package's `lui` groups follow its independent records in an
    // order the loader depends on; they are kept as they are.
    let groups = old_fixups
        .iter()
        .position(|&fixup| fixup >> 28 == overlay::HI16_GROUP)
        .unwrap_or(old_fixups.len());
    let mut fixups = BTreeSet::new();
    for (index, &fixup) in old_fixups.iter().enumerate() {
        let kind = fixup >> 28;
        let site = (fixup & 0x0fffffff) as usize / 4;
        if kind == 1 {
            continue;
        }
        if before[site] != after[site] && kind != 4 {
            return Err("relocation-bearing instruction moved by hardener".into());
        }
        if kind == 4
            && before[site] != after[site]
            && !executable(&original.code_ranges, after[site])
        {
            return Err("patched table target is not cold code".into());
        }
        if index < groups {
            fixups.insert(fixup);
        }
    }
    for (i, (&old, &new)) in before.iter().zip(after).enumerate() {
        let address = original.linked + i as u32 * 4;
        if old != new
            && !executable(&original.code_ranges, address)
            && !old_fixups.contains(&(0x40000000 | (i as u32 * 4)))
        {
            return Err("hardener changed immutable cold data".into());
        }
    }
    for code in &original.code_ranges {
        for pc in (code.start..code.end).step_by(4) {
            let site = pc - original.linked;
            let word = after[site as usize / 4];
            if matches!(word >> 26, 2 | 3) {
                let target = (pc.checked_add(4).ok_or("hardened PC")? & 0xf0000000)
                    | ((word & 0x03ffffff) << 2);
                if executable(&original.code_ranges, target) {
                    fixups.insert(0x10000000 | site);
                } else if !executable(&resident_code, target) {
                    return Err("hardened jump target undeclared".into());
                }
            }
        }
    }
    let mut fixups = fixups.into_iter().collect::<Vec<_>>();
    fixups.extend_from_slice(&old_fixups[groups..]);
    Ok(fixups)
}

#[cfg(test)]
fn references(
    linked: u32,
    image: &[u32],
    cold_code: &[Range<u32>],
    resident_code: &[Range<u32>],
    cold: &[(u16, Range<u32>)],
    resident: &[(u16, Range<u32>)],
    relocations: &[Relocation],
) -> Result<Vec<u32>, String> {
    references_placed(
        linked,
        image,
        cold_code,
        resident_code,
        cold,
        resident,
        relocations,
        Placement::Window,
    )
    .map(|(fixups, _)| fixups)
}

/// The image's fixups and the alignment its self `lui` groups need: 0 for a window package.
/// The package format has no alignment field, so the caller refuses an anywhere image that needs
/// more than a word (each group must target one word).
#[allow(clippy::too_many_arguments)]
fn references_placed(
    linked: u32,
    image: &[u32],
    cold_code: &[Range<u32>],
    resident_code: &[Range<u32>],
    cold: &[(u16, Range<u32>)],
    resident: &[(u16, Range<u32>)],
    relocations: &[Relocation],
    placement: Placement,
) -> Result<(Vec<u32>, u32), String> {
    let anywhere = placement == Placement::Anywhere;
    let mut fixups = BTreeSet::new();
    for range in cold_code {
        for pc in (range.start..range.end).step_by(4) {
            let offset = pc.checked_sub(linked).ok_or("code offset")?;
            let word = *image.get(offset as usize / 4).ok_or("code bounds")?;
            if matches!(word >> 26, 2 | 3) {
                let next = pc.checked_add(4).ok_or("PC overflow")?;
                let target = (next & 0xf0000000) | ((word & 0x03ffffff) << 2);
                if executable(cold_code, target) {
                    fixups.insert(0x10000000 | offset);
                } else if !executable(resident_code, target) {
                    return Err("undeclared or non-executable direct target".into());
                }
            }
        }
    }
    for relocation in relocations {
        let offset = relocation
            .address
            .checked_sub(linked)
            .ok_or("relocation offset")?;
        if offset & 3 != 0 {
            return Err("unaligned relocation".into());
        }
        let word = *image.get(offset as usize / 4).ok_or("relocation bounds")?;
        let self_target = cold.iter().find(|(i, _)| *i == relocation.target_section);
        let target = self_target
            .or_else(|| {
                resident
                    .iter()
                    .find(|(i, _)| *i == relocation.target_section)
            })
            .ok_or("undeclared cold dependency")?;
        if relocation.target_address < target.1.start || relocation.target_address > target.1.end {
            return Err("relocation symbol outside declared owner".into());
        }
        let kind = match relocation.kind {
            2 => {
                if word < target.1.start || word > target.1.end {
                    return Err("word target bounds".into());
                }
                4
            }
            // Anywhere, a self HI16/LO16 is relocated by its group (`self_groups`).
            5 | 6 if anywhere && self_target.is_some() => continue,
            5 => {
                let addresses = if self_target.is_some() {
                    vec![self_window_address(
                        linked,
                        word,
                        relocation.kind,
                        &target.1,
                    )?]
                } else {
                    hi_lo_address(linked, image, relocation, relocations).map_err(|e| {
                        format!(
                            "{e} at {:#010x} target {:#010x}",
                            relocation.address, relocation.target_address
                        )
                    })?
                };
                if let Some(address) = addresses
                    .iter()
                    .find(|&&address| address < target.1.start || address > target.1.end)
                {
                    return Err(format!(
                        "HI16 target bounds at {:#010x}: {address:#010x}",
                        relocation.address
                    ));
                }
                if self_target.is_some() && word & 0xffff != overlay::window(linked) >> 16 {
                    return Err("self HI16 window".into());
                }
                2
            }
            6 => {
                let addresses = if self_target.is_some() {
                    vec![self_window_address(
                        linked,
                        word,
                        relocation.kind,
                        &target.1,
                    )?]
                } else {
                    hi_lo_address(linked, image, relocation, relocations).map_err(|e| {
                        format!(
                            "{e} at {:#010x} target {:#010x}",
                            relocation.address, relocation.target_address
                        )
                    })?
                };
                if let Some(address) = addresses
                    .iter()
                    .find(|&&address| address < target.1.start || address > target.1.end)
                {
                    return Err(format!(
                        "LO16 target bounds at {:#010x}: {address:#010x}",
                        relocation.address
                    ));
                }
                3
            }
            // R_MIPS_NONE: `arm_direct_access_guard` leaves one in the code that arms the guard.
            0 | 4 => continue,
            10 if self_target.is_some() => {
                let target = relocation
                    .address
                    .checked_add(4)
                    .and_then(|pc| pc.checked_add_signed((word as u16 as i16 as i32) << 2))
                    .ok_or("PC16 overflow")?;
                if !executable(cold_code, target) {
                    return Err("PC16 target is not cold code".into());
                }
                continue;
            }
            10 => return Err("cross-cold or resident PC16 unsupported".into()),
            _ => return Err("unsupported MIPS relocation".into()),
        };
        if self_target.is_some() {
            fixups.insert((kind << 28) | offset);
        }
    }
    let mut fixups = fixups.into_iter().collect::<Vec<_>>();
    if !anywhere {
        return Ok((fixups, 0));
    }
    let (groups, align) = self_groups(linked, image, cold, relocations)?;
    fixups.extend(groups);
    Ok((fixups, align))
}

/// Where a packed image may be installed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Placement {
    /// Inside one signed-low 64 KiB window: every self HI16 carries the window
    /// (`overlay::MAGIC` packages, the form every existing loader applies).
    #[default]
    Window,
    /// Anywhere, at any word address: each self `lui` is relocated with the
    /// carry of the LO16s it serves (`overlay::MAGIC_ANYWHERE` packages).
    Anywhere,
}

// Anywhere, each self `lui` is a group: the HI16 record, then a record for
// every LO16 its value reaches (by the table pairing, or by data flow for a
// shared `lui`, every direct and escaping source). The loader writes the
// `lui` from its first member's carry and checks every other member's carry
// against it; each LO16 is written once (kind 3) and only checked where a
// later group reaches it again (kind 6). The targets of one group sit in one
// signed window at the link address; the returned alignment keeps them in
// one wherever the image is installed (`overlay::group_align`).
fn self_groups(
    linked: u32,
    image: &[u32],
    cold: &[(u16, Range<u32>)],
    all: &[Relocation],
) -> Result<(Vec<u32>, u32), String> {
    use std::collections::BTreeMap;
    let owner = |r: &Relocation| {
        cold.iter()
            .find(|(i, _)| *i == r.target_section)
            .map(|(_, range)| range)
    };
    let word = |r: &Relocation| {
        r.address
            .checked_sub(linked)
            .filter(|offset| offset & 3 == 0)
            .and_then(|offset| image.get(offset as usize / 4))
            .copied()
            .ok_or_else(|| format!("self HI/LO site bounds at {:#010x}", r.address))
    };
    // Group head (index in `all`) to its LO16 members (indices in `all`).
    let mut groups = BTreeMap::<usize, BTreeSet<usize>>::new();
    for (index, low) in all.iter().enumerate() {
        if low.kind != 6 || owner(low).is_none() {
            continue;
        }
        let lo = word(low)?;
        if !matches!(lo >> 26, 8 | 9 | 32..=38 | 40..=43 | 46) || (lo >> 21) & 31 == 0 {
            return Err(format!(
                "unsupported self LO16 instruction at {:#010x}",
                low.address
            ));
        }
        let mut sources = (0..index)
            .filter(|&i| all[i].kind == 5 && table_low(i, all) == Some(index))
            .collect::<Vec<_>>();
        if sources.is_empty() {
            let (reached, escaped) = shared_lui_sources(linked, image, low, all, lo)?;
            sources = reached.into_iter().chain(escaped).map(|(i, _)| i).collect();
        }
        if sources.is_empty() {
            return Err(format!(
                "self LO16 missing matching HI16 register at {:#010x}",
                low.address
            ));
        }
        for source in sources {
            groups.entry(source).or_default().insert(index);
        }
    }
    let mut align = 4;
    let mut ordered = Vec::new();
    for (index, high) in all.iter().enumerate() {
        if high.kind != 5 || owner(high).is_none() {
            continue;
        }
        let hi = word(high)?;
        if hi >> 26 != 15 || (hi >> 16) & 31 == 0 {
            return Err(format!(
                "unsupported self HI16 instruction at {:#010x}",
                high.address
            ));
        }
        let members = groups
            .remove(&index)
            .ok_or_else(|| format!("self HI16 missing matching LO16 at {:#010x}", high.address))?;
        let mut targets = Vec::new();
        for &member in &members {
            let low = &all[member];
            let target = (hi << 16).wrapping_add(word(low)? as u16 as i16 as i32 as u32);
            let range = owner(low).ok_or("self LO16 owner")?;
            if target < range.start || target > range.end {
                return Err(format!(
                    "self HI16/LO16 target bounds at {:#010x}: {target:#010x}",
                    low.address
                ));
            }
            targets.push(target);
        }
        let low = *targets.iter().min().ok_or("empty self HI16 group")?;
        let high_target = *targets.iter().max().ok_or("empty self HI16 group")?;
        align = align.max(overlay::group_align(low, high_target));
        let mut members = members
            .into_iter()
            .map(|member| all[member].address - linked)
            .collect::<Vec<_>>();
        members.sort_unstable();
        ordered.push((high.address - linked, members));
    }
    // A shared-`lui` source that is not itself a self HI16 relocation.
    if let Some((&index, _)) = groups.iter().next() {
        return Err(format!(
            "self LO16 source at {:#010x} is not a self HI16",
            all[index].address
        ));
    }
    ordered.sort_unstable();
    let mut written = BTreeSet::new();
    let mut fixups = Vec::new();
    for (high, members) in ordered {
        fixups.push((overlay::HI16_GROUP << 28) | high);
        for low in members {
            let kind = if written.insert(low) {
                overlay::LO16
            } else {
                overlay::LO16_CHECK
            };
            fixups.push((kind << 28) | low);
        }
    }
    Ok((fixups, align))
}

// A selected self image is admitted wholly inside one signed-low window.
// Every HI therefore carries that same window; each signed LO identifies its
// exact owned address independently, including across compiler loop scheduling.
fn self_window_address(
    linked: u32,
    word: u32,
    kind: u8,
    owner: &Range<u32>,
) -> Result<u32, String> {
    let window = overlay::window(linked);
    if owner.is_empty()
        || overlay::window(owner.start) != window
        || overlay::window(owner.end - 1) != window
    {
        return Err("self owner crosses signed-low window".into());
    }
    match kind {
        5 if word >> 26 == 15 && (word >> 16) & 31 != 0 && word & 0xffff == window >> 16 => {
            Ok(owner.start)
        }
        6 if matches!(word>>26,8|9|32..=38|40..=43|46) && (word >> 21) & 31 != 0 => {
            let address = window.wrapping_add_signed(word as u16 as i16 as i32);
            if address < owner.start || address > owner.end {
                return Err("self LO16 target bounds".into());
            }
            Ok(address)
        }
        _ => Err("unsupported self HI16/LO16 instruction or window".into()),
    }
}

// The linker's own HI16/LO16 pairing (o32 REL, as ld and lld resolve it): a
// HI16 takes the first LO16 after it in the same relocation table against the
// same symbol. The assembler emits each HI16 just ahead of the LO16 that
// completes it, wherever the compiler scheduled the two instructions: a `lui`
// hoisted into a branch delay slot or to the end of a loop body still has its
// LO16 next in the table. The address the pair forms is the symbol plus addend
// that the linker resolved, so it needs no proof from the instruction stream.
fn table_low(index: usize, all: &[Relocation]) -> Option<usize> {
    let high = &all[index];
    (index + 1..all.len()).find(|&i| {
        all[i].kind == 6
            && all[i].target_section == high.target_section
            && all[i].target_address == high.target_address
    })
}

// Every address the pair can form: one for a HI16 and for a LO16 a HI16
// completes, one for each `lui` reaching a shared-`lui` LO16.
fn hi_lo_address(
    linked: u32,
    image: &[u32],
    relocation: &Relocation,
    all: &[Relocation],
) -> Result<Vec<u32>, String> {
    let at = |r: &Relocation| {
        r.address
            .checked_sub(linked)
            .and_then(|offset| image.get(offset as usize / 4))
            .copied()
            .ok_or_else(|| "HI/LO site bounds".to_string())
    };
    let lui = |r: &Relocation| at(r).is_ok_and(|word| word >> 26 == 15);
    // `relocation` must be an element of `all`, not an equal copy: a table can hold two equal
    // HI16 entries, and only the position says which LO16 pairs with which.
    let index = all
        .iter()
        .position(|r| std::ptr::eq(r, relocation))
        .ok_or("HI/LO relocation not in its table")?;
    let current = at(relocation)?;
    let (high, low) = if relocation.kind == 5 {
        if !lui(relocation) {
            return Err("HI16 is not LUI".into());
        }
        let low = table_low(index, all).ok_or("HI16 missing matching LO16")?;
        (current, at(&all[low])?)
    } else if let Some(high) = (0..index)
        .rev()
        .find(|&i| all[i].kind == 5 && table_low(i, all) == Some(index))
    {
        if !lui(&all[high]) {
            return Err("HI16 is not LUI".into());
        }
        (at(&all[high])?, current)
    } else {
        return shared_lui_addresses(linked, image, relocation, all, current);
    };
    Ok(vec![
        ((high & 0xffff) << 16).wrapping_add(low as u16 as i16 as i32 as u32)
    ])
}

// A LO16 no HI16 completes reuses a `lui` the compiler shared with other
// pairs, possibly one `lui` per path into it. Only the instruction stream says
// which: every compatible `lui` of the base register whose value reaches this
// LO16 along some control-flow path is a source, and the caller checks every
// address they form. A `lui` of another register counts only through the
// bounded straight-line indexed proof.
fn shared_lui_addresses(
    linked: u32,
    image: &[u32],
    relocation: &Relocation,
    all: &[Relocation],
    low: u32,
) -> Result<Vec<u32>, String> {
    let (reached, escaped) = shared_lui_sources(linked, image, relocation, all, low)?;
    // A `lui` whose register leaves through an indirect jump may reach this
    // LO16 by a path no instruction names; when no direct path explains the
    // base, each such `lui` must form an in-bounds address too.
    let sources = if reached.is_empty() { escaped } else { reached };
    let addresses = sources
        .into_iter()
        .map(|(_, address)| address)
        .collect::<BTreeSet<_>>();
    if addresses.is_empty() {
        return Err("LO16 missing matching HI16 register".into());
    }
    Ok(addresses.into_iter().collect())
}

/// The candidate `lui`s of a shared-`lui` LO16 as (index in `all`, address the
/// pair forms): those whose value reaches it along a direct path, and those
/// whose register leaves through an indirect jump or a branch out of the image.
type Sources = Vec<(usize, u32)>;
fn shared_lui_sources(
    linked: u32,
    image: &[u32],
    relocation: &Relocation,
    all: &[Relocation],
    low: u32,
) -> Result<(Sources, Sources), String> {
    let index = |address: u32| {
        address
            .checked_sub(linked)
            .map(|offset| offset as usize / 4)
            .filter(|&i| i < image.len())
    };
    let goal = index(relocation.address).ok_or("HI/LO site bounds")?;
    let base = ((low >> 21) & 31) as usize;
    let mut reached = Vec::new();
    let mut escaped = Vec::new();
    for (at, high) in all.iter().enumerate().filter(|(_, r)| {
        r.kind == 5
            && r.target_section == relocation.target_section
            && r.target_address == relocation.target_address
    }) {
        let Some((start, &word)) = index(high.address).and_then(|i| Some((i, image.get(i)?)))
        else {
            continue;
        };
        if word >> 26 != 15 {
            continue;
        }
        let address = ((word & 0xffff) << 16).wrapping_add(low as u16 as i16 as i32 as u32);
        let origin = ((word >> 16) & 31) as usize;
        if base == 0 || origin != base {
            if high.address < relocation.address
                && base_reaches_low(linked, image, high, relocation)
            {
                reached.push((at, address));
            }
            continue;
        }
        match lui_reaches(linked, image, start, base, goal) {
            Reach::Yes => reached.push((at, address)),
            Reach::Unknown => escaped.push((at, address)),
            Reach::No => {}
        }
    }
    Ok((reached, escaped))
}

enum Reach {
    Yes,
    No,
    Unknown,
}

// The GPR an R3000 instruction writes, 0 when none. `jal`, `jalr` and the
// linking REGIMM branches write $31 (`jalr` its rd); COPz moves write rt.
fn written(word: u32) -> usize {
    let (op, rs, rt, rd) = (
        word >> 26,
        (word >> 21) & 31,
        ((word >> 16) & 31) as usize,
        ((word >> 11) & 31) as usize,
    );
    match op {
        0 => match word & 63 {
            8 | 12 | 13 | 17 | 19 | 24..=27 => 0,
            _ => rd,
        },
        1 if rt & 16 != 0 => 31,
        3 => 31,
        8..=15 | 32..=38 => rt,
        16..=19 if rs == 0 || rs == 2 => rt,
        _ => 0,
    }
}

// Whether the value a `lui` at `start` puts in `register` reaches the
// instruction at `goal` unchanged on some path. The walk follows fall-through,
// branch delay slots and direct branch and jump targets; it stops where the
// register is written, at `jr $ra`, and after a call unless the register is
// callee-saved. An indirect jump or a branch out of the image makes the
// answer unknown rather than no.
fn lui_reaches(linked: u32, image: &[u32], start: usize, register: usize, goal: usize) -> Reach {
    // Successors of a control transfer at `at`, after its delay slot ran.
    // `None` for an instruction that is not a transfer.
    let transfer = |at: usize, unknown: &mut bool| -> Option<Vec<usize>> {
        let word = image[at];
        let (op, rs, rt) = (word >> 26, (word >> 21) & 31, (word >> 16) & 31);
        let pc = linked.wrapping_add(at as u32 * 4);
        let branch = pc
            .wrapping_add(4)
            .wrapping_add(((word as u16 as i16 as i32) << 2) as u32);
        let jump = (pc.wrapping_add(4) & 0xf000_0000) | ((word & 0x03ff_ffff) << 2);
        let callee_saved = matches!(register, 16..=23 | 28..=30);
        let resume = if callee_saved { vec![at + 2] } else { vec![] };
        let mut target = |address: u32| {
            let offset = address.wrapping_sub(linked);
            if offset & 3 != 0 || offset as usize / 4 >= image.len() {
                *unknown = true;
                None
            } else {
                Some(offset as usize / 4)
            }
        };
        Some(match op {
            0 if word & 63 == 8 => {
                if rs != 31 {
                    *unknown = true;
                }
                vec![]
            }
            0 if word & 63 == 9 => resume,
            // `bal` always calls; a conditional linking branch can fall through.
            1 if rs == 0 && rt == 17 => resume,
            1 if rt & 16 != 0 => vec![at + 2],
            1 => [target(branch), Some(at + 2)]
                .into_iter()
                .flatten()
                .collect(),
            2 => target(jump).into_iter().collect(),
            3 => resume,
            4 if rs == 0 && rt == 0 => target(branch).into_iter().collect(),
            4..=7 => [target(branch), Some(at + 2)]
                .into_iter()
                .flatten()
                .collect(),
            16..=19 if rs == 8 => [target(branch), Some(at + 2)]
                .into_iter()
                .flatten()
                .collect(),
            _ => return None,
        })
    };
    let mut unknown = false;
    let mut visited = BTreeSet::new();
    // A `lui` in a delay slot continues where the branch before it goes.
    let mut work = match start
        .checked_sub(1)
        .and_then(|at| transfer(at, &mut unknown))
    {
        Some(next) => next,
        None => vec![start + 1],
    };
    while let Some(at) = work.pop() {
        if at >= image.len() {
            unknown = true;
            continue;
        }
        if !visited.insert(at) {
            continue;
        }
        if at == goal {
            return Reach::Yes;
        }
        let word = image[at];
        let Some(next) = transfer(at, &mut unknown) else {
            if written(word) != register {
                work.push(at + 1);
            }
            continue;
        };
        // The delay slot runs before the transfer takes effect; a link
        // register write lands before it too.
        if written(word) == register {
            continue;
        }
        if at + 1 == goal {
            return Reach::Yes;
        }
        if image
            .get(at + 1)
            .is_some_and(|&slot| written(slot) == register)
        {
            continue;
        }
        work.extend(next);
    }
    if unknown {
        Reach::Unknown
    } else {
        Reach::No
    }
}

// A compiler jump-table address can add its runtime index before the LO16
// load. Prove the LUI contribution survives that straight-line affine path;
// never pair unrelated registers merely because their relocation symbols match.
fn base_reaches_low(linked: u32, image: &[u32], high: &Relocation, low: &Relocation) -> bool {
    let Some(start) = high.address.checked_sub(linked).map(|v| v as usize / 4) else {
        return false;
    };
    let Some(end) = low.address.checked_sub(linked).map(|v| v as usize / 4) else {
        return false;
    };
    let (Some(&lui), Some(&lo)) = (image.get(start), image.get(end)) else {
        return false;
    };
    if end <= start || lui >> 26 != 15 {
        return false;
    }
    let origin = ((lui >> 16) & 31) as usize;
    let target = ((lo >> 21) & 31) as usize;
    if origin == 0 || target == 0 {
        return false;
    }
    // Preserve the existing direct-base form; the additional indexed form is
    // bounded and rejects any control transfer or lost register contribution.
    if origin == target {
        return true;
    }
    if end - start > 32 {
        return false;
    }
    // 0 independent, 1 exactly one contribution, 2 unsupported/multiple.
    // Unsupported dependence must never become an independent index again.
    let mut carries = [0u8; 32];
    carries[origin] = 1;
    let mut special = [0u8; 2];
    for &instruction in &image[start + 1..end] {
        let op = instruction >> 26;
        let rs = ((instruction >> 21) & 31) as usize;
        let rt = ((instruction >> 16) & 31) as usize;
        let rd = ((instruction >> 11) & 31) as usize;
        if (1..=7).contains(&op) {
            return false;
        }
        if op == 0 {
            let function = instruction & 63;
            if function == 8 || function == 9 {
                return false;
            }
            let contribution = if function == 33 {
                if carries[rs] == 0 {
                    carries[rt]
                } else if carries[rt] == 0 {
                    carries[rs]
                } else {
                    2
                }
            } else if function == 37 && (rs == 0 || rt == 0) {
                carries[rs].max(carries[rt])
            } else if function == 16 || function == 18 {
                special[(function == 18) as usize]
            } else {
                let source = if function <= 7 {
                    carries[rt]
                } else {
                    carries[rs].max(carries[rt])
                };
                if source == 0 {
                    0
                } else {
                    2
                }
            };
            if function == 17 || function == 19 {
                special[(function == 19) as usize] = carries[rs];
            }
            if [24, 25, 26, 27].contains(&function) {
                special = [if carries[rs].max(carries[rt]) == 0 {
                    0
                } else {
                    2
                }; 2];
            }
            if ![17, 19, 24, 25, 26, 27].contains(&function) && rd != 0 {
                carries[rd] = contribution
            }
        } else if (8..=15).contains(&op) || (32..=38).contains(&op) {
            if rt != 0 {
                carries[rt] = if op == 15 || carries[rs] == 0 { 0 } else { 2 }
            }
        } else if !(40..=46).contains(&op) {
            return false;
        }
    }
    carries[target] == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_cold_call_names_both_sides_and_only_exact_entries() {
        let entry = Symbol {
            name: "draw",
            address: 0x80100000,
            bytes: 32,
            kind: 2,
            section: 3,
        };
        let exports = [
            entry,
            Symbol {
                name: "alias",
                ..entry
            },
            entry,
        ];
        let report =
            |target| cold_call_error(".text", "helper", 0x80010124, ".room", target, &exports);
        assert_eq!(report(entry.address), "undeclared typed cold call at 0x80010124: .text helper -> .room alias | draw at 0x80100000");
        assert!(report(entry.address + 4).contains("<no entry symbol> at 0x80100004"));
    }
    fn hi(address: u32) -> Relocation {
        Relocation {
            address,
            kind: 5,
            target_section: 3,
            target_address: 0x8010_0000,
        }
    }
    fn lo(address: u32) -> Relocation {
        Relocation {
            kind: 6,
            ..hi(address)
        }
    }
    // A `lui` hoisted into a branch delay slot, its LO16 at the branch target,
    // and on the fall-through path a second `lui` of the same register whose own
    // LO16 is the next use of that register in straight-line order. The table
    // pairs each HI16 with the LO16 that completes it, so neither path is mixed.
    fn hoisted_hi16_image(low: u32) -> [u32; 9] {
        [
            0x1480_0005,       // bne $4, $0, +5 (to word 6)
            0x3c01_8014,       // lui $1, 0x8014         HI16, delay slot
            0x3c01_8010,       // lui $1, 0x8010         HI16, fall-through
            0x2421_2d00,       // addiu $1, $1, 0x2d00   its LO16
            0x03e0_0008,       // jr $ra
            0,                 // nop
            0x8c22_0000 | low, // lw $2, low($1)         LO16 of the hoisted lui
            0x03e0_0008,       // jr $ra
            0,                 // nop
        ]
    }
    fn hoisted_hi16_references(image: &[u32]) -> Result<Vec<u32>, String> {
        let base = 0x8040_8000;
        let relocations = [hi(base + 4), lo(base + 24), hi(base + 8), lo(base + 12)];
        references(
            base,
            image,
            std::slice::from_ref(&(base..base + 36)),
            &[],
            &[(1, base..base + 36)],
            &[(3, 0x8010_0000..0x8014_0000)],
            &relocations,
        )
    }
    #[test]
    fn hi16_hoisted_into_a_delay_slot_pairs_with_its_branch_target_lo16() {
        // lui 0x8014 + -0x1000 = 0x8013f000, inside the owner. Pairing the
        // hoisted lui with the fall-through addiu would form 0x80142d00.
        assert!(hoisted_hi16_references(&hoisted_hi16_image(0xf000))
            .unwrap()
            .is_empty());
    }
    #[test]
    fn hi16_hoisted_into_a_delay_slot_still_refuses_its_real_out_of_bounds_pair() {
        // lui 0x8014 + 0x2000 = 0x80142000, past the owner's end.
        let error = hoisted_hi16_references(&hoisted_hi16_image(0x2000)).unwrap_err();
        assert_eq!(error, "HI16 target bounds at 0x80408004: 0x80142000");
        // A HI16 no LO16 completes is refused, never paired by position.
        let base = 0x8040_8000;
        let image = hoisted_hi16_image(0xf000);
        let unpaired = [lo(base + 24), hi(base + 4)];
        assert!(hi_lo_address(base, &image, &unpaired[1], &unpaired).is_err());
    }
    #[test]
    fn hi16_whose_lo16_is_behind_a_loop_back_edge_pairs() {
        // The shape panic=immediate-abort gave a game module: `lui $gp` in a branch delay slot at
        // the end of a loop body, `sw $18, -0x31ec($gp)` at the loop head, a backward `j` between.
        // The assembler lists the HI16 just ahead of its LO16, whatever their addresses.
        let base = 0x8050_8558;
        let jump = 0x0800_0000 | ((base & 0x0fff_ffff) >> 2);
        let image = [0xaf92_ce14, 0, 0x3c1c_801d, jump, 0];
        let relocations = [
            Relocation {
                address: base + 8,
                kind: 5,
                target_section: 3,
                target_address: 0x8011_06e0,
            },
            Relocation {
                address: base,
                kind: 6,
                target_section: 3,
                target_address: 0x8011_06e0,
            },
        ];
        for relocation in &relocations {
            assert_eq!(
                hi_lo_address(base, &image, relocation, &relocations).unwrap(),
                vec![0x801c_ce14]
            );
        }
    }
    #[test]
    fn indexed_resident_jump_table_retains_its_proven_lui_base() {
        // Exact instruction shape from the CS title consumer's 0x8040a834
        // LUI through 0x8040a850 LO16 load. No retail content is involved.
        let base = 0x8040a834;
        let image = [
            0x3c02800a, 0x32560040, 0x32530010, 0x32512001, 0x325e4008, 0x00010880, 0x00220821,
            0x8c211cd0,
        ];
        let relocations = [
            Relocation {
                address: base,
                kind: 5,
                target_section: 3,
                target_address: 0x8009ac90,
            },
            Relocation {
                address: base + 28,
                kind: 6,
                target_section: 3,
                target_address: 0x8009ac90,
            },
        ];
        for relocation in &relocations {
            assert_eq!(
                hi_lo_address(base, &image, relocation, &relocations).unwrap(),
                vec![0x800a1cd0]
            );
        }
        assert!(references(
            base,
            &image,
            std::slice::from_ref(&(base..base + 32)),
            &[],
            &[(1, base..base + 32)],
            &[(3, 0x8009ac90..0x800a8728)],
            &relocations
        )
        .unwrap()
        .is_empty());
        // A LO16 no HI16 completes must prove its LUI base from the code.
        let shared = [relocations[1], relocations[0]];
        assert_eq!(
            hi_lo_address(base, &image, &shared[0], &shared).unwrap(),
            vec![0x800a1cd0]
        );
        for (index, word) in [(6, 0x00230821), (2, 0x24020009), (2, 0x10000000)] {
            let mut invalid = image;
            invalid[index] = word;
            assert!(hi_lo_address(base, &invalid, &shared[0], &shared).is_err());
        }
        let mut triple = image;
        triple[5] = 0x00421821; // addu r3,r2,r2
        triple[6] = 0x00620821; // addu r1,r3,r2
        assert!(hi_lo_address(base, &triple, &shared[0], &shared).is_err());
    }
    #[test]
    fn indexed_cold_table_seventeen_instruction_path() {
        // Compiler-emitted False Knight path, not an original game method.
        let base = 0x8040bc4c;
        let image = [
            0x3c028041, 0x0140a025, 0x0100f025, 0xafa10028, 0x96210020, 0, 0xafa1002c, 0x24010a0a,
            0xa7a1005c, 0x3c010a0a, 0xa3a0005e, 0x34210a0a, 0xafa10058, 0x92a10044, 0, 0x00010880,
            0x00220821, 0x8c21d6ac,
        ];
        let relocations = [
            Relocation {
                address: base,
                kind: 5,
                target_section: 3,
                target_address: 0x8040d480,
            },
            Relocation {
                address: base + 68,
                kind: 6,
                target_section: 3,
                target_address: 0x8040d480,
            },
        ];
        for relocation in &relocations {
            assert_eq!(
                hi_lo_address(base, &image, relocation, &relocations).unwrap(),
                vec![0x8040d6ac]
            );
        }
        let shared = [relocations[1], relocations[0]];
        assert_eq!(
            hi_lo_address(base, &image, &shared[0], &shared).unwrap(),
            vec![0x8040d6ac]
        );
        for (index, word) in [(8, 0x10000000), (8, 0x24020009)] {
            let mut invalid = image;
            invalid[index] = word;
            assert!(hi_lo_address(base, &invalid, &shared[0], &shared).is_err());
        }
        let mut triple = image;
        triple[15] = 0x00421821;
        triple[16] = 0x00620821;
        assert!(hi_lo_address(base, &triple, &shared[0], &shared).is_err());
        let mut too_long = vec![0; 34];
        too_long[0] = image[0];
        too_long[32] = image[16];
        too_long[33] = image[17];
        let mut distant = shared;
        distant[0].address = base + 132;
        assert!(hi_lo_address(base, &too_long, &distant[0], &distant).is_err());
    }
    // Shared-`lui` LO16 fixtures: the owner is 0x80100000..0x80140000, every
    // relocation is against its section symbol, and the last LO16 in the table
    // is one no HI16 completes.
    fn shared_lui_references(
        image: &[u32],
        relocations: &[Relocation],
    ) -> Result<Vec<u32>, String> {
        let base = 0x8040_8000;
        let end = base + 4 * image.len() as u32;
        references(
            base,
            image,
            std::slice::from_ref(&(base..end)),
            &[],
            &[(1, base..end)],
            &[(3, 0x8010_0000..0x8014_0000)],
            relocations,
        )
    }
    // The shape opt-level s gave a game function: the state base reaches the
    // shared LO16 from the first `lui` only; a nearer `lui` of the same
    // register on a path that returns is never its source.
    fn returning_path_image(far: u32, near: u32) -> [u32; 11] {
        [
            0x3c02_0000 | far,  // lui $2, far           HI16
            0x8c43_fff0,        // lw $3, -0x10($2)      its LO16
            0x1460_0005,        // bne $3, $0, +5 (to word 8)
            0,                  // nop
            0x3c02_0000 | near, // lui $2, near          HI16, nearer by address
            0xac40_fff0,        // sw $0, -0x10($2)      its LO16
            0x03e0_0008,        // jr $ra
            0,                  // nop
            0x8c44_7ff0,        // lw $4, 0x7ff0($2)     shared LO16
            0x03e0_0008,        // jr $ra
            0,                  // nop
        ]
    }
    const SHARED_BASE: u32 = 0x8040_8000;
    fn returning_path_relocations() -> [Relocation; 5] {
        let b = SHARED_BASE;
        [hi(b), lo(b + 4), hi(b + 16), lo(b + 20), lo(b + 32)]
    }
    #[test]
    fn shared_lui_lo16_pairs_with_the_lui_whose_path_reaches_it() {
        // 0x8011 + 0x7ff0 = 0x80117ff0 is in the owner; pairing by address took
        // the nearer 0x8014 and formed 0x80147ff0, past the owner's end.
        let image = returning_path_image(0x8011, 0x8014);
        let relocations = returning_path_relocations();
        assert!(shared_lui_references(&image, &relocations)
            .unwrap()
            .is_empty());
        assert_eq!(
            hi_lo_address(SHARED_BASE, &image, &relocations[4], &relocations).unwrap(),
            vec![0x8011_7ff0]
        );
        // The real source out of bounds still refuses.
        let image = returning_path_image(0x8014, 0x8011);
        assert_eq!(
            shared_lui_references(&image, &relocations).unwrap_err(),
            "LO16 target bounds at 0x80408020: 0x80147ff0"
        );
    }
    // One `lui` per path, both paths joining at the shared LO16.
    fn two_path_image(first: u32, second: u32) -> [u32; 12] {
        [
            0x1080_0005,          // beq $4, $0, +5 (to word 6)
            0,                    // nop
            0x3c02_0000 | first,  // lui $2, first         HI16
            0x8c43_fff0,          // lw $3, -0x10($2)      its LO16
            0x1000_0004,          // b +4 (to word 9)
            0,                    // nop
            0x3c02_0000 | second, // lui $2, second        HI16
            0x8c43_ffe0,          // lw $3, -0x20($2)      its LO16
            0,                    // nop, falls into the join
            0xac45_7ff0,          // sw $5, 0x7ff0($2)     shared LO16
            0x03e0_0008,          // jr $ra
            0,                    // nop
        ]
    }
    fn two_path_relocations() -> [Relocation; 5] {
        let b = SHARED_BASE;
        [hi(b + 8), lo(b + 12), hi(b + 24), lo(b + 28), lo(b + 36)]
    }
    #[test]
    fn shared_lui_lo16_reached_from_two_paths_checks_every_address() {
        let relocations = two_path_relocations();
        let image = two_path_image(0x8011, 0x8013);
        assert_eq!(
            hi_lo_address(SHARED_BASE, &image, &relocations[4], &relocations).unwrap(),
            vec![0x8011_7ff0, 0x8013_7ff0]
        );
        assert!(shared_lui_references(&image, &relocations)
            .unwrap()
            .is_empty());
        // Either path forming an address outside the owner refuses, whichever
        // `lui` is nearer: pairing by address passed the first of these.
        for (first, second) in [(0x8014, 0x8011), (0x8011, 0x8014)] {
            assert_eq!(
                shared_lui_references(&two_path_image(first, second), &relocations).unwrap_err(),
                "LO16 target bounds at 0x80408024: 0x80147ff0"
            );
        }
        // A write to the register on one path ends that path's claim.
        let mut image = two_path_image(0x8011, 0x8014);
        image[8] = 0x0080_1025; // or $2, $4, $0
        assert_eq!(
            hi_lo_address(SHARED_BASE, &image, &relocations[4], &relocations).unwrap(),
            vec![0x8011_7ff0]
        );
        // A call ends a caller-saved register's path too.
        let mut called = two_path_image(0x8011, 0x8014);
        called[7] = 0x0c00_0000; // jal 0, its delay slot a nop
        assert_eq!(
            hi_lo_address(SHARED_BASE, &called, &relocations[4], &relocations).unwrap(),
            vec![0x8011_7ff0]
        );
        image[2] = 0x2402_0001; // addiu $2, $0, 1: no `lui` reaches at all
        assert_eq!(
            hi_lo_address(SHARED_BASE, &image, &relocations[4], &relocations).unwrap_err(),
            "LO16 missing matching HI16 register"
        );
    }
    #[test]
    fn shared_lui_lo16_behind_an_indirect_jump_checks_every_escaping_lui() {
        // No direct path reaches the LO16; both `lui`s leave through `jr $3`,
        // so each may be its source and each must form an in-bounds address.
        let b = SHARED_BASE;
        let image = |first: u32, second: u32| {
            [
                0x3c02_0000 | first,  // lui $2, first
                0x8c43_fff0,          // lw $3, -0x10($2)
                0x0060_0008,          // jr $3
                0,                    // nop
                0x3c02_0000 | second, // lui $2, second
                0x8c43_ffe0,          // lw $3, -0x20($2)
                0x0060_0008,          // jr $3
                0,                    // nop
                0xac45_7ff0,          // sw $5, 0x7ff0($2)  shared LO16
                0x03e0_0008,          // jr $ra
                0,                    // nop
            ]
        };
        let relocations = [hi(b), lo(b + 4), hi(b + 16), lo(b + 20), lo(b + 32)];
        assert!(shared_lui_references(&image(0x8011, 0x8013), &relocations)
            .unwrap()
            .is_empty());
        assert_eq!(
            shared_lui_references(&image(0x8014, 0x8013), &relocations).unwrap_err(),
            "LO16 target bounds at 0x80408020: 0x80147ff0"
        );
    }
    #[test]
    fn self_window_relocations_survive_scheduling_and_loaded_low_sign_change() {
        let linked = 0x80408000;
        let owner = linked + 0x100..linked + 0x200;
        let mut image = vec![0; 128];
        image[0] = 0x3c158041;
        image[19] = 0x08000000 | ((linked + 100) >> 2) & 0x03ffffff;
        image[21] = 0x10400002;
        image[30] = 0x8c638110;
        image[31] = 0x8c6481e0;
        let relocations = [
            Relocation {
                address: linked,
                kind: 5,
                target_section: 3,
                target_address: owner.start,
            },
            Relocation {
                address: linked + 120,
                kind: 6,
                target_section: 3,
                target_address: owner.start,
            },
            Relocation {
                address: linked + 124,
                kind: 6,
                target_section: 3,
                target_address: owner.start,
            },
        ];
        let code = linked..linked + 128;
        let cold = [(1, code.clone()), (3, owner.clone())];
        let fixups = references(
            linked,
            &image,
            std::slice::from_ref(&code),
            &[],
            &cold,
            &[],
            &relocations,
        )
        .unwrap();
        assert!(fixups.contains(&0x20000000));
        assert!(fixups.contains(&0x30000078));
        assert!(fixups.contains(&0x3000007c));
        for loaded in [0x801d7d00, 0x801d9000] {
            overlay::placement(loaded, 0x200 + 136, true).unwrap();
            let high = overlay::relocate(image[0], 2, linked, loaded, 0).unwrap();
            for (index, offset) in [(30, 0x110), (31, 0x1e0)] {
                let low =
                    overlay::relocate(image[index], 3, linked, loaded, (index * 4) as u32).unwrap();
                let address = ((high & 0xffff) << 16).wrapping_add_signed(low as u16 as i16 as i32);
                assert_eq!(address, loaded + offset);
            }
        }
        for (index, word) in [
            (0, 0x3c158040),
            (0, 0x26b58041),
            (30, 0x34638110),
            (30, 0x8c638300),
        ] {
            let mut invalid = image.clone();
            invalid[index] = word;
            assert!(references(
                linked,
                &invalid,
                std::slice::from_ref(&code),
                &[],
                &cold,
                &[],
                &relocations
            )
            .is_err());
        }
        assert!(self_window_address(linked, image[0], 5, &(0x80418000..0x80418004)).is_err());
        let mut escaped = relocations;
        escaped[1].target_section = 99;
        assert!(references(
            linked,
            &image,
            std::slice::from_ref(&code),
            &[],
            &cold,
            &[],
            &escaped
        )
        .is_err());
    }
    // Anywhere fixups and alignment for a one-section image at `linked` whose self
    // relocations all target section 1 (the image itself).
    fn anywhere(linked: u32, image: &[u32], relocations: &[Relocation]) -> (Vec<u32>, u32) {
        let code = linked..linked + 4 * image.len() as u32;
        references_placed(
            linked,
            image,
            std::slice::from_ref(&code),
            &[],
            &[(1, code.clone())],
            &[],
            relocations,
            Placement::Anywhere,
        )
        .unwrap()
    }
    fn self_hi(address: u32, target: u32) -> Relocation {
        Relocation {
            address,
            kind: 5,
            target_section: 1,
            target_address: target,
        }
    }
    fn self_lo(address: u32, target: u32) -> Relocation {
        Relocation {
            kind: 6,
            ..self_hi(address, target)
        }
    }
    fn install(
        image: &[u32],
        fixups: &[u32],
        linked: u32,
        loaded: u32,
    ) -> Result<Vec<u32>, overlay::Error> {
        let mut image = image.to_vec();
        let mut relocator = overlay::Relocator::new(linked, loaded, true);
        for &fixup in fixups {
            relocator.apply(&mut image, fixup)?;
        }
        relocator.finish()?;
        Ok(image)
    }
    fn formed(high: u32, low: u32) -> u32 {
        (high << 16).wrapping_add(low as u16 as i16 as i32 as u32)
    }
    #[test]
    fn anywhere_image_straddling_a_window_packs_and_runs_where_it_lands() {
        // Linked across the window boundary at 0x80408000: a `lui` at 0x80407ff0 reaching
        // a table at 0x80408010, past the boundary, and one that reaches back below it.
        let linked = 0x8040_7ff0;
        let mut image = vec![0; 12];
        image[0] = 0x3c01_8041; // lui $1, 0x8041
        image[1] = 0x8c22_8010; // lw $2, -0x7ff0($1): 0x80408010
        image[2] = 0x3c03_8041; // lui $3, 0x8041
        image[3] = 0x2463_7ff8; // addiu $3, $3, 0x7ff8: 0x80417ff8
        let relocations = [
            self_hi(linked, linked),
            self_lo(linked + 4, linked),
            self_hi(linked + 8, linked),
            self_lo(linked + 12, linked),
        ];
        // 0x80417ff8 is not in the image: the composer refuses it.
        let code = linked..linked + 48;
        let refused = references_placed(
            linked,
            &image,
            std::slice::from_ref(&code),
            &[],
            &[(1, code.clone())],
            &[],
            &relocations,
            Placement::Anywhere,
        )
        .unwrap_err();
        assert!(refused.contains("target bounds"), "{refused}");
        image[2] = 0x3c03_8040; // lui $3, 0x8040: 0x80407ff8, below the boundary
        let (fixups, align) = anywhere(linked, &image, &relocations);
        assert_eq!(align, 4);
        assert_eq!(fixups, [0x5000_0000, 0x3000_0004, 0x5000_0008, 0x3000_000c]);
        // The window form refuses an owner across the boundary.
        assert!(references(
            linked,
            &image,
            std::slice::from_ref(&code),
            &[],
            &[(1, code.clone())],
            &[],
            &relocations
        )
        .is_err());
        for loaded in (0x8010_7f00u32..0x8010_8100).step_by(4) {
            let out = install(&image, &fixups, linked, loaded).unwrap();
            assert_eq!(formed(out[0], out[1]), loaded + 0x20);
            assert_eq!(formed(out[2], out[3]), loaded + 8);
        }
    }
    #[test]
    fn anywhere_shared_lui_with_two_carries_needs_more_than_word_alignment() {
        // One `lui` (0x80408000 + 0x7ffc table end) serving LO16s 4 bytes apart: wherever
        // the image puts 0x...7ffc on the boundary they need different high halves.
        let linked = 0x8040_0000;
        let image = vec![
            0x3c01_8041, // lui $1, 0x8041
            0x8c22_7ff8, // lw $2, 0x7ff8($1): 0x80417ff8 (table HI16 pair)
            0x8c23_7ffc, // lw $3, 0x7ffc($1): 0x80417ffc (shared `lui`)
            0x03e0_0008,
            0,
        ];
        let image = [image, vec![0; 0x8000 - 5]].concat();
        let relocations = [
            self_hi(linked, linked),
            self_lo(linked + 4, linked),
            self_lo(linked + 8, linked),
        ];
        let (fixups, align) = anywhere(linked, &image, &relocations);
        assert_eq!(align, 8);
        assert_eq!(fixups, [0x5000_0000, 0x3000_0004, 0x3000_0008]);
        // At the link residue modulo 8 both agree; 4 bytes off they cannot.
        assert!(install(&image, &fixups, linked, 0x8010_0000).is_ok());
        assert_eq!(
            install(&image, &fixups, linked, 0x8010_0004),
            Err(overlay::Error::Window)
        );
        // So `pack_placed` refuses such an image rather than ship it (the format has
        // no alignment field); the same pair on one word packs.
        let mut same_word = image.clone();
        same_word[2] = 0x8023_7ffb; // lb $3, 0x7ffb($1)
        assert_eq!(anywhere(linked, &same_word, &relocations).1, 4);
    }
    #[test]
    fn anywhere_carry_at_the_0x8000_boundary() {
        // lui/addiu forming 0x80407ffc and lui/lw forming 0x80408000 (a negative LO16).
        let linked = 0x8040_0000;
        let mut image = vec![0; 0x2004];
        image[0] = 0x3c04_8040; // lui $4, 0x8040
        image[1] = 0x2484_7ffc; // addiu $4, $4, 0x7ffc
        image[2] = 0x3c05_8041; // lui $5, 0x8041
        image[3] = 0x8ca6_8000; // lw $6, -0x8000($5)
        let relocations = [
            self_hi(linked, linked),
            self_lo(linked + 4, linked),
            self_hi(linked + 8, linked),
            self_lo(linked + 12, linked),
        ];
        let (fixups, _) = anywhere(linked, &image, &relocations);
        for loaded in [
            0x8010_0000,
            0x8010_0004,
            0x800f_8004,
            0x800f_8008,
            0x8010_8000,
        ] {
            let out = install(&image, &fixups, linked, loaded).unwrap();
            assert_eq!(formed(out[0], out[1]), loaded + 0x7ffc, "{loaded:#x}");
            assert_eq!(formed(out[2], out[3]), loaded + 0x8000, "{loaded:#x}");
        }
        // 0x800f8004 + 0x7ffc = 0x80100000: the low half is 0 and the high half carries.
        let out = install(&image, &fixups, linked, 0x800f_8004).unwrap();
        assert_eq!((out[0] & 0xffff, out[1] & 0xffff), (0x8010, 0));
    }
    #[test]
    fn anywhere_negative_lo16_and_a_lo16_two_luis_reach() {
        // The two-path shape: each path's `lui` with its own LO16, both reaching a shared
        // LO16 at the join, every LO16 negative and all three on one word.
        let linked = 0x8040_8000;
        let mut image = vec![0; 0x2400];
        image[..12].copy_from_slice(&[
            0x1080_0005, // beq $4, $0, +5
            0,
            0x3c02_8041, // lui $2, 0x8041
            0x8c43_fff0, // lw $3, -0x10($2): 0x8040fff0
            0x1000_0004, // b +4
            0,
            0x3c02_8041, // lui $2, 0x8041
            0x8443_fff2, // lh $3, -0xe($2): the same word
            0,
            0xac45_fff0, // sw $5, -0x10($2): 0x8040fff0
            0x03e0_0008,
            0,
        ]);
        let b = linked;
        let relocations = [
            self_hi(b + 8, b),
            self_lo(b + 12, b),
            self_hi(b + 24, b),
            self_lo(b + 28, b),
            self_lo(b + 36, b),
        ];
        let (fixups, align) = anywhere(linked, &image, &relocations);
        assert_eq!(align, 4);
        // The shared LO16 is written by the first group and checked by the second.
        assert_eq!(
            fixups,
            [
                0x5000_0008,
                0x3000_000c,
                0x3000_0024,
                0x5000_0018,
                0x3000_001c,
                0x6000_0024
            ]
        );
        for loaded in (0x8010_0000u32..0x8012_0000).step_by(0x1004) {
            let out = install(&image, &fixups, linked, loaded).unwrap();
            let delta = loaded.wrapping_sub(linked);
            for (high, low) in [(2, 3), (2, 9), (6, 7), (6, 9)] {
                assert_eq!(
                    formed(out[high], out[low]),
                    formed(image[high], image[low]).wrapping_add(delta)
                );
            }
        }
    }
    fn hardening_fixture() -> PackedImage<'static> {
        let base = 0x80408000;
        let jump = 0x08000000 | ((base >> 2) & 0x03ffffff);
        let mut image = vec![jump, 0, base, 0x48415a54, TRAMPOLINE_WORDS];
        image.extend([0; TRAMPOLINE_WORDS as usize]);
        let mut words = vec![overlay::MAGIC, 1, image.len() as u32, 2, 8];
        words.extend(image);
        words.extend([0x10000000, 0x40000008]);
        PackedImage {
            linked: base,
            code_end: 8,
            words,
            exports: Vec::new(),
            code_ranges: vec![base..base + 8, base + 20..base + 20 + 4 * TRAMPOLINE_WORDS],
            incoming: Vec::new(),
            sections: vec![1, 2],
            trampoline_words: TRAMPOLINE_WORDS,
        }
    }
    #[test]
    fn hardened_trampoline_jumps_and_jump_tables_get_final_self_fixups() {
        let original = hardening_fixture();
        let before = &original.words[5..10 + TRAMPOLINE_WORDS as usize];
        let mut after = before.to_vec();
        after[0] = 0x08000000 | (((original.linked + 20) >> 2) & 0x03ffffff);
        after[2] = original.linked + 20;
        after[5] = before[0];
        let fixups = hardened_fixups(&original, before, &after, Vec::new()).unwrap();
        assert_eq!(fixups, [0x10000000, 0x10000014, 0x40000008]);
    }
    #[test]
    fn moved_relocation_bearing_instruction_fails_publication() {
        let mut original = hardening_fixture();
        original.words[5] = 0x3c028041;
        original.words[6] = 0x24428000;
        original.words[3] = 2;
        original.words.truncate(10 + TRAMPOLINE_WORDS as usize);
        original.words.extend([0x20000000, 0x30000004]);
        let before = &original.words[5..10 + TRAMPOLINE_WORDS as usize];
        let mut after = before.to_vec();
        after[1] = 0;
        after[5] = before[1];
        assert!(hardened_fixups(&original, before, &after, Vec::new())
            .unwrap_err()
            .contains("relocation-bearing"));
    }
    #[test]
    fn resident_addend_crossing_symbol_signed_window_uses_actual_pair() {
        let base = 0x80408000;
        let image = [0x3c028014, 0x24428000];
        let relocations = [
            Relocation {
                address: base,
                kind: 5,
                target_section: 3,
                target_address: 0x80137ffc,
            },
            Relocation {
                address: base + 4,
                kind: 6,
                target_section: 3,
                target_address: 0x80137ffc,
            },
        ];
        assert!(references(
            base,
            &image,
            std::slice::from_ref(&(base..base + 8)),
            &[],
            &[(1, base..base + 8)],
            &[(3, 0x80010000..0x80180000)],
            &relocations
        )
        .unwrap()
        .is_empty());
    }
    #[test]
    fn omitted_incoming_section_cannot_hide_a_cold_pointer() {
        let relocation = Relocation {
            address: 0x80020000,
            kind: 2,
            target_section: 1,
            target_address: 0x80408000,
        };
        assert!(validate_incoming_owner(
            7,
            &[(3, 0x80010000..0x80018000)],
            &[(1, 0x80408000..0x80408040)],
            &[relocation]
        )
        .is_err());
    }
    #[test]
    fn fixed_resident_symbol_beyond_initial_section_window_is_unchanged() {
        let base = 0x80408000;
        let image = [0x3c028013, 0x24421234];
        let relocations = [
            Relocation {
                address: base,
                kind: 5,
                target_section: 3,
                target_address: 0x80131234,
            },
            Relocation {
                address: base + 4,
                kind: 6,
                target_section: 3,
                target_address: 0x80131234,
            },
        ];
        assert!(references(
            base,
            &image,
            std::slice::from_ref(&(base..base + 8)),
            &[],
            &[(1, base..base + 8)],
            &[(3, 0x80010000..0x80180000)],
            &relocations
        )
        .unwrap()
        .is_empty());
    }
    #[test]
    fn all_helpers_and_jump_table_self_references_are_retained() {
        let base = 0x80408000;
        let image = [0x0c004000, 0, 0x03e00008, 0, base, base + 8];
        let code = [base..base + 8, base + 8..base + 16];
        let cold = [(1, base..base + 16), (2, base + 16..base + 24)];
        let relocations = [
            Relocation {
                address: base + 16,
                kind: 2,
                target_section: 1,
                target_address: base,
            },
            Relocation {
                address: base + 20,
                kind: 2,
                target_section: 1,
                target_address: base + 8,
            },
        ];
        let fixups = references(
            base,
            &image,
            &code,
            std::slice::from_ref(&(0x80010000..0x80010020)),
            &cold,
            &[(3, 0x80010000..0x80010020)],
            &relocations,
        )
        .unwrap();
        assert_eq!(fixups, [0x40000010, 0x40000014]);
        let moved = fixups
            .iter()
            .map(|&fixup| {
                overlay::relocate(
                    image[(fixup & 0x0fffffff) as usize / 4],
                    fixup >> 28,
                    base,
                    0x80108000,
                    fixup & 0x0fffffff,
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(moved, [0x80108000, 0x80108008]);
    }
    #[test]
    fn cross_cold_and_non_executable_direct_targets_reject() {
        let base = 0x80408000;
        assert!(references(
            base,
            &[0x0c004000],
            std::slice::from_ref(&(base..base + 4)),
            &[],
            &[(1, base..base + 4)],
            &[],
            &[]
        )
        .is_err());
        let relocation = Relocation {
            address: base,
            kind: 2,
            target_section: 9,
            target_address: 0x80418000,
        };
        assert!(references(
            base,
            &[0x80418000],
            &[],
            &[],
            &[(1, base..base + 4)],
            &[],
            &[relocation]
        )
        .is_err());
        let relocation = Relocation {
            address: base,
            kind: 10,
            target_section: 3,
            target_address: 0x80010000,
        };
        assert!(references(
            base,
            &[0x10000000],
            std::slice::from_ref(&(base..base + 4)),
            &[],
            &[(1, base..base + 4)],
            &[(3, 0x80010000..0x80010020)],
            &[relocation]
        )
        .is_err());
    }
}
