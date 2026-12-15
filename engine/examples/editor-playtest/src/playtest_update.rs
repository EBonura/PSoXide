use super::*;

/// Borrow the initialized prefix of a `MaybeUninit` scratch array.
///
/// # Safety
///
/// Every element below `len` must have been initialized as `T`.
unsafe fn initialized_prefix<T>(values: &[core::mem::MaybeUninit<T>], len: usize) -> &[T] {
    debug_assert!(len <= values.len());
    // SAFETY: guaranteed by the caller; MaybeUninit<T> has T's layout.
    unsafe { core::slice::from_raw_parts(values.as_ptr().cast::<T>(), len) }
}

/// No owner: a model instance no game entity drives.
const NO_OWNER: u8 = u8::MAX;

/// The model instances the frame works on, in index order, each with the game
/// entity that owns it ([`NO_OWNER`] for a prop): every instance but the away
/// fighters'. Rebuilt only when the away set changes, so the per-tick and
/// per-draw instance loops never meet an away fighter (away is frozen: no
/// bounds, no sight test, no pose, no blocker).
#[derive(Clone, Copy)]
pub(super) struct PresentInstances {
    entries: [(u8, u8); MAX_MODEL_INSTANCES],
    len: u8,
    // psx-numeric-allow-next-line: one bit per game entity, the away mask's width
    away: u64,
}

impl PresentInstances {
    /// The present instances and their owners.
    pub(super) fn entries(&self) -> &[(u8, u8)] {
        &self.entries[..usize::from(self.len)]
    }

    /// Every instance not owned by a fighter in `away`.
    // psx-numeric-allow-next-line: one bit per game entity, the away mask's width
    fn build(away: u64) -> Self {
        let mut present = Self {
            entries: [(0, NO_OWNER); MAX_MODEL_INSTANCES],
            len: 0,
            away,
        };
        let count = MODEL_INSTANCES.len().min(MAX_MODEL_INSTANCES);
        for index in 0..count {
            let owner = game_entity_for_instance(index as u16);
            // psx-numeric-allow-next-line: one bit per entity or fighter, the mask width is the record cap (64); bit ops only
            if owner.is_some_and(|entity| entity < 64 && away & (1u64 << entity) != 0) {
                continue;
            }
            let owner = owner.map_or(NO_OWNER, |entity| {
                entity.min(usize::from(NO_OWNER - 1)) as u8
            });
            present.entries[usize::from(present.len)] = (index as u8, owner);
            present.len += 1;
        }
        present
    }
}

/// One fighter's last away test: the position and resident set it was asked
/// for, and the answer. All zero (the scene's zeroed BSS) is unknown.
#[derive(Clone, Copy, Default)]
pub(super) struct FighterRoomMemo {
    position: [i32; 3],
    epoch: u32,
    known: bool,
    away: bool,
}

/// Movement noise is independent of the audio mix/volume. Blocked movement
/// and idle animations are silent. Sprinting/dodging carries farther.
fn player_noise_radius(moved: bool, animation: PlayerAnim, height: i32) -> i32 {
    let loud = matches!(
        animation,
        PlayerAnim::Run
            | PlayerAnim::RunWindup
            | PlayerAnim::RunWinddown
            | PlayerAnim::RunWinddownAlt
            | PlayerAnim::Roll
            | PlayerAnim::Quickstep
            | PlayerAnim::DashLeft
            | PlayerAnim::DashRight
    );
    psx_game_runtime::entities::movement_noise(moved, loud, height)
}

fn enemy_idle_cue_due(now: u32, delta_ticks: u16, index: usize) -> bool {
    // A short servo vocal every six seconds, staggered between actors. Edge
    // detection supports both the 30 Hz and 60 Hz NPC update cadences.
    let phase = now.wrapping_add((index as u32).wrapping_mul(71));
    phase / 360 != phase.saturating_sub(u32::from(delta_ticks)) / 360
}

impl Playtest {
    /// Whether the player at `listener` hears entity `index`: it is in her
    /// room and within twice its aggro radius.
    pub(super) fn entity_audible(&self, index: usize, listener: [i32; 3]) -> bool {
        let Some(record) = GAME_ENTITIES.get(index) else {
            return false;
        };
        let position = self.game_entities.position(index);
        let audible_range = record.aggro_radius.saturating_mul(2);
        record.room == self.room_index
            && position[1].saturating_sub(listener[1]).saturating_abs() <= i32::from(audible_range)
            && psx_game_runtime::poi::xz_distance_squared_within_radius(
                [listener[0], listener[2]],
                [position[0], position[2]],
                audible_range,
            )
            .is_some()
    }

    /// Phase-3 gameplay layer tick: entity state machines (moved
    /// through the engine motor's collision by [`SceneEntityMover`]),
    /// the logic event graph, and the effect dispatch that maps fire
    /// marks onto doors / message overlays / checkpoints. Runs
    /// unconditionally on every gameplay update (before input-mode
    /// early returns -- the souls sim does not pause with the pad);
    /// with zero cooked records (cortex today) the guard keeps it to
    /// a two-load check, preserving the bit-identical gates and the
    /// budget's <1k idle rule.
    #[cfg_attr(target_arch = "mips", optimize(size))]
    /// The fighters whose room is not resident right now, one bit each
    /// ([`psx_game_runtime::entities::GameEntities::set_away_mask`]). A
    /// fighter that has not moved since its last test, with the same rooms
    /// resident, keeps that answer: locating a point is the cost, and the
    /// answer is a function of the point and the resident set alone.
    #[inline(never)]
    #[cfg_attr(target_arch = "mips", optimize(size))]
    // psx-numeric-allow-next-line: fixed 64-record mask; bit ops only
    fn locate_fighters(&mut self, positions: &[[i32; 3]]) -> u64 {
        // psx-numeric-allow-next-line: fixed 64-record mask; bit ops only
        let mut away = 0u64;
        if let Some(world_rt) = self.world_rt.as_ref() {
            let epoch = world_rt.residency_epoch();
            for (index, position) in positions.iter().enumerate().take(64) {
                let memo = &mut self.fighter_room_memo[index];
                if !(memo.known && memo.epoch == epoch && memo.position == *position) {
                    *memo = FighterRoomMemo {
                        position: *position,
                        epoch,
                        known: true,
                        away: world_rt
                            .fighter_room(&mut self.fighter_rooms[index], *position)
                            .is_none(),
                    };
                }
                if memo.away {
                    // psx-numeric-allow-next-line: one bit per entity or fighter, the mask width is the record cap (64); bit ops only
                    away |= 1u64 << index;
                }
            }
        }
        away
    }

    /// Rebuild the present instances for `away`. A fighter going away leaves
    /// no pose behind: nothing poses it again until its room streams back in.
    #[inline(never)]
    #[cfg_attr(target_arch = "mips", optimize(size))]
    // psx-numeric-allow-next-line: one bit per game entity, the away mask's width
    pub(super) fn set_present_instances(&mut self, away: u64) {
        self.present_instances = PresentInstances::build(away);
        for (entity, record) in GAME_ENTITIES.iter().enumerate().take(64) {
            let instance = usize::from(record.model_instance);
            // psx-numeric-allow-next-line: one bit per entity or fighter, the mask width is the record cap (64); bit ops only
            if away & (1u64 << entity) != 0 && instance < MAX_MODEL_INSTANCES {
                self.instance_actor_poses[instance] = None;
                self.previous_instance_actor_poses[instance] = None;
            }
        }
    }

    pub(super) fn tick_gameplay_layer(&mut self, ctx: &mut Ctx) {
        // Deferred tokens are one-simulation-tick capabilities. Clear even on
        // zero-record and 30 Hz off-ticks so an i-frame whiff can never be
        // replayed later against a different retained pose.
        self.deferred_enemy_attacks.clear();
        if GAME_ENTITIES.is_empty() && LOGIC.is_empty() {
            return;
        }
        telemetry::stage_begin(telemetry::stage::GAME_LOGIC);
        self.open_demo_outro_once();
        let player = self.game_entities.actor_motor().position();
        let player_pos = [player.x, player.y, player.z];
        let (player_radius, player_height) = match &self.character {
            Some(character) => (character.radius, character.height),
            None if self.world_rt.is_some() => (WORLD_PLAYER_RADIUS, WORLD_PLAYER_HEIGHT),
            None => (0, 0),
        };
        let now = ctx.sim_tick.as_u32();
        // NPC state and collision run at the authored 30 Hz visual cadence.
        // State clocks and movement consume a two-tick delta, preserving exact
        // 60 Hz-authored speeds/durations while avoiding two identical,
        // collision-heavy decisions per displayed frame. Player control,
        // combat arcs, and the logic graph remain 60 Hz below.
        let npc_tick_due =
            cfg!(feature = "npc-think-60hz") || ctx.sim_tick.as_u32().is_multiple_of(2);
        let npc_delta_ticks = if cfg!(feature = "npc-think-60hz") {
            1
        } else {
            2
        };
        let entity_count = self.game_entities.count().min(MAX_GAME_ENTITIES);
        let mut entity_positions =
            [const { core::mem::MaybeUninit::<[i32; 3]>::uninit() }; MAX_GAME_ENTITIES];
        let mut entity_dead =
            [const { core::mem::MaybeUninit::<bool>::uninit() }; MAX_GAME_ENTITIES];
        for index in 0..entity_count {
            entity_positions[index].write(self.game_entities.position(index));
            entity_dead[index].write(
                self.game_entities.state(index)
                    == psx_game_runtime::entities::GameEntityState::Dead,
            );
        }
        // SAFETY: both prefixes were initialized in the loop above.
        let entity_positions = unsafe { initialized_prefix(&entity_positions, entity_count) };
        // SAFETY: both prefixes were initialized in the loop above.
        let entity_dead = unsafe { initialized_prefix(&entity_dead, entity_count) };
        // A fighter whose room is not resident is away: no per-tick work
        // for it anywhere until its room streams back in. The fighters see
        // the mask at the 30 Hz cadence they think at; visibility below asks
        // every tick, so it reads this tick's answer.
        let away_now = self.locate_fighters(entity_positions);
        self.fighters_away_now = away_now;
        if away_now != self.present_instances.away {
            self.set_present_instances(away_now);
        }
        if npc_tick_due {
            self.game_entities.set_away_mask(away_now);
        }
        let eye = self.camera.position();
        let spatial_masks = self.world_rt.as_mut().map(|world_rt| {
            // The observer stays inside the player's body rather than on the
            // floor seam. Actors and model instances are linked by complete
            // dynamic bounds below, matching Quake's multi-leaf entity rule.
            let observer = RoomPoint::new(
                player.x,
                player.y.saturating_add(player_height.max(1) >> 1),
                player.z,
            );
            let mut entity_activation_bounds =
                [const { core::mem::MaybeUninit::<VisibilityBounds>::uninit() }; MAX_GAME_ENTITIES];
            for index in 0..entity_count {
                // An away fighter's room is not resident, so it is in no
                // active room: the query skips it (`away_now`) and never reads
                // these bounds.
                // psx-numeric-allow-next-line: one bit per entity or fighter, the mask width is the record cap (64); bit ops only
                let away = index < 64 && away_now & (1u64 << index) != 0;
                let Some(record) = GAME_ENTITIES.get(index).filter(|_| !away) else {
                    // Preserve initialization even if a malformed runtime table
                    // violates the cook's one-to-one entity contract.
                    entity_activation_bounds[index].write(VisibilityBounds::EMPTY);
                    continue;
                };
                entity_activation_bounds[index].write(VisibilityBounds::cylinder(
                    entity_positions[index],
                    i32::from(self.game_entities.body(record).radius),
                    i32::from(self.game_entities.body(record).height),
                ));
            }
            // SAFETY: every branch above writes the complete prefix.
            let entity_activation_bounds =
                unsafe { initialized_prefix(&entity_activation_bounds, entity_count) };
            let entity_mask =
                world_rt.visible_bounds_mask(observer, entity_activation_bounds, away_now);
            // Present instances only: an away fighter's instance is in no
            // active room, so it is never built, tested or seen.
            let present = self.present_instances.entries();
            let mut instance_activation_bounds = [VisibilityBounds::EMPTY; MAX_MODEL_INSTANCES];
            // Actors are the instances worth a sight-line test; props are
            // cheaper to draw than to ask about.
            // psx-numeric-allow-next-line: one bit per model instance, the mask width of the visibility query
            let mut actor_instances = 0u64;
            for &(index, owner) in present {
                let index = usize::from(index);
                instance_activation_bounds[index] = match GAME_ENTITIES.get(usize::from(owner)) {
                    Some(record) => {
                        if index < 64 {
                            // psx-numeric-allow-next-line: one bit per model or actor; the width IS the mask capacity; bit ops only
                            actor_instances |= 1u64 << index;
                        }
                        VisibilityBounds::cylinder(
                            entity_positions[usize::from(owner)],
                            i32::from(self.game_entities.body(record).radius),
                            i32::from(self.game_entities.body(record).height),
                        )
                    }
                    None => {
                        let instance = &MODEL_INSTANCES[index];
                        let model = self
                            .models
                            .get(instance.model.to_usize())
                            .copied()
                            .flatten();
                        let radius = model.map_or(0, |model| i32::from(model.collision_radius));
                        let height = model.map_or(1, |model| i32::from(model.world_height));
                        VisibilityBounds::cylinder(
                            [instance.x, instance.y, instance.z],
                            radius,
                            height,
                        )
                    }
                };
            }
            let instance_mask = world_rt.visible_view_bounds_mask(
                observer,
                eye,
                &instance_activation_bounds,
                present.iter().map(|&(index, _)| usize::from(index)),
                actor_instances,
            );
            let logic_count = LOGIC.len().min(MAX_LOGIC_RECORDS);
            let mut logic_positions =
                [const { core::mem::MaybeUninit::<[i32; 3]>::uninit() }; MAX_LOGIC_RECORDS];
            for (index, record) in LOGIC.iter().take(logic_count).enumerate() {
                logic_positions[index].write([record.x, record.y, record.z]);
            }
            // SAFETY: the complete `logic_count` prefix was initialized above.
            let logic_positions = unsafe { initialized_prefix(&logic_positions, logic_count) };
            let mut logic_mask = world_rt.visible_points_mask(observer, logic_positions);
            // A volume may span several leaves while its representative
            // origin lies in only one. Never suppress a touch that already
            // contains the player; the logic runtime repeats this inclusive
            // AABB test before firing the record.
            for (index, record) in LOGIC.iter().enumerate().take(64) {
                if record.kind == psx_level::logic_kind::TRIGGER_VOLUME
                    && player_pos[0] >= record.min[0]
                    && player_pos[0] <= record.max[0]
                    && player_pos[1] >= record.min[1]
                    && player_pos[1] <= record.max[1]
                    && player_pos[2] >= record.min[2]
                    && player_pos[2] <= record.max[2]
                {
                    // psx-numeric-allow-next-line: one bit per model or actor; the width IS the mask capacity; bit ops only
                    logic_mask |= 1u64 << index;
                }
            }
            (entity_mask, logic_mask, instance_mask)
        });
        self.game_entities
            .set_spatial_active_mask(spatial_masks.map_or(0, |masks| masks.0));
        self.logic
            .set_spatial_active_mask(spatial_masks.map_or(0, |masks| masks.1));
        self.instance_visible_mask = spatial_masks.map_or(u16::MAX, |masks| masks.2 as u16);
        if let Some((entity_mask, _, _)) = spatial_masks {
            // Live entities whose leaf sits outside the player's PVS row
            // this tick: their idle/patrol AI is gated and their
            // body/equipment/shadow rendering is suppressed above.
            let mut suppressed = 0u32;
            for (index, dead) in entity_dead.iter().enumerate().take(64) {
                // psx-numeric-allow-next-line: one bit per model or actor; the width IS the mask capacity; bit ops only
                if !dead && entity_mask & (1u64 << index) == 0 {
                    suppressed += 1;
                }
            }
            if suppressed > 0 {
                telemetry::counter(telemetry::counter::GAME_ENTITY_PVS_SUPPRESSIONS, suppressed);
            }
        }
        if npc_tick_due && !self.entity_attacks_timed && self.runtime_models_loaded {
            self.time_entity_attacks(ctx.video_hz);
        }
        if npc_tick_due {
            // Each controller's parry reads a swing at its first real contact.
            self.predict_swing_contacts(ctx.sim_tick, ctx.video_hz);
        }
        let entity_stats = if npc_tick_due {
            // Souls i-frames: the deferred tick never resolves contact, so
            // this pre-motor target only feeds the shared tick-input contract.
            // `resolve_combat` re-queries invulnerability after the motor
            // update, pairing it with the same retained pose contact uses.
            let motor_config = self.motor_config();
            let player_action = self.player_action_protection(ctx, motor_config);
            let attack_read = self.player_melee_read();
            let swing_ticks = self
                .player_swing(ctx.sim_tick)
                .and_then(|swing| swing_ticks_to_contact(&swing, ctx.video_hz));
            self.game_entities
                .observe_projectiles(GAME_ENTITIES.as_slice(), &self.combat_projectiles);
            let actor_busy = self
                .duel_drives_actor()
                .then(|| (self.duel_actor_busy(ctx.sim_tick), self.duel_persona()));
            let mut mover = SceneEntityMover {
                world_rt: self.world_rt.as_mut(),
                destructibles: &self.destructibles,
                box_props: &self.box_props,
                models: &self.models,
                entity_positions,
                entity_dead,
                player,
                player_radius,
                player_height,
                fighter_rooms: &mut self.fighter_rooms,
            };
            // The target reads her fighter as it stood before the tick.
            let player_fighter = *self.game_entities.actor();
            let stats = self.game_entities.tick_delta_deferred(
                GAME_ENTITIES.as_slice(),
                psx_game_runtime::entities::GameEntityTickInput {
                    target: psx_game_runtime::entities::CombatTarget {
                        position: player_pos,
                        radius: player_radius,
                        height: player_height,
                        defender: Defender {
                            combatant: &player_fighter,
                            swap_invulnerable_ticks: motor_config.roll_invulnerable_frames,
                            parry_ticks: self.game_entities.actor_stats().parry_ticks,
                            action: player_action,
                        },
                        stance: Some(self.game_entities.actor().stance.active()),
                        noise_radius: player_noise_radius(
                            self.player_moved_last_tick,
                            self.body.state,
                            player_height,
                        ),
                        attack_read,
                        swing_ticks,
                    },
                },
                &mut mover,
                npc_delta_ticks,
                &mut self.deferred_enemy_attacks,
            );
            // In a duel her tactical controller thinks with the entities,
            // through the same world and against the same snapshot.
            if let Some((busy, persona)) = actor_busy {
                self.game_entities
                    .observe_actor_projectiles(&persona, &self.combat_projectiles);
                let plan = self.game_entities.actor_intent(
                    &persona,
                    GAME_ENTITIES.as_slice(),
                    &mut mover,
                    npc_delta_ticks,
                    busy,
                );
                self.duel_set_plan(ctx, plan);
            }
            stats
        } else {
            psx_game_runtime::entities::GameEntityTickStats::default()
        };
        // Every fighter's swap clock advances once per simulation tick, after
        // any swap this tick: the entities' here, after their 30 Hz think,
        // the player's after her press. Both swap windows (and parry
        // windows) are then exactly their character's count of ticks.
        self.game_entities.advance_stances(1);
        if npc_tick_due {
            for index in 0..entity_count {
                // An away fighter is frozen: no tick work and no sound, its
                // idle cue included.
                if self.game_entities.away(index) {
                    continue;
                }
                let record = &GAME_ENTITIES[index];
                self.track_enemy_tell(index, ctx, npc_delta_ticks);
                if !self.entity_audible(index, [player.x, player.y, player.z]) {
                    continue;
                }
                let state = self.game_entities.state(index);
                // Footsteps come from the shared footfall rule as the
                // animation advances (update_entity_animation).
                if state == psx_game_runtime::entities::GameEntityState::Idle
                    && enemy_idle_cue_due(now, npc_delta_ticks, index)
                {
                    self.queue_gameplay_sfx(LevelGameplaySfxEvent::EnemyIdle);
                }
            }
        }
        #[cfg(feature = "emulator-telemetry")]
        if now.is_multiple_of(12) {
            if let Some(index) = GAME_ENTITIES
                .iter()
                .position(|r| r.flags & psx_level::game_entity_flags::TRAINING != 0)
            {
                crate::debug_runtime::debug_log_enemy_tactics(
                    now,
                    player_pos,
                    self.game_entities.position(index),
                    self.game_entities.yaw(index),
                    self.game_entities.state(index) as u8,
                    self.game_entities
                        .clip_for_state(GAME_ENTITIES.as_slice(), index)
                        .clip,
                    self.game_entities.tactical_snapshot(index),
                );
            }
        }
        // A dash's invulnerable frames pass through a hazard, and so does a
        // body already dying: neither is hit or spends the hazard's interval.
        let hazard_exempt = self.player_invulnerable(ctx) || self.death_ticks_remaining != 0;
        self.logic.tick(
            LOGIC.as_slice(),
            psx_game_runtime::logic::LogicTickInput { player: player_pos },
            now,
        );
        self.apply_logic_hazard_damage(ctx, player_pos, hazard_exempt);
        self.apply_entity_hazards(ctx);
        self.dispatch_logic_effects(ctx.controller_port());
        self.sync_sliding_doors();
        telemetry::counter(
            telemetry::counter::GAME_ENTITIES_THOUGHT,
            u32::from(entity_stats.thought),
        );
        if entity_stats.patrol_enters > 0 {
            telemetry::counter(
                telemetry::counter::GAME_ENTITY_PATROL_ENTERS,
                u32::from(entity_stats.patrol_enters),
            );
        }
        if entity_stats.aggro_enters > 0 {
            telemetry::counter(
                telemetry::counter::GAME_ENTITY_AGGRO_ENTERS,
                u32::from(entity_stats.aggro_enters),
            );
        }
        if entity_stats.windup_enters > 0 {
            telemetry::counter(
                telemetry::counter::GAME_ENTITY_WINDUP_ENTERS,
                u32::from(entity_stats.windup_enters),
            );
        }
        if entity_stats.ranged_attack_enters > 0 {
            self.queue_gameplay_sfx(LevelGameplaySfxEvent::ProjectileCharge);
        }
        if entity_stats.attack_enters > 0 {
            telemetry::counter(
                telemetry::counter::GAME_ENTITY_ATTACK_ENTERS,
                u32::from(entity_stats.attack_enters),
            );
        }
        let fired_total = self.logic.stats().fired;
        let fired_delta = fired_total.saturating_sub(self.logic_fired_reported);
        if fired_delta > 0 {
            telemetry::counter(
                telemetry::counter::LOGIC_RECORDS_FIRED,
                u32::from(fired_delta),
            );
        }
        self.logic_fired_reported = fired_total;
        telemetry::stage_end(telemetry::stage::GAME_LOGIC);
    }

    // Startup-only code: reserve RAM for gameplay allocations without shrinking hot render loops.
    #[inline(never)]
    #[cfg_attr(target_arch = "mips", optimize(size))]
    pub(super) fn init_gameplay(&mut self) {
        crate::game_trace("editor-playtest: gameplay init begin");
        // The level's records first: everything below reads them. (Read
        // already by the first `on_enter_state`; this is the same call.)
        if generated::PLAYTEST_HAS_WORLD {
            WorldRuntime::read_level(cd_arena())
                .unwrap_or_else(|error| panic!("cooked world read failed: {error}"));
        }
        self.shadow_material = upload_shadow_texture();
        self.vitality_circle_material = upload_vitality_circle_texture();
        self.particle_material = upload_particle_texture();
        let hud_input = self.stance_hud_input();
        crate::stance_hud::hud().init(&hud_input);
        self.destructibles
            .init(DESTRUCTIBLES.as_slice())
            .unwrap_or_else(|error| panic!("cooked destructible initialization failed: {error:?}"));
        // A new world starts its resident set over: no away answer carries.
        self.fighter_room_memo = [FighterRoomMemo::default(); MAX_GAME_ENTITIES];
        self.fighters_away_now = 0;
        self.set_present_instances(0);
        self.world_rt = if generated::PLAYTEST_HAS_WORLD {
            let world_rt = WorldRuntime::load_manifest()
                .unwrap_or_else(|error| panic!("cooked world initialization failed: {error}"));
            Some(world_rt)
        } else {
            None
        };
        if self.world_rt.is_some() {
            self.current_ambient_rgb = WORLD_AMBIENT_RGB.get();
        }
        crate::game_trace("editor-playtest: gameplay world ok");

        // Empty manifest? Boot to a clear-coloured screen.
        if ROOMS.is_empty() {
            crate::game_trace("editor-playtest: gameplay empty");
            return;
        };

        // New Game always starts from the authored spawn. The exit pose in
        // `poi_save.resume_position` is intentionally persistence scaffolding
        // for a future Continue/savestate flow and is not restored here.
        // Player init: prefer PLAYER_CONTROLLER (cook output)
        // for spawn + character; fall back to the bare
        // PLAYER_SPAWN for placeholder manifests. The spawn room
        // may be a manual portal room rather than room zero.
        self.player_stance_config = CombatStanceConfig::DEFAULT;
        self.game_entities.set_actor_stats(CombatStats::DEFAULT);
        let (spawn, character) = match PLAYER_CONTROLLER.get() {
            Some(pc) => {
                let record = CHARACTERS.get(pc.character.to_usize());
                // Authored stance tuning travels with the character record, so
                // a project can retune damage and the swap without a rebuild.
                // The reset above installed the defaults; this replaces them
                // once the cooked values are in hand.
                if let Some(record) = record {
                    self.game_entities.set_actor_stats(record.combat);
                    self.player_stance_config = CombatStanceConfig {
                        swap_cooldown_ticks: record.stance_swap_cooldown_ticks,
                        swap_duration_ticks: record.stance_swap_duration_ticks,
                    };
                }
                (pc.spawn, record.map(runtime_character_from_record))
            }
            None => (PLAYER_SPAWN.get(), None),
        };
        if ROOMS.get(spawn.room.to_usize()).is_none() {
            return;
        };
        #[cfg(not(feature = "cd-stream-bench"))]
        {
            self.load_runtime_models();
            self.runtime_models_loaded = true;
        }
        #[cfg(feature = "cd-stream-bench")]
        {
            self.runtime_models_loaded = false;
        }
        self.rebuild_box_prop_runtime();
        self.spawn = RoomPoint::new(spawn.x, spawn.y, spawn.z);
        self.character = character;
        let spawn_camera_yaw = Angle::from_q12(spawn.yaw as u16);
        // A spawn records the orbit from player to camera. Motor movement
        // follows the opposite heading regardless of the model's local axes.
        let spawn_motor_yaw = spawn_camera_yaw.add(Angle::HALF);
        self.game_entities
            .actor_motor_mut()
            .snap_to(self.spawn, spawn_motor_yaw);
        self.room_index = spawn.room;
        self.reset_new_game();
        self.continuing = false;
        if self.continue_pending {
            // Continue reads the card during loading instead of keeping the
            // blank new-game save `reset_new_game` just made.
            self.poi_save_loaded = false;
            self.poi_save_load_attempted = false;
            self.poi_save_dirty = false;
        }
        self.sync_door_box_props();
        // Start the camera behind the AUTHORED spawn facing so the
        // SpawnPoint's editor rotation is honoured in Play (movement is
        // camera-relative, so a fixed start yaw silently overrode it).
        self.camera.snap_to_player_with_yaw(
            self.camera_target(None, false),
            self.camera_config(),
            spawn_camera_yaw,
        );
        self.render_camera = world_camera_from_position_focus(
            self.camera.projection(PROJECTION),
            self.camera.position(),
            self.camera.focus(),
        );
        #[cfg(feature = "cd-stream-benchmark")]
        cd_stream::run_benchmark(cd_arena());
    }

    /// `GridRuntime::player_contents` at the motor's current position,
    /// answered from the memo when neither position nor height moved since
    /// the last sample. Byte-identical to sampling every time: a moved player
    /// always resamples, and a failed sample is never memoised.
    fn player_contents_memo(
        &mut self,
        height: i32,
    ) -> Option<psx_grid::contents::LiquidContentsSample> {
        let position = self.game_entities.actor_motor().position();
        if let Some((at, at_height, sample)) = self.player_contents_memo {
            if at == position && at_height == height {
                return Some(sample);
            }
        }
        let sample = self
            .world_rt
            .as_ref()
            .and_then(|world_rt| world_rt.player_contents(position, height));
        self.player_contents_memo = sample.map(|sample| (position, height, sample));
        sample
    }

    pub(super) fn update_gameplay(&mut self, ctx: &mut Ctx) {
        if GAME_ENTITIES
            .iter()
            .any(|r| r.flags & psx_level::game_entity_flags::TRAINING != 0)
            && ctx.is_held(button::SELECT)
            && (ctx.just_pressed(button::L1) || ctx.just_pressed(button::R1))
        {
            self.reset_new_game();
            self.respawn_after_death();
            self.gameplay_epoch = ctx.sim_tick;
            self.gameplay_epoch_set = true;
            self.body.start = ctx.sim_tick;
            if ctx.just_pressed(button::R1) {
                // Graybox training pen: a real 48-unit wall above the motor's
                // 40-unit step limit, with the player on the adjacent 96-unit shelf.
                if let Some(index) = GAME_ENTITIES
                    .iter()
                    .position(|r| r.flags & psx_level::game_entity_flags::TRAINING != 0)
                {
                    self.game_entities.place_training_actor(
                        GAME_ENTITIES.as_slice(),
                        index,
                        [256, 0, -128],
                        1024,
                    );
                    self.game_entities
                        .actor_motor_mut()
                        .snap_to(RoomPoint::new(336, 96, -128), Angle::from_q12(3072));
                    // Start pitched down into the pen so the shelf does not
                    // hide the enemy below the ordinary shoulder camera.
                    let view = self.camera_config();
                    let target = self.camera_target(None, false);
                    self.camera
                        .snap_to_player_with_yaw(target, view, Angle::from_q12(768));
                    // Through the world's camera traces, the one camera
                    // update the game links (an open-space update here was
                    // a second 12 KB copy of the camera for this fixture).
                    if let Some(world_rt) = self.world_rt.as_mut() {
                        let _ = world_rt.update_camera(
                            &mut self.camera,
                            target,
                            ThirdPersonCameraInput {
                                yaw_delta_q12: 0,
                                pitch_delta_q12: 384,
                                recenter: false,
                            },
                            view,
                            1,
                            &[],
                            &self.destructibles,
                        );
                    }
                }
            }
            return;
        }
        // The one read of the combat buttons and the stick: every combat rule
        // below reads this intent, never the pad.
        // A shoulder view must not turn a straight approach into a spiral.
        // Rotate the stick in the duel plane while hard locked.
        let orbit = self.camera.yaw();
        #[cfg(feature = "stance-exchange")]
        let orbit = self
            .lock_target_position()
            .and_then(|target| {
                psx_engine::yaw_to_point(self.game_entities.actor_motor().position(), target)
            })
            .map_or(orbit, |bearing| bearing.add(Angle::HALF));
        let intent = pad_intent(ctx, self.analog_deadzone, orbit);
        // First gameplay update after loading: anchor the animation
        // epoch here so value-based phases do not inherit the variable
        // loading duration (see `gameplay_epoch` in main.rs).
        if !self.gameplay_epoch_set {
            // First gameplay update after loading: the loading scene's
            // streamed UI images (re-uploaded after the menu release for
            // the loading screen) are no longer drawn. Free their VRAM
            // slots so room textures stop competing with them, and force
            // a material refresh so any upload that was dropped during
            // the loading burst is re-queued into the freed space.
            release_ui_images();
            self.gameplay_epoch = ctx.sim_tick;
            self.gameplay_epoch_set = true;
            if !self.continuing
                && !GAME_ENTITIES
                    .iter()
                    .any(|r| r.flags & psx_level::game_entity_flags::TRAINING != 0)
                && self.start_player_anim_action(PlayerAnim::Intro, ctx.sim_tick, ctx.video_hz)
            {
                self.ground_opening_player();
                self.opening = opening_sequence::OpeningSequence::start(
                    self.game_entities
                        .actor_action()
                        .lock_until
                        .saturating_sub(ctx.sim_tick),
                );
                self.body.switched = None;
            } else {
                self.open_world_message_once();
                self.queue_gameplay_sfx(LevelGameplaySfxEvent::GameplayEnter);
            }
        }
        if self.opening.active() {
            self.step_streaming_jobs(ctx);
            self.update_opening(ctx);
            return;
        }
        self.retry_poi_card_load(ctx.sim_tick.as_u32(), ctx.controller_port());
        self.step_streaming_jobs(ctx);
        if self.initial_world_message_active() {
            if ctx.just_pressed(INTERACT_BUTTON) {
                self.advance_poi_message();
            }
            self.camera_turning_last_tick = false;
            return;
        }
        self.tick_gameplay_layer(ctx);
        self.pump_poi_flush(ctx);
        // In a duel her tactical controller's intent replaces the pad's.
        let intent = self.duel_intent(intent, ctx.sim_tick);
        {
            use psx_game_runtime::entities::GameEntityState;
            let count = self.game_entities.count().min(GAME_ENTITIES.len());
            let hostile = (0..count).any(|entity| {
                !matches!(
                    self.game_entities.state(entity),
                    GameEntityState::Idle | GameEntityState::Patrol | GameEntityState::Dead
                )
            });
            if let Some(_engaged) = self.combat_music.tick(hostile) {
                if _engaged {
                    self.queue_gameplay_sfx(LevelGameplaySfxEvent::CombatStart);
                }
                #[cfg(target_arch = "mips")]
                psx_rt::tty::println(if _engaged {
                    "combat music:on"
                } else {
                    "combat music:off"
                });
            }
        }

        // Occupied lifts and ladders bypass normal locomotion, including
        // its camera pass. Follow every step, including the dismount.
        if self.advance_traversal() {
            self.render_camera = self.update_follow_camera(ctx);
            return;
        }
        if self.step_hook(ctx, &intent) {
            return;
        }
        let circle_position = self.game_entities.actor_motor().position();
        let (actor, stats) = self.game_entities.actor_and_stats();
        let circle_locks_stance = self.vitality_circles.tick(
            VITALITY_CIRCLES.as_slice(),
            self.room_index,
            circle_position.x,
            circle_position.z,
            actor,
            stats,
        );
        // Swapping needs both a blade and a Zenith move (the same rule as
        // every enemy), and a fighter that is down cannot act.
        if intent.pressed(CombatAction::Swap)
            && !circle_locks_stance
            && self.player_kits().can_swap()
            && !self.game_entities.actor().knocked_down()
        {
            let config = self.player_stance_config;
            if self
                .game_entities
                .actor_mut()
                .request_swap(config.swap_cooldown_ticks)
            {
                self.game_entities.actor_action_mut().buffer.clear();
                self.game_entities
                    .actor_action_mut()
                    .authored_attack
                    .clear();
                self.game_entities.actor_action_mut().authored_dodge.clear();
                self.queue_gameplay_sfx(LevelGameplaySfxEvent::StanceSwap);
                telemetry::debug_log("player stance:swap");
            }
        }
        // The cooldown and swap clock advance once per fixed tick, after any
        // swap so a fresh swap does not lose its first tick of cooldown.
        let swap_cooldown_before_tick = self.game_entities.actor().stance.swap_cooldown();
        self.game_entities.actor_mut().advance_stance(1);
        if swap_cooldown_before_tick > 0
            && self.game_entities.actor_mut().stance.swap_cooldown() == 0
        {
            self.queue_gameplay_sfx(LevelGameplaySfxEvent::StanceSwapReady);
        }

        if intent.pressed(CombatAction::Lock) {
            if self.is_locked() {
                self.lock_target = None;
            } else {
                // Read the current hold so simultaneous L2/R3 uses the reticle
                // even before this tick has readied the weapon.
                let aiming = intent.held(CombatAction::Aim)
                    && self.player_has_ranged_weapon()
                    && self.game_entities.actor().stance.active() == VitalityChannelId::Two;
                self.lock_target = self.find_lock_target(LOCK_RANGE, aiming);
                self.camera_recenter_requested = self.lock_target.is_none() && !aiming;
            }
            if self.is_locked() {
                telemetry::debug_log("player lock:on");
            } else {
                telemetry::debug_log("player lock:off");
            }
            self.lock_switch_stick_held = false;
            self.lock_invalid_ticks = 0;
            self.soft_lock_target = None;
        }
        #[cfg(feature = "collision-debug-overlay")]
        if ctx.just_pressed(COLLISION_DEBUG_BUTTON) {
            self.show_collision_debug = !self.show_collision_debug;
        }

        let poi_interaction_consumed =
            self.poi_messages.active().is_some() || !self.acquired_module.is_none();
        if poi_interaction_consumed && ctx.just_pressed(INTERACT_BUTTON) {
            self.advance_poi_message();
        }

        if self.message_overlay.is_some() {
            // A press consumed by the paged message above (it may have just
            // opened this overlay) must not dismiss the overlay in the same tick.
            if !poi_interaction_consumed
                && (ctx.just_pressed(INTERACT_BUTTON) || ctx.just_pressed(button::CIRCLE))
            {
                self.dismiss_legacy_message();
            }
            self.camera_turning_last_tick = false;
            return;
        }

        let delta_vblanks = 1u16;
        telemetry::stage_begin(telemetry::stage::UPDATE_ACTOR);
        self.advance_box_prop_break_events(delta_vblanks);
        self.advance_box_prop_falls(delta_vblanks);
        if CAMERA_SWEEP_ENABLED {
            telemetry::stage_end(telemetry::stage::UPDATE_ACTOR);
            self.update_camera_sweep(delta_vblanks);
            return;
        }

        let now = ctx.sim_tick;
        let mut action_locked =
            self.game_entities.actor_action().lock_until > now || self.death_ticks_remaining > 0;
        self.refresh_active_interactable();
        if !action_locked && !poi_interaction_consumed {
            if let Some(index) = self.active_interactable {
                if ctx.just_pressed(INTERACT_BUTTON)
                    && self.activate_interactable(index, now.as_u32(), ctx.controller_port())
                {
                    self.evade_run_hold_ticks = 0;
                    self.evade_run_hold_consumed = false;
                    self.camera_turning_last_tick = false;
                    telemetry::stage_end(telemetry::stage::UPDATE_ACTOR);
                    return;
                }
            }
        }
        if !action_locked
            && !poi_interaction_consumed
            && self.active_interactable.is_none()
            && ctx.just_pressed(INTERACT_BUTTON)
            && self.begin_traversal()
        {
            telemetry::stage_end(telemetry::stage::UPDATE_ACTOR);
            return;
        }
        let mut circle = self.update_evade_run_button(&intent, delta_vblanks);
        #[cfg(feature = "aletha-motion")]
        {
            // During a locked tap, keep facing the opponent until Circle
            // becomes a hold. Otherwise sprint turning spoils a sidestep.
            if self.is_locked() && !self.evade_run_hold_consumed {
                circle.sprint = false;
            }
            if ctx.just_pressed(button::L1) && self.abilities().dash() {
                circle.evade = true;
                circle.sprint = false;
                // Releasing an overlapping Circle must never queue a second step.
                self.evade_run_hold_consumed = true;
            }
        }
        // Only a character with the mobility kit dodges; Circle still runs.
        if !self.player_kits().can_dodge() {
            circle.evade = false;
        }
        let ranged = self.player_has_ranged_weapon();
        let interrupted = circle.evade
            || !self.game_entities.actor_motor().action().is_idle()
            || self.death_ticks_remaining != 0
            || (action_locked
                && !matches!(self.body.state, PlayerAnim::RangedAttack | PlayerAnim::Land))
            || self
                .game_entities
                .actor()
                .stance
                .swap_in_progress(&self.player_stance_config);
        self.ranged_ready.tick(
            ranged && self.game_entities.actor().stance.active() == VitalityChannelId::Two,
            intent.held(CombatAction::Aim),
            interrupted,
        );
        self.aim_control.tick(
            self.ranged_ready.aiming(),
            self.is_locked(),
            camera_stick_axes(ctx, self.analog_deadzone),
        );
        if !self.ranged_ready.ready(now.as_u32()) && self.body.state == PlayerAnim::RangedAttack {
            // Lowering the weapon or dodging cancels a shot not yet released.
            self.game_entities.actor_action_mut().lock_until = now;
            action_locked = false;
            self.game_entities.actor_action_mut().buffer.clear();
            self.game_entities
                .actor_action_mut()
                .authored_attack
                .clear();
        }

        #[cfg(feature = "stance-exchange")]
        self.refresh_arch_guide(ctx.sim_tick);
        self.refresh_hook_target();
        let lock_facing_yaw = if self.ranged_ready.ready(now.as_u32()) {
            Some(self.ranged_facing_yaw())
        } else {
            self.lock_target_position().and_then(|target| {
                psx_engine::yaw_to_point(self.game_entities.actor_motor().position(), target)
            })
        };
        // The stick is read every tick, locked or not, so the evade latch
        // below always sees the direction the player is holding.
        let stick_input = motor_input(
            &intent,
            circle.sprint && !self.ranged_ready.ready(now.as_u32()),
            circle.evade,
            lock_facing_yaw,
        );
        let stick_deflected = stick_input.move_x.raw() != 0 || stick_input.move_z.raw() != 0;
        if intent.pressed(CombatAction::Evade)
            || (intent.held(CombatAction::Evade) && stick_deflected)
        {
            self.evade_latched_move = (stick_input.move_x, stick_input.move_z);
        }
        let timing = self.player_combat_sample(ctx);
        let actor_free = !action_locked && self.game_entities.actor_motor().action().is_idle();
        let action = self.body.state.action().to_index() as u8;
        let dodge = self.game_entities.actor_action_mut().dodge(
            action,
            circle.evade,
            timing,
            self.body.start,
            now,
            actor_free,
            delta_vblanks,
        );
        let evade = dodge.evade;
        if dodge.cancelled {
            self.game_entities.actor_motor_mut().interrupt_action();
            action_locked = false;
            telemetry::debug_log("player window:dodge");
        }
        // Permission to move does not itself truncate an idle recovery: require intent.
        if self.game_entities.actor_action_mut().movement_cancel(
            timing,
            now,
            actor_free,
            stick_deflected && !evade,
        ) {
            self.game_entities.actor_motor_mut().interrupt_action();
            action_locked = false;
            telemetry::debug_log("player window:movement");
        }
        // Down after a poise break: no action and no movement, whatever
        // windows the held clip authors.
        if self.game_entities.actor().knocked_down() {
            action_locked = true;
        }
        let mut input = if action_locked {
            CharacterMotorInput::default()
        } else {
            let mut input = stick_input;
            input.evade = evade;
            if evade
                && !stick_deflected
                && !(cfg!(feature = "aletha-motion") && ctx.just_pressed(button::L1))
            {
                // A tap let go of the stick before the release: dodge the
                // way the press pointed, not straight ahead.
                input.move_x = self.evade_latched_move.0;
                input.move_z = self.evade_latched_move.1;
            }
            input
        };
        // Route-capture instrumentation for a model-less debug body:
        // Square+D-pad supplies exact world-cardinal intent. Ordinary editor
        // play remains camera-relative, while a deterministic tape can cover
        // narrow multi-turn levels without accumulating camera-yaw drift. The
        // input still goes through the real motor and grid collision.
        if self.character.is_none() && ctx.is_held(button::SQUARE) {
            let x = i32::from(ctx.is_held(button::RIGHT)) - i32::from(ctx.is_held(button::LEFT));
            let z = i32::from(ctx.is_held(button::UP)) - i32::from(ctx.is_held(button::DOWN));
            input.move_x = Q12::from_raw(x * Q12::SCALE);
            input.move_z = Q12::from_raw(z * Q12::SCALE);
            input.walk = z.signum() as i8;
        }
        // A model-less debug body has no foot-turn animation to preserve.
        // Bind its facing to the requested world vector so the motor uses the
        // vector directly instead of drawing a large animation-style turn arc;
        // this keeps camera-relative cardinal input viable in narrow
        // corridors while authored Characters retain their normal locomotion.
        if self.character.is_none() && (input.move_x.raw() != 0 || input.move_z.raw() != 0) {
            input.facing_yaw = psx_engine::yaw_to_point(
                RoomPoint::ZERO,
                RoomPoint::new(input.move_x.raw(), 0, input.move_z.raw()),
            );
        }
        // Each shoulder button addresses one attack directly. See
        // `update_attack_input` for the Horizon/Zenith mapping.
        if input.evade {
            self.game_entities
                .actor_action_mut()
                .authored_attack
                .clear();
            self.game_entities.actor_action_mut().authored_dodge.clear();
            // An explicit dodge wins over a remembered attack.
            self.game_entities.actor_action_mut().buffer.clear();
        } else if self.update_attack_input(ctx, &intent, now, action_locked) {
            if self.hook_travel.is_some() {
                self.step_hook(ctx, &intent);
                return;
            }
            input = CharacterMotorInput::default();
        }
        // Authored player locomotion has two gaits, with no partial-stick slow walk.
        #[cfg(not(feature = "aletha-motion"))]
        if self.character.is_some() {
            input = input.with_full_move_intent();
        }
        // Ramp walking startup, but let released input stop the motor immediately.
        let stick_active = input.move_x.raw() != 0 || input.move_z.raw() != 0;
        #[cfg(not(feature = "aletha-motion"))]
        if !action_locked && !self.ranged_ready.ready(now.as_u32()) {
            input = self.walk_transition_input(input, stick_active, now, ctx.video_hz);
        }
        let mut config = self.motor_config();
        if self.ranged_ready.ready(now.as_u32()) {
            config.walk_speed = (config.walk_speed * 3 / 4).max(1);
        }
        let in_liquid = self
            .player_contents_memo(config.height)
            .is_some_and(|sample| sample.water_level > 0);
        #[cfg(feature = "aletha-motion")]
        let facing = self.plan_stride(&mut input, &mut config, now);
        config = crate::playtest_runtime::liquid_motor_rule(config, in_liquid);
        if action_locked && player_anim_is_attack(self.body.state) {
            if let Some(character) = self.character.as_ref() {
                let character = self.player_character_for_anim(character, self.body.state);
                let local_tick = now.saturating_sub(self.body.start);
                if let Some(push_speed) = self.player_action_push_speed(
                    &character,
                    self.body.state,
                    local_tick,
                    ctx.video_hz,
                ) {
                    input.walk = 1;
                    config.walk_speed = push_speed;
                    config.run_speed = config.run_speed.max(push_speed);
                }
            }
        }
        if self.game_entities.actor_action().lock_until > now
            && player_anim_is_attack(self.body.state)
        {
            self.break_box_props_for_attack(config);
        } else if let Some(trigger) = box_prop_movement_break_trigger(
            input,
            config,
            self.game_entities.actor_motor().stamina_q12(),
        ) {
            self.break_box_props_for_movement(trigger, input, config, delta_vblanks);
        }
        telemetry::stage_end(telemetry::stage::UPDATE_ACTOR);
        telemetry::stage_begin(telemetry::stage::SIM_COLLISION);
        let mut blockers =
            psx_engine::FixedScratch::<CharacterCollisionCylinder, MAX_COLLISION_CYLINDERS>::new();
        let near = self.game_entities.actor_motor().position();
        self.collect_collision_blockers_near_into(&mut blockers, Some(near));
        let mut aabb_blockers =
            psx_engine::FixedScratch::<CharacterCollisionAabb, MAX_STATIC_PROP_AABB_BLOCKERS>::new(
            );
        if self
            .collect_prop_blockers_for(&mut aabb_blockers, Some(near.y))
            .is_none()
        {
            // Cooked collision state is authoritative. A malformed or
            // overflowing prop table freezes this frame instead of
            // allowing movement through a silently omitted blocker.
            telemetry::stage_end(telemetry::stage::SIM_COLLISION);
            return;
        }
        let vertical_speed = self.game_entities.actor_motor().vertical_speed_q8();
        let falling_before_solve =
            !self.game_entities.actor_motor().grounded() && vertical_speed < -256;
        let before_motion = self.game_entities.actor_motor().position();
        let motor_frame = if self.hook_attached.is_some() {
            self.game_entities
                .actor_motor_mut()
                .suspended_frame(lock_facing_yaw)
        } else {
            // The resident provider owns its bounded hull scratch and mover
            // transforms. Actor/cylinder and authored image/box/arch blockers
            // compose over that provider in stable cooked/live order.
            telemetry::stage_end(telemetry::stage::SIM_COLLISION);
            telemetry::stage_begin(telemetry::stage::SIM_SOLVE);
            let Some(world_rt) = self.world_rt.as_mut() else {
                // No world cooked yet (the placeholder manifest).
                return;
            };
            #[cfg(feature = "aletha-jump")]
            if ctx.just_pressed(button::SQUARE)
                && self.character.is_some()
                && !self.inventory_overlay_active
                && !poi_interaction_consumed
                && !in_liquid
                && !action_locked
                && !input.evade
                && self.game_entities.actor_action().lock_until <= now
                && !self.ranged_ready.firing(now.as_u32())
                && !self
                    .game_entities
                    .actor()
                    .stance
                    .swap_in_progress(&self.player_stance_config)
            {
                // The cooker scales gravity with the level. At 32 Q8 units
                // per tick, 26 ticks of impulse give a 40-unit apex.
                let impulse = config
                    .gravity_per_tick_q8
                    .saturating_mul(26)
                    .clamp(0, i16::MAX as i32);
                if self
                    .game_entities
                    .actor_motor_mut()
                    .try_jump(impulse as i16)
                {
                    self.jump_in_flight = true;
                }
            }
            world_rt
                .update_motor(
                    &mut self.game_entities.actor_motor_mut(),
                    input,
                    config,
                    delta_vblanks,
                    &self.destructibles,
                    blockers.as_slice(),
                    aabb_blockers.as_slice(),
                )
                .expect("grid player trace failed")
        };
        telemetry::stage_end(telemetry::stage::SIM_SOLVE);
        #[cfg(feature = "aletha-motion")]
        if let Some(yaw) = facing {
            self.game_entities.actor_motor_mut().face(yaw);
        }
        self.support_on_deck(before_motion);
        self.player_moved_last_tick = motor_frame.moved;
        self.advance_hazard_push(blockers.as_slice(), aabb_blockers.as_slice());

        let hazard_countdown_was_active = self.death_ticks_remaining > 0;
        // The countdown/respawn below serves EVERY death cause: combat
        // damage arms it from `resolve_combat`, hazards from the site
        // above.
        if hazard_countdown_was_active {
            self.death_ticks_remaining = self.death_ticks_remaining.saturating_sub(1);
            if self.death_ticks_remaining == 0 {
                self.respawn_after_death();
            }
        }

        #[cfg(feature = "emulator-telemetry")]
        if self.player_has_ranged_weapon()
            && (ctx.sim_tick.every(12) || ctx.just_pressed(button::R2))
        {
            let p = self.game_entities.actor_motor().position();
            crate::debug_runtime::debug_log_player_weapon([
                ctx.sim_tick.as_u32() as i32,
                i32::from(ctx.is_held(button::L2)),
                i32::from(ctx.is_held(button::R2)),
                i32::from(ctx.is_held(button::R1)),
                i32::from(self.game_entities.actor().stance.active() == VitalityChannelId::Two),
                i32::from(self.ranged_ready.aiming()),
                self.body.state.action().to_index() as i32,
                p.x,
                p.y,
                p.z,
                i32::from(self.is_locked()),
                i32::from(self.game_entities.health(0)),
            ]);
        }
        // Carry a moving jump straight into the gait on level ground and
        // shallow slopes. Keep the committed landing for drops or a stop.
        let running_landing = self.jump_in_flight
            && stick_active
            && !action_locked
            && vertical_speed >= config.gravity_per_tick_q8.saturating_mul(-32);
        if falling_before_solve
            && !running_landing
            // Let the descending cut finish through floor contact.
            && !(cfg!(feature = "stance-exchange")
                && self.fall_from_arch
                && self.body.state == PlayerAnim::HeavyAttack
                && self.game_entities.actor_action().lock_until > now)
            && self.game_entities.actor_motor().grounded()
            && !matches!(
                self.body.state,
                PlayerAnim::Death
                    | PlayerAnim::HitReact
                    | PlayerAnim::Stun
                    | PlayerAnim::Parried
                    | PlayerAnim::Knockdown
            )
            && self.character.is_some_and(|c| {
                c.action_clip(CharacterAnimationAction::Land)
                    .to_option()
                    .is_some()
            })
        {
            self.switch_player_anim(PlayerAnim::Land, now, ctx.video_hz);
            self.game_entities.actor_action_mut().lock_until =
                SimTick::from_u32(now.as_u32().saturating_add(24));
            telemetry::debug_log("player fall:land");
        }
        if self.game_entities.actor_motor().grounded() {
            self.jump_in_flight = false;
            self.fall_from_arch = false;
        }
        #[cfg(feature = "emulator-telemetry")]
        if self.body.state == PlayerAnim::Fall
            || (falling_before_solve && self.game_entities.actor_motor().grounded())
        {
            psx_rt::tty::print("player fall:sample ");
            for value in [
                now.as_u32() as i32,
                self.game_entities.actor_motor().position().y,
                self.game_entities.actor_motor().vertical_speed_q8(),
                i32::from(self.game_entities.actor_motor().grounded()),
            ] {
                psx_rt::tty::print_hex_u32(value as u32);
                psx_rt::tty::print(" ");
            }
            psx_rt::tty::println("");
        }
        let previous_anim = self.body.state;
        let new_state = if self.game_entities.actor_action().lock_until > now {
            // Any locked action (attack, evade, hit) cancels the walk phases.
            self.loco = LocoPhase::Idle;
            self.body.state
        } else if self.hook_attached.is_none()
            && !self.game_entities.actor_motor().grounded()
            // Hold the airborne pose through the zero-velocity apex.
            && (cfg!(feature = "aletha-jump")
                || self.game_entities.actor_motor().vertical_speed_q8() < 0)
            && self.character.is_some_and(|c| {
                c.action_clip(CharacterAnimationAction::Fall)
                    .to_option()
                    .is_some()
            })
        {
            self.loco = LocoPhase::Idle;
            PlayerAnim::Fall
        } else {
            let motor_anim = fighter_anim::locomotion_anim(motor_frame.anim);
            if running_landing {
                if let Some(gait) = gait_of(motor_anim) {
                    self.loco = LocoPhase::Cruise;
                    self.loco_gait = gait;
                }
            }
            if self.ranged_ready.ready(now.as_u32()) && !motor_anim.is_motor_fixed_action() {
                self.loco = LocoPhase::Idle;
                if motor_anim == PlayerAnim::Idle && self.ranged_ready.firing(now.as_u32()) {
                    PlayerAnim::RangedAttack
                } else {
                    Self::ranged_locomotion(motor_anim)
                }
            } else {
                #[cfg(feature = "aletha-motion")]
                {
                    if motor_anim.is_motor_fixed_action()
                        && !self
                            .character
                            .as_ref()
                            .is_some_and(|c| c.supports_action(motor_anim.action()))
                    {
                        PlayerAnim::Roll
                    } else {
                        motor_anim
                    }
                }
                #[cfg(not(feature = "aletha-motion"))]
                self.walk_transition_state(motor_anim, stick_active, now, ctx.video_hz)
            }
        };
        telemetry::counter(
            telemetry::counter::PLAYER_ANIM_ACTION,
            new_state.action().to_index() as u32,
        );
        if new_state != self.body.state {
            self.switch_player_anim(new_state, now, ctx.video_hz);
            if new_state == PlayerAnim::Fall && !self.fall_from_arch && !self.jump_in_flight {
                // Drops enter the descending part of the leap without the knee drive.
                let offset = if cfg!(feature = "aletha-jump") {
                    40
                } else {
                    14
                };
                self.body.start = SimTick::from_u32(now.as_u32().saturating_sub(offset));
            }
            if new_state == PlayerAnim::RangedAttack {
                self.body.start = SimTick::from_u32(self.ranged_ready.fire_started);
            }
            #[cfg(all(feature = "aletha-motion", feature = "camera-pose-log"))]
            match new_state {
                PlayerAnim::DashLeft => telemetry::debug_log("player step:left"),
                PlayerAnim::DashRight => telemetry::debug_log("player step:right"),
                PlayerAnim::Quickstep => telemetry::debug_log("player step:back"),
                _ => {}
            }
            if new_state == PlayerAnim::Roll {
                telemetry::debug_log("player roll:start");
            }
            if new_state.is_motor_fixed_action() {
                self.queue_gameplay_sfx(LevelGameplaySfxEvent::Dash);
                if let Some(character) = self.character {
                    self.lock_player_anim_action(&character, new_state, now, ctx.video_hz);
                }
            }
        }
        if self.body.state.is_gait() && motor_frame.moved {
            if let Some(character) = self.character {
                let cycle = self
                    .player_clip_duration_vblanks(
                        &character,
                        character.clip_for(self.body.state),
                        ctx.video_hz,
                        self.player_action_speed_q8(&character, self.body.state),
                        character.action_frame_range(self.body.state.action()),
                    )
                    .unwrap_or(0);
                #[cfg(feature = "aletha-motion")]
                let step = self.advance_stride(
                    before_motion,
                    motor_frame.position,
                    previous_anim,
                    cycle,
                    now,
                );
                #[cfg(not(feature = "aletha-motion"))]
                let step = psx_game_runtime::fighter_anim::footfall(
                    true,
                    previous_anim.is_gait(),
                    now.saturating_sub(self.body.start),
                    u32::from(delta_vblanks),
                    cycle,
                );
                if step {
                    self.queue_gameplay_sfx(LevelGameplaySfxEvent::Footstep);
                }
            }
        }

        if self.lock_target.is_some() {
            let target_exists = self
                .lock_target
                .is_some_and(|index| self.target_position(index).is_some());
            if !target_exists {
                self.lock_target = None;
                self.lock_switch_stick_held = false;
                self.lock_invalid_ticks = 0;
            } else if self.lock_target_valid(LOCK_BREAK_RANGE) {
                self.lock_invalid_ticks = 0;
                if ranged
                    && ctx.is_held(button::L2)
                    && self.game_entities.actor().stance.active() == VitalityChannelId::Two
                {
                    // Require stick neutral before a later target-switch flick;
                    // releasing L2 with the stick held must not switch enemies.
                    let (x, _) = ctx.pad.sticks.right_centered();
                    self.lock_switch_stick_held = abs_i16(x) > LOCK_SWITCH_STICK_RELEASE;
                } else {
                    self.update_lock_target_switch(ctx);
                }
            } else if self.lock_invalid_ticks >= LOCK_BREAK_GRACE_VBLANKS {
                self.lock_target = None;
                self.lock_switch_stick_held = false;
                self.lock_invalid_ticks = 0;
            } else {
                self.lock_invalid_ticks = self.lock_invalid_ticks.saturating_add(1);
            }
        }
        let (camera_right_x, camera_right_y) = ctx.pad.sticks.right_centered();
        self.camera_turning_last_tick = !self.is_locked()
            && psx_engine::Deadzone::new(self.analog_deadzone)
                .is_outside(camera_right_x, camera_right_y);
        if SOFT_LOCK_ENABLED && !self.ranged_ready.aiming() {
            self.update_soft_lock(ctx);
        } else {
            self.soft_lock_target = None;
            self.soft_lock_suppressed = false;
        }

        telemetry::stage_begin(telemetry::stage::CAMERA);
        self.render_camera = self.update_follow_camera(ctx);
        telemetry::stage_end(telemetry::stage::CAMERA);
    }
}

#[cfg(test)]
mod gameplay_audio_tests {
    use super::{enemy_idle_cue_due, player_noise_radius, PlayerAnim};

    #[test]
    fn movement_noise_requires_displacement_and_running_carries_farther() {
        assert_eq!(player_noise_radius(false, PlayerAnim::Run, 64), 0);
        assert_eq!(player_noise_radius(true, PlayerAnim::Walk, 64), 128);
        assert_eq!(player_noise_radius(true, PlayerAnim::Run, 64), 256);
        assert_eq!(player_noise_radius(true, PlayerAnim::Roll, 64), 256);
    }

    #[test]
    fn enemy_idle_is_staggered_and_independent_of_npc_cadence() {
        for delta in [1, 2] {
            for index in 0..4 {
                let cues = (delta..=1080)
                    .step_by(usize::from(delta))
                    .filter(|now| enemy_idle_cue_due(u32::from(*now), delta, index))
                    .count();
                assert_eq!(cues, 3);
            }
        }
        assert!(enemy_idle_cue_due(360, 2, 0));
        assert!(!enemy_idle_cue_due(360, 2, 1));
    }
}

/// Phase of the three-part walk (idle -> windup -> cruise -> winddown -> idle).
/// `Idle` is the all-zero boot value.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum LocoPhase {
    Idle = 0,
    Windup,
    Cruise,
    Winddown,
}

/// The four clips one gait's phase machine drives. Walk and run differ only
/// in which actions they name, so the machine below is written once.
#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) struct Gait {
    cruise: PlayerAnim,
    windup: PlayerAnim,
    winddown: PlayerAnim,
    winddown_alt: PlayerAnim,
}

const WALK_GAIT: Gait = Gait {
    cruise: PlayerAnim::Walk,
    windup: PlayerAnim::WalkWindup,
    winddown: PlayerAnim::WalkWinddown,
    winddown_alt: PlayerAnim::WalkWinddownAlt,
};

const RUN_GAIT: Gait = Gait {
    cruise: PlayerAnim::Run,
    windup: PlayerAnim::RunWindup,
    winddown: PlayerAnim::RunWinddown,
    winddown_alt: PlayerAnim::RunWinddownAlt,
};

/// The gait a motor animation belongs to, `None` for everything that is not
/// a forward stepping cycle (idle, attacks, rolls, strafes).
const fn gait_of(anim: PlayerAnim) -> Option<Gait> {
    match anim {
        PlayerAnim::Walk => Some(WALK_GAIT),
        PlayerAnim::Run => Some(RUN_GAIT),
        _ => None,
    }
}

/// Q12 smoothstep of `elapsed / duration`, clamped to 0..=1.
fn smoothstep_q12(elapsed: u32, duration: u32) -> Q12 {
    let t = if duration == 0 {
        Q12::SCALE
    } else {
        let mut numerator = elapsed.min(duration);
        let mut denominator = duration;
        while numerator > (u32::MAX >> 12) {
            numerator = (numerator + 1) >> 1;
            denominator = (denominator + 1) >> 1;
        }
        ((numerator << 12) / denominator.max(1)).min(Q12::SCALE as u32) as i32
    };
    // t*t*(3 - 2t)
    let tt = (t * t) >> 12;
    Q12::from_raw((tt * (3 * Q12::SCALE - 2 * t)) >> 12)
}

impl Playtest {
    /// Duration in ticks of a bound one-shot walk transition, `None` when
    /// the action has no clip (the transition is then skipped).
    fn walk_transition_ticks(&self, anim: PlayerAnim, video_hz: VideoHz) -> Option<u32> {
        let character = self.character.as_ref()?;
        if character.action_clip(anim.action()).is_none() {
            return None;
        }
        let clip = character.clip_for(anim);
        if anim == PlayerAnim::WalkWindup {
            // Enter the walk when the endpoint is reached, without holding
            // that pose for an additional sample interval.
            let model = self.models.get(character.model.to_usize())?.as_ref()?;
            let animation = model.clip(&self.clips, clip)?;
            let range = character.action_frame_range(anim.action());
            let end =
                u32::from(range.end).min(u32::from(animation.frame_count().saturating_sub(2)));
            let start = u32::from(range.start).min(end);
            let step = animation.phase_at_tick_scaled_q12(
                1,
                video_hz.as_u16(),
                self.player_action_speed_q8(character, anim),
            );
            return Some(((end - start) << 12).div_ceil(step.max(1)).max(1));
        }
        Some(
            self.player_clip_duration_vblanks(
                character,
                clip,
                video_hz,
                self.player_action_speed_q8(character, anim),
                character.action_frame_range(anim.action()),
            )
            .unwrap_or(30)
            .max(1),
        )
    }

    /// Ramp walking startup. Stop clips settle the pose without adding movement.
    fn walk_transition_input(
        &mut self,
        mut input: CharacterMotorInput,
        stick_active: bool,
        now: SimTick,
        video_hz: VideoHz,
    ) -> CharacterMotorInput {
        if input.sprint && stick_active {
            return input;
        }
        let elapsed = now.as_u32().saturating_sub(self.loco_start_tick.as_u32());
        match self.loco {
            LocoPhase::Windup => {
                if let Some(duration) = self.walk_transition_ticks(self.gait().windup, video_hz) {
                    let ramp = smoothstep_q12(elapsed, duration);
                    input.move_x = input.move_x.mul_q12(ramp);
                    input.move_z = input.move_z.mul_q12(ramp);
                }
            }
            _ => {}
        }
        input
    }

    /// Advance the walk phase from the motor's animation intent and the raw
    /// stick, returning the player animation state to show. Windup and
    /// winddown only happen when their clips are bound; otherwise this is
    /// exactly the old motor-driven state.
    fn walk_transition_state(
        &mut self,
        motor_anim: PlayerAnim,
        stick_active: bool,
        now: SimTick,
        video_hz: VideoHz,
    ) -> PlayerAnim {
        if motor_anim == PlayerAnim::Run && stick_active {
            self.loco = LocoPhase::Cruise;
            self.loco_gait = RUN_GAIT;
            return PlayerAnim::Run;
        }
        let elapsed = now.as_u32().saturating_sub(self.loco_start_tick.as_u32());
        let motor_gait = gait_of(motor_anim);
        // Sprint pressed or released mid-move swaps the gait under the phase.
        if let Some(gait) = motor_gait {
            if self.loco == LocoPhase::Idle {
                self.loco_gait = gait;
            }
        }
        let gait = self.gait();
        // Resolved on demand rather than up front. Each resolution copies the
        // 672-byte `RuntimeCharacter` twice and divides out a clip duration,
        // and the two phases that dominate a running route (Cruise with the
        // stick held, Idle while not stepping) consume neither value. The
        // resolution is a pure function of the character, the anim and the
        // video rate, so deferring it cannot change what it returns.
        let windup = |this: &Self| this.walk_transition_ticks(gait.windup, video_hz);
        let winddown = |this: &Self| this.walk_transition_ticks(gait.winddown, video_hz);
        // Blocked against a wall the motor reports Idle with the stick held;
        // keep the phase and show what the motor says, as before.
        let stepping = motor_gait == Some(gait);
        let switched = motor_gait.is_some() && !stepping;
        let released = !stick_active;
        let other = !(motor_gait.is_some() || motor_anim == PlayerAnim::Idle);
        match self.loco {
            LocoPhase::Idle => {
                if stepping {
                    self.loco_start_tick = now;
                    if windup(self).is_some() {
                        self.loco = LocoPhase::Windup;
                        gait.windup
                    } else {
                        self.loco = LocoPhase::Cruise;
                        gait.cruise
                    }
                } else {
                    motor_anim
                }
            }
            LocoPhase::Windup => {
                if released && winddown(self).is_some() {
                    self.begin_winddown(gait.winddown, now)
                } else if released || other {
                    self.loco = LocoPhase::Idle;
                    motor_anim
                } else if switched {
                    // Gait changed during the ramp: run the new gait's windup.
                    self.enter_gait_windup(motor_anim, now, video_hz)
                } else if windup(self).is_some_and(|d| elapsed >= d) {
                    self.loco = LocoPhase::Cruise;
                    gait.cruise
                } else {
                    gait.windup
                }
            }
            LocoPhase::Cruise => {
                if released && !other && winddown(self).is_some() {
                    self.begin_nearest_winddown(now, video_hz)
                } else if stepping {
                    gait.cruise
                } else if switched {
                    // Walk <-> run at speed: no transition clip exists between
                    // the two cycles, so the cruise swaps directly.
                    self.loco_gait = gait_of(motor_anim).unwrap_or(WALK_GAIT);
                    motor_anim
                } else if motor_anim == PlayerAnim::Idle && !released {
                    // blocked while holding the stick
                    PlayerAnim::Idle
                } else {
                    self.loco = LocoPhase::Idle;
                    motor_anim
                }
            }
            LocoPhase::Winddown => {
                if stick_active && stepping {
                    // Stick back before the stop finished: straight into cruise.
                    self.loco = LocoPhase::Cruise;
                    gait.cruise
                } else if stick_active && switched {
                    self.enter_gait_windup(motor_anim, now, video_hz)
                } else if other {
                    self.loco = LocoPhase::Idle;
                    motor_anim
                } else if self
                    .walk_transition_ticks(self.loco_stop_anim, video_hz)
                    .is_none_or(|d| elapsed >= d)
                {
                    self.loco = LocoPhase::Idle;
                    PlayerAnim::Idle
                } else {
                    self.loco_stop_anim
                }
            }
        }
    }

    /// The gait whose clips the current phase is playing.
    fn gait(&self) -> Gait {
        self.loco_gait
    }

    /// Start (or restart) a gait's windup, falling straight through to its
    /// cruise when no windup clip is bound.
    fn enter_gait_windup(
        &mut self,
        motor_anim: PlayerAnim,
        now: SimTick,
        video_hz: VideoHz,
    ) -> PlayerAnim {
        let gait = gait_of(motor_anim).unwrap_or(WALK_GAIT);
        self.loco_gait = gait;
        self.loco_start_tick = now;
        if self.walk_transition_ticks(gait.windup, video_hz).is_some() {
            self.loco = LocoPhase::Windup;
            gait.windup
        } else {
            self.loco = LocoPhase::Cruise;
            gait.cruise
        }
    }

    /// Light/heavy strike requests select melee light/heavy; in Zenith with
    /// the cannon the shot request fires (the pad's R2 asks for both and the
    /// stance picks). Remember one
    /// press for 12 ticks, allowing a late input to chain out of recovery.
    /// Capture its stance at press time; a later swap cannot change intent.
    ///
    /// Returns true while an attack owns the player's input.
    #[inline(never)]
    fn update_attack_input(
        &mut self,
        ctx: &Ctx,
        intent: &CombatIntent,
        now: SimTick,
        action_locked: bool,
    ) -> bool {
        if self.death_ticks_remaining != 0 {
            self.game_entities.actor_action_mut().buffer.clear();
            self.game_entities
                .actor_action_mut()
                .authored_attack
                .clear();
            return false;
        }
        if self.player_has_ranged_weapon()
            && self.game_entities.actor().stance.active() == VitalityChannelId::Two
        {
            if intent.pressed(CombatAction::Shoot)
                && !action_locked
                && self.game_entities.actor_motor().action().is_idle()
                && self.ranged_ready.aiming()
                && self.ranged_ready.can_fire()
                && !self.ranged_ready.firing(now.as_u32())
                && self.begin_hook(now)
            {
                return true;
            }
            if intent.pressed(CombatAction::Shoot) {
                self.game_entities
                    .actor_action_mut()
                    .buffer
                    .request(5, now.as_u32());
            }
            if !action_locked
                && self.game_entities.actor_motor().action().is_idle()
                && self
                    .game_entities
                    .actor()
                    .flow
                    .can_shoot(self.game_entities.actor_stats())
                && !self.ranged_ready.firing(now.as_u32())
            {
                if self
                    .game_entities
                    .actor_action_mut()
                    .buffer
                    .take(now.as_u32())
                    == Some(5)
                {
                    let yaw = self.ranged_facing_yaw();
                    self.game_entities.actor_motor_mut().face(yaw);
                    let Some(character) = self.character else {
                        return false;
                    };
                    if self.lock_player_anim_action(
                        &character,
                        PlayerAnim::RangedAttack,
                        now,
                        ctx.video_hz,
                    ) {
                        let duration = self
                            .game_entities
                            .actor_action()
                            .lock_until
                            .saturating_sub(now);
                        self.ranged_ready.begin_shot(now.as_u32(), duration);
                        // The shot starts: the crit shot when a crit is armed.
                        self.game_entities.actor_mut().start_attack();
                        self.game_entities.actor_action_mut().lock_until = now;
                        telemetry::debug_log("player ranged:start");
                        return false;
                    }
                }
            }
            return false;
        }
        let pressed = psx_game_runtime::fighter_action::pressed_strike(
            intent,
            self.game_entities.actor().stance.active() == VitalityChannelId::Two,
        );
        let action = self.body.state.action().to_index() as u8;
        let timing = self.player_combat_sample(ctx);
        let free = !action_locked && self.game_entities.actor_motor().action().is_idle();
        let request = self.game_entities.actor_action_mut().attack_request(
            action,
            pressed,
            timing,
            self.body.start,
            now,
            free,
        );
        if let Some((tag, authored)) = request {
            let wanted = match tag {
                1 => CharacterAnimationAction::LightAttack,
                2 => CharacterAnimationAction::HeavyAttack,
                3 => CharacterAnimationAction::VertLightAttack,
                _ => CharacterAnimationAction::VertHeavyAttack,
            };
            // Only a character with the melee kit strikes. A strike it does
            // not bind is the first bound strike of its fallback chain (a
            // heavy with no clip is the light strike, with the light's
            // hitboxes and timing); one with no stand-in is refused.
            let resolved = player_strike(self.character.as_ref(), wanted);
            let bound = resolved.is_some();
            let anim = resolved.unwrap_or(PlayerAnim::LightAttack);
            if bound && authored {
                self.game_entities.actor_motor_mut().interrupt_action();
                self.game_entities.actor_action_mut().lock_until = now;
                telemetry::debug_log("player window:attack");
            }
            if bound && self.start_player_anim_action(anim, now, ctx.video_hz) {
                // The strike starts: the crit strike when a crit is armed.
                self.game_entities.actor_mut().start_attack();
                #[cfg(feature = "stance-exchange")]
                if anim == PlayerAnim::HeavyAttack {
                    self.drop_strike();
                }
                // The attack owns the motor input until it ends, so the
                // lock-on turn in the motor never runs during the swing. A
                // dodge or sprint leaves the body on its old heading (the
                // locked dodge keeps its facing while the target's bearing
                // changes under it), so square up to the target here.
                if let Some(yaw) = self.lock_target_position().and_then(|target| {
                    psx_engine::yaw_to_point(self.game_entities.actor_motor().position(), target)
                }) {
                    self.game_entities.actor_motor_mut().face(yaw);
                }
                telemetry::debug_log("player attack:start");
                telemetry::counter(telemetry::counter::PLAYER_ATTACK_STARTS, 1);
            }
            return true;
        }
        false
    }

    fn begin_winddown(&mut self, anim: PlayerAnim, now: SimTick) -> PlayerAnim {
        self.loco = LocoPhase::Winddown;
        self.loco_start_tick = now;
        self.loco_stop_anim = anim;
        anim
    }

    /// Pick the closest planted-foot pose on release, without waiting for
    /// another stride. The animation crossfade bridges the remaining mismatch.
    fn begin_nearest_winddown(&mut self, now: SimTick, video_hz: VideoHz) -> PlayerAnim {
        let gait = self.gait();
        let Some(cycle) = self.walk_transition_ticks(gait.cruise, video_hz) else {
            return self.begin_winddown(gait.winddown, now);
        };
        let alt_bound = self
            .character
            .as_ref()
            .is_some_and(|c| c.action_clip(gait.winddown_alt.action()).is_some());
        // Ticks since the Walk clip started (its frame 0 is the stride start).
        let position = now.as_u32().saturating_sub(self.body.start.as_u32()) % cycle;
        let anim = if alt_bound && nearest_stop_uses_mirror(position, cycle) {
            gait.winddown_alt
        } else {
            gait.winddown
        };
        self.begin_winddown(anim, now)
    }
}

/// Choose the closer of the stride start and its half-cycle mirror.
fn nearest_stop_uses_mirror(position: u32, cycle: u32) -> bool {
    let position = position % cycle.max(1);
    position.abs_diff(cycle / 2) < position.min(cycle.saturating_sub(position))
}

/// The strike a press for `wanted` performs, through the one gate every
/// fighter's attacks pass ([`combat_verbs::attack_for`]): none without the
/// melee kit, else `wanted` or the first bound strike of its fallback chain,
/// as long as the player has a state for it.
pub(super) fn player_strike(
    character: Option<&RuntimeCharacter>,
    wanted: CharacterAnimationAction,
) -> Option<PlayerAnim> {
    let character = character?;
    match combat_verbs::attack_for(character.combat_kits(), character, wanted)? {
        CharacterAnimationAction::LightAttack => Some(PlayerAnim::LightAttack),
        CharacterAnimationAction::HeavyAttack => Some(PlayerAnim::HeavyAttack),
        CharacterAnimationAction::VertLightAttack => Some(PlayerAnim::VertLightAttack),
        CharacterAnimationAction::VertHeavyAttack => Some(PlayerAnim::VertHeavyAttack),
        _ => None,
    }
}

#[cfg(test)]
mod locomotion_stop_tests {
    use super::*;

    #[test]
    fn released_input_stays_still_through_every_locomotion_phase() {
        let layout = std::alloc::Layout::new::<Playtest>();
        let raw = unsafe { std::alloc::alloc_zeroed(layout) as *mut Playtest };
        assert!(!raw.is_null());
        unsafe { Playtest::init_zeroed(raw) };
        let mut scene = unsafe { std::boxed::Box::from_raw(raw) };
        for phase in [
            LocoPhase::Idle,
            LocoPhase::Windup,
            LocoPhase::Cruise,
            LocoPhase::Winddown,
        ] {
            scene.loco = phase;
            let input = scene.walk_transition_input(
                CharacterMotorInput::default(),
                false,
                SimTick::from_u32(100),
                VideoHz::NTSC,
            );
            assert_eq!(input.move_x.raw(), 0);
            assert_eq!(input.move_z.raw(), 0);
            assert_eq!(input.walk, 0);
        }
        scene.loco = LocoPhase::Winddown;
        scene.loco_gait = WALK_GAIT;
        assert_eq!(
            scene.walk_transition_state(
                PlayerAnim::Walk,
                true,
                SimTick::from_u32(101),
                VideoHz::NTSC
            ),
            PlayerAnim::Walk
        );
        assert_eq!(scene.loco, LocoPhase::Cruise);
        scene.loco = LocoPhase::Winddown;
        assert_eq!(
            scene.walk_transition_state(
                PlayerAnim::Run,
                true,
                SimTick::from_u32(102),
                VideoHz::NTSC
            ),
            PlayerAnim::Run
        );
        assert_eq!(scene.loco, LocoPhase::Cruise);
    }

    #[test]
    fn stop_foot_is_selected_immediately_on_either_half_of_a_stride() {
        for cycle in [20, 31, 60] {
            assert!(!nearest_stop_uses_mirror(0, cycle));
            assert!(nearest_stop_uses_mirror(cycle / 2, cycle));
            assert!(!nearest_stop_uses_mirror(cycle - 1, cycle));
            for position in 0..cycle {
                assert_eq!(
                    nearest_stop_uses_mirror(position, cycle),
                    nearest_stop_uses_mirror(position + cycle, cycle)
                );
            }
        }
        assert!(!nearest_stop_uses_mirror(0, 0));
    }
}
