// SPDX-License-Identifier: GPL-2.0-or-later
//! The question before a card is formatted: one wording and one set of rules for every game.
//!
//! Formatting erases the card, so nothing does it without this question. Ask it when a save was
//! refused with [`Error::NotFormatted`](crate::Error::NotFormatted) ([`Card::is_formatted`](
//! crate::Card::is_formatted) has read the header twice by then), draw the text in the game's own
//! style, and format only on `Some(true)`. Look at the directory again before formatting: the card
//! may have been changed, or may only have been misread.

/// First line.
pub const NOT_FORMATTED: &str = "The card is not formatted.";
/// Second line: what a yes costs.
pub const ERASES: &str = "Formatting erases everything on it.";
/// The two answers, in the order they are drawn. The first is the one highlighted at the start.
pub const ANSWERS: [&str; 2] = ["No, do not save", "Yes, format and save"];

/// The question while it is on the screen. It starts on No.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FormatQuestion {
    yes: bool,
}

impl FormatQuestion {
    /// The question as it opens, on No.
    #[must_use]
    pub const fn new() -> Self {
        FormatQuestion { yes: false }
    }

    /// The highlighted row of [`ANSWERS`].
    #[must_use]
    pub const fn row(self) -> usize {
        self.yes as usize
    }

    /// The buttons that went down this frame: `turn` for any direction, `accept` for the
    /// highlighted answer, `back` for No. `None` while the question is open.
    pub fn step(&mut self, turn: bool, accept: bool, back: bool) -> Option<bool> {
        if back {
            return Some(false);
        }
        if accept {
            return Some(self.yes);
        }
        self.yes ^= turn;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_yes_picked_and_accepted_formats() {
        let mut q = FormatQuestion::new();
        assert_eq!(q.row(), 0);
        assert_eq!(q.step(false, false, false), None);
        assert_eq!(q.step(false, true, false), Some(false));
        assert_eq!(q.step(true, false, false), None);
        assert_eq!((q.row(), q.step(false, false, true)), (1, Some(false)));
        assert_eq!(q.step(false, true, false), Some(true));
        // A direction and Cross in one frame answer what was highlighted.
        assert_eq!(FormatQuestion::new().step(true, true, false), Some(false));
        // Back wins over accept.
        assert_eq!(q.step(false, true, true), Some(false));
        assert_eq!((q.step(true, false, false), q.row()), (None, 0));
    }
}
