//! Grounded Cross interactions. The player owns a single trip at a time.
//! Deck stops are indexed by stable logic slot for the current life.
use super::*;
use psx_level::{logic_kind, LevelLogicRecord};

#[derive(Clone, Copy)]
pub(super) struct Trip {
    index: usize,
    down: bool,
    empty: bool,
    elapsed: u16,
    start: RoomPoint,
}

fn inside(r: &LevelLogicRecord, p: RoomPoint) -> bool {
    (r.min[0]..=r.max[0]).contains(&p.x) && (r.min[2]..=r.max[2]).contains(&p.z)
}

// Call from the landing beside the shaft, never from underneath the deck.
// Distances are measured from its edge so wide decks work like small ones.
fn can_call(min: [i32; 3], max: [i32; 3], p: RoomPoint, rise: i32, raised: bool) -> bool {
    let landing = max[1] + if raised { 0 } else { rise };
    let dx = (min[0] - p.x).max(p.x - max[0]);
    let dz = (min[2] - p.z).max(p.z - max[2]);
    (p.y - landing).abs() <= 12
        && ((dz <= 0 && (16..=56).contains(&dx)) || (dx <= 0 && (16..=56).contains(&dz)))
}

impl Trip {
    fn offset(self, r: &LevelLogicRecord) -> i32 {
        let total = i32::from(r.arg1);
        let elapsed = i32::from(self.elapsed);
        let t = if self.down { total - elapsed } else { elapsed };
        (i32::from(r.arg0) * t) / total
    }
}

fn point(a: [i32; 3]) -> RoomPoint {
    RoomPoint::new(a[0], a[1], a[2])
}
fn interpolate(a: RoomPoint, b: RoomPoint, n: i32, d: i32) -> RoomPoint {
    let axis = |a: i32, b: i32| a + (b - a).saturating_mul(n) / d.max(1);
    RoomPoint::new(axis(a.x, b.x), axis(a.y, b.y), axis(a.z, b.z))
}

fn ladder_step(low: RoomPoint, high: RoomPoint, t: i32, total: i32) -> RoomPoint {
    // First clear the lip vertically, then step onto the upper landing.
    // Descent traces this exact path in reverse.
    let turn = (total * 4 / 5).max(1);
    let lip = RoomPoint::new(low.x, high.y, low.z);
    if t >= total {
        high
    } else if t <= turn {
        interpolate(low, lip, t, turn)
    } else {
        interpolate(lip, high, t - turn, total - turn)
    }
}

impl Playtest {
    fn raised(&self, i: usize) -> bool {
        self.raised_decks[i / 32] & (1u32 << (i % 32)) != 0
    }
    pub(super) fn reset_traversal(&mut self) {
        self.traversal = None;
        self.raised_decks = [0; 2];
        for r in LOGIC.iter().filter(|r| r.kind == logic_kind::LIFT) {
            self.box_props.set_door_slide(usize::from(r.link), [0; 3]);
        }
    }

    pub(super) fn traversal_target(&self) -> Option<(usize, bool, &'static str)> {
        let motor = self.game_entities.actor_motor();
        if self.traversal.is_some()
            || !motor.grounded()
            || !motor.action().is_idle()
            || self.hook_attached.is_some()
            || self.hook_travel.is_some()
            || self.death_ticks_remaining != 0
        {
            return None;
        }
        let p = motor.position();
        let near = |q: RoomPoint| {
            (q.x - p.x).abs() <= 32 && (q.z - p.z).abs() <= 32 && (q.y - p.y).abs() <= 12
        };
        let mut call = None;
        for (i, r) in LOGIC.iter().enumerate().take(psx_level::MAX_LOGIC_RECORDS) {
            if r.room != self.room_index
                || r.flags & psx_level::logic_flags::ENABLED == 0
                || self.logic.is_removed(i)
                || r.arg1 == 0
            {
                continue;
            }
            match r.kind {
                logic_kind::LADDER if near(point(r.min)) => return Some((i, false, "CLIMB")),
                logic_kind::LADDER if near(point(r.max)) => return Some((i, true, "DESCEND")),
                logic_kind::LIFT if inside(r, p) => {
                    let down = self.raised(i);
                    let top = r.max[1] + if down { i32::from(r.arg0) } else { 0 };
                    if (p.y - top).abs() <= 2 {
                        return Some((i, down, if down { "LOWER" } else { "RAISE" }));
                    }
                }
                logic_kind::LIFT
                    if can_call(r.min, r.max, p, i32::from(r.arg0), self.raised(i)) =>
                {
                    call.get_or_insert((i, self.raised(i), "CALL"));
                }
                _ => {}
            }
        }
        call
    }

    pub(super) fn begin_traversal(&mut self) -> bool {
        let Some((index, down, _)) = self.traversal_target() else {
            return false;
        };
        let start = self.game_entities.actor_motor().position();
        let r = &LOGIC[index];
        let empty = r.kind == logic_kind::LIFT && !inside(r, start);
        self.traversal = Some(Trip {
            index,
            down,
            empty,
            elapsed: 0,
            start,
        });
        if empty {
            return true;
        }
        // Both directions face the wall, including backing off the lip.
        if r.kind == logic_kind::LADDER {
            if let Some(yaw) = psx_engine::yaw_to_point(point(r.min), point(r.max)) {
                self.game_entities.actor_motor_mut().face(yaw);
            }
        }
        self.game_entities.actor_action_mut().clear_requests();
        self.lock_target = None;
        self.evade_run_hold_ticks = 0;
        true
    }

    pub(super) fn advance_traversal(&mut self) -> bool {
        let Some(mut trip) = self.traversal else {
            return false;
        };
        let r = &LOGIC[trip.index];
        if self.death_ticks_remaining != 0
            || self.logic.is_removed(trip.index)
            || (!trip.empty && r.room != self.room_index)
        {
            if r.kind == logic_kind::LIFT {
                let offset = if self.raised(trip.index) {
                    i32::from(r.arg0)
                } else {
                    0
                };
                self.box_props
                    .set_door_slide(usize::from(r.link), [0, offset, 0]);
            }
            self.traversal = None;
            return false;
        }
        // A recall leaves the player free to fight or leave. Stop the empty
        // platform if they enter the shaft and resume when they step clear.
        if trip.empty
            && r.room == self.room_index
            && inside(r, self.game_entities.actor_motor().position())
        {
            return false;
        }
        let total = i32::from(r.arg1);
        trip.elapsed += 1;
        let t = if trip.down {
            total - i32::from(trip.elapsed)
        } else {
            i32::from(trip.elapsed)
        };
        let lift = r.kind == logic_kind::LIFT;
        let next = if lift {
            RoomPoint::new(trip.start.x, r.max[1] + trip.offset(r), trip.start.z)
        } else {
            ladder_step(point(r.min), point(r.max), t, total)
        };
        let old = self.game_entities.actor_motor().position();
        if !trip.empty && old != next && !self.move_arch_body(next) {
            // A blocked deck returns to its departure stop without ever
            // advancing through a blocked player sweep.
            if lift && trip.elapsed > 1 {
                trip.down = !trip.down;
                trip.elapsed = r.arg1 - (trip.elapsed - 1);
                self.traversal = Some(trip);
                return true;
            }
            self.traversal = None;
            return false;
        }
        if lift {
            self.box_props
                .set_door_slide(usize::from(r.link), [0, next.y - r.max[1], 0]);
        }
        if trip.elapsed >= r.arg1 {
            if lift {
                let bit = 1u32 << (trip.index % 32);
                if trip.down {
                    self.raised_decks[trip.index / 32] &= !bit;
                } else {
                    self.raised_decks[trip.index / 32] |= bit;
                }
                if !trip.empty {
                    self.game_entities
                        .actor_motor_mut()
                        .land_on_platform(next.y);
                }
            }
            self.traversal = None;
        } else {
            self.traversal = Some(trip);
        }
        !trip.empty
    }

    pub(super) fn support_on_deck(&mut self, previous: RoomPoint) {
        let p = self.game_entities.actor_motor().position();
        if p.y > previous.y || self.game_entities.actor_motor().vertical_speed_q8() > 0 {
            return;
        }
        let mut support = None;
        for (i, r) in LOGIC.iter().enumerate().take(psx_level::MAX_LOGIC_RECORDS) {
            if r.kind != logic_kind::LIFT
                || r.room != self.room_index
                || !inside(r, p)
                || self.logic.is_removed(i)
                || r.flags & psx_level::logic_flags::ENABLED == 0
            {
                continue;
            }
            let top = r.max[1]
                + match self.traversal {
                    Some(trip) if trip.index == i => trip.offset(r),
                    _ if self.raised(i) => i32::from(r.arg0),
                    _ => 0,
                };
            if previous.y >= top && p.y <= top {
                support = Some(top.max(support.unwrap_or(top)));
            }
        }
        if let Some(top) = support {
            self.game_entities.actor_motor_mut().land_on_platform(top);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recall_only_from_clear_edges_at_missing_stop() {
        let call = |x, y, z, raised| {
            can_call(
                [1200, 228, -720],
                [1280, 240, -640],
                RoomPoint::new(x, y, z),
                160,
                raised,
            )
        };
        assert!(call(1240, 240, -757, true));
        assert!(call(1313, 400, -685, false));
        assert!(!call(1240, 240, -757, false));
        assert!(!call(1313, 400, -685, true));
        assert!(!call(1240, 240, -680, true));
        assert!(!call(1285, 240, -680, true));
        assert!(!call(1313, 400, -757, false));
        assert!(!call(1313, 320, -685, false));
        assert!(!call(1340, 400, -685, false));
    }
    #[test]
    fn ladder_rises_before_dismounting() {
        let a = RoomPoint::new(10, -10, 20);
        let b = RoomPoint::new(10, 150, -60);
        assert_eq!(ladder_step(a, b, 0, 90), a);
        assert_eq!(ladder_step(a, b, 72, 90), RoomPoint::new(10, 150, 20));
        assert_eq!(ladder_step(a, b, 81, 90), RoomPoint::new(10, 150, -20));
        assert_eq!(ladder_step(a, b, 90, 90), b);
    }
}
