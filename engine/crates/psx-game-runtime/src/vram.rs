//! VRAM residency and upload runtime, carved out of `editor-playtest`'s
//! `vram_runtime`/`vram_upload*` modules (phase 1, vram_runtime slice of
//! docs/game-runtime-plan.md). [`VramRuntime`] owns the VRAM slot table,
//! the unified allocator, the residency contract tracker, the async
//! upload queue, and the sky/decal placements as one struct with
//! `&mut self` methods; capacities arrive as `const N` generic
//! parameters, cooked tables as psx-level record parameters, and the
//! game's VRAM placement as one [`VramLayout`] value parameter (the
//! PROJECTION-into-`RoomVisibility::rebuild` pattern).
//!
//! The big zero-initialized staging buffers ([`FontPackScratch`] and the
//! streamed-UI [`UiImageCache`]) are separate zero-init types rather
//! than [`VramRuntime`] fields: the PSX-EXE is a flat binary whose
//! `.bss` is NOLOAD, so folding ~220 KB of zeroed buffers into a struct
//! with non-zero initializers would move them into `.data` and store
//! the zeros in the image. The game keeps one static instance of each.

mod upload_queue;

#[cfg(feature = "cd-stream-bench")]
use crate::cd_stream;
use psx_asset::Texture;
use psx_engine::telemetry;
use psx_font::{font_pack_metrics, upload_fonts, BitmapFont, FontAtlas, FontSetVram};
use psx_gpu::material::{BlendMode, TextureMaterial, TextureWindow};
#[cfg(feature = "cd-stream-bench")]
use psx_level::{
    asset_flags, LevelArchPropRecord, LevelBoxPropRecord, LevelCylinderPropRecord,
    LevelImagePropRecord, LevelUiNodeKind, LevelUiNodeRecord, LevelUiScene,
    LevelWorldPackEntryRecord, ARCH_PROP_MATERIAL_COUNT, BOX_PROP_FACE_COUNT, UI_SCENE_NONE,
};
use psx_level::{
    find_asset_of_kind, sky_flags, AssetId, AssetKind, LevelAssetRecord, LevelRoomRecord,
    ResidencyManager, RoomIndex,
};
use psx_vram::map::{ClaimError, Owner, Policy, RestoreFn, VramMap};
use psx_vram::{
    upload_16bpp, upload_bytes, Clut, TextureDepth, TexturePage, VramAllocator, VramHandle,
    VramRect, VramRegionSource,
};
use upload_queue::{VramUploadJob, VramUploadKind, VramUploadQueue};

/// Sentinel for "no room" in room-index arrays.
const INVALID_ROOM_INDEX: RoomIndex = RoomIndex(u16::MAX);

/// Pixel fonts are short (glyph_h <= 16), so a 128-row atlas cap is
/// generous; the game sizes its [`FontPackScratch`] from this and the
/// streamed sky chunk (the dominant consumer).
pub const FONT_ATLAS_MAX_ROWS: usize = 128;

/// Cooked sky panorama CLUT entries per palette band.
pub const SKY_PANORAMA_CLUT_ENTRIES: u16 = 16;
/// Cooked sky panorama palette band count (one CLUT row per band).
pub const SKY_PANORAMA_PALETTE_BANDS: usize = 8;
/// Cooked sky panorama width in texels (two side-by-side 4bpp pages).
pub const SKY_PANORAMA_WIDTH: u16 = 512;
/// Cooked sky panorama height in texels.
pub const SKY_PANORAMA_HEIGHT: u16 = 256;

/// Six independently quantised 16-colour palettes for a cube environment.
pub const DIRECTIONAL_SKY_CLUT_ENTRIES: u16 = 6 * 16;
/// Width of the six-face source atlas: six adjacent 4bpp texture pages.
pub const DIRECTIONAL_SKY_ATLAS_WIDTH: u16 = 1536;
/// Height of each full-resolution cube face.
pub const DIRECTIONAL_SKY_ATLAS_HEIGHT: u16 = 256;

/// Shadow decal's texel U origin inside the shared shadow/particle 4bpp
/// page. UVs are page-relative, so only the page base moves.
pub const SHADOW_TEXEL_U: u8 = 64;
/// Vitality-circle glyph origin inside the free lower-left 64x64 block of the
/// shared 128x128 gameplay-effects quadrant.
pub const VITALITY_CIRCLE_TEXEL_U: u8 = 0;
/// Vitality-circle glyph V origin inside the gameplay-effects quadrant.
pub const VITALITY_CIRCLE_TEXEL_V: u8 = 64;
/// HUD swap-dial origin in the otherwise-unused upper-left of the shared
/// gameplay-effects quadrant.  It sits to the right of the particle decal and
/// above the world vitality-circle glyph, so no extra texture page is needed.
pub const VITALITY_HUD_DIAL_TEXEL_U: u8 = 16;
/// HUD swap-dial V origin inside the gameplay-effects quadrant.
pub const VITALITY_HUD_DIAL_TEXEL_V: u8 = 0;
/// Square HUD swap-dial edge in texels.
pub const VITALITY_HUD_DIAL_TEXEL_SIZE: u16 = 32;
/// Where the stance HUD's atlas starts inside the shared gameplay-effects quadrant, in texels from
/// the quadrant's corner: the lower-right 64 x 64 block, which the shadow decal (top right), the
/// particle decal and the swap dial (top left) and the vitality circle (lower left) leave free.
pub const STANCE_HUD_BLOCK: (u16, u16) = (64, 64);
/// Most palettes the stance HUD can take from the CLUT band.
pub const STANCE_HUD_MAX_CLUTS: usize = 40;

/// Particle decals use the U=0 half of the shared shadow/particle 4bpp page.
pub const PARTICLE_TEXEL_U: u8 = 0;
/// Generated particle decal edge in texels.
pub const PARTICLE_TEXTURE_SIZE: u16 = 16;
/// Generated particle decal row width in halfwords (4bpp).
pub const PARTICLE_TEXTURE_HALFWORDS_PER_ROW: u16 = PARTICLE_TEXTURE_SIZE / 4;

/// Streamed UI image VRAM slots created on menu entry, tracked so they
/// can be released on gameplay entry. One entry per streamed Texture
/// asset.
const MAX_UI_IMAGE_SLOTS: usize = 16;

/// Owner of the double-buffered framebuffer in [`VramRuntime::map`].
pub const OWNER_FRAMEBUFFER: Owner = Owner::new(0);
/// Owner of the managed CLUT band in [`VramRuntime::map`].
pub const OWNER_CLUT_BAND: Owner = Owner::new(1);
/// First owner number a scene state may use for a loan from [`VramRuntime::borrow_region`].
pub const OWNER_FIRST_LOAN: Owner = Owner::new(2);
/// Owners the runtime's ownership ledger holds: the two fixed regions plus
/// four loans (a cutscene, a menu backdrop, an FMV buffer and one spare).
const MAP_OWNERS: usize = 6;

const UI_TEXTURE_UPLOAD_MAX_STEPS: u8 = 8;

/// VRAM placement contract the game passes into every [`VramRuntime`]
/// method that reserves or allocates space (the PROJECTION-parameter
/// pattern): the framebuffer, the preferred room-material page band, the
/// preferred model-atlas region, and the managed CLUT band. Room and model
/// pages are backed by the unified allocator only when actually used.
#[derive(Copy, Clone)]
pub struct VramLayout {
    /// Double-buffered framebuffer rect, reserved from the allocator.
    pub framebuffer: VramRect,
    /// First VRAM x of the room-material 4bpp page band.
    pub room_tpage_base_x: u16,
    /// Shared room-material tpage (the band's first page).
    pub shared_tpage: TexturePage,
    /// Room-material band page stride in halfwords.
    pub room_tpage_stride_hw: u16,
    /// Largest square room texture edge in texels.
    pub room_tile_texels: u16,
    /// Model-atlas indexed-texture region origin page.
    pub model_tpage: TexturePage,
    /// Maximum physical halfword width reserved for one model atlas.
    pub model_tpage_max_halfwords: u16,
    /// The managed CLUT band: the strip under the framebuffer that no texture
    /// page covers (a page at page row 256 reaches VRAM row 511, so a band that
    /// shares rows with one shares its pixels). The allocator reserves it, so
    /// no page, strip or window can overlap it. Its height must equal the
    /// `CLUT_ROWS` the [`VramRuntime`] is instantiated with.
    pub clut_band: VramRect,
}

/// Shared transient load scratch (BSS, not on the stack). At boot it packs
/// every UI font into one combined atlas for a single `GP0(A0h)` upload; during
/// gameplay the fonts are already resident, so the same buffer is reused to
/// stage the CD-streamed sky chunk. The game sizes `LEN` to the larger of the
/// two uses (see [`FONT_ATLAS_MAX_ROWS`]). `repr(align(4))` guarantees the
/// u32-aligned staging view the CD read requires.
#[repr(C, align(4))]
pub struct FontPackScratch<const LEN: usize> {
    words: [u16; LEN],
}

impl<const LEN: usize> Default for FontPackScratch<LEN> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const LEN: usize> FontPackScratch<LEN> {
    /// Zero-initialized scratch; `const` so the game's static instance
    /// stays in `.bss`.
    pub const fn new() -> Self {
        Self { words: [0; LEN] }
    }

    /// The u16 view the font packer fills.
    fn words_mut(&mut self) -> &mut [u16] {
        &mut self.words
    }

    /// u32-aligned staging view of the first `words` u32s, for whole-sector
    /// CD reads. `None` when the request does not fit the buffer.
    #[cfg(feature = "cd-stream-bench")]
    pub fn stage_words_mut(&mut self, words: usize) -> Option<&mut [u32]> {
        if words.checked_mul(4)? > LEN.saturating_mul(2) {
            return None;
        }
        // SAFETY: `repr(align(4))` guarantees u32 alignment, the range is
        // in-bounds, and both views are plain old data. Both views alias
        // the same dead-after-boot buffer; the read fully consumes it
        // before the upload, and nothing else touches it during gameplay.
        Some(unsafe {
            core::slice::from_raw_parts_mut(self.words.as_mut_ptr().cast::<u32>(), words)
        })
    }

    /// Byte view of the first `bytes` staged bytes. The staged bytes are
    /// valid until the next read overwrites the buffer; consume them
    /// synchronously.
    #[cfg(feature = "cd-stream-bench")]
    pub fn staged_bytes(&self, bytes: usize) -> Option<&[u8]> {
        if bytes > LEN.saturating_mul(2) {
            return None;
        }
        // SAFETY: in-bounds u16 -> u8 view of plain old data.
        Some(unsafe { core::slice::from_raw_parts(self.words.as_ptr().cast::<u8>(), bytes) })
    }
}

/// One cached CD-streamed menu UI image. The bytes are loaded once from UI.PAK
/// after menu boot, then scene transitions upload their active images from this
/// RAM cache instead of seeking the disc again.
#[cfg(feature = "cd-stream-bench")]
#[derive(Copy, Clone)]
struct UiImageCacheEntry {
    asset: AssetId,
    bytes: usize,
    loaded: bool,
}

#[cfg(feature = "cd-stream-bench")]
impl UiImageCacheEntry {
    // Zero-initialized empty entry so the game's cache static stays in
    // `.bss`: `loaded: false` gates every read of the other fields, so
    // the old `AssetId(u16::MAX)` sentinel value was never observable.
    const EMPTY: Self = Self {
        asset: AssetId(0),
        bytes: 0,
        loaded: false,
    };
}

/// RAM cache for every streamed menu UI image over the game's
/// `(STAGE_WORDS, SLOTS)` budget. Each slot is fixed-width so the CD
/// reader can write directly into it as a u32-aligned destination;
/// zero-init `const` construction keeps the game's static instance in
/// `.bss`.
#[cfg(feature = "cd-stream-bench")]
pub struct UiImageCache<const STAGE_WORDS: usize, const SLOTS: usize> {
    words: [[u32; STAGE_WORDS]; SLOTS],
    entries: [UiImageCacheEntry; SLOTS],
    count: usize,
    ready: bool,
    defer_frames: u8,
}

#[cfg(feature = "cd-stream-bench")]
impl<const STAGE_WORDS: usize, const SLOTS: usize> Default for UiImageCache<STAGE_WORDS, SLOTS> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "cd-stream-bench")]
impl<const STAGE_WORDS: usize, const SLOTS: usize> UiImageCache<STAGE_WORDS, SLOTS> {
    /// Drop every cached image and mark the cache not ready, so the
    /// next menu-scene service pass re-preloads from CD. Called when
    /// gameplay takes over the cache's RAM (the menu/gameplay arena
    /// overlay); the bytes are about to be overwritten by room draws.
    pub fn invalidate(&mut self) {
        self.entries = [UiImageCacheEntry::EMPTY; SLOTS];
        self.count = 0;
        self.ready = false;
        self.defer_frames = 0;
    }

    /// Zero-initialized cache; `const` so the game's static instance
    /// stays in `.bss`.
    pub const fn new() -> Self {
        Self {
            words: [[0; STAGE_WORDS]; SLOTS],
            entries: [UiImageCacheEntry::EMPTY; SLOTS],
            count: 0,
            ready: false,
            defer_frames: 0,
        }
    }

    /// True once every streamed front-end UI image is resident in the RAM
    /// cache. The engine holds the menu CD-DA until this is true (see
    /// `Scene::front_end_assets_ready`) so the front-end never reads the
    /// CD while music plays.
    pub fn ready(&self) -> bool {
        self.ready
    }

    /// Start a short grace period after entering a menu scene. This lets the
    /// boot frame (or transition cover) present before the next UI.PAK read
    /// starts.
    pub fn note_menu_scene_entered(&mut self) {
        if !self.ready {
            self.defer_frames = 2;
        }
    }

    /// Consume one deferred frame; true while the grace period holds.
    pub fn defer_tick(&mut self) -> bool {
        if self.defer_frames != 0 {
            self.defer_frames -= 1;
            return true;
        }
        false
    }

    /// Stream the ENTIRE front-end UI image group from UI.PAK into the RAM
    /// cache in a SINGLE contiguous CD read, then mark the cache ready. The
    /// whole intro -> menu -> settings group is resident before the menu CD-DA
    /// starts (the engine holds music on `Scene::front_end_assets_ready` ->
    /// the cache's `ready`), so the front-end issues ZERO CD reads while music
    /// plays and navigation between those scenes needs no CD.
    ///
    /// The chunks are read back-to-back in one `SetLoc + ReadN .. Pause`
    /// session rather than one cycle per image. On a real CD-R, each separate
    /// cycle stops and re-seeks the drive (the menu's HUGE boot stall); the
    /// emulator has no seek model, so the win shows there only as the
    /// relocated-read penalty collapsing from N reads to 1.
    pub fn preload_all_contiguous(
        &mut self,
        cd: &mut cd_stream::CdController,
        assets: &'static [LevelAssetRecord],
        rooms: &'static [LevelRoomRecord],
        ui_pack_start_lba: u32,
        ui_pack_toc: &'static [LevelWorldPackEntryRecord],
    ) {
        if self.ready {
            return;
        }

        // Build the read plan from UI.PAK's TOC: only assets explicitly cooked
        // as front-end UI images belong in this cache. The same pack also holds
        // persistent model atlases and transient gameplay textures. The TOC is in disc
        // (ascending sector) order, exactly what the contiguous read requires.
        // Slot k holds chunk k, so its bytes land at the cache word
        // `k * STAGE_WORDS` that `image_bytes(k, ..)` reads back.
        let mut plans = [cd_stream::UiChunkPlan::EMPTY; SLOTS];
        let mut plan_assets = [AssetId(u16::MAX); SLOTS];
        let mut n = 0usize;
        let mut i = 0usize;
        while i < ui_pack_toc.len() && n < SLOTS {
            let entry = ui_pack_toc[i];
            i += 1;
            let asset_id = AssetId(entry.room.raw());
            let Some(asset) = find_asset_of_kind(assets, asset_id, AssetKind::Texture) else {
                continue;
            };
            if asset.flags & asset_flags::STREAMED_UI == 0
                || !asset.bytes.is_empty()
                || is_sky_panorama_asset(rooms, asset_id)
            {
                continue;
            }
            plans[n] = cd_stream::UiChunkPlan {
                sector_offset: entry.sector_offset,
                sector_count: entry.sector_count,
                byte_size: entry.byte_size as usize,
                checksum: entry.checksum,
                cache_word_start: n.saturating_mul(STAGE_WORDS),
            };
            plan_assets[n] = asset_id;
            n += 1;
        }

        if n == 0 {
            self.ready = true;
            return;
        }

        let mut statuses = [cd_stream::ROOM_CHUNK_STATUS_OK; SLOTS];
        cd_stream::read_chunks_contiguous(
            cd,
            ui_pack_start_lba,
            &plans[..n],
            self.words.as_flattened_mut(),
            &mut statuses[..n],
        );

        // Record one cache entry per planned chunk at its slot. A chunk that
        // failed its read/checksum is left `loaded = false` so the uploader
        // (which checks `loaded`) skips it exactly like a cache miss; COUNT is
        // the plan count so the lookup scans every slot.
        let mut k = 0usize;
        while k < n {
            self.entries[k] = UiImageCacheEntry {
                asset: plan_assets[k],
                bytes: plans[k].byte_size,
                loaded: statuses[k] == cd_stream::ROOM_CHUNK_STATUS_OK,
            };
            k += 1;
        }
        self.count = n;
        self.ready = true;
    }

    /// Advance menu UI streaming by at most one CD chunk, then upload any
    /// active scene image whose bytes are already cached. Prioritising the
    /// active scene keeps the visible menu complete, while the fallback
    /// preloads the other menu states so later transitions avoid CD reads.
    /// Collapsed from the game's glue in phase 1.5: one owner drives the
    /// defer window, the contiguous preload, and the VRAM upload pass.
    pub fn service_menu_images<
        const RAM_ASSETS: usize,
        const VRAM_ASSETS: usize,
        const TPAGES: usize,
        const CLUT_ROWS: usize,
    >(
        &mut self,
        vram: &mut VramRuntime<RAM_ASSETS, VRAM_ASSETS, TPAGES, CLUT_ROWS>,
        layout: VramLayout,
        cd: &mut cd_stream::CdController,
        scene_id: u16,
        ui_scenes: &'static [LevelUiScene],
        ui_nodes: &'static [LevelUiNodeRecord],
        assets: &'static [LevelAssetRecord],
        rooms: &'static [LevelRoomRecord],
        ui_pack_start_lba: u32,
        ui_pack_toc: &'static [LevelWorldPackEntryRecord],
    ) {
        if scene_id == UI_SCENE_NONE {
            return;
        }

        if self.defer_tick() {
            vram.load_ui_images_for_scene(
                layout, self, scene_id, ui_scenes, ui_nodes, assets, rooms,
            );
            return;
        }

        // Stream the WHOLE front-end UI image run from UI.PAK in ONE
        // contiguous CD read (one seek, sequential sectors, one pause)
        // instead of N separate SetLoc+ReadN+Pause cycles. Each per-image
        // cycle forces a real CD-R drive to stop/seek/re-acquire -- a HUGE
        // boot stall on hardware, cheap only in the emulator. The front-end
        // CD-DA is held until this completes (the game gates its
        // front-end-assets-ready on `ready`), so no music contends with
        // the read.
        if !self.ready() {
            self.preload_all_contiguous(cd, assets, rooms, ui_pack_start_lba, ui_pack_toc);
        }
        vram.load_ui_images_for_scene(layout, self, scene_id, ui_scenes, ui_nodes, assets, rooms);
    }

    fn find_entry(&self, asset_id: AssetId) -> Option<(usize, UiImageCacheEntry)> {
        let mut i = 0usize;
        while i < self.count {
            let entry = self.entries[i];
            if entry.loaded && entry.asset == asset_id {
                return Some((i, entry));
            }
            i += 1;
        }
        None
    }

    /// Cached bytes for `asset_id`, when its chunk loaded. The upload
    /// resolver's streamed-UI source (see `VramRuntime::step_uploads`).
    pub fn bytes_for(&self, asset_id: AssetId) -> Option<&[u8]> {
        let (slot, entry) = self.find_entry(asset_id)?;
        self.image_bytes(slot, entry.bytes)
    }

    fn image_bytes(&self, slot: usize, bytes: usize) -> Option<&[u8]> {
        if slot >= SLOTS || bytes > STAGE_WORDS.saturating_mul(4) {
            return None;
        }
        // SAFETY: in-bounds u32 -> u8 view of one cache slot row (chunk
        // byte sizes never exceed a slot; plain old data).
        Some(unsafe { core::slice::from_raw_parts(self.words[slot].as_ptr().cast::<u8>(), bytes) })
    }
}

/// Per-asset upload bookkeeping. When a texture asset becomes
/// VRAM-resident we record its CLUT word, tpage word, and texture
/// window so the per-frame material build can reconstruct its
/// `TextureMaterial` without re-walking the upload code.
#[derive(Copy, Clone)]
pub struct VramSlot {
    /// Asset occupying this slot.
    pub asset: AssetId,
    /// CLUT stamping variant the slot was uploaded with.
    pub clut_mode: VramSlotClutMode,
    /// True once the async upload fully landed.
    pub ready: bool,
    /// GP0 CLUT word of the slot's palette.
    pub clut_word: u16,
    /// GP0 tpage word of the slot's texture page.
    pub tpage_word: u16,
    /// GP0(E2) texture window of the slot's packed placement.
    pub texture_window: TextureWindow,
    /// Uploaded texture width in texels.
    pub texture_width: u16,
    /// Uploaded texture height in texels.
    pub texture_height: u16,
    /// Allocator handle for the texture window/page this slot owns. `Empty` when
    /// the slot shares another slot's pixels (a CLUT-only variant), occupies the
    /// shared small-model page, or is a gameplay-scoped sky freed elsewhere.
    pub region: VramHandle,
    /// Allocator handle for this slot's CLUT. `Empty` if not separately owned.
    pub clut_region: VramHandle,
}

/// CLUT stamping variant a [`VramSlot`] was uploaded with.
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum VramSlotClutMode {
    /// Palette entry 0 forced opaque (room/world materials).
    OpaqueZero,
    /// Palette entry 0 left transparent (props, UI with alpha).
    TransparentZero,
    /// Indexed model atlas palette (4bpp or 8bpp).
    ModelAtlas,
    /// Recoloured palette copy of a resident texture. Owns only its CLUT; the
    /// number tells one texture's copies apart.
    ModelAtlasVariant(u8),
    /// Streamed sky panorama band palettes.
    SkyPanorama,
    /// Three-page, six-face scenic cube environment.
    DirectionalSky,
}

/// Texture layout selected by the scene-level sky definition.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SkyTextureKind {
    /// Cooker-generated 512x256 multi-palette panorama.
    Panorama,
    /// Masked foreground plus opaque background Quake pair.
    QuakeLayered,
    /// Six adjacent directional 256x256 faces.
    Cube,
}

const VRAM_SLOT_EMPTY: Option<VramSlot> = None;

/// `true` when `asset_id` is referenced as a room's sky cyclorama panorama.
/// The runtime manifest does not carry the host-side streamed class, so the
/// menu UI-image loader and the gameplay sky loader tell their streamed
/// (empty-bytes) Texture assets apart by this room-table lookup.
pub fn is_sky_panorama_asset(rooms: &'static [LevelRoomRecord], asset_id: AssetId) -> bool {
    scene_sky_texture_kind(rooms, asset_id) == Some(SkyTextureKind::Panorama)
}

/// Return the scene-sky layout that owns `asset_id`, if any. Enabled-only
/// legacy records are interpreted as panoramas.
pub fn scene_sky_texture_kind(
    rooms: &'static [LevelRoomRecord],
    asset_id: AssetId,
) -> Option<SkyTextureKind> {
    rooms.iter().find_map(|room| {
        if room.sky.flags & sky_flags::ENABLED == 0 || room.sky.texture_asset != asset_id {
            return None;
        }
        match room.sky.flags & sky_flags::PROJECTION_MASK {
            0 | sky_flags::PANORAMA => Some(SkyTextureKind::Panorama),
            sky_flags::QUAKE_LAYERED => Some(SkyTextureKind::QuakeLayered),
            sky_flags::CUBE => Some(SkyTextureKind::Cube),
            _ => None,
        }
    })
}

/// Baked (non-streamed) texture bytes for `asset_id` out of the asset
/// table: the upload resolver's primary source. Streamed textures carry
/// empty baked bytes and resolve from their RAM cache instead.
pub fn baked_texture_bytes(
    assets: &'static [LevelAssetRecord],
    asset_id: AssetId,
) -> Option<&'static [u8]> {
    let asset = find_asset_of_kind(assets, asset_id, AssetKind::Texture)?;
    if asset.bytes.is_empty() {
        return None;
    }
    Some(asset.bytes)
}

/// The upload queue's byte-resolution rule (see `VramRuntime::step_uploads`):
/// a queued job's bytes come from the asset table when baked, else from
/// the streamed-UI RAM cache. One definition so the game's resolver and
/// the crate's internal UI passes can never disagree.
#[cfg(feature = "cd-stream-bench")]
pub fn resolve_upload_bytes<'a, const STAGE_WORDS: usize, const SLOTS: usize>(
    assets: &'static [LevelAssetRecord],
    ui_images: &'a UiImageCache<STAGE_WORDS, SLOTS>,
    asset_id: AssetId,
) -> Option<&'a [u8]> {
    baked_texture_bytes(assets, asset_id).or_else(|| ui_images.bytes_for(asset_id))
}

/// Clamp a texture edge into the u8 the render material carries.
pub fn vram_slot_texture_size_u8(size: u16) -> u8 {
    size.min(u16::from(u8::MAX)) as u8
}

/// Mark `slots[index]` ready and record the asset VRAM-resident. Free fn
/// (not a method) so the upload queue's step closure can borrow the slot
/// table and residency tracker while the queue itself is `&mut`.
fn mark_vram_slot_ready<const RAM_ASSETS: usize, const VRAM_ASSETS: usize>(
    slots: &mut [Option<VramSlot>; VRAM_ASSETS],
    residency: &mut ResidencyManager<RAM_ASSETS, VRAM_ASSETS>,
    index: usize,
) {
    let Some(mut slot) = slots.get(index).copied().flatten() else {
        return;
    };
    slot.ready = true;
    slots[index] = Some(slot);
    let _ = residency.mark_vram_resident(slot.asset);
}

/// VRAM residency/upload runtime: the slot table, the unified allocator,
/// the residency contract tracker, the async upload queue, and the
/// sky/decal placements, owned as one struct. The game supplies its
/// budget consts as the generic parameters (RAM/VRAM residency table
/// capacities, room band page count, managed CLUT rows) and keeps ONE
/// instance in its own static storage (the carve pattern).
pub struct VramRuntime<
    const RAM_ASSETS: usize,
    const VRAM_ASSETS: usize,
    const TPAGES: usize,
    const CLUT_ROWS: usize,
> {
    /// Residency manager -- tracks which AssetIds are RAM/VRAM
    /// resident across frames.
    residency: ResidencyManager<RAM_ASSETS, VRAM_ASSETS>,
    slots: [Option<VramSlot>; VRAM_ASSETS],
    /// Number of VRAM slots used so far across room textures and model atlases.
    slot_count: usize,
    /// The single owner of VRAM. Stage 1 routes fonts through it; later stages
    /// fold in room textures, models, sky, shadow and particle.
    allocator: VramAllocator<TPAGES, CLUT_ROWS>,
    /// Set once the still-hardcoded VRAM regions are reserved in `allocator`.
    regions_reserved: bool,
    /// Allocator ownership for the active scene's font pack. Menu and gameplay
    /// use different packs; retaining these handles lets a transition return
    /// the old pages instead of pinning every front-end font for the session.
    font_set: Option<FontSetVram>,
    /// Number of fonts in `font_set`. The current cooked flow has two resource
    /// sets (all menu fonts versus the single gameplay HUD font), so count is a
    /// sufficient and allocation-free identity key.
    font_count: u8,
    /// The lower-right 128x128 quadrant of a one-page font pack when its upload
    /// stays in the upper half. Gameplay shadow and particle pixels borrow this
    /// otherwise-unused space; the font pack remains the sole page owner.
    font_effect_page: Option<TexturePage>,
    /// Current room at the last eviction pass. Eviction only runs when the
    /// streamed residency set shifts (the player crosses into a new room),
    /// keeping it off the per-frame path.
    last_evict_room: RoomIndex,
    /// Sky panorama placement, filled by `ensure_sky_panorama_uploaded` from
    /// the unified allocator: two contiguous 4bpp page words + one CLUT word
    /// per band.
    sky_page_tpage_words: [u16; 2],
    sky_clut_words: [u16; SKY_PANORAMA_PALETTE_BANDS],
    /// Allocator handles for the sky panorama's two-page run and per-band
    /// CLUTs. Captured at upload so `release_streamed_sky` can return them to
    /// the unified allocator on gameplay exit. `Empty` while the sky is not
    /// resident.
    sky_page_region: VramHandle,
    /// Primary picture atlas when the level has no cube sky.
    card_pages: Option<(VramHandle, u16)>,
    /// A second picture atlas for the far panels (four pages in a row), kept
    /// for the gameplay: its run in the allocator and the texture-page word of its first
    /// page. `Empty` and 0 until [`Self::reserve_panel_atlas`] gets one.
    panel_atlas_region: VramHandle,
    panel_atlas_word: u16,
    /// The allocator was asked this gameplay (it is asked once).
    panel_atlas_tried: bool,
    sky_clut_regions: [VramHandle; SKY_PANORAMA_PALETTE_BANDS],
    /// Up to four 128x128 4bpp model atlases occupy the quadrants of one page.
    /// Shadow and particle pixels normally borrow the gameplay font page; if a
    /// future font pack fills that page, the fourth quadrant is reserved as a
    /// safe fallback.
    small_texture_page: Option<TexturePage>,
    small_texture_region: VramHandle,
    small_model_quadrants: u8,
    shadow_clut_region: VramHandle,
    vitality_circle_clut_region: VramHandle,
    particle_clut_region: VramHandle,
    /// The stance HUD's palettes, 16 entries each, in the CLUT band.
    stance_hud_cluts: [VramHandle; STANCE_HUD_MAX_CLUTS],
    /// Ownership ledger for the fixed regions (framebuffer, CLUT band) and for
    /// loans of space a scene state needs outside the allocator (see
    /// [`Self::borrow_region`]). The allocator stays the authority for
    /// everything it hands out; a map entry per allocation would cost more RAM
    /// than Cortex has to spare.
    map: VramMap<MAP_OWNERS>,
    upload_queue: VramUploadQueue,
    /// Streamed UI image VRAM slots created on menu entry, tracked so they
    /// can be released on gameplay entry. One entry per streamed Texture
    /// asset.
    ui_image_slots: [Option<AssetId>; MAX_UI_IMAGE_SLOTS],
    /// New slots are taken from the top of the table down instead of from the
    /// bottom up ([`Self::set_slots_from_top`]).
    slots_from_top: bool,
    /// The palette mode the last few textures' headers picked
    /// ([`Self::ensure_texture_uploaded_lazily`]): asset id and 1 opaque /
    /// 2 transparent index zero, 0 for an empty entry.
    texture_modes: [(u16, u8); TEXTURE_MODE_MEMO],
    texture_mode_next: u8,
}

/// Textures whose header mode is remembered: the ones a frame draws models
/// with (the player's covering texture and a few fighters').
const TEXTURE_MODE_MEMO: usize = 4;

impl<
        const RAM_ASSETS: usize,
        const VRAM_ASSETS: usize,
        const TPAGES: usize,
        const CLUT_ROWS: usize,
    > VramRuntime<RAM_ASSETS, VRAM_ASSETS, TPAGES, CLUT_ROWS>
{
    /// All-zero-bytes placeholder so a game can hold this runtime inside a
    /// link-time-zero (`.bss`) arena static instead of storing `new`'s
    /// non-zero image (allocator CLUT base, eviction sentinel) in the flat
    /// PSX-EXE. The value is NOT ready for use: assign `Self::new(layout)`
    /// over it (once, before first use) to stamp the real initial state.
    ///
    /// Zero-bytes validity, field by field: integer/bool/array fields are
    /// plain old data; `VramHandle`/`VramSlotClutMode` and the upload
    /// queue's enums all have a valid variant at discriminant 0; the
    /// niche-optimized `Option`s (`Option<VramSlot>`, `Option<Tpage>`)
    /// read back as `Some(zeroed payload)` whose payload is itself a valid
    /// (if meaningless) value; `Option<&[u8]>` reads back as `None`.
    pub const fn zeroed() -> Self {
        // SAFETY: every field tolerates the all-zero bit pattern (see the
        // doc above); the placeholder is overwritten by `new` before use.
        unsafe { core::mem::zeroed() }
    }

    /// Empty runtime whose CLUTs all lie in `layout.clut_band`, reserved in the
    /// allocator; `const` so the game can keep it in static storage.
    pub const fn new(layout: VramLayout) -> Self {
        Self {
            residency: ResidencyManager::new(),
            slots: [VRAM_SLOT_EMPTY; VRAM_ASSETS],
            slot_count: 0,
            allocator: VramAllocator::with_clut_band(layout.clut_band),
            regions_reserved: false,
            font_set: None,
            font_count: 0,
            font_effect_page: None,
            last_evict_room: INVALID_ROOM_INDEX,
            sky_page_tpage_words: [0; 2],
            sky_clut_words: [0; SKY_PANORAMA_PALETTE_BANDS],
            sky_page_region: VramHandle::Empty,
            card_pages: None,
            panel_atlas_region: VramHandle::Empty,
            panel_atlas_word: 0,
            panel_atlas_tried: false,
            sky_clut_regions: [VramHandle::Empty; SKY_PANORAMA_PALETTE_BANDS],
            small_texture_page: None,
            small_texture_region: VramHandle::Empty,
            small_model_quadrants: 0,
            shadow_clut_region: VramHandle::Empty,
            vitality_circle_clut_region: VramHandle::Empty,
            particle_clut_region: VramHandle::Empty,
            stance_hud_cluts: [VramHandle::Empty; STANCE_HUD_MAX_CLUTS],
            map: VramMap::new(),
            upload_queue: VramUploadQueue::new(),
            ui_image_slots: [None; MAX_UI_IMAGE_SLOTS],
            slots_from_top: false,
            texture_modes: [(0, 0); TEXTURE_MODE_MEMO],
            texture_mode_next: 0,
        }
    }

    /// Find a free VRAM slot index, reusing holes left by eviction before growing
    /// into fresh entries. Returns `None` when the slot table is full.
    fn next_vram_slot(&self) -> Option<usize> {
        let slot = if self.slots_from_top {
            (0..VRAM_ASSETS).rev().find(|&i| self.slots[i].is_none())
        } else {
            (0..VRAM_ASSETS).find(|&i| self.slots[i].is_none())
        };
        if slot.is_none() {
            // The residency table is the binding VRAM budget for distinct
            // resident textures; record the overflow so the otherwise-silent drop is
            // observable (counter-log / overlay) instead of a flat untextured surface.
            telemetry::counter(telemetry::counter::VRAM_SLOT_TABLE_FULL, 1);
        }
        slot
    }

    /// Take new slots from the top of the table down (`true`) or from the bottom
    /// up (`false`, the default). Lookups walk the table from the bottom, so
    /// textures that are uploaded once and then only looked up when a room
    /// binds them (a level's materials, uploaded behind the loading screen)
    /// go to the top, and the slots the frame looks up keep the low indices
    /// they would have had without them.
    pub fn set_slots_from_top(&mut self, from_top: bool) {
        self.slots_from_top = from_top;
    }

    /// Release slot `i`'s VRAM (texture window/page + CLUT) to the allocator, drop
    /// its residency mark, and clear the slot for reuse. Caller must ensure the slot
    /// is `ready`: a slot with a pending upload job must not be freed, or the async
    /// writeback would land in a slot that has since been reused.
    fn free_vram_slot(&mut self, i: usize) {
        if let Some(slot) = self.slots[i].take() {
            self.allocator.free(slot.region);
            self.allocator.free(slot.clut_region);
            let _ = self.residency.mark_vram_evicted(slot.asset);
            self.slot_count = self.slot_count.saturating_sub(1);
            telemetry::counter(telemetry::counter::VRAM_SLOTS_FREED, 1);
        }
    }

    /// Free the room-texture VRAM slot a streamed UI image occupies, if any.
    /// Tries both 4bpp clut modes since a UI image's transparency flag decides
    /// which mode `ensure_ui_texture_uploaded` picked.
    fn free_room_texture_vram_slot(&mut self, asset_id: AssetId) {
        for i in 0..VRAM_ASSETS {
            if let Some(slot) = self.slots[i] {
                if slot.asset == asset_id
                    && matches!(
                        slot.clut_mode,
                        VramSlotClutMode::OpaqueZero
                            | VramSlotClutMode::TransparentZero
                            | VramSlotClutMode::DirectionalSky
                    )
                {
                    self.free_vram_slot(i);
                }
            }
        }
    }

    /// Reserve the framebuffer and every region still owned by legacy hardcoded
    /// uploads, so the allocator places fonts in the remaining free VRAM without
    /// collision. Each reserved region migrates into managed allocation in a later
    /// stage.
    fn reserve_static_vram_regions(&mut self, layout: VramLayout) {
        // Double-buffered framebuffer.
        self.allocator.reserve_rect(layout.framebuffer);
        // The ledger mirrors the two fixed regions; the CLUT band is already
        // reserved by `VramAllocator::with_clut_band`.
        let _ = self
            .map
            .claim(OWNER_FRAMEBUFFER, layout.framebuffer, Policy::Persist);
        let _ = self
            .map
            .claim(OWNER_CLUT_BAND, layout.clut_band, Policy::Persist);
        // Room-material pages are backed lazily by the unified allocator; this
        // call records their preferred range without reserving unused capacity.
        self.allocator
            .reserve_room_band(layout.room_tpage_base_x, 0);
        // The draw-done block lives in the CLUT band's corner (see
        // `VramAllocator::draw_done_scratch`), not under the page at the bottom right of VRAM.
        #[cfg(target_arch = "mips")]
        {
            let block = self.allocator.draw_done_scratch();
            psx_io::gpu::set_draw_done_scratch(block.x, block.y);
        }
        // The old x=320..384 lower-page gap existed only to preserve a
        // historical model base. Every consumer now carries its allocated
        // tpage, so the aligned page at x=320 is ordinary usable VRAM.
    }

    /// Reserve the static VRAM regions on first call, then make `fonts` the
    /// active scene's complete font set. Changing resource sets releases the
    /// previous page run and shared CLUT before uploading the replacement in a
    /// single `GP0(A0h)` transfer.
    ///
    /// Returns `true` only when the complete requested set is available; every
    /// `false` result leaves all output slots empty.
    #[must_use = "a false result means no complete font set is available"]
    pub fn acquire_shared_ui_fonts<const LEN: usize>(
        &mut self,
        layout: VramLayout,
        scratch: &mut FontPackScratch<LEN>,
        fonts: &[&'static BitmapFont],
        ui_fonts: &mut [Option<FontAtlas>],
    ) -> bool {
        if !self.regions_reserved {
            self.reserve_static_vram_regions(layout);
            self.regions_reserved = true;
        }
        if fonts.is_empty() {
            self.release_ui_fonts(ui_fonts);
            return true;
        }
        if fonts.len() > ui_fonts.len() {
            ui_fonts.fill(None);
            return false;
        }
        if usize::from(self.font_count) == fonts.len()
            && self.font_set.is_some()
            && ui_fonts[..fonts.len()].iter().all(Option::is_some)
        {
            return true;
        }

        self.release_ui_fonts(ui_fonts);
        let metrics = font_pack_metrics(fonts);
        let Some(font_set) =
            upload_fonts(fonts, &mut self.allocator, scratch.words_mut(), ui_fonts)
        else {
            return false;
        };
        if !ui_fonts[..fonts.len()].iter().all(Option::is_some) {
            self.allocator.free(font_set.pages);
            self.allocator.free(font_set.clut);
            ui_fonts.fill(None);
            return false;
        }
        self.font_set = Some(font_set);
        self.font_count = fonts.len().min(usize::from(u8::MAX)) as u8;
        self.font_effect_page = match (metrics, font_set.pages) {
            (Some(metrics), VramHandle::Rect(rect))
                if metrics.pages == 1 && metrics.upload_rows <= 128 =>
            {
                Some(TexturePage::new(rect.x, rect.y, TextureDepth::Bit4))
            }
            _ => None,
        };
        true
    }

    /// Return the active font pack to the allocator and invalidate every
    /// caller-visible atlas. VRAM bytes are deliberately not cleared: the next
    /// owner overwrites them, while allocator ownership remains authoritative.
    pub fn release_ui_fonts(&mut self, ui_fonts: &mut [Option<FontAtlas>]) {
        if let Some(font_set) = self.font_set.take() {
            self.allocator.free(font_set.pages);
            self.allocator.free(font_set.clut);
        }
        self.font_count = 0;
        self.font_effect_page = None;
        ui_fonts.fill(None);
    }

    /// Advance the upload queue by up to `row_budget` texture rows,
    /// marking completed slots ready. Returns whether any job completed.
    /// `resolve` maps a queued job's [`AssetId`] back to its source
    /// bytes (the game's asset table, or its streamed-UI cache); the
    /// queue re-resolves per step instead of retaining slices, so the
    /// sources only need to outlive this call.
    pub fn step_uploads<'r>(
        &mut self,
        row_budget: u16,
        resolve: &impl Fn(AssetId) -> Option<&'r [u8]>,
    ) -> bool {
        let Self {
            upload_queue,
            slots,
            residency,
            ..
        } = self;
        upload_queue.step(row_budget, resolve, |index| {
            mark_vram_slot_ready(slots, residency, index)
        })
    }

    /// True while no upload job is in flight.
    pub fn uploads_idle(&self) -> bool {
        self.upload_queue.is_idle()
    }

    /// Run the VRAM upload queue to idle so the shared UI staging buffer can be
    /// safely overwritten. Bounded so a stuck job can't hang the loader.
    #[cfg(feature = "cd-stream-bench")]
    fn drain_ui_upload_queue<'r>(
        &mut self,
        layout: VramLayout,
        resolve: &impl Fn(AssetId) -> Option<&'r [u8]>,
    ) {
        let mut steps = 0u32;
        while !self.upload_queue.is_idle() && steps < 4096 {
            self.step_uploads(layout.room_tile_texels, resolve);
            steps += 1;
        }
    }

    /// Sky panorama page tpage word (`page` 0 or 1).
    pub fn sky_panorama_tpage_word(&self, page: usize) -> u16 {
        self.sky_page_tpage_words[page.min(1)]
    }

    /// Sky panorama CLUT word for `band`.
    pub fn sky_panorama_clut_word(&self, band: usize) -> u16 {
        self.sky_clut_words[band.min(SKY_PANORAMA_PALETTE_BANDS - 1)]
    }

    fn small_texture_page(&mut self) -> Option<TexturePage> {
        if self.small_texture_page.is_none() {
            let (tpage, region) = self.allocator.alloc_page_run(1, TextureDepth::Bit4, 256)?;
            self.small_texture_page = Some(tpage);
            self.small_texture_region = region;
        }
        self.small_texture_page
    }

    fn allocate_small_model_quadrant(&mut self) -> Option<(TexturePage, u8, u8)> {
        let page = self.small_texture_page()?;
        for quadrant in 0..4u8 {
            let bit = 1u8 << quadrant;
            if self.small_model_quadrants & bit != 0 {
                continue;
            }
            self.small_model_quadrants |= bit;
            let origin_u = if quadrant & 1 == 0 { 0 } else { 128 };
            let origin_v = if quadrant & 2 == 0 { 0 } else { 128 };
            return Some((page, origin_u, origin_v));
        }
        None
    }

    /// Page whose lower-right quadrant holds generated gameplay effects.
    /// Prefer unused pixels in the resident HUD-font page. If the active font
    /// pack is too tall, reserve quadrant three of the small-model page and
    /// retain the previous collision-free layout.
    fn effect_texture_page(&mut self) -> Option<TexturePage> {
        if let Some(page) = self.font_effect_page {
            return Some(page);
        }
        let page = self.small_texture_page()?;
        self.small_model_quadrants |= 1 << 3;
        Some(page)
    }

    /// Upload the circular floor shadow decal (a 64x64 4bpp `Texture` blob)
    /// onto the shared shadow/particle page.
    ///
    /// The blend is [`BlendMode::Average`], not subtract: `(background +
    /// texel) / 2` with a black texel halves whatever the floor was, so one
    /// decal reads as a shadow on every floor brightness in the level and can
    /// never clip a dark floor to a flat black hole. Subtract's constant
    /// absolute darkening cannot do both.
    ///
    /// Averaging only happens for texels whose CLUT entry sets STP (bit 15) --
    /// see [`Color555::with_stp`][psx_vram::Color555::with_stp]. The decal
    /// shipped with STP clear on all sixteen entries, so the GPU painted it
    /// opaque at the palette's own near-black greys instead of blending:
    /// measured against an `actor-shadows-off` build on the benchmark tape it
    /// moved the floor by at most 30 of 255, against 123 once the palette
    /// carried STP. The blob is authored offline.
    pub fn upload_shadow_texture(&mut self, shadow_circle_blob: &[u8]) -> Option<TextureMaterial> {
        let texture = Texture::from_bytes(shadow_circle_blob).ok()?;
        if texture.width() != 64 || texture.height() != 64 || texture.clut_entries() != 16 {
            return None;
        }

        let page = self.effect_texture_page()?;
        let (clut, clut_region) = self.allocator.alloc_clut(texture.clut_entries())?;
        self.shadow_clut_region = clut_region;
        upload_bytes(
            VramRect::new(
                page.x() + 128 / 4 + u16::from(SHADOW_TEXEL_U) / 4,
                page.y() + 128,
                texture.halfwords_per_row(),
                texture.height(),
            ),
            texture.pixel_bytes(),
        );
        upload_clut(
            VramRect::new(clut.x(), clut.y(), texture.clut_entries(), 1),
            texture.clut_bytes(),
        );

        Some(
            TextureMaterial::blended(
                clut.uv_word(),
                page.uv_word(0),
                (0x80, 0x80, 0x80),
                BlendMode::Average,
            )
            .with_raw_texture(true)
            .with_texture_window(TextureWindow::power_of_two_tile(128, 128, 128, 128)),
        )
    }

    /// Upload the 64x64 vitality-circle machine glyph into unused pixels of
    /// the shared gameplay-effects quadrant. Only its 16-entry CLUT consumes
    /// allocator space; the texels do not reserve another texture page.
    pub fn upload_vitality_circle_texture(
        &mut self,
        vitality_circle_blob: &[u8],
    ) -> Option<TextureMaterial> {
        let texture = Texture::from_bytes(vitality_circle_blob).ok()?;
        if texture.width() != 64 || texture.height() != 64 || texture.clut_entries() != 16 {
            return None;
        }

        let page = self.effect_texture_page()?;
        let (clut, clut_region) = self.allocator.alloc_clut(texture.clut_entries())?;
        self.vitality_circle_clut_region = clut_region;
        upload_bytes(
            VramRect::new(
                page.x() + 128 / 4 + u16::from(VITALITY_CIRCLE_TEXEL_U) / 4,
                page.y() + 128 + u16::from(VITALITY_CIRCLE_TEXEL_V),
                texture.halfwords_per_row(),
                texture.height(),
            ),
            texture.pixel_bytes(),
        );
        upload_clut(
            VramRect::new(clut.x(), clut.y(), texture.clut_entries(), 1),
            texture.clut_bytes(),
        );

        Some(
            TextureMaterial::blended(
                clut.uv_word(),
                page.uv_word(0),
                (0x80, 0x80, 0x80),
                BlendMode::Add,
            )
            .with_raw_texture(false)
            .with_texture_window(TextureWindow::power_of_two_tile(128, 128, 128, 128)),
        )
    }

    /// Upload the tintable 32x32 HUD swap dial into unused pixels of the
    /// shared gameplay-effects quadrant.  The dial intentionally shares the
    /// neutral grayscale CLUT allocated by [`Self::upload_vitality_circle_texture`]:
    /// this keeps the HUD addition to 512 bytes of texels and no extra runtime
    /// allocation or scene field.
    pub fn upload_vitality_hud_dial_texels(&mut self, vitality_hud_dial_blob: &[u8]) -> bool {
        let Ok(texture) = Texture::from_bytes(vitality_hud_dial_blob) else {
            return false;
        };
        if texture.width() != VITALITY_HUD_DIAL_TEXEL_SIZE
            || texture.height() != VITALITY_HUD_DIAL_TEXEL_SIZE
            || texture.clut_entries() != 16
        {
            return false;
        }

        let Some(page) = self.effect_texture_page() else {
            return false;
        };
        upload_bytes(
            VramRect::new(
                page.x() + 128 / 4 + u16::from(VITALITY_HUD_DIAL_TEXEL_U) / 4,
                page.y() + 128 + u16::from(VITALITY_HUD_DIAL_TEXEL_V),
                texture.halfwords_per_row(),
                texture.height(),
            ),
            texture.pixel_bytes(),
        );
        true
    }

    /// Generate and upload the 16x16 white circular particle sprite onto
    /// the shared shadow/particle page.
    pub fn upload_particle_texture(&mut self) -> Option<TextureMaterial> {
        let mut pixels = [0u8; (PARTICLE_TEXTURE_HALFWORDS_PER_ROW as usize)
            * (PARTICLE_TEXTURE_SIZE as usize)
            * 2];
        let mut row = 0usize;
        while row < PARTICLE_TEXTURE_SIZE as usize {
            let mut col = 0usize;
            while col < PARTICLE_TEXTURE_SIZE as usize {
                let dx = (col as i32 * 2 + 1) - PARTICLE_TEXTURE_SIZE as i32;
                let dy = (row as i32 * 2 + 1) - PARTICLE_TEXTURE_SIZE as i32;
                let inside = dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy)) <= 225;
                if inside {
                    let halfword = row * PARTICLE_TEXTURE_HALFWORDS_PER_ROW as usize + (col / 4);
                    let shift = (col & 3) * 4;
                    let raw = u16::from_le_bytes([pixels[halfword * 2], pixels[halfword * 2 + 1]])
                        | (1u16 << shift);
                    let packed = raw.to_le_bytes();
                    pixels[halfword * 2] = packed[0];
                    pixels[halfword * 2 + 1] = packed[1];
                }
                col += 1;
            }
            row += 1;
        }

        let mut clut = [0u8; 32];
        // Textured PS1 semi-transparency requires STP on the texel as well
        // as the primitive. Keep index zero transparent.
        let white = 0xFFFFu16.to_le_bytes();
        clut[2] = white[0];
        clut[3] = white[1];

        let page = self.effect_texture_page()?;
        let (clut_pos, clut_region) = self.allocator.alloc_clut(16)?;
        self.particle_clut_region = clut_region;
        upload_bytes(
            VramRect::new(
                page.x() + 128 / 4 + u16::from(PARTICLE_TEXEL_U) / 4,
                page.y() + 128,
                PARTICLE_TEXTURE_HALFWORDS_PER_ROW,
                PARTICLE_TEXTURE_SIZE,
            ),
            &pixels,
        );
        upload_clut(VramRect::new(clut_pos.x(), clut_pos.y(), 16, 1), &clut);

        Some(
            TextureMaterial::blended(
                clut_pos.uv_word(),
                page.uv_word(0),
                (0x80, 0x80, 0x80),
                BlendMode::Average,
            )
            .with_texture_window(TextureWindow::power_of_two_tile(128, 128, 128, 128)),
        )
    }

    /// Upload the stance HUD: its 4bpp atlas into the free lower-right block of the shared
    /// gameplay-effects quadrant (no page of its own) and each of its 16-entry palettes into a slot
    /// of the CLUT band. `atlas` is `atlas_hw_w` halfwords by `atlas_h` rows (at most 16 by 64);
    /// `cluts` holds the palettes one after another. The CLUT word of each is written to
    /// `clut_words`. Returns the texture page (the atlas is at [`STANCE_HUD_BLOCK`] in its
    /// effect quadrant, that is at texel `128 + 64` across and down), or `None`, with nothing
    /// left allocated, when the effect page or the CLUT band has no room or the data does not fit.
    /// The palettes are freed by [`Self::release_gameplay_vram`].
    #[allow(clippy::needless_range_loop)] // a failed alloc frees the slots before `i` by index
    pub fn upload_stance_hud(
        &mut self,
        atlas: &[u16],
        atlas_hw_w: u16,
        atlas_h: u16,
        cluts: &[u16],
        clut_words: &mut [u16],
    ) -> Option<TexturePage> {
        let count = cluts.len() / 16;
        if atlas_hw_w > 16
            || atlas_h > 64
            || atlas.len() != usize::from(atlas_hw_w) * usize::from(atlas_h)
            || !cluts.len().is_multiple_of(16)
            || count > STANCE_HUD_MAX_CLUTS
            || clut_words.len() < count
        {
            return None;
        }
        let page = self.effect_texture_page()?;
        let mut placed = [Clut::new(0, 0); STANCE_HUD_MAX_CLUTS];
        for i in 0..count {
            match self.allocator.alloc_clut(16) {
                Some((clut, region)) => {
                    self.stance_hud_cluts[i] = region;
                    placed[i] = clut;
                }
                None => {
                    for handle in &mut self.stance_hud_cluts[..i] {
                        self.allocator
                            .free(core::mem::replace(handle, VramHandle::Empty));
                    }
                    return None;
                }
            }
        }
        upload_16bpp(
            VramRect::new(
                page.x() + (128 + STANCE_HUD_BLOCK.0) / 4,
                page.y() + 128 + STANCE_HUD_BLOCK.1,
                atlas_hw_w,
                atlas_h,
            ),
            atlas,
        );
        for i in 0..count {
            let clut = placed[i];
            upload_16bpp(
                VramRect::new(clut.x(), clut.y(), 16, 1),
                &cluts[16 * i..16 * i + 16],
            );
            clut_words[i] = clut.uv_word();
        }
        Some(page)
    }

    /// Look up the VRAM slot a previously-uploaded asset occupies.
    /// The slot table is the source of truth -- the residency tracker only
    /// tracks the *contract*, which is pre-marked by `ensure_room_resident`
    /// before any actual upload runs.
    fn find_vram_slot(&self, asset_id: AssetId, clut_mode: VramSlotClutMode) -> Option<VramSlot> {
        // By reference: copying every 38-byte slot out of the table to test it
        // cost a frame's lookups more than the tests themselves.
        self.slots
            .iter()
            .flatten()
            .find(|s| s.ready && s.asset == asset_id && s.clut_mode == clut_mode)
            .copied()
    }

    /// Look up the sky panorama's VRAM slot, if the sky is uploaded. Used by the
    /// render path so a streamed (empty-bytes) sky resolves its already-uploaded
    /// slot instead of re-parsing empty asset bytes.
    pub fn find_sky_panorama_vram_slot(&self, asset_id: AssetId) -> Option<VramSlot> {
        self.find_vram_slot(asset_id, VramSlotClutMode::SkyPanorama)
    }

    /// Resolve the single scene sky regardless of its specialized layout.
    pub fn find_sky_texture_vram_slot(
        &self,
        kind: SkyTextureKind,
        asset_id: AssetId,
    ) -> Option<VramSlot> {
        let mode = match kind {
            SkyTextureKind::Panorama => VramSlotClutMode::SkyPanorama,
            SkyTextureKind::QuakeLayered => VramSlotClutMode::TransparentZero,
            SkyTextureKind::Cube => VramSlotClutMode::DirectionalSky,
        };
        self.find_vram_slot(asset_id, mode)
    }

    /// Ready room-texture slot (either 4bpp CLUT mode) for `asset_id`.
    pub fn find_room_texture_vram_slot(&self, asset_id: AssetId) -> Option<VramSlot> {
        self.slots
            .iter()
            .flatten()
            .find(|s| {
                s.ready
                    && s.asset == asset_id
                    && matches!(
                        s.clut_mode,
                        VramSlotClutMode::OpaqueZero
                            | VramSlotClutMode::TransparentZero
                            | VramSlotClutMode::DirectionalSky
                    )
            })
            .copied()
    }

    fn pending_vram_upload(&self, asset_id: AssetId, clut_mode: VramSlotClutMode) -> bool {
        self.slots
            .iter()
            .flatten()
            .any(|s| !s.ready && s.asset == asset_id && s.clut_mode == clut_mode)
            || self.upload_queue.contains(asset_id, clut_mode)
    }

    /// True while `asset_id` has a room-texture upload still in flight.
    pub fn pending_room_texture_upload(&self, asset_id: AssetId) -> bool {
        self.slots.iter().flatten().any(|s| {
            !s.ready
                && s.asset == asset_id
                && matches!(
                    s.clut_mode,
                    VramSlotClutMode::OpaqueZero
                        | VramSlotClutMode::TransparentZero
                        | VramSlotClutMode::DirectionalSky
                )
        })
    }

    /// Upload `asset_bytes` to VRAM if not already resident; return
    /// the slot record so the caller can build a TextureMaterial.
    /// Returns `None` if the texture parse fails or the VRAM table
    /// is full.
    pub fn ensure_texture_uploaded(
        &mut self,
        layout: VramLayout,
        asset_id: AssetId,
        asset_bytes: &[u8],
    ) -> Option<VramSlot> {
        let texture = Texture::from_bytes(asset_bytes).ok()?;
        let clut_mode = if texture.is_index_zero_transparent() {
            VramSlotClutMode::TransparentZero
        } else {
            VramSlotClutMode::OpaqueZero
        };
        self.ensure_texture_uploaded_with_clut_mode(layout, asset_id, asset_bytes, clut_mode)
    }

    /// [`Self::ensure_texture_uploaded`] that asks for the bytes only when
    /// the texture is not resident in VRAM. The palette mode its header
    /// picked is remembered per asset, so a resident texture is one slot
    /// lookup instead of a byte lookup and a header parse every draw.
    pub fn ensure_texture_uploaded_lazily<'a>(
        &mut self,
        layout: VramLayout,
        asset_id: AssetId,
        asset_bytes: impl FnOnce() -> Option<&'a [u8]>,
    ) -> Option<VramSlot> {
        let known = self
            .texture_modes
            .iter()
            .find(|(id, mode)| *mode != 0 && *id == asset_id.0)
            .map(|(_, mode)| *mode);
        if let Some(mode) = known {
            let clut_mode = if mode == 2 {
                VramSlotClutMode::TransparentZero
            } else {
                VramSlotClutMode::OpaqueZero
            };
            if let Some(slot) = self.find_vram_slot(asset_id, clut_mode) {
                return Some(slot);
            }
        }
        let asset_bytes = asset_bytes()?;
        let texture = Texture::from_bytes(asset_bytes).ok()?;
        let (clut_mode, mode) = if texture.is_index_zero_transparent() {
            (VramSlotClutMode::TransparentZero, 2)
        } else {
            (VramSlotClutMode::OpaqueZero, 1)
        };
        if known.is_none() {
            let next = usize::from(self.texture_mode_next) % TEXTURE_MODE_MEMO;
            self.texture_modes[next] = (asset_id.0, mode);
            self.texture_mode_next = ((next + 1) % TEXTURE_MODE_MEMO) as u8;
        }
        self.ensure_texture_uploaded_with_clut_mode(layout, asset_id, asset_bytes, clut_mode)
    }

    /// Upload a room material texture (palette entry 0 forced opaque).
    pub fn ensure_room_texture_uploaded(
        &mut self,
        layout: VramLayout,
        asset_id: AssetId,
        asset_bytes: &[u8],
    ) -> Option<VramSlot> {
        self.ensure_texture_uploaded_with_clut_mode(
            layout,
            asset_id,
            asset_bytes,
            VramSlotClutMode::OpaqueZero,
        )
    }

    /// Upload the scene's one sky texture through its specialized inner
    /// layout while keeping residency and lifetime under one owner. Load
    /// time: a drawn frame finds the slot first and calls this only once.
    #[cfg_attr(target_arch = "mips", optimize(size))]
    pub fn ensure_sky_texture_uploaded(
        &mut self,
        layout: VramLayout,
        kind: SkyTextureKind,
        asset_id: AssetId,
        asset_bytes: &[u8],
    ) -> Option<VramSlot> {
        match kind {
            SkyTextureKind::Panorama => self.ensure_sky_panorama_uploaded(asset_id, asset_bytes),
            SkyTextureKind::QuakeLayered => {
                self.ensure_layered_sky_texture_uploaded(layout, asset_id, asset_bytes)
            }
            SkyTextureKind::Cube => {
                self.ensure_directional_sky_texture_uploaded(layout, asset_id, asset_bytes)
            }
        }
    }

    /// Upload one Quake layered-sky pair into a dedicated room texture page.
    ///
    /// The source is two square power-of-two layers side by side (normally
    /// 256x128: masked foreground then opaque background). Unlike ordinary
    /// room materials it deliberately preserves transparent palette index
    /// zero, and unlike a texture-window allocation it may occupy the full
    /// 256-texel tpage width.
    pub fn ensure_layered_sky_texture_uploaded(
        &mut self,
        layout: VramLayout,
        asset_id: AssetId,
        asset_bytes: &[u8],
    ) -> Option<VramSlot> {
        let texture = Texture::from_bytes(asset_bytes).ok()?;
        let width = texture.width();
        let height = texture.height();
        if texture.clut_entries() != 16
            || width != height.saturating_mul(2)
            || !(16..=256).contains(&width)
            || !(8..=128).contains(&height)
            || !width.is_power_of_two()
            || !height.is_power_of_two()
        {
            return None;
        }
        self.ensure_large_ui_texture_uploaded_with_clut_mode(
            layout,
            asset_id,
            asset_bytes,
            VramSlotClutMode::TransparentZero,
        )
    }

    /// Upload the six-face scenic cube atlas into six adjacent 4bpp pages.
    ///
    /// Each page holds one 256x256 face. The source's 1536 texels become 384
    /// packed VRAM halfwords, exactly six 64-halfword texture pages. Six
    /// contiguous 16-colour palettes let packets select a face with
    /// `base_clut + face`. Index zero remains opaque because this is the far
    /// background, not Quake's masked foreground cloud layer.
    pub fn ensure_directional_sky_texture_uploaded(
        &mut self,
        _layout: VramLayout,
        asset_id: AssetId,
        asset_bytes: &[u8],
    ) -> Option<VramSlot> {
        if let Some(slot) = self.find_vram_slot(asset_id, VramSlotClutMode::DirectionalSky) {
            return Some(slot);
        }
        let texture = Texture::from_bytes(asset_bytes).ok()?;
        if texture.clut_entries() != DIRECTIONAL_SKY_CLUT_ENTRIES
            || texture.width() != DIRECTIONAL_SKY_ATLAS_WIDTH
            || texture.height() != DIRECTIONAL_SKY_ATLAS_HEIGHT
            || texture.halfwords_per_row() != DIRECTIONAL_SKY_ATLAS_WIDTH / 4
        {
            return None;
        }
        let expected_pixel_bytes = usize::from(texture.halfwords_per_row())
            .saturating_mul(usize::from(texture.height()))
            .saturating_mul(2);
        if texture.pixel_bytes().len() != expected_pixel_bytes
            || texture.clut_bytes().len() != usize::from(DIRECTIONAL_SKY_CLUT_ENTRIES) * 2
        {
            return None;
        }

        let idx = self.next_vram_slot()?;
        let (left_tpage, page_region) =
            self.allocator.alloc_page_run(6, TextureDepth::Bit4, 256)?;
        let (clut, clut_region) = match self.allocator.alloc_clut(DIRECTIONAL_SKY_CLUT_ENTRIES) {
            Some(allocation) => allocation,
            None => {
                self.allocator.free(page_region);
                telemetry::counter(telemetry::counter::VRAM_CLUT_FULL, 1);
                return None;
            }
        };

        telemetry::stage_begin(telemetry::stage::VRAM_UPLOAD);
        telemetry::counter(telemetry::counter::ROOM_TEXTURE_UPLOADS, 1);
        upload_bytes(
            VramRect::new(
                left_tpage.x(),
                left_tpage.y(),
                texture.halfwords_per_row(),
                texture.height(),
            ),
            texture.pixel_bytes(),
        );
        upload_model_clut(
            VramRect::new(clut.x(), clut.y(), DIRECTIONAL_SKY_CLUT_ENTRIES, 1),
            texture.clut_bytes(),
            false,
        );
        telemetry::stage_end(telemetry::stage::VRAM_UPLOAD);

        let slot = VramSlot {
            asset: asset_id,
            clut_mode: VramSlotClutMode::DirectionalSky,
            ready: true,
            clut_word: clut.uv_word(),
            tpage_word: left_tpage.uv_word(0),
            texture_window: TextureWindow::NONE,
            texture_width: texture.width(),
            texture_height: texture.height(),
            region: page_region,
            clut_region,
        };
        self.slots[idx] = Some(slot);
        self.slot_count += 1;
        let _ = self.residency.mark_vram_resident(asset_id);
        Some(slot)
    }

    /// Upload a UI texture, stepping the upload queue a bounded number of
    /// times (through `resolve`, see [`Self::step_uploads`]) so menu
    /// images resolve within the calling frame.
    pub fn ensure_ui_texture_uploaded<'r>(
        &mut self,
        layout: VramLayout,
        asset_id: AssetId,
        asset_bytes: &[u8],
        resolve: &impl Fn(AssetId) -> Option<&'r [u8]>,
    ) -> Option<VramSlot> {
        let texture = Texture::from_bytes(asset_bytes).ok()?;
        let clut_mode = if texture.is_index_zero_transparent() {
            VramSlotClutMode::TransparentZero
        } else {
            VramSlotClutMode::OpaqueZero
        };
        if let Some(slot) = self.find_vram_slot(asset_id, clut_mode) {
            self.track_ui_image_slot(asset_id);
            return Some(slot);
        }

        let use_large_ui_upload = texture.width() > layout.room_tile_texels
            || texture.height() > layout.room_tile_texels
            || room_texture_window_size(layout, texture.width()).is_none()
            || room_texture_window_size(layout, texture.height()).is_none();
        let _ = if use_large_ui_upload {
            self.ensure_large_ui_texture_uploaded_with_clut_mode(
                layout,
                asset_id,
                asset_bytes,
                clut_mode,
            )
        } else {
            self.ensure_texture_uploaded_with_clut_mode(layout, asset_id, asset_bytes, clut_mode)
        };
        let mut steps = 0u8;
        while self.pending_vram_upload(asset_id, clut_mode) && steps < UI_TEXTURE_UPLOAD_MAX_STEPS {
            self.step_uploads(layout.room_tile_texels, resolve);
            steps = steps.saturating_add(1);
        }

        let slot = self.find_vram_slot(asset_id, clut_mode);
        if slot.is_some() {
            self.track_ui_image_slot(asset_id);
        }
        slot
    }

    #[cfg_attr(target_arch = "mips", optimize(size))]
    fn ensure_large_ui_texture_uploaded_with_clut_mode(
        &mut self,
        layout: VramLayout,
        asset_id: AssetId,
        asset_bytes: &[u8],
        clut_mode: VramSlotClutMode,
    ) -> Option<VramSlot> {
        if let Some(slot) = self.find_vram_slot(asset_id, clut_mode) {
            return Some(slot);
        }
        if self.pending_vram_upload(asset_id, clut_mode) {
            return None;
        }
        if self.pending_room_texture_upload(asset_id) {
            return None;
        }
        if !self.upload_queue.has_free_slot() {
            telemetry::counter(telemetry::counter::VRAM_UPLOAD_QUEUE_FULL, 1);
            return None;
        }

        let texture = Texture::from_bytes(asset_bytes).ok()?;
        if texture.clut_entries() != 16
            || texture.width() == 0
            || texture.width() > 256
            || texture.height() == 0
            || texture.height() > 256
        {
            return None;
        }
        let texture_width_halfwords = texture.halfwords_per_row();
        if texture_width_halfwords > layout.room_tpage_stride_hw {
            return None;
        }
        let expected_pixel_bytes = usize::from(texture_width_halfwords)
            .saturating_mul(usize::from(texture.height()))
            .saturating_mul(2);
        if texture.pixel_bytes().len() != expected_pixel_bytes {
            return None;
        }

        let idx = self.next_vram_slot()?;
        let (tpage, region) = self.allocator.alloc_room_page()?;
        let tpage_x = tpage.x();
        let (clut, clut_region) = self.allocator.alloc_clut(texture.clut_entries())?;
        let slot = VramSlot {
            asset: asset_id,
            clut_mode,
            ready: false,
            clut_word: clut.uv_word(),
            tpage_word: tpage.uv_word(0),
            texture_window: TextureWindow::NONE,
            texture_width: texture.width(),
            texture_height: texture.height(),
            region,
            clut_region,
        };

        self.slots[idx] = Some(slot);
        self.slot_count += 1;
        if !self.upload_queue.push(VramUploadJob {
            active: true,
            slot_index: idx as u16,
            asset: asset_id,
            clut_mode,
            kind: VramUploadKind::TextureAndClut,
            texture_x: tpage_x,
            texture_y: layout.shared_tpage.y(),
            texture_width_halfwords,
            texture_height_rows: texture.height(),
            next_texture_row: 0,
            clut_x: clut.x(),
            clut_y: clut.y(),
            clut_entries: texture.clut_entries(),
            clut_uploaded: false,
        }) {
            self.slots[idx] = None;
            self.slot_count -= 1;
            return None;
        }

        None
    }

    /// Queue `asset_bytes` for upload with an explicit CLUT stamping mode.
    /// Returns the already-resident slot when the asset is up; `None` while
    /// the upload is pending (or dropped).
    #[cfg_attr(target_arch = "mips", optimize(size))]
    pub fn ensure_texture_uploaded_with_clut_mode(
        &mut self,
        layout: VramLayout,
        asset_id: AssetId,
        asset_bytes: &[u8],
        clut_mode: VramSlotClutMode,
    ) -> Option<VramSlot> {
        // The slot table is the source of truth for "have we actually
        // uploaded this asset". The residency tracker is the *contract* --
        // it's pre-marked by `ensure_room_resident` before any upload runs,
        // so reading it here would falsely report assets as uploaded
        // and skip the upload entirely.
        if let Some(slot) = self.find_vram_slot(asset_id, clut_mode) {
            return Some(slot);
        }
        if self.pending_vram_upload(asset_id, clut_mode) {
            return None;
        }
        if self.pending_room_texture_upload(asset_id) {
            return None;
        }
        if !self.upload_queue.has_free_slot() {
            telemetry::counter(telemetry::counter::VRAM_UPLOAD_QUEUE_FULL, 1);
            return None;
        }

        let texture = Texture::from_bytes(asset_bytes).ok()?;
        if texture.clut_entries() != 16 {
            return None;
        }

        // Capacity check before we touch any VRAM state.
        let idx = self.next_vram_slot()?;

        if texture.width() > layout.room_tile_texels || texture.height() > layout.room_tile_texels {
            return None;
        }

        let texture_width = room_texture_window_size(layout, texture.width())?;
        let texture_height = room_texture_window_size(layout, texture.height())?;
        let texture_width_halfwords = u16::from(texture_width) / 4;
        let texture_height_rows = u16::from(texture_height);
        if texture.halfwords_per_row() > texture_width_halfwords
            || texture.height() > texture_height_rows
        {
            return None;
        }
        let src_bytes = texture.pixel_bytes();
        let src_len = (texture.halfwords_per_row() as usize)
            .saturating_mul(texture.height() as usize)
            .saturating_mul(2);
        if src_bytes.len() != src_len {
            return None;
        }

        if let Some(shared_texture) = self.find_room_texture_vram_slot(asset_id) {
            let (clut, clut_region) = match self.allocator.alloc_clut(texture.clut_entries()) {
                Some(pair) => pair,
                None => {
                    telemetry::counter(telemetry::counter::VRAM_CLUT_FULL, 1);
                    return None;
                }
            };
            let slot = VramSlot {
                asset: asset_id,
                clut_mode,
                ready: false,
                clut_word: clut.uv_word(),
                tpage_word: shared_texture.tpage_word,
                texture_window: shared_texture.texture_window,
                texture_width: shared_texture.texture_width,
                texture_height: shared_texture.texture_height,
                // Shared pixels are owned by the original slot; this variant only
                // owns its own CLUT.
                region: VramHandle::Empty,
                clut_region,
            };
            self.slots[idx] = Some(slot);
            self.slot_count += 1;
            if !self.upload_queue.push(VramUploadJob {
                active: true,
                slot_index: idx as u16,
                asset: asset_id,
                clut_mode,
                kind: VramUploadKind::ClutOnly,
                texture_x: 0,
                texture_y: 0,
                texture_width_halfwords: 0,
                texture_height_rows: 0,
                next_texture_row: 0,
                clut_x: clut.x(),
                clut_y: clut.y(),
                clut_entries: texture.clut_entries(),
                clut_uploaded: false,
            }) {
                self.slots[idx] = None;
                self.slot_count -= 1;
                return None;
            }
            return None;
        }

        // Pack room materials on the GP0(E2) 8-texel grid inside 4bpp
        // tpages. A 32x32 texture now consumes a 32x32 window instead of
        // burning a whole old 64x64 cell.
        let (tpage, placement, region) = match self
            .allocator
            .alloc_window(u16::from(texture_width), u16::from(texture_height))
        {
            Some(window) => window,
            None => {
                telemetry::counter(telemetry::counter::VRAM_WINDOW_FULL, 1);
                return None;
            }
        };
        let tpage_x = tpage.x();
        let texture_x = tpage_x.checked_add(u16::from(placement.origin_u()) / 4)?;
        let texture_y = layout
            .shared_tpage
            .y()
            .checked_add(u16::from(placement.origin_v()))?;

        let (clut, clut_region) = match self.allocator.alloc_clut(texture.clut_entries()) {
            Some(pair) => pair,
            None => {
                telemetry::counter(telemetry::counter::VRAM_CLUT_FULL, 1);
                return None;
            }
        };
        let slot = VramSlot {
            asset: asset_id,
            clut_mode,
            ready: false,
            clut_word: clut.uv_word(),
            tpage_word: tpage.uv_word(0),
            texture_window: TextureWindow::power_of_two_tile(
                placement.origin_u(),
                placement.origin_v(),
                texture_width,
                texture_height,
            ),
            texture_width: u16::from(texture_width),
            texture_height: u16::from(texture_height),
            region,
            clut_region,
        };

        self.slots[idx] = Some(slot);
        self.slot_count += 1;
        if !self.upload_queue.push(VramUploadJob {
            active: true,
            slot_index: idx as u16,
            asset: asset_id,
            clut_mode,
            kind: VramUploadKind::TextureAndClut,
            texture_x,
            texture_y,
            texture_width_halfwords,
            texture_height_rows,
            next_texture_row: 0,
            clut_x: clut.x(),
            clut_y: clut.y(),
            clut_entries: texture.clut_entries(),
            clut_uploaded: false,
        }) {
            self.slots[idx] = None;
            self.slot_count -= 1;
            return None;
        }

        None
    }

    /// Resolve (or begin uploading) a prop texture's transparent-zero slot.
    pub fn prop_texture_slot(
        &mut self,
        layout: VramLayout,
        assets: &'static [LevelAssetRecord],
        texture_asset: AssetId,
    ) -> Option<VramSlot> {
        let clut_mode = VramSlotClutMode::TransparentZero;
        if let Some(slot) = self.find_vram_slot(texture_asset, clut_mode) {
            return Some(slot);
        }
        let asset = find_asset_of_kind(assets, texture_asset, AssetKind::Texture)?;
        self.ensure_texture_uploaded_with_clut_mode(layout, asset.id, asset.bytes, clut_mode)
    }

    /// True once every image, box, cylinder, and arch texture of `room` is
    /// VRAM-resident.
    #[cfg(feature = "cd-stream-bench")]
    pub fn room_prop_textures_ready(
        &mut self,
        layout: VramLayout,
        assets: &'static [LevelAssetRecord],
        image_props: &'static [LevelImagePropRecord],
        box_props: &'static [LevelBoxPropRecord],
        cylinder_props: &'static [LevelCylinderPropRecord],
        arch_props: &'static [LevelArchPropRecord],
        room: RoomIndex,
    ) -> bool {
        let mut ready = true;

        for prop in image_props {
            if prop.room == room
                && self
                    .prop_texture_slot(layout, assets, prop.texture_asset)
                    .is_none()
            {
                ready = false;
            }
        }

        for prop in box_props {
            if prop.room != room {
                continue;
            }
            let mut face = 0usize;
            while face < BOX_PROP_FACE_COUNT {
                if let Some(texture_asset) = prop.texture_assets[face] {
                    if self
                        .prop_texture_slot(layout, assets, texture_asset)
                        .is_none()
                    {
                        ready = false;
                    }
                }
                face += 1;
            }
        }

        for prop in cylinder_props {
            if prop.room != room {
                continue;
            }
            for texture_asset in prop.texture_assets.iter().flatten() {
                if self
                    .prop_texture_slot(layout, assets, *texture_asset)
                    .is_none()
                {
                    ready = false;
                }
            }
        }

        for prop in arch_props {
            if prop.room != room {
                continue;
            }
            let mut slot = 0;
            while slot < ARCH_PROP_MATERIAL_COUNT {
                if let Some(texture_asset) = prop.texture_assets[slot] {
                    if self
                        .prop_texture_slot(layout, assets, texture_asset)
                        .is_none()
                    {
                        ready = false;
                    }
                }
                slot += 1;
            }
        }

        ready
    }

    /// Upload the streamed sky panorama (two 4bpp pages + one CLUT per
    /// band) synchronously from `asset_bytes`. Reuses the resident slot on
    /// re-entry.
    #[cfg_attr(target_arch = "mips", optimize(size))]
    pub fn ensure_sky_panorama_uploaded(
        &mut self,
        asset_id: AssetId,
        asset_bytes: &[u8],
    ) -> Option<VramSlot> {
        if let Some(slot) = self.find_vram_slot(asset_id, VramSlotClutMode::SkyPanorama) {
            return Some(slot);
        }
        let texture = Texture::from_bytes(asset_bytes).ok()?;
        if texture.clut_entries() != SKY_PANORAMA_CLUT_ENTRIES * SKY_PANORAMA_PALETTE_BANDS as u16
            || texture.width() != SKY_PANORAMA_WIDTH
            || texture.height() != SKY_PANORAMA_HEIGHT
            || texture.halfwords_per_row() != SKY_PANORAMA_WIDTH / 4
        {
            return None;
        }
        let idx = self.next_vram_slot()?;
        let expected_pixel_bytes = (texture.halfwords_per_row() as usize)
            .saturating_mul(texture.height() as usize)
            .saturating_mul(2);
        if texture.pixel_bytes().len() != expected_pixel_bytes {
            return None;
        }

        let clut_row_bytes = usize::from(SKY_PANORAMA_CLUT_ENTRIES) * 2;
        if texture.clut_bytes().len() != clut_row_bytes * SKY_PANORAMA_PALETTE_BANDS {
            return None;
        }
        // Two contiguous 4bpp pages (the 512-texel panorama) + one CLUT per band,
        // all from the unified allocator. The page-run and per-band CLUT handles are
        // retained so `release_streamed_sky` can free them on gameplay exit.
        let (left_tpage, page_region) =
            self.allocator.alloc_page_run(2, TextureDepth::Bit4, 256)?;
        let right_tpage = TexturePage::new(left_tpage.x() + 64, left_tpage.y(), TextureDepth::Bit4);
        let mut sky_cluts = [Clut::new(0, 0); SKY_PANORAMA_PALETTE_BANDS];
        let mut sky_clut_regions = [VramHandle::Empty; SKY_PANORAMA_PALETTE_BANDS];
        for (dst, region_dst) in sky_cluts.iter_mut().zip(sky_clut_regions.iter_mut()) {
            let (clut, clut_region) = self.allocator.alloc_clut(SKY_PANORAMA_CLUT_ENTRIES)?;
            *dst = clut;
            *region_dst = clut_region;
        }
        self.sky_page_tpage_words = [left_tpage.uv_word(0), right_tpage.uv_word(0)];
        for (band, clut) in sky_cluts.iter().enumerate() {
            self.sky_clut_words[band] = clut.uv_word();
        }
        self.sky_page_region = page_region;
        self.sky_clut_regions = sky_clut_regions;

        telemetry::stage_begin(telemetry::stage::VRAM_UPLOAD);
        telemetry::counter(telemetry::counter::ROOM_TEXTURE_UPLOADS, 1);
        upload_bytes(
            VramRect::new(
                left_tpage.x(),
                left_tpage.y(),
                texture.halfwords_per_row(),
                texture.height(),
            ),
            texture.pixel_bytes(),
        );
        for (band, clut) in sky_cluts.iter().enumerate() {
            let offset = band * clut_row_bytes;
            upload_model_clut(
                VramRect::new(clut.x(), clut.y(), SKY_PANORAMA_CLUT_ENTRIES, 1),
                &texture.clut_bytes()[offset..offset + clut_row_bytes],
                texture.is_index_zero_transparent(),
            );
        }
        telemetry::stage_end(telemetry::stage::VRAM_UPLOAD);

        let slot = VramSlot {
            asset: asset_id,
            clut_mode: VramSlotClutMode::SkyPanorama,
            ready: true,
            clut_word: self.sky_panorama_clut_word(0),
            tpage_word: self.sky_panorama_tpage_word(0),
            texture_window: TextureWindow::NONE,
            texture_width: texture.width(),
            texture_height: texture.height(),
            // The sky's allocator handles (2 pages + 8 CLUTs) live in the dedicated
            // sky_page_region / sky_clut_regions fields and are freed by
            // `release_streamed_sky` on gameplay exit, not via slot eviction.
            region: VramHandle::Empty,
            clut_region: VramHandle::Empty,
        };
        self.slots[idx] = Some(slot);
        self.slot_count += 1;
        let _ = self.residency.mark_vram_resident(asset_id);
        Some(slot)
    }

    /// Load the CD-streamed sky panorama into VRAM on gameplay entry.
    ///
    /// The sky is a gameplay-scoped streamed Texture (empty baked bytes under
    /// `cd-stream-bench`): its UI.PAK chunk is read into a transient staging
    /// buffer and handed to the normal sky upload path. The staging buffer is
    /// the shared [`FontPackScratch`]; font packing is complete before this
    /// gameplay-entry load starts, so the bytes may be reused even though the
    /// gameplay HUD font remains resident. The sky chunk must fit inside the
    /// scratch buffer (the game const-asserts the fit).
    ///
    /// A no-op for non-streamed (baked) builds: a non-empty sky asset is uploaded
    /// lazily by the render path's `ensure_sky_panorama_uploaded`.
    ///
    /// With `cube_atlas_is_overwritten` (a world whose far panels or cards take the sky atlas
    /// for their pictures and draw a plain backdrop) a cube sky only reserves its pages and
    /// CLUT: its 192 KiB of pixels, which nothing would show, are not read off the disc.
    #[cfg(feature = "cd-stream-bench")]
    pub fn load_streamed_sky_from_cd<const LEN: usize>(
        &mut self,
        layout: VramLayout,
        cd: &mut cd_stream::CdController,
        scratch: &mut FontPackScratch<LEN>,
        gameplay_pack_max_chunk_bytes: usize,
        assets: &'static [LevelAssetRecord],
        rooms: &'static [LevelRoomRecord],
        ui_pack_start_lba: u32,
        ui_pack_toc: &'static [LevelWorldPackEntryRecord],
        cube_atlas_is_overwritten: bool,
    ) {
        for asset in assets {
            if asset.kind != AssetKind::Texture || !asset.bytes.is_empty() {
                continue;
            }
            let Some(kind) = scene_sky_texture_kind(rooms, asset.id) else {
                continue;
            };
            // Already resident (idempotent re-entry).
            if self.find_sky_texture_vram_slot(kind, asset.id).is_some() {
                continue;
            }

            // A cube atlas is 1536x256 at 4bpp: 196,608 bytes of pixels that
            // are copied straight to VRAM and never read again. Staging that
            // whole is what sized the load/render arena at 192 KiB, so stream
            // it through a few KiB instead and upload row bands as they land.
            if kind == SkyTextureKind::Cube {
                if self
                    .upload_cube_sky_banded(
                        cd,
                        scratch,
                        asset.id,
                        ui_pack_start_lba,
                        ui_pack_toc,
                        cube_atlas_is_overwritten,
                    )
                    .is_none()
                {
                    telemetry::counter(telemetry::counter::VRAM_CLUT_FULL, 0);
                }
                continue;
            }

            // The CD read writes whole sectors as bytes through the scratch's
            // u32-aligned staging view; the read consumes it before the
            // upload, and nothing else touches it during gameplay.
            let sky_stage_words = gameplay_pack_max_chunk_bytes.div_ceil(4);
            let Some(stage) = scratch.stage_words_mut(sky_stage_words) else {
                continue;
            };

            let res = cd_stream::read_chunk_blocking(
                cd,
                ui_pack_start_lba,
                ui_pack_toc,
                asset.id.0 as u32,
                stage,
            );
            if res.status != cd_stream::ROOM_CHUNK_STATUS_OK || res.bytes == 0 {
                continue;
            }

            // The staged bytes are valid until the next read overwrites the
            // buffer; the sky upload below consumes them synchronously.
            let Some(bytes) = scratch.staged_bytes(res.bytes) else {
                continue;
            };
            let _ = self.ensure_sky_texture_uploaded(layout, kind, asset.id, bytes);
        }
    }

    /// Stream one cube-sky atlas from CD straight into VRAM.
    ///
    /// VRAM is reserved before the read so the per-band callback only needs the
    /// destination rects, never `&mut self`. Each band uploads whole atlas rows
    /// (768 bytes at 1536 texels of 4bpp) and the trailing CLUT lands in the
    /// final tail, so the window never has to hold more than a row plus a
    /// sector. Returns `None` and frees the reservation if anything fails, so a
    /// bad read cannot leave VRAM allocated to a half-written sky.
    #[cfg(feature = "cd-stream-bench")]
    fn upload_cube_sky_banded<const LEN: usize>(
        &mut self,
        cd: &mut cd_stream::CdController,
        scratch: &mut FontPackScratch<LEN>,
        asset_id: AssetId,
        ui_pack_start_lba: u32,
        ui_pack_toc: &'static [LevelWorldPackEntryRecord],
        reserve_only: bool,
    ) -> Option<()> {
        const ASSET_AND_TEXTURE_HEADER_BYTES: usize = 28;
        let halfwords_per_row = DIRECTIONAL_SKY_ATLAS_WIDTH / 4;
        let row_bytes = usize::from(halfwords_per_row) * 2;
        let clut_bytes = usize::from(DIRECTIONAL_SKY_CLUT_ENTRIES) * 2;

        if self
            .find_vram_slot(asset_id, VramSlotClutMode::DirectionalSky)
            .is_some()
        {
            return Some(());
        }

        let idx = self.next_vram_slot()?;
        let (left_tpage, page_region) =
            self.allocator.alloc_page_run(6, TextureDepth::Bit4, 256)?;
        let (clut, clut_region) = match self.allocator.alloc_clut(DIRECTIONAL_SKY_CLUT_ENTRIES) {
            Some(allocation) => allocation,
            None => {
                self.allocator.free(page_region);
                telemetry::counter(telemetry::counter::VRAM_CLUT_FULL, 1);
                return None;
            }
        };

        if reserve_only {
            self.slots[idx] = Some(VramSlot {
                asset: asset_id,
                clut_mode: VramSlotClutMode::DirectionalSky,
                ready: true,
                clut_word: clut.uv_word(),
                tpage_word: left_tpage.uv_word(0),
                texture_window: TextureWindow::NONE,
                texture_width: DIRECTIONAL_SKY_ATLAS_WIDTH,
                texture_height: DIRECTIONAL_SKY_ATLAS_HEIGHT,
                region: page_region,
                clut_region,
            });
            self.slot_count = self.slot_count.saturating_add(1);
            let _ = self.residency.mark_vram_resident(asset_id);
            return Some(());
        }

        // One row plus one sector is the smallest window that always makes
        // progress; round up to keep the staging view word aligned.
        let window_words = (row_bytes + cd_stream::SECTOR_BYTES * 2).div_ceil(4);
        let Some(window) = scratch.stage_words_mut(window_words) else {
            self.allocator.free(page_region);
            self.allocator.free(clut_region);
            return None;
        };

        telemetry::stage_begin(telemetry::stage::VRAM_UPLOAD);
        let base_x = left_tpage.x();
        let base_y = left_tpage.y();
        let mut header_taken = false;
        let mut rows_done: u16 = 0;
        let mut clut_done = false;
        let result = cd_stream::read_chunk_banded(
            cd,
            ui_pack_start_lba,
            ui_pack_toc,
            asset_id.0 as u32,
            window,
            |_offset, bytes| {
                let mut taken = 0usize;
                if !header_taken {
                    if bytes.len() < ASSET_AND_TEXTURE_HEADER_BYTES {
                        return 0;
                    }
                    // Dimensions are fixed for a cube atlas and validated by the
                    // cook; the header is skipped rather than reparsed here
                    // because the pixel run must stay contiguous.
                    header_taken = true;
                    taken = ASSET_AND_TEXTURE_HEADER_BYTES;
                }
                if rows_done < DIRECTIONAL_SKY_ATLAS_HEIGHT {
                    let rows_available = (bytes.len() - taken) / row_bytes;
                    let rows_left = usize::from(DIRECTIONAL_SKY_ATLAS_HEIGHT - rows_done);
                    let rows = rows_available.min(rows_left);
                    if rows > 0 {
                        let span = rows * row_bytes;
                        upload_bytes(
                            VramRect::new(
                                base_x,
                                base_y.saturating_add(rows_done),
                                halfwords_per_row,
                                rows as u16,
                            ),
                            &bytes[taken..taken + span],
                        );
                        rows_done = rows_done.saturating_add(rows as u16);
                        taken += span;
                    }
                }
                if !clut_done
                    && rows_done == DIRECTIONAL_SKY_ATLAS_HEIGHT
                    && bytes.len() - taken >= clut_bytes
                {
                    upload_model_clut(
                        VramRect::new(clut.x(), clut.y(), DIRECTIONAL_SKY_CLUT_ENTRIES, 1),
                        &bytes[taken..taken + clut_bytes],
                        false,
                    );
                    clut_done = true;
                    taken += clut_bytes;
                }
                taken
            },
        );
        telemetry::stage_end(telemetry::stage::VRAM_UPLOAD);

        if result.status != cd_stream::ROOM_CHUNK_STATUS_OK
            || rows_done != DIRECTIONAL_SKY_ATLAS_HEIGHT
            || !clut_done
        {
            self.allocator.free(page_region);
            self.allocator.free(clut_region);
            return None;
        }
        telemetry::counter(telemetry::counter::ROOM_TEXTURE_UPLOADS, 1);

        self.slots[idx] = Some(VramSlot {
            asset: asset_id,
            clut_mode: VramSlotClutMode::DirectionalSky,
            ready: true,
            clut_word: clut.uv_word(),
            tpage_word: left_tpage.uv_word(0),
            texture_window: TextureWindow::NONE,
            texture_width: DIRECTIONAL_SKY_ATLAS_WIDTH,
            texture_height: DIRECTIONAL_SKY_ATLAS_HEIGHT,
            region: page_region,
            clut_region,
        });
        self.slot_count = self.slot_count.saturating_add(1);
        let _ = self.residency.mark_vram_resident(asset_id);
        Some(())
    }

    /// The top-left VRAM pixel of the cube sky resident under `key`, for
    /// streaming another sky's texels over it
    /// ([`crate::cube_sky_stream::write_tile_packets`]).
    pub fn cube_sky_origin(&self, key: AssetId) -> Option<(u16, u16)> {
        let slot = self.slots.iter().flatten().find(|slot| {
            slot.asset == key && slot.clut_mode == VramSlotClutMode::DirectionalSky && slot.ready
        })?;
        // The tpage word encodes the page exactly: x / 64 and y / 256.
        Some((
            (slot.tpage_word & 0xF) * 64,
            ((slot.tpage_word >> 4) & 1) * 256,
        ))
    }

    /// In an interior without a cube sky there is no sky texture to reuse.
    /// Reserve the primary 24 by 4 card slots directly. Each tile carries
    /// its own palette, so no sky asset or dedicated CLUT is needed.
    pub fn reserve_card_atlas(&mut self) -> Option<((u16, u16), u16)> {
        if self.card_pages.is_none() {
            let (page, region) = self
                .allocator
                .alloc_page_run(6, TextureDepth::Bit4, 256)
                .or_else(|| self.allocator.alloc_page_run(6, TextureDepth::Bit4, 0))?;
            self.card_pages = Some((region, page.uv_word(0)));
        }
        let word = self.card_pages.as_ref()?.1;
        Some((((word & 15) * 64, ((word >> 4) & 1) * 256), word))
    }

    /// A second atlas of four pages for the far panels' tiles (64 slots): its top-left
    /// pixel and the texture-page word of its first page. Idempotent; `None` when the
    /// allocator has no four pages in a row to give.
    pub fn reserve_panel_atlas(&mut self) -> Option<((u16, u16), u16)> {
        if matches!(self.panel_atlas_region, VramHandle::Empty) {
            if self.panel_atlas_tried {
                return None;
            }
            self.panel_atlas_tried = true;
            // Four pages in a row, in whichever band has them: the sky's six leave the rest of
            // its band, and the room textures take pages as the level needs them.
            let (left, region) = self
                .allocator
                .alloc_page_run(4, TextureDepth::Bit4, 0)
                .or_else(|| self.allocator.alloc_page_run(4, TextureDepth::Bit4, 256))?;
            self.panel_atlas_region = region;
            self.panel_atlas_word = left.uv_word(0);
        }
        let word = self.panel_atlas_word;
        // The tpage word encodes the page exactly: x / 64 and y / 256.
        Some((((word & 0xF) * 64, ((word >> 4) & 1) * 256), word))
    }

    /// The second panel atlas, if one was reserved: see [`Self::reserve_panel_atlas`].
    pub fn panel_atlas(&self) -> Option<((u16, u16), u16)> {
        if matches!(self.panel_atlas_region, VramHandle::Empty) {
            return None;
        }
        let word = self.panel_atlas_word;
        Some((((word & 0xF) * 64, ((word >> 4) & 1) * 256), word))
    }

    /// Free the streamed sky panorama's VRAM on gameplay exit: return its two-page
    /// run and per-band CLUTs to the unified allocator, drop its VRAM slot, and
    /// clear the cached placement words so the next gameplay entry re-streams it.
    /// A no-op when the sky is not resident.
    pub fn release_streamed_sky(&mut self) {
        let mut freed = false;
        for i in 0..VRAM_ASSETS {
            if let Some(slot) = self.slots[i] {
                if slot.clut_mode == VramSlotClutMode::SkyPanorama {
                    let _ = self.residency.mark_vram_evicted(slot.asset);
                    self.slots[i] = None;
                    self.slot_count = self.slot_count.saturating_sub(1);
                    freed = true;
                }
            }
        }
        if !freed {
            return;
        }
        self.allocator.free(core::mem::replace(
            &mut self.sky_page_region,
            VramHandle::Empty,
        ));
        for region in self.sky_clut_regions.iter_mut() {
            self.allocator
                .free(core::mem::replace(region, VramHandle::Empty));
        }
        self.sky_page_tpage_words = [0; 2];
        self.sky_clut_words = [0; SKY_PANORAMA_PALETTE_BANDS];
        telemetry::counter(telemetry::counter::VRAM_SLOTS_FREED, 1);
    }

    /// Release every gameplay-scoped texture before the front end becomes the
    /// active resource set. Menu images and fonts are re-acquired separately;
    /// no model, sky, shadow, or particle allocation crosses this edge.
    pub fn release_gameplay_vram(&mut self) {
        if let Some((region, _)) = self.card_pages.take() {
            self.allocator.free(region);
        }
        self.release_streamed_sky();
        if !matches!(self.panel_atlas_region, VramHandle::Empty) {
            self.allocator.free(core::mem::replace(
                &mut self.panel_atlas_region,
                VramHandle::Empty,
            ));
            self.panel_atlas_word = 0;
        }
        self.panel_atlas_tried = false;
        // Scene transitions happen after the loader has drained uploads. Reset
        // defensively so no queued writeback can target a returned window.
        self.upload_queue = VramUploadQueue::new();
        for index in 0..VRAM_ASSETS {
            if self.slots[index].is_some() {
                self.free_vram_slot(index);
            }
        }
        self.allocator.free(core::mem::replace(
            &mut self.small_texture_region,
            VramHandle::Empty,
        ));
        self.allocator.free(core::mem::replace(
            &mut self.shadow_clut_region,
            VramHandle::Empty,
        ));
        self.allocator.free(core::mem::replace(
            &mut self.vitality_circle_clut_region,
            VramHandle::Empty,
        ));
        self.allocator.free(core::mem::replace(
            &mut self.particle_clut_region,
            VramHandle::Empty,
        ));
        for handle in &mut self.stance_hud_cluts {
            self.allocator
                .free(core::mem::replace(handle, VramHandle::Empty));
        }
        self.small_texture_page = None;
        self.small_model_quadrants = 0;
        self.last_evict_room = INVALID_ROOM_INDEX;
        self.slots_from_top = false;
    }

    /// Upload a 4bpp or 8bpp model atlas to the dedicated model VRAM
    /// region. Returns a `VramSlot` carrying the depth-correct tpage word
    /// and the atlas's CLUT word. Reuses an existing slot when the
    /// asset's already resident.
    ///
    /// Direct-colour atlases and malformed indexed palettes return `None`.
    pub fn ensure_model_atlas_uploaded(
        &mut self,
        layout: VramLayout,
        asset_id: AssetId,
        asset_bytes: &[u8],
    ) -> Option<VramSlot> {
        // Same caveat as `ensure_texture_uploaded`: the slot table is
        // the source of truth, not the residency tracker.
        if let Some(slot) = self.find_vram_slot(asset_id, VramSlotClutMode::ModelAtlas) {
            return Some(slot);
        }
        let texture = Texture::from_bytes(asset_bytes).ok()?;
        let texture_depth = match texture.clut_entries() {
            16 | 32 | 48 | 64 => TextureDepth::Bit4,
            256 => TextureDepth::Bit8,
            _ => return None,
        };

        let idx = self.next_vram_slot()?;
        let texture_width = texture.width();
        let texture_height = texture.height();
        let texture_halfwords_per_row = texture.halfwords_per_row();
        if texture_width == 0
            || texture_width > 256
            || texture_height == 0
            || texture_height > 256
            || texture_halfwords_per_row > layout.model_tpage_max_halfwords
        {
            return None;
        }
        let expected_pixel_bytes = (texture_halfwords_per_row as usize)
            .saturating_mul(texture_height as usize)
            .saturating_mul(2);
        if texture.pixel_bytes().len() != expected_pixel_bytes {
            return None;
        }

        // Three current 128-square 4bpp character atlases share one page via
        // GP0(E2) quadrants. Larger or 8bpp atlases keep the general dedicated
        // page-run path, so format support and visual quality are unchanged.
        let packed_quadrant = texture_depth == TextureDepth::Bit4
            && texture_width == 128
            && texture_height == 128
            && texture_halfwords_per_row == 32;
        let (tpage, region, origin_u, origin_v, texture_window) = if packed_quadrant {
            let (tpage, origin_u, origin_v) = self.allocate_small_model_quadrant()?;
            (
                tpage,
                VramHandle::Empty,
                origin_u,
                origin_v,
                TextureWindow::power_of_two_tile(origin_u, origin_v, 128, 128),
            )
        } else {
            let (tpage, region) = self
                .allocator
                .alloc_model_slot(texture_halfwords_per_row, texture_depth)?;
            (tpage, region, 0, 0, TextureWindow::NONE)
        };
        let (clut, clut_region) = match self.allocator.alloc_clut(texture.clut_entries()) {
            Some(allocation) => allocation,
            None => {
                if packed_quadrant {
                    let quadrant = (origin_v / 128) * 2 + origin_u / 128;
                    self.small_model_quadrants &= !(1u8 << quadrant);
                } else {
                    self.allocator.free(region);
                }
                return None;
            }
        };
        telemetry::stage_begin(telemetry::stage::VRAM_UPLOAD);
        telemetry::counter(telemetry::counter::MODEL_ATLAS_UPLOADS, 1);
        let pix_rect = VramRect::new(
            tpage.x() + u16::from(origin_u) / texture_depth.texels_per_halfword(),
            tpage.y() + u16::from(origin_v),
            texture_halfwords_per_row,
            texture_height,
        );
        upload_bytes(pix_rect, texture.pixel_bytes());

        let clut_rect = VramRect::new(clut.x(), clut.y(), texture.clut_entries(), 1);
        upload_model_clut(
            clut_rect,
            texture.clut_bytes(),
            texture.is_index_zero_transparent(),
        );
        telemetry::stage_end(telemetry::stage::VRAM_UPLOAD);

        let slot = VramSlot {
            asset: asset_id,
            clut_mode: VramSlotClutMode::ModelAtlas,
            ready: true,
            clut_word: clut.uv_word(),
            tpage_word: tpage.uv_word(0),
            texture_window,
            texture_width,
            texture_height,
            // Dedicated model pages are owned by their slot. Shared-quadrant
            // slots use `Empty`; `release_gameplay_vram` owns that page once.
            region,
            clut_region,
        };

        self.slots[idx] = Some(slot);
        self.slot_count += 1;
        let _ = self.residency.mark_vram_resident(asset_id);
        Some(slot)
    }

    /// Upload a recoloured copy of a resident indexed texture's palette (a
    /// model atlas or any other uploaded texture) and return its GP0 CLUT
    /// word. Only the palette is copied: a draw that pairs this CLUT word with
    /// the texture's own current tpage recolours it with no per-frame cost,
    /// and the copy stays valid if the texture's pixels move.
    ///
    /// `variant` tells one texture's copies apart and makes the call
    /// idempotent: a second call returns the resident copy without running
    /// `recolor`. `recolor` rewrites the raw BGR555 entries; the model-atlas
    /// STP stamping is applied to the result. Returns `None` if the texture
    /// is not resident or the slot table or CLUT band is full. The copy lives
    /// until `release_gameplay_vram`.
    pub fn ensure_clut_variant(
        &mut self,
        asset_id: AssetId,
        asset_bytes: &[u8],
        variant: u8,
        recolor: impl FnOnce(&mut [u16]),
    ) -> Option<u16> {
        let mode = VramSlotClutMode::ModelAtlasVariant(variant);
        if let Some(slot) = self.find_vram_slot(asset_id, mode) {
            return Some(slot.clut_word);
        }
        let base = self.slots.iter().filter_map(|slot| *slot).find(|slot| {
            slot.ready
                && slot.asset == asset_id
                && !matches!(slot.clut_mode, VramSlotClutMode::ModelAtlasVariant(_))
        })?;
        let texture = Texture::from_bytes(asset_bytes).ok()?;
        let source = texture.clut_bytes();
        let entries = usize::from(texture.clut_entries());
        let mut clut = [0u16; 256];
        if entries == 0 || entries > clut.len() || source.len() != entries * 2 {
            return None;
        }
        for (index, entry) in clut[..entries].iter_mut().enumerate() {
            *entry = u16::from_le_bytes([source[index * 2], source[index * 2 + 1]]);
        }
        recolor(&mut clut[..entries]);
        let mut bytes = [0u8; 512];
        for (index, entry) in clut[..entries].iter().enumerate() {
            bytes[index * 2..index * 2 + 2].copy_from_slice(&entry.to_le_bytes());
        }
        let idx = self.next_vram_slot()?;
        let (position, clut_region) = self.allocator.alloc_clut(texture.clut_entries())?;
        upload_model_clut(
            VramRect::new(position.x(), position.y(), texture.clut_entries(), 1),
            &bytes[..entries * 2],
            texture.is_index_zero_transparent(),
        );
        let slot = VramSlot {
            clut_mode: mode,
            clut_word: position.uv_word(),
            // The pixels belong to the base atlas slot.
            region: VramHandle::Empty,
            clut_region,
            ..base
        };
        self.slots[idx] = Some(slot);
        self.slot_count += 1;
        Some(slot.clut_word)
    }

    /// Upload the active UI scene's streamed images into VRAM from the RAM cache.
    /// Tracks each created slot so `release_ui_images` can free it when the scene
    /// changes or gameplay starts. The cache is an ordinary borrow since the
    /// upload queue re-resolves job bytes through `resolve` per step (phase
    /// 1.5) instead of retaining `&'static` slices across frames.
    #[cfg(feature = "cd-stream-bench")]
    #[cfg_attr(target_arch = "mips", optimize(size))]
    pub fn load_ui_images_for_scene<const STAGE_WORDS: usize, const SLOTS: usize>(
        &mut self,
        layout: VramLayout,
        cache: &UiImageCache<STAGE_WORDS, SLOTS>,
        scene_id: u16,
        ui_scenes: &'static [LevelUiScene],
        ui_nodes: &'static [LevelUiNodeRecord],
        assets: &'static [LevelAssetRecord],
        rooms: &'static [LevelRoomRecord],
    ) -> bool {
        if scene_id == UI_SCENE_NONE {
            return true;
        }
        // One byte-resolution rule for the whole pass; queued jobs
        // re-resolve through this same cache borrow per step.
        let resolve = |asset_id| resolve_upload_bytes(assets, cache, asset_id);

        let Some(scene) = ui_scenes.iter().find(|scene| scene.id == scene_id) else {
            return false;
        };
        let mut all_ready = true;
        let first = scene.node_first as usize;
        let end = first
            .saturating_add(scene.node_count as usize)
            .min(ui_nodes.len());
        for node in &ui_nodes[first..end] {
            if node.kind != LevelUiNodeKind::Image {
                continue;
            }
            let Some(asset) = find_asset_of_kind(assets, node.texture_asset, AssetKind::Texture)
            else {
                continue;
            };
            if !asset.bytes.is_empty() {
                continue;
            }
            // The sky panorama is also a streamed (empty-bytes) Texture but is
            // gameplay-scoped: it is loaded by `load_streamed_sky_from_cd` into
            // a larger staging buffer, never through this small per-image one.
            if scene_sky_texture_kind(rooms, asset.id).is_some() {
                continue;
            }
            // Skip if already uploaded (idempotent re-entry).
            if self.find_room_texture_vram_slot(asset.id).is_some() {
                self.track_ui_image_slot(asset.id);
                continue;
            }

            let Some((cache_slot, cache_entry)) = cache.find_entry(asset.id) else {
                all_ready = false;
                continue;
            };
            let Some(bytes) = cache.image_bytes(cache_slot, cache_entry.bytes) else {
                all_ready = false;
                continue;
            };
            if self
                .ensure_ui_texture_uploaded(layout, asset.id, bytes, &resolve)
                .is_none()
            {
                // Drain in case a job was queued but not yet completed, then
                // retry the lookup before giving up on this image.
                self.drain_ui_upload_queue(layout, &resolve);
            }

            // Make sure this asset's upload has fully drained before render
            // asks the UI texture resolver for its slot.
            self.drain_ui_upload_queue(layout, &resolve);

            if self.find_room_texture_vram_slot(asset.id).is_some() {
                self.track_ui_image_slot(asset.id);
            } else {
                all_ready = false;
            }
        }
        all_ready
    }

    fn track_ui_image_slot(&mut self, asset_id: AssetId) {
        for entry in self.ui_image_slots.iter() {
            if *entry == Some(asset_id) {
                return;
            }
        }
        for entry in self.ui_image_slots.iter_mut() {
            if entry.is_none() {
                *entry = Some(asset_id);
                return;
            }
        }
    }

    /// Free every active-scene UI image slot. Streamed and baked builds use the
    /// same ownership table, so both return menu pages at gameplay entry.
    pub fn release_ui_images(&mut self) {
        for i in 0..MAX_UI_IMAGE_SLOTS {
            if let Some(asset_id) = self.ui_image_slots[i].take() {
                self.free_room_texture_vram_slot(asset_id);
            }
        }
    }

    /// The ownership ledger: the fixed regions plus any loans in force.
    pub fn map(&self) -> &VramMap<MAP_OWNERS> {
        &self.map
    }

    /// Lend `rect` to a scene state (a cutscene panorama, an FMV buffer, a menu
    /// backdrop) that needs VRAM the allocator does not hand out. Any region in
    /// the ledger that overlaps it is marked displaced; `end_borrow` puts it
    /// back. `owner` must be at or above [`OWNER_FIRST_LOAN`].
    pub fn borrow_region(
        &mut self,
        owner: Owner,
        rect: VramRect,
        policy: Policy,
    ) -> Result<(), ClaimError> {
        let result = self.map.borrow(owner, rect, policy);
        self.publish_ownership_violations();
        result
    }

    /// End a loan from [`Self::borrow_region`] and restore what it displaced.
    pub fn end_borrow(&mut self, owner: Owner) {
        self.map.end_borrow(owner);
        self.publish_ownership_violations();
    }

    /// Register the callback that re-uploads `owner`'s region after a loan.
    pub fn set_region_restore(&mut self, owner: Owner, restore: RestoreFn<MAP_OWNERS>) {
        self.map.set_restore(owner, restore);
    }

    fn publish_ownership_violations(&self) {
        if self.map.violations() != 0 {
            telemetry::counter(
                telemetry::counter::VRAM_OWNERSHIP_VIOLATIONS,
                u32::from(self.map.violations()),
            );
        }
    }
}

fn room_texture_window_size(layout: VramLayout, size: u16) -> Option<u8> {
    if size < 8
        || size > layout.room_tile_texels
        || !size.is_power_of_two()
        || !size.is_multiple_of(8)
    {
        return None;
    }
    u8::try_from(size).ok()
}

/// Stamp the 0x8000 (semi-transparency-disable) bit on every
/// non-zero CLUT entry so opaque textures don't accidentally
/// trigger STP-bit blending.
pub(crate) fn upload_clut(rect: VramRect, bytes: &[u8]) {
    upload_clut_with_mode(rect, bytes, false);
}

/// Upload a CLUT for room/world materials. Imported room textures
/// are opaque until the material system grows an explicit alpha
/// control, so palette entry 0 must not punch holes in geometry.
pub(crate) fn upload_opaque_clut(rect: VramRect, bytes: &[u8]) {
    upload_clut_with_mode(rect, bytes, true);
}

/// Upload a CLUT for indexed model atlases. New alpha-aware atlases can
/// reserve palette index 0 for transparent gutter texels; legacy
/// atlases keep their old fully-opaque behaviour.
pub(crate) fn upload_model_clut(rect: VramRect, bytes: &[u8], transparent_index_zero: bool) {
    let mut marked = [0u8; 512];
    if bytes.len() > marked.len() || !bytes.len().is_multiple_of(2) {
        return;
    }

    let mut i = 0;
    while i < bytes.len() {
        let raw = u16::from_le_bytes([bytes[i], bytes[i + 1]]);
        let index = i / 2;
        let pair = model_clut_entry_for_upload(index, raw, transparent_index_zero).to_le_bytes();
        marked[i] = pair[0];
        marked[i + 1] = pair[1];
        i += 2;
    }

    upload_bytes(rect, &marked[..bytes.len()]);
}

/// CLUT entry stamping rule for indexed model atlases (see [`upload_model_clut`]).
pub const fn model_clut_entry_for_upload(
    index: usize,
    raw: u16,
    transparent_index_zero: bool,
) -> u16 {
    if transparent_index_zero && index == 0 && raw == 0 {
        0
    } else {
        raw | 0x8000
    }
}

fn upload_clut_with_mode(rect: VramRect, bytes: &[u8], force_zero_opaque: bool) {
    let mut marked = [0u8; 512];
    if bytes.len() > marked.len() || !bytes.len().is_multiple_of(2) {
        return;
    }

    let mut i = 0;
    while i < bytes.len() {
        let raw = u16::from_le_bytes([bytes[i], bytes[i + 1]]);
        let stamped = if raw == 0 && !force_zero_opaque {
            0
        } else {
            raw | 0x8000
        };
        let pair = stamped.to_le_bytes();
        marked[i] = pair[0];
        marked[i + 1] = pair[1];
        i += 2;
    }

    upload_bytes(rect, &marked[..bytes.len()]);
}

#[cfg(test)]
mod tests {
    use super::*;
    const ARENA_FONTS: &[&BitmapFont] = &[
        &psx_font::fonts::ZEN_DOTS_DISPLAY,
        &psx_font::fonts::ZEN_DOTS,
        &psx_font::fonts::KENNEY_FUTURE_NARROW,
        &psx_font::fonts::KENNEY_PIXEL,
        &psx_font::fonts::KENNEY_FUTURE,
        &psx_font::fonts::BASIC,
    ];

    const ARENA_LAYOUT: VramLayout = VramLayout {
        framebuffer: VramRect::new(0, 0, 320, 480),
        room_tpage_base_x: 640,
        shared_tpage: TexturePage::new(640, 0, TextureDepth::Bit4),
        room_tpage_stride_hw: 64,
        room_tile_texels: 256,
        model_tpage: TexturePage::new(384, 256, TextureDepth::Bit4),
        model_tpage_max_halfwords: 64,
        clut_band: VramRect::new(0, 480, 320, 32),
    };

    type TestVram = VramRuntime<1, 1, 6, 32>;

    /// The CLUT band beside the framebuffer is disjoint from every page the
    /// allocator can place, and every CLUT the runtime can allocate lies inside
    /// it (the sky and font CLUTs included).
    #[test]
    fn clut_band_is_disjoint_from_framebuffer_and_pages() {
        assert!(psx_vram::vram_layout_is_disjoint(&[
            ARENA_LAYOUT.framebuffer,
            ARENA_LAYOUT.clut_band,
            VramRect::new(320, 0, 704, 256),
            VramRect::new(320, 256, 704, 256),
        ]));
        let vram = TestVram::new(ARENA_LAYOUT);
        assert_eq!(vram.allocator.clut_bounds(), ARENA_LAYOUT.clut_band);
        assert!(vram.allocator.clut_band_is_reserved());
    }

    #[test]
    fn indoor_cards_reserve_six_pages_once_and_release_on_exit() {
        let mut vram = TestVram::new(ARENA_LAYOUT);
        vram.reserve_static_vram_regions(ARENA_LAYOUT);
        let a = vram.reserve_card_atlas().unwrap();
        assert_eq!(vram.reserve_card_atlas(), Some(a));
        let b = vram.reserve_panel_atlas().unwrap();
        let ((x, y), _) = a;
        let ((u, v), _) = b;
        assert!(y != v || x + 384 <= u || u + 256 <= x);
        vram.release_gameplay_vram();
        assert!(vram.card_pages.is_none());
        assert_eq!(vram.reserve_card_atlas(), Some(a));
    }

    /// New slots come from the bottom of the table, or from the top while the
    /// loading screen asks for that, and the release on gameplay exit puts the
    /// order back.
    #[test]
    fn slots_come_from_the_bottom_unless_asked_for_the_top() {
        let mut vram = VramRuntime::<1, 4, 6, 32>::new(ARENA_LAYOUT);
        assert_eq!(vram.next_vram_slot(), Some(0));
        vram.set_slots_from_top(true);
        assert_eq!(vram.next_vram_slot(), Some(3));
        vram.release_gameplay_vram();
        assert_eq!(vram.next_vram_slot(), Some(0));
    }

    /// A scene state can borrow space over a fixed region, and the ledger puts
    /// the lender back when the loan ends.
    #[test]
    fn loans_displace_and_restore_the_fixed_regions() {
        const FMV: Owner = OWNER_FIRST_LOAN;
        let mut vram = TestVram::new(ARENA_LAYOUT);
        vram.reserve_static_vram_regions(ARENA_LAYOUT);
        assert_eq!(
            vram.map().rect_of(OWNER_FRAMEBUFFER),
            Some(ARENA_LAYOUT.framebuffer)
        );
        assert_eq!(
            vram.map().rect_of(OWNER_CLUT_BAND),
            Some(ARENA_LAYOUT.clut_band)
        );
        vram.borrow_region(FMV, VramRect::new(0, 0, 320, 240), Policy::Level)
            .expect("a loan may overlap");
        assert!(vram.map().is_displaced(OWNER_FRAMEBUFFER));
        assert!(!vram.map().is_displaced(OWNER_CLUT_BAND));
        vram.end_borrow(FMV);
        assert!(!vram.map().is_displaced(OWNER_FRAMEBUFFER));
        assert_eq!(vram.map().violations(), 0);
    }

    #[test]
    fn arena_static_layout_does_not_pin_unused_room_capacity() {
        let metrics = font_pack_metrics(ARENA_FONTS).unwrap();
        assert_eq!(metrics.pages, 2);

        let mut vram = TestVram::new(ARENA_LAYOUT);
        vram.reserve_static_vram_regions(ARENA_LAYOUT);
        assert!(
            vram.allocator
                .alloc_page_run(6, TextureDepth::Bit4, 0)
                .is_some(),
            "unused six-page room capacity must remain available"
        );

        let mut vram = TestVram::new(ARENA_LAYOUT);
        vram.reserve_static_vram_regions(ARENA_LAYOUT);
        assert!(
            vram.allocator
                .alloc_page_run(metrics.pages, TextureDepth::Bit4, 0)
                .is_some(),
            "the packed request must fit the five-page free band"
        );
    }

    #[test]
    fn acquire_reports_failure_and_never_leaves_a_partial_font_set() {
        let mut vram = TestVram::new(ARENA_LAYOUT);
        let mut scratch = FontPackScratch::<1>::new();
        let mut ui_fonts = [None; 6];

        let ready =
            vram.acquire_shared_ui_fonts(ARENA_LAYOUT, &mut scratch, ARENA_FONTS, &mut ui_fonts);
        assert!(!ready, "a too-small staging arena must be reported");
        assert!(ui_fonts.iter().all(Option::is_none));
        assert!(ui_fonts[0].is_none());
    }

    #[test]
    fn cortex_shared_enemy_atlas_plan_leaves_twelve_texture_pages_free() {
        let mut vram = TestVram::new(ARENA_LAYOUT);
        vram.reserve_static_vram_regions(ARENA_LAYOUT);

        let hud = font_pack_metrics(&[&psx_font::fonts::SPLEEN_5X8_ITALIC]).unwrap();
        assert_eq!(hud.pages, 1);
        assert!(hud.upload_rows <= 128, "effects fit below the HUD font");

        // Gameplay HUD/effects, one lazy world-material page, the shared
        // 256-square Sword/Mantis/Tank atlas, one small-model page for Aletha,
        // and six full cube faces.
        vram.allocator
            .alloc_page_run(1, TextureDepth::Bit4, 0)
            .expect("HUD page");
        vram.allocator.alloc_window(64, 64).expect("room page");
        vram.allocator
            .alloc_page_run(1, TextureDepth::Bit4, 256)
            .expect("shared 256-square enemy atlas");
        vram.allocator
            .alloc_page_run(1, TextureDepth::Bit4, 256)
            .expect("small-model page");
        vram.allocator
            .alloc_page_run(6, TextureDepth::Bit4, 256)
            .expect("six cube faces");

        let mut free_pages = 0;
        for row in [0, 256] {
            while vram
                .allocator
                .alloc_page_run(1, TextureDepth::Bit4, row)
                .is_some()
            {
                free_pages += 1;
            }
        }
        // Twelve: the draw-done block sits in the CLUT band, so the page at the bottom right
        // corner of the model row stays usable (it was skipped when the block was in the corner).
        assert_eq!(free_pages, 12, "384 KiB of page capacity remains");
    }
}
