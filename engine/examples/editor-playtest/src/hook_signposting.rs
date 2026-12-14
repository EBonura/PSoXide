//! Floating basalt arches, bare sockets and targeting brackets.
use super::*;
use psx_game_runtime::hook_points as hooks;
use psx_gte::lighting::ProjectedLit;
use psx_level::EntityKind;

impl Playtest {
    #[inline(never)]
    pub(super) fn draw_hook_beacons_world(
        &self,
        camera: WorldCamera,
        now: SimTick,
        packets: &mut PrimitivePacketArena<'_>,
        world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
    ) {
        let Some(room) = ROOMS.get(self.room_index.to_usize()) else {
            return;
        };
        // Small surface bias only: unlike HUD graphics, these must sort behind walls.
        let options = room_surface_options(room)
            .with_depth_bias(-2)
            .with_cull_mode(psx_engine::CullMode::None);
        for (_slot, (index, h)) in ENTITIES
            .iter()
            .enumerate()
            .filter(|(_, h)| h.kind == EntityKind::HookPoint)
            .take(hooks::MAX_HOOK_POINTS)
            .enumerate()
        {
            if h.room != self.room_index {
                continue;
            }
            let p = self.arch_anchor(index, now.as_u32());
            if (p.x - camera.position.x).saturating_abs() > hooks::MAX_RANGE * 2
                || (p.z - camera.position.z).saturating_abs() > hooks::MAX_RANGE * 2
            {
                continue;
            }
            let view = camera.view_vertex(WorldVertex::new(p.x, p.y, p.z));
            if hook_beacon_off_screen(camera, view, BEACON_RADIUS + 4, BEACON_SCREEN_MARGIN) {
                continue;
            }
            let selected = self.hook_selected == Some(index) && self.ranged_ready.aiming();
            let yaw = Angle::from_q12(h.yaw as u16);
            let engaged =
                selected || self.hook_attached == Some(index) || self.hook_target == Some(index);
            #[cfg(feature = "sealed-interiors")]
            if !engaged {
                let e = camera.position;
                if self.world_rt.as_ref().is_some_and(|grid| {
                    // Separating the contact slab from the floating crown
                    // avoids testing the empty corner below the long arm.
                    let (s, c) = (yaw.sin(), yaw.cos());
                    let part = |x, y, z, w, h, d| {
                        let center = [
                            p.x + c.mul_i32(x) + s.mul_i32(z),
                            p.y + y,
                            p.z - s.mul_i32(x) + c.mul_i32(z),
                        ];
                        // Expand after rotation to cover integer rounding.
                        let half = [
                            c.mul_i32(w).abs() + s.mul_i32(d).abs() + 4,
                            h,
                            s.mul_i32(w).abs() + c.mul_i32(d).abs() + 4,
                        ];
                        (center, half)
                    };
                    let slab = part(0, -23, 7, 36, 66, 36);
                    let crown = part(88, 126, 58, 132, 84, 55);
                    // The enclosing sphere at the socket includes the empty
                    // space opposite the arch. Test both rotated parts before
                    // constructing any stone vertices or querying the room.
                    let outside = |[x, y, z]: [i32; 3], radius| {
                        part_outside(&camera, WorldVertex::new(x, y, z), radius)
                    };
                    // Half-diagonals are <84 and <167 before fixed point
                    // rotation. Allow for both object and camera rounding.
                    (outside(slab.0, SLAB_RADIUS) && outside(crown.0, CROWN_RADIUS))
                        || grid.end_wall_hides([e.x, e.y, e.z], &[slab, crown])
                }) {
                    continue;
                }
            }
            let tint = if selected {
                (208, 255, 242)
            } else {
                (80, 206, 178)
            };
            let bright = if selected {
                (244, 255, 248)
            } else {
                (168, 238, 214)
            };

            if h.flags & psx_level::entity_flags::HOOK_BARE != 0 {
                let center =
                    WorldVertex::new(p.x - yaw.sin().mul_i32(2), p.y, p.z - yaw.cos().mul_i32(2));
                // A faceted octahedron core, with a camera-facing broken diamond
                // silhouette so the same symbol remains readable from any approach.
                let ring = [(8, 0), (0, 8), (-8, 0), (0, -8)]
                    .map(|(x, z)| WorldVertex::new(center.x + x, center.y, center.z + z));
                // Six shared corners: every projection is the same as projecting
                // each triangle's corners separately, done once.
                let core = project_all(
                    camera,
                    &[
                        WorldVertex::new(center.x, center.y + 16, center.z),
                        WorldVertex::new(center.x, center.y - 16, center.z),
                        ring[0],
                        ring[1],
                        ring[2],
                        ring[3],
                    ],
                );
                for i in 0..4 {
                    submit_projected(
                        [core[0], core[2 + i], core[2 + (i + 1) % 4]],
                        bright,
                        options,
                        packets,
                        world,
                    );
                    submit_projected(
                        [core[1], core[2 + (i + 1) % 4], core[2 + i]],
                        tint,
                        options,
                        packets,
                        world,
                    );
                }
                continue;
            }
            let stone = arch_basalt();
            let elapsed = now.as_u32().wrapping_sub(self.gameplay_epoch.as_u32());
            let origin = WorldVertex::new(p.x, p.y, p.z);
            let ready = self.hook_attached == Some(index) && self.hook_charge.ready();
            // Camera logging at opt-level s exceeds the scratchpad budget.
            // Execute the same pass directly on the regular stack there.
            #[cfg(feature = "camera-pose-log")]
            struct ArchStack;
            #[cfg(feature = "camera-pose-log")]
            impl ArchStack {
                fn run(draw: impl FnOnce()) {
                    draw();
                }
            }
            #[cfg(not(feature = "camera-pose-log"))]
            // SAFETY: this pass runs after the grid and actor walks release
            // scratchpad. The shard loop only projects and submits packets.
            // The guest stack guard checks the entire synchronous call chain.
            type ArchStack = psx_engine::scratchpad::ScratchpadStack<0, 1024>;
            #[cfg_attr(feature = "camera-pose-log", allow(unused_unsafe))]
            unsafe {
                ArchStack::run(|| {
                    for (i, mesh) in ARCH.iter().enumerate() {
                        let dy = if i == 0 {
                            0
                        } else {
                            psx_math::sin_q12(
                                ((elapsed % 900) * 4096 / 900) as u16 + i as u16 * 821,
                            ) * 4
                                / 4096
                        };
                        let light = if i == 0 {
                            if ready {
                                (255, 234, 174)
                            } else if engaged {
                                (218, 255, 252)
                            } else {
                                (90, 237, 225)
                            }
                        } else {
                            (53, 144, 189)
                        };
                        draw_shard(
                            camera, origin, yaw, mesh, dy, light, stone, options, packets, world,
                        );
                    }
                });
            }
        }
    }

    /// A compass for the first elevated arch. Only the acquisition pass can
    /// draw brackets on a socket, even when the guide is pointing at it.
    #[cfg(feature = "stance-exchange")]
    fn draw_arch_guide(&self, gpu: &mut psx_gpu::Gpu, camera: WorldCamera) {
        let Some(index) = self.hook_guide else { return };
        let actor = self.game_entities.actor();
        if self.hook_selected.is_some()
            || self.inventory_overlay_active
            || self.death_ticks_remaining != 0
            || self.is_locked()
            || ENTITIES[index].room != self.room_index
            || !self.game_entities.actor_motor().grounded()
            || actor.stance.swap_in_progress(&self.player_stance_config)
            || !self.game_entities.actor_motor().action().is_idle()
        {
            return;
        }
        let Some(font) = self.ui_fonts[0].as_ref() else {
            return;
        };
        let swap = actor.stance.active() == VitalityChannelId::One;
        let label = if swap {
            if !self.player_kits().can_swap() || actor.stance.swap_cooldown() != 0 {
                return;
            }
            loc::tr("ui.arch.swap", "ZENITH")
        } else if !self.ranged_ready.aiming() {
            loc::tr("ui.arch.aim", "L2 AIM")
        } else {
            loc::tr("ui.arch.find", "ARCH")
        };
        let now = self
            .overlay_sim_tick
            .as_u32()
            .wrapping_add(self.gameplay_epoch.as_u32());
        let p = self.arch_anchor(index, now);
        let view = camera.view_vertex(WorldVertex::new(p.x, p.y, p.z));
        let (dx, dy) = arch_direction(view.x, view.y, view.z);
        let x = 287 - font.text_width(label) as i16;
        let left = x - if swap { 14 } else { 4 };
        gpu.draw(&QuadFlat::new(
            [(left, 74), (310, 74), (left, 89), (310, 89)],
            8,
            22,
            30,
        ));
        let mut line =
            |a, b, c, d| gpu.draw(&psx_gpu::prim::LineMono::new(a, b, c, d, 104, 240, 212));
        if swap {
            line(x - 8, 77, x - 12, 84);
            line(x - 8, 77, x - 4, 84);
            line(x - 12, 84, x - 4, 84);
        }
        let (tx, ty) = (299 + dx, 81 + dy);
        line(299 - dx, 81 - dy, tx, ty);
        line(tx, ty, 299 - dy, 81 + dx);
        line(tx, ty, 299 + dy, 81 - dx);
        font.draw_text(x, 77, label, (216, 240, 248));
    }

    /// Visibility and body clearance were proven by refresh_hook_target.
    pub(super) fn draw_hook_selection(&self, gpu: &mut psx_gpu::Gpu, camera: WorldCamera) {
        #[cfg(feature = "stance-exchange")]
        self.draw_arch_guide(gpu, camera);
        if !self.ranged_ready.aiming() {
            return;
        }
        let Some(index) = self.hook_selected else {
            return;
        };
        let now = self
            .overlay_sim_tick
            .as_u32()
            .wrapping_add(self.gameplay_epoch.as_u32());
        let p = self.arch_anchor(index, now);
        let Some(center) = camera.project_world(p) else {
            return;
        };
        let radius = (camera.projection.focal_length * 42 / center.sz.max(1)).clamp(10, 30) as i16;
        let color = (232, 255, 244);
        gpu.set_draw_mode(psx_gpu::material::TextureMaterial::blended(
            0,
            0,
            color,
            BlendMode::Average,
        ));
        for (x, y) in [(-1, -1), (1, -1), (1, 1), (-1, 1)] {
            let corner = (center.sx + x * radius, center.sy + y * radius);
            for end in [(corner.0 - x * 5, corner.1), (corner.0, corner.1 - y * 5)] {
                gpu.draw(
                    &psx_gpu::prim::LineMono::new(
                        corner.0, corner.1, end.0, end.1, color.0, color.1, color.2,
                    )
                    .translucent(),
                );
            }
        }
        // The brackets mark a clear path. Only advertise the trigger when
        // the player can launch, including the last tick of aim recovery.
        #[cfg(feature = "stance-exchange")]
        if self.game_entities.actor().flow.air_left > 0
            && self.game_entities.actor_action().lock_until.as_u32() <= now
            && self.death_ticks_remaining == 0
            && self.game_entities.actor_motor().action().is_idle()
            && self.ranged_ready.can_fire()
            && !self.ranged_ready.firing(now)
        {
            let Some(font) = self.ui_fonts[0].as_ref() else {
                return;
            };
            let label = loc::tr("ui.prompt.hook", "R2 HOOK");
            let w = (font.text_width(label) as i16).clamp(1, SCREEN_W - 16) + 8;
            let h = font.line_height() as i16 + 4;
            let x = (center.sx - w / 2).clamp(4, SCREEN_W - w - 4);
            let mut y = center.sy + radius + 5;
            if y + h > SCREEN_H - 8 {
                y = center.sy - radius - 5 - h;
            }
            gpu.draw(&QuadFlat::new(
                [(x, y), (x + w, y), (x, y + h), (x + w, y + h)],
                8,
                22,
                30,
            ));
            gpu.draw(&psx_gpu::prim::LineMono::new(
                x,
                y,
                x + w - 1,
                y,
                91,
                224,
                218,
            ));
            font.draw_text(x + 4, y + 2, label, color);
        }
    }
}

/// Project a vertex list once so faces that share corners reuse the result.
fn project_all<const N: usize>(
    camera: WorldCamera,
    points: &[WorldVertex; N],
) -> [Option<psx_engine::ProjectedVertex>; N] {
    core::array::from_fn(|i| camera.project_world(points[i]))
}

// Six broken edges around a knife ridge. The two ridges close the stone
// front and back. Keep the grip on the original marker and arc the other
// courses away from it, leaving a wedge missing at the spring of the arch.
type Point = [i16; 3];
struct Shard {
    center: Point,
    radius: i32,
    vertices: [Point; 10],
}
static ARCH: [Shard; 4] = [
    Shard {
        center: [0, -22, 6],
        radius: 90,
        vertices: [
            [-10, -87, -16],
            [27, -43, 4],
            [32, 11, 18],
            [9, 42, 20],
            [-31, 19, 11],
            [-26, -59, -12],
            [6, 0, -8],
            [-5, 0, -8],
            [7, -8, 36],
            [-4, -8, 36],
        ],
    },
    Shard {
        center: [1, 86, 34],
        radius: 62,
        vertices: [
            [10, 52, 17],
            [37, 71, 27],
            [31, 112, 39],
            [2, 133, 48],
            [-32, 99, 35],
            [-29, 62, 20],
            [6, 83, 4],
            [-1, 83, 4],
            [7, 88, 56],
            [0, 88, 56],
        ],
    },
    Shard {
        center: [73, 163, 55],
        radius: 74,
        vertices: [
            [44, 123, 43],
            [78, 143, 52],
            [121, 170, 58],
            [94, 194, 69],
            [43, 186, 62],
            [23, 148, 45],
            [72, 165, 23],
            [67, 169, 23],
            [74, 164, 84],
            [69, 168, 84],
        ],
    },
    Shard {
        center: [171, 173, 67],
        radius: 63,
        vertices: [
            [133, 169, 57],
            [158, 145, 55],
            [196, 141, 60],
            [215, 177, 72],
            [181, 203, 83],
            [132, 194, 73],
            [175, 169, 38],
            [175, 176, 38],
            [172, 171, 98],
            [172, 178, 98],
        ],
    },
];
// Clockwise on the screen from the grip side. Opposite side shares
// the fracture outline and reverses its winding.
const PANES: [[usize; 3]; 8] = [
    [0, 1, 6],
    [1, 2, 6],
    [2, 3, 6],
    [0, 7, 5],
    [5, 7, 4],
    [4, 7, 3],
    [0, 6, 7],
    [7, 6, 3],
];
const TEXELS: [[u8; 2]; 8] = [
    [30, 63],
    [62, 47],
    [60, 13],
    [31, 0],
    [2, 10],
    [1, 51],
    [33, 26],
    [29, 26],
];
type Rgb = (u8, u8, u8);
#[inline(always)]
fn draw_shard(
    camera: WorldCamera,
    origin: WorldVertex,
    yaw: Angle,
    mesh: &Shard,
    dy: i32,
    light: Rgb,
    slot: Option<VramSlot>,
    options: WorldSurfaceOptions,
    packets: &mut PrimitivePacketArena<'_>,
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) {
    let (s, c) = (yaw.sin(), yaw.cos());
    let point = |[x, y, z]: Point| {
        WorldVertex::new(
            origin.x + c.mul_i32(x.into()) + s.mul_i32(z.into()),
            origin.y + i32::from(y) + dy,
            origin.z - s.mul_i32(x.into()) + c.mul_i32(z.into()),
        )
    };
    if part_outside(&camera, point(mesh.center), mesh.radius) {
        return;
    }
    // Fill the ten projected corners in place. Neither an owned copy of the
    // input points nor a second scan for the top screen edge is needed.
    let mut pv = [None; 10];
    let mut above = true;
    for (out, &p) in pv.iter_mut().zip(&mesh.vertices) {
        *out = camera.project_world(point(p));
        if let Some(v) = out {
            above &= v.sy < 0;
        }
    }
    if above {
        return;
    }
    let options = options.with_cull_mode(psx_engine::CullMode::Back);
    for back in [false, true] {
        for (i, indices) in PANES.iter().enumerate() {
            let mut ids = *indices;
            if back {
                ids.swap(1, 2);
            }
            let [Some(a), Some(b), Some(c)] =
                ids.map(|k| pv[if back && k >= 6 { k + 2 } else { k }])
            else {
                continue;
            };
            let tri = [a, b, c];
            if !psx_engine::projected_triangle_batchable(tri) {
                continue;
            }
            if i >= 6 {
                let edge = if i == 6 {
                    (35, 116, 150)
                } else {
                    (154, 235, 249)
                };
                submit_facet(
                    tri.map(Some),
                    if i == 6 {
                        [edge, light, light]
                    } else if back {
                        [light, edge, light]
                    } else {
                        [light, light, edge]
                    },
                    options,
                    packets,
                    world,
                );
                continue;
            }
            let tint = [
                (70, 88, 113),
                (112, 129, 151),
                (177, 200, 218),
                (51, 68, 95),
                (69, 88, 119),
                (126, 145, 172),
            ][i];
            if let Some(slot) = slot {
                let mat = TextureMaterial::opaque(slot.clut_word, slot.tpage_word, tint)
                    .with_texture_window(slot.texture_window);
                let uv = ids.map(|k| u16::from_le_bytes(TEXELS[k]));
                world.submit_projected_culled_packed_triangle(
                    packets,
                    tri,
                    uv,
                    mat.textured_packet_material(),
                    &options,
                );
            } else {
                submit_projected(
                    tri.map(Some),
                    (tint.0 / 3, tint.1 / 3, tint.2 / 3),
                    options,
                    packets,
                    world,
                );
            }
        }
    }
}
fn submit_projected(
    points: [Option<psx_engine::ProjectedVertex>; 3],
    color: (u8, u8, u8),
    options: WorldSurfaceOptions,
    packets: &mut PrimitivePacketArena<'_>,
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) {
    submit_facet(points, [color; 3], options, packets, world);
}
fn submit_facet(
    points: [Option<psx_engine::ProjectedVertex>; 3],
    colors: [Rgb; 3],
    options: WorldSurfaceOptions,
    packets: &mut PrimitivePacketArena<'_>,
    world: &mut WorldRenderPass<'_, '_, OT_DEPTH>,
) {
    let [Some(a), Some(b), Some(c)] = points else {
        return;
    };
    if !psx_engine::projected_triangle_batchable([a, b, c]) {
        return;
    }
    let lit = [(a, colors[0]), (b, colors[1]), (c, colors[2])].map(|(p, color)| ProjectedLit {
        sx: p.sx,
        sy: p.sy,
        sz: p.sz.clamp(1, 65535) as u16,
        r: color.0,
        g: color.1,
        b: color.2,
    });
    let _ = world.submit_gouraud_triangle(packets, lit, options);
}

#[inline(never)]
fn part_outside(camera: &WorldCamera, center: WorldVertex, radius: i32) -> bool {
    hook_beacon_off_screen(*camera, camera.view_vertex(center), radius, 4)
}

/// Every vertex of a beacon lies within this distance of its anchor: the
/// stones reach about 330 world units out, and the bound is rounded up.
const BEACON_RADIUS: i32 = 360;
/// Pixels past the screen edge a beacon may sit and still be kept.
const BEACON_SCREEN_MARGIN: i32 = 64;
#[cfg(any(feature = "sealed-interiors", test))]
const SLAB_RADIUS: i32 = 92;
#[cfg(any(feature = "sealed-interiors", test))]
const CROWN_RADIUS: i32 = 172;

/// Conservative test that no beacon triangle can reach the screen: the whole
/// bounding sphere is behind the near plane or beyond one screen edge. A
/// triangle with a corner behind the near plane is already dropped, and one
/// wholly off screen draws nothing, so skipping the beacon changes no pixel.
fn hook_beacon_off_screen(
    camera: WorldCamera,
    view: psx_engine::ViewVertex,
    radius: i32,
    margin: i32,
) -> bool {
    let projection = camera.projection;
    let far = view.z + radius;
    if far < projection.near_z.max(1) {
        return true;
    }
    let f = projection.focal_length;
    let cx = i32::from(projection.screen_x);
    let cy = i32::from(projection.screen_y);
    // A point at view (x, z) lands at cx + x * f / z. Every point of the
    // sphere has z <= far, so a sphere whose smallest x exceeds the edge
    // distance times far / f is wholly past that edge.
    (view.x - radius) * f > (320 + margin - cx) * far
        || (-view.x - radius) * f > (cx + margin) * far
        || (view.y - radius) * f > (cy + margin) * far
        || (-view.y - radius) * f > (240 + margin - cy) * far
}

#[cfg(test)]
mod visibility_tests {
    use super::*;
    use psx_engine::{ViewVertex, Q12};

    #[test]
    fn basalt_shards_close_on_both_sides_of_the_ridge() {
        let mut edges = [[0u8; 10]; 10];
        for side in [0, 2] {
            for pane in PANES {
                let mut ids = pane.map(|k| if k < 6 { k } else { k + side });
                for stone in &ARCH {
                    let [a, b, c] = ids.map(|k| stone.vertices[k].map(i32::from));
                    let area = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
                    assert!(area > 0, "folded facet {ids:?}");
                }
                if side != 0 {
                    ids.swap(1, 2);
                }
                let [a, b, c] = ids;
                for (i, j) in [(a, b), (b, c), (c, a)] {
                    edges[i][j] += 1;
                }
            }
        }
        for (i, row) in edges.iter().enumerate() {
            for (j, &count) in row.iter().enumerate() {
                assert!(count <= 1 && count == edges[j][i], "unpaired edge {i}-{j}");
            }
        }
    }

    #[test]
    fn crown_fits_the_per_stone_visibility_bound() {
        for (i, mesh) in ARCH.iter().enumerate() {
            for v in mesh.vertices {
                let sq = (0..3)
                    .map(|j| (i32::from(v[j]) - i32::from(mesh.center[j])).pow(2))
                    .sum::<i32>();
                assert!(sq <= (mesh.radius - 6).pow(2));
                let (center, half) = if i == 0 {
                    ([0, -23, 7], [36, 66, 36])
                } else {
                    ([88, 126, 58], [132, 80, 55])
                };
                for j in 0..3 {
                    assert!((i32::from(v[j]) - center[j]).abs() <= half[j]);
                }
            }
        }
    }
    #[test]
    fn combat_side_view_rejects_both_parts_but_keeps_a_crown_at_the_edge() {
        let camera = WorldCamera::from_basis(
            WorldProjection::new(160, 120, 205, 64),
            WorldVertex::new(0, 0, 0),
            Q12::ZERO,
            Q12::ONE,
            Q12::ZERO,
            Q12::ONE,
        );
        let core = ViewVertex::new(530, 0, 180);
        assert!(!hook_beacon_off_screen(
            camera,
            core,
            BEACON_RADIUS + 4,
            BEACON_SCREEN_MARGIN
        ));
        assert!(hook_beacon_off_screen(camera, core, SLAB_RADIUS, 4));
        assert!(hook_beacon_off_screen(
            camera,
            ViewVertex::new(592, 158, 268),
            CROWN_RADIUS,
            4
        ));
        // The socket has left the frame, but an arch turned the other
        // way can still have a fragment overhanging the right edge.
        assert!(!hook_beacon_off_screen(
            camera,
            ViewVertex::new(300, 90, 240),
            CROWN_RADIUS,
            4
        ));
    }

    #[test]
    fn projected_part_bounds_keep_any_visible_corner_across_yaw_and_pitch() {
        let mut rejected = 0;
        let mut visible = 0;
        for yaw in (0..4096).step_by(64) {
            let a = Angle::from_q12(yaw);
            for pitch in [0, 380, 3716] {
                let b = Angle::from_q12(pitch);
                let camera = WorldCamera::from_basis(
                    WorldProjection::new(160, 120, 205, 64),
                    WorldVertex::new(0, 0, 0),
                    a.sin(),
                    a.cos(),
                    b.sin(),
                    b.cos(),
                );
                for (half, radius) in [([36, 66, 36], SLAB_RADIUS), ([132, 84, 55], CROWN_RADIUS)] {
                    let [w, h, d] = half;
                    for x in [-510, -170, 0, 170, 510] {
                        for y in [-240, 0, 240] {
                            for z in [-700, -240, -70, 50] {
                                let center = camera.view_vertex(WorldVertex::new(x, y, z));
                                let outside = hook_beacon_off_screen(camera, center, radius, 4);
                                rejected += usize::from(outside);
                                for dx in [-w, w] {
                                    for dy in [-h, h] {
                                        for dz in [-d, d] {
                                            let point = WorldVertex::new(x + dx, y + dy, z + dz);
                                            if let Some(p) = camera.project_world(point) {
                                                if (0..320).contains(&p.sx)
                                                    && (0..240).contains(&p.sy)
                                                {
                                                    visible += 1;
                                                    assert!(
                                                        !outside,
                                                        "yaw {yaw}, pitch {pitch}, {point:?}"
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(visible > 0 && rejected > 0);
    }
}

/// Screen Y grows down. A target behind the camera needs a turn first.
#[cfg(any(test, feature = "stance-exchange"))]
fn arch_direction(x: i32, y: i32, z: i32) -> (i16, i16) {
    if z <= 0 {
        return (if x < 0 { -5 } else { 5 }, 0);
    }
    let scale = x.abs().max(y.abs()).max(1);
    ((5 * x / scale) as i16, (-5 * y / scale) as i16)
}

#[test]
fn arch_compass_tracks_camera_space() {
    assert_eq!(arch_direction(80, 48, 100), (5, -3));
    assert_eq!(arch_direction(-48, -80, 100), (-3, 5));
    assert_eq!(arch_direction(-1, 200, -100), (-5, 0));
    assert_eq!(arch_direction(0, 0, 100), (0, 0));
}
