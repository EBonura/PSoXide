//! Gallery experiment. The pad owns translation. The body follows travel,
//! except when aiming. Only the collision solver can advance the gait clock.
use super::*;

const DASH: [i32; 16] = [10, 13, 14, 14, 13, 12, 11, 10, 9, 8, 7, 6, 4, 3, 2, 1];

#[derive(Default)]
pub(super) struct Stride {
    pace: i32,
    last: u32,
    pub(super) phase: u32,
    #[cfg(feature = "aletha-stride")]
    intention: Angle,
    #[cfg(feature = "aletha-stride")]
    pub(super) walk_weight: u16,
    #[cfg(feature = "aletha-stride")]
    pub(super) reversed_weight: u16,
    #[cfg(feature = "aletha-stride")]
    dynamics: Dynamics,
    #[cfg(feature = "aletha-stride")]
    enemies: [kinetics::EnemyMotion; MAX_MODEL_INSTANCES],
}

impl Playtest {
    pub(super) fn plan_stride(
        &mut self,
        input: &mut CharacterMotorInput,
        config: &mut CharacterMotorConfig,
        now: SimTick,
    ) -> Option<Angle> {
        let motor = self.game_entities.actor_motor();
        config.roll_active_frames = DASH.len() as u8;
        config.roll_recovery_frames = 5;
        config.roll_invulnerable_frames = 7;
        config.roll_decelerates = false;
        config.roll_speed = DASH[usize::from(motor.action_frame()).min(DASH.len() - 1)] << 8;
        config.yaw_step = Angle::from_q12(256);
        let x = input.move_x.raw();
        let z = input.move_z.raw();
        if !motor.action().is_idle() || input.evade || (x == 0 && z == 0) {
            self.stride.pace = 0;
            return None;
        }
        let tick = now.as_u32();
        if self.stride.last.wrapping_add(1) != tick {
            self.stride.pace = 0;
        }
        self.stride.last = tick;
        let pressure = isqrt_i32(x * x + z * z).min(4096);
        let target = 256 + ((768 * pressure) >> 12);
        self.stride.pace = target.min(if self.stride.pace == 0 {
            672
        } else {
            self.stride.pace + 192
        });
        let modifiers = self.vitality_modifiers();
        let pace = modifiers.movement_speed(self.stride.pace);
        config.walk_speed = if self.ranged_ready.ready(tick) {
            pace * 3 / 4
        } else {
            pace
        };
        config.run_speed = modifiers.movement_speed(self.stride.pace * 13 / 8);
        *input = input.with_full_move_intent();
        let travel = psx_engine::yaw_to_point(RoomPoint::ZERO, RoomPoint::new(x, 0, z))?;
        #[cfg(feature = "aletha-stride")]
        {
            self.stride.intention = input.facing_yaw.unwrap_or(travel);
        }
        if let Some(facing) = input.facing_yaw {
            // Preserve lock and pressure while retreating. Counter the motor's
            // default retreat penalty so a full stick backs away at 3 units/tick.
            if facing.shortest_delta_q12(travel).unsigned_abs() >= 1536 {
                config.walk_speed = config.walk_speed * 75
                    / psx_engine::character_motor::LOCKED_BACKWARD_SPEED_PERCENT;
            }
            return None;
        }
        config.yaw_step = Angle::HALF;
        let yaw = motor.yaw();
        let step = (yaw.shortest_delta_q12(travel).unsigned_abs() / 2 + 120).min(440);
        // The stick already directs translation. Let the trailing foot
        // finish a corner over six ticks, keeping reversals quick.
        #[cfg(feature = "aletha-stride")]
        let step = if input.sprint && self.body.state == PlayerAnim::Run {
            let error = yaw.shortest_delta_q12(travel).unsigned_abs();
            step.min(172 + error.saturating_sub(1024) / 2)
        } else {
            step
        };
        Some(yaw.approach_q12(travel, step))
    }

    pub(super) fn advance_stride(
        &mut self,
        from: RoomPoint,
        to: RoomPoint,
        previous_state: PlayerAnim,
        cycle: u32,
        now: SimTick,
    ) -> bool {
        let dx = (to.x - from.x).clamp(-12, 12) << 8;
        let dz = (to.z - from.z).clamp(-12, 12) << 8;
        let distance_q8 = isqrt_i32(dx * dx + dz * dz).min(12 << 8) as u32;
        let was_gait = previous_state.is_gait();
        if !was_gait {
            // Replant the nearer contact on a fresh step. A short interruption
            // keeps the exact phase, so feathering the stick cannot reset the leg.
            #[cfg(feature = "aletha-stride")]
            if previous_state == PlayerAnim::Idle
                && matches!(self.body.state, PlayerAnim::Walk | PlayerAnim::Run)
            {
                if self.stride.reversed_weight == 0 {
                    self.stride.phase = (self.stride.phase + 1024) & 2048;
                }
            } else {
                self.stride.phase = 0;
            }
            #[cfg(not(feature = "aletha-stride"))]
            {
                self.stride.phase = 0;
            }
        }
        #[cfg(feature = "aletha-stride")]
        if self.body.state == PlayerAnim::Walk {
            // Dead band at the pressure boundary. Blend only while changing
            // pace, so holding the stick still costs one clip per actor.
            let weight = &mut self.stride.walk_weight;
            let continuing = previous_state == PlayerAnim::Walk;
            let slow = self.stride.pace <= 576
                || (continuing && *weight >= 2048 && self.stride.pace < 672);
            *weight = match (slow, continuing) {
                (true, false) => 4096,
                (false, false) => 0,
                (true, true) => (*weight + 512).min(4096),
                (false, true) => weight.saturating_sub(512),
            };
        }
        let previous = self.stride.phase;
        let length = match self.body.state {
            // Match the planted toe travel in scripts/cortex/stride.py.
            #[cfg(feature = "aletha-stride")]
            PlayerAnim::Walk => 136 - ((60 * u32::from(self.stride.walk_weight)) >> 12),
            #[cfg(feature = "aletha-stride")]
            PlayerAnim::Run => 200,
            #[cfg(not(feature = "aletha-stride"))]
            PlayerAnim::Run => 192,
            PlayerAnim::WalkBackward | PlayerAnim::RangedBackward => 96,
            PlayerAnim::StrafeLeft
            | PlayerAnim::StrafeRight
            | PlayerAnim::RangedLeft
            | PlayerAnim::RangedRight => 112,
            _ => 128,
        };
        self.stride.phase = (previous + distance_q8 * 16 / length) & 4095;
        let offset = (cycle * self.stride.phase) >> 12;
        self.body.start = SimTick::from_u32(now.as_u32().saturating_sub(offset));
        !was_gait || (previous ^ self.stride.phase) & 2048 != 0
    }
}

#[cfg(feature = "aletha-stride")]
use kinetics::Dynamics;

#[cfg(feature = "aletha-stride")]
mod kinetics {
    use super::*;
    use psx_engine::articulation::{Bend, BendAxis::*};

    // Aletha's cooked, grid-scaled bind coordinates. Right arm 11..17,
    // left 19..25, neck 9. All descendants share their parent's pivot.
    const UPPER: u32 = 0x03ff_ff00;
    static RIG: [Bend; 9] = [
        Bend {
            mask: 1 << 9,
            axis: Y,
            parent: 8,
            bind: [0, 1273, -415],
        },
        Bend {
            mask: 1 << 9,
            axis: X,
            parent: 8,
            bind: [0, 1273, -415],
        },
        Bend {
            mask: 0x0003_f800,
            axis: Z,
            parent: 10,
            bind: [-299, 1162, -415],
        },
        Bend {
            mask: 0x0003_f800,
            axis: X,
            parent: 10,
            bind: [-299, 1162, -415],
        },
        Bend {
            mask: 0x03f8_0000,
            axis: Z,
            parent: 18,
            bind: [299, 1162, -415],
        },
        Bend {
            mask: 0x03f8_0000,
            axis: X,
            parent: 18,
            bind: [299, 1162, -415],
        },
        Bend {
            mask: UPPER,
            axis: Y,
            parent: 7,
            bind: [0, 893, -373],
        },
        Bend {
            mask: UPPER,
            axis: Z,
            parent: 7,
            bind: [0, 893, -373],
        },
        // Carry the whole spine above its root. The legs retain contact.
        Bend {
            mask: UPPER | (1 << 7),
            axis: X,
            parent: 0,
            bind: [0, 512, -347],
        },
    ];

    // Ease to centre before the signed yaw wraps at half a turn.
    fn forward_gaze(delta: i32, limit: i32) -> i32 {
        delta.clamp(-limit, limit) * (1736 - delta.abs()).clamp(0, 768) / 768
    }

    #[derive(Default, Copy, Clone)]
    struct Spring {
        position: i32,
        velocity: i32,
    }
    impl Spring {
        fn step(&mut self, goal: i32, stiffness: i32, damping: i32) -> i16 {
            // Eight extra fractional bits retain small shifts between pad polls.
            let error = (goal << 8) - self.position;
            self.velocity += (error * stiffness - self.velocity * damping) >> 8;
            self.position += self.velocity;
            (self.position >> 8) as i16
        }
    }

    #[derive(Default)]
    pub(super) struct Dynamics {
        springs: [Spring; 6],
        last: u32,
        yaw: Angle,
        speed: i32,
        load: i32,
        pitch: i32,
        last_move: u32,
        corner: i32,
        catch: i32,
        reach: [Spring; 2],
        launch: i32,
        push_off: Spring,
    }

    impl Playtest {
        #[inline(never)]
        pub(in super::super) fn articulate(&mut self, now: SimTick) {
            let state = self.body.state;
            let tick = now.as_u32();
            let moving = state.is_gait();
            let melee = self.player_swing(now);
            let firing = self.ranged_ready.firing(tick);
            let aimed = firing
                || self.ranged_ready.aiming()
                || matches!(state, PlayerAnim::RangedAim | PlayerAnim::RangedAttack);
            if self.hook_attached.is_some()
                || !(moving
                    || state == PlayerAnim::Idle
                    || melee.is_some()
                    || matches!(state, PlayerAnim::RangedAim | PlayerAnim::RangedAttack))
            {
                self.stride.dynamics = Dynamics::default();
                return;
            }
            let motor = self.game_entities.actor_motor();
            let yaw = motor.yaw();

            let locked = self.is_locked();
            let attention = if locked {
                self.lock_target_position()
                    .and_then(|p| psx_engine::yaw_to_point(motor.position(), p))
                    .unwrap_or(yaw)
            } else if moving && self.stride.last == tick {
                self.stride.intention
            } else {
                self.camera.yaw().add(Angle::HALF)
            };
            let Some(snapshot) = self.player_actor_pose.as_mut() else {
                return;
            };
            if snapshot.pose().animation().joint_count() != 26 {
                return;
            }
            let d = &mut self.stride.dynamics;
            if d.last.wrapping_add(1) != tick {
                *d = Dynamics::default();
                d.yaw = yaw;
            }
            let turn = i32::from(d.yaw.shortest_delta_q12(yaw)).clamp(-320, 320);
            let gaze = i32::from(yaw.shortest_delta_q12(attention));
            // Don't snap the neck across its stop as the orbit crosses the back.
            let look = forward_gaze(gaze, if moving { 440 } else { 410 });
            let speed = if !moving {
                0
            } else if state == PlayerAnim::Run {
                // Follow the ramp and stick pressure, even with Circle held.
                (self.stride.pace * 13) >> 5
            } else {
                self.stride.pace >> 2
            };
            let starting = d.speed == 0 && moving;
            let impulse = (speed - d.speed).clamp(-286, 286);
            d.last = tick;
            d.yaw = yaw;
            d.speed = speed;
            let breath = Angle::from_q12((tick as u16).wrapping_mul(19)).sin_q12();
            let weight = if moving {
                Angle::from_q12(self.stride.phase as u16).sin_q12()
            } else {
                0
            };
            // Hold a silhouette across several displayed frames. A launch
            // drives the shoulders ahead of the hips. At release the feet
            // stop first and the torso catches its weight before rising.
            let free = !aimed
                && melee.is_none()
                && matches!(state, PlayerAnim::Idle | PlayerAnim::Walk | PlayerAnim::Run)
                && !locked;
            let drive = if free {
                // A turn often lasts only one displayed frame. Retain its
                // direction through the next support, reversing on a cut.
                d.corner = (d.corner * 7 / 8 + ((turn * speed) >> 10)).clamp(-166, 166);
                if moving {
                    d.last_move = tick;
                    d.catch = 0;
                } else if impulse < 0 {
                    // The outside shoulder follows the last supporting leg.
                    let side = if (self.stride.phase + 1024) & 2048 == 0 {
                        1
                    } else {
                        -1
                    };
                    d.catch = side * (-impulse / 2);
                } else {
                    d.catch = d.catch * 7 / 8;
                }
                let force = impulse.max(0).max(turn.abs() / 4);
                d.load = ((d.load * 7) >> 3).max(force).min(248);
                let cruise = (speed - 128).max(0) * 3 / 8;
                // Take the load over several ticks, including the first
                // step out of a dodge. Avoid a one-frame waist snap.
                let target = if moving {
                    (cruise + d.load).min(260)
                } else {
                    // Absorb the stop, then rise as the trailing foot closes.
                    d.load = 0;
                    d.catch.abs() * 2
                };
                d.pitch += (target - d.pitch) * 3 >> 3;
                d.pitch
            } else {
                d.load = 0;
                d.pitch = 0;
                d.corner = 0;
                d.catch = 0;
                0
            };
            let [neck, chin, right, left, chest, bank] = &mut d.springs;
            // The gaze arrives first. Shoulder counter-swing outlasts braking.
            let mut turns = if let Some(swing) = melee {
                // Uncoil before first contact. The free hand trails through recovery.
                let frame = (snapshot.pose().phase_q12() >> 12) as i32;
                let (load, release) =
                    psx_game_runtime::combat::authored_contact_frames(swing.capsules, swing.action)
                        .or(swing.record_contact)
                        .map(|(first, last)| {
                            (
                                (i32::from(first) - frame - 2).clamp(0, 5),
                                (frame - i32::from(last)).clamp(0, 6),
                            )
                        })
                        .unwrap_or((0, 0));
                let mut strike = [
                    neck.step(look / 2 + load * 14, 86, 182),
                    chin.step(12 + load * 9 - release * 5, 36, 132),
                    right.step(0, 65, 178),
                    left.step(-138 - load * 21 + release * 40, 24, 96),
                    chest.step(-18 * load, 41, 144),
                    bank.step(10 * load, 32, 132),
                ];
                for angle in &mut strike[4..] {
                    *angle = (*angle as i32 * load / 5) as i16;
                }
                strike
            } else if aimed {
                // The shot clip owns the firing chain, including the spine.
                let kick = if firing {
                    6 - tick.saturating_sub(self.ranged_ready.fire_started).min(6) as i32
                } else {
                    0
                };
                [
                    neck.step(look / 2, 95, 202),
                    chin.step(15 - kick * 17, 52, 136),
                    right.step(0, 65, 178),
                    left.step(-66 + kick * 39 - weight / 90, 29, 98),
                    chest.step(0, 65, 178),
                    bank.step(0, 65, 178),
                ]
            } else {
                // Let the eyes lead a correction. Bank in proportion to
                // pace, so a pivot at rest doesn't throw the body sideways.
                // The outside arm opens while the inside elbow tucks in.
                let carve = ((turn * speed) >> 9) + d.corner;
                let brake = (-impulse).max(0);
                [
                    neck.step((look * 2 / 3 + turn / 3).clamp(-365, 365), 90, 190),
                    chin.step(44 + breath / 480 - impulse / 5 + brake / 4, 21, 112),
                    right.step(
                        -speed / 5 - impulse - carve / 2 + brake / 3 + breath / 290,
                        13,
                        78,
                    ),
                    left.step(
                        -speed / 4 - impulse + carve / 2 + brake / 2 - breath / 310,
                        10,
                        72,
                    ),
                    chest.step(look / 3 + turn * 2 / 3, 44, 142),
                    bank.step(-carve - weight / 110, 32, 112),
                ]
            };
            if melee.is_some() || aimed {
                turns[2] = 0;
                if melee.is_none() {
                    turns[4..].fill(0);
                }
                #[cfg(feature = "camera-pose-log")]
                crate::debug_runtime::debug_log_bends(
                    tick,
                    -1,
                    if melee.is_some() {
                        1
                    } else if firing {
                        2
                    } else {
                        3
                    },
                    turns,
                );
            }
            #[cfg(feature = "camera-pose-log")]
            if melee.is_none() && !aimed {
                crate::debug_runtime::debug_log_bends(tick, -1, if moving { 5 } else { 0 }, turns);
            }
            let [head, chin, right, left, chest, bank] = turns;
            // Countertwist after the legs stop. Keep the gaze down the
            // route and let the hands pass the hips at different times.
            let elapsed = tick.wrapping_sub(d.last_move).min(3) as i32;
            let catch = (d.catch * elapsed / 3) as i16;
            let lift = drive as i16;
            #[cfg(feature = "camera-pose-log")]
            if free && (catch != 0 || d.corner != 0 || lift != 0) {
                crate::debug_runtime::debug_log_balance([
                    tick as i32,
                    self.stride.phase as i32,
                    speed,
                    drive,
                    d.corner,
                    i32::from(catch),
                ]);
            }
            // Fan the arms on the first push, then keep only the outside
            // arm out through a turn. Both channels follow the moving
            // clavicles, so a change of direction can interrupt the sweep.
            let [open_r, open_l] = if free {
                d.launch = if starting {
                    let sign = if self.stride.phase < 2048 { 1 } else { -1 };
                    sign * speed.min(248)
                } else if moving {
                    d.launch * 7 / 8
                } else {
                    0
                };
                let push = d.launch.abs() * 3;
                // The hand behind the loaded leg opens further. Keep
                // the other forearm close enough to drive across the body.
                let stagger = d.launch;
                let side = d.corner * 4 + i32::from(catch) * 3;
                let [r, l] = &mut d.reach;
                [
                    r.step((push - stagger + side.max(0)).min(530), 32, 119),
                    l.step((push + stagger + (-side).max(0)).min(530), 32, 119),
                ]
            } else {
                d.launch = 0;
                d.reach = [Spring::default(); 2];
                d.push_off = Spring::default();
                [0; 2]
            };
            // An arm already passing behind the hip would swing above
            // the head if it received the leading arm's full opening.
            // Fade lateral lift as the elbow travels back. Rotate the
            // forearm down on the forward stroke and unwind on recovery.
            let drive_side = d.push_off.step(d.launch, 35, 125);
            let front = 1024 - (self.stride.phase as i32 - 2048).abs();
            let reach = |angle: i16, forward: i32| {
                let a = i32::from(angle).max(0);
                let roll = (a * (1024 + forward / 2) >> 11) + i32::from(drive_side.abs());
                let pitch = a * (256 + forward) >> 11;
                (roll as i16, pitch as i16)
            };
            let (roll_r, pitch_r) = reach(open_r, -front);
            let (roll_l, pitch_l) = reach(open_l, front);
            snapshot.set_articulation(
                &RIG,
                [
                    head - catch / 2 - drive_side,
                    chin - lift * 3 / 4,
                    -roll_r,
                    right - lift / 4 + catch + pitch_r,
                    roll_l,
                    left - lift / 4 - catch + pitch_l,
                    chest + catch + drive_side,
                    bank * 3 / 4 - catch / 2 + drive_side * 3 / 4,
                    lift,
                ],
            );
        }
    }

    // Artigli. No lower-body bits, even when the legs play a second clip.
    static ARTIGLI: [Bend; 6] = [
        Bend {
            mask: 0x30,
            axis: Y,
            parent: 3,
            bind: [-163, 840, 80],
        },
        Bend {
            mask: 0x30,
            axis: X,
            parent: 3,
            bind: [-163, 840, 80],
        },
        Bend {
            mask: 0x380,
            axis: X,
            parent: 6,
            bind: [160, 740, 0],
        },
        Bend {
            mask: 0x3800,
            axis: X,
            parent: 10,
            bind: [-470, 740, 0],
        },
        Bend {
            mask: 0x3ffc,
            axis: Y,
            parent: 1,
            bind: [-163, 610, -100],
        },
        Bend {
            mask: 0x3ffe,
            axis: X,
            parent: 0,
            bind: [-163, 310, -90],
        },
    ];

    #[derive(Default, Clone, Copy)]
    pub(super) struct EnemyMotion {
        last: u32,
        owner: usize,
        joints: [Spring; 6],
    }
    impl Playtest {
        #[inline(never)]
        pub(in super::super) fn articulate_enemy(
            &mut self,
            index: usize,
            entity: usize,
            now: SimTick,
        ) {
            use psx_game_runtime::entities::{AttackPhase, GameEntityState as State};
            let Some(snapshot) = self.instance_actor_poses[index].as_mut() else {
                return;
            };
            if snapshot.pose().animation().joint_count() != 22
                || snapshot.model().vertex_count != 372
            {
                return;
            }
            let actors = &self.game_entities;
            let state = actors.state(entity);
            if matches!(state, State::Dead | State::KnockedDown) {
                return;
            }
            let tick = now.as_u32();
            let d = &mut self.stride.enemies[index];
            if d.last.wrapping_add(1) != tick || d.owner != entity {
                *d = EnemyMotion::default();
                d.owner = entity;
            }
            d.last = tick;
            let phase = actors.attack_phase(entity);
            let age = i32::from(actors.state_age(entity));
            let sweep = Angle::from_q12(
                (tick as u16)
                    .wrapping_mul(27)
                    .wrapping_add((entity as u16).wrapping_mul(953)),
            )
            .sin_q12();
            let (track, nod, brace) = match state {
                State::Idle | State::Patrol => (sweep / 14, sweep / 140, 0),
                State::Aggro => {
                    let [x, y, z] = actors.position(entity);
                    let target = actors
                        .rival(entity)
                        .map(|other| {
                            let [x, y, z] = actors.position(other);
                            RoomPoint::new(x, y, z)
                        })
                        .unwrap_or_else(|| actors.actor_motor().position());
                    let yaw = Angle::from_q12(actors.yaw(entity) as u16);
                    let delta = psx_engine::yaw_to_point(RoomPoint::new(x, y, z), target)
                        .map(|a| i32::from(yaw.shortest_delta_q12(a)))
                        .unwrap_or(0);
                    (forward_gaze(delta, 388), -33, 54)
                }
                State::Attack => match phase {
                    Some(AttackPhase::Windup) => (0, -107, 76),
                    Some(AttackPhase::Active) => (0, 63, 0),
                    _ => (0, 28, -26),
                },
                State::Staggered | State::Flinched => (0, -23 * (7 - age).max(0), -52),
                _ => return,
            };
            let [head, pitch, claw, cannon, torso, lean] = &mut d.joints;
            let mut turns = [
                head.step(track * 3 / 4, 107, 198),
                pitch.step(nod, 54, 126),
                claw.step(-brace + sweep / 110, 17, 93),
                cannon.step(brace / 2 - sweep / 130, 12, 77),
                torso.step(track / 4, 25, 117),
                lean.step(brace, 23, 105),
            ];
            // Stop steering at commitment. Leave both attack chains untouched.
            if phase.is_some() {
                turns[2..].fill(0);
                d.joints[2..].fill(Spring::default());
            }
            #[cfg(feature = "camera-pose-log")]
            if phase.is_some() || age % 12 == 0 {
                crate::debug_runtime::debug_log_bends(tick, entity as i32, state as i32, turns);
            }
            snapshot.set_articulation(&ARTIGLI, turns);
        }
    }
}
