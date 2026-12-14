//! Normal-playtest ownership of one cooked sector-grid world.
//!
//! The level core is read off the disc at boot and the room chunks are
//! streamed off `WORLD.PAK` into a page pool as the player moves: the
//! executable embeds no level data. Rooms are `psx-grid` chunks held in a
//! resident set (rooms are added as they arrive and removed when evicted, a
//! missing room is a solid box), collision is the
//! native per-sector provider, draw range and entity activation are walk
//! distances over the portal graph, the sky gate is a per-cell flag, and
//! drawing is the row-span grid renderer.

use core::fmt;
use psx_engine::OtFrameDepth;

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use psx_engine::{
    commit_body_step_with_trace_provider, trace_collision, BodyStep, CharacterBlockerTraceProvider,
    CharacterCollisionAabb, CharacterCollisionCylinder, CharacterMotorConfig, CharacterMotorFrame,
    CharacterMotorInput, CharacterMotorState, CollisionQueryError, CollisionTrace,
    CollisionTraceQuery, OtFrame, PrimitivePacketArena, RoomPoint, ThirdPersonCameraConfig,
    ThirdPersonCameraFrame, ThirdPersonCameraInput, ThirdPersonCameraState,
    ThirdPersonCameraTarget, WorldCamera,
};
use psx_game_runtime::cd_stream::{
    read_world_chunk_blocking, read_world_pack_entries_blocking, CdController, WorldChunkInfo,
    ROOM_CHUNK_STATUS_OK,
};
use psx_game_runtime::destructibles::RuntimeDestructibles;
use psx_game_runtime::grid_stream::{wanted_room, DiscTransport, GridStreamer};
use psx_grid::collision::{GridTraceProvider, TraceMemo};
use psx_grid::contents::{contents_of_liquid_kind, LiquidContentsSample, CONTENTS_EMPTY};
#[cfg(target_arch = "mips")]
use psx_grid::render::load_gte_clip_planes;
use psx_grid::render::{
    classic_far_depth, load_view_rotation, plan_axes, FrustumPlanes, GridFrame, GridPhase,
    GridRenderer, RoomCamera, ViewProjection, ViewTransform, CLIP_ALL_PLANES,
};
#[cfg(feature = "far-skin")]
use psx_grid::render::{SkinCamera, SkinRenderer};
use psx_grid::stream::{room_at, StreamWindow, Want};
use psx_grid::{FormatError, LevelView, ResidentRooms, RoomActivity, RoomView, LEVEL_HAS_LIQUIDS};
use psx_gte::math::Vec3I32 as GteVec3I32;
use psx_gte::scene;
use psx_level::world_object_flags;
use psx_residency::{CategoryConfig, Class, Wanted};

use crate::generated::{
    GRID_ROOM_COUNT, GRID_ROOM_ENTRIES, GRID_ROOM_POOL_PAGES, WORLD_PACK_START_LBA,
};
use crate::grid_materials::{animate_materials, bind_pending, bind_uploaded, Pending};
use crate::level_data::WORLD_OBJECTS;
use crate::world_common::{
    view_camera, world_view_rotation, CountingTraceProvider, VisibilityBounds,
};
use crate::world_objects_runtime::WorldObjectVisibility;
use crate::{telemetry, PROJECTION};
use psx_grid::render::GridMaterial;

/// Rooms the residency table tracks at once: never more rooms than pages, and
/// never more than the level has, nor more than the cook found any wanted set
/// holding (with slack: `GRID_ROOM_ENTRIES`), plus slack for a room backing off
/// after a failed read. Every lookup in the table walks it, so a Citadel's 150
/// entries cost a streamer step several times what its busiest set needs.
const ROOM_ENTRIES: usize = {
    let by_pool = if GRID_ROOM_COUNT < GRID_ROOM_POOL_PAGES {
        GRID_ROOM_COUNT
    } else {
        GRID_ROOM_POOL_PAGES
    };
    (if GRID_ROOM_ENTRIES < by_pool {
        GRID_ROOM_ENTRIES
    } else {
        by_pool
    }) + 2
};

/// Slots the resident table is made with beyond the cook's busiest set.
const RESIDENT_SPARE_SLOTS: usize = 5;

/// Sectors, at the end of the drawn radius, over which the card of a room
/// drawn whole fades in behind it.
const CARD_OVERLAP_SECTORS: i32 = 1;

/// Sectors within which `card-trace` holds every room in view to be covered, by its geometry
/// or by its card, whatever radius the level draws whole to.
#[cfg(feature = "card-trace")]
const COVER_CHECK_SECTORS: i32 = 12;

/// Ticks an unchanged wanted set goes without a streamer step while reads are
/// in flight and none has finished.
const STEP_EVERY_TICKS: u8 = 8;

/// Words of the room pool, 512 to a 2 KiB page.
const ROOM_POOL_WORDS: usize = GRID_ROOM_POOL_PAGES * 512;

/// The page memory room chunks are read into: all zero, so it costs the
/// executable nothing.
static mut ROOM_POOL: [u32; ROOM_POOL_WORDS] = [0; ROOM_POOL_WORDS];

/// The residency state of the room pool.
static mut ROOM_STREAMER: GridStreamer<ROOM_ENTRIES, DiscTransport> = GridStreamer::new();

/// Ticks between sight-line tests of one model instance.
const VIEW_REFRESH_TICKS: u32 = 4;

fn box_contains(min: [i32; 3], max: [i32; 3], point: [i32; 3]) -> bool {
    (0..3).all(|axis| point[axis] >= min[axis] && point[axis] <= max[axis])
}

#[derive(Debug)]
pub(super) enum GridRuntimeInitError {
    /// The core (chunk 0 of `WORLD.PAK`) could not be read; the status is a
    /// `cd_stream` status code.
    NoCore(u32),
    /// The level's records chunk did not decode (another version, or damage).
    Records,
    Level(FormatError),
    NoMaterials,
    Collision,
}

impl fmt::Display for GridRuntimeInitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCore(status) => {
                write!(
                    formatter,
                    "grid level core unreadable from the disc: status {status}"
                )
            }
            Self::Level(e) => write!(formatter, "grid level core refused: {e}"),
            Self::Records => formatter.write_str("grid level records chunk refused"),
            Self::NoMaterials => formatter.write_str("grid level has no materials"),
            Self::Collision => formatter.write_str("grid collision could not be built"),
        }
    }
}

/// A shutter only seals an end-wall opening if the whole portal fits.
/// Inside the slab the camera may see through its near-clipped face.
#[cfg(feature = "opaque-shutters")]
fn shutter_covers(
    eye_z: i32,
    (lo, hi): ([i32; 3], [i32; 3]),
    min: [i32; 3],
    max: [i32; 3],
) -> bool {
    min[2] == max[2]
        && (eye_z < lo[2] || eye_z > hi[2])
        && (0..3).all(|a| lo[a] <= min[a] && hi[a] >= max[a])
}

#[cfg(feature = "opaque-shutters")]
fn sealed_panel(
    p: &psx_grid::Portal,
    origin: [i32; 3],
    (lo, hi): ([i32; 3], [i32; 3]),
) -> bool {
    p.v.iter().all(|v| {
        v[2] == p.v[0][2]
            && (0..3).all(|k| {
                let value = origin[k] + i32::from(v[k]);
                lo[k] <= value && value <= hi[k]
            })
    })
}

/// For a sealed room with openings only on its Z ends, rays from outside
/// must enter through the facing end. Leave side openings and seams alone.
#[cfg(all(feature = "sealed-interiors", feature = "opaque-shutters"))]
fn facing_end_sealed(
    eye_z: i32,
    origin: [i32; 3],
    end_z: i32,
    panels: &[psx_grid::Portal],
    slabs: &[Option<([i32; 3], [i32; 3])>],
) -> bool {
    let near = if eye_z > end_z {
        end_z
    } else if eye_z < origin[2] {
        origin[2]
    } else {
        return false;
    };
    for &(lo, hi) in slabs.iter().flatten() {
        if near < lo[2] || near > hi[2] || (lo[2]..=hi[2]).contains(&eye_z) {
            continue;
        }
        let mut seen = false;
        for panel in panels {
            let z = origin[2] + i32::from(panel.v[0][2]);
            if z == near {
                if !sealed_panel(panel, origin, (lo, hi)) {
                    return false;
                }
                seen = true;
            } else if (z != origin[2] && z != end_z)
                || panel.v.iter().any(|v| v[2] != panel.v[0][2])
            {
                return false;
            }
        }
        return seen;
    }
    false
}

/// A closed shutter can cover one aisle while a neighbouring aisle stays
/// open. Trim covered end panels without copying the portal list. A panel
/// in the middle remains visible, as does the last opening on each wall.
#[cfg(feature = "opaque-shutters")]
fn open_panels(
    mut panels: &[psx_grid::Portal],
    origin: [i32; 3],
    eye_z: i32,
    shutter: Option<([i32; 3], [i32; 3])>,
) -> &[psx_grid::Portal] {
    let Some((lo, hi)) = shutter else {
        return panels;
    };
    if (lo[2]..=hi[2]).contains(&eye_z) {
        return panels;
    }
    while let Some((p, rest)) = panels.split_last() {
        if !sealed_panel(p, origin, (lo, hi)) || !rest.iter().any(|r| r.v[0][2] == p.v[0][2]) {
            break;
        }
        panels = rest;
    }
    panels
}

fn object_frustum(camera: WorldCamera, mut projection: ViewProjection) -> FrustumPlanes {
    // Match the room pass's axis remap and view scale. The boxes here
    // are eye-relative, so the translation stays zero.
    let view = load_view_rotation(GteVec3I32::ZERO, world_view_rotation(camera));
    projection.focal_length = camera.projection.focal_length;
    projection.half_width = i32::from(camera.projection.screen_x) + 8;
    projection.half_height = i32::from(camera.projection.screen_y) + 8;
    FrustumPlanes::at_eye(&view.rotation, projection)
}

pub(super) struct GridRuntime {
    level: LevelView<'static>,
    /// The rooms in memory right now: the ones the streamer has read off the
    /// disc and installed, and not yet evicted.
    resident: ResidentRooms<'static>,
    activity: RoomActivity,
    /// The rooms the level wants resident around the player and the camera.
    window: StreamWindow,
    /// The stamp of the wanted set `settled` was reached for, and whether the
    /// lead ring was held back then.
    wanted_seen: Option<(u32, bool)>,
    /// Ticks since the streamer last stepped with the wanted set unchanged.
    idle_ticks: u8,
    wanted_res: Vec<Wanted>,
    /// Room the player was last found in by the core alone, the search hint.
    stream_hint: usize,
    /// Need rooms not resident when the last [`Self::stream`] ended.
    need_missing: u32,
    /// The wanted set (rooms and classes, in any order) that the streamer
    /// last left with every room resident and no read in flight. The same set
    /// again has nothing to read, evict or install, so the step is skipped.
    settled: Option<u32>,
    /// Windows in which a need room was missing after the world was first
    /// ready: the player met a solid box where a room should be.
    late_short_windows: u32,
    /// Set once the first need set was resident.
    streamed_once: bool,
    renderer: GridRenderer,
    walls: psx_grid::render::WallCache,
    /// State of the level's visual switches this frame, bit `i` set while
    /// slot `i` is on (`psx_grid::visual_switch`). Planes and meshes a logic
    /// record switches off are skipped.
    visual_switches: u32,
    #[cfg(feature = "opaque-shutters")]
    pub(super) shutter: Option<([i32; 3], [i32; 3])>,
    #[cfg(all(feature = "sealed-interiors", feature = "opaque-shutters"))]
    pub(super) room_shutters: [Option<([i32; 3], [i32; 3])>; 3],
    /// Every resident room's materials were bound when the set last changed.
    materials_epoch: Option<u32>,
    /// Scratch of [`bind_pending`].
    material_scratch: Vec<Pending>,
    /// Bindings of the level materials whose textures the loading screen
    /// uploaded (`grid_materials::bind_uploaded`), indexed like the level's
    /// materials; empty until it does, cleared with the VRAM they name.
    uploaded_materials: Vec<Option<GridMaterial>>,
    projection: ViewProjection,
    /// Room the observer was last found in, the search hint.
    room_hint: usize,
    /// Last successful room_of query. The hint wins ties for repeated queries.
    room_query: Option<([i32; 3], u32)>,
    /// Scratch: rooms within the draw distance, then the ones that touch the
    /// frustum.
    draw_scratch: Vec<usize>,
    visible_scratch: Vec<usize>,
    /// Per room, whether the frame draws it whole (the skin covers the rest).
    #[cfg(feature = "far-skin")]
    skin_skip: Vec<bool>,
    #[cfg(feature = "far-skin")]
    skin: SkinRenderer,
    /// Per room, whether the frame draws it whole (no far card then).
    card_skip: Vec<bool>,
    last_world_packet_words: usize,
    camera_traces: u32,
    /// Traces the motor and the camera asked of the world lately, so a
    /// request repeated within a tick, or while nothing moves, is not walked
    /// again.
    trace_memo: TraceMemo,
    /// Sight-line cache for [`Self::visible_view_bounds_mask`].
    // psx-numeric-allow-next-line: one bit per model instance, the caller's mask width
    view_known: u64,
    // psx-numeric-allow-next-line: one bit per model instance, the caller's mask width
    view_seen: u64,
    view_phase: u32,
}

impl GridRuntime {
    /// Read the level off the disc: the core (chunk 0 of `WORLD.PAK`) is kept
    /// for [`Self::load_manifest`], the level's own records (chunk 1) are
    /// decoded and installed (`level_data`). Idempotent; the first hook of the
    /// scene calls it ([`Playtest::on_enter_state`]): the front end's resource
    /// sets (the sky among them) run before the scene's own `init` and read
    /// those tables.
    #[cfg_attr(target_arch = "mips", optimize(size))]
    pub(super) fn read_level(cd: &mut CdController) -> Result<(), GridRuntimeInitError> {
        if crate::level_data::core_kept() {
            return Ok(());
        }
        crate::game_trace("editor-playtest: level read begin");
        // The core (chunk 0), the level's own records (chunk 1) and the first room chunk
        // (chunk 2; room records count their sector from it). The manifest says where the cook
        // put them, which saves the read of the pack's header (a seek to the far end of the
        // pack); a manifest without them (all zero) sends the load to the header.
        let mut found = [WorldChunkInfo::EMPTY; 3];
        if crate::generated::WORLD_PACK_FIRST_CHUNKS[0][2] != 0 {
            for (info, at) in found
                .iter_mut()
                .zip(crate::generated::WORLD_PACK_FIRST_CHUNKS)
            {
                *info = WorldChunkInfo {
                    sector_offset: at[0],
                    sector_count: at[1],
                    byte_size: at[2] as usize,
                    checksum: at[3],
                };
            }
        } else {
            let status =
                read_world_pack_entries_blocking(cd, WORLD_PACK_START_LBA, &[0, 1, 2], &mut found);
            if status != ROOM_CHUNK_STATUS_OK {
                return Err(GridRuntimeInitError::NoCore(status));
            }
        }
        let [core_info, records_info, first_room] = found;
        let core = Self::read_chunk(cd, core_info)?;
        // The records chunk is only read to be decoded (the decoded tables and strings are
        // copies), so it goes into the room pool, which no room uses until the streamer starts,
        // rather than onto the heap for good.
        let words = records_info.byte_size.div_ceil(4);
        // SAFETY: the pool is untouched until `from_core` starts the streamer, and nothing
        // decoded from it keeps a reference into it.
        let records: &'static [u8] = unsafe {
            let pool = &mut *core::ptr::addr_of_mut!(ROOM_POOL);
            let Some(scratch) = pool.get_mut(..words) else {
                return Err(GridRuntimeInitError::Records);
            };
            let read = read_world_chunk_blocking(cd, WORLD_PACK_START_LBA, records_info, scratch);
            if read.status != ROOM_CHUNK_STATUS_OK || read.bytes != records_info.byte_size {
                return Err(GridRuntimeInitError::NoCore(read.status));
            }
            core::slice::from_raw_parts(scratch.as_ptr().cast::<u8>(), records_info.byte_size)
        };
        let records =
            psx_level::wire::LevelRecords::decode(records).ok_or(GridRuntimeInitError::Records)?;
        crate::level_data::install(records);
        crate::level_data::keep_core(core, WORLD_PACK_START_LBA + first_room.sector_offset);
        Ok(())
    }

    /// A runtime over the level core [`Self::read_level`] kept, with no room
    /// resident yet: [`Self::stream`] reads the ones around the player, and the
    /// loading screen waits for them ([`Self::rooms_ready`]).
    pub(super) fn load_manifest() -> Result<Self, GridRuntimeInitError> {
        crate::game_trace("editor-playtest: grid manifest begin");
        let (core, base_lba) =
            crate::level_data::take_core().ok_or(GridRuntimeInitError::NoCore(0))?;
        Self::from_core(core, base_lba)
    }

    /// Read one chunk of `WORLD.PAK` whole into memory that lives for the run,
    /// word aligned.
    fn read_chunk(
        cd: &mut CdController,
        info: WorldChunkInfo,
    ) -> Result<&'static [u8], GridRuntimeInitError> {
        let mut words = vec![0u32; info.byte_size.div_ceil(4)];
        let read = read_world_chunk_blocking(cd, WORLD_PACK_START_LBA, info, &mut words);
        if read.status != ROOM_CHUNK_STATUS_OK || read.bytes != info.byte_size {
            return Err(GridRuntimeInitError::NoCore(read.status));
        }
        let words: &'static [u32] = Box::leak(words.into_boxed_slice());
        // SAFETY: a `u32` slice is valid as bytes, `byte_size` is within it.
        Ok(unsafe { core::slice::from_raw_parts(words.as_ptr().cast::<u8>(), info.byte_size) })
    }

    /// A runtime over the level core `core` (word aligned), with room records
    /// read from `base_lba + pack_sector`.
    fn from_core(core: &'static [u8], base_lba: u32) -> Result<Self, GridRuntimeInitError> {
        let level = LevelView::parse(core).map_err(GridRuntimeInitError::Level)?;
        level.validate_full().map_err(GridRuntimeInitError::Level)?;
        if level.materials.is_empty() {
            return Err(GridRuntimeInitError::NoMaterials);
        }
        let mut resident = ResidentRooms::new(level).ok_or(GridRuntimeInitError::Collision)?;
        if let Some(flood) = level.flood.filter(|flood| flood.peak_rooms > 0) {
            // The cook's busiest set carries its own slack, and a walk still kept more rooms (15
            // slots for 14 on one tape, 25 on the 0851 tape): the table is made for everything
            // the streamer tracks (`ROOM_ENTRIES`) once. A table that grows takes a block of 4 to
            // 7 KB of a heap that never gives one back, and the heap has about 10 KB to spare.
            resident.reserve_rooms(
                ROOM_ENTRIES.max(usize::from(flood.peak_rooms) + RESIDENT_SPARE_SLOTS),
            );
        }
        // Scratch comes from the core's maxima, so it is right whichever
        // rooms are resident.
        let renderer = GridRenderer::with_maxima(&level.maxima());
        let projection = ViewProjection {
            #[cfg(feature = "grid-far-rows")]
            far_world: match level.header.draw_far {
                0 => i32::MAX,
                cells => i32::from(cells) * level.sector_units() as i32,
            },
            focal_length: PROJECTION.focal_length,
            half_width: i32::from(PROJECTION.screen_x),
            half_height: i32::from(PROJECTION.screen_y),
            ..ViewProjection::DEFAULT
        };
        let window = StreamWindow::new(&level);
        // An unwanted room farther than the lead radius is a free victim; one
        // inside the hysteresis band (a quarter of the radius, or eight
        // sectors) goes last, so a doorway cannot make two rooms thrash.
        let lead = u32::try_from(window.lead_radius().min(1 << 27)).unwrap_or(0);
        let keep_radius = CategoryConfig::keep_radius_for(lead, level.sector_units() * 8);
        // SAFETY: the pool is a static used only here, once; the streamer owns
        // it from now on.
        unsafe {
            (*core::ptr::addr_of_mut!(ROOM_STREAMER)).start(
                &mut *core::ptr::addr_of_mut!(ROOM_POOL),
                base_lba,
                keep_radius,
            );
        }
        crate::game_trace("editor-playtest: grid runtime assemble");
        Ok(Self {
            level,
            resident,
            activity: RoomActivity::sharing(&level, window.walk_scratch()),
            window,
            wanted_seen: None,
            idle_ticks: 0,
            wanted_res: Vec::new(),
            settled: None,
            visual_switches: 0,
            #[cfg(feature = "opaque-shutters")]
            shutter: None,
            #[cfg(all(feature = "sealed-interiors", feature = "opaque-shutters"))]
            room_shutters: [None; 3],
            stream_hint: 0,
            need_missing: u32::MAX,
            late_short_windows: 0,
            streamed_once: false,
            renderer,
            walls: Default::default(),
            materials_epoch: None,
            material_scratch: Vec::new(),
            uploaded_materials: Vec::new(),
            projection,
            room_hint: 0,
            room_query: None,
            draw_scratch: Vec::new(),
            visible_scratch: Vec::new(),
            #[cfg(feature = "far-skin")]
            skin_skip: Vec::new(),
            #[cfg(feature = "far-skin")]
            skin: SkinRenderer::new(),
            card_skip: Vec::new(),
            last_world_packet_words: 0,
            camera_traces: 0,
            trace_memo: TraceMemo::new(),
            view_known: 0,
            view_seen: 0,
            view_phase: 0,
        })
    }

    // ------------------------------------------------------------------
    // The resident set
    // ------------------------------------------------------------------

    fn streamer() -> &'static mut GridStreamer<ROOM_ENTRIES, DiscTransport> {
        // SAFETY: the guest is single threaded and no interrupt touches the
        // streamer; each call site uses the borrow before the next call.
        unsafe { &mut *core::ptr::addr_of_mut!(ROOM_STREAMER) }
    }

    /// Make room `room` resident from its chunk bytes. Its materials are
    /// bound by the next [`Self::refresh_materials`] and it is not drawn
    /// before that. (The stream inserts through its install callback; this is
    /// the same step for the tests.)
    #[cfg_attr(not(test), allow(dead_code))]
    fn add_room(&mut self, room: usize, bytes: &'static [u8]) -> bool {
        let Ok(view) = RoomView::parse(bytes) else {
            return false;
        };
        if self.resident.insert(room, view).is_err() {
            return false;
        }
        self.materials_epoch = None;
        true
    }

    /// Drop room `room` from memory. Bodies and traces meet a solid box where
    /// it was; nothing draws or activates in it.
    #[cfg_attr(not(test), allow(dead_code))]
    fn remove_room(&mut self, room: usize) -> bool {
        self.materials_epoch = None;
        self.resident.remove(room).is_some()
    }

    /// Keep the rooms around the player and the camera resident: ask the
    /// streamer for the need set and the lead ring, evict what it gives up,
    /// and install at most one landed room. Call once per fixed tick.
    ///
    /// `demand_only` holds the lead ring back (no read the player does not
    /// need now), for the moments a read would cost something else: combat
    /// music is playing and a read would pause it.
    pub(super) fn stream(&mut self, player: [i32; 3], camera: Option<[i32; 3]>, demand_only: bool) {
        telemetry::stage_begin(telemetry::stage::CD_ROOM_CHUNK_LOAD);
        self.stream_inner(player, camera, demand_only);
        telemetry::stage_end(telemetry::stage::CD_ROOM_CHUNK_LOAD);
        self.report_residency();
    }

    /// Publish which rooms are resident, every tick (the streamer's own counters are written only
    /// on a step, which a settled level skips): the count, the set as a bitset of room indices
    /// (rooms 0..63) and the room the player is in. This is the telemetry log's proof that a
    /// level of separate pieces keeps only the player's piece in memory.
    fn report_residency(&self) {
        let (mut mask_lo, mut mask_hi) = (0u32, 0u32);
        for slot in self.resident.iter() {
            match slot.room {
                room @ 0..=31 => mask_lo |= 1 << room,
                room @ 32..=63 => mask_hi |= 1 << (room - 32),
                _ => {}
            }
        }
        telemetry::counter(
            telemetry::counter::ROOM_STREAM_RESIDENT_SLOTS,
            self.resident.len() as u32,
        );
        telemetry::counter(telemetry::counter::ROOM_STREAM_RESIDENT_MASK_LO, mask_lo);
        telemetry::counter(telemetry::counter::ROOM_STREAM_RESIDENT_MASK_HI, mask_hi);
        telemetry::counter(
            telemetry::counter::ROOM_PLAYER_ROOM_INDEX,
            self.stream_hint as u32,
        );
    }

    /// Plan distance inside which a room is drawn whole for certain, so the stream keeps its
    /// card's view up to date only outside it: two sectors inside the drawn radius.
    #[cfg(feature = "cd-stream-bench")]
    pub(super) fn card_hold_near(&self) -> i32 {
        let sector = self.level.sector_units() as i32;
        self.level.flood.map_or(0, |flood| {
            (i32::from(flood.near_radius) - 2).max(0) * sector
        })
    }

    /// The room the player was last found in.
    pub(super) fn player_room(&self) -> usize {
        self.stream_hint
    }

    fn stream_inner(&mut self, player: [i32; 3], camera: Option<[i32; 3]>, demand_only: bool) {
        let player_room = room_at(&self.level, self.stream_hint, player);
        if let Some(room) = player_room {
            self.stream_hint = room;
        }
        let camera_room = camera.and_then(|at| room_at(&self.level, self.stream_hint, at));
        let stamp = self.window.refresh(
            &self.level,
            player_room.map(|room| (room, player)),
            camera.zip(camera_room).map(|(at, room)| (room, at)),
        );
        // The same wanted set again, after the streamer left every room of it
        // resident: nothing to read, evict or install.
        let same = self.wanted_seen == Some((stamp, demand_only));
        if same && self.settled.is_some() {
            return;
        }
        if same {
            // The set has not changed but the streamer is still at work: a
            // read is in flight, or a room waits for a free slot. A step then
            // only polls the reads and tries again, which a step costs a good
            // deal for (every wanted room is looked up in the residency table).
            // Poll the reads cheaply instead, and step when one finished, a
            // landed room waits to be installed, or a while has passed.
            self.idle_ticks = self.idle_ticks.saturating_add(1);
            if self.idle_ticks < STEP_EVERY_TICKS && !Self::streamer().has_work(&mut DiscTransport)
            {
                if self.need_missing != 0 && self.streamed_once {
                    self.late_short_windows = self.late_short_windows.saturating_add(1);
                }
                return;
            }
        }
        self.idle_ticks = 0;
        self.wanted_seen = Some((stamp, demand_only));
        self.wanted_res.clear();
        for wanted in self.window.wanted_set() {
            if demand_only && wanted.want == Want::Lead {
                continue;
            }
            if self.wanted_res.len() == ROOM_ENTRIES {
                break;
            }
            let class = match wanted.want {
                Want::Need => Class::Demand,
                Want::Lead => Class::Lead,
            };
            self.wanted_res.push(wanted_room(
                wanted.room,
                class,
                wanted.distance.max(0) as u32,
            ));
        }
        // Order-free signature of the set: the order follows distances, which
        // change every tick the observer moves.
        let signature = self
            .wanted_res
            .iter()
            .fold(self.wanted_res.len() as u32, |sig, w| {
                let key = u32::from(w.key.index() as u16) << 1 | u32::from(w.class == Class::Lead);
                sig ^ key
                    .wrapping_add(1)
                    .wrapping_mul(0x9E37_79B1)
                    .rotate_left(13)
            });
        if self.settled == Some(signature) {
            return;
        }
        let streamer = Self::streamer();
        let window = &self.window;
        let mut evicted = false;
        let resident = &mut self.resident;
        let summary = streamer.step(
            &mut DiscTransport,
            self.level.rooms,
            &self.wanted_res,
            &|room| window.distance_of(room),
            &mut |room| {
                evicted |= resident.remove(usize::from(room)).is_some();
            },
        );
        telemetry::counter(telemetry::counter::CD_ROOM_CHUNK_LOADS, summary.issued);
        // What the step saw, for the profile: the wanted list it was given
        // (zero on a tick that skipped the step), the wanted rooms not yet
        // resident, and the reads in flight.
        telemetry::counter(
            telemetry::counter::ROOM_STREAM_PREFETCH_REQUESTS,
            self.wanted_res.len() as u32,
        );
        telemetry::counter(telemetry::counter::ROOM_STREAM_MISSES, summary.missing);
        telemetry::counter(
            telemetry::counter::ROOM_STREAM_PENDING_LOADS,
            summary.in_flight,
        );
        self.settled = (summary.missing == 0 && summary.in_flight == 0).then_some(signature);
        let mut installed = false;
        let resident = &mut self.resident;
        streamer.install_next(&mut |room, bytes| {
            let Ok(view) = RoomView::parse(bytes) else {
                return false;
            };
            installed = resident.insert(usize::from(room), view).is_ok();
            installed
        });
        telemetry::counter(telemetry::counter::ROOM_STREAM_EVICTIONS, summary.evicted);
        telemetry::counter(
            telemetry::counter::ROOM_STREAM_RESIDENT_SLOTS,
            self.resident.len() as u32,
        );
        if evicted || installed {
            self.materials_epoch = None;
        }
        if installed {
            telemetry::counter(telemetry::counter::CD_ROOM_CHUNK_HITS, 1);
        }
        self.need_missing = self
            .window
            .wanted_set()
            .iter()
            .filter(|w| w.want == Want::Need && !self.resident.contains(usize::from(w.room)))
            .count() as u32;
        if self.need_missing == 0 {
            self.streamed_once = true;
        } else if self.streamed_once {
            self.late_short_windows = self.late_short_windows.saturating_add(1);
        }
    }

    /// The rooms in memory, whose cooked light probes light the models
    /// ([`psx_game_runtime::room_lighting::RuntimeRoomLighting::probes`]).
    pub(super) fn light_probes(&self) -> &ResidentRooms<'static> {
        &self.resident
    }

    /// Whether every room the level wants resident now is: the loading screen
    /// waits for it, and nothing draws a hole while it holds.
    pub(super) fn rooms_ready(&self) -> bool {
        self.need_missing == 0
    }

    /// Rooms in memory.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn resident_rooms(&self) -> usize {
        self.resident.len()
    }

    /// The stream's state as numbers, for the sim-trace log: rooms resident,
    /// rooms installed so far, evicted, reads in flight, pages in use, need
    /// rooms missing now, windows that were short after the first fill, reads
    /// the transport lost, installs refused.
    #[cfg(feature = "sim-trace")]
    pub(super) fn stream_snapshot(&self) -> [i32; 9] {
        let streamer = Self::streamer();
        let counters = streamer.counters();
        [
            self.resident.len() as i32,
            counters.installed as i32,
            streamer.totals().evictions as i32,
            streamer.in_flight() as i32,
            streamer.pages_in_use() as i32,
            self.need_missing.min(1 << 20) as i32,
            self.late_short_windows as i32,
            counters.failed_reads as i32,
            counters.failed_installs as i32,
        ]
    }

    // ------------------------------------------------------------------
    // Rooms, activation, visibility
    // ------------------------------------------------------------------

    // The object, actor and room passes share an eye, even when the packet
    // fence changes their order. A stream change invalidates slab selection.
    fn observer_room(&self, point: [i32; 3]) -> Option<usize> {
        if self.room_query == Some((point, self.resident.epoch())) {
            return Some(self.room_hint);
        }
        Some(
            self.resident
                .collision()
                .locate(self.room_hint, point)?
                .room,
        )
    }

    /// Room containing `point`, updating the search hint.
    fn room_of(&mut self, point: [i32; 3]) -> Option<usize> {
        let room = self.observer_room(point)?;
        self.room_hint = room;
        self.room_query = Some((point, self.resident.epoch()));
        Some(room)
    }

    /// The resident room fighter `point` stands in, searched from that
    /// fighter's own `hint` (updated; the player's search stays with the
    /// stream). None while the fighter's room is not resident.
    /// Changes whenever a room streams in or out.
    pub(super) fn residency_epoch(&self) -> u32 {
        self.resident.epoch()
    }

    pub(super) fn fighter_room(&self, hint: &mut u16, point: [i32; 3]) -> Option<usize> {
        let located = self
            .resident
            .collision()
            .locate(usize::from(*hint), point)?;
        *hint = located.room.min(usize::from(u16::MAX)) as u16;
        Some(located.room)
    }

    /// Refresh the activation search around `observer`. Returns whether the
    /// observer is inside the world at all.
    fn activate(&mut self, observer: RoomPoint) -> bool {
        let at = [observer.x, observer.y, observer.z];
        let Some(room) = self.room_of(at) else {
            return false;
        };
        telemetry::stage_begin(telemetry::stage::SIM_ROOM_TRACK);
        self.activity.track_player(&self.level, room, at);
        telemetry::stage_end(telemetry::stage::SIM_ROOM_TRACK);
        true
    }

    fn point_active(&mut self, point: [i32; 3]) -> bool {
        self.resident
            .collision()
            .locate(self.room_hint, point)
            .is_some_and(|l| self.activity.room_active(&self.resident, l.room))
    }

    fn bounds_active(&self, min: [i32; 3], max: [i32; 3]) -> bool {
        self.activity.active_rooms(&self.resident).any(|room| {
            let (rmin, rmax) = self.level.room_bounds(room);
            (0..3).all(|axis| min[axis] <= rmax[axis] && max[axis] >= rmin[axis])
        })
    }

    /// Like [`Self::activate`], for a camera position: the camera and the
    /// player keep separate searches.
    fn activate_camera(&mut self, observer: RoomPoint) -> bool {
        let at = [observer.x, observer.y, observer.z];
        let Some(room) = self.room_of(at) else {
            return false;
        };
        self.activity.track_camera(&self.level, room, at);
        true
    }

    fn camera_bounds_active(&self, min: [i32; 3], max: [i32; 3]) -> bool {
        self.activity
            .camera_active_rooms(&self.resident)
            .any(|room| {
                let (rmin, rmax) = self.level.room_bounds(room);
                (0..3).all(|axis| min[axis] <= rmax[axis] && max[axis] >= rmin[axis])
            })
    }

    // psx-numeric-allow-next-line: one bit per queried point; the width IS the caller's point capacity
    pub(super) fn visible_points_mask(&mut self, observer: RoomPoint, points: &[[i32; 3]]) -> u64 {
        if !self.activate(observer) {
            return 0;
        }
        // psx-numeric-allow-next-line: one bit per queried item; the width IS the caller's capacity; bit ops only
        let mut mask = 0u64;
        for (index, point) in points.iter().enumerate().take(64) {
            if self.point_active(*point) {
                // psx-numeric-allow-next-line: one bit per queried item; the width IS the caller's capacity; bit ops only
                mask |= 1u64 << index;
            }
        }
        mask
    }

    // psx-numeric-allow-next-line: one bit per queried bounds; the width IS the caller's capacity
    pub(super) fn visible_bounds_mask(
        &mut self,
        observer: RoomPoint,
        bounds: &[VisibilityBounds],
        // psx-numeric-allow-next-line: bit per bounds known to be in no resident room; never tested
        skip: u64,
        // psx-numeric-allow-next-line: one bit per queried bounds; return width is the caller's fixed capacity
    ) -> u64 {
        if !self.activate(observer) {
            return 0;
        }
        // psx-numeric-allow-next-line: one bit per queried item; the width IS the caller's capacity; bit ops only
        let mut mask = 0u64;
        for (index, b) in bounds.iter().enumerate().take(64) {
            // psx-numeric-allow-next-line: one bit per queried item; the width IS the caller's capacity; bit ops only
            if skip & (1u64 << index) == 0 && self.bounds_active(b.min(), b.max()) {
                // psx-numeric-allow-next-line: one bit per queried item; the width IS the caller's capacity; bit ops only
                mask |= 1u64 << index;
            }
        }
        mask
    }

    /// Render and targeting visibility for model instances: in an active room
    /// and seen along a straight line from the player's body or from the
    /// camera. An actor hidden behind a pillar costs nothing to draw.
    // psx-numeric-allow-next-line: one bit per queried bounds; the width IS the caller's capacity
    pub(super) fn visible_view_bounds_mask(
        &mut self,
        observer: RoomPoint,
        eye: RoomPoint,
        bounds: &[VisibilityBounds],
        // The bounds to test, by index; the rest are not visible.
        indices: impl Iterator<Item = usize>,
        // psx-numeric-allow-next-line: bit per bounds that gets a sight-line test; the others are visible in an active room
        sight_tested: u64,
        // psx-numeric-allow-next-line: one bit per queried bounds; return width is the caller's fixed capacity
    ) -> u64 {
        if !self.activate(observer) {
            return 0;
        }
        let from_body = [observer.x, observer.y, observer.z];
        let from_eye = [eye.x, eye.y, eye.z];
        let phase = self.view_phase;
        self.view_phase = phase.wrapping_add(1);
        // psx-numeric-allow-next-line: one bit per queried item; the width IS the caller's capacity; bit ops only
        let mut mask = 0u64;
        for index in indices {
            let Some(b) = bounds.get(index).filter(|_| index < 64) else {
                continue;
            };
            // psx-numeric-allow-next-line: one bit per model instance, the caller's mask width
            let bit = 1u64 << index;
            let (min, max) = (b.min(), b.max());
            if !self.bounds_active(min, max) {
                continue;
            }
            if sight_tested & bit == 0 {
                mask |= bit;
                continue;
            }
            // Sight lines are the expensive part: each instance is re-tested
            // on its own turn and keeps the last answer in between, so an
            // actor reappears within a few ticks of stepping out of cover.
            let due = self.view_known & bit == 0
                || (phase.wrapping_add(index as u32) % VIEW_REFRESH_TICKS == 0);
            if due {
                let seen = box_contains(min, max, from_body)
                    || self.column_seen_from(from_eye, min, max)
                    || self.column_seen_from(from_body, min, max);
                self.view_known |= bit;
                if seen {
                    self.view_seen |= bit;
                } else {
                    self.view_seen &= !bit;
                }
            }
            mask |= self.view_seen & bit;
        }
        mask
    }

    /// Whether the line from `from` to the box's centre column (a quarter,
    /// half and three quarters of its height) is clear of solid world.
    fn column_seen_from(&self, from: [i32; 3], min: [i32; 3], max: [i32; 3]) -> bool {
        let cx = min[0].saturating_add(max[0].saturating_sub(min[0]) / 2);
        let cz = min[2].saturating_add(max[2].saturating_sub(min[2]) / 2);
        let height = max[1].saturating_sub(min[1]);
        let world = self.resident.collision();
        [2, 1, 3].into_iter().any(|quarter_steps| {
            let y = min[1].saturating_add(height / 4 * quarter_steps);
            world.line_of_sight(from, [cx, y, cz])
        })
    }

    /// Whether the straight line from `from` to a few points of the box is
    /// clear of solid world.
    fn box_clear_from(&self, from: [i32; 3], min: [i32; 3], max: [i32; 3]) -> bool {
        let center = core::array::from_fn::<_, 3, _>(|axis| {
            min[axis].saturating_add(max[axis].saturating_sub(min[axis]) / 2)
        });
        let samples = [
            // Floor-mounted markers often have their centre below the walkable
            // surface. Try the upper face first. The seven samples are identical.
            [center[0], max[1], center[2]],
            center,
            [min[0], center[1], center[2]],
            [max[0], center[1], center[2]],
            [center[0], min[1], center[2]],
            [center[0], center[1], min[2]],
            [center[0], center[1], max[2]],
        ];
        let world = self.resident.collision();
        samples
            .into_iter()
            .any(|sample| world.line_of_sight(from, sample))
    }

    pub(super) fn visible_world_objects(
        &mut self,
        camera: WorldCamera,
        destructibles: &RuntimeDestructibles<{ psx_level::MAX_DESTRUCTIBLES }>,
        boxes: &crate::RuntimeBoxProps,
        beacon_floors: &[i32],
    ) -> WorldObjectVisibility {
        let observer = RoomPoint::new(camera.position.x, camera.position.y, camera.position.z);
        if !self.activate_camera(observer) {
            return WorldObjectVisibility::NONE;
        }
        let eye = [observer.x, observer.y, observer.z];
        let mut visibility = WorldObjectVisibility::NONE;
        let count = WORLD_OBJECTS.len().min(psx_level::MAX_WORLD_OBJECTS);
        if count == 0 {
            return visibility;
        }
        // Reject off-screen objects before casting up to seven sight lines.
        // Keep a screen border for rounding, and leave near clipping to draw.
        let frustum = object_frustum(camera, self.projection);
        #[cfg(target_arch = "mips")]
        load_gte_clip_planes(&frustum.planes);
        for index in 0..count {
            let object = &WORLD_OBJECTS[index];
            if object.destructible != psx_level::WORLD_OBJECT_DESTRUCTIBLE_NONE
                && !destructibles.alive(usize::from(object.destructible))
            {
                continue;
            }
            let (mut min, mut max) = (object.bounds_min, object.bounds_max);
            let mut test_view = true;
            if object.kind == psx_level::world_object_kind::BOX_PROP {
                let slot = usize::from(object.source_index);
                // Shards and floor debris can outlive the box and travel
                // beyond its bounds. Only test intact, unbreakable props.
                test_view = false;
                if crate::level_data::BOX_PROPS
                    .get(slot)
                    .is_some_and(|p| p.flags & psx_level::box_prop_flags::BREAK_ON_MASK == 0)
                {
                    if boxes.is_door_open(slot) {
                        continue;
                    }
                    if let Some((a, b)) = boxes.live_collision_aabb(slot) {
                        min = [a.x, a.y, a.z];
                        max = [b.x, b.y, b.z];
                        test_view = true;
                    }
                }
            }
            if test_view {
                let mut lo = min.map(|v| v.saturating_sub(3));
                let mut hi = max.map(|v| v.saturating_add(3));
                if object.kind == psx_level::world_object_kind::POINT_OF_INTEREST_BEACON {
                    // Floor resolution can move the marker vertically. Include
                    // both positions while retaining the authored sight rays.
                    let slot = usize::from(object.source_index);
                    if let (Some(&floor), Some(poi)) = (
                        beacon_floors.get(slot),
                        crate::level_data::INTERACTABLES.get(slot),
                    ) {
                        if floor != i32::MIN {
                            let dy = floor.saturating_sub(poi.y);
                            lo[1] = lo[1].saturating_add(dy.min(0));
                            hi[1] = hi[1].saturating_add(dy.max(0));
                        }
                    }
                }
                if frustum
                    .cull_world_aabb(eye, lo, hi, CLIP_ALL_PLANES & !1)
                    .is_none()
                {
                    continue;
                }
                #[cfg(feature = "sealed-interiors")]
                {
                    // activate_camera located the eye before the object pass.
                    let room = &self.level.rooms[self.room_hint];
                    let local = |p: [i32; 3]| core::array::from_fn(|k| p[k] - room.origin[k]);
                    if psx_grid::render::end_wall_hides_box_with(
                        local(eye),
                        i32::from(room.depth) * self.level.sector_units() as i32,
                        self.level.room_portals(self.room_hint),
                        local(lo),
                        local(hi),
                        self.local_shutter(room.origin),
                    ) {
                        continue;
                    }
                }
            }
            if !self.camera_bounds_active(min, max) {
                continue;
            }
            if object.flags & world_object_flags::DIRECT_OCCLUSION != 0
                && !self.box_clear_from(eye, min, max)
            {
                continue;
            }
            visibility.set(index);
        }
        visibility
    }

    /// Whether nothing solid lies on the segment `from -> to`.
    pub(super) fn sight_clear(&self, from: [i32; 3], to: [i32; 3]) -> bool {
        self.resident.collision().line_of_sight(from, to)
    }

    #[cfg(feature = "sealed-interiors")]
    fn local_shutter(&self, origin: [i32; 3]) -> Option<([i32; 3], [i32; 3])> {
        #[cfg(feature = "opaque-shutters")]
        if let Some((lo, hi)) = self.shutter {
            let local = |p: [i32; 3]| core::array::from_fn(|i| p[i] - origin[i]);
            return Some((local(lo), local(hi)));
        }
        let _ = origin;
        None
    }

    #[cfg(feature = "sealed-interiors")]
    pub(super) fn end_wall_hides(&self, eye: [i32; 3], parts: &[([i32; 3], [i32; 3])]) -> bool {
        // The room pass may follow the actor pass when the packet arena
        // needs a fence. Never use the previous frame's visible list here.
        let Some(index) = self.observer_room(eye) else {
            return false;
        };
        let room = &self.level.rooms[index];
        let local = |p: [i32; 3]| core::array::from_fn(|i| p[i] - room.origin[i]);
        let eye = local(eye);
        let depth = i32::from(room.depth) * self.level.sector_units() as i32;
        let openings = self.level.room_portals(index);
        !parts.is_empty()
            && parts.iter().all(|&(center, half)| {
                let p = local(center);
                psx_grid::render::end_wall_hides_box_with(
                    eye,
                    depth,
                    openings,
                    core::array::from_fn(|i| p[i] - half[i]),
                    core::array::from_fn(|i| p[i] + half[i]),
                    self.local_shutter(room.origin),
                )
            })
    }

    pub(super) fn typed_world_object_directly_visible(
        &mut self,
        observer: RoomPoint,
        kind: u8,
        source_index: usize,
        destructibles: &RuntimeDestructibles<{ psx_level::MAX_DESTRUCTIBLES }>,
    ) -> bool {
        let Ok(source_index) = u16::try_from(source_index) else {
            return false;
        };
        let Ok(index) = WORLD_OBJECTS.binary_search_by_key(&(kind, source_index), |object| {
            (object.kind, object.source_index)
        }) else {
            return false;
        };
        let object = &WORLD_OBJECTS[index];
        if object.destructible != psx_level::WORLD_OBJECT_DESTRUCTIBLE_NONE
            && !destructibles.alive(usize::from(object.destructible))
        {
            return false;
        }
        let from = [observer.x, observer.y, observer.z];
        let inside =
            (0..3).all(|a| from[a] >= object.bounds_min[a] && from[a] <= object.bounds_max[a]);
        inside || self.box_clear_from(from, object.bounds_min, object.bounds_max)
    }

    /// Liquid contents at the player's feet, torso and head. Grid documents
    /// have no liquids yet, so a level without the flag answers at once.
    pub(super) fn player_contents(
        &self,
        position: RoomPoint,
        height: i32,
    ) -> Option<LiquidContentsSample> {
        if self.level.header.flags & LEVEL_HAS_LIQUIDS == 0 {
            return None;
        }
        Some(self.sample_contents(position, height))
    }

    /// The three body samples of [`Self::player_contents`], out of line: every
    /// fighter asks, and the flag test above is all a dry level runs.
    #[inline(never)]
    #[cfg_attr(target_arch = "mips", optimize(size))]
    fn sample_contents(&self, position: RoomPoint, height: i32) -> LiquidContentsSample {
        let height = height.max(1);
        let samples = [
            position.y.saturating_add(1),
            position.y.saturating_add(height >> 1),
            position.y.saturating_add(height.saturating_sub(1)),
        ];
        let mut out = LiquidContentsSample::default();
        for (i, y) in samples.into_iter().enumerate() {
            let code = self
                .resident
                .collision()
                .contents_at([position.x, y, position.z]);
            if code != 0 {
                let contents = contents_of_liquid_kind(code);
                if out.contents == CONTENTS_EMPTY || contents < out.contents {
                    out.contents = contents;
                }
                if out.water_level == 0 {
                    out.water_level = (i + 1) as u8;
                }
            }
        }
        out
    }

    // ------------------------------------------------------------------
    // Materials
    // ------------------------------------------------------------------

    /// Bind the materials of every resident room that has none yet through
    /// the playtest VRAM owner. Returns `true` only when every resident
    /// room's queued uploads are ready.
    pub(super) fn refresh_materials(&mut self, textures_ready: bool) -> bool {
        if self.materials_epoch == Some(self.resident.epoch()) {
            return true;
        }
        let ready = bind_pending(
            &self.level,
            &mut self.resident,
            &mut self.material_scratch,
            &self.uploaded_materials,
            textures_ready,
        );
        if ready {
            self.materials_epoch = Some(self.resident.epoch());
        }
        ready
    }

    /// Drop every room's resolved materials so the next `refresh_materials`
    /// binds them again, and the bindings of the uploaded textures with the
    /// VRAM they name: the next loading screen uploads them again.
    pub(super) fn invalidate_materials(&mut self) {
        self.materials_epoch = None;
        self.resident.invalidate_materials();
        self.uploaded_materials.clear();
    }

    /// Upload the textures the loading screen uploads and keep their
    /// bindings (`grid_materials::bind_uploaded`). Returns whether every one
    /// is bound.
    pub(super) fn bind_uploaded_textures(&mut self) -> bool {
        bind_uploaded(&self.level, &mut self.uploaded_materials)
    }

    pub(super) fn materials_ready(&self) -> bool {
        self.materials_epoch == Some(self.resident.epoch())
    }

    // ------------------------------------------------------------------
    // Collision
    // ------------------------------------------------------------------

    pub(super) fn update_motor(
        &mut self,
        motor: &mut CharacterMotorState,
        input: CharacterMotorInput,
        config: CharacterMotorConfig,
        delta_vblanks: u16,
        _destructibles: &RuntimeDestructibles<{ psx_level::MAX_DESTRUCTIBLES }>,
        blockers: &[CharacterCollisionCylinder],
        aabb_blockers: &[CharacterCollisionAabb],
    ) -> Result<CharacterMotorFrame, CollisionQueryError> {
        let world = self.resident.collision();
        let mut provider = GridTraceProvider::new(&world).with_memo(&mut self.trace_memo);
        let mut provider =
            CharacterBlockerTraceProvider::new_with_aabbs(&mut provider, blockers, aabb_blockers);
        motor.update_vblanks_with_trace_provider(&mut provider, input, config, delta_vblanks)
    }

    pub(super) fn hook_body_clear(
        &mut self,
        from: RoomPoint,
        to: RoomPoint,
        config: CharacterMotorConfig,
        blockers: &[CharacterCollisionCylinder],
        aabb_blockers: &[CharacterCollisionAabb],
    ) -> bool {
        let world = self.resident.collision();
        // A held aim repeats the full sweep to the perch. Reuse only the
        // resident geometry result. Moving blockers still run on every query.
        let mut provider = GridTraceProvider::new(&world).with_memo(&mut self.trace_memo);
        let mut provider =
            CharacterBlockerTraceProvider::new_with_aabbs(&mut provider, blockers, aabb_blockers);
        provider.traversal_clear(CollisionTraceQuery::body(
            from,
            to,
            config.radius,
            config.height,
        ))
    }

    pub(super) fn commit_body_step(
        &mut self,
        start: RoomPoint,
        dx: i32,
        dz: i32,
        radius: i32,
        height: i32,
        _destructibles: &RuntimeDestructibles<{ psx_level::MAX_DESTRUCTIBLES }>,
        blockers: &[CharacterCollisionCylinder],
        aabb_blockers: &[CharacterCollisionAabb],
    ) -> Result<BodyStep, CollisionQueryError> {
        let (radius, height) = (radius.max(0), height.max(1));
        let world = self.resident.collision();
        let mut provider = GridTraceProvider::new(&world);
        let mut provider =
            CharacterBlockerTraceProvider::new_with_aabbs(&mut provider, blockers, aabb_blockers);
        commit_body_step_with_trace_provider(&mut provider, start, dx, dz, radius, height)
    }

    pub(super) fn melee_segment_clear(
        &mut self,
        from: RoomPoint,
        to: RoomPoint,
        aabb_blockers: &[CharacterCollisionAabb],
        destructibles: &RuntimeDestructibles<{ psx_level::MAX_DESTRUCTIBLES }>,
    ) -> bool {
        self.trace_point_segment(from, to, aabb_blockers, destructibles)
            .is_ok_and(|trace| !trace.hit())
    }

    pub(super) fn trace_point_segment(
        &mut self,
        from: RoomPoint,
        to: RoomPoint,
        aabb_blockers: &[CharacterCollisionAabb],
        _destructibles: &RuntimeDestructibles<{ psx_level::MAX_DESTRUCTIBLES }>,
    ) -> Result<CollisionTrace, CollisionQueryError> {
        let world = self.resident.collision();
        let mut provider = GridTraceProvider::new(&world);
        let mut provider =
            CharacterBlockerTraceProvider::new_with_aabbs(&mut provider, &[], aabb_blockers);
        trace_collision(&mut provider, CollisionTraceQuery::point(from, to))
    }

    pub(super) fn update_camera(
        &mut self,
        camera: &mut ThirdPersonCameraState,
        target: ThirdPersonCameraTarget,
        input: ThirdPersonCameraInput,
        config: ThirdPersonCameraConfig,
        delta_vblanks: u16,
        aabb_blockers: &[CharacterCollisionAabb],
        _destructibles: &RuntimeDestructibles<{ psx_level::MAX_DESTRUCTIBLES }>,
    ) -> Result<ThirdPersonCameraFrame, CollisionQueryError> {
        // The camera arm passes through translucent and alpha-cut planes.
        let world = self.resident.collision();
        let mut provider = GridTraceProvider::for_camera(&world).with_memo(&mut self.trace_memo);
        let mut provider =
            CharacterBlockerTraceProvider::new_with_aabbs(&mut provider, &[], aabb_blockers);
        let mut counting = CountingTraceProvider::new(&mut provider);
        let frame = camera.update_vblanks_with_trace_provider(
            PROJECTION,
            &mut counting,
            target,
            input,
            config,
            delta_vblanks,
        );
        self.camera_traces = counting.traces();
        frame
    }

    pub(super) fn camera_traces(&self) -> u32 {
        self.camera_traces
    }

    // ------------------------------------------------------------------
    // Drawing
    // ------------------------------------------------------------------

    pub(super) fn last_world_packet_words(&self) -> usize {
        self.last_world_packet_words
    }

    pub(super) fn fits_before_fence(&self, primitive_packets: &PrimitivePacketArena<'_>) -> bool {
        let predicted_words = self
            .last_world_packet_words
            .saturating_add(self.last_world_packet_words / 8);
        !primitive_packets.fence_pending()
            || primitive_packets.remaining_words_before_fence() >= predicted_words
    }

    /// Rooms to draw: resident rooms within the draw distance of the eye
    /// that touch the frustum (the whole box test is camera-relative).
    fn visible_rooms(&mut self, eye: [i32; 3], frustum: &FrustumPlanes) {
        self.visible_scratch.clear();
        let room = self.room_of(eye);
        telemetry::stage_begin(telemetry::stage::PORTAL_VISIBILITY);
        #[cfg(feature = "sealed-interiors")]
        if let Some(i) = room {
            if let Some(view) = self.resident.get(i).and_then(|slot| slot.view()) {
                let origin = self.level.rooms[i].origin;
                let portals = self.level.room_portals(i);
                let hidden = |through: &[psx_grid::Portal]| {
                    psx_grid::render::exits_hidden(
                        [eye[0] - origin[0], 0, eye[2] - origin[2]],
                        self.level.sector_units() as i32,
                        usize::from(view.col.header.width),
                        view.col.index,
                        through,
                    )
                };
                #[cfg(feature = "opaque-shutters")]
                let blocked = if let Some((lo, hi)) = self.shutter {
                    !portals.is_empty()
                        && portals.iter().all(|p| {
                            let mut min = [i32::MAX; 3];
                            let mut max = [i32::MIN; 3];
                            for corner in p.v {
                                for axis in 0..3 {
                                    let v = origin[axis] + i32::from(corner[axis]);
                                    min[axis] = min[axis].min(v);
                                    max[axis] = max[axis].max(v);
                                }
                            }
                            shutter_covers(eye[2], (lo, hi), min, max)
                                || frustum
                                    .cull_world_aabb(
                                        eye,
                                        min.map(|v| v - 3),
                                        max.map(|v| v + 3),
                                        // Crossing an exit can put the portal
                                        // behind the near plane while the
                                        // room beyond is still in full view.
                                        CLIP_ALL_PLANES & !1,
                                    )
                                    .is_none()
                                || hidden(core::slice::from_ref(p))
                        })
                } else {
                    hidden(portals)
                };
                #[cfg(not(feature = "opaque-shutters"))]
                let blocked = hidden(portals);
                if blocked {
                    self.visible_scratch.push(i);
                    telemetry::stage_end(telemetry::stage::PORTAL_VISIBILITY);
                    return;
                }
            }
        }
        let mut candidates = core::mem::take(&mut self.draw_scratch);
        if let Some(drawn) = self.window.drawn_rooms() {
            // A flood level draws what the camera's flood reached, as of the
            // last stream tick: the stream keeps every such room resident.
            candidates.clear();
            candidates.extend(
                drawn
                    .iter()
                    .map(|f| usize::from(f.room))
                    .filter(|&r| self.resident.contains(r)),
            );
        } else {
            self.activity
                .draw_rooms(&self.level, &self.resident, room, eye, &mut candidates);
        }
        telemetry::stage_end(telemetry::stage::PORTAL_VISIBILITY);
        #[cfg(feature = "sealed-interiors")]
        let source = room;
        for &room in &candidates {
            let (min, max) = self.level.room_bounds(room);
            if frustum.beyond_ordering_table(eye, min, max) {
                continue;
            }
            if frustum
                .cull_world_aabb(eye, min, max, CLIP_ALL_PLANES)
                .is_some()
            {
                #[cfg(feature = "sealed-interiors")]
                if let Some(i) = source.filter(|&i| i != room) {
                    #[cfg(feature = "opaque-shutters")]
                    if facing_end_sealed(
                        eye[2],
                        self.level.rooms[room].origin,
                        max[2],
                        self.level.room_portals(room),
                        &self.room_shutters,
                    ) {
                        continue;
                    }
                    let (base, end) = self.level.room_bounds(i);
                    if min[2] > end[2] || max[2] < base[2] {
                        let origin = self.level.rooms[i].origin;
                        let target = self.level.rooms[room].origin;
                        let exits = self.level.room_portals(i);
                        #[cfg(feature = "opaque-shutters")]
                        let exits = open_panels(exits, origin, eye[2], self.shutter);
                        if psx_grid::render::entrances_hidden(
                            core::array::from_fn(|k| eye[k] - origin[k]),
                            end[2] - base[2],
                            exits,
                            core::array::from_fn(|k| target[k] - origin[k]),
                            max[2] - min[2],
                            self.level.room_portals(room),
                        ) {
                            continue;
                        }
                    }
                }
                self.visible_scratch.push(room);
            }
        }
        self.draw_scratch = candidates;
    }

    /// Set the visual switches the next draw reads.
    pub(super) fn set_visual_switches(&mut self, switches: u32) {
        self.visual_switches = switches;
    }

    pub(super) fn draw<const DEPTH: usize>(
        &mut self,
        camera: WorldCamera,
        _visibility_origin: Option<RoomPoint>,
        material_tick: u32,
        video_hz: u16,
        _destructibles: &RuntimeDestructibles<{ psx_level::MAX_DESTRUCTIBLES }>,
        primitive_packets: &mut PrimitivePacketArena<'_>,
        ot: &mut OtFrame<'_, DEPTH>,
    ) -> bool {
        assert_eq!(
            DEPTH, 2048,
            "grid packet tags require the canonical 2048-entry ordering table"
        );
        scene::set_screen_offset(
            i32::from(PROJECTION.screen_x) << 16,
            i32::from(PROJECTION.screen_y) << 16,
        );
        scene::set_projection_plane(
            camera.projection.focal_length.clamp(1, i32::from(u16::MAX)) as u16
        );
        scene::set_average_z_weights(0x155, 0x100);
        self.projection.focal_length = camera.projection.focal_length;
        self.projection.half_width = i32::from(camera.projection.screen_x);
        self.projection.half_height = i32::from(camera.projection.screen_y);
        let view_rotation = world_view_rotation(camera);
        let cam = view_camera(camera);
        let view = load_view_rotation(cam.origin, view_rotation);
        #[cfg(feature = "cd-stream-bench")]
        crate::vram_runtime::note_view(&view.rotation.m);
        let eye = [cam.origin.x >> 12, cam.origin.y >> 12, cam.origin.z >> 12];
        // Planes for a camera at the origin: the room boxes below are made
        // eye-relative, so nothing here depends on how far the world is from
        // its origin.
        let world_frustum = FrustumPlanes::at_eye(&view.rotation, self.projection);
        // The box tests below read the plane dots from the GTE on the guest,
        // so the world frustum has to be loaded first.
        #[cfg(target_arch = "mips")]
        load_gte_clip_planes(&world_frustum.planes);
        self.visible_rooms(eye, &world_frustum);
        let screen = [
            self.projection.half_width * 2,
            self.projection.half_height * 2,
        ];
        let sector = self.level.sector_units() as i32;

        animate_materials(&self.level, &mut self.resident, material_tick, video_hz);
        primitive_packets.try_fence_completed();
        if !self.fits_before_fence(primitive_packets) {
            primitive_packets.fence();
        }
        let mut redraws = 0u32;
        loop {
            if primitive_packets.remaining_before_fence() == 0 {
                primitive_packets.fence();
            }
            let capacity = primitive_packets.remaining_words_before_fence();
            let can_grow = primitive_packets.fence_pending();
            let Some(mut reservation) = primitive_packets.reserve_packet_words(capacity) else {
                return false;
            };
            let mut total = GridFrame::default();
            let mut unready = 0u32;
            let reverse;
            {
                // A descending arena takes the stream against the end of the
                // reservation, so rooms fill it back to front and nothing
                // slides at the commit.
                reverse = reservation.is_descending();
                let packets = if reverse {
                    reservation.tail_words_mut()
                } else {
                    reservation.words_mut()
                };
                let packet_count = packets.len();
                for &room_index in &self.visible_scratch {
                    let Some(slot) = self.resident.get(room_index) else {
                        continue;
                    };
                    let Some(room) = slot.view() else {
                        continue;
                    };
                    if !slot.materials_ready {
                        // Landed but not bound: not drawn until it is.
                        unready += 1;
                        continue;
                    }
                    let record = &self.level.rooms[room_index];
                    let origin = record.origin;
                    // Room-local view: the rotated, camera-relative origin of
                    // the room becomes the GTE translation, so the room's
                    // `i16` vertices project with no per-vertex add.
                    let rows = &view.rotation.m;
                    let d = [origin[0] - eye[0], origin[1] - eye[1], origin[2] - eye[2]];
                    let t = |row: usize| {
                        (i32::from(rows[row][0]) * d[0]
                            + i32::from(rows[row][1]) * d[1]
                            + i32::from(rows[row][2]) * d[2])
                            >> 12
                    };
                    let translation = GteVec3I32::new(t(0), t(1), t(2));
                    scene::load_translation(translation);
                    let local_view = ViewTransform {
                        rotation: view.rotation,
                        translation,
                    };
                    let local_eye = [-d[0], -d[1], -d[2]];
                    // The bridge keeps the full horizontal guard because reducing it
                    // drops visible edge packets. Tighten only the floor and
                    // ceiling planes of sealed rooms at gameplay resolution.
                    let vertical_margin =
                        if cfg!(feature = "sealed-interiors") && screen == [320, 240] {
                            4
                        } else {
                            self.projection.edge_margin
                        };
                    let frustum = FrustumPlanes::from_view_with_vertical_margin(
                        &view.rotation,
                        translation,
                        self.projection,
                        vertical_margin,
                    );
                    #[cfg(feature = "rising-shutters")]
                    let frustum = {
                        let mut limited = frustum;
                        if let Some((lo, hi)) = self.shutter {
                            limited.limit_under_shutter(
                                local_eye,
                                i32::from(room.col.header.depth) * sector,
                                self.level.room_portals(room_index),
                                core::array::from_fn(|k| lo[k] - origin[k]),
                                core::array::from_fn(|k| hi[k] - origin[k]),
                            );
                        }
                        limited
                    };
                    let eye_view = RoomCamera {
                        frustum: &frustum,
                        view: &local_view,
                        camera: local_eye,
                        screen,
                        focal_length: self.projection.focal_length,
                        sector,
                        switches: self.visual_switches,
                    };
                    let panels = self.level.room_portals(room_index);
                    #[cfg(feature = "opaque-shutters")]
                    let panels = open_panels(panels, origin, eye[2], self.shutter);
                    let frame = self.renderer.draw_room_through_cached(
                        &room,
                        &eye_view,
                        if cfg!(feature = "sealed-interiors") {
                            panels
                        } else {
                            &[]
                        },
                        &slot.materials,
                        if reverse {
                            &mut packets[..packet_count - total.packet_words]
                        } else {
                            &mut packets[total.packet_words..]
                        },
                        reverse,
                        &mut |phase, begin| {
                            let id = match phase {
                                GridPhase::Cells => telemetry::stage::ROOM_CELL_SELECT,
                                GridPhase::Quads => telemetry::stage::ROOM_VISIBLE_LIST,
                                GridPhase::Project => telemetry::stage::ROOM_PROJECT,
                                GridPhase::Emit => telemetry::stage::ROOM_SURFACE_DRAW,
                            };
                            if begin {
                                telemetry::stage_begin(id);
                            } else {
                                telemetry::stage_end(id);
                            }
                        },
                        Some((&mut self.walls, self.resident.epoch(), room_index)),
                    );
                    // A grow-and-retry can submit a room twice. Include the
                    // attempt so the report counts only the committed pass.
                    #[cfg(feature = "camera-pose-log")]
                    crate::debug_runtime::debug_log_grid_draw(
                        "grid-room,",
                        [
                            redraws as i32,
                            room_index as i32,
                            i32::from(frame.cells_visible),
                            i32::from(frame.quads_visible),
                            i32::from(frame.vertices_projected),
                            i32::from(frame.screen_culled),
                            frame.packets as i32,
                            i32::from(frame.robust_packets),
                            i32::from(frame.lod_quads),
                            i32::from(frame.lod_replaced),
                        ],
                    );
                    total.absorb(&frame);
                    if frame.overflowed {
                        break;
                    }
                }
                #[cfg(feature = "far-skin")]
                if self.level.skin.is_some() && !total.overflowed {
                    scene::load_translation(view.translation);
                    // The skin covers the rooms this frame does not draw whole.
                    self.skin_skip.clear();
                    self.skin_skip.resize(self.level.rooms.len(), false);
                    if let Some(drawn) = self.window.drawn_rooms() {
                        for entry in drawn {
                            let room = usize::from(entry.room);
                            if self.resident.get(room).is_some_and(|s| s.materials_ready) {
                                self.skin_skip[room] = true;
                            }
                        }
                    }
                    // The room draws left their own planes in the GTE.
                    #[cfg(target_arch = "mips")]
                    load_gte_clip_planes(&world_frustum.planes);
                    telemetry::stage_begin(telemetry::stage::FAR_VISTA);
                    let (right, forward) = plan_axes(&view.rotation.m);
                    let camera = SkinCamera {
                        frustum: &world_frustum,
                        eye,
                        screen,
                        near_sz: (self.projection.focal_length / 2 + 2)
                            .clamp(1, i32::from(u16::MAX)) as u16,
                        reach: classic_far_depth(2048),
                        right,
                        forward,
                        // Medium detail from 12 sectors off, coarse from 20.
                        lod_gap: [12 * sector, 20 * sector],
                        // Half the screen over the focal length, with a fifth
                        // more for the leaf's own extent.
                        half_tan_q12: ((self.projection.half_width << 12)
                            / self.projection.focal_length.max(1))
                            * 6
                            / 5,
                    };
                    let skin = self.skin.draw_with_marks(
                        &self.level,
                        &self.skin_skip,
                        &camera,
                        if reverse {
                            &mut packets[..packet_count - total.packet_words]
                        } else {
                            &mut packets[total.packet_words..]
                        },
                        reverse,
                        &mut |phase, begin| {
                            // The skin's phases ride on stages the grid
                            // runtime leaves unused.
                            let id = match phase {
                                0 => telemetry::stage::BOX_PROP_DEBRIS,
                                1 => telemetry::stage::BOX_PROP_SHARDS,
                                _ => telemetry::stage::IMAGE_CARDS,
                            };
                            if begin {
                                telemetry::stage_begin(id);
                            } else {
                                telemetry::stage_end(id);
                            }
                        },
                    );
                    telemetry::stage_end(telemetry::stage::FAR_VISTA);
                    // The skin's own counters, on columns the grid renderer
                    // leaves unused: leaves tested, leaves drawn from, rooms
                    // that passed the frustum.
                    telemetry::counter(
                        telemetry::counter::ROOM_CELLS_CONSIDERED,
                        u32::from(skin.screen_culled),
                    );
                    telemetry::counter(
                        telemetry::counter::ROOM_CELLS_DRAWN,
                        u32::from(skin.quads_visible),
                    );
                    telemetry::counter(
                        telemetry::counter::ROOM_VISIBLE_CELLS,
                        u32::from(skin.cells_visible),
                    );
                    // Only the packets join the frame; its counters are the rooms'.
                    total.absorb(&GridFrame {
                        packet_words: skin.packet_words,
                        packets: skin.packets,
                        overflowed: skin.overflowed,
                        ..GridFrame::default()
                    });
                }
                if !total.overflowed && crate::vram_runtime::has_cards() {
                    scene::load_translation(view.translation);
                    // The rooms drawn whole stand in front of their own cards;
                    // every other room shows its card.
                    self.card_skip.clear();
                    self.card_skip.resize(self.level.rooms.len(), false);
                    if let Some(drawn) = self.window.drawn_rooms() {
                        for entry in drawn {
                            let room = usize::from(entry.room);
                            if self.resident.get(room).is_some_and(|s| s.materials_ready) {
                                self.card_skip[room] = true;
                            }
                        }
                    } else {
                        // A fully resident level has no flood list. Its portal
                        // walk still submitted rooms that must mask their own
                        // pictures, even beyond the baked near radius.
                        for &room in &self.visible_scratch {
                            if self.resident.get(room).is_some_and(|s| s.materials_ready) {
                                self.card_skip[room] = true;
                            }
                        }
                    }
                    #[cfg(feature = "far-cards")]
                    if !total.overflowed {
                        if let Some((atlas, tpage)) = crate::vram_runtime::card_atlas()
                            .filter(|_| crate::vram_runtime::has_room_cards())
                        {
                            use crate::generated::{
                                GRID_CARDS, GRID_CARD_FADE, GRID_CARD_FAR, GRID_CARD_NEAR,
                            };
                            let near_sz = (self.projection.focal_length / 2 + 2)
                                .clamp(1, i32::from(u16::MAX))
                                as u16;
                            telemetry::stage_begin(telemetry::stage::FAR_VISTA);
                            let (right, forward) = plan_axes(&view.rotation.m);
                            let (card_live, card_list) = crate::vram_runtime::card_slots();
                            // A room drawn whole gets its card behind the last
                            // `CARD_OVERLAP_SECTORS` of the drawn radius, fading in
                            // so it is complete where the radius ends; the room's
                            // geometry goes only past the radius plus one sector.
                            let overlap_to = self
                                .level
                                .flood
                                .map_or(0, |flood| i32::from(flood.near_radius) * sector);
                            let overlap_from = (overlap_to - CARD_OVERLAP_SECTORS * sector).max(0);
                            #[cfg(feature = "card-trace")]
                            crate::card_trace::begin_frame();
                            let mut mark = |room: u16| {
                                #[cfg(feature = "card-trace")]
                                crate::card_trace::mark(room);
                                #[cfg(not(feature = "card-trace"))]
                                let _ = room;
                            };
                            let cards = psx_grid::render::draw_cards_marked(
                                &psx_grid::render::CardTable::new(GRID_CARDS),
                                card_live,
                                card_list,
                                &self.card_skip,
                                &psx_grid::render::CardCamera {
                                    eye,
                                    screen,
                                    near_sz,
                                    right,
                                    forward,
                                    half_tan_q12: ((self.projection.half_width << 12)
                                        / self.projection.focal_length.max(1))
                                        * 6
                                        / 5,
                                    far: GRID_CARD_FAR,
                                    hide_inside: overlap_to,
                                    overlap_from,
                                    hide_all: GRID_CARD_NEAR,
                                    fade: GRID_CARD_FADE,
                                    outer: crate::vram_runtime::card_bands(),
                                    tpage,
                                    atlas,
                                },
                                if reverse {
                                    &mut packets[..packet_count - total.packet_words]
                                } else {
                                    &mut packets[total.packet_words..]
                                },
                                reverse,
                                &mut mark,
                            );
                            telemetry::stage_end(telemetry::stage::FAR_VISTA);
                            #[cfg(feature = "card-trace")]
                            crate::card_trace::frame(&crate::card_trace::View {
                                table: &psx_grid::render::CardTable::new(GRID_CARDS),
                                live: card_live,
                                eye,
                                rotation: view.rotation.m,
                                right,
                                forward,
                                half_tan_q12: ((self.projection.half_width << 12)
                                    / self.projection.focal_length.max(1))
                                    * 6
                                    / 5,
                                far: GRID_CARD_FAR,
                                hide_all: GRID_CARD_NEAR,
                                hold_near: self.card_hold_near(),
                                skip: &self.card_skip,
                                cover_to: COVER_CHECK_SECTORS * sector,
                                horizon: psx_grid::render::horizon_y(
                                    &view.rotation.m,
                                    self.projection.focal_length,
                                    screen,
                                    screen[0] / 2,
                                ),
                                drawn: cards.quads_visible,
                                looked: cards.cells_visible,
                            });
                            total.absorb(&GridFrame {
                                packet_words: cards.packet_words,
                                packets: cards.packets,
                                overflowed: cards.overflowed,
                                ..GridFrame::default()
                            });
                        }
                    }
                    // The far panels: the level beyond the rooms drawn whole, as meshes of
                    // pictures standing where the level stands.
                    #[cfg(feature = "cd-stream-bench")]
                    if !total.overflowed && crate::vram_runtime::has_panels() {
                        if let Some((atlas, tpage)) = crate::vram_runtime::card_atlas() {
                            let second = crate::vram_runtime::panel_atlas();
                            use crate::generated::{
                                GRID_PANEL_FOCAL, GRID_PANEL_REAL, GRID_PANEL_SECTOR,
                            };
                            use psx_grid::render::{
                                draw_panel, PanelCamera, PanelRays, PanelRef, PanelScratch,
                            };
                            static PANEL_RAYS: PanelRays =
                                PanelRays::new(GRID_PANEL_FOCAL, GRID_PANEL_SECTOR);
                            static mut PANEL_SCRATCH: PanelScratch = PanelScratch::new();
                            let mut list: [Option<PanelRef<'static>>; 8] = [None; 8];
                            let count = crate::vram_runtime::panel_drawables(&mut list);
                            #[cfg(feature = "card-trace")]
                            crate::card_trace::panel_pose(
                                eye,
                                &view.rotation.m,
                                crate::vram_runtime::panel_eye(),
                            );
                            if count > 0 {
                                // The depth the rooms drawn whole end at, as an ordering
                                // table slot (the view's rotation is scaled, and a slot is a
                                // quarter of the mean of four corners' depth).
                                let row = view.rotation.m[2].map(i32::from);
                                let scale = psx_math::int32::isqrt_i32(
                                    row[0] * row[0] + row[1] * row[1] + row[2] * row[2],
                                );
                                let units = GRID_PANEL_REAL + sector;
                                let camera = PanelCamera {
                                    screen,
                                    near_sz: (self.projection.focal_length / 2 + 2)
                                        .clamp(1, i32::from(u16::MAX))
                                        as u16,
                                    tpage,
                                    atlas,
                                    tpage2: second.map_or(0, |(_, word)| word),
                                    atlas2: second.map_or((0, 0), |(origin, _)| origin),
                                    sector,
                                    // Mixed tiles may include pieces of rooms already
                                    // drawn. In the unbounded walk keep them behind
                                    // all real geometry, preserving heading tie breaks.
                                    otz_floor: if self.window.floods() {
                                        (((units * scale) >> 12) >> 2) as u32
                                    } else {
                                        2044
                                    },
                                };
                                telemetry::stage_begin(telemetry::stage::FAR_VISTA);
                                #[cfg(feature = "panel-nodraw")]
                                let count = 0;
                                for panel in list[..count].iter().flatten() {
                                    // SAFETY: single-threaded guest; the scratch is touched
                                    // only here.
                                    let frame = draw_panel(
                                        panel,
                                        &PANEL_RAYS,
                                        &camera,
                                        unsafe { &mut *core::ptr::addr_of_mut!(PANEL_SCRATCH) },
                                        // A range-limited room can still have distant tiles.
                                        if cfg!(feature = "grid-far-rows")
                                            && self.projection.far_world != i32::MAX
                                        {
                                            &[]
                                        } else {
                                            &self.card_skip
                                        },
                                        if reverse {
                                            &mut packets[..packet_count - total.packet_words]
                                        } else {
                                            &mut packets[total.packet_words..]
                                        },
                                        reverse,
                                    );
                                    total.absorb(&GridFrame {
                                        packet_words: frame.packet_words,
                                        packets: frame.packets,
                                        overflowed: frame.overflowed,
                                        ..GridFrame::default()
                                    });
                                    #[cfg(feature = "panel-meter")]
                                    crate::vram_runtime::note_panel_draw(&frame);
                                    #[cfg(feature = "card-trace")]
                                    crate::card_trace::panel_frame(
                                        &frame,
                                        panel.heading,
                                        crate::vram_runtime::panel_eye() as u16,
                                    );
                                }
                                telemetry::stage_end(telemetry::stage::FAR_VISTA);
                            }
                        }
                    }
                }
            }
            #[cfg(feature = "panel-meter")]
            // SAFETY: single-threaded guest.
            unsafe {
                let seen = &mut (*core::ptr::addr_of_mut!(crate::vram_runtime::PANEL_DRAW))[7];
                *seen = (*seen).max(self.resident.slot_count() as u32);
            }
            scene::load_translation(view.translation);
            telemetry::counter(
                telemetry::counter::ROOM_SURFACES_CONSIDERED,
                u32::from(total.quads_visible),
            );
            telemetry::counter(telemetry::counter::ROOM_SURFACE_PACKETS, total.packets);
            telemetry::counter(
                telemetry::counter::ROOM_PROJECTED_VERTICES,
                u32::from(total.vertices_projected),
            );
            telemetry::counter(
                telemetry::counter::ROOM_SURF_SPLIT_TRIS,
                u32::from(total.robust_quads),
            );
            telemetry::counter(
                telemetry::counter::ROOM_SURFACE_COMMANDS,
                u32::from(total.cells_visible),
            );
            telemetry::counter(
                telemetry::counter::ROOM_SURF_BACKFACE_CULLED,
                u32::from(total.backface_culled),
            );
            telemetry::counter(
                telemetry::counter::ROOM_SURF_SCREEN_CULLED,
                u32::from(total.screen_culled),
            );
            telemetry::counter(
                telemetry::counter::ROOM_SUBMIT_FALLBACK_CALLS,
                u32::from(total.material_missing) + u32::from(total.rooms_refused) + unready,
            );
            telemetry::counter(
                telemetry::counter::ROOM_SURF_TR_SUBDIVISION_CANDIDATES,
                u32::from(total.depth_skipped),
            );
            telemetry::counter(
                telemetry::counter::ROOM_SURF_TR_SUBDIVISION_SUBMITTED,
                u32::from(total.robust_packets),
            );
            if total.overflowed && can_grow {
                // The uncommitted reservation is abandoned, not linked.
                redraws += 1;
                primitive_packets.fence();
                continue;
            }
            self.last_world_packet_words = total.packet_words;
            #[cfg(feature = "camera-pose-log")]
            crate::debug_runtime::debug_log_grid_draw(
                "grid-draw,",
                [
                    self.visible_scratch.len() as i32,
                    i32::from(total.cells_visible),
                    i32::from(total.quads_visible),
                    i32::from(total.vertices_projected),
                    i32::from(total.screen_culled),
                    total.packets as i32,
                    i32::from(total.lod_quads),
                    i32::from(total.lod_replaced),
                    i32::from(total.material_missing) + i32::from(total.rooms_refused),
                    i32::from(total.overflowed),
                ],
            );
            telemetry::counter(telemetry::counter::ROOM_SUBMIT_PRIMITIVE_OVERFLOWS, redraws);
            let stream = if reverse {
                reservation.commit_tail(total.packet_words, total.packets as usize)
            } else {
                reservation.commit(total.packet_words, total.packets as usize)
            }
            .expect("grid renderer reported an invalid shared-arena stream");
            unsafe {
                ot.add_committed_tagged_packet_stream_unchecked(stream);
            }
            return total.sky_visible;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use psx_grid::write::{aligned_copy, LevelCore, RoomChunk};
    use psx_grid::{
        Material, Portal, RCell, RenderMaxima, RoomRecord, Sector, Vtx, NO_EXT, PORTAL_ALWAYS_OPEN,
        SECTOR_FLAT_FLOOR, SECTOR_FLOOR_WALK_A, SECTOR_FLOOR_WALK_B, SECTOR_HAS_FLOOR,
    };

    const S: i32 = 80;

    #[test]
    fn object_view_retains_the_facing_aisle_at_each_cardinal_yaw() {
        use psx_engine::{WorldProjection, WorldVertex, Q12};
        let eye = [1400, 355, 3108];
        for (sin, cos, dx, dz) in [
            (Q12::ZERO, Q12::ONE, 0, -1),
            (Q12::ONE, Q12::ZERO, -1, 0),
            (Q12::ZERO, Q12::NEG_ONE, 0, 1),
            (Q12::NEG_ONE, Q12::ZERO, 1, 0),
        ] {
            let camera = WorldCamera::from_basis(
                WorldProjection::new(160, 120, 320, 64),
                WorldVertex::new(eye[0], eye[1], eye[2]),
                sin,
                cos,
                Q12::ZERO,
                Q12::ONE,
            );
            let frustum = object_frustum(camera, ViewProjection::DEFAULT);
            let visible = |d| {
                let p = [eye[0] + dx * d, eye[1], eye[2] + dz * d];
                frustum
                    .cull_world_aabb(
                        eye,
                        p.map(|v| v - 16),
                        p.map(|v| v + 16),
                        CLIP_ALL_PLANES & !1,
                    )
                    .is_some()
            };
            assert!(visible(1028));
            assert!(!visible(-1028));
            assert!(visible(0));
        }
    }

    #[cfg(all(feature = "opaque-shutters", feature = "sealed-interiors"))]
    #[test]
    fn facing_seal_skips_only_the_hidden_room() {
        let panel = |z| Portal {
            v: [[0, 0, z], [240, 0, z], [240, 200, z], [0, 200, z]],
            ..Portal::default()
        };
        let origin = [720, 240, -1440];
        let near = panel(1760);
        let far = panel(0);
        let door = Some(([720, 240, 310], [960, 440, 330]));
        let side = Some(([1280, 240, 2070], [1520, 440, 2090]));
        let reverse = Some(([720, 240, -1450], [960, 440, -1430]));
        let hidden = |eye, panels: &[Portal], slab| {
            facing_end_sealed(eye, origin, 320, panels, &[side, slab])
        };
        assert!(hidden(2400, &[near, far], door));
        assert!(hidden(-1800, &[near, far], reverse));
        assert!(!hidden(-1800, &[near, far], door));
        assert!(!hidden(325, &[near], door));
        assert!(!hidden(200, &[near], door));
        assert!(!hidden(500, &[near], None));
        assert!(!hidden(500, &[far], door));
        assert!(!hidden(500, &[near, panel(800)], door));
        let mut skew = far;
        skew.v[1][2] = 80;
        assert!(!hidden(500, &[near, skew], door));
        let mut gap = near;
        gap.v[2][1] += 1;
        assert!(!hidden(500, &[near, gap], door));
    }

    #[cfg(feature = "opaque-shutters")]
    #[test]
    fn closed_aisle_keeps_its_neighbour_and_reopens_at_the_threshold() {
        let shutter = Some(([1280, 240, 2070], [1520, 440, 2090]));
        let panel = |x: i16| Portal {
            v: [[x, 0, 0], [x + 240, 0, 0], [x + 240, 200, 0], [x, 200, 0]],
            ..Portal::default()
        };
        let panels = [panel(0), panel(560)];
        let origin = [720, 240, 2080];
        assert_eq!(open_panels(&panels, origin, 2200, shutter), &panels[..1]);
        assert_eq!(open_panels(&panels, origin, 2080, shutter), &panels);
        assert_eq!(open_panels(&panels, origin, 2200, None), &panels);
        assert_eq!(
            open_panels(&panels[1..], origin, 2200, shutter),
            &panels[1..]
        );
        let partial = [panel(0), panel(559)];
        assert_eq!(open_panels(&partial, origin, 1960, shutter), &partial);
    }

    #[cfg(feature = "opaque-shutters")]
    #[test]
    fn shutter_requires_a_complete_seal_from_outside() {
        let slab = ([1280, 240, 2070], [1520, 440, 2090]);
        let min = [1280, 240, 2080];
        let max = [1520, 440, 2080];
        for z in [1960, 2200] {
            assert!(shutter_covers(z, slab, min, max));
            assert!(!shutter_covers(z, slab, min, [1520, 485, 2080]));
            assert!(!shutter_covers(z, slab, [1279, 240, 2080], max));
            assert!(!shutter_covers(z, slab, min, [1520, 440, 2081]));
            assert!(!shutter_covers(z, slab, [720, 240, 2080], [800, 440, 2080]));
        }
        for z in [2070, 2080, 2090] {
            assert!(!shutter_covers(z, slab, min, max));
        }
    }

    /// One floored sector with a ceiling at 80.
    fn chunk() -> Vec<u8> {
        RoomChunk {
            width: 1,
            depth: 1,
            min_y: 0,
            max_y: 80,
            sectors: vec![Sector {
                floor: [0; 4],
                ceil: [80; 4],
                flags: SECTOR_HAS_FLOOR
                    | SECTOR_FLOOR_WALK_A
                    | SECTOR_FLOOR_WALK_B
                    | SECTOR_FLAT_FLOOR,
                ext: NO_EXT,
            }],
            vertices: vec![Vtx::default(); 4],
            cells: vec![RCell {
                first: 0,
                count: 0,
                flags: 0,
                min_y: 0,
                max_y: 80,
            }],
            ..RoomChunk::default()
        }
        .to_bytes()
    }

    /// Two one-sector rooms side by side along X, joined by a portal.
    fn core() -> Vec<u8> {
        let wall = |at: i16, dest: u16| Portal {
            dest,
            flags: PORTAL_ALWAYS_OPEN,
            v: [[at, 0, 0], [at, 0, 80], [at, 80, 80], [at, 80, 0]],
            ..Portal::default()
        };
        let room = |i: i32, first: u16| RoomRecord {
            origin: [i * S, 0, 0],
            width: 1,
            depth: 1,
            portal_first: first,
            portal_count: 1,
            min_y: 0,
            max_y: 80,
            pack_sector: i as u32,
            pack_sectors: 1,
            ..RoomRecord::default()
        };
        LevelCore {
            sector_units: S as u16,
            rooms: vec![room(0, 0), room(1, 1)],
            portals: vec![wall(80, 1), wall(0, 0)],
            materials: vec![Material::default()],
            maxima: RenderMaxima {
                vertices: 4,
                cells: 1,
                quads: 1,
                ..RenderMaxima::default()
            },
            ..LevelCore::default()
        }
        .to_bytes()
    }

    fn leak(bytes: &[u8]) -> &'static [u8] {
        let words: &'static [u32] = Box::leak(aligned_copy(bytes).into_boxed_slice());
        // SAFETY: a `u32` slice is valid as bytes.
        unsafe { core::slice::from_raw_parts(words.as_ptr().cast::<u8>(), bytes.len()) }
    }

    /// A point inside the plan footprint of room `room`.
    fn inside(runtime: &GridRuntime, room: usize) -> [i32; 3] {
        let (min, max) = runtime.level.room_bounds(room);
        [(min[0] + max[0]) / 2, min[1] + 1, (min[2] + max[2]) / 2]
    }

    #[test]
    fn observer_room_tracks_the_eye_without_reusing_an_evicted_room() {
        let mut runtime = GridRuntime::from_core(leak(&core()), 1000).expect("the core loads");
        assert!(runtime.add_room(0, leak(&chunk())));
        assert!(runtime.add_room(1, leak(&chunk())));
        let eye = inside(&runtime, 0);
        let other = inside(&runtime, 1);
        assert_eq!(runtime.room_of(eye), Some(0));
        assert_eq!(runtime.observer_room(eye), Some(0));
        assert_eq!(runtime.observer_room(other), Some(1));
        assert_eq!(runtime.room_hint, 0);
        assert_eq!(runtime.room_of(other), Some(1));
        assert_eq!(runtime.observer_room(eye), Some(0));
        assert!(runtime.remove_room(1));
        assert_eq!(runtime.observer_room(other), None);
    }

    #[test]
    fn rooms_leave_and_come_back_while_the_runtime_keeps_answering() {
        let mut runtime = GridRuntime::from_core(leak(&core()), 1000).expect("the core loads");
        // Nothing is resident until the stream brings rooms in.
        assert_eq!(runtime.resident_rooms(), 0);
        assert!(!runtime.rooms_ready());
        let bytes = [leak(&chunk()), leak(&chunk())];
        assert!(runtime.add_room(0, bytes[0]));
        assert!(runtime.add_room(1, bytes[1]));
        assert_eq!(runtime.resident_rooms(), 2);
        let at = inside(&runtime, 0);
        assert_eq!(runtime.room_of(at), Some(0));

        // Evict room 0: nothing is found there and the world is a solid box.
        assert!(runtime.remove_room(0));
        assert!(!runtime.remove_room(0));
        assert_eq!(runtime.resident_rooms(), 1);
        assert_eq!(runtime.room_of(at), None);
        assert!(runtime
            .resident
            .collision()
            .body_blocked([at[0], at[1] + 8, at[2]], 12, 48));
        assert!(!runtime.materials_ready());

        // Load it again: it is a room once more.
        assert!(runtime.add_room(0, bytes[0]));
        assert_eq!(runtime.resident_rooms(), 2);
        assert_eq!(runtime.room_of(at), Some(0));
        // Loading a room that is already here is refused, not duplicated.
        assert!(!runtime.add_room(0, bytes[0]));
    }

    #[test]
    fn a_prompt_sight_line_is_blocked_by_the_floor_and_clear_across_a_portal() {
        let mut runtime = GridRuntime::from_core(leak(&core()), 1000).expect("the core loads");
        assert!(runtime.add_room(0, leak(&chunk())));
        assert!(runtime.add_room(1, leak(&chunk())));
        let here = [S / 2, 20, S / 2];
        let next_room = [S + S / 2, 20, S / 2];
        let below_floor = [S / 2, -30, S / 2];
        assert!(runtime.sight_clear(here, [S / 4, 30, S / 4]));
        assert!(
            runtime.sight_clear(here, next_room),
            "an open portal passes sight"
        );
        assert!(!runtime.sight_clear(here, below_floor), "a floor blocks it");
    }

    #[test]
    fn the_core_alone_says_where_the_player_is_before_any_room_is_here() {
        let runtime = GridRuntime::from_core(leak(&core()), 1000).expect("the core loads");
        assert_eq!(room_at(&runtime.level, 0, inside(&runtime, 1)), Some(1));
        assert_eq!(room_at(&runtime.level, 0, [-5, 1, 1]), None);
    }
}
