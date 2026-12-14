//! Briefly light the stance emblem when a return swap becomes available.
//! Measured in simulation ticks so slow frames cannot extend the cue.
const DURATION: u8 = 14;

pub(super) struct ReturnCue {
    cooling: bool,
    remaining: u8,
}

impl ReturnCue {
    pub(super) const fn new(cooling: bool) -> Self {
        Self {
            cooling,
            remaining: 0,
        }
    }

    pub(super) fn step(&mut self, cooling: bool) {
        if cooling {
            self.remaining = 0;
        } else if self.cooling {
            self.remaining = DURATION;
        } else {
            self.remaining = self.remaining.saturating_sub(1);
        }
        self.cooling = cooling;
    }

    pub(super) fn lit(&self) -> bool {
        self.remaining != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_on_spawn_is_quiet_then_one_flash_per_recovery() {
        let mut cue = ReturnCue::new(false);
        cue.step(false);
        assert!(!cue.lit());
        for _ in 0..2 {
            cue.step(true);
            for _ in 0..DURATION {
                cue.step(false);
                assert!(cue.lit());
            }
            cue.step(false);
            assert!(!cue.lit());
        }
    }

    #[test]
    fn early_refund_flashes_immediately_and_new_cooldown_cancels_it() {
        let mut cue = ReturnCue::new(true);
        cue.step(false);
        assert!(cue.lit());
        cue.step(true);
        assert!(!cue.lit());
    }
}
