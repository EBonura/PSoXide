//! Render-independent authority for one actor's sampled skeleton pose.
//!
//! Body rendering, equipment sockets, and gameplay hit volumes must not each
//! reconstruct animation phase and presentation transforms independently.
//! This compact snapshot freezes those inputs for one simulation tick and
//! provides the shared joint sampling path. Rendering remains a consumer of
//! the snapshot rather than its owner.

use psx_asset::{Animation, JointPose};
use psx_engine::MaskedPoseBlend as ModelPoseBlend;
use psx_engine::PoseBlends;
use psx_engine::{
    apply_model_pose_translation, compute_joint_world_basis, compute_joint_world_transform,
    JointWorldTransform, LocalToWorldScale, Mat3I16, ModelPoseTranslation, SimTick, WorldVertex,
};

/// Stable skeleton-pose inputs for one actor at one simulation tick.
///
/// The snapshot is intentionally independent of materials, cameras, ordering
/// tables, and render scratch. A caller may therefore reuse the same value for
/// visible body geometry, attachment sockets, and combat capsules.
#[derive(Copy, Clone, Debug)]
pub struct ActorPoseSnapshot {
    tick: SimTick,
    animation: Animation<'static>,
    phase_q12: u32,
    blends: PoseBlends<'static>,
    origin: WorldVertex,
    rotation: Mat3I16,
    local_to_world: LocalToWorldScale,
    pose_translation: ModelPoseTranslation,
}

impl ActorPoseSnapshot {
    /// Capture all inputs needed to sample one actor's stable world pose.
    #[allow(clippy::too_many_arguments)]
    pub const fn new(
        tick: SimTick,
        animation: Animation<'static>,
        phase_q12: u32,
        blend_from: Option<ModelPoseBlend<'static>>,
        origin: WorldVertex,
        rotation: Mat3I16,
        local_to_world: LocalToWorldScale,
        pose_translation: ModelPoseTranslation,
    ) -> Self {
        Self {
            tick,
            animation,
            phase_q12,
            blends: PoseBlends::crossfade(blend_from),
            origin,
            rotation,
            local_to_world,
            pose_translation,
        }
    }

    /// Simulation tick whose actor state produced this snapshot.
    pub const fn tick(&self) -> SimTick {
        self.tick
    }

    /// Primary animation sampled by this snapshot.
    pub const fn animation(&self) -> Animation<'static> {
        self.animation
    }

    /// Q12 animation phase frozen into the snapshot.
    pub const fn phase_q12(&self) -> u32 {
        self.phase_q12
    }

    /// Re-sample this retained pose's animation at another Q12 phase while
    /// preserving its actor transform and presentation policy.
    ///
    /// Continuous combat uses this only for the portion of an active-frame
    /// window which fell between two retained simulation poses.
    pub const fn with_phase_q12(mut self, phase_q12: u32) -> Self {
        self.phase_q12 = phase_q12;
        self
    }

    /// Set the primary phase before freezing procedural pivots.
    pub(crate) fn set_phase_q12(&mut self, phase: u32) {
        self.phase_q12 = phase;
    }

    /// The same pose stamped as tick `tick`: a prediction replays a retained
    /// pose on the coming ticks so the swept contact sees consecutive poses.
    pub const fn with_tick(mut self, tick: SimTick) -> Self {
        self.tick = tick;
        self
    }

    /// Overlay selected joints without changing the phase used for attack windows.
    pub fn with_joint_layer(self, animation: Animation<'static>, phase: u32, mask: u32) -> Self {
        self.with_weighted_joint_layer(animation, phase, mask, 0)
    }

    /// [`Self::with_joint_layer`] at a weight: `alpha_q12` is the Q12 weight
    /// of this pose's own clip on the masked joints (0 shows the layer alone
    /// there), so a layer can fade in and out. The layer composes with the
    /// crossfade already in the snapshot (it does not replace it).
    pub fn with_weighted_joint_layer(
        mut self,
        animation: Animation<'static>,
        phase: u32,
        mask: u32,
        alpha_q12: u16,
    ) -> Self {
        self.blends.layer = animation
            .looped_pose_sample_q12(phase)
            .map(|sample| ModelPoseBlend {
                sample,
                alpha_q12,
                joint_mask: mask,
            });
        self
    }

    /// [`Self::with_weighted_joint_layer`] in place: a snapshot is a few
    /// hundred bytes, so the per-tick leg layer does not copy one.
    pub fn set_weighted_joint_layer(
        &mut self,
        animation: Animation<'static>,
        phase: u32,
        mask: u32,
        alpha_q12: u16,
    ) {
        self.blends.layer = animation
            .looped_pose_sample_q12(phase)
            .map(|sample| ModelPoseBlend {
                sample,
                alpha_q12,
                joint_mask: mask,
            });
    }

    /// Resolve the pivots after blending but before root correction.
    pub fn set_articulation<const N: usize>(
        &mut self,
        rig: &'static [psx_engine::articulation::Bend; N],
        turns: [i16; N],
    ) {
        self.blends.articulation = None;
        let Some(sample) = self.animation.looped_pose_sample_q12(self.phase_q12) else {
            return;
        };
        let direct = self.blends.empty();
        self.blends.articulation =
            psx_engine::articulation::Articulation::sample(rig, turns, |joint| {
                let pose = sample.pose(joint)?;
                Some(if direct {
                    pose
                } else {
                    self.blends.blend_toward(pose, joint)
                })
            });
    }

    /// The crossfade and layer sampled with the body.
    pub const fn blends(&self) -> PoseBlends<'static> {
        self.blends
    }

    /// Floor/visual-offset-adjusted model origin in world space.
    pub const fn origin(&self) -> WorldVertex {
        self.origin
    }

    /// Actor presentation rotation.
    pub const fn rotation(&self) -> Mat3I16 {
        self.rotation
    }

    /// Model-local to world scale.
    pub const fn local_to_world(&self) -> LocalToWorldScale {
        self.local_to_world
    }

    /// Root-motion/floor-anchor correction applied to every sampled joint.
    pub const fn pose_translation(&self) -> ModelPoseTranslation {
        self.pose_translation
    }

    /// Sample one joint through the exact phase, crossfade, and root
    /// correction frozen into this snapshot.
    pub fn joint_pose(&self, joint: u16) -> Option<JointPose> {
        self.joint_pose_at(self.phase_q12, joint)
    }

    /// [`Self::joint_pose`] at phase `phase_q12` of the same clip (the
    /// crossfade and root correction as frozen): a sweep samples the
    /// snapshot between ticks without copying it.
    pub fn joint_pose_at(&self, phase_q12: u32, joint: u16) -> Option<JointPose> {
        let primary = self.animation.pose_looped_q12(phase_q12, joint)?;
        let blended = if self.blends.empty() {
            primary
        } else {
            self.blends.blend_toward(primary, joint)
        };
        Some(apply_model_pose_translation(blended, self.pose_translation))
    }

    /// Sample one joint in world space for combat and attachment geometry.
    pub fn joint_world_transform(&self, joint: u16) -> Option<JointWorldTransform> {
        self.joint_world_transform_at(self.phase_q12, joint)
    }

    /// [`Self::joint_world_transform`] at phase `phase_q12`
    /// ([`Self::joint_pose_at`]).
    pub fn joint_world_transform_at(
        &self,
        phase_q12: u32,
        joint: u16,
    ) -> Option<JointWorldTransform> {
        Some(compute_joint_world_transform(
            self.joint_pose_at(phase_q12, joint)?,
            self.rotation,
            self.local_to_world,
            self.origin,
        ))
    }

    /// Transform a joint-local socket point using the retained body pose.
    pub fn joint_world_point(&self, joint: u16, local: [i32; 3]) -> Option<WorldVertex> {
        let transform = self.joint_world_transform(joint)?;
        let offset = |row: [i16; 3]| {
            i32::from(row[0])
                .saturating_mul(local[0])
                .saturating_add(i32::from(row[1]).saturating_mul(local[1]))
                .saturating_add(i32::from(row[2]).saturating_mul(local[2]))
                >> 12
        };
        Some(WorldVertex::new(
            transform
                .translation
                .x
                .saturating_add(offset(transform.rotation.m[0])),
            transform
                .translation
                .y
                .saturating_add(offset(transform.rotation.m[1])),
            transform
                .translation
                .z
                .saturating_add(offset(transform.rotation.m[2])),
        ))
    }

    /// Sample the unscaled world orientation for an attached model.
    ///
    /// The attached model supplies its own local-to-world scale; using the
    /// scaled joint transform as an orientation would apply character scale a
    /// second time and collapse weapon geometry.
    pub fn joint_world_basis(&self, joint: u16) -> Option<Mat3I16> {
        Some(compute_joint_world_basis(
            self.joint_pose(joint)?,
            self.rotation,
        ))
    }

    /// Sample one joint once and return both its scaled world transform and
    /// unscaled attachment basis.
    pub fn joint_world_transform_and_basis(
        self,
        joint: u16,
    ) -> Option<(JointWorldTransform, Mat3I16)> {
        let pose = self.joint_pose(joint)?;
        Some((
            compute_joint_world_transform(pose, self.rotation, self.local_to_world, self.origin),
            compute_joint_world_basis(pose, self.rotation),
        ))
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::combat::transform_actor_combat_capsule;
    use psx_level::CombatCapsuleRecord;
    use std::boxed::Box;
    use std::vec::Vec;

    fn one_joint_animation(translations: &[i16]) -> Animation<'static> {
        const ANIMATION_HEADER_SIZE: usize = 8;
        const POSE_RECORD_SIZE: usize = 24;
        let payload_len = ANIMATION_HEADER_SIZE + translations.len() * POSE_RECORD_SIZE;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"PSXA");
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&(payload_len as u32).to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&(translations.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&30u16.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes());
        for &translation in translations {
            for value in [4096i16, 0, 0, 0, 4096, 0, 0, 0, 4096] {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            for value in [translation, 0, 0] {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        Animation::from_bytes(Box::leak(bytes.into_boxed_slice())).expect("test animation")
    }

    fn snapshot(
        tick: u32,
        animation: Animation<'static>,
        blend_from: Option<ModelPoseBlend<'static>>,
    ) -> ActorPoseSnapshot {
        ActorPoseSnapshot::new(
            SimTick::from_u32(tick),
            animation,
            0,
            blend_from,
            WorldVertex::new(1_000, 2_000, 3_000),
            Mat3I16::IDENTITY,
            LocalToWorldScale::IDENTITY,
            ModelPoseTranslation { x: 50, y: 0, z: 0 },
        )
    }

    #[test]
    fn joint_layer_mask_controls_the_same_pose_used_by_sockets() {
        let base = one_joint_animation(&[100, 100]);
        let layer = one_joint_animation(&[300, 300]);
        let p = snapshot(1, base, None);
        assert_eq!(
            p.with_joint_layer(layer, 0, 0).joint_pose(0),
            p.joint_pose(0)
        );
        let layered = p.with_joint_layer(layer, 0, 1);
        assert_eq!(layered.joint_pose(0).unwrap().translation.x, 350);
        assert_eq!(
            layered.joint_world_transform(0).unwrap().translation.x,
            1350
        );
    }

    #[test]
    fn a_layer_composes_with_the_running_crossfade() {
        // Outgoing 100, incoming 300, half-way crossfade: 200 (+50 pose
        // translation). A half-weight layer at 500 then blends toward that.
        let outgoing = one_joint_animation(&[100, 100]);
        let incoming = one_joint_animation(&[300, 300]);
        let layer = one_joint_animation(&[500, 500]);
        let crossfade = outgoing
            .looped_pose_sample_q12(0)
            .map(|sample| ModelPoseBlend {
                joint_mask: u32::MAX,
                sample,
                alpha_q12: 1 << 11,
            });
        let p = snapshot(1, incoming, crossfade);
        assert_eq!(p.joint_pose(0).unwrap().translation.x, 250);
        // A layer that does not select the joint keeps the crossfade.
        let off = p.with_weighted_joint_layer(layer, 0, 0b10, 0);
        assert_eq!(off.joint_pose(0).unwrap().translation.x, 250);
        // A half-weight layer on the joint blends from the crossfaded body.
        let half = p.with_weighted_joint_layer(layer, 0, 1, 1 << 11);
        assert_eq!(half.joint_pose(0).unwrap().translation.x, 400);
        // The pivot follows the blended joint before the root offset.
        // A quarter turn carries the local socket from +X to +Y.
        use psx_engine::articulation::{Bend, BendAxis};
        static RIG: [Bend; 6] = [Bend {
            mask: 1,
            parent: 0,
            axis: BendAxis::Z,
            bind: [0; 3],
        }; 6];
        let mut articulated = half;
        articulated.set_articulation(&RIG, [1024, 0, 0, 0, 0, 0]);
        assert_eq!(
            articulated.joint_world_point(0, [10, 0, 0]),
            Some(WorldVertex::new(1400, 2010, 3000))
        );
        articulated.set_articulation(&RIG, [0; 6]);
        assert_eq!(articulated.joint_pose(0), half.joint_pose(0));
        // A full layer replaces the joint outright.
        let full = p.with_weighted_joint_layer(layer, 0, 1, 0);
        assert_eq!(full.joint_pose(0).unwrap().translation.x, 550);
    }

    #[test]
    fn one_snapshot_drives_socket_basis_and_combat_capsule_geometry() {
        let outgoing = one_joint_animation(&[100, 100]);
        let incoming = one_joint_animation(&[300, 300]);
        let blend_from = outgoing
            .looped_pose_sample_q12(0)
            .map(|sample| ModelPoseBlend {
                joint_mask: u32::MAX,
                sample,
                alpha_q12: 1 << 11,
            });
        let pose = snapshot(17, incoming, blend_from);

        assert_eq!(pose.tick(), SimTick::from_u32(17));
        let (joint, basis) = pose
            .joint_world_transform_and_basis(0)
            .expect("joint transform and basis");
        assert_eq!(basis, Mat3I16::IDENTITY);
        assert_eq!(joint.translation, WorldVertex::new(1_250, 2_000, 3_000));
        assert_eq!(
            pose.joint_world_point(0, [10, 20, 30]),
            Some(WorldVertex::new(1_260, 2_020, 3_030))
        );
        assert_eq!(pose.joint_world_point(99, [0; 3]), None);

        let record = CombatCapsuleRecord {
            joint: 0,
            flags: 0,
            action: 0,
            reserved: 0,
            start: [10, 0, 0],
            end: [30, 0, 0],
            radius: 8,
            active_start_frame: 0,
            active_end_frame: 0,
            damage: 0,
            poise_damage: 0,
            projectile_speed: 0,
            projectile_lifetime_ticks: 0,
            projectile_min_range: 0,
            projectile_max_range: 0,
            projectile_tint_rgb: [0; 3],
            projectile_damage_channel: psx_level::projectile_damage_channel::ZENITH,
            projectile_core_rgb: [0; 3],
            projectile_trail_segments: 0,
            projectile_glow_rgb: [0; 3],
            projectile_length_ticks: 0,
            projectile_impact_rgb: [0; 3],
            projectile_trail_spacing_ticks: 0,
            projectile_charge_start_frame: 0,
            projectile_glow_scale_q8: 0,
            projectile_impact_lifetime_ticks: 0,
            projectile_reserved: 0,
        };
        let capsule = transform_actor_combat_capsule(&record, &pose).expect("combat capsule");
        assert_eq!(capsule.start, [1_260, 2_000, 3_000]);
        assert_eq!(capsule.end, [1_280, 2_000, 3_000]);
    }

    /// Regression for the historical "spawn-adjacent tick produced an
    /// `i32::MIN` weapon-origin X" transient (preview-era report, handoff
    /// 7.1). Under the retained-pose authority the pre-refresh path cannot
    /// be sampled at all (snapshots are `Option` and consumers skip `None`),
    /// so what remains to prove is arithmetic: no legal cooked input, even
    /// at the quantization and scale extremes, can saturate a weapon origin
    /// or blade endpoint to the `i32::MIN` sentinel. This drives the exact
    /// socket/capsule sampling entry points combat and equipment use.
    #[test]
    fn extreme_legal_inputs_cannot_produce_a_min_sentinel_weapon_origin() {
        const SANE_WORLD_BOUND: i32 = 16_000_000;
        let assert_sane = |value: i32, what: &str| {
            assert_ne!(value, i32::MIN, "{what} saturated to the i32::MIN sentinel");
            assert!(
                value.abs() < SANE_WORLD_BOUND,
                "{what} left the sane world envelope: {value}"
            );
        };

        // Full-magnitude Q12 rotation rows, worst-case sign mixing.
        let spun = Mat3I16 {
            m: [[0, 0, 4096], [0, -4096, 0], [-4096, 0, 0]],
        };
        for translation in [i16::MIN, i16::MAX, 0] {
            let animation = one_joint_animation(&[translation, translation]);
            for scale_q12 in [0x1000u16, 0x2000, u16::MAX] {
                for origin_x in [-1_000_000i32, 1_000_000] {
                    let pose = ActorPoseSnapshot::new(
                        SimTick::from_u32(0),
                        animation,
                        0,
                        None,
                        WorldVertex::new(origin_x, 1_000_000, -1_000_000),
                        spun,
                        LocalToWorldScale::from_q12(scale_q12),
                        ModelPoseTranslation {
                            x: 32_767,
                            y: -32_768,
                            z: 32_767,
                        },
                    );
                    let (joint, _basis) = pose
                        .joint_world_transform_and_basis(0)
                        .expect("extreme pose still samples");
                    assert_sane(joint.translation.x, "weapon origin x");
                    assert_sane(joint.translation.y, "weapon origin y");
                    assert_sane(joint.translation.z, "weapon origin z");

                    // The longest authored blade in tracked content is 30k
                    // model units; push the full compact range both ways.
                    let record = CombatCapsuleRecord {
                        joint: 0,
                        flags: 0,
                        action: 0,
                        reserved: 0,
                        start: [32_767, -32_768, 32_767],
                        end: [-32_768, 32_767, -32_768],
                        radius: 255,
                        active_start_frame: 0,
                        active_end_frame: 0,
                        damage: 0,
                        poise_damage: 0,
                        projectile_speed: 0,
                        projectile_lifetime_ticks: 0,
                        projectile_min_range: 0,
                        projectile_max_range: 0,
                        projectile_tint_rgb: [0; 3],
                        projectile_damage_channel: psx_level::projectile_damage_channel::ZENITH,
                        projectile_core_rgb: [0; 3],
                        projectile_trail_segments: 0,
                        projectile_glow_rgb: [0; 3],
                        projectile_length_ticks: 0,
                        projectile_impact_rgb: [0; 3],
                        projectile_trail_spacing_ticks: 0,
                        projectile_charge_start_frame: 0,
                        projectile_glow_scale_q8: 0,
                        projectile_impact_lifetime_ticks: 0,
                        projectile_reserved: 0,
                    };
                    let capsule =
                        transform_actor_combat_capsule(&record, &pose).expect("extreme capsule");
                    for (axis, what) in ["x", "y", "z"].iter().enumerate() {
                        assert_sane(capsule.start[axis], &std::format!("blade start {what}"));
                        assert_sane(capsule.end[axis], &std::format!("blade end {what}"));
                    }
                }
            }
        }
    }

    #[test]
    fn completed_spawn_crossfade_cannot_leak_the_outgoing_pose() {
        let outgoing = one_joint_animation(&[i16::MIN, i16::MIN]);
        let incoming = one_joint_animation(&[100, 100]);
        let blend_from = outgoing
            .looped_pose_sample_q12(0)
            .map(|sample| ModelPoseBlend {
                joint_mask: u32::MAX,
                sample,
                alpha_q12: 1 << 12,
            });
        let pose = snapshot(1, incoming, blend_from);

        assert_eq!(
            pose.joint_world_transform(0)
                .expect("joint transform")
                .translation,
            WorldVertex::new(1_150, 2_000, 3_000)
        );
    }
}
