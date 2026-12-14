//! Optional host GTE replay for checking culling changes against an earlier
//! cook of the same room. Both streams use the same test material, camera,
//! and actual portal list. This checks commands, not GPU timing.
use super::*;

#[test]
#[ignore = "requires a level, paired room chunks and camera-pose CSV"]
fn compare_room_packets() {
    extern crate std;
    use psx_math::int32::isqrt_i32;
    use std::io::{BufWriter, Write};
    use std::{env, fs};
    // Optional stream for byte comparisons across renderer revisions.
    // Keep frame boundaries, including empty draws and repeated poses.
    let mut trace = env::var_os("GRID_PACKET_TRACE")
        .map(|path| BufWriter::new(fs::File::create_new(path).unwrap()));
    // Compare room guards on the same camera and cooked geometry.
    let vertical_margin = env::var("GRID_AFTER_VERTICAL_MARGIN")
        .map(|s| s.parse::<i32>().expect("vertical margin in pixels"))
        .unwrap_or(ViewProjection::DEFAULT.edge_margin);
    let load = |key| aligned_copy(&fs::read(env::var(key).unwrap()).unwrap());
    let level_data = load("GRID_LEVEL");
    let level =
        crate::view::LevelView::parse(words_as_bytes(&level_data, level_data.len() * 4)).unwrap();
    let a = load("GRID_BEFORE");
    let b = load("GRID_AFTER");
    let rooms =
        [&a, &b].map(|bytes| RoomView::parse(words_as_bytes(bytes, bytes.len() * 4)).unwrap());
    let id = rooms[0].col.header.room_id;
    assert_eq!(id, rooms[1].col.header.room_id);
    let origin = level.rooms[id as usize].origin;
    let portals = level.room_portals(id as usize);
    let mut renderer = GridRenderer::for_rooms(rooms.iter());
    let mut walls = [
        crate::render::WallCache::default(),
        crate::render::WallCache::default(),
    ];
    let mut streams = [vec![0; 65536], vec![0; 65536]];
    let mut tail = vec![0; 65536];
    let mut totals = [[0u64; 4]; 2];
    let start: u32 = env::var("GRID_START").unwrap().parse().unwrap();
    let end: u32 = env::var("GRID_END").unwrap().parse().unwrap();
    let mut samples = 0;
    for row in fs::read_to_string(env::var("GRID_POSES").unwrap())
        .unwrap()
        .lines()
    {
        let mut fields = row.split(',');
        let tick: u32 = fields.next().unwrap().parse().unwrap();
        if !(start..end).contains(&tick) {
            continue;
        }
        let [_, _, _, x, y, z, fx, fy, fz]: [i32; 9] =
            core::array::from_fn(|_| fields.next().unwrap().parse().unwrap());
        let (dx, dy, dz) = (x - fx, y - fy, z - fz);
        let radius = isqrt_i32(dx * dx + dz * dz).max(1);
        let len = isqrt_i32(radius * radius + dy * dy).max(1);
        let ratio = |a: i32, b: i32| (a * 4096 / b) as i16;
        let eye = [x - origin[0], y - origin[1], z - origin[2]];
        psx_gte::host::reset();
        scene::set_screen_offset(160 << 16, 120 << 16);
        scene::set_projection_plane(304);
        scene::set_average_z_weights(0x155, 0x100);
        let rotation = crate::render::view_rotation(
            ratio(dy, len),
            ratio(radius, len),
            ratio(dz, radius),
            ratio(-dx, radius),
        );
        let view = load_view_rotation(
            GteVec3I32::new(eye[0] << 12, eye[1] << 12, eye[2] << 12),
            rotation,
        );
        let projection = ViewProjection {
            focal_length: 304,
            ..ViewProjection::DEFAULT
        };
        let lengths = [0, 1].map(|i| {
            let frustum = FrustumPlanes::from_view_with_vertical_margin(
                &view.rotation,
                view.translation,
                projection,
                if i == 0 {
                    projection.edge_margin
                } else {
                    vertical_margin
                },
            );
            let camera = RoomCamera {
                frustum: &frustum,
                view: &view,
                camera: eye,
                screen: [320, 240],
                focal_length: 304,
                sector: level.sector_units() as i32,
                switches: 0,
            };
            let f = renderer.draw_room_through(
                &rooms[i],
                &camera,
                portals,
                &[material(); 256],
                &mut streams[i],
                false,
                &mut |_, _| {},
            );
            assert!(
                !f.overflowed && f.material_missing == 0 && f.rooms_refused == 0,
                "invalid draw at {tick}: {f:?}"
            );
            // The frame arena alternates ends. Compare the used suffix
            // against the forward prefix even across clipping restarts.
            let back = renderer.draw_room_through_cached(
                &rooms[i],
                &camera,
                portals,
                &[material(); 256],
                &mut tail,
                true,
                &mut |_, _| {},
                Some((&mut walls[i], 1, usize::from(id))),
            );
            assert!(
                !back.overflowed
                    && back.packet_words == f.packet_words
                    && tail[tail.len() - back.packet_words..] == streams[i][..f.packet_words],
                "reverse stream mismatch at tick {tick} for room {id}, variant {i}"
            );
            for (counter, value) in totals[i].iter_mut().zip([
                f.quads_visible,
                f.vertices_projected,
                f.screen_culled,
                f.lod_replaced,
            ]) {
                *counter += u64::from(value)
            }
            f.packet_words
        });
        assert!(
            streams[0][..lengths[0]] == streams[1][..lengths[1]],
            "packet mismatch at tick {tick}, lengths {lengths:?}"
        );
        if let Some(writer) = &mut trace {
            writer.write_all(&tick.to_le_bytes()).unwrap();
            writer
                .write_all(&(lengths[0] as u32).to_le_bytes())
                .unwrap();
            for word in &streams[0][..lengths[0]] {
                writer.write_all(&word.to_le_bytes()).unwrap();
            }
        }
        samples += 1;
    }
    if let Some(writer) = &mut trace {
        writer.flush().unwrap();
    }
    assert!(samples > 0 && totals[0][0] > 0, "empty replay");
    std::println!(
        "room {id}, {samples} poses. Quads, vertices, screen rejects, replaced faces {totals:?}"
    );
}
