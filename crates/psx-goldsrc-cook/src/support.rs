// SPDX-License-Identifier: GPL-2.0-or-later
//! What a port does with each entity class of a map: a catalogue the game keeps, and the report
//! of a map against it. A catalogue row is `classname|status|note`, `#` starts a comment.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;

use crate::ents::ent_value;

/// How far a class is supported.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Support {
    /// Works in the game.
    Runtime,
    /// Works, not exactly as the original.
    Approximated,
    /// Used up by the cook.
    CookOnly,
    /// Left out on purpose.
    Intentional,
    /// Missing, and play differs.
    MissingGameplay,
    /// Missing, and only the look differs.
    MissingVisual,
    /// Not in the catalogue.
    Unknown,
}

impl Support {
    /// The word for it in a catalogue and a report.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Runtime => "runtime",
            Self::Approximated => "approximated",
            Self::CookOnly => "cook_only",
            Self::Intentional => "intentional",
            Self::MissingGameplay => "missing_gameplay",
            Self::MissingVisual => "missing_visual",
            Self::Unknown => "unknown",
        }
    }
}

fn parse_status(raw: &str) -> Support {
    match raw {
        "runtime" => Support::Runtime,
        "approximated" => Support::Approximated,
        "cook_only" => Support::CookOnly,
        "intentional" => Support::Intentional,
        "missing_gameplay" => Support::MissingGameplay,
        "missing_visual" => Support::MissingVisual,
        _ => Support::Unknown,
    }
}

/// The support of a class in `catalog`.
#[must_use]
pub fn classify(catalog: &str, classname: &str) -> Support {
    catalog
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.splitn(3, '|');
            Some((fields.next()?, fields.next()?))
        })
        .find(|(known, _)| known.eq_ignore_ascii_case(classname))
        .map(|(_, status)| parse_status(status))
        .unwrap_or(Support::Unknown)
}

/// Counts the classes of a map, adds a `map,class,count,status` row for each to the report file and
/// prints the sums. The map's name is `MAP_NAME` from the environment, or the file's.
///
/// # Errors
///
/// A class is not in the catalogue and `strict` is set, or the report cannot be written.
pub fn audit(
    catalog: &str,
    entity_text: &str,
    map_path: &str,
    report_path: Option<&str>,
    strict: bool,
) -> Result<(), String> {
    let mut counts = BTreeMap::<String, usize>::new();
    for block in entity_text.split('{') {
        let Some(classname) = ent_value(block, "classname") else {
            continue;
        };
        if !classname.is_empty() {
            *counts.entry(classname.to_string()).or_default() += 1;
        }
    }

    let map = std::env::var("MAP_NAME").unwrap_or_else(|_| {
        Path::new(map_path)
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or("unknown")
            .to_string()
    });
    let unknown = counts
        .keys()
        .filter(|classname| classify(catalog, classname) == Support::Unknown)
        .cloned()
        .collect::<Vec<_>>();
    if strict && !unknown.is_empty() {
        return Err(format!(
            "{map}: entity coverage catalog has unknown classnames: {}",
            unknown.join(", ")
        ));
    }

    if let Some(path) = report_path {
        let mut report = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| format!("open entity coverage report {path}: {error}"))?;
        for (classname, count) in &counts {
            writeln!(
                report,
                "{map},{classname},{count},{}",
                classify(catalog, classname).name()
            )
            .map_err(|error| format!("write entity coverage report {path}: {error}"))?;
        }
    }

    let mut by_status = BTreeMap::<Support, usize>::new();
    for (classname, count) in counts {
        *by_status.entry(classify(catalog, &classname)).or_default() += count;
    }
    eprintln!(
        "  entity coverage: {} runtime, {} approximated, {} cook-only, {} missing gameplay, {} missing visual, {} unknown",
        by_status.get(&Support::Runtime).copied().unwrap_or(0),
        by_status.get(&Support::Approximated).copied().unwrap_or(0),
        by_status.get(&Support::CookOnly).copied().unwrap_or(0),
        by_status
            .get(&Support::MissingGameplay)
            .copied()
            .unwrap_or(0),
        by_status
            .get(&Support::MissingVisual)
            .copied()
            .unwrap_or(0),
        by_status.get(&Support::Unknown).copied().unwrap_or(0),
    );
    Ok(())
}

/// Every row has three fields, a status this module knows, and a class no other row has.
///
/// # Errors
///
/// The first row that breaks this.
pub fn check_catalog(catalog: &str) -> Result<(), String> {
    let mut names = BTreeSet::new();
    for line in catalog
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
    {
        let fields = line.split('|').collect::<Vec<_>>();
        if fields.len() != 3 {
            return Err(format!("bad entity-support row: {line}"));
        }
        if !names.insert(fields[0].to_ascii_lowercase()) {
            return Err(format!("duplicate: {line}"));
        }
        if parse_status(fields[1]) == Support::Unknown {
            return Err(format!("bad status: {line}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CATALOG: &str = "# class|status|note\nlight|cook_only|baked\nfunc_wall|runtime|\n";

    #[test]
    fn unknown_class_is_never_silently_promoted() {
        assert_eq!(classify(CATALOG, "FUNC_WALL"), Support::Runtime);
        assert_eq!(classify(CATALOG, "light"), Support::CookOnly);
        assert_eq!(classify(CATALOG, "new_unreviewed_entity"), Support::Unknown);
        let map = "{\"classname\" \"new_unreviewed_entity\"}";
        assert!(audit(CATALOG, map, "x.bsp", None, false).is_ok());
        assert!(audit(CATALOG, map, "x.bsp", None, true).is_err());
    }

    #[test]
    fn a_catalogue_has_unique_well_formed_rows() {
        assert_eq!(check_catalog(CATALOG), Ok(()));
        for bad in ["light|runtime", "a|runtime|\nA|runtime|", "a|fine|"] {
            assert!(check_catalog(bad).is_err(), "{bad}");
        }
    }
}
