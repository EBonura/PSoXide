//! Model-asset decode and the player/instance/equipment render policy,
//! carved out of `editor-playtest`'s `model_rendering` module family
//! (phase 2 of docs/game-runtime-plan.md). Cooked tables arrive
//! bundled as `&'static` psx-level records in [`ModelTables`],
//! capacities as `const N` generic parameters, knobs as
//! [`ModelDrawKnobs`]/[`ShadowTuning`] values, the projected-vertex
//! and joint scratch as an owned [`ModelDrawScratch`], and the
//! example's VRAM atlas uploader as a closure until its glue fully
//! migrates.

use psx_asset::{Animation, Model, ModelPart, ModelVertex};
use psx_engine::MaskedPoseBlend as ModelPoseBlend;
use psx_engine::{
    projected_triangle_batchable, telemetry, Angle, CullMode, DepthPolicy, JointViewTransform,
    JointWorldTransform, LocalToWorldScale, Mat3I16, ModelPoseTranslation, ModelUvMapping,
    ModelUvOffset, PredecodedModelInfo, PrimitivePacketArena, PrimitiveSink, ProjectedLit,
    ProjectedVertex, RoomPoint, SimTick, TexturedModelGeometry, TexturedModelLayer,
    TexturedModelRenderFace, TexturedModelRenderStats, VideoHz, WorldCamera, WorldRenderPass,
    WorldSurfaceOptions, WorldVertex,
};
use psx_gpu::{
    material::{BlendMode, TextureMaterial},
    prim::{LineMono, QuadGouraudBlended, TriTextured},
};
use psx_level::{
    model_clip_flags, model_override_blend, AssetId, AssetKind, CharacterAnimationAction,
    EntityRecord, EquipmentRecord, LevelMaterialSidedness, LevelModelClipBoundsRecord,
    LevelModelClipRecord, LevelModelFrameBoundsRecord, LevelModelInstanceRecord,
    LevelModelMaterialOverride, LevelModelRecord, LevelModelSecondaryLayer, LevelModelSocketRecord,
    LevelWeaponRecord, ModelClipIndex, ModelClipTableIndex, ModelIndex, ModelSocketIndex,
    RoomIndex, WeaponAppearanceRecord, WeaponHitShapeRecord, WeaponHitboxRecord,
};
use psx_math::int32::{clamp_i16, square_i32_saturating};

use crate::actor_pose::ActorPoseSnapshot;
use crate::character::{PlayerAnim, RuntimeCharacter};
use crate::fighter_anim::AnimFade;
use crate::room_lighting::RuntimeRoomLighting;
use crate::vram::{vram_slot_texture_size_u8, VramSlot};

mod equipment;
pub use equipment::ASSEMBLED_Q12;
mod death_dissolve;
pub use death_dissolve::{ModelDeathCapture, ModelDeathDissolve};
mod dash_assembly;
pub use dash_assembly::PlayerDashAssembly;
mod scarf;
pub use scarf::PlayerScarf;
mod instances;
mod phase_assembly;
mod shadows;
pub use phase_assembly::ModelPhaseAssembly;

pub use self::shadows::{
    draw_actor_projected_shadow, draw_model_instance_projected_shadows, projected_shadow_material,
    projected_shadow_options, projected_shadow_origin, projected_shadow_rotation,
    ProjectedShadowTuning, ShadowLight,
};

#[cfg(feature = "collision-debug-overlay")]
pub use self::instances::draw_collision_cylinder_debug;
pub use self::instances::{
    accumulate_model_instance_draw_stats, actor_shadow_radius, add_entity_legs_layer,
    draw_actor_shadow, draw_ground_decal, draw_model_instance_from_pose,
    draw_model_instance_shadows, draw_model_instances, resolve_instance_actor_pose,
    InstanceActorPoseSnapshot, ModelInstanceDrawStats, ModelInstancePoseLayer,
    ModelInstancePoseOverride,
};

/// The cooked model-family tables the render policy walks, bundled so
/// call sites thread one value.
#[derive(Copy, Clone)]
pub struct ModelTables {
    /// Per-clip pose anchors + frame-bounds directory.
    pub model_clip_bounds: &'static [LevelModelClipBoundsRecord],
    /// Per-frame bounding spheres the directory indexes.
    pub model_frame_bounds: &'static [LevelModelFrameBoundsRecord],
    /// Authored attachment sockets.
    pub model_sockets: &'static [LevelModelSocketRecord],
    /// Placed model instances.
    pub model_instances: &'static [LevelModelInstanceRecord],
    /// Authored equipment placements.
    pub equipment: &'static [EquipmentRecord],
    /// Weapon definitions.
    pub weapons: &'static [LevelWeaponRecord],
    /// Weapon hitbox windows.
    pub weapon_hitboxes: &'static [WeaponHitboxRecord],
    /// Cooked entities (the first-pass hitbox targets).
    pub entities: &'static [EntityRecord],
}

/// Player equipment records the wireframe timing can address.
pub const MAX_PLAYER_EQUIPMENT: usize = 8;

/// Energy treatment applied while an authored weapon is materialised.
///
/// The atlas stays unchanged. The treatment modulates the textured weapon and
/// its construction cage with one authored colour while keeping the draw
/// opaque.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct EquipmentMaterializationSkin {
    /// Flat PS1 texture modulation and wireframe colour.
    pub color: (u8, u8, u8),
}

/// Screen-space colour sweep applied to an actor's existing textured packets.
///
/// The sweep changes only each triangle's modulation word while it is being
/// submitted. It does not draw the model twice and owns no vertex or packet
/// buffer, which keeps a stance mutation readable without doubling actor
/// geometry cost. `progress_q12` raises the coloured region from `bottom_y`
/// toward `top_y`; a narrow feather keeps the boundary from looking like a
/// hard horizontal cut on coarse meshes.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ModelTintSweep {
    color: (u8, u8, u8),
    frontier_y: i16,
}

/// Eight pixels on either side of the rising frontier. Keeping this a power
/// of two turns the per-triangle blend strength into one shift on MIPS.
const MODEL_TINT_SWEEP_FEATHER_PX: i32 = 8;

impl ModelTintSweep {
    /// Build a bottom-to-top stance-colour sweep.
    pub fn rising(color: (u8, u8, u8), progress_q12: u16, first_y: i16, second_y: i16) -> Self {
        let (top_y, bottom_y) = if first_y <= second_y {
            (first_y, second_y)
        } else {
            (second_y, first_y)
        };
        let span = (bottom_y as i32).saturating_sub(top_y as i32).max(1);
        let progress_q12 = if progress_q12 > 4096 {
            4096
        } else {
            progress_q12
        };
        let frontier_y = (bottom_y as i32)
            .saturating_sub(span.saturating_mul(progress_q12 as i32) / 4096)
            .clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        Self { color, frontier_y }
    }

    fn tint_at_y(self, base: (u8, u8, u8), y: i16) -> (u8, u8, u8) {
        let band_position = i32::from(y)
            .saturating_sub(i32::from(self.frontier_y))
            .saturating_add(MODEL_TINT_SWEEP_FEATHER_PX)
            .clamp(0, MODEL_TINT_SWEEP_FEATHER_PX * 2);
        let strength_q8 = band_position << 4;
        (
            lerp_tint_channel(base.0, self.color.0, strength_q8),
            lerp_tint_channel(base.1, self.color.1, strength_q8),
            lerp_tint_channel(base.2, self.color.2, strength_q8),
        )
    }

    /// Apply this sweep to a just-submitted range of textured model packets.
    ///
    /// This is deliberately a packet post-pass: the shipping projection and
    /// face walkers retain their one existing monomorphization and their hot
    /// inner loops gain no stance-effect branch.
    ///
    /// # Safety
    ///
    /// Every arena slot from `first_slot` through the arena's current cursor
    /// must contain a [`TriTextured`] emitted by one model submit. Call this
    /// immediately after that submit, before any other packet type is pushed.
    pub unsafe fn apply_to_model_packets(
        self,
        arena: &mut PrimitivePacketArena<'_>,
        first_slot: usize,
    ) -> bool {
        let end_slot = arena.used_slots();
        // SAFETY: forwarded from this method's caller contract.
        unsafe {
            arena.mutate_typed_slots::<TriTextured>(first_slot, end_slot, |triangle| {
                tint_model_triangle(triangle, self);
            })
        }
    }
}

fn lerp_tint_channel(base: u8, target: u8, strength_q8: i32) -> u8 {
    let base = i32::from(base);
    (base + (i32::from(target) - base) * strength_q8 / 256).clamp(0, 255) as u8
}

#[inline]
fn tint_model_triangle(triangle: &mut TriTextured, sweep: ModelTintSweep) {
    let screen_y = |word: u32| i32::from((word >> 16) as u16 as i16);
    let average_y = ((screen_y(triangle.v0) + screen_y(triangle.v1) + screen_y(triangle.v2)) / 3)
        .clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    let base = (
        triangle.color_cmd as u8,
        (triangle.color_cmd >> 8) as u8,
        (triangle.color_cmd >> 16) as u8,
    );
    let tint = sweep.tint_at_y(base, average_y);
    triangle.color_cmd = (triangle.color_cmd & 0xff00_0000)
        | u32::from(tint.0)
        | (u32::from(tint.1) << 8)
        | (u32::from(tint.2) << 16);
}

impl EquipmentMaterializationSkin {
    /// Build the opaque energy treatment used by Horizon and Zenith.
    pub const fn opaque(color: (u8, u8, u8)) -> Self {
        Self { color }
    }
}

/// Pull a model's lit modulation tint toward a colour after room lighting.
///
/// Room lighting shades a model with one tint, so this is one lerp per draw:
/// it keeps a colour identity readable under strongly coloured room light
/// without touching any packet.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LitTintBias {
    /// Colour the lit tint moves toward.
    pub color: (u8, u8, u8),
    /// How far it moves, Q8 (256 replaces the lit tint).
    pub strength_q8: u16,
}

impl LitTintBias {
    /// `material` with its lit tint moved toward [`Self::color`].
    pub fn apply(self, material: TextureMaterial) -> TextureMaterial {
        let (r, g, b) = material.tint();
        let strength = i32::from(self.strength_q8.min(256));
        material.with_tint((
            lerp_tint_channel(r, self.color.0, strength),
            lerp_tint_channel(g, self.color.1, strength),
            lerp_tint_channel(b, self.color.2, strength),
        ))
    }
}

/// Model draw policy knobs, as one value: the split threshold and
/// per-frame draw caps the game selects. The culling/profiling
/// TOGGLES ride as `const` parameters on the draw functions instead
/// (`BOUNDS_CULL`/`PROFILE`) so a disabled path costs nothing, exactly
/// like the compile-time consts they were before the carve.
#[derive(Copy, Clone)]
pub struct ModelDrawKnobs {
    /// Projected edge threshold used to subdivide close model triangles.
    pub texture_split_max_edge: u16,
    /// Cap on placed model instances rendered per frame.
    pub max_model_instances: usize,
    /// Cap on attached weapon/equipment visuals rendered per frame.
    pub max_equipment_draws: usize,
    /// How far up the blade each player equipment record has grown, Q12, one
    /// entry per record in table order. The weapon's faces are sorted
    /// hilt-first, so this is how much of the face list gets an outline; zero
    /// draws nothing at all, which is also how a record is held back.
    ///
    /// Per record rather than one shared value because each weapon appears on
    /// its own beat: the light sword on the first throw of the arm, the heavy
    /// one on the second.
    pub equipment_wire_q12: [u16; MAX_PLAYER_EQUIPMENT],
    /// Per-record energy colour. `None` preserves the ordinary
    /// opaque texture and the legacy green construction cage.
    pub equipment_materialization_skins:
        [Option<EquipmentMaterializationSkin>; MAX_PLAYER_EQUIPMENT],
    /// Energy colour for equipment riding a model INSTANCE (enemies), which
    /// has no per-record wireframe beat to key off. `None` keeps the weapon's
    /// own lit texture.
    pub instance_equipment_skin: Option<EquipmentMaterializationSkin>,
    /// Apply the authored hidden -> partial wireframe -> textured visibility
    /// envelope. Instance equipment and previews that do not use an authored
    /// beat leave this disabled and draw the complete textured model.
    pub equipment_materialization: bool,
}

/// Actor floor-shadow tuning, as one value.
#[derive(Copy, Clone)]
pub struct ShadowTuning {
    /// Lift above the floor so the decal never z-fights it.
    pub floor_lift: i32,
    /// Depth bias pushing the decal behind co-planar geometry.
    pub depth_bias: i32,
    /// Shadow radius scale numerator over the actor radius.
    pub radius_scale_num: i32,
    /// Shadow radius scale denominator.
    pub radius_scale_den: i32,
    /// Smallest shadow radius.
    pub radius_min: i32,
    /// Largest shadow radius.
    pub radius_max: i32,
}

/// Q8 fixed-point identity for per-instance visual model scale.
pub const MODEL_VISUAL_SCALE_ONE_Q8: u16 = 256;

/// Owned projected-vertex + joint-transform scratch for the model
/// submit paths (formerly the example's `MODEL_VERTICES` and
/// `JOINT_VIEW_TRANSFORMS` statics).
pub struct ModelDrawScratch<const MODEL_VERTEX_CAP: usize, const JOINT_CAP: usize> {
    vertices: [ProjectedVertex; MODEL_VERTEX_CAP],
    joints: [JointViewTransform; JOINT_CAP],
}

impl<const MODEL_VERTEX_CAP: usize, const JOINT_CAP: usize>
    ModelDrawScratch<MODEL_VERTEX_CAP, JOINT_CAP>
{
    /// All-zero scratch (link-time `.bss`-safe); every use overwrites
    /// before reading.
    pub const fn zeroed() -> Self {
        Self {
            vertices: [ProjectedVertex::new(0, 0, 0); MODEL_VERTEX_CAP],
            joints: [JointViewTransform::ZERO; JOINT_CAP],
        }
    }
}

/// Parsed, VRAM-bound model payload ready for the hot render path.
#[derive(Copy, Clone)]
#[allow(missing_docs)]
pub struct RuntimeModelAsset {
    /// Index into the cooked `MODELS` table.
    pub index: ModelIndex,
    pub model_info: PredecodedModelInfo,
    pub material: TextureMaterial,
    pub clip_first: ModelClipTableIndex,
    pub clip_count: u16,
    pub default_clip: ModelClipIndex,
    pub socket_first: ModelSocketIndex,
    pub socket_count: u16,
    pub face_first: u16,
    pub face_count: u16,
    pub part_first: u16,
    pub part_count: u16,
    pub vertex_first: u16,
    pub vertex_count: u16,
    pub requires_cpu_blend: bool,
    pub double_sided: bool,
    /// Reflection-only atlas dimensions for equipment using packed facet normals.
    pub facet_reflection_size: Option<(u8, u8)>,
    pub world_height: u16,
    pub collision_radius: u16,
    pub local_to_world: LocalToWorldScale,
    /// Origin-to-feet distance of the bind pose in MODEL units; scale it with
    /// the instance's composed local-to-world to get the floor lift. See
    /// `Model::bind_pose_floor_lift`.
    pub floor_lift: i32,
    /// The skeleton's upper body and legs, for layered clips.
    pub body_masks: crate::fighter_anim::BodyJointMasks,
}

/// Resolved player model plus its render-independent pose authority.
///
/// This is the handoff object a gameplay loop can build once per simulation
/// tick and share between body, equipment, and combat consumers.
#[derive(Copy, Clone)]
pub struct PlayerActorPoseSnapshot {
    model: RuntimeModelAsset,
    action: CharacterAnimationAction,
    clip_local: ModelClipIndex,
    clip_first_root_xz: Option<[i32; 2]>,
    action_tick: u32,
    pose: ActorPoseSnapshot,
}

impl PlayerActorPoseSnapshot {
    /// Runtime model whose skeleton the pose samples.
    pub const fn model(&self) -> RuntimeModelAsset {
        self.model
    }

    /// The same pose drawn through `material` instead of the model's own
    /// atlas material, e.g. a recoloured palette of the same atlas.
    pub const fn with_atlas_material(mut self, material: TextureMaterial) -> Self {
        self.model.material = material;
        self
    }

    /// Gameplay action that produced this pose.
    pub const fn action(&self) -> CharacterAnimationAction {
        self.action
    }

    /// Model-local clip index active for this snapshot.
    pub const fn clip_local(&self) -> ModelClipIndex {
        self.clip_local
    }

    /// This clip's first-frame root translation on the XZ plane, the constant
    /// half of an in-place clip's root-motion correction.
    ///
    /// It is a property of the clip, not of the playback phase, so decoding it
    /// again on every simulation tick is repeat work. Carrying it on the
    /// snapshot lets the next tick hand it back to
    /// [`resolve_player_actor_pose`] whenever the clip has not changed, which
    /// needs no cache outside the pose state that already exists and cannot go
    /// stale: a different clip simply misses.
    pub const fn clip_first_root_xz(&self) -> Option<[i32; 2]> {
        self.clip_first_root_xz
    }

    /// Replace the authoritative skeleton presentation while retaining gameplay action timing.
    pub const fn with_pose(mut self, pose: ActorPoseSnapshot) -> Self {
        self.pose = pose;
        self
    }

    /// Use the presentation clip's bounds and invalidate cached root correction.
    pub const fn with_presentation_clip(mut self, clip: ModelClipIndex) -> Self {
        self.clip_local = clip;
        self.clip_first_root_xz = None;
        self
    }

    /// Shared actor pose consumed by rendering, sockets, and hit volumes.
    pub const fn pose(&self) -> &ActorPoseSnapshot {
        &self.pose
    }

    /// Advance an in-place clip by distance before sampling articulation.
    /// The gameplay clock and the outgoing sample remain independent.
    pub fn set_cycle_q12(&mut self, cycle: u16) {
        let frames = self.pose.animation().frame_count().saturating_sub(1);
        self.pose
            .set_phase_q12(u32::from(cycle.min(4095)) * u32::from(frames));
    }

    /// Set a masked layer before articulation without moving the retained pose.
    /// A primary weight of zero shows only the layer on the selected joints.
    pub fn set_joint_layer(
        &mut self,
        animation: Animation<'static>,
        phase: u32,
        mask: u32,
        primary_weight: u16,
    ) {
        self.pose
            .set_weighted_joint_layer(animation, phase, mask, primary_weight);
    }

    /// Compose the final procedural layer without copying the model or pose.
    pub fn set_articulation<const N: usize>(
        &mut self,
        rig: &'static [psx_engine::articulation::Bend; N],
        turns: [i16; N],
    ) {
        self.pose.set_articulation(rig, turns);
    }
}

impl RuntimeModelAsset {
    fn from_record(
        index: ModelIndex,
        record: &LevelModelRecord,
        face_pool: &mut [TexturedModelRenderFace],
        face_cursor: &mut usize,
        part_pool: &mut [ModelPart],
        part_cursor: &mut usize,
        vertex_pool: &mut [ModelVertex],
        vertex_cursor: &mut usize,
        resolve_asset_bytes: &mut impl FnMut(AssetId, AssetKind) -> Option<&'static [u8]>,
        ensure_model_atlas_uploaded: &mut impl FnMut(AssetId, &[u8]) -> Option<VramSlot>,
    ) -> Option<Self> {
        let mesh_bytes = resolve_asset_bytes(record.mesh_asset, AssetKind::ModelMesh)?;
        let model = Model::from_bytes(mesh_bytes).ok()?;
        let texture_asset = record.texture_asset?;
        let atlas_bytes = resolve_asset_bytes(texture_asset, AssetKind::Texture)?;
        let atlas_slot = ensure_model_atlas_uploaded(texture_asset, atlas_bytes)?;
        Self::from_decoded_model(
            index,
            record,
            model,
            atlas_slot,
            face_pool,
            face_cursor,
            part_pool,
            part_cursor,
            vertex_pool,
            vertex_cursor,
        )
    }

    /// Decode one model from short-lived mesh staging bytes and a VRAM-bound
    /// atlas. All data needed after loading is copied into the supplied pools,
    /// so `mesh_bytes` may be reused as soon as this function returns.
    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(target_arch = "mips", optimize(size))]
    pub fn from_record_bytes(
        index: ModelIndex,
        record: &LevelModelRecord,
        mesh_bytes: &[u8],
        atlas_slot: VramSlot,
        face_pool: &mut [TexturedModelRenderFace],
        face_cursor: &mut usize,
        part_pool: &mut [ModelPart],
        part_cursor: &mut usize,
        vertex_pool: &mut [ModelVertex],
        vertex_cursor: &mut usize,
    ) -> Option<Self> {
        let model = Model::from_bytes(mesh_bytes).ok()?;
        Self::from_decoded_model(
            index,
            record,
            model,
            atlas_slot,
            face_pool,
            face_cursor,
            part_pool,
            part_cursor,
            vertex_pool,
            vertex_cursor,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn from_decoded_model(
        index: ModelIndex,
        record: &LevelModelRecord,
        model: Model<'_>,
        atlas_slot: VramSlot,
        face_pool: &mut [TexturedModelRenderFace],
        face_cursor: &mut usize,
        part_pool: &mut [ModelPart],
        part_cursor: &mut usize,
        vertex_pool: &mut [ModelVertex],
        vertex_cursor: &mut usize,
    ) -> Option<Self> {
        let mut next_face_cursor = *face_cursor;
        let face_first = next_face_cursor;
        let face_count = decode_model_render_faces(
            model,
            atlas_slot.texture_width,
            atlas_slot.texture_height,
            face_pool,
            &mut next_face_cursor,
        )?;
        let mut next_part_cursor = *part_cursor;
        let mut next_vertex_cursor = *vertex_cursor;
        let (part_first, part_count, vertex_first, vertex_count) = decode_model_render_geometry(
            model,
            part_pool,
            &mut next_part_cursor,
            vertex_pool,
            &mut next_vertex_cursor,
        )?;
        *face_cursor = next_face_cursor;
        *part_cursor = next_part_cursor;
        *vertex_cursor = next_vertex_cursor;
        Some(Self {
            index,
            model_info: model.into(),
            material: TextureMaterial::opaque(
                atlas_slot.clut_word,
                atlas_slot.tpage_word,
                (0x80, 0x80, 0x80),
            )
            .with_texture_window(atlas_slot.texture_window),
            clip_first: record.clip_first,
            clip_count: record.clip_count,
            default_clip: record.default_clip,
            socket_first: record.socket_first,
            socket_count: record.socket_count,
            face_first: face_first as u16,
            face_count: face_count as u16,
            part_first: part_first as u16,
            part_count: part_count as u16,
            vertex_first: vertex_first as u16,
            vertex_count: vertex_count as u16,
            requires_cpu_blend: model_requires_cpu_blend(model),
            double_sided: model.is_double_sided(),
            facet_reflection_size: (model.flags() & MODEL_FACET_REFLECTION_UVS != 0).then_some((
                atlas_slot.texture_width.min(255) as u8,
                atlas_slot.texture_height.min(255) as u8,
            )),
            world_height: record.world_height,
            collision_radius: record.collision_radius,
            local_to_world: LocalToWorldScale::from_q12(model.local_to_world_q12()),
            floor_lift: model.bind_pose_floor_lift(),
            body_masks: crate::fighter_anim::BodyJointMasks::from_parents(
                model.joint_count(),
                |joint| model.joint(joint).and_then(|record| record.parent()),
            ),
        })
    }

    /// The parsed animation for a model-local clip index, if loaded.
    pub fn clip<const MAX_RUNTIME_MODEL_CLIPS: usize>(
        self,
        clips: &[Option<Animation<'static>>; MAX_RUNTIME_MODEL_CLIPS],
        local_clip: ModelClipIndex,
    ) -> Option<Animation<'static>> {
        let index = self.clip_table_index(local_clip)?.to_usize();
        clips.get(index).copied().flatten()
    }

    fn clip_table_index(self, local_clip: ModelClipIndex) -> Option<ModelClipTableIndex> {
        if local_clip.raw() >= self.clip_count {
            return None;
        }
        Some(ModelClipTableIndex(
            self.clip_first.raw().saturating_add(local_clip.raw()),
        ))
    }
}

/// Decode a cooked [`model_override_blend`] code into the SDK blend
/// mode. Unknown codes render opaque.
pub const fn model_override_blend_mode(code: u8) -> BlendMode {
    match code {
        model_override_blend::AVERAGE => BlendMode::Average,
        model_override_blend::ADD => BlendMode::Add,
        model_override_blend::SUBTRACT => BlendMode::Subtract,
        model_override_blend::ADD_QUARTER => BlendMode::AddQuarter,
        _ => BlendMode::Opaque,
    }
}

/// Covering material for a model override resolved to a VRAM slot:
/// the slot's tpage/CLUT/texture-window with the authored blend mode
/// and tint. Model UVs address the override texture directly; the
/// slot texture window wraps them for packed power-of-two textures.
pub fn model_override_material(
    slot: VramSlot,
    material_override: LevelModelMaterialOverride,
) -> TextureMaterial {
    let [r, g, b] = material_override.tint_rgb;
    TextureMaterial::blended(
        slot.clut_word,
        slot.tpage_word,
        (r, g, b),
        model_override_blend_mode(material_override.blend_mode),
    )
    .with_texture_window(slot.texture_window)
}

/// Resolve one cooked secondary model layer to its independently tinted and
/// blended VRAM material. A non-resident layer is skipped rather than
/// disturbing the base model draw.
fn model_secondary_material(
    layer: LevelModelSecondaryLayer,
    slot: VramSlot,
) -> (TextureMaterial, u8, u8) {
    let [r, g, b] = layer.tint_rgb;
    (
        TextureMaterial::blended(
            slot.clut_word,
            slot.tpage_word,
            (r, g, b),
            model_override_blend_mode(layer.blend_mode),
        )
        .with_texture_window(slot.texture_window),
        vram_slot_texture_size_u8(slot.texture_width),
        vram_slot_texture_size_u8(slot.texture_height),
    )
}

/// Resolve one moving secondary pass without touching texture residency. The
/// fixed simulation tick drives only byte-sized UV displacement.
fn model_secondary_layer(
    layer: LevelModelSecondaryLayer,
    elapsed_tick: SimTick,
    video_hz: VideoHz,
    room_reflection_probe: Option<VramSlot>,
    resolve_override_texture: &mut impl FnMut(AssetId) -> Option<VramSlot>,
) -> Option<TexturedModelLayer> {
    let slot = if layer.uses_room_reflection_probe() {
        match layer.texture_asset {
            Some(texture_asset) => resolve_override_texture(texture_asset)?,
            None => room_reflection_probe?,
        }
    } else {
        resolve_override_texture(layer.texture_asset?)?
    };
    let (mut material, texture_width, texture_height) = model_secondary_material(layer, slot);
    if layer.uses_room_reflection_probe() {
        let strength = u16::from(layer.reflection_strength());
        let [r, g, b] = layer.tint_rgb;
        material = material.with_tint((
            ((u16::from(r) * strength + 127) / 255) as u8,
            ((u16::from(g) * strength + 127) / 255) as u8,
            ((u16::from(b) * strength + 127) / 255) as u8,
        ));
    }
    let [mut u, mut v] = layer
        .motion
        .offset_at_tick(elapsed_tick.as_u32(), video_hz.as_u16());
    u %= texture_width.max(1);
    v %= texture_height.max(1);
    let offset = ModelUvOffset::new(u, v);
    let mapping = if layer.uses_room_reflection_probe() {
        if layer.texture_asset.is_some() && layer.uses_facet_reflection() {
            ModelUvMapping::FacetReflection {
                texture_width,
                texture_height,
                roughness: layer.reflection_roughness_level(),
            }
        } else if layer.texture_asset.is_some() {
            ModelUvMapping::CameraCrystal {
                roughness: layer.reflection_roughness_level(),
            }
        } else {
            ModelUvMapping::ScreenSpaceReflection {
                texture_width,
                texture_height,
                roughness: layer.reflection_roughness_level(),
                uv_offset: offset,
            }
        }
    } else {
        ModelUvMapping::Authored
    };
    Some(
        TexturedModelLayer::new(material)
            .with_uv_mapping(mapping)
            .with_uv_offset(if mapping.is_authored() {
                offset
            } else {
                ModelUvOffset::ZERO
            }),
    )
}

/// Apply an override's blend and tint to the model's own baked
/// atlas. CLUT, tpage address/depth, and texture window stay intact.
pub const fn model_override_atlas_material(
    atlas: TextureMaterial,
    material_override: LevelModelMaterialOverride,
) -> TextureMaterial {
    let [r, g, b] = material_override.tint_rgb;
    atlas
        .with_blend_mode(model_override_blend_mode(material_override.blend_mode))
        .with_tint((r, g, b))
}

/// Winding cull for a model override's authored face sidedness.
pub const fn model_override_cull_mode(material_override: LevelModelMaterialOverride) -> CullMode {
    match material_override.sidedness() {
        LevelMaterialSidedness::Front => CullMode::Back,
        LevelMaterialSidedness::Back => CullMode::Front,
        LevelMaterialSidedness::Both => CullMode::None,
    }
}

/// Resolve the material + cull mode one model draw uses. A model with an
/// authored covering texture waits until that texture is resident instead of
/// exposing its native atlas as a visible one-frame placeholder.
#[inline]
fn model_material_and_cull(
    runtime_model: RuntimeModelAsset,
    material_override: Option<LevelModelMaterialOverride>,
    room_reflection_probe: Option<VramSlot>,
    elapsed_tick: SimTick,
    video_hz: VideoHz,
    resolve_override_texture: &mut impl FnMut(AssetId) -> Option<VramSlot>,
) -> Option<(TextureMaterial, CullMode, ModelUvMapping)> {
    let base_cull = if runtime_model.double_sided {
        CullMode::None
    } else {
        CullMode::Back
    };
    match material_override {
        Some(material_override) => {
            let [u, v] = material_override
                .motion
                .offset_at_tick(elapsed_tick.as_u32(), video_hz.as_u16());
            let uv_offset = ModelUvOffset::new(u, v);
            let atlas = model_override_atlas_material(runtime_model.material, material_override);
            if material_override.uses_room_reflection_probe() {
                let reflection_slot = match material_override.texture_asset {
                    Some(texture_asset) => resolve_override_texture(texture_asset),
                    None => room_reflection_probe,
                };
                if let Some(slot) = reflection_slot {
                    let strength = u16::from(material_override.reflection_strength());
                    let mut reflection_override = material_override;
                    for channel in &mut reflection_override.tint_rgb {
                        *channel = ((u16::from(*channel) * strength + 127) / 255) as u8;
                    }
                    let mapping = if material_override.texture_asset.is_some()
                        && material_override.uses_facet_reflection()
                    {
                        ModelUvMapping::FacetReflection {
                            texture_width: vram_slot_texture_size_u8(slot.texture_width),
                            texture_height: vram_slot_texture_size_u8(slot.texture_height),
                            roughness: material_override.reflection_roughness_level(),
                        }
                    } else if material_override.texture_asset.is_some() {
                        ModelUvMapping::CameraCrystal {
                            roughness: material_override.reflection_roughness_level(),
                        }
                    } else {
                        ModelUvMapping::ScreenSpaceReflection {
                            texture_width: vram_slot_texture_size_u8(slot.texture_width),
                            texture_height: vram_slot_texture_size_u8(slot.texture_height),
                            roughness: material_override.reflection_roughness_level(),
                            uv_offset,
                        }
                    };
                    return Some((
                        model_override_material(slot, reflection_override),
                        model_override_cull_mode(material_override),
                        mapping,
                    ));
                }
            }
            let material = match material_override.texture_asset {
                Some(texture_asset) => resolve_override_texture(texture_asset)
                    .map(|slot| model_override_material(slot, material_override))?,
                None => atlas,
            };
            Some((
                material,
                model_override_cull_mode(material_override),
                if uv_offset.is_zero() {
                    ModelUvMapping::Authored
                } else {
                    ModelUvMapping::AuthoredOffset(uv_offset)
                },
            ))
        }
        None => Some((runtime_model.material, base_cull, ModelUvMapping::Authored)),
    }
}

fn model_requires_cpu_blend(model: Model<'_>) -> bool {
    let joint_count = model.joint_count() as usize;
    let mut i = 0u16;
    while i < model.vertex_count() {
        if let Some(vertex) = model.vertex(i) {
            if vertex.is_blend() && (vertex.joint1 as usize) < joint_count {
                return true;
            }
        }
        i = i.saturating_add(1);
    }
    false
}

/// Material-study extension: PSMD flag bit 6 marks the six UV bytes as
/// Q7 normal XYZ, dominant joint, and a 16-bit corner-gradient word.
/// This reflection-only model must be drawn with FacetReflection mapping.
const MODEL_FACET_REFLECTION_UVS: u16 = 1 << 6;

fn decode_model_render_faces(
    model: Model<'_>,
    texture_width: u16,
    texture_height: u16,
    face_pool: &mut [TexturedModelRenderFace],
    face_cursor: &mut usize,
) -> Option<usize> {
    let face_count = model.face_count() as usize;
    if model.vertex_count() > 0x4000 {
        return None;
    }
    if face_count > u16::MAX as usize || face_pool.len().saturating_sub(*face_cursor) < face_count {
        return None;
    }

    // Reflection metadata uses every bit, including signed normals and
    // the gradient enable bit. Atlas UV clamping would corrupt it.
    let (max_u, max_v) = if model.flags() & MODEL_FACET_REFLECTION_UVS != 0 {
        (u8::MAX, u8::MAX)
    } else {
        model_render_uv_limits(texture_width, texture_height)
    };
    let mut i = 0usize;
    while i < face_count {
        let face = model.face(i as u16)?;
        let vertex_count = model.vertex_count();
        if face
            .corners
            .iter()
            .any(|corner| corner.vertex_index >= vertex_count)
        {
            return None;
        }
        face_pool[*face_cursor + i] = TexturedModelRenderFace::new_with_palette_bank(
            [
                face.corners[0].vertex_index,
                face.corners[1].vertex_index,
                face.corners[2].vertex_index,
            ],
            [
                clamp_model_render_uv(face.corners[0].uv, max_u, max_v),
                clamp_model_render_uv(face.corners[1].uv, max_u, max_v),
                clamp_model_render_uv(face.corners[2].uv, max_u, max_v),
            ],
            model.face_palette_bank(i as u16)?,
        );
        i += 1;
    }
    *face_cursor += face_count;
    Some(face_count)
}

fn decode_model_render_geometry(
    model: Model<'_>,
    part_pool: &mut [ModelPart],
    part_cursor: &mut usize,
    vertex_pool: &mut [ModelVertex],
    vertex_cursor: &mut usize,
) -> Option<(usize, usize, usize, usize)> {
    let part_count = model.part_count() as usize;
    let vertex_count = model.vertex_count() as usize;
    if part_count > u16::MAX as usize
        || vertex_count > u16::MAX as usize
        || part_pool.len().saturating_sub(*part_cursor) < part_count
        || vertex_pool.len().saturating_sub(*vertex_cursor) < vertex_count
    {
        return None;
    }

    let part_first = *part_cursor;
    let vertex_first = *vertex_cursor;
    let mut i = 0usize;
    while i < part_count {
        part_pool[part_first + i] = model.part(i as u16)?;
        i += 1;
    }
    i = 0;
    while i < vertex_count {
        vertex_pool[vertex_first + i] = model.vertex(i as u16)?;
        i += 1;
    }
    *part_cursor += part_count;
    *vertex_cursor += vertex_count;
    Some((part_first, part_count, vertex_first, vertex_count))
}

fn model_render_uv_limits(texture_width: u16, texture_height: u16) -> (u8, u8) {
    (
        model_render_uv_max(texture_width),
        model_render_uv_max(texture_height),
    )
}

/// Largest u8 UV coordinate addressing a `size`-texel texture.
#[inline(always)]
pub fn model_render_uv_max(size: u16) -> u8 {
    size.saturating_sub(1).min(u16::from(u8::MAX)) as u8
}

fn clamp_model_render_uv(uv: (u8, u8), max_u: u8, max_v: u8) -> (u8, u8) {
    (uv.0.min(max_u), uv.1.min(max_v))
}

fn runtime_model_faces(
    model: RuntimeModelAsset,
    face_pool: &[TexturedModelRenderFace],
) -> &[TexturedModelRenderFace] {
    let first = model.face_first as usize;
    let count = model.face_count as usize;
    let end = first.saturating_add(count).min(face_pool.len());
    if first >= end || first >= face_pool.len() {
        &[]
    } else {
        &face_pool[first..end]
    }
}

fn runtime_model_geometry<'a>(
    model: RuntimeModelAsset,
    part_pool: &'a [ModelPart],
    vertex_pool: &'a [ModelVertex],
) -> Option<TexturedModelGeometry<'a>> {
    let part_first = model.part_first as usize;
    let part_count = model.part_count as usize;
    let vertex_first = model.vertex_first as usize;
    let vertex_count = model.vertex_count as usize;
    if part_count == 0 || vertex_count == 0 {
        return None;
    }
    let part_end = part_first.checked_add(part_count)?;
    let vertex_end = vertex_first.checked_add(vertex_count)?;
    let parts = part_pool.get(part_first..part_end)?;
    let vertices = vertex_pool.get(vertex_first..vertex_end)?;
    Some(TexturedModelGeometry::new(parts, vertices))
}

/// The clip's full duration in vblanks for one playthrough of the
/// action's frame range at its authored speed.
pub fn player_clip_duration_vblanks<
    const MAX_RUNTIME_MODELS: usize,
    const MAX_RUNTIME_MODEL_CLIPS: usize,
>(
    models: &[Option<RuntimeModelAsset>; MAX_RUNTIME_MODELS],
    clips: &[Option<Animation<'static>>; MAX_RUNTIME_MODEL_CLIPS],
    character: &RuntimeCharacter,
    clip: ModelClipIndex,
    video_hz: VideoHz,
    speed_q8: u16,
    frame_range: psx_level::CharacterActionFrameRange,
) -> Option<u32> {
    let runtime_model = models.get(character.model.to_usize()).copied().flatten()?;
    let animation = runtime_model.clip(clips, clip)?;
    Some(clip_duration_ticks(
        animation,
        video_hz,
        speed_q8,
        frame_range,
    ))
}

/// How many ticks one play of `animation` over `frame_range` at `speed_q8`
/// lasts: the length of every fighter's action on that clip.
pub fn clip_duration_ticks(
    animation: Animation<'static>,
    video_hz: VideoHz,
    speed_q8: u16,
    frame_range: psx_level::CharacterActionFrameRange,
) -> u32 {
    let sample_rate = animation.sample_rate_hz().max(1) as u32;
    let frames = action_frame_range_frame_count(animation, frame_range);
    let unscaled = frames
        .saturating_mul(video_hz.as_nonzero_u32())
        .div_ceil(sample_rate);
    scale_duration_for_action_speed(unscaled, speed_q8)
}

/// How an attack played on `animation` runs
/// ([`crate::fighter_action::ActionTiming`]): its clip's length, with its
/// authored `contact` frames and its authored `Armored` window frames
/// (`armour`, first excluded; None when it authors none) placed on the
/// clip's own clock.
pub fn action_timing(
    animation: Animation<'static>,
    video_hz: VideoHz,
    speed_q8: u16,
    frame_range: psx_level::CharacterActionFrameRange,
    contact: (u16, u16),
    armour: Option<(u16, u16)>,
    invulnerable: Option<(u16, u16)>,
) -> Option<crate::fighter_action::ActionTiming> {
    let start = animation_phase_at_tick_q12(animation, 0, video_hz, false, speed_q8, frame_range);
    let next = animation_phase_at_tick_q12(animation, 1, video_hz, false, speed_q8, frame_range);
    let rate = next.saturating_sub(start);
    let timing = crate::fighter_action::ActionTiming::from_clip(
        clip_duration_ticks(animation, video_hz, speed_q8, frame_range),
        start,
        rate,
        contact,
    )?;
    Some(timing.with_windows(start, rate, armour, invulnerable))
}

/// The authored window of channel `kind` for `action` among a character's
/// combat windows: its frames, first excluded. None when it authors none.
pub fn authored_window(
    windows: &[psx_level::CharacterCombatWindow],
    action: psx_level::CharacterAnimationAction,
    kind: psx_level::CombatWindowKind,
) -> Option<(u16, u16)> {
    windows
        .iter()
        .find(|w| w.action == action.to_index() as u8 && w.kind == kind)
        .map(|w| (w.start, w.end))
}

/// Forward push speed for the current attack frame, if the action
/// pushes and the animation is inside the push window.
pub fn player_action_push_speed<
    const MAX_RUNTIME_MODELS: usize,
    const MAX_RUNTIME_MODEL_CLIPS: usize,
>(
    models: &[Option<RuntimeModelAsset>; MAX_RUNTIME_MODELS],
    clips: &[Option<Animation<'static>>; MAX_RUNTIME_MODEL_CLIPS],
    character: &RuntimeCharacter,
    anim: PlayerAnim,
    local_tick: u32,
    video_hz: VideoHz,
) -> Option<i32> {
    let action = anim.action();
    let push = character.action_push(action);
    if push.distance <= 0 {
        return None;
    }
    let runtime_model = models.get(character.model.to_usize()).copied().flatten()?;
    let animation = runtime_model.clip(clips, character.clip_for(anim))?;
    let action_range = character.action_frame_range(action);
    let (push_start, push_end) =
        normalized_action_push_frame_range(animation, action_range, push.frame_range);
    let phase = animation_phase_at_tick_q12(
        animation,
        local_tick,
        video_hz,
        character.action_loops(action),
        character.action_speed(action),
        action_range,
    );
    let current_frame = phase >> 12;
    if current_frame < push_start || current_frame > push_end {
        return None;
    }
    let sample_rate = animation.sample_rate_hz().max(1) as u32;
    let push_frames = push_end.saturating_sub(push_start).saturating_add(1);
    let unscaled = push_frames
        .saturating_mul(video_hz.as_nonzero_u32())
        .div_ceil(sample_rate);
    let duration = scale_duration_for_action_speed(unscaled, character.action_speed(action));
    // Q8 units per tick, like every motor speed.
    Some(((push.distance as u32) << 8).div_ceil(duration).max(1) as i32)
}

/// Parse every cooked model + animation into the runtime tables:
/// clears the caches, decodes clips, then decodes each model's faces,
/// parts, and vertices into the shared pools.
#[cfg_attr(target_arch = "mips", optimize(size))]
pub fn load_runtime_models<
    const MAX_RUNTIME_MODELS: usize,
    const MAX_RUNTIME_MODEL_CLIPS: usize,
>(
    model_records: &'static [LevelModelRecord],
    model_clip_records: &'static [LevelModelClipRecord],
    models: &mut [Option<RuntimeModelAsset>; MAX_RUNTIME_MODELS],
    clips: &mut [Option<Animation<'static>>; MAX_RUNTIME_MODEL_CLIPS],
    model_faces: &mut [TexturedModelRenderFace],
    model_face_count: &mut usize,
    model_parts: &mut [ModelPart],
    model_part_count: &mut usize,
    model_vertices: &mut [ModelVertex],
    model_vertex_count: &mut usize,
    mut resolve_asset_bytes: impl FnMut(AssetId, AssetKind) -> Option<&'static [u8]>,
    mut ensure_model_atlas_uploaded: impl FnMut(AssetId, &[u8]) -> Option<VramSlot>,
) {
    reset_runtime_model_tables(
        models,
        clips,
        model_face_count,
        model_part_count,
        model_vertex_count,
    );
    load_runtime_model_clips(model_clip_records, clips, &mut resolve_asset_bytes);

    for (index, record) in model_records.iter().enumerate() {
        if index >= MAX_RUNTIME_MODELS {
            break;
        }
        models[index] = RuntimeModelAsset::from_record(
            ModelIndex(index as u16),
            record,
            model_faces,
            model_face_count,
            model_parts,
            model_part_count,
            model_vertices,
            model_vertex_count,
            &mut resolve_asset_bytes,
            &mut ensure_model_atlas_uploaded,
        );
    }
}

/// Clear model descriptors, parsed clips, and predecoded geometry cursors.
pub fn reset_runtime_model_tables<
    const MAX_RUNTIME_MODELS: usize,
    const MAX_RUNTIME_MODEL_CLIPS: usize,
>(
    models: &mut [Option<RuntimeModelAsset>; MAX_RUNTIME_MODELS],
    clips: &mut [Option<Animation<'static>>; MAX_RUNTIME_MODEL_CLIPS],
    model_face_count: &mut usize,
    model_part_count: &mut usize,
    model_vertex_count: &mut usize,
) {
    let mut i = 0;
    while i < MAX_RUNTIME_MODELS {
        models[i] = None;
        i += 1;
    }

    i = 0;
    while i < MAX_RUNTIME_MODEL_CLIPS {
        clips[i] = None;
        i += 1;
    }
    *model_face_count = 0;
    *model_part_count = 0;
    *model_vertex_count = 0;
}

/// Parse every cooked animation clip into the runtime clip table.
pub fn load_runtime_model_clips<const MAX_RUNTIME_MODEL_CLIPS: usize>(
    model_clip_records: &'static [LevelModelClipRecord],
    clips: &mut [Option<Animation<'static>>; MAX_RUNTIME_MODEL_CLIPS],
    mut resolve_asset_bytes: impl FnMut(AssetId, AssetKind) -> Option<&'static [u8]>,
) {
    for (index, clip) in model_clip_records.iter().enumerate() {
        if index >= MAX_RUNTIME_MODEL_CLIPS {
            break;
        }
        let Some(bytes) = resolve_asset_bytes(clip.animation_asset, AssetKind::ModelAnimation)
        else {
            continue;
        };
        clips[index] = Animation::from_bytes(bytes).ok();
    }
}

fn scale_duration_for_action_speed(duration_vblanks: u32, speed_q8: u16) -> u32 {
    duration_vblanks
        .saturating_mul(psx_level::CHARACTER_ACTION_SPEED_UNSCALED_Q8 as u32)
        .div_ceil(speed_q8.max(1) as u32)
        .max(1)
}

fn normalized_action_frame_range(
    animation: Animation<'static>,
    frame_range: psx_level::CharacterActionFrameRange,
) -> (u32, u32) {
    let final_unique_frame = animation.frame_count().saturating_sub(2) as u32;
    let start = (frame_range.start as u32).min(final_unique_frame);
    let end = if frame_range.end == psx_level::CHARACTER_ACTION_FRAME_END_FULL {
        final_unique_frame
    } else {
        (frame_range.end as u32).min(final_unique_frame)
    };
    (start, end.max(start))
}

fn normalized_action_push_frame_range(
    animation: Animation<'static>,
    action_range: psx_level::CharacterActionFrameRange,
    push_range: psx_level::CharacterActionFrameRange,
) -> (u32, u32) {
    let (action_start, action_end) = normalized_action_frame_range(animation, action_range);
    if push_range == psx_level::CharacterActionFrameRange::FULL {
        return (action_start, action_end);
    }
    let (push_start, push_end) = normalized_action_frame_range(animation, push_range);
    let start = push_start.max(action_start);
    let end = push_end.min(action_end).max(start);
    (start, end)
}

fn action_frame_range_frame_count(
    animation: Animation<'static>,
    frame_range: psx_level::CharacterActionFrameRange,
) -> u32 {
    let (start, end) = normalized_action_frame_range(animation, frame_range);
    end.saturating_sub(start).saturating_add(1)
}

/// Player draw outcome: submit stats plus the bounds-cull verdict.
#[derive(Copy, Clone, Debug, Default)]
pub struct PlayerModelDrawStats {
    /// Model submit stats.
    pub stats: TexturedModelRenderStats,
    /// Bounds tests run (0 or 1).
    pub bounds_tests: u16,
    /// Bounds tests that culled the draw (0 or 1).
    pub bounds_culled: u16,
}

/// Live Q8 playback speeds for the actions one player pose samples.
///
/// The vitality/power-up Attack Speed lane belongs to the caller, and the
/// resolver reads exactly two numbers out of the character because of it.
/// Passing those two numbers is what lets a caller keep borrowing the cooked
/// 672-byte `RuntimeCharacter` instead of retuning a copy of it every
/// simulation tick, on a CPU with no data cache behind that copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlayerActionSpeeds {
    /// Speed for the pose's own action.
    pub action_q8: u16,
    /// Speed for the outgoing crossfade clip's action. Never read when the
    /// caller passes no blend.
    pub blend_q8: u16,
}

impl PlayerActionSpeeds {
    /// The character's own authored speeds, i.e. no live retuning.
    pub fn authored(
        character: &RuntimeCharacter,
        anim_action: CharacterAnimationAction,
        blend: Option<AnimFade<PlayerAnim>>,
    ) -> Self {
        Self {
            action_q8: character.action_speed(anim_action),
            blend_q8: blend.map_or(0, |blend| character.action_speed(blend.from.action())),
        }
    }
}

/// Draw the player's animated model through the compact predecoded
/// model path.
#[inline]
/// Resolve a crossfade spec into a pose-blend source against this
/// model's clip table.
///
/// `None` when there is no blend, the blend has saturated, or the
/// outgoing clip is missing from the loaded set (a missing clip
/// degrades to a hard cut, never a corrupt pose).
pub(crate) fn player_pose_blend<const MAX_RUNTIME_MODEL_CLIPS: usize>(
    character: &RuntimeCharacter,
    runtime_model: RuntimeModelAsset,
    clips: &[Option<Animation<'static>>; MAX_RUNTIME_MODEL_CLIPS],
    blend: Option<AnimFade<PlayerAnim>>,
    blend_speed_q8: u16,
    outgoing_cycle_q12: Option<u16>,
    video_hz: VideoHz,
) -> Option<ModelPoseBlend<'static>> {
    let blend = blend?;
    if blend.alpha_q12 >= 1 << 12 {
        return None;
    }
    let action = blend.from.action();
    let clip_local = character.clip_for(blend.from);
    let anim = runtime_model.clip(clips, clip_local)?;
    let phase = if let Some(cycle) = outgoing_cycle_q12 {
        u32::from(cycle.min(4095)) * u32::from(anim.frame_count().saturating_sub(1))
    } else {
        animation_phase_at_tick_q12(
            anim,
            blend.local_tick,
            video_hz,
            character.action_loops(action),
            blend_speed_q8,
            character.action_frame_range(action),
        )
    };
    anim.looped_pose_sample_q12(phase)
        .map(|sample| ModelPoseBlend {
            joint_mask: u32::MAX,
            sample,
            alpha_q12: blend.alpha_q12,
        })
}

/// Resolve the player's model and freeze its complete presentation pose for
/// one simulation tick.
///
/// Callers that own the gameplay tick should retain this value and feed its
/// [`ActorPoseSnapshot`] to body, equipment, and combat consumers. The legacy
/// draw entry points also use this resolver, so their geometry already shares
/// the same authoritative sampling rules while their caller is migrated.
#[allow(clippy::too_many_arguments)]
pub fn resolve_player_actor_pose<
    const MAX_RUNTIME_MODELS: usize,
    const MAX_RUNTIME_MODEL_CLIPS: usize,
>(
    tables: ModelTables,
    character: &RuntimeCharacter,
    models: &[Option<RuntimeModelAsset>; MAX_RUNTIME_MODELS],
    clips: &[Option<Animation<'static>>; MAX_RUNTIME_MODEL_CLIPS],
    x: i32,
    y: i32,
    z: i32,
    yaw: Angle,
    anim_action: CharacterAnimationAction,
    clip_local: ModelClipIndex,
    anim_start_tick: SimTick,
    blend: Option<AnimFade<PlayerAnim>>,
    speeds: PlayerActionSpeeds,
    cached_clip_first_root_xz: Option<[i32; 2]>,
    elapsed_tick: SimTick,
    video_hz: VideoHz,
) -> Option<PlayerActorPoseSnapshot> {
    resolve_player_actor_pose_with_cycle(
        tables,
        character,
        models,
        clips,
        x,
        y,
        z,
        yaw,
        anim_action,
        clip_local,
        anim_start_tick,
        blend,
        speeds,
        cached_clip_first_root_xz,
        elapsed_tick,
        video_hz,
        None,
    )
}

/// As [`resolve_player_actor_pose`], optionally sampling the outgoing
/// clip from a distance clock. One Q12 unit interval spans the full
/// loop, excluding the duplicate endpoint. Use only for in-place loops.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn resolve_player_actor_pose_with_cycle<
    const MAX_RUNTIME_MODELS: usize,
    const MAX_RUNTIME_MODEL_CLIPS: usize,
>(
    tables: ModelTables,
    character: &RuntimeCharacter,
    models: &[Option<RuntimeModelAsset>; MAX_RUNTIME_MODELS],
    clips: &[Option<Animation<'static>>; MAX_RUNTIME_MODEL_CLIPS],
    x: i32,
    y: i32,
    z: i32,
    yaw: Angle,
    anim_action: CharacterAnimationAction,
    clip_local: ModelClipIndex,
    anim_start_tick: SimTick,
    blend: Option<AnimFade<PlayerAnim>>,
    speeds: PlayerActionSpeeds,
    cached_clip_first_root_xz: Option<[i32; 2]>,
    elapsed_tick: SimTick,
    video_hz: VideoHz,
    outgoing_cycle_q12: Option<u16>,
) -> Option<PlayerActorPoseSnapshot> {
    let model = models.get(character.model.to_usize()).copied().flatten()?;
    let animation = model.clip(clips, clip_local)?;
    let local_tick = elapsed_tick.saturating_sub(anim_start_tick);
    let phase_q12 = animation_phase_at_tick_q12(
        animation,
        local_tick,
        video_hz,
        character.action_loops(anim_action),
        speeds.action_q8,
        character.action_frame_range(anim_action),
    );
    let blend_from = player_pose_blend(
        character,
        model,
        clips,
        blend,
        speeds.blend_q8,
        outgoing_cycle_q12,
        video_hz,
    );
    // Resolved once per clip and then carried on the snapshot: the caller hands
    // last tick's value back whenever the clip has not changed, which removes
    // one full pose decode from every simulation tick.
    let clip_first_root_xz = match cached_clip_first_root_xz {
        Some(cached) => Some(cached),
        None => clip_first_root_xz(animation),
    };
    let rotation = yaw_rotation_matrix(yaw.add_signed_q12(character.visual_yaw));
    let pose = actor_pose(
        tables,
        model,
        ActorPoseSource {
            animation,
            clip_local,
            phase_q12,
            blend_from,
            in_place_override: character.action_in_place_override(anim_action),
            clip_first_root_xz,
            bind_floor: matches!(
                anim_action,
                CharacterAnimationAction::Fall | CharacterAnimationAction::Land
            ),
        },
        ActorPlacement {
            x,
            y,
            z,
            rotation,
            visual_scale_q8: character.visual_scale_q8,
            visual_offset: character.visual_offset,
        },
        elapsed_tick,
    );
    Some(PlayerActorPoseSnapshot {
        model,
        action: anim_action,
        clip_local,
        clip_first_root_xz,
        action_tick: local_tick,
        pose,
    })
}

/// Where one actor's clip is in its playback, for [`actor_pose`].
#[derive(Clone, Copy)]
pub(crate) struct ActorPoseSource {
    pub(crate) animation: Animation<'static>,
    pub(crate) clip_local: ModelClipIndex,
    pub(crate) phase_q12: u32,
    pub(crate) blend_from: Option<ModelPoseBlend<'static>>,
    /// The character's in-place choice for the action, `None` for the clip's
    /// own cooked flag.
    pub(crate) in_place_override: Option<bool>,
    /// The clip's first-frame root XZ when the caller already has it.
    pub(crate) clip_first_root_xz: Option<[i32; 2]>,
    /// Ground on the bind pose rather than the clip's own floor (an airborne
    /// clip, whose cooked floor is not the ground).
    pub(crate) bind_floor: bool,
}

/// Where one actor stands and how its model is presented, for [`actor_pose`].
#[derive(Clone, Copy)]
pub(crate) struct ActorPlacement {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) z: i32,
    pub(crate) rotation: Mat3I16,
    pub(crate) visual_scale_q8: u16,
    pub(crate) visual_offset: [i16; 3],
}

/// One actor's pose, by one rule for the player and every placed instance:
/// the clip grounds on its own cooked floor (so the clip-to-reference
/// reconciliation is the identity and its floor term is zero), its root is
/// held in place as the clip or the character asks, and the model is
/// scaled, offset and turned by its placement.
pub(crate) fn actor_pose(
    tables: ModelTables,
    model: RuntimeModelAsset,
    source: ActorPoseSource,
    placement: ActorPlacement,
    tick: SimTick,
) -> ActorPoseSnapshot {
    let clip_anchor = model_clip_anchor(tables, model, source.clip_local);
    let pose_translation = model_pose_anchor_translation(
        source.animation,
        source.phase_q12,
        clip_anchor,
        clip_anchor,
        source.in_place_override,
        source.clip_first_root_xz,
    );
    let local_to_world = visual_model_local_to_world(model, placement.visual_scale_q8);
    let origin = visual_model_origin(
        placement.x,
        placement.y,
        placement.z,
        if source.bind_floor {
            model.floor_lift
        } else {
            clip_floor_lift(clip_anchor, model)
        },
        local_to_world,
        placement.visual_offset,
        &placement.rotation,
    );
    ActorPoseSnapshot::new(
        tick,
        source.animation,
        source.phase_q12,
        source.blend_from,
        origin,
        placement.rotation,
        local_to_world,
        pose_translation,
    )
}

/// Muted mesh edges remain readable while the textured fragments are absent.
pub const DASH_WIRE_COLOR: (u8, u8, u8) = (100, 148, 156);

/// Body presentation across dash travel and its existing landing recovery.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DashWireVisual {
    /// Ordinary textured body.
    Solid,
    /// Original textured polygons scatter and dissolve.
    Converting {
        /// Progress through breakup, from intact to absent.
        progress_q8: u8,
    },
    /// Animated wireframe during the middle of travel.
    Wire,
    /// Fragments reform during late travel and settle through landing recovery.
    Restoring {
        /// Progress through reconstruction, from absent to intact.
        progress_q8: u8,
    },
}

// Locked backward evades keep the legacy Backstep animation slot even though
// the motor uses the same directional roll action. Both effect paths must
// recognize the same four directions.
fn is_dash_action(action: CharacterAnimationAction) -> bool {
    matches!(
        action,
        CharacterAnimationAction::Roll
            | CharacterAnimationAction::Backstep
            | CharacterAnimationAction::DashLeft
            | CharacterAnimationAction::DashRight
    )
}

fn dash_wire_visual(
    action: CharacterAnimationAction,
    elapsed: u32,
    travel: u8,
    recovery: u8,
) -> DashWireVisual {
    let finish = u32::from(travel) + u32::from(recovery) * 3 / 4;
    if !is_dash_action(action) || travel < 3 || elapsed >= finish {
        return DashWireVisual::Solid;
    }
    // At 22 travel + 13 recovery ticks: 10 breakup, 2 wire, 19 rebuild.
    // Reassembly starts while moving and finishes before recovery unlocks.
    let split = (u32::from(travel) * 5 / 11).max(1);
    let restore = split + (u32::from(travel) / 10).max(1);
    if elapsed < split {
        DashWireVisual::Converting {
            progress_q8: (elapsed * 255 / split) as u8,
        }
    } else if elapsed < restore {
        DashWireVisual::Wire
    } else {
        DashWireVisual::Restoring {
            progress_q8: ((elapsed - restore) * 255 / (finish - restore)) as u8,
        }
    }
}

/// Resolve visual timing from motor travel, independent of animation clip length.
pub fn player_dash_wire_visual(
    character: &RuntimeCharacter,
    pose: &PlayerActorPoseSnapshot,
) -> DashWireVisual {
    dash_wire_visual(
        pose.action(),
        pose.action_tick,
        character.roll_active_frames,
        character.roll_recovery_frames,
    )
}

/// Whether the body is currently entirely wireframe.
pub fn player_pose_draws_wireframe(
    character: &RuntimeCharacter,
    pose: &PlayerActorPoseSnapshot,
) -> bool {
    matches!(
        player_dash_wire_visual(character, pose),
        DashWireVisual::Wire
    )
}

/// One line per face, its longest bind-pose edge, from vertices the model
/// submit has already skinned and projected.
///
/// Longest-edge rather than all three: three lines per face overlap into a
/// solid bar at PS1 resolution and hide the silhouette, and a fixed-length cull
/// thins the cage exactly where the mesh is finest. Same rule as the weapon
/// materialisation cage, so the two effects read as the same material.
///
/// Bind-pose rather than screen-space edge lengths: which edge is longest
/// barely changes under skinning, and choosing in model space means the cage
/// does not flicker between edges as the pose animates.
fn model_wireframe_edge(
    face: TexturedModelRenderFace,
    vertices: &[ModelVertex],
    limit: usize,
) -> Option<[u16; 2]> {
    let indices = face.vertex_indices();
    let mut best = (0i32, [0u16; 2]);
    for corner in 0..3 {
        let a = indices[corner];
        let b = indices[(corner + 1) % 3];
        if usize::from(a) >= limit || usize::from(b) >= limit {
            continue;
        }
        let (pa, pb) = (
            vertices[usize::from(a)].position,
            vertices[usize::from(b)].position,
        );
        let dx = i32::from(pa.x) - i32::from(pb.x);
        let dy = i32::from(pa.y) - i32::from(pb.y);
        let dz = i32::from(pa.z) - i32::from(pb.z);
        let length = dx * dx + dy * dy + dz * dz;
        if length > best.0 {
            best = (length, [a, b]);
        }
    }
    (best.0 != 0).then_some(best.1)
}

fn submit_model_wireframe<const OT_DEPTH: usize>(
    lines: &mut impl PrimitiveSink<LineMono>,
    projected: &[ProjectedVertex],
    faces: &[TexturedModelRenderFace],
    vertices: &[ModelVertex],
    color: (u8, u8, u8),
    options: WorldSurfaceOptions,
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
    cache: Option<&mut PlayerDashAssembly>,
) -> u16 {
    let wire_options = options.with_render_layer(psx_engine::WorldRenderLayer::Opaque);
    if let Some(edges) = cache.and_then(|cache| cache.wire_edges(faces, vertices, projected.len()))
    {
        return world.submit_projected_line_edges(lines, projected, edges, color, wire_options);
    }
    let mut drawn = 0u16;
    for face in faces.iter().step_by(2) {
        let Some([a, b]) =
            model_wireframe_edge(*face, vertices, projected.len().min(vertices.len()))
        else {
            continue;
        };
        let (a, b) = (projected[usize::from(a)], projected[usize::from(b)]);
        if a == ProjectedVertex::INVALID || b == ProjectedVertex::INVALID {
            continue;
        }
        world.submit_projected_line(lines, [a, b], color, wire_options);
        drawn = drawn.saturating_add(1);
    }
    drawn
}

/// Draw the player model: pose the skeleton, skin the mesh, and submit
/// the resulting faces into the ordering table.
pub fn draw_player<
    const MAX_RUNTIME_MODELS: usize,
    const MAX_RUNTIME_MODEL_CLIPS: usize,
    const MODEL_VERTEX_CAP: usize,
    const JOINT_CAP: usize,
    const OT_DEPTH: usize,
    const BOUNDS_CULL: bool,
    const PROFILE: bool,
>(
    tables: ModelTables,
    knobs: ModelDrawKnobs,
    scratch: &mut ModelDrawScratch<MODEL_VERTEX_CAP, JOINT_CAP>,
    character: &RuntimeCharacter,
    models: &[Option<RuntimeModelAsset>; MAX_RUNTIME_MODELS],
    model_faces: &[TexturedModelRenderFace],
    model_parts: &[ModelPart],
    model_vertices: &[ModelVertex],
    clips: &[Option<Animation<'static>>; MAX_RUNTIME_MODEL_CLIPS],
    x: i32,
    y: i32,
    z: i32,
    yaw: Angle,
    anim_action: CharacterAnimationAction,
    clip_local: ModelClipIndex,
    anim_start_tick: SimTick,
    blend: Option<AnimFade<PlayerAnim>>,
    elapsed_tick: SimTick,
    video_hz: VideoHz,
    camera: &WorldCamera,
    options: WorldSurfaceOptions,
    lighting: &RuntimeRoomLighting<'_>,
    room_reflection_probe: Option<VramSlot>,
    resolve_override_texture: &mut impl FnMut(AssetId) -> Option<VramSlot>,
    triangles: &mut PrimitivePacketArena<'_>,
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) -> PlayerModelDrawStats {
    let Some(player_pose) = resolve_player_actor_pose(
        tables,
        character,
        models,
        clips,
        x,
        y,
        z,
        yaw,
        anim_action,
        clip_local,
        anim_start_tick,
        blend,
        PlayerActionSpeeds::authored(character, anim_action, blend),
        None,
        elapsed_tick,
        video_hz,
    ) else {
        return PlayerModelDrawStats::default();
    };
    draw_player_from_pose::<MODEL_VERTEX_CAP, JOINT_CAP, OT_DEPTH, BOUNDS_CULL, PROFILE>(
        tables,
        knobs,
        scratch,
        character,
        &player_pose,
        model_faces,
        model_parts,
        model_vertices,
        elapsed_tick,
        video_hz,
        camera,
        options,
        lighting,
        room_reflection_probe,
        resolve_override_texture,
        None,
        None,
        None,
        triangles,
        world,
    )
}

/// Draw the player body from a pose already resolved by the gameplay tick.
///
/// Pair this with [`draw_player_equipment_from_pose`] so body, weapon sockets,
/// and combat all consume one [`PlayerActorPoseSnapshot`].
#[allow(clippy::too_many_arguments)]
pub fn draw_player_from_pose<
    const MODEL_VERTEX_CAP: usize,
    const JOINT_CAP: usize,
    const OT_DEPTH: usize,
    const BOUNDS_CULL: bool,
    const PROFILE: bool,
>(
    tables: ModelTables,
    knobs: ModelDrawKnobs,
    scratch: &mut ModelDrawScratch<MODEL_VERTEX_CAP, JOINT_CAP>,
    character: &RuntimeCharacter,
    player_pose: &PlayerActorPoseSnapshot,
    model_faces: &[TexturedModelRenderFace],
    model_parts: &[ModelPart],
    model_vertices: &[ModelVertex],
    elapsed_tick: SimTick,
    video_hz: VideoHz,
    camera: &WorldCamera,
    options: WorldSurfaceOptions,
    lighting: &RuntimeRoomLighting<'_>,
    room_reflection_probe: Option<VramSlot>,
    resolve_override_texture: &mut impl FnMut(AssetId) -> Option<VramSlot>,
    phase_assembly: Option<ModelPhaseAssembly>,
    mut dash_assembly: Option<&mut PlayerDashAssembly>,
    lit_tint: Option<LitTintBias>,
    triangles: &mut PrimitivePacketArena<'_>,
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) -> PlayerModelDrawStats {
    let runtime_model = player_pose.model();
    let actor_pose = player_pose.pose();
    let anim = actor_pose.animation();
    let phase = actor_pose.phase_q12();
    let blend_from = actor_pose.blends();
    let bounds = model_frame_bounds(tables, runtime_model, player_pose.clip_local(), phase);
    let pose_translation = actor_pose.pose_translation();
    let model_rotation = actor_pose.rotation();
    let origin = actor_pose.origin();
    let local_to_world = actor_pose.local_to_world();
    let bounds_origin =
        model_pose_translated_origin(origin, model_rotation, local_to_world, pose_translation);
    telemetry::stage_begin(telemetry::stage::PLAYER_BOUNDS);
    let visible = match bounds {
        Some(bounds) if BOUNDS_CULL => model_bounds_visible(
            camera,
            options,
            bounds_origin,
            model_rotation,
            bounds,
            character.visual_scale_q8,
        ),
        _ => true,
    };
    telemetry::stage_end(telemetry::stage::PLAYER_BOUNDS);
    if !visible {
        return PlayerModelDrawStats {
            stats: TexturedModelRenderStats::default(),
            bounds_tests: 1,
            bounds_culled: 1,
        };
    }

    // Departure fragments retain their world positions while the live pose
    // travels as wireframe. Reconstruction can outlast the motor's recovery.
    //
    // The cage rides the ORDINARY model submit with an empty face list: that
    // poses the skeleton and projects the vertices through exactly the shipping
    // GTE path, emits no triangles, and leaves the projected vertices in the
    // caller's scratch for the line pass below. Teaching the model submit
    // itself to draw edges was measured at -2.0% frame rate across every model
    // in the scene (`textured_model_joints` +26%) purely from instantiating
    // that function a second time, so it stays untouched.
    let dash_visual = dash_assembly.as_ref().map_or_else(
        || player_dash_wire_visual(character, player_pose),
        |effect| effect.visual(elapsed_tick),
    );
    let capture_departure = dash_assembly
        .as_ref()
        .is_some_and(|effect| effect.needs_capture());
    let phase_assembly = phase_assembly.filter(|_| matches!(dash_visual, DashWireVisual::Solid));
    if matches!(dash_visual, DashWireVisual::Wire) && !capture_departure {
        telemetry::stage_begin(telemetry::stage::PLAYER_DRAW);
        let faces = runtime_model_faces(runtime_model, model_faces);
        let mut stats = match runtime_model_geometry(runtime_model, model_parts, model_vertices) {
            Some(geometry) => {
                let mut stats = world.submit_textured_model_predecoded_geometry_faces_layered(
                    triangles,
                    runtime_model.model_info,
                    anim,
                    phase,
                    *camera,
                    origin,
                    model_rotation,
                    local_to_world,
                    pose_translation,
                    &mut scratch.vertices,
                    &mut scratch.joints,
                    // Inert: an empty face list reads no material word, and a
                    // line packet carries its own colour.
                    psx_gpu::material::TextureMaterial::new(0, 0),
                    None,
                    options,
                    &[],
                    geometry,
                    blend_from,
                );
                let projected = &scratch.vertices[..usize::from(stats.projected_vertices)];
                stats.submitted_triangles = submit_model_wireframe(
                    triangles,
                    projected,
                    faces,
                    geometry.vertices,
                    DASH_WIRE_COLOR,
                    options,
                    world,
                    dash_assembly.as_deref_mut(),
                );
                stats
            }
            None => TexturedModelRenderStats {
                vertex_overflow: true,
                ..Default::default()
            },
        };
        stats.culled_triangles = 0;
        telemetry::stage_end(telemetry::stage::PLAYER_DRAW);
        return PlayerModelDrawStats {
            stats,
            bounds_tests: 1,
            bounds_culled: 0,
        };
    }

    let Some((base_material, cull_mode, uv_mapping)) = model_material_and_cull(
        runtime_model,
        character.material_override,
        room_reflection_probe,
        elapsed_tick,
        video_hz,
        resolve_override_texture,
    ) else {
        return PlayerModelDrawStats {
            stats: TexturedModelRenderStats::default(),
            bounds_tests: 1,
            bounds_culled: 0,
        };
    };
    let material = shade_model_material_at_bounds(
        lighting,
        origin,
        bounds_origin,
        model_rotation,
        bounds,
        character.visual_scale_q8,
        base_material,
    );
    // The reflection map contains its lighting. Keep its authored neutral
    // palette intact while reviewing the crystal material.
    // A full-strength bias is a combat flash's silhouette, and replaces the
    // tint even over a reflection palette.
    let flash = lit_tint.filter(|bias| bias.strength_q8 >= 256);
    let material = if let Some(bias) = flash {
        bias.apply(base_material)
    } else if matches!(uv_mapping, ModelUvMapping::FacetReflection { .. }) {
        base_material
    } else {
        lit_tint.map_or(material, |bias| bias.apply(material))
    };
    let model_options = options
        .with_depth_policy(DepthPolicy::Average)
        .with_cull_mode(cull_mode)
        .with_model_uv_mapping(uv_mapping)
        .with_material_layer(material)
        .with_textured_triangle_splitting(matches!(dash_visual, DashWireVisual::Solid))
        .with_textured_triangle_max_edge(knobs.texture_split_max_edge);

    telemetry::stage_begin(telemetry::stage::PLAYER_DRAW);
    let faces = runtime_model_faces(runtime_model, model_faces);
    let secondary_material = character
        .material_override
        .and_then(|material| material.secondary_layer)
        .and_then(|layer| {
            model_secondary_layer(
                layer,
                elapsed_tick,
                video_hz,
                room_reflection_probe,
                resolve_override_texture,
            )
        })
        .map(|mut layer| {
            layer.material = shade_model_material_at_bounds(
                lighting,
                origin,
                bounds_origin,
                model_rotation,
                bounds,
                character.visual_scale_q8,
                layer.material,
            );
            layer
        });
    let first_body_slot = triangles.used_slots();
    let mut stats = submit_runtime_model_predecoded(
        world,
        triangles,
        runtime_model,
        anim,
        phase,
        blend_from,
        *camera,
        origin,
        model_rotation,
        local_to_world,
        pose_translation,
        material,
        secondary_material,
        model_options,
        // Capture only needs the posed vertices. Emitting the invisible body
        // and then degenerating all of its packets wastes the first dash frame.
        if phase_assembly.is_some() || capture_departure {
            &[]
        } else {
            faces
        },
        model_parts,
        model_vertices,
        PROFILE,
        scratch,
    );
    if capture_departure {
        if let Some(effect) = dash_assembly.as_mut() {
            effect.capture(
                &scratch.vertices[..usize::from(stats.projected_vertices)],
                faces,
                *camera,
                material,
            );
        }
    }
    if let Some(assembly) = phase_assembly {
        let projected = &scratch.vertices[..usize::from(stats.projected_vertices)];
        let assembly_stats = phase_assembly::draw(
            assembly,
            projected,
            faces,
            *camera,
            material,
            model_options,
            triangles,
            world,
        );
        stats.submitted_triangles = assembly_stats.submitted_triangles;
        stats.culled_triangles = assembly_stats.culled_triangles;
        stats.dropped_triangles = assembly_stats.dropped_triangles;
    }
    if matches!(
        dash_visual,
        DashWireVisual::Converting { .. } | DashWireVisual::Restoring { .. }
    ) || capture_departure
    {
        let projected = &scratch.vertices[..usize::from(stats.projected_vertices)];
        // SAFETY: only the ordinary body's textured triangles occupy this range.
        // Preserve their palette, UVs, crystal lighting and ordering-table tags.
        unsafe {
            dash_assembly::scatter_body_packets(triangles, first_body_slot, projected, dash_visual)
        };
        if let Some(geometry) = runtime_model_geometry(runtime_model, model_parts, model_vertices) {
            let strength = match dash_visual {
                DashWireVisual::Restoring { progress_q8 } => 255 - u32::from(progress_q8),
                _ => 255,
            };
            let wire_color = (
                DASH_WIRE_COLOR.0 as u32 * strength / 255,
                DASH_WIRE_COLOR.1 as u32 * strength / 255,
                DASH_WIRE_COLOR.2 as u32 * strength / 255,
            );
            stats.submitted_triangles =
                stats
                    .submitted_triangles
                    .saturating_add(submit_model_wireframe(
                        triangles,
                        projected,
                        faces,
                        geometry.vertices,
                        (wire_color.0 as u8, wire_color.1 as u8, wire_color.2 as u8),
                        options,
                        world,
                        dash_assembly,
                    ));
        }
    }
    telemetry::stage_end(telemetry::stage::PLAYER_DRAW);
    PlayerModelDrawStats {
        stats,
        bounds_tests: 1,
        bounds_culled: 0,
    }
}

#[inline(always)]
fn submit_runtime_model_predecoded<
    const MODEL_VERTEX_CAP: usize,
    const JOINT_CAP: usize,
    const OT_DEPTH: usize,
>(
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
    triangles: &mut impl PrimitiveSink<TriTextured>,
    runtime_model: RuntimeModelAsset,
    anim: Animation<'static>,
    phase: u32,
    blend_from: psx_engine::PoseBlends<'static>,
    camera: WorldCamera,
    origin: WorldVertex,
    rotation: Mat3I16,
    local_to_world: LocalToWorldScale,
    pose_translation: ModelPoseTranslation,
    material: TextureMaterial,
    secondary_material: Option<TexturedModelLayer>,
    options: WorldSurfaceOptions,
    faces: &[TexturedModelRenderFace],
    model_parts: &[ModelPart],
    model_vertices: &[ModelVertex],
    profile_enabled: bool,
    scratch: &mut ModelDrawScratch<MODEL_VERTEX_CAP, JOINT_CAP>,
) -> TexturedModelRenderStats {
    let start_cycles = if profile_enabled {
        telemetry::cycle_counter()
    } else {
        0
    };
    let Some(geometry) = runtime_model_geometry(runtime_model, model_parts, model_vertices) else {
        return TexturedModelRenderStats {
            vertex_overflow: true,
            ..Default::default()
        };
    };
    let stats = if runtime_model.requires_cpu_blend {
        world.submit_textured_model_predecoded_geometry_faces_layered(
            triangles,
            runtime_model.model_info,
            anim,
            phase,
            camera,
            origin,
            rotation,
            local_to_world,
            pose_translation,
            &mut scratch.vertices,
            &mut scratch.joints,
            material,
            secondary_material,
            options,
            faces,
            geometry,
            blend_from,
        )
    } else {
        world.submit_textured_model_primary_joints_predecoded_geometry_faces_layered(
            triangles,
            runtime_model.model_info,
            anim,
            phase,
            camera,
            origin,
            rotation,
            local_to_world,
            pose_translation,
            &mut scratch.vertices,
            &mut scratch.joints,
            material,
            secondary_material,
            options,
            faces,
            geometry,
            blend_from,
        )
    };
    if profile_enabled {
        emit_runtime_model_profile(runtime_model.index, start_cycles);
    }
    stats
}

fn emit_runtime_model_profile(index: ModelIndex, start_cycles: u32) {
    let Some(cycle_counter) = runtime_model_profile_cycle_counter(index) else {
        return;
    };
    let draw_counter = telemetry::counter::MODEL_PROFILE_DRAWS_0.saturating_add(index.raw().min(7));
    telemetry::counter(draw_counter, 1);
    telemetry::counter(
        cycle_counter,
        telemetry::cycle_counter().wrapping_sub(start_cycles),
    );
}

fn runtime_model_profile_cycle_counter(index: ModelIndex) -> Option<u16> {
    match index.raw() {
        0 => Some(telemetry::counter::MODEL_PROFILE_CYCLES_0),
        1 => Some(telemetry::counter::MODEL_PROFILE_CYCLES_1),
        2 => Some(telemetry::counter::MODEL_PROFILE_CYCLES_2),
        3 => Some(telemetry::counter::MODEL_PROFILE_CYCLES_3),
        4 => Some(telemetry::counter::MODEL_PROFILE_CYCLES_4),
        5 => Some(telemetry::counter::MODEL_PROFILE_CYCLES_5),
        6 => Some(telemetry::counter::MODEL_PROFILE_CYCLES_6),
        7 => Some(telemetry::counter::MODEL_PROFILE_CYCLES_7),
        _ => None,
    }
}

/// Equipment draw outcome: draw count and submit stats.
#[derive(Copy, Clone, Debug, Default)]
pub struct EquipmentDrawStats {
    /// Weapon models drawn.
    pub draws: u16,
    /// Model submit stats.
    pub stats: TexturedModelRenderStats,
}

/// Sum equipment draw stats across retained actor snapshots and room passes.
pub fn accumulate_equipment_draw_stats(total: &mut EquipmentDrawStats, next: EquipmentDrawStats) {
    total.draws = total.draws.saturating_add(next.draws);
    accumulate_model_stats(&mut total.stats, next.stats);
}

/// Draw weapons riding non-player equipment records on their bound
/// model instances' live poses. Room-gated; call inside the per-room
/// instance draw. See `equipment::draw_instance_equipment`.
#[inline]
#[allow(clippy::too_many_arguments)]
pub fn draw_instance_equipment<
    const MAX_RUNTIME_MODELS: usize,
    const MAX_RUNTIME_MODEL_CLIPS: usize,
    const MODEL_VERTEX_CAP: usize,
    const JOINT_CAP: usize,
    const OT_DEPTH: usize,
    const PROFILE: bool,
>(
    tables: ModelTables,
    knobs: ModelDrawKnobs,
    scratch: &mut ModelDrawScratch<MODEL_VERTEX_CAP, JOINT_CAP>,
    current_room: RoomIndex,
    elapsed_tick: SimTick,
    video_hz: VideoHz,
    camera: &WorldCamera,
    options: WorldSurfaceOptions,
    lighting: &RuntimeRoomLighting<'_>,
    models: &[Option<RuntimeModelAsset>; MAX_RUNTIME_MODELS],
    model_faces: &[TexturedModelRenderFace],
    model_parts: &[ModelPart],
    model_vertices: &[ModelVertex],
    clips: &[Option<Animation<'static>>; MAX_RUNTIME_MODEL_CLIPS],
    pose_overrides: &[ModelInstancePoseOverride],
    triangles: &mut (impl PrimitiveSink<TriTextured> + PrimitiveSink<LineMono>),
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) -> EquipmentDrawStats {
    equipment::draw_instance_equipment::<
        MAX_RUNTIME_MODELS,
        MAX_RUNTIME_MODEL_CLIPS,
        MODEL_VERTEX_CAP,
        JOINT_CAP,
        OT_DEPTH,
        PROFILE,
    >(
        tables,
        knobs,
        scratch,
        current_room,
        elapsed_tick,
        video_hz,
        camera,
        options,
        lighting,
        models,
        model_faces,
        model_parts,
        model_vertices,
        clips,
        pose_overrides,
        triangles,
        world,
    )
}

/// Draw non-player equipment from one instance pose already resolved by the
/// gameplay tick.
///
/// This snapshot-driven counterpart to [`draw_instance_equipment`] performs no
/// instance animation or override lookup. Feed it the same
/// [`InstanceActorPoseSnapshot`] used by [`draw_model_instance_from_pose`] and
/// pass `instance_pose.pose()` to
/// [`crate::combat::transform_actor_combat_capsule`] for one body/socket/combat
/// authority.
#[inline]
#[allow(clippy::too_many_arguments)]
pub fn draw_instance_equipment_from_pose<
    const MAX_RUNTIME_MODELS: usize,
    const MAX_RUNTIME_MODEL_CLIPS: usize,
    const MODEL_VERTEX_CAP: usize,
    const JOINT_CAP: usize,
    const OT_DEPTH: usize,
    const PROFILE: bool,
>(
    tables: ModelTables,
    knobs: ModelDrawKnobs,
    scratch: &mut ModelDrawScratch<MODEL_VERTEX_CAP, JOINT_CAP>,
    current_room: RoomIndex,
    instance_pose: &InstanceActorPoseSnapshot,
    elapsed_tick: SimTick,
    video_hz: VideoHz,
    camera: &WorldCamera,
    options: WorldSurfaceOptions,
    lighting: &RuntimeRoomLighting<'_>,
    models: &[Option<RuntimeModelAsset>; MAX_RUNTIME_MODELS],
    model_faces: &[TexturedModelRenderFace],
    model_parts: &[ModelPart],
    model_vertices: &[ModelVertex],
    clips: &[Option<Animation<'static>>; MAX_RUNTIME_MODEL_CLIPS],
    triangles: &mut (impl PrimitiveSink<TriTextured> + PrimitiveSink<LineMono>),
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) -> EquipmentDrawStats {
    equipment::draw_instance_equipment_from_pose::<
        MAX_RUNTIME_MODELS,
        MAX_RUNTIME_MODEL_CLIPS,
        MODEL_VERTEX_CAP,
        JOINT_CAP,
        OT_DEPTH,
        PROFILE,
    >(
        tables,
        knobs,
        scratch,
        current_room,
        instance_pose,
        elapsed_tick,
        video_hz,
        camera,
        options,
        lighting,
        models,
        model_faces,
        model_parts,
        model_vertices,
        clips,
        triangles,
        world,
    )
}

/// Draw the player's attached equipment (weapon models). Gameplay hit
/// resolution lives in the sim, not here: the melee arc and rig
/// combat capsules (see `crate::combat`).
#[inline]
pub fn draw_player_equipment<
    const MAX_RUNTIME_MODELS: usize,
    const MAX_RUNTIME_MODEL_CLIPS: usize,
    const MODEL_VERTEX_CAP: usize,
    const JOINT_CAP: usize,
    const OT_DEPTH: usize,
    const PROFILE: bool,
>(
    tables: ModelTables,
    knobs: ModelDrawKnobs,
    scratch: &mut ModelDrawScratch<MODEL_VERTEX_CAP, JOINT_CAP>,
    character: &RuntimeCharacter,
    models: &[Option<RuntimeModelAsset>; MAX_RUNTIME_MODELS],
    model_faces: &[TexturedModelRenderFace],
    model_parts: &[ModelPart],
    model_vertices: &[ModelVertex],
    clips: &[Option<Animation<'static>>; MAX_RUNTIME_MODEL_CLIPS],
    x: i32,
    y: i32,
    z: i32,
    yaw: Angle,
    anim_action: CharacterAnimationAction,
    clip_local: ModelClipIndex,
    anim_start_tick: SimTick,
    blend: Option<AnimFade<PlayerAnim>>,
    elapsed_tick: SimTick,
    video_hz: VideoHz,
    camera: &WorldCamera,
    options: WorldSurfaceOptions,
    lighting: &RuntimeRoomLighting<'_>,
    triangles: &mut (impl PrimitiveSink<TriTextured> + PrimitiveSink<LineMono>),
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) -> EquipmentDrawStats {
    equipment::draw_player_equipment::<
        MAX_RUNTIME_MODELS,
        MAX_RUNTIME_MODEL_CLIPS,
        MODEL_VERTEX_CAP,
        JOINT_CAP,
        OT_DEPTH,
        PROFILE,
    >(
        tables,
        knobs,
        scratch,
        character,
        models,
        model_faces,
        model_parts,
        model_vertices,
        clips,
        x,
        y,
        z,
        yaw,
        anim_action,
        clip_local,
        anim_start_tick,
        blend,
        elapsed_tick,
        video_hz,
        camera,
        options,
        lighting,
        triangles,
        world,
    )
}

/// Draw player equipment from a pose already resolved by the gameplay tick.
///
/// This is the snapshot-driven counterpart to [`draw_player_equipment`]. Use
/// the same [`PlayerActorPoseSnapshot`] with [`draw_player_from_pose`] and
/// [`crate::combat::transform_actor_combat_capsule`] to keep every consumer on
/// one animation sample and presentation transform.
#[inline]
#[allow(clippy::too_many_arguments)]
pub fn draw_player_equipment_from_pose<
    const MAX_RUNTIME_MODELS: usize,
    const MAX_RUNTIME_MODEL_CLIPS: usize,
    const MODEL_VERTEX_CAP: usize,
    const JOINT_CAP: usize,
    const OT_DEPTH: usize,
    const PROFILE: bool,
>(
    tables: ModelTables,
    knobs: ModelDrawKnobs,
    scratch: &mut ModelDrawScratch<MODEL_VERTEX_CAP, JOINT_CAP>,
    player_pose: &PlayerActorPoseSnapshot,
    models: &[Option<RuntimeModelAsset>; MAX_RUNTIME_MODELS],
    model_faces: &[TexturedModelRenderFace],
    model_parts: &[ModelPart],
    model_vertices: &[ModelVertex],
    clips: &[Option<Animation<'static>>; MAX_RUNTIME_MODEL_CLIPS],
    elapsed_tick: SimTick,
    video_hz: VideoHz,
    camera: &WorldCamera,
    options: WorldSurfaceOptions,
    lighting: &RuntimeRoomLighting<'_>,
    triangles: &mut (impl PrimitiveSink<TriTextured> + PrimitiveSink<LineMono>),
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) -> EquipmentDrawStats {
    equipment::draw_player_equipment_from_pose::<
        MAX_RUNTIME_MODELS,
        MAX_RUNTIME_MODEL_CLIPS,
        MODEL_VERTEX_CAP,
        JOINT_CAP,
        OT_DEPTH,
        PROFILE,
    >(
        tables,
        knobs,
        scratch,
        player_pose,
        models,
        model_faces,
        model_parts,
        model_vertices,
        clips,
        elapsed_tick,
        video_hz,
        camera,
        options,
        lighting,
        triangles,
        world,
    )
}

/// Draw action-authored PS1 Gouraud weapon ribbons from a retained player
/// pose. Trail timing belongs to the character Animation Set, so the cooked
/// appearance table is supplied separately from the model tables.
#[inline]
#[allow(clippy::too_many_arguments)]
pub fn draw_player_weapon_trails_from_pose<
    const MAX_RUNTIME_MODELS: usize,
    const OT_DEPTH: usize,
>(
    tables: ModelTables,
    appearances: &'static [WeaponAppearanceRecord],
    character: psx_level::CharacterIndex,
    action: CharacterAnimationAction,
    wire_q12: [u16; MAX_PLAYER_EQUIPMENT],
    player_pose: &PlayerActorPoseSnapshot,
    models: &[Option<RuntimeModelAsset>; MAX_RUNTIME_MODELS],
    model_parts: &[ModelPart],
    model_vertices: &[ModelVertex],
    camera: &WorldCamera,
    options: WorldSurfaceOptions,
    quads: &mut impl PrimitiveSink<QuadGouraudBlended>,
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) -> psx_engine::WorldRenderStats {
    equipment::draw_player_weapon_trails_from_pose(
        tables,
        appearances,
        character,
        action,
        wire_q12,
        player_pose,
        models,
        model_parts,
        model_vertices,
        camera,
        options,
        quads,
        world,
    )
}

fn rotate_offset_q12(rotation: &Mat3I16, offset: [i32; 3]) -> [i32; 3] {
    let row = |r: [i16; 3]| -> i32 {
        let x = (r[0] as i32).saturating_mul(offset[0]);
        let y = (r[1] as i32).saturating_mul(offset[1]);
        let z = (r[2] as i32).saturating_mul(offset[2]);
        x.saturating_add(y).saturating_add(z) >> 12
    };
    [row(rotation.m[0]), row(rotation.m[1]), row(rotation.m[2])]
}

/// Emit one model family's submit stats onto the given counters.
pub fn emit_model_counters(
    stats: TexturedModelRenderStats,
    projected_counter: u16,
    submitted_counter: u16,
    culled_counter: u16,
    dropped_counter: u16,
) {
    telemetry::counter(projected_counter, stats.projected_vertices as u32);
    telemetry::counter(submitted_counter, stats.submitted_triangles as u32);
    telemetry::counter(culled_counter, stats.culled_triangles as u32);
    telemetry::counter(dropped_counter, stats.dropped_triangles as u32);

    let mut overflow = 0u32;
    if stats.vertex_overflow {
        overflow |= 1;
    }
    if stats.primitive_overflow {
        overflow |= 1 << 1;
    }
    if stats.command_overflow {
        overflow |= 1 << 2;
    }
    if overflow != 0 {
        telemetry::counter(telemetry::counter::MODEL_OVERFLOW_FLAGS, overflow);
    }
}

fn accumulate_model_stats(total: &mut TexturedModelRenderStats, next: TexturedModelRenderStats) {
    total.projected_vertices = total
        .projected_vertices
        .saturating_add(next.projected_vertices);
    total.submitted_triangles = total
        .submitted_triangles
        .saturating_add(next.submitted_triangles);
    total.culled_triangles = total.culled_triangles.saturating_add(next.culled_triangles);
    total.split_triangles = total.split_triangles.saturating_add(next.split_triangles);
    total.skipped_triangles = total
        .skipped_triangles
        .saturating_add(next.skipped_triangles);
    total.dropped_triangles = total
        .dropped_triangles
        .saturating_add(next.dropped_triangles);
    total.cpu_blended_vertices = total
        .cpu_blended_vertices
        .saturating_add(next.cpu_blended_vertices);
    total.packed_face_calls = total
        .packed_face_calls
        .saturating_add(next.packed_face_calls);
    total.packed_unclamped_face_calls = total
        .packed_unclamped_face_calls
        .saturating_add(next.packed_unclamped_face_calls);
    total.packed_clamped_face_calls = total
        .packed_clamped_face_calls
        .saturating_add(next.packed_clamped_face_calls);
    total.packed_general_face_calls = total
        .packed_general_face_calls
        .saturating_add(next.packed_general_face_calls);
    total.fallback_face_calls = total
        .fallback_face_calls
        .saturating_add(next.fallback_face_calls);
    total.hw_extent_fallbacks = total
        .hw_extent_fallbacks
        .saturating_add(next.hw_extent_fallbacks);
    total.near_plane_dropped_faces = total
        .near_plane_dropped_faces
        .saturating_add(next.near_plane_dropped_faces);
    total.hw_unsafe_dropped_faces = total
        .hw_unsafe_dropped_faces
        .saturating_add(next.hw_unsafe_dropped_faces);
    total.fast_submitted_triangles = total
        .fast_submitted_triangles
        .saturating_add(next.fast_submitted_triangles);
    total.vertex_overflow |= next.vertex_overflow;
    total.primitive_overflow |= next.primitive_overflow;
    total.command_overflow |= next.command_overflow;
}

/// Rotation matrix around the world Y axis.
fn yaw_rotation_matrix(yaw: Angle) -> Mat3I16 {
    let s = clamp_i16(yaw.sin().raw());
    let c = clamp_i16(yaw.cos().raw());
    Mat3I16 {
        m: [[c, 0, s], [0, 0x1000, 0], [-s, 0, c]],
    }
}

/// Euler rotation matrix in Q12 turns, composed as `Rz * Ry * Rx`.
/// Shared by attachment sockets and full-rotation model instances.
fn euler_q12_rotation(rotation_q12: [i16; 3]) -> Mat3I16 {
    let rx = Mat3I16::rotate_x(Angle::from_q12(rotation_q12[0] as u16).rotate_y_arg());
    let ry = Mat3I16::rotate_y(Angle::from_q12(rotation_q12[1] as u16).rotate_y_arg());
    let rz = Mat3I16::rotate_z(Angle::from_q12(rotation_q12[2] as u16).rotate_y_arg());
    rz.mul(&ry).mul(&rx)
}

fn visual_model_local_to_world(
    runtime_model: RuntimeModelAsset,
    visual_scale_q8: u16,
) -> LocalToWorldScale {
    let scale_q8 = visual_scale_q8.max(1) as u32;
    let q12 = ((runtime_model.local_to_world.q12() as u32)
        .saturating_mul(scale_q8)
        .saturating_add((MODEL_VISUAL_SCALE_ONE_Q8 / 2) as u32))
        / MODEL_VISUAL_SCALE_ONE_Q8 as u32;
    LocalToWorldScale::from_q12(q12.clamp(1, u16::MAX as u32) as u16)
}

/// Origin-to-feet distance in model units for the clip being played: the
/// clip's own cooked floor (the lowest posed vertex of its first frame,
/// measured by the cook with the runtime's skinning, so pose and
/// quantization are already in it). Falls back to the bind pose when a clip
/// has no cooked bounds.
fn clip_floor_lift(anchor: Option<ModelClipAnchor>, model: RuntimeModelAsset) -> i32 {
    match anchor {
        Some(anchor) if anchor.floor_y < 0 => -anchor.floor_y,
        _ => model.floor_lift,
    }
}

fn visual_model_origin(
    x: i32,
    y: i32,
    z: i32,
    floor_lift: i32,
    local_to_world: LocalToWorldScale,
    visual_offset: [i16; 3],
    rotation: &Mat3I16,
) -> WorldVertex {
    // The lift must use the SAME scale the mesh is drawn with, or the feet
    // miss the floor by the difference between the two roundings.
    let origin = WorldVertex::new(
        x,
        y.saturating_add(local_to_world.apply(floor_lift.max(0))),
        z,
    );
    let offset = rotate_offset_q12(
        rotation,
        [
            visual_offset[0] as i32,
            visual_offset[1] as i32,
            visual_offset[2] as i32,
        ],
    );
    WorldVertex::new(
        origin.x.saturating_add(offset[0]),
        origin.y.saturating_add(offset[1]),
        origin.z.saturating_add(offset[2]),
    )
}

/// Animation phase (frame << 12 | fraction) at `local_tick` for the
/// action's authored frame range, speed, and looping mode.
pub fn animation_phase_at_tick_q12(
    animation: Animation<'static>,
    local_tick: u32,
    video_hz: VideoHz,
    looping: bool,
    speed_q8: u16,
    frame_range: psx_level::CharacterActionFrameRange,
) -> u32 {
    let (start_frame, end_frame) = normalized_action_frame_range(animation, frame_range);
    let range_phase = animation.phase_at_tick_scaled_q12(local_tick, video_hz.as_u16(), speed_q8);
    let start_phase = start_frame << 12;
    let end_phase = end_frame << 12;
    if looping {
        let frame_count = end_frame.saturating_sub(start_frame).saturating_add(1);
        let cycle_phase = frame_count << 12;
        return start_phase + range_phase % cycle_phase.max(1);
    }
    start_phase + range_phase.min(end_phase.saturating_sub(start_phase))
}

/// Sample one player joint through the exact presentation transform used by
/// [`draw_player`]. Gameplay hit volumes therefore follow the visible pose,
/// including authored visual yaw/scale/offset and in-place root correction.
pub fn player_joint_world_transform(
    tables: ModelTables,
    runtime_model: RuntimeModelAsset,
    character: &RuntimeCharacter,
    animation: Animation<'static>,
    phase_q12: u32,
    x: i32,
    y: i32,
    z: i32,
    yaw: Angle,
    action: CharacterAnimationAction,
    clip_local: ModelClipIndex,
    joint: u8,
) -> Option<JointWorldTransform> {
    actor_pose(
        tables,
        runtime_model,
        ActorPoseSource {
            animation,
            clip_local,
            phase_q12,
            blend_from: None,
            in_place_override: character.action_in_place_override(action),
            clip_first_root_xz: None,
            bind_floor: false,
        },
        ActorPlacement {
            x,
            y,
            z,
            rotation: yaw_rotation_matrix(yaw.add_signed_q12(character.visual_yaw)),
            visual_scale_q8: character.visual_scale_q8,
            visual_offset: character.visual_offset,
        },
        SimTick::ZERO,
    )
    .joint_world_transform(u16::from(joint))
}

/// Sample one live model-instance joint through the same transform used by
/// [`draw_model_instances`]. The caller supplies the entity's live transform,
/// clip, and phase so authored hurtboxes stay attached to the rendered rig.
///
/// This compatibility facade delegates to the instance snapshot's shared
/// presentation-transform constructor. Tick-owned gameplay should instead
/// call [`resolve_instance_actor_pose`] once and sample
/// `instance_pose.pose()` for every authored hurtbox.
pub fn model_instance_joint_world_transform(
    tables: ModelTables,
    runtime_model: RuntimeModelAsset,
    instance: &LevelModelInstanceRecord,
    animation: Animation<'static>,
    phase_q12: u32,
    clip_local: ModelClipIndex,
    x: i32,
    y: i32,
    z: i32,
    yaw: i16,
    joint: u8,
) -> Option<JointWorldTransform> {
    instances::instance_actor_pose_from_components(
        tables,
        SimTick::ZERO,
        runtime_model,
        instance,
        animation,
        phase_q12,
        clip_local,
        None,
        None,
        x,
        y,
        z,
        yaw,
    )
    .joint_world_transform(u16::from(joint))
}

/// This clip's first-frame root translation on the XZ plane.
///
/// Constant for a clip: it is frame zero of joint zero, independent of playback
/// phase. Callers that resolve the same clip every simulation tick should keep
/// the answer (see [`PlayerActorPoseSnapshot::clip_first_root_xz`]) instead of
/// decoding a pose sample for it again.
fn clip_first_root_xz(animation: Animation<'static>) -> Option<[i32; 2]> {
    animation.translation(0, 0).map(|root| [root.x, root.z])
}

/// `first_root_xz` is [`clip_first_root_xz`] for `animation` when the caller
/// already has it; `None` makes this decode it, which is what every caller that
/// does not resolve the same clip tick after tick wants.
fn model_pose_anchor_translation(
    animation: Animation<'static>,
    phase_q12: u32,
    clip_anchor: Option<ModelClipAnchor>,
    reference_anchor: Option<ModelClipAnchor>,
    in_place_override: Option<bool>,
    first_root_xz: Option<[i32; 2]>,
) -> ModelPoseTranslation {
    let Some(clip_anchor) = clip_anchor else {
        return ModelPoseTranslation::ZERO;
    };
    let reference_floor_y = reference_anchor.map(|anchor| anchor.floor_y);
    let in_place = in_place_override.unwrap_or(clip_anchor.in_place);
    let root_translation = if in_place {
        // Cooked per clip, else the caller's cached value, else decoded.
        let first_root_xz = match first_root_xz.or(clip_anchor.first_root_xz) {
            Some(resolved) => Some(resolved),
            None => clip_first_root_xz(animation),
        };
        // Only the root's translation is read: no rotation decode.
        match (
            first_root_xz,
            animation.translation_looped_q12(phase_q12, 0),
        ) {
            (Some(first_root), Some(current_root)) => [
                first_root[0].saturating_sub(current_root.x),
                0,
                first_root[1].saturating_sub(current_root.z),
            ],
            _ => [0, 0, 0],
        }
    } else {
        [0, 0, 0]
    };
    let floor_y = match reference_floor_y {
        Some(reference_floor_y) => reference_floor_y.saturating_sub(clip_anchor.floor_y),
        None => 0,
    };
    ModelPoseTranslation {
        x: root_translation[0].saturating_add(clip_anchor.pose_offset[0]),
        y: root_translation[1]
            .saturating_add(floor_y)
            .saturating_add(clip_anchor.pose_offset[1]),
        z: root_translation[2].saturating_add(clip_anchor.pose_offset[2]),
    }
}

fn model_pose_translated_origin(
    origin: WorldVertex,
    rotation: Mat3I16,
    local_to_world: LocalToWorldScale,
    pose_translation: ModelPoseTranslation,
) -> WorldVertex {
    let scaled = [
        local_to_world.apply(pose_translation.x),
        local_to_world.apply(pose_translation.y),
        local_to_world.apply(pose_translation.z),
    ];
    let offset = rotate_offset_q12(&rotation, scaled);
    WorldVertex::new(
        origin.x.saturating_add(offset[0]),
        origin.y.saturating_add(offset[1]),
        origin.z.saturating_add(offset[2]),
    )
}

const MODEL_BOUNDS_SCREEN_MARGIN: i32 = 192;
const MODEL_BOUNDS_RUNTIME_RADIUS_PAD: i32 = 8;

#[derive(Clone, Copy, Default)]
struct ModelClipAnchor {
    floor_y: i32,
    pose_offset: [i32; 3],
    in_place: bool,
    /// The clip's frame-0 root XZ when the cook stored it.
    first_root_xz: Option<[i32; 2]>,
}

#[inline]
fn model_frame_bounds(
    tables: ModelTables,
    runtime_model: RuntimeModelAsset,
    clip_local: ModelClipIndex,
    phase_q12: u32,
) -> Option<LevelModelFrameBoundsRecord> {
    let clip = runtime_model.clip_table_index(clip_local)?;
    let record = tables.model_clip_bounds.get(clip.to_usize()).copied()?;
    if record.model != runtime_model.index || record.clip != clip || record.frame_count == 0 {
        return None;
    }
    let frame = ((phase_q12 >> 12) % record.frame_count as u32) as usize;
    tables
        .model_frame_bounds
        .get(record.first_frame.to_usize().saturating_add(frame))
        .copied()
}

#[inline]
fn model_clip_anchor(
    tables: ModelTables,
    runtime_model: RuntimeModelAsset,
    clip_local: ModelClipIndex,
) -> Option<ModelClipAnchor> {
    let clip = runtime_model.clip_table_index(clip_local)?;
    let record = tables.model_clip_bounds.get(clip.to_usize()).copied()?;
    (record.model == runtime_model.index && record.clip == clip).then_some(ModelClipAnchor {
        floor_y: record.floor_y,
        pose_offset: record.pose_offset,
        in_place: (record.flags & model_clip_flags::IN_PLACE) != 0,
        first_root_xz: ((record.flags & model_clip_flags::FIRST_ROOT) != 0)
            .then_some(record.first_root_xz),
    })
}

#[inline]
fn model_bounds_visible(
    camera: &WorldCamera,
    options: WorldSurfaceOptions,
    origin: WorldVertex,
    rotation: Mat3I16,
    bounds: LevelModelFrameBoundsRecord,
    visual_scale_q8: u16,
) -> bool {
    let (center, radius) = model_world_bounds(origin, rotation, bounds, visual_scale_q8);
    sphere_visible_to_camera(
        camera,
        options,
        center,
        radius
            .max(0)
            .saturating_add(MODEL_BOUNDS_RUNTIME_RADIUS_PAD),
        MODEL_BOUNDS_SCREEN_MARGIN,
    )
}

#[inline]
fn model_world_bounds(
    origin: WorldVertex,
    rotation: Mat3I16,
    bounds: LevelModelFrameBoundsRecord,
    visual_scale_q8: u16,
) -> (WorldVertex, i32) {
    let center = rotate_bounds_center(
        rotation,
        scaled_bounds_center(bounds.center.map(i32::from), visual_scale_q8),
    );
    let radius = scale_model_bounds_radius(i32::from(bounds.radius), visual_scale_q8);
    (
        WorldVertex::new(
            origin.x.saturating_add(center[0]),
            origin.y.saturating_add(center[1]),
            origin.z.saturating_add(center[2]),
        ),
        radius.max(0),
    )
}

#[inline]
fn shade_model_material_at_bounds(
    lighting: &RuntimeRoomLighting<'_>,
    fallback_point: WorldVertex,
    bounds_origin: WorldVertex,
    rotation: Mat3I16,
    bounds: Option<LevelModelFrameBoundsRecord>,
    visual_scale_q8: u16,
    material: TextureMaterial,
) -> TextureMaterial {
    match bounds {
        Some(bounds) => {
            let (center, radius) =
                model_world_bounds(bounds_origin, rotation, bounds, visual_scale_q8);
            lighting.shade_model_material_sphere(center, radius, material)
        }
        None => lighting.shade_model_material(fallback_point, material),
    }
}

fn scaled_bounds_center(center: [i32; 3], visual_scale_q8: u16) -> [i32; 3] {
    [
        scale_q8_i32(center[0], visual_scale_q8),
        scale_q8_i32(center[1], visual_scale_q8),
        scale_q8_i32(center[2], visual_scale_q8),
    ]
}

fn scale_model_bounds_radius(radius: i32, visual_scale_q8: u16) -> i32 {
    scale_q8_i32(radius, visual_scale_q8)
}

fn scale_q8_i32(value: i32, scale_q8: u16) -> i32 {
    let scale = scale_q8.max(1) as i32;
    value.saturating_mul(scale) / MODEL_VISUAL_SCALE_ONE_Q8 as i32
}

fn rotate_bounds_center(rotation: Mat3I16, center: [i32; 3]) -> [i32; 3] {
    [
        dot_bounds_row_q12(rotation.m[0], center),
        dot_bounds_row_q12(rotation.m[1], center),
        dot_bounds_row_q12(rotation.m[2], center),
    ]
}

fn dot_bounds_row_q12(row: [i16; 3], center: [i32; 3]) -> i32 {
    let x = (row[0] as i32).saturating_mul(center[0]);
    let y = (row[1] as i32).saturating_mul(center[1]);
    let z = (row[2] as i32).saturating_mul(center[2]);
    x.saturating_add(y).saturating_add(z) >> 12
}

/// Conservative sphere-vs-view-frustum test: whether a sphere at
/// `center` with `radius` can touch the screen (padded by
/// `screen_margin`) between the near plane and the options' far depth.
#[inline]
pub fn sphere_visible_to_camera(
    camera: &WorldCamera,
    options: WorldSurfaceOptions,
    center: WorldVertex,
    radius: i32,
    screen_margin: i32,
) -> bool {
    let view = camera.view_vertex(center);
    let near = camera.projection.near_z.max(1);
    let far = options.depth_range.far().max(near);
    if view.z < near.saturating_sub(radius) || view.z > far.saturating_add(radius) {
        return false;
    }

    let z = view.z.max(near);
    let focal = camera.projection.focal_length.max(1);
    let half_w = (camera.projection.screen_x as i32)
        .saturating_add(screen_margin)
        .max(1);
    let half_h = (camera.projection.screen_y as i32)
        .saturating_add(screen_margin)
        .max(1);
    let projected_x = view.x.abs().saturating_sub(radius).saturating_mul(focal);
    let projected_y = view.y.abs().saturating_sub(radius).saturating_mul(focal);
    projected_x <= half_w.saturating_mul(z) && projected_y <= half_h.saturating_mul(z)
}

/// Saturating Q8 ratio `numerator / denominator` (0 when either is
/// non-positive).
pub fn ratio_q8_i32(numerator: i32, denominator: i32) -> i32 {
    if numerator <= 0 || denominator <= 0 {
        return 0;
    }
    let numerator = numerator as u32;
    let denominator = denominator as u32;
    let whole = numerator / denominator;
    let remainder = numerator % denominator;
    let scaled_whole = if whole > (i32::MAX as u32 / 256) {
        return i32::MAX;
    } else {
        whole * 256
    };
    let scaled_remainder = remainder.saturating_mul(256) / denominator;
    scaled_whole
        .saturating_add(scaled_remainder)
        .min(i32::MAX as u32) as i32
}

/// Squared X/Z (floor-plane) distance between two room points.
pub fn distance_xz_sq(a: RoomPoint, b: RoomPoint) -> i32 {
    let dx = a.x.saturating_sub(b.x);
    let dz = a.z.saturating_sub(b.z);
    square_i32_saturating(dx).saturating_add(square_i32_saturating(dz))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vram::VramSlotClutMode;
    use psx_gpu::material::TextureWindow;
    use psx_vram::VramHandle;

    #[test]
    fn reflection_face_metadata_survives_small_atlas_loading() {
        let mut bytes = [0u8; 64];
        bytes[..4].copy_from_slice(b"PSMD");
        bytes[4..6].copy_from_slice(&5u16.to_le_bytes());
        bytes[8..12].copy_from_slice(&52u32.to_le_bytes());
        for (offset, value) in [(16, 3u16), (18, 1), (22, 128), (24, 128), (26, 4096)] {
            bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
        }
        let uvs = [(221u8, 200u8), (152, 23), (180, 143)];
        for (i, &(u, v)) in uvs.iter().enumerate() {
            let offset = 52 + i * 4;
            bytes[offset..offset + 2].copy_from_slice(&(i as u16).to_le_bytes());
            bytes[offset + 2] = u;
            bytes[offset + 3] = v;
        }
        for metadata in [false, true] {
            let flags = 2u16
                | if metadata {
                    MODEL_FACET_REFLECTION_UVS
                } else {
                    0
                };
            bytes[6..8].copy_from_slice(&flags.to_le_bytes());
            let model = Model::from_bytes(&bytes).unwrap();
            let mut faces = [TexturedModelRenderFace::ZERO; 1];
            let mut cursor = 0;
            assert_eq!(
                decode_model_render_faces(model, 128, 128, &mut faces, &mut cursor),
                Some(1)
            );
            assert_eq!(
                faces[0].uvs(),
                if metadata {
                    uvs
                } else {
                    [(127, 127), (127, 23), (127, 127)]
                }
            );

            // The atlas may occupy any quadrant of a shared 4bpp page.
            // Exercise the actual loader, not just the material constructor.
            let record = LevelModelRecord {
                name: "quadrant fixture",
                mesh_asset: AssetId(1),
                texture_asset: Some(AssetId(7)),
                clip_first: ModelClipTableIndex(0),
                clip_count: 0,
                default_clip: ModelClipIndex(0),
                socket_first: ModelSocketIndex(0),
                socket_count: 0,
                world_height: 100,
                collision_radius: 10,
                flags: 0,
            };
            for (u, v) in [(0, 0), (128, 0), (0, 128), (128, 128)] {
                let window = TextureWindow::power_of_two_tile(u, v, 128, 128);
                let mut atlas = slot(window);
                atlas.texture_width = 128;
                atlas.texture_height = 128;
                let mut vertices = [model.vertex(0).unwrap(); 3];
                let asset = RuntimeModelAsset::from_record_bytes(
                    ModelIndex(0),
                    &record,
                    &bytes,
                    atlas,
                    &mut faces,
                    &mut 0,
                    &mut [],
                    &mut 0,
                    &mut vertices,
                    &mut 0,
                )
                .unwrap();
                assert_eq!(asset.material.texture_window_word(), window.word());
                assert_eq!(asset.material.clut_word(), atlas.clut_word);
                assert_eq!(asset.facet_reflection_size, metadata.then_some((128, 128)));
            }
        }
    }

    fn slot(texture_window: TextureWindow) -> VramSlot {
        VramSlot {
            asset: AssetId(7),
            clut_mode: VramSlotClutMode::TransparentZero,
            ready: true,
            clut_word: 0x1234,
            tpage_word: 0x018F,
            texture_window,
            texture_width: 64,
            texture_height: 64,
            region: VramHandle::Empty,
            clut_region: VramHandle::Empty,
        }
    }

    fn override_record(blend_mode: u8, flags: u16) -> LevelModelMaterialOverride {
        LevelModelMaterialOverride {
            texture_asset: Some(AssetId(7)),
            blend_mode,
            tint_rgb: [96, 128, 160],
            motion: psx_level::LevelMaterialUvMotion::default(),
            secondary_layer: None,
            flags,
        }
    }

    #[test]
    fn tint_sweep_raises_destination_colour_without_changing_packet_opcode() {
        assert!(core::mem::size_of::<ModelTintSweep>() <= 8);
        let sweep = ModelTintSweep::rising((240, 80, 40), 2048, 0, 100);
        let material = TextureMaterial::opaque(1, 2, (128, 128, 128));
        let triangle_at = |y| {
            TriTextured::with_material(
                [(0, y), (4, y), (0, y + 1)],
                [(0, 0), (1, 0), (0, 1)],
                material,
            )
        };

        let mut above = triangle_at(20);
        let above_opcode = above.color_cmd & 0xff00_0000;
        tint_model_triangle(&mut above, sweep);
        assert_eq!(above.color_cmd & 0x00ff_ffff, 0x0080_8080);
        assert_eq!(above.color_cmd & 0xff00_0000, above_opcode);

        let mut below = triangle_at(80);
        tint_model_triangle(&mut below, sweep);
        assert_eq!(below.color_cmd & 0x00ff_ffff, 0x0028_50f0);

        let mut frontier = triangle_at(50);
        tint_model_triangle(&mut frontier, sweep);
        let rgb = (
            frontier.color_cmd as u8,
            (frontier.color_cmd >> 8) as u8,
            (frontier.color_cmd >> 16) as u8,
        );
        assert!(rgb.0 > 128 && rgb.0 < 240);
        assert!(rgb.1 > 80 && rgb.1 < 128);
        assert!(rgb.2 > 40 && rgb.2 < 128);
    }

    #[test]
    fn tint_sweep_post_pass_adds_no_packets_or_slots() {
        let material = TextureMaterial::opaque(1, 2, (128, 128, 128));
        let triangle = TriTextured::with_material(
            [(0, 80), (4, 80), (0, 81)],
            [(0, 0), (1, 0), (0, 1)],
            material,
        );
        let mut scratch = psx_engine::PrimitivePacketScratch::<2>::ZERO;
        let mut arena = PrimitivePacketArena::new(&mut scratch);
        let first_slot = arena.used_slots();
        arena.push(triangle).expect("model packet");
        let packets_before = arena.len();
        let slots_before = arena.used_slots();
        let sweep = ModelTintSweep::rising((240, 80, 40), 4096, 0, 100);
        assert!(unsafe { sweep.apply_to_model_packets(&mut arena, first_slot) });
        assert_eq!(arena.len(), packets_before);
        assert_eq!(arena.used_slots(), slots_before);
    }

    #[test]
    fn override_blend_codes_decode_to_sdk_modes() {
        assert_eq!(
            model_override_blend_mode(model_override_blend::OPAQUE),
            BlendMode::Opaque
        );
        assert_eq!(
            model_override_blend_mode(model_override_blend::AVERAGE),
            BlendMode::Average
        );
        assert_eq!(
            model_override_blend_mode(model_override_blend::ADD),
            BlendMode::Add
        );
        assert_eq!(
            model_override_blend_mode(model_override_blend::SUBTRACT),
            BlendMode::Subtract
        );
        assert_eq!(
            model_override_blend_mode(model_override_blend::ADD_QUARTER),
            BlendMode::AddQuarter
        );
        assert_eq!(model_override_blend_mode(0xFF), BlendMode::Opaque);
    }

    #[test]
    fn override_material_encodes_slot_blend_tint_and_window() {
        let window = TextureWindow::power_of_two_tile(64, 64, 64, 64);
        let material = model_override_material(
            slot(window),
            override_record(model_override_blend::ADD_QUARTER, 0),
        );
        assert_eq!(material.clut_word(), 0x1234);
        // Slot tpage address/depth bits preserved, blend bits rewritten.
        assert_eq!(
            material.texture_page_word() & !(0x0060 | 0x0200),
            0x018F & !0x0060
        );
        assert_eq!((material.texture_page_word() >> 5) & 0x3, 3);
        assert_eq!(material.tint(), (96, 128, 160));
        assert_eq!(material.texture_window_word(), window.word());
        // Semi-transparent command bit set for translucent modes...
        assert!(material.textured_packet_material().is_translucent());
        // ...and clear for an opaque covering material.
        let opaque = model_override_material(
            slot(TextureWindow::NONE),
            override_record(model_override_blend::OPAQUE, 0),
        );
        assert!(!opaque.textured_packet_material().is_translucent());
    }

    #[test]
    fn atlas_override_preserves_texture_binding_and_changes_optics() {
        let atlas = TextureMaterial::opaque(0x4321, 0x018F, (128, 128, 128))
            .with_texture_window(TextureWindow::power_of_two_tile(128, 128, 128, 128));
        let mut override_record = override_record(model_override_blend::AVERAGE, 0);
        override_record.texture_asset = None;
        let material = model_override_atlas_material(atlas, override_record);
        assert_eq!(material.clut_word(), atlas.clut_word());
        assert_eq!(material.texture_window_word(), atlas.texture_window_word());
        assert_eq!(material.tint(), (96, 128, 160));
        assert_eq!(material.blend_mode(), BlendMode::Average);
        assert!(material.textured_packet_material().is_translucent());
    }

    #[test]
    fn secondary_layer_scroll_wraps_inside_its_texture_window() {
        let mut overlay_slot = slot(TextureWindow::power_of_two_tile(64, 64, 32, 16));
        overlay_slot.texture_width = 32;
        overlay_slot.texture_height = 16;
        let layer = LevelModelSecondaryLayer {
            texture_asset: Some(overlay_slot.asset),
            blend_mode: model_override_blend::ADD_QUARTER,
            tint_rgb: [128; 3],
            motion: psx_level::LevelMaterialUvMotion {
                enabled: true,
                speed_u_q8: 2 * 256,
                speed_v_q8: -2 * 256,
                phase_u: 250,
                phase_v: 250,
            },
            flags: 0,
        };
        let resolved = model_secondary_layer(
            layer,
            SimTick::from_u32(30),
            VideoHz::NTSC,
            None,
            &mut |_| Some(overlay_slot),
        )
        .expect("resident overlay");
        assert_eq!(resolved.uv_offset, ModelUvOffset::new(27, 9));
    }

    #[test]
    fn secondary_layer_can_use_the_room_probe_with_its_own_motion() {
        let probe_slot = slot(TextureWindow::power_of_two_tile(64, 64, 64, 64));
        let layer = LevelModelSecondaryLayer {
            texture_asset: None,
            blend_mode: model_override_blend::ADD_QUARTER,
            tint_rgb: [128; 3],
            motion: psx_level::LevelMaterialUvMotion {
                enabled: true,
                speed_u_q8: 2 * 256,
                speed_v_q8: 0,
                phase_u: 3,
                phase_v: 5,
            },
            flags: psx_level::material_flags::MODEL_REFLECTION_PROBE
                | (2 << psx_level::material_flags::MODEL_REFLECTION_ROUGHNESS_SHIFT)
                | (255 << psx_level::material_flags::MODEL_REFLECTION_STRENGTH_SHIFT),
        };
        let resolved = model_secondary_layer(
            layer,
            SimTick::from_u32(30),
            VideoHz::NTSC,
            Some(probe_slot),
            &mut |_| None,
        )
        .expect("resident room probe");
        assert_eq!(resolved.uv_offset, ModelUvOffset::ZERO);
        assert_eq!(
            resolved.uv_mapping,
            ModelUvMapping::ScreenSpaceReflection {
                texture_width: 64,
                texture_height: 64,
                roughness: 2,
                uv_offset: ModelUvOffset::new(4, 5),
            }
        );
    }

    #[test]
    fn secondary_layer_uses_opaque_crystal_for_its_own_texture() {
        let crystal_slot = slot(TextureWindow::power_of_two_tile(64, 64, 64, 64));
        let layer = LevelModelSecondaryLayer {
            texture_asset: Some(crystal_slot.asset),
            blend_mode: model_override_blend::OPAQUE,
            tint_rgb: [128; 3],
            motion: psx_level::LevelMaterialUvMotion::default(),
            flags: psx_level::material_flags::MODEL_REFLECTION_PROBE
                | (1 << psx_level::material_flags::MODEL_REFLECTION_ROUGHNESS_SHIFT)
                | (232 << psx_level::material_flags::MODEL_REFLECTION_STRENGTH_SHIFT),
        };
        let resolved = model_secondary_layer(
            layer,
            SimTick::from_u32(0),
            VideoHz::NTSC,
            None,
            &mut |asset| (asset == crystal_slot.asset).then_some(crystal_slot),
        )
        .expect("resident crystal texture");
        assert_eq!(resolved.material.clut_word(), crystal_slot.clut_word);
        assert_eq!(
            resolved.uv_mapping,
            ModelUvMapping::CameraCrystal { roughness: 1 }
        );
    }

    #[test]
    fn override_sidedness_selects_cull_mode() {
        use psx_level::material_flags;
        assert_eq!(
            model_override_cull_mode(override_record(0, material_flags::FACE_FRONT)),
            CullMode::Back
        );
        assert_eq!(
            model_override_cull_mode(override_record(0, material_flags::FACE_BACK)),
            CullMode::Front
        );
        assert_eq!(
            model_override_cull_mode(override_record(0, material_flags::FACE_BOTH)),
            CullMode::None
        );
    }

    #[test]
    fn dash_fragments_settle_before_recovery_unlocks() {
        let action = CharacterAnimationAction::Roll;
        assert_eq!(
            dash_wire_visual(action, 0, 22, 13),
            DashWireVisual::Converting { progress_q8: 0 }
        );
        assert!(matches!(
            dash_wire_visual(action, 9, 22, 13),
            DashWireVisual::Converting { .. }
        ));
        assert_eq!(dash_wire_visual(action, 10, 22, 13), DashWireVisual::Wire);
        assert_eq!(dash_wire_visual(action, 11, 22, 13), DashWireVisual::Wire);
        assert_eq!(
            dash_wire_visual(action, 12, 22, 13),
            DashWireVisual::Restoring { progress_q8: 0 }
        );
        for tick in [21, 22, 30] {
            assert!(matches!(
                dash_wire_visual(action, tick, 22, 13),
                DashWireVisual::Restoring { .. }
            ));
        }
        for tick in [31, 35] {
            assert_eq!(
                dash_wire_visual(action, tick, 22, 13),
                DashWireVisual::Solid
            );
        }
        for action in [
            CharacterAnimationAction::Idle,
            CharacterAnimationAction::LightAttack,
        ] {
            assert_eq!(dash_wire_visual(action, 8, 22, 13), DashWireVisual::Solid);
        }
        for action in [
            CharacterAnimationAction::Backstep,
            CharacterAnimationAction::DashLeft,
            CharacterAnimationAction::DashRight,
        ] {
            assert_eq!(dash_wire_visual(action, 10, 22, 13), DashWireVisual::Wire);
        }
        for travel in 3..=40 {
            for tick in 0..travel {
                let _ = dash_wire_visual(action, u32::from(tick), travel, 0);
            }
            assert_eq!(
                dash_wire_visual(action, u32::from(travel), travel, 0),
                DashWireVisual::Solid
            );
        }
    }
}
