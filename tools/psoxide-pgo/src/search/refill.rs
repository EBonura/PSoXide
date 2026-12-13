//! Restore an order after changes confined to cold gap fillers.
use super::{layout, Link, Pool, Result, Traces};
use std::collections::{HashMap, HashSet};

/// Prefer one section, then try pairs in pool order. Account for padding
/// before both fillers and before the retained section that follows them.
fn fill(
    link: &Link,
    pool: &Pool,
    used: &[bool],
    at: u32,
    align: u32,
    target: u32,
) -> Option<Vec<usize>> {
    let fits = |end: u32| end.checked_next_multiple_of(align) == Some(target);
    if fits(at) {
        return Some(Vec::new());
    }
    let end = |base: u32, k: usize| {
        base.checked_next_multiple_of(link.align[k])?
            .checked_add(link.sections[k].size)
    };
    let candidates = pool.0.iter().copied().filter(|&k| !used[k]);
    let mut first = Vec::new();
    for k in candidates.clone() {
        let Some(next) = end(at, k) else { continue };
        if fits(next) {
            return Some(vec![k]);
        }
        if next < target {
            first.push((k, next));
        }
    }
    for (k, next) in first {
        if let Some(j) = candidates
            .clone()
            .find(|&j| j != k && end(next, j).is_some_and(fits))
        {
            return Some(vec![k, j]);
        }
    }
    None
}

pub(super) fn seed(
    link: &Link,
    traces: &Traces,
    bound: &layout::Bound,
    old: &layout::Recorded,
) -> Result<Vec<usize>> {
    if old.start != link.start || bound.coverage.changed != 0 || bound.coverage.missing != 0 {
        return Err("refill needs an unchanged start and a fully bound profile".into());
    }
    let index: HashMap<_, _> = link
        .keys
        .iter()
        .enumerate()
        .filter_map(|(k, key)| Some((key.as_deref()?, k)))
        .collect();
    let mut seen = HashSet::new();
    let mut anchors = Vec::new();
    let mut used = vec![false; link.sections.len()];
    let mut previous_end = old.start;
    for entry in &old.entries {
        if entry.address < previous_end || entry.words == 0 || !seen.insert(&entry.key) {
            return Err("invalid or duplicate recorded entry".into());
        }
        previous_end = entry
            .words
            .checked_mul(4)
            .and_then(|n| entry.address.checked_add(n))
            .ok_or("invalid recorded range")?;
        if let Some(&k) = index.get(entry.key.as_str()) {
            if link.movable(k) && entry.matches(&link.sections[k], &link.image) {
                used[k] = true;
                anchors.push((k, entry.address));
            }
        }
    }
    for (k, &retained) in used.iter().enumerate() {
        if !retained
            && link.movable(k)
            && (!bound.counts[k].is_empty() || traces.executed.contains_key(&(k as u32)))
        {
            return Err(format!(
                "refill cannot preserve hot section {}",
                link.keys[k].as_deref().unwrap_or(&link.sections[k].name)
            )
            .into());
        }
    }
    let pool = Pool::new(link, traces);
    let mut listed = Vec::new();
    let mut at = link.start;
    for &(k, target) in &anchors {
        let gap = fill(link, &pool, &used, at, link.align[k], target)
            .ok_or_else(|| format!("no exact cold fill from {at:#x} to {target:#x}"))?;
        for j in gap {
            used[j] = true;
            listed.push(j);
        }
        listed.push(k);
        at = target
            .checked_add(link.sections[k].size)
            .ok_or("invalid section end")?;
    }
    let realized = link.realize(&listed);
    if anchors.is_empty() || anchors.iter().any(|&(k, target)| realized[k] != target) {
        return Err("refill could not restore recorded addresses".into());
    }
    println!(
        "refill: retained {} addresses, replaced {} stale entries with {} cold sections",
        anchors.len(),
        old.entries.len() - anchors.len(),
        listed.len() - anchors.len()
    );
    Ok(listed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::tests::{link, traces_for};
    use crate::search::{recorded, Event};

    fn fixture() -> (Link, Traces, layout::Bound, layout::Recorded) {
        let mut link = link(&[16, 32, 16, 12, 20]);
        let old = recorded(&link, &[0, 1, 2]);
        let traces = traces_for(
            &link,
            &[
                Event::Run {
                    pc: link.sections[0].start,
                    words: 4,
                },
                Event::Run {
                    pc: link.sections[2].start,
                    words: 4,
                },
            ],
        );
        link.keys[1] = None;
        let mut bound = layout::Bound {
            counts: vec![Vec::new(); 5],
            ..Default::default()
        };
        bound.counts[0] = vec![1; 4];
        bound.counts[2] = vec![1; 4];
        (link, traces, bound, old)
    }

    #[test]
    fn missing_filler_is_replaced_without_shifting_hot_code() {
        let (link, traces, bound, old) = fixture();
        let order = seed(&link, &traces, &bound, &old).unwrap();
        assert_eq!(order, [0, 4, 3, 2]);
        let restored = recorded(&link, &order);
        assert_eq!(old.entries[2], restored.entries[3]);
        assert_eq!(seed(&link, &traces, &bound, &restored).unwrap(), order);
    }

    #[test]
    fn no_reuse_or_substitution_of_hot_code() {
        let (mut link, traces, mut bound, mut old) = fixture();
        bound.counts[3] = vec![1; 3];
        assert!(seed(&link, &traces, &bound, &old).is_err());
        bound.counts[3].clear();
        link.sections[3].size = 16;
        assert!(seed(&link, &traces, &bound, &old).is_err());
        link.sections[3].size = 12;
        old.entries[0].hash ^= 1;
        bound.counts[0].clear();
        assert!(seed(&link, &traces, &bound, &old).is_err());
    }

    #[test]
    fn refuses_stale_profile_moved_start_and_duplicate_entries() {
        let (link, traces, mut bound, mut old) = fixture();
        bound.coverage.missing = 1;
        assert!(seed(&link, &traces, &bound, &old).is_err());
        bound.coverage.missing = 0;
        old.start -= 4;
        assert!(seed(&link, &traces, &bound, &old).is_err());
        old.start += 4;
        old.entries[1].key = old.entries[0].key.clone();
        assert!(seed(&link, &traces, &bound, &old).is_err());
    }

    #[test]
    fn padding_before_and_after_a_single_filler_counts() {
        let mut link = link(&[12]);
        link.align[0] = 16;
        let pool = Pool(vec![0]);
        assert_eq!(fill(&link, &pool, &[false], 4, 16, 32), Some(vec![0]));
        assert_eq!(fill(&link, &pool, &[true], 4, 16, 32), None);
        assert_eq!(fill(&link, &pool, &[false], 4, 16, 16), Some(vec![]));
    }
}
