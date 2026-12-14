/// The diamond closes for a possible hit. It separates only on confirmation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Tell {
    Quiet,
    Guard,
    Windup,
    Open,
    Broken(u8),
}

pub(super) fn tell(
    last: Option<(usize, u32)>,
    target: usize,
    now: u32,
    winding: bool,
    open: bool,
) -> Tell {
    if let Some((victim, hit)) = last {
        let age = now.wrapping_sub(hit);
        if victim == target && age < 15 {
            return Tell::Broken(age as u8);
        }
    }
    if open {
        Tell::Open
    } else if winding {
        Tell::Windup
    } else {
        Tell::Quiet
    }
}

/// A clean bolt closes the forward plate for one follow-up. A glancing
/// shot cannot renew it. Match the HUD clock across tick rollover.
pub(super) fn guarded(last: Option<(usize, u32)>, victim: usize, now: u32) -> bool {
    matches!(last, Some((index, hit)) if index == victim && now.wrapping_sub(hit) < 108)
}

#[test]
fn guard_expires_and_stays_on_the_struck_target() {
    let hit = Some((3, u32::MAX - 4));
    assert!(guarded(hit, 3, 102));
    assert!(!guarded(hit, 3, 103));
    assert!(!guarded(hit, 4, 0));
    assert!(!guarded(None, 3, 0));
}

#[test]
fn confirmation_is_target_specific_and_uses_the_presented_tick() {
    let last = Some((3, u32::MAX - 4));
    assert_eq!(tell(last, 3, u32::MAX - 5, false, false), Tell::Quiet);
    assert_eq!(tell(last, 3, u32::MAX - 4, false, false), Tell::Broken(0));
    assert_eq!(tell(last, 3, 9, false, false), Tell::Broken(14));
    assert_eq!(tell(last, 3, 10, false, false), Tell::Quiet);
    assert_eq!(tell(last, 4, 1, true, false), Tell::Windup);
    assert_eq!(tell(last, 4, 1, true, true), Tell::Open);
}
