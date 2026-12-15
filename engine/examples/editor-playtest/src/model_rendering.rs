//! Glue over `psx_game_runtime::model_rendering` (and its
//! instances/equipment submodules): re-exports the draw vocabulary and
//! threads the cooked model tables, this example's knob/tuning consts,
//! and the arena-owned draw scratch into the crate policy, keeping the
//! old call-site signatures.

use super::*;
use crate::playtest_runtime::live_action_speed_q8;
use psx_game_runtime::model_rendering as mr;

#[cfg(feature = "collision-debug-overlay")]
pub(super) use psx_game_runtime::model_rendering::draw_collision_cylinder_debug;
pub(super) use psx_game_runtime::model_rendering::{
    accumulate_model_instance_draw_stats, distance_xz_sq, emit_model_counters, EquipmentDrawStats,
    InstanceActorPoseSnapshot, ModelInstanceDrawStats, ModelInstancePoseOverride, ModelTintSweep,
    PlayerActorPoseSnapshot, PlayerModelDrawStats, RuntimeModelAsset,
};

/// The cooked model-family tables bundled for the crate render policy.
pub(super) fn model_tables() -> mr::ModelTables {
    mr::ModelTables {
        model_clip_bounds: MODEL_CLIP_BOUNDS,
        model_frame_bounds: MODEL_FRAME_BOUNDS,
        model_sockets: MODEL_SOCKETS,
        model_instances: MODEL_INSTANCES.as_slice(),
        equipment: EQUIPMENT,
        weapons: WEAPONS,
        weapon_hitboxes: WEAPON_HITBOXES,
        entities: ENTITIES.as_slice(),
    }
}

const HORIZON_STANCE_RGB: (u8, u8, u8) = (255, 113, 58);
const ZENITH_STANCE_RGB: (u8, u8, u8) = (108, 224, 198);

/// Energy in the enemy readouts: the highlight of the player HUD's lit
/// ammunition gem. The gem's body orange would read as the Horizon stance
/// colour next to the health arc.
pub(super) const ENERGY_RGB: (u8, u8, u8) = (247, 198, 99);

pub(super) fn stance_rgb(stance: VitalityChannelId) -> (u8, u8, u8) {
    match stance {
        VitalityChannelId::One => HORIZON_STANCE_RGB,
        VitalityChannelId::Two => ZENITH_STANCE_RGB,
    }
}

/// Stance colours the stance palettes are built from.
const HORIZON_TEXTURE_RGB: (u8, u8, u8) = (214, 75, 48);
const ZENITH_TEXTURE_RGB: (u8, u8, u8) = (67, 169, 154);

/// How far the player's stance palette moves each entry toward the stance
/// hue, Q8. The entry keeps its own brightness; 256 is the pure hue. Any of
/// the crystal's blue-grey left in the entry turns Horizon brown.
const PLAYER_STANCE_PALETTE_MIX_Q8: i32 = 256;

/// How far the player's lit tint moves toward the stance colour after room
/// lighting, Q8, so the stance still reads under strongly coloured light.
/// At 128 the green arena light kept half its say and mixed with the red
/// palette into brown; 208 leaves room light a fifth of the tint.
const PLAYER_STANCE_LIT_TINT_Q8: u16 = 208;

/// The player's lit tint pulled toward the active stance colour.
pub(super) fn player_stance_lit_tint(stance: VitalityChannelId) -> mr::LitTintBias {
    mr::LitTintBias {
        color: stance_texture_rgb(stance),
        strength_q8: PLAYER_STANCE_LIT_TINT_Q8,
    }
}

fn stance_texture_rgb(stance: VitalityChannelId) -> (u8, u8, u8) {
    match stance {
        VitalityChannelId::One => HORIZON_TEXTURE_RGB,
        VitalityChannelId::Two => ZENITH_TEXTURE_RGB,
    }
}

const fn bgr555(entry: u16) -> [i32; 3] {
    [
        (entry & 31) as i32,
        ((entry >> 5) & 31) as i32,
        ((entry >> 10) & 31) as i32,
    ]
}

const fn pack_bgr555(rgb: [i32; 3]) -> u16 {
    (rgb[0] as u16) | ((rgb[1] as u16) << 5) | ((rgb[2] as u16) << 10)
}

/// The stance colour at `level` of 31, in 5-bit channels.
fn stance_color5(color: (u8, u8, u8), level: i32) -> [i32; 3] {
    [color.0, color.1, color.2].map(|channel| (i32::from(channel) * level / 31) >> 3)
}

/// Player palette: every entry moves toward the stance hue at the entry's
/// own brightness (relative to the brightest entry), so the body keeps its
/// shading ramp but reads as the stance colour instead of neutral. A
/// transparent entry stays the cut-out.
fn player_stance_palette(entries: &mut [u16], color: (u8, u8, u8)) {
    let brightest = entries
        .iter()
        .map(|&entry| bgr555(entry).into_iter().max().unwrap_or(0))
        .max()
        .unwrap_or(0)
        .max(1);
    for entry in entries.iter_mut() {
        if *entry & 0x7fff == 0 {
            continue;
        }
        let source = bgr555(*entry);
        let level = source.into_iter().max().unwrap_or(0) * 31 / brightest;
        let target = stance_color5(color, level);
        let mut mixed = [0; 3];
        for channel in 0..3 {
            mixed[channel] = (source[channel]
                + (target[channel] - source[channel]) * PLAYER_STANCE_PALETTE_MIX_Q8 / 256)
                .clamp(0, 31);
        }
        *entry = pack_bgr555(mixed);
    }
}

/// Enemy palette: only the saturated red accents and their pink highlights
/// (eye lenses, lights, warning paint) take the stance colour, at the
/// accent's own brightness. The rest of the texture keeps its authored rust
/// and steel.
fn enemy_stance_palette(entries: &mut [u16], color: (u8, u8, u8)) {
    for entry in entries.iter_mut() {
        let [r, g, b] = bgr555(*entry);
        if r >= 12 && r >= g + 8 && r >= b + 8 {
            *entry = pack_bgr555(stance_color5(color, r));
        }
    }
}

/// The all-white palette copy a combat flash draws a model through: every
/// visible entry white, the cut-out kept, so the model is a flat silhouette
/// in whatever its lit tint says.
fn flash_palette(entries: &mut [u16]) {
    for entry in entries.iter_mut() {
        if *entry & 0x7fff != 0 {
            *entry = 0x7fff;
        }
    }
}

/// `StanceCluts` variant of the white flash copy (0 and 1 are the stances).
const FLASH_CLUT_VARIANT: u8 = 2;

/// Stance palette copies. Drawing through a copy swaps one CLUT word, so the
/// stance colour costs nothing per frame.
///
/// `rows` holds the enemies' model atlases keyed by the atlas's own CLUT word,
/// `[base, Horizon, Zenith, flash white]`. `player` holds the Horizon and
/// Zenith copies of the player's covering texture (its material override),
/// built on the first frame that texture is resident, and `player_flash` its
/// white flash copy. Zero means not built.
#[derive(Copy, Clone)]
pub(super) struct StanceCluts {
    rows: [[u16; 4]; STANCE_CLUT_ATLASES],
    player: [u16; 2],
    player_flash: u16,
}

/// Distinct enemy atlases (Cortex shares one between all its enemies).
const STANCE_CLUT_ATLASES: usize = 2;

impl StanceCluts {
    pub(super) const EMPTY: Self = Self {
        rows: [[0; 4]; STANCE_CLUT_ATLASES],
        player: [0; 2],
        player_flash: 0,
    };

    /// The player's covering texture and the CLUT word of its white flash
    /// copy, for the silhouette ticks of a combat flash. Whatever the
    /// material (palette, crystal reflection), the copy is one flat colour
    /// the lit tint then colours.
    pub(super) fn player_flash_clut(
        &mut self,
        character: &RuntimeCharacter,
    ) -> Option<(AssetId, u16)> {
        let texture = character.material_override?.texture_asset?;
        if self.player_flash == 0 {
            model_texture_slot(texture)?;
            self.player_flash =
                ensure_resident_clut_variant(texture, FLASH_CLUT_VARIANT, flash_palette)?;
        }
        Some((texture, self.player_flash))
    }

    /// The player's covering texture and the CLUT word of its `stance` copy.
    /// Characters without a covering texture keep their own look.
    pub(super) fn player_override_clut(
        &mut self,
        character: &RuntimeCharacter,
        stance: VitalityChannelId,
    ) -> Option<(AssetId, u16)> {
        let material = character.material_override?;
        // Inspect crystal with its authored neutral palette in both stances.
        if material.uses_facet_reflection() {
            return None;
        }
        let texture = material.texture_asset?;
        let index = stance.index();
        if self.player[index] == 0 {
            // The texture streams with the rooms, so this waits for it.
            model_texture_slot(texture)?;
            self.player[index] = ensure_resident_clut_variant(texture, index as u8, |entries| {
                player_stance_palette(entries, stance_texture_rgb(stance))
            })?;
        }
        Some((texture, self.player[index]))
    }

    /// Reuse the player's crystal reflection map for the procedural scarf and
    /// flying stance facets. Keep white highlights while tinting the midtones.
    pub(super) fn crystal_material(
        &mut self,
        character: &RuntimeCharacter,
        stance: VitalityChannelId,
    ) -> Option<TextureMaterial> {
        let material = character.material_override?;
        if !material.uses_facet_reflection() {
            return None;
        }
        let texture = material.texture_asset?;
        let slot = model_texture_slot(texture)?;
        let index = stance.index();
        if self.player[index] == 0 {
            let palette = super::crystal_palette::STANCE_CRYSTAL_PALETTES[index];
            self.player[index] = ensure_resident_clut_variant(texture, index as u8, |entries| {
                for entry in entries {
                    if *entry == 0 {
                        continue;
                    }
                    let level = bgr555(*entry).into_iter().max().unwrap_or(0);
                    *entry = palette[((level * 15 + 15) / 31).clamp(0, 15) as usize];
                }
            })?;
        }
        Some(
            TextureMaterial::opaque(self.player[index], slot.tpage_word, (128, 128, 128))
                .with_texture_window(slot.texture_window),
        )
    }

    /// Build the Horizon and Zenith palette copies of one freshly uploaded
    /// model atlas, when an enemy wears it.
    pub(super) fn upload_for_atlas(
        &mut self,
        texture_asset: AssetId,
        atlas_bytes: &[u8],
        atlas_slot: VramSlot,
    ) {
        let enemy = GAME_ENTITIES.iter().any(|entity| {
            MODEL_INSTANCES
                .get(usize::from(entity.model_instance))
                .and_then(|instance| MODELS.get(instance.model.to_usize()))
                .is_some_and(|model| model.texture_asset == Some(texture_asset))
        });
        if !enemy {
            return;
        }
        let base = atlas_slot.clut_word;
        let Some(row) = self
            .rows
            .iter_mut()
            .find(|row| row[0] == base || row[0] == 0)
        else {
            return;
        };
        let mut words = [base; 4];
        for (variant, color) in [HORIZON_TEXTURE_RGB, ZENITH_TEXTURE_RGB]
            .into_iter()
            .enumerate()
        {
            let Some(word) =
                ensure_clut_variant(texture_asset, atlas_bytes, variant as u8, |entries| {
                    enemy_stance_palette(entries, color)
                })
            else {
                return;
            };
            words[1 + variant] = word;
        }
        let Some(white) = ensure_clut_variant(
            texture_asset,
            atlas_bytes,
            FLASH_CLUT_VARIANT,
            flash_palette,
        ) else {
            return;
        };
        words[3] = white;
        *row = words;
    }

    /// `material` redirected to its `stance` palette copy, if it has one.
    fn material(&self, material: TextureMaterial, variant: usize) -> TextureMaterial {
        let base = material.clut_word();
        match self.rows.iter().find(|row| row[0] == base && base != 0) {
            // Runtime atlas materials are plain `opaque` materials over the
            // slot's CLUT and tpage, so this rebuilds exactly that with the
            // copy's CLUT word.
            Some(row) => {
                TextureMaterial::opaque(row[variant], material.texture_page_word(), material.tint())
            }
            None => material,
        }
    }

    fn enemy_pose(
        &self,
        entities: &RuntimeGameEntities,
        pose: InstanceActorPoseSnapshot,
    ) -> InstanceActorPoseSnapshot {
        let entity = u16::try_from(pose.instance_index())
            .ok()
            .and_then(game_entity_for_instance);
        match entity {
            Some(entity) => {
                // The silhouette ticks of a combat flash draw the white copy.
                let variant = if entities.flash(entity).solid(&COMBAT_FEEDBACK) {
                    3
                } else {
                    1 + entities.stance(entity).index()
                };
                pose.with_atlas_material(self.material(pose.model().material, variant))
            }
            None => pose,
        }
    }
}

/// This example's model draw knobs (the `MODEL_*`/`MAX_*` consts in
/// `runtime_config`, as the crate value struct).
const MODEL_DRAW_KNOBS: mr::ModelDrawKnobs = mr::ModelDrawKnobs {
    texture_split_max_edge: MODEL_TEXTURE_SPLIT_MAX_EDGE,
    max_model_instances: MAX_MODEL_INSTANCES,
    max_equipment_draws: MAX_EQUIPMENT_DRAWS,
    equipment_wire_q12: [mr::ASSEMBLED_Q12; mr::MAX_PLAYER_EQUIPMENT],
    equipment_materialization_skins: [None; mr::MAX_PLAYER_EQUIPMENT],
    instance_equipment_skin: None,
    equipment_materialization: false,
};

/// The Horizon palette, read back from the authored track that already
/// defines it: the player's R1 (Horizon-lane) blade trail. Enemy blades
/// take this so a held weapon reads as the same energy lane the player
/// swings on R1/R2, without a second authored copy of the colour to drift.
fn horizon_skin() -> Option<mr::EquipmentMaterializationSkin> {
    let controller = PLAYER_CONTROLLER.get()?;
    let [r, g, b] = WEAPON_APPEARANCES
        .iter()
        .find(|appearance| {
            appearance.flags & psx_level::weapon_appearance_flags::TRAIL != 0
                && appearance.character == controller.character
                && appearance.action == CharacterAnimationAction::LightAttack
        })
        .map(|appearance| appearance.trail_tip_color)?;
    Some(mr::EquipmentMaterializationSkin::opaque((r, g, b)))
}

/// Cover the visible model, including its scale, rather than the body collider.
pub(super) fn player_phase_height(character: &RuntimeCharacter) -> i32 {
    MODELS
        .get(character.model.to_usize())
        .map_or(character.height, |model| {
            i32::from(model.world_height).saturating_mul(i32::from(character.visual_scale_q8)) / 256
        })
        .max(1)
}

/// Rebuild the player's mesh over a wireframe, following the stance clock.
pub(super) fn player_phase_assembly(
    stance: CombatStance,
    config: &CombatStanceConfig,
    position: RoomPoint,
    height: i32,
    flash_q8: u16,
) -> Option<mr::ModelPhaseAssembly> {
    mr::ModelPhaseAssembly::new(
        stance.swap_elapsed_ticks(),
        config.swap_duration_ticks,
        stance_rgb(stance.active()),
        position.y,
        height,
    )
    .map(|effect| effect.with_flash(flash_q8))
}

/// The parry flash of the entity that owns this model instance, as the lit
/// tint its draw wears. `None` for static props, for an entity that is not
/// flashing, and whenever no entity flashes at all (`any_flash` false).
fn enemy_flash_tint(
    entities: &RuntimeGameEntities,
    pose: &InstanceActorPoseSnapshot,
    any_flash: bool,
    tick: u32,
) -> Option<mr::LitTintBias> {
    if !any_flash {
        return None;
    }
    let instance = u16::try_from(pose.instance_index()).ok()?;
    let entity = game_entity_for_instance(instance)?;
    let data = &psx_game_runtime::combat_fx::COMBAT_FEEDBACK;
    let flash = entities.flash(entity).lit_tint(data, None);
    if flash.is_none() && entities.crit_armed(entity) {
        // An armed crit: a fighter with no weapon model of its own (the
        // training enemies swing their arms) glows over its whole body.
        let zenith = entities.stance(entity) == VitalityChannelId::Two;
        return Some(mr::LitTintBias {
            color: data.armed_glow_rgb(zenith, tick),
            strength_q8: ARMED_BODY_GLOW_Q8,
        });
    }
    flash
}

/// How far an armed crit pulls a weaponless enemy's lit tint toward the glow.
const ARMED_BODY_GLOW_Q8: u16 = 168;

/// Resolve the same colour tell for one entity-owned model instance. Static
/// props have no game-entity owner and return `None`; enemy stance remains the
/// sole state authority.
fn enemy_stance_tint_sweep(
    entities: &RuntimeGameEntities,
    pose: &InstanceActorPoseSnapshot,
    camera: &WorldCamera,
) -> Option<ModelTintSweep> {
    let instance = u16::try_from(pose.instance_index()).ok()?;
    let entity = game_entity_for_instance(instance)?;
    if !entities.stance_swap_in_progress(entity) {
        return None;
    }
    let [x, y, z] = entities.position(entity);
    let visual_scale_q8 = MODEL_INSTANCES
        .get(pose.instance_index())
        .map_or(256, |record| record.visual_scale_q8.max(1));
    let height =
        i32::from(pose.model().world_height).saturating_mul(i32::from(visual_scale_q8)) / 256;
    let floor = camera.project_world(WorldVertex::new(x, y, z))?;
    let head = camera.project_world(WorldVertex::new(x, y.saturating_add(height), z))?;
    Some(ModelTintSweep::rising(
        stance_rgb(entities.stance(entity)),
        entities.stance_swap_progress_q12(entity),
        head.sy,
        floor.sy,
    ))
}

/// Resolve Horizon/Zenith presentation from the same action-authored colours
/// that drive the blade trail. This keeps the cage, textured weapon and trail
/// on one palette without adding a second gameplay classification.
fn equipment_materialization_skins(
    anim: PlayerAnim,
) -> [Option<mr::EquipmentMaterializationSkin>; mr::MAX_PLAYER_EQUIPMENT] {
    let mut skins = [None; mr::MAX_PLAYER_EQUIPMENT];
    let Some(controller) = PLAYER_CONTROLLER.get() else {
        return skins;
    };
    let action = anim.action();
    // Dual attacks may materialise a second blade on a track that does not
    // author its own trail. Resolve the Horizon/Zenith colour once from the
    // action's trail-bearing track, then apply it to every participating
    // weapon/socket pair.
    let Some([r, g, b]) = WEAPON_APPEARANCES
        .iter()
        .find(|appearance| {
            appearance.flags & psx_level::weapon_appearance_flags::TRAIL != 0
                && appearance.character == controller.character
                && appearance.action == action
        })
        .map(|appearance| appearance.trail_tip_color)
    else {
        return skins;
    };
    for (index, record) in EQUIPMENT.iter().enumerate().take(mr::MAX_PLAYER_EQUIPMENT) {
        let participates = WEAPON_APPEARANCES.iter().any(|appearance| {
            appearance.character == controller.character
                && appearance.action == action
                && appearance.weapon == record.weapon
                && appearance.character_socket == record.character_socket
        });
        if !participates {
            continue;
        }
        skins[index] = Some(mr::EquipmentMaterializationSkin::opaque((r, g, b)));
    }
    skins
}

/// How far up a weapon this authored visibility beat has reached, Q12.
/// The same sampled-frame transition runs into the fully-visible marker and
/// backwards into the hidden marker. A zero transition is a deliberate cut.
fn wire_for_appearance(
    appearance: &psx_level::WeaponAppearanceRecord,
    phase_q12: u32,
    frame_count: u16,
) -> u16 {
    let until = if appearance.hidden_frame == psx_level::CHARACTER_ACTION_FRAME_END_FULL {
        frame_count.saturating_sub(1)
    } else {
        appearance.hidden_frame.min(frame_count.saturating_sub(1))
    };
    let visible_q12 = u32::from(appearance.fully_visible_frame) << 12;
    let until_q12 = u32::from(until).saturating_mul(4096);
    if appearance.transition_frames == 0 {
        return if phase_q12 >= visible_q12 && phase_q12 < until_q12 {
            mr::ASSEMBLED_Q12
        } else {
            0
        };
    }
    let transition = u32::from(appearance.transition_frames);
    let ramp_q12 = transition << 12;
    let open_q12 = visible_q12.saturating_sub(ramp_q12);
    if phase_q12 < open_q12 || phase_q12 >= until_q12 {
        return 0;
    }
    // A zero visible marker means the blade is already cast on entry.
    let rising = if visible_q12 == 0 {
        u32::from(mr::ASSEMBLED_Q12)
    } else {
        (phase_q12 - open_q12) / transition
    };
    let falling = (until_q12 - phase_q12) / transition;
    rising.min(falling).min(u32::from(mr::ASSEMBLED_Q12)) as u16
}

/// How far up the blade every player equipment record has grown this frame.
///
/// Each cooked record is matched to an Animation Studio track by character,
/// action, weapon id, and socket. Scene/table reordering therefore cannot arm
/// the wrong hand.
pub(super) fn equipment_wire_q12(
    anim: PlayerAnim,
    phase_q12: u32,
    frame_count: u16,
) -> [u16; mr::MAX_PLAYER_EQUIPMENT] {
    let mut wire = [0u16; mr::MAX_PLAYER_EQUIPMENT];
    let Some(controller) = PLAYER_CONTROLLER.get() else {
        return wire;
    };
    let action = anim.action();
    for (index, record) in EQUIPMENT.iter().enumerate().take(mr::MAX_PLAYER_EQUIPMENT) {
        let Some(appearance) = WEAPON_APPEARANCES.iter().find(|appearance| {
            appearance.character == controller.character
                && appearance.action == action
                && appearance.weapon == record.weapon
                && appearance.character_socket == record.character_socket
        }) else {
            continue;
        };
        wire[index] = wire_for_appearance(appearance, phase_q12, frame_count);
    }
    wire
}

/// This example's actor floor-shadow tuning (the `SHADOW_*` consts in
/// `runtime_config`, as the crate value struct).
/// Tuning for the projected (flattened-geometry) actor shadow.
///
/// `depth_bias` is ADDED to the actor clearance the caller already applied,
/// so the shadow sits just behind the actor's own body but still in front of
/// the floor it lands on.
#[cfg(feature = "actor-shadows-projected")]
const PROJECTED_SHADOW_TUNING: mr::ProjectedShadowTuning = mr::ProjectedShadowTuning {
    light: mr::ShadowLight::OVERHEAD,
    floor_lift: SHADOW_FLOOR_LIFT,
    depth_bias: 0,
    blend: psx_gpu::material::BlendMode::Average,
    tint: (0, 0, 0),
    max_drop: 512,
};

const SHADOW_TUNING: mr::ShadowTuning = mr::ShadowTuning {
    floor_lift: SHADOW_FLOOR_LIFT,
    depth_bias: SHADOW_DEPTH_BIAS,
    radius_scale_num: SHADOW_RADIUS_SCALE_NUM,
    radius_scale_den: SHADOW_RADIUS_SCALE_DEN,
    radius_min: SHADOW_RADIUS_MIN,
    radius_max: SHADOW_RADIUS_MAX,
};

/// Upload-queue steps the loading screen takes in one tick to upload the level
/// textures it lets go of: at 768 rows a step, 64 steps upload 768 64x64 textures.
#[cfg(feature = "cd-stream-bench")]
const UPLOADED_TEXTURE_STEPS_PER_TICK: u32 = 64;

impl Playtest {
    #[cfg(feature = "cd-stream-bench")]
    #[inline(never)]
    pub(super) fn step_persistent_model_assets(&mut self) -> bool {
        if !self.level_textures_uploaded && !self.upload_level_textures() {
            return false;
        }
        {
            let assets = persistent_assets_arena_mut();
            assets.begin(UI_PACK_START_LBA, UI_PACK_TOC, ASSETS);
            assets.pump(cd_arena(), RUNTIME_SCHEDULE.stream_pump_sectors_per_tick);
        }
        if persistent_assets_arena().ready() && !self.runtime_models_loaded {
            self.load_runtime_models();
            crate::vram_runtime::preload_arch_basalt();
            self.runtime_models_loaded = true;
        }
        self.runtime_models_loaded
    }

    /// Read the level textures only the level's materials use into the
    /// persistent asset pages, upload them all and keep their bindings, then
    /// free the pages for the persistent assets. A level without any is
    /// through in one call. Returns whether it is done.
    #[cfg(feature = "cd-stream-bench")]
    // Loading-only code: kept out of line and small, off the hot loops' cache lines.
    #[inline(never)]
    #[cfg_attr(target_arch = "mips", optimize(size))]
    fn upload_level_textures(&mut self) -> bool {
        let assets = persistent_assets_arena_mut();
        assets.begin_group(
            UI_PACK_START_LBA,
            UI_PACK_TOC,
            ASSETS,
            psx_level::asset_flags::STREAMED_GAMEPLAY_UPLOAD,
        );
        assets.pump(cd_arena(), RUNTIME_SCHEDULE.stream_pump_sectors_per_tick);
        if !persistent_assets_arena().ready() {
            return false;
        }
        if let Some(world_rt) = self.world_rt.as_mut() {
            // Upload them all in this tick: the bytes leave with the next
            // group, and the loading screen has nothing else for the GPU.
            // Bounded so a texture VRAM cannot take never holds the
            // loading screen in one tick (it retries on the next).
            // Their slots go to the top of the slot table: they are looked up
            // only when a room binds them, so the textures the frame looks up
            // keep the low slots they had when rooms uploaded their own.
            vram_arena().set_slots_from_top(true);
            let mut steps = 0;
            let mut bound = world_rt.bind_uploaded_textures();
            while !bound && steps < UPLOADED_TEXTURE_STEPS_PER_TICK {
                let _ = self.streaming_jobs.step_vram_uploads();
                steps += 1;
                bound = world_rt.bind_uploaded_textures();
            }
            vram_arena().set_slots_from_top(false);
            if !bound {
                return false;
            }
        }
        self.level_textures_uploaded = true;
        persistent_assets_arena_mut().reset_for_scene_load();
        true
    }

    pub(super) fn player_clip_duration_vblanks(
        &self,
        character: &RuntimeCharacter,
        clip: ModelClipIndex,
        video_hz: VideoHz,
        speed_q8: u16,
        frame_range: psx_level::CharacterActionFrameRange,
    ) -> Option<u32> {
        mr::player_clip_duration_vblanks(
            &self.models,
            &self.clips,
            character,
            clip,
            video_hz,
            speed_q8,
            frame_range,
        )
    }

    pub(super) fn player_action_push_speed(
        &self,
        character: &RuntimeCharacter,
        anim: PlayerAnim,
        local_tick: u32,
        video_hz: VideoHz,
    ) -> Option<i32> {
        mr::player_action_push_speed(
            &self.models,
            &self.clips,
            character,
            anim,
            local_tick,
            video_hz,
        )
    }

    // Startup-only code: reserve RAM for gameplay allocations without shrinking hot render loops.
    #[inline(never)]
    #[cfg_attr(target_arch = "mips", optimize(size))]
    pub(super) fn load_runtime_models(&mut self) {
        #[cfg(not(feature = "cd-stream-bench"))]
        mr::load_runtime_models(
            MODELS,
            MODEL_CLIPS,
            &mut self.models,
            &mut self.clips,
            &mut self.model_faces,
            &mut self.model_face_count,
            &mut self.model_parts,
            &mut self.model_part_count,
            &mut self.model_vertices,
            &mut self.model_vertex_count,
            runtime_model_asset_bytes,
            |texture_asset, atlas_bytes| {
                let slot = ensure_model_atlas_uploaded(texture_asset, atlas_bytes)?;
                self.stance_cluts
                    .upload_for_atlas(texture_asset, atlas_bytes, slot);
                Some(slot)
            },
        );
        #[cfg(feature = "cd-stream-bench")]
        self.load_streamed_runtime_models();
        assert!(
            self.models.iter().take(MODELS.len()).all(Option::is_some),
            "runtime model load dropped a cooked model"
        );
        self.sort_weapon_faces_hilt_first();
    }

    /// Decode model source blobs from the shared loading scratch, retaining
    /// only compact geometry pools and VRAM atlas slots for gameplay.
    #[cfg(feature = "cd-stream-bench")]
    // Startup-only code: reserve RAM for gameplay allocations without shrinking hot render loops.
    #[inline(never)]
    #[cfg_attr(target_arch = "mips", optimize(size))]
    fn load_streamed_runtime_models(&mut self) {
        mr::reset_runtime_model_tables(
            &mut self.models,
            &mut self.clips,
            &mut self.model_face_count,
            &mut self.model_part_count,
            &mut self.model_vertex_count,
        );
        mr::load_runtime_model_clips(MODEL_CLIPS, &mut self.clips, runtime_model_asset_bytes);

        for (index, record) in MODELS.iter().enumerate() {
            if index >= self.models.len() {
                break;
            }
            let Some(texture_asset) = record.texture_asset else {
                continue;
            };
            let stance_cluts = &mut self.stance_cluts;
            let Some(atlas_slot) = with_transient_gameplay_asset_bytes(
                texture_asset,
                AssetKind::Texture,
                |atlas_bytes| upload_model_atlas(stance_cluts, texture_asset, atlas_bytes),
            )
            .flatten() else {
                continue;
            };
            let decoded = with_transient_gameplay_asset_bytes(
                record.mesh_asset,
                AssetKind::ModelMesh,
                |mesh_bytes| {
                    RuntimeModelAsset::from_record_bytes(
                        psx_level::ModelIndex::new(index as u16),
                        record,
                        mesh_bytes,
                        atlas_slot,
                        &mut self.model_faces,
                        &mut self.model_face_count,
                        &mut self.model_parts,
                        &mut self.model_part_count,
                        &mut self.model_vertices,
                        &mut self.model_vertex_count,
                    )
                },
            )
            .flatten();
            self.models[index] = decoded;
        }
    }

    /// Drop every parsed view into the scene-lifetime gameplay asset arena.
    /// Call before handing those bytes back to the front-end UI cache.
    pub(super) fn unload_runtime_models(&mut self) {
        for model in self.models.iter_mut() {
            *model = None;
        }
        for clip in self.clips.iter_mut() {
            *clip = None;
        }
        self.model_face_count = 0;
        self.model_part_count = 0;
        self.model_vertex_count = 0;
        self.runtime_models_loaded = false;
        self.level_textures_uploaded = false;
        self.stance_cluts = StanceCluts::EMPTY;
        self.clear_actor_pose_snapshots();
    }

    /// Order every weapon model's faces along its blade, hilt first.
    ///
    /// This is what makes the materialise effect cheap: with the faces in this
    /// order, "filled up to here" is a slice of the face list, so the solid
    /// part goes through the ordinary model path in one call instead of being
    /// submitted face by face. Face order is otherwise arbitrary, since the
    /// ordering table sorts by depth.
    fn sort_weapon_faces_hilt_first(&mut self) {
        for weapon in WEAPONS {
            let Some(model_index) = weapon.model else {
                continue;
            };
            let Some(Some(model)) = self.models.get(model_index.to_usize()) else {
                continue;
            };
            let first = model.face_first as usize;
            let count = model.face_count as usize;
            let vertex_first = model.vertex_first as usize;
            if first + count > self.model_face_count {
                continue;
            }
            // Insertion sort: a weapon has fewer than a hundred faces, and the
            // guest does not need a general sort dragged in for it.
            let axis = |face: &TexturedModelRenderFace| -> i32 {
                let mut sum = 0i32;
                for corner in 0..3 {
                    let index = vertex_first + face.vertex_indices()[corner] as usize;
                    if let Some(vertex) = self.model_vertices.get(index) {
                        sum += i32::from(vertex.position.y);
                    }
                }
                sum
            };
            for i in first + 1..first + count {
                let mut j = i;
                while j > first && axis(&self.model_faces[j - 1]) > axis(&self.model_faces[j]) {
                    self.model_faces.swap(j - 1, j);
                    j -= 1;
                }
            }
        }
    }
}

/// A model's atlas and its stance palette copies, uploaded at load (a named
/// function so the load-time code is built for size, as its caller is).
#[cfg(feature = "cd-stream-bench")]
#[inline(never)]
#[cfg_attr(target_arch = "mips", optimize(size))]
fn upload_model_atlas(
    stance_cluts: &mut StanceCluts,
    texture_asset: AssetId,
    atlas_bytes: &[u8],
) -> Option<VramSlot> {
    let slot = ensure_model_atlas_uploaded(texture_asset, atlas_bytes)?;
    stance_cluts.upload_for_atlas(texture_asset, atlas_bytes, slot);
    Some(slot)
}

fn runtime_model_asset_bytes(asset_id: AssetId, kind: AssetKind) -> Option<&'static [u8]> {
    let asset = find_asset_of_kind(ASSETS, asset_id, kind)?;
    if !asset.bytes.is_empty() {
        return Some(asset.bytes);
    }
    #[cfg(feature = "cd-stream-bench")]
    {
        persistent_assets_arena().bytes_for(asset)
    }
    #[cfg(not(feature = "cd-stream-bench"))]
    {
        None
    }
}

/// Read one transient gameplay asset through the shared loading scratch and
/// consume it before the next staged read overwrites that memory.
#[cfg(feature = "cd-stream-bench")]
fn with_transient_gameplay_asset_bytes<R>(
    asset_id: AssetId,
    kind: AssetKind,
    consume: impl FnOnce(&[u8]) -> R,
) -> Option<R> {
    let asset = find_asset_of_kind(ASSETS, asset_id, kind)?;
    if !asset.bytes.is_empty() {
        return Some(consume(asset.bytes));
    }
    if asset.flags & psx_level::asset_flags::STREAMED_GAMEPLAY_TRANSIENT == 0 {
        return None;
    }
    let byte_count = asset.ram_bytes as usize;
    let scratch = font_scratch_arena();
    let stage = scratch.stage_words_mut(byte_count.div_ceil(4))?;
    let result = psx_game_runtime::cd_stream::read_chunk_blocking(
        cd_arena(),
        UI_PACK_START_LBA,
        UI_PACK_TOC,
        asset.id.0 as u32,
        stage,
    );
    if result.status != psx_game_runtime::cd_stream::ROOM_CHUNK_STATUS_OK
        || result.bytes != byte_count
    {
        return None;
    }
    Some(consume(scratch.staged_bytes(result.bytes)?))
}

/// Read UI SFX sample `index` off UI.PAK into the font/sky staging scratch
/// and hand its bytes to `consume`. Runs once per sample at boot, before the
/// first font pack, so the scratch is free; the bank then lives in SPU RAM
/// only.
#[cfg(feature = "cd-stream-bench")]
pub(super) fn with_streamed_ui_sfx_sample(index: usize, consume: &mut dyn FnMut(&[u8])) -> bool {
    let chunk = UI_SFX_PACK_FIRST_CHUNK + index as u32;
    let Some(entry) = UI_PACK_TOC
        .iter()
        .find(|entry| u32::from(entry.room.raw()) == chunk)
    else {
        return false;
    };
    let byte_count = entry.byte_size as usize;
    let scratch = font_scratch_arena();
    let Some(stage) = scratch.stage_words_mut(byte_count.div_ceil(4)) else {
        return false;
    };
    let result = psx_game_runtime::cd_stream::read_chunk_blocking(
        cd_arena(),
        UI_PACK_START_LBA,
        UI_PACK_TOC,
        chunk,
        stage,
    );
    if result.status != psx_game_runtime::cd_stream::ROOM_CHUNK_STATUS_OK
        || result.bytes != byte_count
    {
        return false;
    }
    let Some(bytes) = scratch.staged_bytes(result.bytes) else {
        return false;
    };
    consume(bytes);
    true
}

fn room_reflection_probe_slot(room: RoomIndex) -> Option<VramSlot> {
    let asset = ROOM_REFLECTION_PROBES
        .get(room.to_usize())
        .copied()
        .flatten()?;
    find_room_texture_vram_slot(asset)
}

impl Playtest {
    /// Freeze actor presentation after the simulation tick. Rendering,
    /// equipment sockets, and combat consume these values until the next tick.
    #[cfg_attr(target_arch = "mips", optimize(size))]
    pub(super) fn refresh_actor_pose_snapshots(&mut self, ctx: &Ctx) {
        let player = self.game_entities.actor_motor().position();
        self.previous_player_actor_pose = self.player_actor_pose;
        // `RuntimeCharacter` is 672 bytes and the R3000A has no data cache, so
        // every by-value hop through this path is a full-latency RAM copy. The
        // cooked record is borrowed from here down.
        self.player_actor_pose = match self.character.as_ref() {
            Some(character) => {
                // The vitality Attack Speed lane was the only thing that made
                // the presentation character differ from the cooked one, and
                // the resolver reads exactly two speeds because of it. Hand it
                // those two numbers instead of a retuned copy of the record.
                let blend = self.player_anim_blend(ctx.sim_tick);
                // Stride does not use a start-up action. Its disposable
                // project binds the short walking cycle in that spare slot.
                #[cfg(feature = "aletha-stride")]
                let blend = blend.map(|mut fade| {
                    if fade.from == PlayerAnim::Walk && self.stride.walk_weight >= 2048 {
                        fade.from = PlayerAnim::WalkWindup;
                    }
                    fade
                });
                let modifiers = self.vitality_modifiers();
                let speeds = mr::PlayerActionSpeeds {
                    action_q8: live_action_speed_q8(modifiers, character, self.body.state),
                    blend_q8: blend.map_or(0, |blend| {
                        live_action_speed_q8(modifiers, character, blend.from)
                    }),
                };
                let clip_local = character.clip_for(self.body.state);
                #[cfg(feature = "aletha-stride")]
                let clip_local =
                    if self.body.state == PlayerAnim::Walk && self.stride.walk_weight == 4096 {
                        character
                            .action_clip(CharacterAnimationAction::WalkWindup)
                            .unwrap_or(clip_local)
                    } else {
                        clip_local
                    };
                // The clip's first-frame root is constant for the clip, and
                // sampling it was a whole pose decode per tick. Last tick's
                // snapshot already carries it; reuse it while the same clip of
                // the same model is playing. A clip or model change simply
                // misses and the resolver samples once.
                let cached_clip_first_root_xz = self
                    .previous_player_actor_pose
                    .as_ref()
                    .filter(|previous| {
                        previous.clip_local() == clip_local
                            && previous.model().index == character.model
                    })
                    .and_then(|previous| previous.clip_first_root_xz());
                // Distance advances only on a successful step. On release
                // it holds the final contact, including its fractional key.
                #[cfg(feature = "aletha-stride")]
                let outgoing = blend.and_then(|fade| {
                    matches!(
                        fade.from,
                        PlayerAnim::Walk | PlayerAnim::WalkWindup | PlayerAnim::Run
                    )
                    .then_some(self.stride.phase as u16)
                });
                #[cfg(not(feature = "aletha-stride"))]
                let outgoing = None;
                mr::resolve_player_actor_pose_with_cycle(
                    model_tables(),
                    character,
                    &self.models,
                    &self.clips,
                    player.x,
                    player.y,
                    player.z,
                    self.game_entities.actor_motor().yaw(),
                    self.body.state.action(),
                    clip_local,
                    self.body.start,
                    blend,
                    speeds,
                    cached_clip_first_root_xz,
                    ctx.sim_tick,
                    ctx.video_hz,
                    outgoing,
                )
            }
            None => None,
        };

        // These two clips are authored in place with a constant floor anchor.
        // Retain sub-frame distance through pose sampling instead of rounding
        // the stride to an integer simulation tick and back to a clip phase.
        #[cfg(feature = "aletha-stride")]
        if matches!(self.body.state, PlayerAnim::Walk | PlayerAnim::Run) {
            if let Some(player) = self.player_actor_pose.as_mut() {
                player.set_cycle_q12(self.stride.phase as u16);
                if self.body.state == PlayerAnim::Walk
                    && (1..4096).contains(&self.stride.walk_weight)
                {
                    if let Some(walk) = self
                        .character
                        .as_ref()
                        .and_then(|c| {
                            c.action_clip(CharacterAnimationAction::WalkWindup)
                                .to_option()
                        })
                        .and_then(|clip| player.model().clip(&self.clips, clip))
                    {
                        player.set_joint_layer(
                            walk,
                            player.pose().phase_q12(),
                            u32::MAX,
                            4096 - self.stride.walk_weight,
                        );
                    }
                }
            }
        }

        // Keep Aletha's authored legs running while the cannon plays its own
        // upper-body shot. This retained pose also owns muzzle/hurtbox sampling.
        if self.ranged_ready.firing(ctx.sim_tick.as_u32())
            && self.body.state != PlayerAnim::RangedAttack
        {
            if let (Some(c), Some(pose)) =
                (self.character.as_ref(), self.player_actor_pose.as_ref())
            {
                // The upper body is read off her skeleton, as every
                // fighter's is (fighter_anim::BodyJointMasks).
                let upper_body = pose.model().body_masks.upper_body;
                if upper_body != 0 {
                    if let Some(fire) = c
                        .action_clip(CharacterAnimationAction::RangedAttack)
                        .to_option()
                        .and_then(|clip| pose.model().clip(&self.clips, clip))
                    {
                        let phase = mr::animation_phase_at_tick_q12(
                            fire,
                            ctx.sim_tick
                                .as_u32()
                                .saturating_sub(self.ranged_ready.fire_started),
                            ctx.video_hz,
                            false,
                            self.player_action_speed_q8(&c, PlayerAnim::RangedAttack),
                            c.action_frame_range(CharacterAnimationAction::RangedAttack),
                        );
                        if let Some(player) = self.player_actor_pose.as_mut() {
                            player.set_joint_layer(fire, phase, upper_body, 0);
                        }
                    }
                }
            }
        }

        #[cfg(feature = "aletha-stride")]
        self.articulate(ctx.sim_tick);

        // Retain the grip through the first few ticks of letting go.
        if self.hook_attached.is_some()
            || (self.fall_from_arch
                && self.body.state == PlayerAnim::Fall
                && ctx.sim_tick.as_u32().wrapping_sub(self.body.start.as_u32()) < 12)
        {
            self.player_actor_pose = self
                .player_actor_pose
                .map(|pose| self.arch_player_pose(pose, ctx.sim_tick));
        }

        // Where rendering samples the phase is where it is worth measuring:
        // this is the number that says which cooked frame is on screen.
        if let Some(pose) = self.player_actor_pose.as_ref() {
            #[cfg(feature = "aletha-motion")]
            self.player_dash_assembly.observe_quickstep(pose);
            #[cfg(all(feature = "camera-pose-log", feature = "aletha-stride"))]
            if let Some(fade) = pose.pose().blends().crossfade {
                let body = pose.pose();
                if let (Some(left), Some(right)) = (
                    body.joint_world_point(3, [162, -1754, 17]),
                    body.joint_world_point(6, [-162, -1754, 17]),
                ) {
                    crate::debug_runtime::debug_log_transfer([
                        ctx.sim_tick.as_u32() as i32,
                        self.body.state.action().to_index() as i32,
                        i32::from(fade.alpha_q12),
                        self.stride.phase as i32,
                        left.z - player.z,
                        right.z - player.z,
                    ]);
                }
            }
            #[cfg(all(feature = "camera-pose-log", feature = "aletha-motion"))]
            if matches!(self.body.state, PlayerAnim::Walk | PlayerAnim::Run) {
                // Bind vertices 58 and 80 of aletha-cleft after the grid cook.
                let body = pose.pose();
                if let (Some(left), Some(right)) = (
                    body.joint_world_point(3, [162, -1754, 17]),
                    body.joint_world_point(6, [-162, -1754, 17]),
                ) {
                    crate::debug_runtime::debug_log_stride([
                        ctx.sim_tick.as_u32() as i32,
                        i32::from(self.body.state == PlayerAnim::Run),
                        body.phase_q12() as i32,
                        player.x,
                        player.y,
                        player.z,
                        left.x,
                        left.y,
                        left.z,
                        right.x,
                        right.y,
                        right.z,
                    ]);
                }
            }
            #[cfg(not(feature = "aletha-motion"))]
            self.player_dash_assembly.observe(pose);
            if let Some(character) = self.character.as_ref() {
                self.player_scarf.tick(
                    model_tables(),
                    pose,
                    player_phase_height(character),
                    player.y,
                    ctx.video_hz,
                );
            }
            if pose.action() == CharacterAnimationAction::Intro
                && self.opening.take_punch(pose.pose().phase_q12())
            {
                self.player_dash_assembly.burst(ctx.sim_tick);
            }
            telemetry::counter(
                telemetry::counter::PLAYER_ANIM_PHASE_Q12,
                pose.pose().phase_q12(),
            );
        }

        self.player_swing_sound();
        self.update_entity_animation(ctx);
        let mut overrides =
            psx_engine::FixedScratch::<ModelInstancePoseOverride, MAX_GAME_ENTITIES>::new();
        self.game_entity_pose_overrides(&mut overrides);
        let overrides = overrides.as_slice();
        let elapsed_tick = self.gameplay_tick(ctx.sim_tick);
        let count = MODEL_INSTANCES.len().min(self.instance_actor_poses.len());
        let world_resident = self.world_rt.is_some();
        // Present instances only: an away fighter's has no pose (cleared when
        // it went away, `set_present_instances`).
        let present = self.present_instances;
        for &(index, owner) in present.entries() {
            let index = usize::from(index);
            if index >= count {
                break;
            }
            let owner = GAME_ENTITIES
                .get(usize::from(owner))
                .map(|record| (usize::from(owner), record));
            // A fighter's pose carries its hitboxes and hurtboxes. Contact
            // must not depend on whether the camera sees it (a camera pushed
            // into a wall culls an enemy standing next to the player), so an
            // engaged entity keeps its pose whatever the visibility mask says.
            // So does one set against a rival, before it has noticed it: the
            // rival's swings and bolts land on that pose.
            let fighting = owner.is_some_and(|(entity, _)| {
                self.game_entities.rival(entity).is_some()
                    || !matches!(
                        self.game_entities.state(entity),
                        psx_game_runtime::entities::GameEntityState::Idle
                            | psx_game_runtime::entities::GameEntityState::Patrol
                            | psx_game_runtime::entities::GameEntityState::Dead
                    )
            });
            let corpse_gone = owner.is_some_and(|(entity, record)| {
                if record.flags & psx_level::game_entity_flags::ENABLED == 0 {
                    return true;
                }
                if self.game_entities.state(entity)
                    != psx_game_runtime::entities::GameEntityState::Dead
                {
                    return false;
                }
                self.models
                    .get(MODEL_INSTANCES[index].model.to_usize())
                    .copied()
                    .flatten()
                    .and_then(|model| {
                        model.clip(&self.clips, psx_level::ModelClipIndex(record.death_clip))
                    })
                    .and_then(|animation| {
                        enemy_death_dissolve(&self.game_entities, index, animation, ctx.video_hz)
                    })
                    .is_some_and(|effect| effect.finished())
            });
            let visible = self.instance_visible_mask & (1u16 << index) != 0;
            if !actor_pose_needed(corpse_gone, fighting, world_resident, visible) {
                self.instance_actor_poses[index] = None;
                self.previous_instance_actor_poses[index] = None;
                continue;
            }
            self.previous_instance_actor_poses[index] = self.instance_actor_poses[index];
            self.instance_actor_poses[index] = mr::resolve_instance_actor_pose(
                model_tables(),
                &self.models,
                &self.clips,
                overrides,
                index,
                elapsed_tick,
                ctx.video_hz,
            );
            // Moving through an attack, the gait plays on the legs read off
            // the entity's own skeleton (fighter_anim::BodyJointMasks).
            if let (Some(pose), Some((entity, _))) =
                (self.instance_actor_poses[index].as_mut(), owner)
            {
                mr::add_entity_legs_layer(
                    pose,
                    self.game_entities.animation(entity).legs,
                    &self.clips,
                    ctx.video_hz,
                );
            }
            #[cfg(feature = "aletha-stride")]
            if let Some((entity, _)) = owner {
                self.articulate_enemy(index, entity, ctx.sim_tick);
            }
            self.enemy_swing_sound(index);
        }
        self.instance_actor_poses[count..].fill(None);
        self.previous_instance_actor_poses[count..].fill(None);
    }

    pub(super) fn clear_actor_pose_snapshots(&mut self) {
        self.player_actor_pose = None;
        self.player_dash_assembly = mr::PlayerDashAssembly::new();
        self.player_scarf = mr::PlayerScarf::new();
        self.previous_player_actor_pose = None;
        self.previous_instance_actor_poses.fill(None);
        for pose in self.instance_actor_poses.iter_mut() {
            *pose = None;
        }
    }
}

/// Draw the player's animated model through the crate policy.
pub(super) fn draw_player(
    current_room: RoomIndex,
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
    phase_assembly: Option<mr::ModelPhaseAssembly>,
    dash_assembly: &mut mr::PlayerDashAssembly,
    stance_clut: Option<(AssetId, u16)>,
    stance_tint: Option<mr::LitTintBias>,
    triangles: &mut PrimitivePacketArena<'_>,
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) -> PlayerModelDrawStats {
    let phase_assembly = phase_assembly.filter(|_| {
        matches!(
            dash_assembly.visual(elapsed_tick),
            mr::DashWireVisual::Solid
        )
    });
    let finish = phase_assembly.filter(|effect| effect.is_assembled());
    let first_slot = triangles.used_slots();
    let mut stats = mr::draw_player_from_pose::<
        MODEL_VERTEX_CAP,
        JOINT_CAP,
        OT_DEPTH,
        MODEL_BOUNDS_CULLING_ENABLED,
        MODEL_PROFILE_ENABLED,
    >(
        model_tables(),
        MODEL_DRAW_KNOBS,
        model_scratch_arena(),
        character,
        player_pose,
        model_faces,
        model_parts,
        model_vertices,
        elapsed_tick,
        video_hz,
        camera,
        options,
        lighting,
        room_reflection_probe_slot(current_room),
        &mut |asset| {
            // The covering texture is drawn through its stance palette copy.
            let mut slot = model_texture_slot(asset)?;
            if let Some((_, clut_word)) = stance_clut.filter(|(texture, _)| *texture == asset) {
                slot.clut_word = clut_word;
            }
            Some(slot)
        },
        phase_assembly.filter(|effect| !effect.is_assembled()),
        Some(dash_assembly),
        stance_tint,
        triangles,
        world,
    );
    if let Some(finish) = finish {
        // SAFETY: the solid body submit above emits only TriTextured packets.
        // Dash line phases are excluded, and equipment has not been submitted.
        let _ = unsafe { finish.apply_finish_to_model_packets(triangles, first_slot) };
    }
    stats.stats.submitted_triangles =
        stats
            .stats
            .submitted_triangles
            .saturating_add(dash_assembly.draw_departure(
                elapsed_tick,
                *camera,
                options,
                triangles,
                world,
            ));
    stats
}

/// Draw non-player equipment riding its bound model instances (the
/// per-room enemy weapon pass) through the crate policy.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_instance_equipment(
    entities: &RuntimeGameEntities,
    current_room: RoomIndex,
    instance_poses: &[Option<InstanceActorPoseSnapshot>; MAX_MODEL_INSTANCES],
    max_draws: usize,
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
    triangles: &mut (impl PrimitiveSink<TriTextured> + PrimitiveSink<psx_gpu::prim::LineMono>),
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) -> EquipmentDrawStats {
    let mut out = EquipmentDrawStats::default();
    let mut remaining = max_draws.min(MODEL_DRAW_KNOBS.max_equipment_draws);
    let instance_equipment_skin = horizon_skin();
    // By reference: `.copied().flatten()` moved every slot's whole
    // `Option<InstanceActorPoseSnapshot>` (and, once PGO stopped inlining the
    // iterator, through compiler-builtins' memmove) just to read it.
    for pose in instance_poses.iter().flatten() {
        if remaining == 0 {
            break;
        }
        let mut knobs = MODEL_DRAW_KNOBS;
        knobs.max_equipment_draws = remaining;
        knobs.instance_equipment_skin = instance_equipment_skin;
        if let Some(entity) = u16::try_from(pose.instance_index())
            .ok()
            .and_then(game_entity_for_instance)
            .filter(|&entity| entities.crit_armed(entity))
        {
            // The blade of a fighter with an armed crit pulses in its stance colour.
            let zenith = entities.stance(entity) == VitalityChannelId::Two;
            knobs.instance_equipment_skin = Some(mr::EquipmentMaterializationSkin::opaque(
                COMBAT_FEEDBACK.armed_glow_rgb(zenith, elapsed_tick.as_u32()),
            ));
        }
        let stats = mr::draw_instance_equipment_from_pose::<
            MAX_RUNTIME_MODELS,
            MAX_RUNTIME_MODEL_CLIPS,
            MODEL_VERTEX_CAP,
            JOINT_CAP,
            OT_DEPTH,
            MODEL_PROFILE_ENABLED,
        >(
            model_tables(),
            knobs,
            model_scratch_arena(),
            current_room,
            pose,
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
        );
        mr::accumulate_equipment_draw_stats(&mut out, stats);
        remaining = remaining.saturating_sub(stats.draws as usize);
        if stats.stats.primitive_overflow || stats.stats.command_overflow {
            break;
        }
    }
    out
}

/// Draw the player's attached equipment through the crate policy.
pub(super) fn draw_player_equipment(
    anim: PlayerAnim,
    wire_q12: [u16; mr::MAX_PLAYER_EQUIPMENT],
    armed_glow: Option<(u8, u8, u8)>,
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
    triangles: &mut (impl PrimitiveSink<TriTextured>
              + PrimitiveSink<psx_gpu::prim::LineMono>
              + PrimitiveSink<psx_gpu::prim::QuadGouraudBlended>),
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) -> EquipmentDrawStats {
    let mut knobs = MODEL_DRAW_KNOBS;
    knobs.equipment_wire_q12 = wire_q12;
    knobs.equipment_materialization_skins = equipment_materialization_skins(anim);
    if let Some(glow) = armed_glow {
        // An armed crit shows the weapon, whatever the action's beat, in the
        // pulsing glow colour.
        knobs.equipment_wire_q12 = [mr::ASSEMBLED_Q12; mr::MAX_PLAYER_EQUIPMENT];
        knobs.equipment_materialization_skins =
            [Some(mr::EquipmentMaterializationSkin::opaque(glow)); mr::MAX_PLAYER_EQUIPMENT];
    }
    knobs.equipment_materialization = true;
    let mut out = mr::draw_player_equipment_from_pose::<
        MAX_RUNTIME_MODELS,
        MAX_RUNTIME_MODEL_CLIPS,
        MODEL_VERTEX_CAP,
        JOINT_CAP,
        OT_DEPTH,
        MODEL_PROFILE_ENABLED,
    >(
        model_tables(),
        knobs,
        model_scratch_arena(),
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
    );
    if let Some(controller) = PLAYER_CONTROLLER.get() {
        let trail = mr::draw_player_weapon_trails_from_pose::<MAX_RUNTIME_MODELS, OT_DEPTH>(
            model_tables(),
            WEAPON_APPEARANCES,
            controller.character,
            anim.action(),
            wire_q12,
            player_pose,
            models,
            model_parts,
            model_vertices,
            camera,
            options,
            triangles,
            world,
        );
        out.stats.submitted_triangles = out
            .stats
            .submitted_triangles
            .saturating_add(trail.submitted_triangles);
        out.stats.culled_triangles = out
            .stats
            .culled_triangles
            .saturating_add(trail.culled_triangles);
        out.stats.dropped_triangles = out
            .stats
            .dropped_triangles
            .saturating_add(trail.dropped_triangles);
        out.stats.primitive_overflow |= trail.primitive_overflow;
        out.stats.command_overflow |= trail.command_overflow;
    }
    out
}

/// One dissolving corpse at a time keeps its posed vertices here (about
/// 3.7 KB); a second corpse dissolving at the same time takes the slower,
/// per-frame path.
fn death_capture() -> &'static mut mr::ModelDeathCapture<MODEL_VERTEX_CAP> {
    static mut CAPTURE: mr::ModelDeathCapture<MODEL_VERTEX_CAP> = mr::ModelDeathCapture::new();
    // SAFETY: the model draw pass runs on the one guest thread and holds the
    // reference only for one instance draw.
    unsafe { &mut *core::ptr::addr_of_mut!(CAPTURE) }
}

/// The entity timer keeps running offscreen, so culled corpses cannot restart.
#[inline(never)]
fn enemy_death_dissolve(
    entities: &RuntimeGameEntities,
    instance: usize,
    animation: Animation<'static>,
    video_hz: VideoHz,
) -> Option<mr::ModelDeathDissolve> {
    let index = GAME_ENTITIES
        .iter()
        .position(|r| usize::from(r.model_instance) == instance)?;
    if entities.state(index) != psx_game_runtime::entities::GameEntityState::Dead {
        return None;
    }
    mr::ModelDeathDissolve::after_death(
        entities
            .clip_for_state(GAME_ENTITIES.as_slice(), index)
            .phase_ticks,
        animation.frame_count(),
        animation.sample_rate_hz(),
        video_hz,
    )
}

/// Animate + draw the placed model instances of `current_room` through
/// the crate policy.
pub(super) fn draw_model_instances(
    current_room: RoomIndex,
    entities: &RuntimeGameEntities,
    stance_cluts: &StanceCluts,
    instance_poses: &[Option<InstanceActorPoseSnapshot>; MAX_MODEL_INSTANCES],
    elapsed_tick: SimTick,
    video_hz: VideoHz,
    camera: &WorldCamera,
    options: WorldSurfaceOptions,
    lighting: &RuntimeRoomLighting<'_>,
    model_faces: &[TexturedModelRenderFace],
    model_parts: &[ModelPart],
    model_vertices: &[ModelVertex],
    triangles: &mut PrimitivePacketArena<'_>,
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) -> ModelInstanceDrawStats {
    let mut out = ModelInstanceDrawStats::default();
    // Nobody parried lately: no instance looks its entity up.
    let any_flash = entities.any_flash() || entities.any_crit_armed();
    for pose in instance_poses
        .iter()
        .take(MODEL_DRAW_KNOBS.max_model_instances)
        .flatten()
    {
        // An enemy wears its guard: the accents of its atlas are drawn
        // through the palette copy of its current stance.
        let pose = &stance_cluts.enemy_pose(entities, *pose);
        let first_slot = triangles.used_slots();
        let stats = mr::draw_model_instance_from_pose::<
            MODEL_VERTEX_CAP,
            JOINT_CAP,
            OT_DEPTH,
            MODEL_BOUNDS_CULLING_ENABLED,
            MODEL_PROFILE_ENABLED,
        >(
            model_tables(),
            MODEL_DRAW_KNOBS,
            model_scratch_arena(),
            current_room,
            pose,
            enemy_death_dissolve(
                entities,
                pose.instance_index(),
                pose.pose().animation(),
                video_hz,
            ),
            Some(death_capture()),
            elapsed_tick,
            video_hz,
            camera,
            options,
            lighting,
            room_reflection_probe_slot(current_room),
            model_faces,
            model_parts,
            model_vertices,
            &mut model_texture_slot,
            enemy_flash_tint(entities, pose, any_flash, elapsed_tick.as_u32()),
            triangles,
            world,
        );
        // Resolve/project the tell only after the ordinary instance draw
        // survived room and bounds rejection. Static props still stop
        // at the cheap owner lookup; only an actively swapping enemy pays the
        // two endpoint projections and packet post-pass.
        if triangles.used_slots() > first_slot {
            if let Some(sweep) = enemy_stance_tint_sweep(entities, pose, camera) {
                // SAFETY: an instance body submit emits only TriTextured
                // packets in this immediate arena range. Enemy equipment is
                // a later pass.
                let _ = unsafe { sweep.apply_to_model_packets(triangles, first_slot) };
            }
        }
        accumulate_model_instance_draw_stats(&mut out, stats);
        if stats.stats.primitive_overflow || stats.stats.command_overflow {
            break;
        }
    }
    out
}

/// Draw the floor shadow decal under every placed model instance.
pub(super) fn draw_model_instance_shadows(
    current_room: RoomIndex,
    camera: &WorldCamera,
    options: WorldSurfaceOptions,
    material: TextureMaterial,
    models: &[Option<RuntimeModelAsset>; MAX_RUNTIME_MODELS],
    pose_overrides: &[ModelInstancePoseOverride],
    instance_poses: &[Option<InstanceActorPoseSnapshot>; MAX_MODEL_INSTANCES],
    // psx-numeric-allow-next-line: one bit per model instance; the width IS the instance capacity
    visible_instance_mask: u64,
    triangles: &mut (impl PrimitiveSink<TriTextured> + PrimitiveSink<psx_gpu::prim::LineMono>),
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) {
    mr::draw_model_instance_shadows(
        model_tables(),
        MODEL_DRAW_KNOBS,
        SHADOW_TUNING,
        current_room,
        camera,
        options,
        material,
        models,
        pose_overrides,
        visible_instance_mask
            & instance_poses
                .iter()
                .enumerate()
                .fold(0, |mask, (i, pose)| {
                    if pose.is_some() {
                        mask | (1 << i)
                    } else {
                        mask
                    }
                }),
        triangles,
        world,
    );
}

/// Draw one actor's circular floor shadow decal.
pub(super) fn draw_actor_shadow(
    x: i32,
    floor_y: i32,
    z: i32,
    radius: i32,
    camera: &WorldCamera,
    options: WorldSurfaceOptions,
    material: TextureMaterial,
    triangles: &mut (impl PrimitiveSink<TriTextured> + PrimitiveSink<psx_gpu::prim::LineMono>),
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) {
    mr::draw_actor_shadow(
        SHADOW_TUNING,
        x,
        floor_y,
        z,
        radius,
        camera,
        options,
        material,
        triangles,
        world,
    );
}

/// Draw a 64x64 gameplay decal from the shared effects page without borrowing
/// the actor-shadow material policy.
pub(super) fn draw_ground_decal(
    x: i32,
    floor_y: i32,
    z: i32,
    radius: i32,
    uv_origin: (u8, u8),
    camera: &WorldCamera,
    options: WorldSurfaceOptions,
    material: TextureMaterial,
    triangles: &mut (impl PrimitiveSink<TriTextured> + PrimitiveSink<psx_gpu::prim::LineMono>),
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) {
    mr::draw_ground_decal(
        x,
        floor_y,
        z,
        radius,
        SHADOW_FLOOR_LIFT,
        SHADOW_DEPTH_BIAS,
        uv_origin,
        camera,
        options,
        material,
        triangles,
        world,
    );
}

/// Shadow decal radius for an actor's collision radius.
pub(super) fn actor_shadow_radius(base_radius: i32) -> i32 {
    mr::actor_shadow_radius(SHADOW_TUNING, base_radius)
}

/// Draw the player's own geometry flattened onto the floor plane.
#[cfg(feature = "actor-shadows-projected")]
pub(super) fn draw_player_projected_shadow(
    player_pose: &PlayerActorPoseSnapshot,
    floor_y: i32,
    camera: &WorldCamera,
    options: WorldSurfaceOptions,
    model_faces: &[TexturedModelRenderFace],
    model_parts: &[ModelPart],
    model_vertices: &[ModelVertex],
    triangles: &mut (impl PrimitiveSink<TriTextured> + PrimitiveSink<psx_gpu::prim::LineMono>),
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) {
    let runtime_model = player_pose.model();
    mr::draw_actor_projected_shadow(
        PROJECTED_SHADOW_TUNING,
        model_scratch_arena(),
        runtime_model,
        player_pose.pose(),
        floor_y,
        runtime_model.material,
        camera,
        options,
        model_faces,
        model_parts,
        model_vertices,
        triangles,
        world,
    );
}

/// Draw the placed model instances of `current_room` flattened onto their
/// floor planes.
#[cfg(feature = "actor-shadows-projected")]
pub(super) fn draw_model_instance_projected_shadows(
    current_room: RoomIndex,
    instance_poses: &[Option<InstanceActorPoseSnapshot>; MAX_MODEL_INSTANCES],
    camera: &WorldCamera,
    options: WorldSurfaceOptions,
    // psx-numeric-allow-next-line: one bit per model instance; the width IS the instance capacity
    visible_instance_mask: u64,
    model_faces: &[TexturedModelRenderFace],
    model_parts: &[ModelPart],
    model_vertices: &[ModelVertex],
    triangles: &mut (impl PrimitiveSink<TriTextured> + PrimitiveSink<psx_gpu::prim::LineMono>),
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) {
    mr::draw_model_instance_projected_shadows(
        model_tables(),
        MODEL_DRAW_KNOBS,
        PROJECTED_SHADOW_TUNING,
        model_scratch_arena(),
        current_room,
        instance_poses,
        camera,
        options,
        visible_instance_mask,
        model_faces,
        model_parts,
        model_vertices,
        triangles,
        world,
    );
}

#[cfg(test)]
mod appearance_tests {
    use super::*;
    #[test]
    fn a_continuing_track_starts_solid_and_dissolves_only_at_recovery() {
        let track = psx_level::WeaponAppearanceRecord {
            character: psx_level::CharacterIndex::ZERO,
            action: psx_level::CharacterAnimationAction::LightAttack,
            weapon: psx_level::WeaponIndex::ZERO,
            character_socket: "right_hand_grip",
            fully_visible_frame: 0,
            hidden_frame: 50,
            transition_frames: 6,
            trail_start_frame: 16,
            trail_end_frame: 23,
            trail_history_frames: 5,
            trail_segments: 4,
            trail_blend_mode: 1,
            trail_root_color: [96, 20, 8],
            trail_tip_color: [255, 176, 64],
            flags: 1,
        };
        assert_eq!(wire_for_appearance(&track, 0, 61), mr::ASSEMBLED_Q12);
        assert_eq!(wire_for_appearance(&track, 28 << 12, 61), mr::ASSEMBLED_Q12);
        assert_eq!(wire_for_appearance(&track, 44 << 12, 61), mr::ASSEMBLED_Q12);
        assert_eq!(
            wire_for_appearance(&track, 47 << 12, 61),
            mr::ASSEMBLED_Q12 / 2
        );
        assert_eq!(wire_for_appearance(&track, 50 << 12, 61), 0);
        let opener = psx_level::WeaponAppearanceRecord {
            fully_visible_frame: 12,
            hidden_frame: 48,
            ..track
        };
        assert_eq!(wire_for_appearance(&opener, 0, 61), 0);
        assert_eq!(
            wire_for_appearance(&opener, 9 << 12, 61),
            mr::ASSEMBLED_Q12 / 2
        );
        assert_eq!(
            wire_for_appearance(&opener, 34 << 12, 61),
            mr::ASSEMBLED_Q12
        );
    }
}

#[cfg(test)]
mod stance_colour_tests {
    use super::*;

    /// PS1 texture modulation: 128 is unity, clamped to 8 bits.
    fn lit(entry: u16, tint: (u8, u8, u8)) -> [i32; 3] {
        let [r, g, b] = bgr555(entry).map(|channel| channel * 8);
        [
            (r * i32::from(tint.0) / 128).min(255),
            (g * i32::from(tint.1) / 128).min(255),
            (b * i32::from(tint.2) / 128).min(255),
        ]
    }

    /// The crystal's blue-grey ramp (generated base 28,36,46 to noise
    /// 180,200,216), as the covering texture's palette holds it.
    fn crystal_ramp() -> [u16; 8] {
        core::array::from_fn(|i| {
            let i = i as i32;
            pack_bgr555([
                (28 + (180 - 28) * i / 7) >> 3,
                (36 + (200 - 36) * i / 7) >> 3,
                (46 + (216 - 46) * i / 7) >> 3,
            ])
        })
    }

    fn stance_lit(stance: VitalityChannelId, room_tint: (u8, u8, u8)) -> [[i32; 3]; 8] {
        let mut palette = crystal_ramp();
        player_stance_palette(&mut palette, stance_texture_rgb(stance));
        let material =
            player_stance_lit_tint(stance).apply(TextureMaterial::opaque(0, 0, room_tint));
        palette.map(|entry| lit(entry, material.tint()))
    }

    // The crystal's own tint (116,132,152) at reflection strength 232, under
    // the green arena light and under neutral light.
    const GREEN_ARENA: (u8, u8, u8) = (52, 118, 86);
    const NEUTRAL: (u8, u8, u8) = (105, 120, 138);

    #[test]
    fn horizon_reads_red_not_brown_in_green_and_neutral_light() {
        for room in [GREEN_ARENA, NEUTRAL] {
            // The upper half of the ramp is what the body mostly shows.
            for [r, g, b] in &stance_lit(VitalityChannelId::One, room)[4..] {
                assert!(*r >= 150, "{room:?}: dark red reads brown ({r},{g},{b})");
                assert!(
                    *r >= 3 * g && *r >= 3 * b,
                    "{room:?}: not red ({r},{g},{b})"
                );
            }
        }
    }

    #[test]
    fn zenith_stays_teal() {
        for room in [GREEN_ARENA, NEUTRAL] {
            for [r, g, b] in &stance_lit(VitalityChannelId::Two, room)[4..] {
                assert!(*g > 2 * r && *b > 2 * r, "{room:?}: not teal ({r},{g},{b})");
            }
        }
    }
}

/// Whether a model instance's pose is resolved this tick: never for a corpse
/// that has dissolved; always for an engaged fighter, whose hitboxes and
/// hurtboxes need it; otherwise only when it is drawn (or there is no world
/// to cull against).
fn actor_pose_needed(
    corpse_gone: bool,
    fighting: bool,
    world_resident: bool,
    visible: bool,
) -> bool {
    !corpse_gone && (fighting || !world_resident || visible)
}

#[cfg(test)]
mod actor_pose_tests {
    use super::actor_pose_needed;

    #[test]
    fn an_engaged_fighter_keeps_its_pose_when_the_camera_cannot_see_it() {
        // The grid-cave seed 2 stall: the camera in a wall, the enemy culled,
        // every swing on both sides a miss for lack of a pose.
        assert!(actor_pose_needed(false, true, true, false));
        // Drawn instances and world-less scenes as before.
        assert!(actor_pose_needed(false, false, true, true));
        assert!(actor_pose_needed(false, false, false, false));
        // A culled prop or idle actor is still skipped; a dissolved corpse always.
        assert!(!actor_pose_needed(false, false, true, false));
        assert!(!actor_pose_needed(true, true, true, true));
    }
}
