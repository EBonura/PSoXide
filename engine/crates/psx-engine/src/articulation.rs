//! Post-blend rotations for a model-space skin. Apply the distal joints
//! first so each subsequent parent also carries its child's adjustment.
use crate::Angle;
use psx_asset::JointPose;

/// Positive right-handed rotation about a model-space axis.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum BendAxis {
    /// Pitch about X.
    X,
    /// Yaw about Y.
    Y,
    /// Roll about Z.
    Z,
}

/// A rigid group and the joint whose animated pose carries its pivot.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Bend {
    /// Bit per affected skin joint.
    pub mask: u32,
    /// Axis of this adjustment.
    pub axis: BendAxis,
    /// Parent joint carrying this pivot.
    pub parent: u16,
    /// Model-space pivot in the bind pose, before instance scaling.
    pub bind: [i16; 3],
}

impl Bend {
    /// Rotate the joints in `mask` about the parent joint’s bind-space pivot.
    #[must_use]
    pub const fn new(mask: u32, axis: BendAxis, parent: u16, bind: [i16; 3]) -> Self {
        Self {
            mask,
            axis,
            parent,
            bind,
        }
    }
}

/// Up to nine independently driven groups, frozen with the sampled pose.
/// No references to mutable solver state or the current render frame.
#[derive(Clone, Copy, Debug)]
pub struct Articulation {
    rig: &'static [Bend],
    affected: u32,
    // The component parallel to the axis is invariant. Keep only
    // the two coordinates in the rotation plane and its sine/cosine.
    values: [[i16; 4]; 9],
}

// Share the pivot transform between all rig sizes. The PS1 has a
// 4 KiB instruction cache, so avoid copying it into each actor update.
#[inline(never)]
fn plane_pivot(p: &JointPose, def: &Bend) -> (i16, i16) {
    let t = p.translation;
    let pivot = |r: usize, origin: i32| {
        let dot = |k: usize| i32::from(p.matrix[k][r]) * i32::from(def.bind[k]);
        (origin + ((dot(0) + dot(1) + dot(2) + 2048) >> 12)).clamp(-32768, 32767) as i16
    };
    match def.axis {
        BendAxis::X => (pivot(1, t.y), pivot(2, t.z)),
        BendAxis::Y => (pivot(2, t.z), pivot(0, t.x)),
        BendAxis::Z => (pivot(0, t.x), pivot(1, t.y)),
    }
}

impl Articulation {
    /// Compute each live pivot from the *unmodified*, blended parent.
    /// Unsupported rigs with more than nine channels return no layer.
    pub fn sample<const N: usize>(
        rig: &'static [Bend; N],
        turns: [i16; N],
        mut parent: impl FnMut(u16) -> Option<JointPose>,
    ) -> Option<Self> {
        if N > 9 || turns == [0; N] {
            return None;
        }
        let mut values = [[0; 4]; 9];
        let mut affected = 0;
        let mut last = None;
        for (i, def) in rig.iter().enumerate() {
            if turns[i] == 0 {
                continue;
            }
            if last.as_ref().map(|(id, _)| *id) != Some(def.parent) {
                last = Some((def.parent, parent(def.parent)?));
            }
            let p = &last.as_ref()?.1;
            let a = Angle::from_q12(turns[i] as u16);
            let (x, y) = plane_pivot(p, def);
            affected |= def.mask;
            values[i] = [x, y, a.sin_q12() as i16, a.cos_q12() as i16];
        }
        Some(Self {
            rig,
            values,
            affected,
        })
    }

    /// Compose T(pivot) R T(-pivot) with the skin transform.
    #[inline(never)]
    pub fn apply(&self, pose: &mut JointPose, joint: u16) {
        if joint >= 32 || self.affected & (1u32 << joint) == 0 {
            return;
        }
        let bit = 1u32 << joint;
        for (def, v) in self.rig.iter().zip(&self.values) {
            if def.mask & bit == 0 || (v[2] == 0 && v[3] == 0) {
                continue;
            }
            let t = &mut pose.translation;
            let (i, j, tx, ty) = match def.axis {
                BendAxis::X => (1, 2, &mut t.y, &mut t.z),
                BendAxis::Y => (2, 0, &mut t.z, &mut t.x),
                BendAxis::Z => (0, 1, &mut t.x, &mut t.y),
            };
            let [a, b, s, c] = v.map(i32::from);
            // Three products instead of four on the R3000. Share the
            // common term before rounding. Use low-word arithmetic even
            // if the intermediate difference exceeds a signed word.
            let rotate = |x: i32, y: i32| {
                let common = c.wrapping_mul(x.wrapping_sub(y));
                let u = common.wrapping_add((c - s).wrapping_mul(y));
                let v = (c + s).wrapping_mul(x).wrapping_sub(common);
                (u.wrapping_add(2048) >> 12, v.wrapping_add(2048) >> 12)
            };
            for col in &mut pose.matrix {
                let (x, y) = rotate(i32::from(col[i]), i32::from(col[j]));
                col[i] = x as i16;
                col[j] = y as i16;
            }
            let (x, y) = rotate(tx.wrapping_sub(a), ty.wrapping_sub(b));
            *tx = x + a;
            *ty = y + b;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const CHILD: Bend = Bend {
        mask: 2,
        axis: BendAxis::Z,
        parent: 0,
        bind: [10, 0, 0],
    };
    static RIG: [Bend; 6] = [
        CHILD,
        Bend {
            mask: 6,
            axis: BendAxis::Y,
            bind: [0; 3],
            ..CHILD
        },
        CHILD,
        CHILD,
        CHILD,
        CHILD,
    ];
    fn identity() -> JointPose {
        JointPose {
            matrix: [[4096, 0, 0], [0, 4096, 0], [0, 0, 4096]],
            translation: Default::default(),
        }
    }
    #[test]
    fn zero_and_missing_parent_do_not_adjust_pose() {
        assert!(Articulation::sample(&RIG, [0; 6], |_| panic!()).is_none());
        assert!(Articulation::sample(&RIG, [1; 6], |_| None).is_none());
    }
    #[test]
    fn compact_planes_match_full_pivot_rotation_for_every_angle() {
        const ROOT: Bend = Bend {
            mask: 1 << 31,
            axis: BendAxis::X,
            parent: 0,
            bind: [131, -493, 912],
        };
        static PLANES: [Bend; 3] = [
            ROOT,
            Bend {
                axis: BendAxis::Y,
                ..ROOT
            },
            Bend {
                axis: BendAxis::Z,
                ..ROOT
            },
        ];
        let mut parent = identity();
        parent.matrix = [[0, 4096, 0], [-4096, 0, 0], [0, 0, 4096]];
        parent.translation.x = 47;
        parent.translation.y = -139;
        parent.translation.z = 333;
        let pivot = [540, -8, 1245];
        for angle in 0..4096 {
            let turns = [angle, 1024 - angle, -angle];
            let layer = Articulation::sample(&PLANES, turns, |_| Some(parent)).unwrap();
            let mut actual = identity();
            actual.matrix = [[-3021, 7, 101], [1, 32767, -32768], [4021, 2033, -754]];
            actual.translation.x = -391;
            actual.translation.y = 339;
            actual.translation.z = 1777;
            let mut expected = actual;
            let mut t = [-391, 339, 1777];
            for ((i, j), turn) in [(1, 2), (2, 0), (0, 1)].into_iter().zip(turns) {
                let a = Angle::from_q12(turn as u16);
                let (s, c) = (a.sin_q12(), a.cos_q12());
                let rot =
                    |x: i32, y: i32| ((c * x - s * y + 2048) >> 12, (s * x + c * y + 2048) >> 12);
                for col in &mut expected.matrix {
                    let (x, y) = rot(i32::from(col[i]), i32::from(col[j]));
                    col[i] = x as i16;
                    col[j] = y as i16;
                }
                let (x, y) = rot(t[i] - pivot[i], t[j] - pivot[j]);
                t[i] = x + pivot[i];
                t[j] = y + pivot[j];
            }
            [
                expected.translation.x,
                expected.translation.y,
                expected.translation.z,
            ] = t;
            layer.apply(&mut actual, 31);
            assert_eq!(actual, expected, "angle {angle}");
        }
    }

    #[test]
    fn ninth_channel_rotates_the_other_arm_without_crossing_the_body() {
        static ARMS: [Bend; 9] = {
            let mut rig = [CHILD; 9];
            rig[8].mask = 4;
            rig
        };
        let mut reads = 0;
        let layer = Articulation::sample(&ARMS, [0, 0, 0, 0, 0, 0, 0, 1024, -1024], |_| {
            reads += 1;
            Some(identity())
        })
        .unwrap();
        assert_eq!(reads, 1);
        for (joint, x, y) in [(1, 30, 0), (2, -10, 0), (0, 10, -20)] {
            let mut limb = identity();
            limb.translation.x = 10;
            limb.translation.y = -20;
            layer.apply(&mut limb, joint);
            assert_eq!((limb.translation.x, limb.translation.y), (x, y));
        }
    }

    #[test]
    fn seventh_channel_pitches_only_the_spine_chain() {
        const ROOT: Bend = Bend {
            mask: 0x03ff_ff80,
            axis: BendAxis::X,
            parent: 0,
            bind: [0, 512, -347],
        };
        static DRIVE: [Bend; 7] = [ROOT; 7];
        let layer = Articulation::sample(&DRIVE, [0, 0, 0, 0, 0, 0, 1024], |joint| {
            assert_eq!(joint, 0);
            Some(identity())
        })
        .unwrap();
        for joint in [7, 9, 25] {
            let mut upper = identity();
            upper.translation.y = 612;
            upper.translation.z = -347;
            layer.apply(&mut upper, joint);
            assert_eq!((upper.translation.y, upper.translation.z), (512, -247));
        }
        for joint in [0, 1, 3, 6, 26] {
            let mut lower = identity();
            layer.apply(&mut lower, joint);
            assert_eq!(lower, identity());
        }
        assert!(Articulation::sample(&[ROOT; 10], [1; 10], |_| panic!()).is_none());
    }
    #[test]
    fn moving_pivot_carries_child_before_parent_turn() {
        let mut parent = identity();
        parent.translation.x = 30;
        let layer = Articulation::sample(&RIG, [1024, 1024, 0, 0, 0, 0], |_| Some(parent)).unwrap();
        let mut child = identity();
        child.translation.x = 45;
        layer.apply(&mut child, 1);
        let t = child.translation;
        assert_eq!([t.x, t.y, t.z], [30, 5, -10]);
        assert_eq!(child.matrix[0], [0, 4096, 0]);
        for joint in [0, 3, 31, 32, 33] {
            let mut leg = parent;
            layer.apply(&mut leg, joint);
            assert_eq!(leg, parent);
        }
    }
}
