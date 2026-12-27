//! When everything happens and how strong it is, in pictures of 1/60 second. Picture and sound
//! both read it here, so a change of pace is a change of these numbers and nothing else. The
//! lamp's path (data.rs) runs on past the end, so a longer hold needs no new path up to its length.

/// The whole scene: a little over four and a half seconds.
pub const FRAMES: i32 = 276;

/// A drop: when it lands, on which corner of the grid (10 pixels a cell), how hard.
pub type Drop = (i32, usize, usize, i32);
/// The drop on the X that lights PSoXide.
pub const FIRST: Drop = (50, 17, 21, 4300);
/// Faint ones beside the names while they hold.
pub const FAINT: [Drop; 3] = [(98, 28, 6, 1100), (134, 4, 15, 1000), (166, 28, 17, 1000)];
/// The drop that closes the water over the names.
pub const LAST: Drop = (210, 16, 11, 3600);
/// How many pictures each of the two is seen falling.
pub const FALL_FIRST: i32 = 11;
pub const FALL_LAST: i32 = 24;

/// The names come to rest between these two.
pub const REST: (i32, i32) = (74, 92);
/// How far the water moves what is seen through it, at most, in pixels; and the slope that moves
/// it half as far.
pub const BEND_MOST: i32 = 11;
pub const BEND_HALF: i32 = 260;

/// Pictures a ring takes over 16 cells: the first, the last (`step` has their speeds).
pub const RING_FIRST: i32 = 27;
pub const RING_LAST: i32 = 40;
/// Light a name gains a picture behind the first ring, and loses behind the last (of 124).
pub const LIGHTS: i32 = 9;
pub const DISSOLVES: i32 = 4;

/// The lamp's light goes down between these after the last drop; the ripples' light before the end.
pub const LAMP_OUT: (i32, i32) = (LAST.0 + 12, LAST.0 + 48);
pub const RIPPLES_OUT: (i32, i32) = (FRAMES - 26, FRAMES - 6);
