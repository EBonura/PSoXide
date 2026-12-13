//! Frame pacing from the display flip intervals reported by psoxide-pgo.

/// Parse a nonempty VBlank histogram such as `1:748,2:27`.
/// Reject zero durations, duplicate bins and counts whose sum would overflow.
#[must_use]
pub fn parse_vblanks(text: &str) -> Option<Vec<(u64, u64)>> {
    let mut bins = Vec::new();
    let mut total = 0u64;
    for pair in text.split(',') {
        let (duration, count) = pair.split_once(':')?;
        let duration = duration.parse::<u64>().ok()?;
        let count = count.parse::<u64>().ok()?;
        if duration == 0 || count == 0 || bins.iter().any(|&(d, _)| d == duration) {
            return None;
        }
        total = total.checked_add(count)?;
        bins.push((duration, count));
    }
    Some(bins)
}

/// Frames on screen for more than `budget` VBlanks, and total complete intervals.
/// Takes the validated bins from [`parse_vblanks`].
#[must_use]
pub fn missed(histogram: &[(u64, u64)], budget: u64) -> (u64, u64) {
    let over = histogram
        .iter()
        .filter(|(duration, _)| *duration > budget)
        .map(|(_, frames)| frames)
        .sum();
    (over, histogram.iter().map(|(_, frames)| frames).sum())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_invalid_or_overflowing_intervals() {
        for invalid in [
            "",
            "0:3",
            "1:0",
            "1:1,1:2",
            "3:-1",
            "2:18446744073709551615,1:1",
        ] {
            assert!(parse_vblanks(invalid).is_none(), "{invalid}");
        }
        assert_eq!(missed(&parse_vblanks("1:2,2:3,4:1").unwrap(), 2), (1, 6));
    }
}
