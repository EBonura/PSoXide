//! Persistent CD-backed gameplay assets.
//!
//! Model meshes, atlases, and animation clips are read into sector-page RAM
//! during the initial loading scene. Their addresses remain stable for the
//! gameplay lifetime, so parsed model and animation views can safely borrow
//! them without baking the source blobs into the executable.

use psx_engine::telemetry;
use psx_level::{asset_flags, LevelAssetRecord, LevelWorldPackEntryRecord};

use crate::cd_stream::{
    CdController, WorldChunkDestination, WorldRoomSlotsReadJob, ROOM_CHUNK_STATUS_OK, SECTOR_BYTES,
};

struct PersistentAssetStorage<const PAGES: usize, const ASSETS: usize> {
    pages: [[u32; SECTOR_BYTES / 4]; PAGES],
    offsets: [u32; ASSETS],
    lengths: [u32; ASSETS],
    /// Identity of the physical byte layout. Any change means live assets
    /// moved, so parsed views holding pointers into the pool must be rebuilt.
    layout_generation: u32,
}

impl<const PAGES: usize, const ASSETS: usize> PersistentAssetStorage<PAGES, ASSETS> {
    const fn new() -> Self {
        Self {
            pages: [[0; SECTOR_BYTES / 4]; PAGES],
            offsets: [0; ASSETS],
            lengths: [0; ASSETS],
            layout_generation: 0,
        }
    }

    const fn capacity_bytes() -> usize {
        PAGES * SECTOR_BYTES
    }

    /// First byte past the highest live allocation, 4-aligned.
    ///
    /// Allocation always appends here and relies on [`Self::compact`] to close
    /// gaps, which keeps the allocator O(ASSETS) with no free list. Assets are
    /// placed once per residency change, not per frame, so a linear bump plus
    /// an occasional compaction is the cheap answer.
    // Reachable only from the tests today; kept beside `compact`, whose
    // bump-allocation story it documents.
    #[allow(dead_code)]
    fn allocation_end(&self) -> usize {
        let mut end = 0usize;
        let mut slot = 0usize;
        while slot < ASSETS {
            if self.lengths[slot] != 0 {
                let slot_end = (self.offsets[slot] as usize)
                    .saturating_add(self.lengths[slot] as usize)
                    .next_multiple_of(4);
                if slot_end > end {
                    end = slot_end;
                }
            }
            slot += 1;
        }
        end
    }

    #[cfg(test)]
    fn resident(&self, slot: usize) -> bool {
        slot < ASSETS && self.lengths[slot] != 0
    }

    #[cfg(test)]
    /// Drop `slot`'s allocation. Its bytes stay in place until the next
    /// compaction reclaims them.
    fn release_slot(&mut self, slot: usize) {
        if slot >= ASSETS || self.lengths[slot] == 0 {
            return;
        }
        self.lengths[slot] = 0;
        self.offsets[slot] = 0;
    }

    /// Total live bytes, 4-aligned per asset, ignoring gaps.
    fn live_bytes(&self) -> usize {
        let mut total = 0usize;
        let mut slot = 0usize;
        while slot < ASSETS {
            if self.lengths[slot] != 0 {
                total = total.saturating_add((self.lengths[slot] as usize).next_multiple_of(4));
            }
            slot += 1;
        }
        total
    }

    /// Pack every live allocation toward byte zero in slot order, closing the
    /// gaps that releases left behind.
    ///
    /// This MOVES live bytes, so it bumps `layout_generation`. Allocation
    /// deliberately does NOT call it: `RuntimeModelAsset` holds a
    /// `Model<'static>` borrowed from the pool, and relocating under it would
    /// dangle. Reserved for a boundary where no parsed view is live, such as a
    /// level change, and the caller must rebuild views on a generation change.
    // Deliberately uncalled in the runtime -- see the doc above: it is
    // reserved for a level-change boundary where no parsed view is live.
    #[allow(dead_code)]
    fn compact(&mut self) -> bool {
        let base = self.pages.as_mut_ptr().cast::<u8>();
        let mut cursor = 0usize;
        let mut moved = false;
        let mut slot = 0usize;
        while slot < ASSETS {
            let length = self.lengths[slot] as usize;
            if length != 0 {
                let from = self.offsets[slot] as usize;
                if from != cursor {
                    // SAFETY: both ranges were validated on allocation and lie
                    // inside `pages`; `cursor <= from` always, because the
                    // cursor only ever trails the slot order it is packing.
                    unsafe { core::ptr::copy(base.add(from), base.add(cursor), length) };
                    self.offsets[slot] = cursor as u32;
                    moved = true;
                }
                cursor = cursor.saturating_add(length).next_multiple_of(4);
            }
            slot += 1;
        }
        if moved {
            self.layout_generation = self.layout_generation.wrapping_add(1).max(1);
        }
        moved
    }

    /// Lowest offset at which `byte_count` fits between live allocations.
    ///
    /// First fit, and deliberately never relocates anything: `RuntimeModelAsset`
    /// holds a `Model<'static>` borrowed from this pool, so moving live bytes
    /// would dangle it. Fragmentation is the accepted cost, and
    /// [`Self::prepare_slot`] reports the failure rather than papering over it.
    fn find_gap(&self, byte_count: usize) -> Option<usize> {
        let mut cursor = 0usize;
        loop {
            // Lowest live allocation starting at or after the cursor.
            let mut next_start = Self::capacity_bytes();
            let mut next_end = Self::capacity_bytes();
            let mut slot = 0usize;
            while slot < ASSETS {
                if self.lengths[slot] != 0 {
                    let start = self.offsets[slot] as usize;
                    if start >= cursor && start < next_start {
                        next_start = start;
                        next_end = start
                            .saturating_add(self.lengths[slot] as usize)
                            .next_multiple_of(4);
                    }
                }
                slot += 1;
            }
            if next_start.saturating_sub(cursor) >= byte_count {
                return Some(cursor);
            }
            if next_end >= Self::capacity_bytes() {
                return None;
            }
            cursor = next_end;
        }
    }

    fn prepare_slot(&mut self, slot: usize, byte_count: usize) -> bool {
        if slot >= ASSETS || byte_count == 0 || self.lengths[slot] != 0 {
            return false;
        }
        let Some(offset) = self.find_gap(byte_count) else {
            return false;
        };
        self.offsets[slot] = offset as u32;
        self.lengths[slot] = byte_count as u32;
        true
    }

    fn bytes_for(&self, slot: usize, byte_count: usize) -> Option<&[u8]> {
        if slot >= ASSETS || self.lengths[slot] as usize != byte_count || byte_count == 0 {
            return None;
        }
        let base = self.pages.as_ptr().cast::<u8>();
        // SAFETY: `prepare_slot` validated this stable range inside `pages`.
        Some(unsafe {
            core::slice::from_raw_parts(base.add(self.offsets[slot] as usize), byte_count)
        })
    }
}

impl<const PAGES: usize, const ASSETS: usize> WorldChunkDestination
    for PersistentAssetStorage<PAGES, ASSETS>
{
    fn slot_capacity_bytes(&self, slot: usize) -> usize {
        self.lengths.get(slot).copied().unwrap_or(0) as usize
    }

    fn write_chunk_bytes(&mut self, slot: usize, offset: usize, bytes: &[u8]) -> bool {
        let capacity = self.slot_capacity_bytes(slot);
        let Some(end) = offset.checked_add(bytes.len()) else {
            return false;
        };
        if end > capacity {
            return false;
        }
        let base = self.pages.as_mut_ptr().cast::<u8>();
        let destination = self.offsets[slot] as usize + offset;
        // SAFETY: the prepared slot and checked subrange lie inside `pages`;
        // the controller's sector buffer cannot overlap this asset arena.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), base.add(destination), bytes.len())
        };
        true
    }
}

/// Failure reason: the asset's cooked record is unusable (slot id out of
/// range, or a zero byte count). A cook problem, not a disc problem.
pub const ASSET_FAIL_BAD_RECORD: u32 = 100;

/// Failure reason: the pool had no gap large enough. Either the cooked budget
/// is too small for the neighbourhood, or first-fit fragmented past serving it.
pub const ASSET_FAIL_NO_SPACE: u32 = 101;

/// Failure reason: the read reported no error but delivered fewer bytes than
/// the TOC promised, or the payload did not checksum.
pub const ASSET_FAIL_SHORT_READ: u32 = 102;

/// Reported in place of an asset id when a failure cannot be pinned to one.
pub const ASSET_ID_UNKNOWN: u16 = u16::MAX;

/// Loading state for all persistent gameplay assets in one asset pack.
pub struct PersistentAssetStreamer<const PAGES: usize, const ASSETS: usize> {
    storage: PersistentAssetStorage<PAGES, ASSETS>,
    job: WorldRoomSlotsReadJob<ASSETS>,
    ids: [u16; ASSETS],
    capacities: [usize; ASSETS],
    asset_count: usize,
    /// The [`asset_flags`] bit of the group the pages hold: the persistent assets, or the
    /// textures read before them to be uploaded ([`Self::begin_group`]). 0 before a group begins.
    group: u16,
    started: bool,
    ready: bool,
    failed: bool,
    /// Asset id of the first failure, [`ASSET_ID_UNKNOWN`] if unattributed.
    failed_asset: u16,
    /// Chunk status or `ASSET_FAIL_*` reason behind that first failure.
    failed_reason: u32,
}

impl<const PAGES: usize, const ASSETS: usize> PersistentAssetStreamer<PAGES, ASSETS> {
    /// All-zero link-time image for a `.bss` runtime arena.
    pub const fn zeroed() -> Self {
        Self {
            storage: PersistentAssetStorage::new(),
            job: WorldRoomSlotsReadJob::zeroed(),
            ids: [0; ASSETS],
            capacities: [0; ASSETS],
            asset_count: 0,
            group: 0,
            started: false,
            ready: false,
            failed: false,
            // Deliberately 0 rather than ASSET_ID_UNKNOWN, unlike `new` and
            // `reset` below. The guest embeds one of these inside a ~800 KB
            // arena static whose whole point is to be all-zero bytes so it
            // lands in `.bss`; a single 0xFFFF here moved the entire static
            // into `.data`, storing 800 KB of zeros in the flat PSX-EXE and
            // copying them off CD at boot. Nothing reads this field in the
            // zeroed state: `fail` is the only writer of `failed` and it sets
            // this in the same breath, so an unattributed failure is still
            // reported as ASSET_ID_UNKNOWN.
            failed_asset: 0,
            failed_reason: 0,
        }
    }

    /// Initialized idle streamer.
    pub const fn new() -> Self {
        Self {
            storage: PersistentAssetStorage::new(),
            job: WorldRoomSlotsReadJob::new(),
            ids: [0; ASSETS],
            capacities: [0; ASSETS],
            asset_count: 0,
            group: 0,
            started: false,
            ready: false,
            failed: false,
            failed_asset: ASSET_ID_UNKNOWN,
            failed_reason: 0,
        }
    }

    /// Return the arena to its empty scene-entry state without copying or
    /// clearing the (potentially hundreds of KiB) page storage.
    ///
    /// Parsed model/animation views must be dropped before this is called.
    /// The old payload bytes may remain in `pages`: clearing the allocation
    /// metadata makes them unreachable, and the next grouped load overwrites
    /// every range it publishes. This is the cheap handoff used when front-end
    /// UI images and gameplay assets share one scene-lifetime RAM overlay.
    pub fn reset_for_scene_load(&mut self) {
        let mut slot = 0usize;
        while slot < ASSETS {
            self.storage.offsets[slot] = 0;
            self.storage.lengths[slot] = 0;
            slot += 1;
        }
        self.storage.layout_generation = self.storage.layout_generation.wrapping_add(1).max(1);
        self.job = WorldRoomSlotsReadJob::new();
        self.asset_count = 0;
        self.group = 0;
        self.started = false;
        self.ready = false;
        self.failed = false;
        self.failed_asset = ASSET_ID_UNKNOWN;
        self.failed_reason = 0;
    }

    /// Reserve stable sector runs and arm one grouped pack read of the persistent assets.
    pub fn begin(
        &mut self,
        pack_lba: u32,
        toc: &[LevelWorldPackEntryRecord],
        assets: &[LevelAssetRecord],
    ) {
        self.begin_group(
            pack_lba,
            toc,
            assets,
            asset_flags::STREAMED_GAMEPLAY_PERSISTENT,
        );
    }

    /// [`Self::begin`] for the assets whose flags carry `group`: the persistent assets
    /// ([`asset_flags::STREAMED_GAMEPLAY_PERSISTENT`]), or the textures the loading screen
    /// reads first and uploads ([`asset_flags::STREAMED_GAMEPLAY_UPLOAD`]). The two groups
    /// take turns in the same pages: once the uploads are done, [`Self::reset_for_scene_load`]
    /// frees the pages and the persistent group begins, so the arena is as large as the larger
    /// group rather than both.
    pub fn begin_group(
        &mut self,
        pack_lba: u32,
        toc: &[LevelWorldPackEntryRecord],
        assets: &[LevelAssetRecord],
        group: u16,
    ) {
        if self.started || self.ready {
            return;
        }
        self.group = group;
        // `begin` is a one-shot transition from the zeroed/new idle state.
        // Replacing the complete streamer here materialised its sector-page
        // storage as a ~290 KiB stack temporary on MIPS, even on later calls
        // that returned through the guard above. Besides wasting cycles, that
        // left normal builds with only a few KiB between the live stack and
        // `.bss`. The fields below and `job.start` initialise every piece of
        // live metadata without ever copying the page arena itself.

        let mut count = 0usize;
        for asset in assets {
            if asset.flags & group == 0 {
                continue;
            }
            // Slots are the group's own order, so the tables are as long as the larger group,
            // not the level's whole asset list.
            let slot = count;
            let byte_count = asset.ram_bytes as usize;
            if count >= ASSETS || byte_count == 0 {
                self.started = true;
                self.fail(asset.id.0, ASSET_FAIL_BAD_RECORD);
                return;
            }
            if !self.storage.prepare_slot(slot, byte_count) {
                self.started = true;
                self.fail(asset.id.0, ASSET_FAIL_NO_SPACE);
                return;
            }
            self.ids[count] = asset.id.0;
            self.capacities[count] = byte_count;
            count += 1;
        }

        self.asset_count = count;
        self.started = true;
        if count == 0 {
            self.ready = true;
            return;
        }
        self.job.start(
            pack_lba,
            toc,
            &self.ids[..count],
            // Each asset's slot is its place in the group.
            &core::array::from_fn::<usize, ASSETS, _>(|index| index)[..count],
            &self.capacities[..count],
        );
        self.finish_if_done();
    }

    /// Identity of the pool's byte layout; changes when compaction moved live
    /// assets, so anything holding decoded pointers must rebuild.
    pub const fn layout_generation(&self) -> u32 {
        self.storage.layout_generation
    }

    /// Live persistent asset bytes, for residency telemetry.
    pub fn resident_bytes(&self) -> usize {
        self.storage.live_bytes()
    }

    /// Advance the grouped CD read by at most `max_sectors` sectors.
    pub fn pump(&mut self, cd: &mut CdController, max_sectors: usize) -> bool {
        if !self.started || self.ready || self.failed {
            return false;
        }
        // The session-lifetime asset read happens behind a loading screen, so
        // there is nothing to stay responsive for and every reason to keep the
        // staging ring drained at the drive's rate: a ring that runs dry stops
        // the drive and costs the next window a seek.
        self.job.set_wait_for_sectors(true);
        self.job.poll_into(cd, &mut self.storage, max_sectors);
        self.finish_if_done()
    }

    /// Latch the failure and report it exactly once.
    ///
    /// `failed` is sticky and makes `pump` return early forever, so without
    /// this the only symptom is a loading screen that never advances. Every
    /// path that gives up routes through here, and each names the asset and the
    /// reason: a bare failure count leaves the whole streamed asset set as the
    /// search space.
    fn fail(&mut self, asset: u16, reason: u32) {
        if self.failed {
            return;
        }
        self.failed = true;
        self.failed_asset = asset;
        self.failed_reason = reason;
        telemetry::counter(telemetry::counter::PERSISTENT_ASSET_LOAD_FAILURES, 1);
        telemetry::counter(telemetry::counter::PERSISTENT_ASSET_FAILED_ID, asset as u32);
        telemetry::counter(telemetry::counter::PERSISTENT_ASSET_FAILED_REASON, reason);
    }

    /// Asset id behind the first failure, [`ASSET_ID_UNKNOWN`] if unattributed.
    pub const fn failed_asset(&self) -> u16 {
        self.failed_asset
    }

    /// Chunk status or `ASSET_FAIL_*` reason behind the first failure.
    pub const fn failed_reason(&self) -> u32 {
        self.failed_reason
    }

    fn finish_if_done(&mut self) -> bool {
        if !self.job.is_done() {
            return false;
        }
        let completed = self.job.completed_entries();
        let statuses = self.job.statuses();
        let mut index = 0usize;
        while index < self.asset_count {
            if statuses[index] != ROOM_CHUNK_STATUS_OK || !completed[index] {
                // A completed-but-unverified entry has an OK status, so report
                // the read timeout that a short delivery amounts to.
                let reason = if statuses[index] != ROOM_CHUNK_STATUS_OK {
                    statuses[index]
                } else {
                    ASSET_FAIL_SHORT_READ
                };
                self.fail(self.ids[index], reason);
                return false;
            }
            index += 1;
        }
        self.ready = true;
        true
    }

    /// Whether all persistent assets have been checksum-verified in RAM.
    pub const fn ready(&self) -> bool {
        self.ready
    }

    /// Whether the load failed or the generated memory budget was invalid.
    pub const fn failed(&self) -> bool {
        self.failed
    }

    /// Loading completion in Q0.12, suitable for the loading progress bar.
    pub fn progress_q12(&self) -> i32 {
        if self.ready {
            return 4096;
        }
        if !self.started || self.asset_count == 0 {
            return 0;
        }
        // Report bytes delivered, not only checksum-complete assets. A single
        // large model atlas can dominate the complete load; counting assets
        // leaves an authored progress bar motionless until that chunk ends and
        // then makes it jump straight to READY. `byte_counts` advances once per
        // landed CD sector, so this remains honest while giving the loading
        // screen visible progress throughout the read.
        progress_q12_from_bytes(self.job.byte_counts(), &self.capacities, self.asset_count)
    }

    /// Stable bytes for one asset of the group the arena holds, after that group's load
    /// completes. An asset of the other group (an uploaded texture once the persistent assets
    /// have its pages) has none.
    pub fn bytes_for(&self, asset: &LevelAssetRecord) -> Option<&[u8]> {
        if !self.ready || asset.flags & self.group == 0 {
            return None;
        }
        // Load-time lookups only (models, materials, uploads): a scan of the group's ids.
        let index = self.ids[..self.asset_count]
            .iter()
            .position(|&id| id == asset.id.0)?;
        self.storage.bytes_for(index, asset.ram_bytes as usize)
    }
}

fn progress_q12_from_bytes(loaded: &[usize], capacities: &[usize], count: usize) -> i32 {
    let count = count.min(loaded.len()).min(capacities.len());
    let mut loaded_bytes = 0usize;
    let mut total_bytes = 0usize;
    let mut index = 0usize;
    while index < count {
        let capacity = capacities[index];
        loaded_bytes = loaded_bytes.saturating_add(loaded[index].min(capacity));
        total_bytes = total_bytes.saturating_add(capacity);
        index += 1;
    }
    if total_bytes == 0 {
        return 0;
    }
    loaded_bytes
        .saturating_mul(4096)
        .checked_div(total_bytes)
        .unwrap_or(0)
        .min(4096) as i32
}

impl<const PAGES: usize, const ASSETS: usize> Default for PersistentAssetStreamer<PAGES, ASSETS> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use psx_level::{AssetId, AssetKind};

    #[test]
    fn packed_assets_are_word_aligned_stable_and_independent() {
        let mut storage = PersistentAssetStorage::<1, 4>::new();
        assert!(storage.prepare_slot(1, 3));
        assert!(storage.prepare_slot(3, 5));
        assert_eq!(storage.offsets[1], 0);
        assert_eq!(storage.offsets[3], 4);
        assert!(storage.write_chunk_bytes(1, 0, &[1, 2, 3]));
        assert!(storage.write_chunk_bytes(3, 0, &[4, 5, 6, 7, 8]));
        assert_eq!(storage.bytes_for(1, 3), Some(&[1, 2, 3][..]));
        assert_eq!(storage.bytes_for(3, 5), Some(&[4, 5, 6, 7, 8][..]));
        assert!(!storage.write_chunk_bytes(1, 2, &[9, 9]));
    }

    #[test]
    fn scene_reset_drops_allocations_without_clearing_page_storage() {
        let mut streamer = PersistentAssetStreamer::<1, 4>::new();
        assert!(streamer.storage.prepare_slot(1, 4));
        assert!(streamer.storage.write_chunk_bytes(1, 0, &[1, 2, 3, 4]));
        streamer.started = true;
        streamer.ready = true;
        streamer.failed = true;
        streamer.failed_asset = 1;
        streamer.failed_reason = ASSET_FAIL_SHORT_READ;
        let generation = streamer.storage.layout_generation;

        streamer.reset_for_scene_load();

        assert_eq!(streamer.resident_bytes(), 0);
        assert!(!streamer.started);
        assert!(!streamer.ready());
        assert!(!streamer.failed());
        assert_eq!(streamer.failed_asset(), ASSET_ID_UNKNOWN);
        assert_eq!(streamer.failed_reason(), 0);
        assert_ne!(streamer.layout_generation(), generation);
        // Resetting metadata is enough; avoiding a page-sized clear is what
        // keeps this transition off the tiny MIPS stack.
        assert_eq!(streamer.storage.pages[0][0].to_le_bytes(), [1, 2, 3, 4]);
    }

    const fn persistent_asset(id: u16, ram_bytes: u32) -> LevelAssetRecord {
        persistent_asset_of(id, ram_bytes, AssetKind::Texture)
    }

    const fn persistent_asset_of(id: u16, ram_bytes: u32, kind: AssetKind) -> LevelAssetRecord {
        LevelAssetRecord {
            id: AssetId(id),
            kind,
            bytes: &[],
            ram_bytes,
            vram_bytes: 0,
            flags: asset_flags::STREAMED_GAMEPLAY_PERSISTENT,
        }
    }

    /// The property whole-level residency was missing: a freed asset's bytes
    /// must become available again. Crucially the hole is reused IN PLACE, with
    /// no relocation, because `RuntimeModelAsset` holds a `Model<'static>`
    /// borrowed from this pool.
    #[test]
    fn a_released_hole_is_reused_without_moving_live_assets() {
        let mut storage = PersistentAssetStorage::<1, 4>::new();
        let third = SECTOR_BYTES / 4;
        assert!(storage.prepare_slot(0, third));
        assert!(storage.prepare_slot(1, third));
        assert!(storage.prepare_slot(2, third));
        let live_offset = storage.offsets[2];
        assert!(storage.write_chunk_bytes(2, 0, &[7u8; 8]));

        // Free the MIDDLE asset, so reuse requires finding an interior gap
        // rather than just bumping down from the end.
        storage.release_slot(1);
        assert!(!storage.resident(1));

        assert!(
            storage.prepare_slot(3, third),
            "interior hole must be reused"
        );
        assert_eq!(
            storage.offsets[3],
            storage.offsets[0] + third as u32,
            "new asset lands in the freed hole"
        );
        assert_eq!(storage.layout_generation, 0, "nothing may be relocated");
        assert_eq!(storage.offsets[2], live_offset, "live asset did not move");
        assert_eq!(&storage.bytes_for(2, third).expect("live")[..8], &[7u8; 8]);
    }

    #[test]
    fn allocation_fails_rather_than_relocating_when_fragmented() {
        let mut storage = PersistentAssetStorage::<1, 4>::new();
        let quarter = SECTOR_BYTES / 4;
        for slot in 0..4 {
            assert!(storage.prepare_slot(slot, quarter));
        }
        // Free two non-adjacent quarters: half the pool is free, but no single
        // gap is larger than a quarter.
        storage.release_slot(0);
        storage.release_slot(2);
        assert_eq!(storage.live_bytes(), SECTOR_BYTES / 2);

        // A half-pool request cannot be satisfied without moving live bytes,
        // which is forbidden, so it must fail visibly.
        let mut wide = PersistentAssetStorage::<1, 5>::new();
        core::mem::swap(&mut wide.pages, &mut storage.pages);
        wide.offsets[..4].copy_from_slice(&storage.offsets[..4]);
        wide.lengths[..4].copy_from_slice(&storage.lengths[..4]);
        assert!(!wide.prepare_slot(4, SECTOR_BYTES / 2));
        assert_eq!(wide.layout_generation, 0, "no relocation attempted");
        // The quarter-sized holes are still usable.
        assert!(wide.prepare_slot(4, quarter));
    }

    /// `compact` stays available for a boundary where no parsed view is live.
    #[test]
    fn explicit_compaction_closes_gaps_and_flags_the_move() {
        let mut storage = PersistentAssetStorage::<1, 4>::new();
        let quarter = SECTOR_BYTES / 4;
        assert!(storage.prepare_slot(0, quarter));
        assert!(storage.prepare_slot(1, quarter));
        assert!(storage.write_chunk_bytes(1, 0, &[9u8; 8]));
        storage.release_slot(0);

        assert!(storage.compact());
        assert!(storage.layout_generation > 0, "callers must rebuild views");
        assert_eq!(storage.offsets[1], 0, "survivor packed to zero");
        assert_eq!(
            &storage.bytes_for(1, quarter).expect("live")[..8],
            &[9u8; 8]
        );
        // A full-pool allocation now fits where it previously could not.
        assert!(storage.prepare_slot(2, SECTOR_BYTES - quarter));
    }

    #[test]
    fn releasing_every_asset_returns_the_whole_pool() {
        let mut storage = PersistentAssetStorage::<2, 4>::new();
        assert!(storage.prepare_slot(0, SECTOR_BYTES));
        assert!(storage.prepare_slot(1, SECTOR_BYTES));
        storage.release_slot(0);
        storage.release_slot(1);
        assert_eq!(storage.live_bytes(), 0);
        assert_eq!(storage.allocation_end(), 0);
        // A single allocation spanning the entire pool now fits.
        assert!(storage.prepare_slot(2, 2 * SECTOR_BYTES));
    }

    #[test]
    fn packed_asset_budget_rejects_overflow_without_aliasing() {
        let mut storage = PersistentAssetStorage::<1, 2>::new();
        assert!(storage.prepare_slot(0, SECTOR_BYTES - 3));
        assert!(!storage.prepare_slot(1, 4));
        assert_eq!(storage.slot_capacity_bytes(1), 0);
    }

    /// A pack the streamer cannot satisfy must latch `failed`, not sit in a
    /// half-started state that `pump` keeps returning early from with nothing
    /// to show for it.
    #[test]
    fn an_unsatisfiable_pack_fails_instead_of_waiting() {
        // One page of pool, one asset asking for four.
        let mut streamer = PersistentAssetStreamer::<1, 2>::new();
        streamer.begin(0, &[], &[persistent_asset(0, 4 * SECTOR_BYTES as u32)]);
        assert!(
            streamer.failed(),
            "an unallocatable asset must fail at begin"
        );
        assert!(!streamer.ready());
        assert!(
            !streamer.pump(&mut CdController::zeroed(), 8),
            "no progress"
        );
        // Naming the asset is the point: a bare count leaves every streamed
        // asset in the level as the search space.
        assert_eq!(streamer.failed_asset(), 0);
        assert_eq!(streamer.failed_reason(), ASSET_FAIL_NO_SPACE);

        // Asset IDs are not slot indices. Exhaust the group's two slots
        // with three small records, all of which fit the page in bytes.
        let mut bad = PersistentAssetStreamer::<1, 2>::new();
        bad.begin(
            0,
            &[],
            &[
                persistent_asset(4, 64),
                persistent_asset(5, 64),
                persistent_asset(7, 64),
            ],
        );
        assert_eq!(bad.failed_asset(), 7, "first asset beyond group capacity");
        assert_eq!(bad.failed_reason(), ASSET_FAIL_BAD_RECORD);
    }

    #[test]
    fn the_zeroed_image_stores_no_sentinel() {
        // The guest holds one of these inside a ~800 KB arena static that is
        // built entirely from all-zero images so it lands in `.bss`. One
        // non-zero byte anywhere in that tree moves the whole static to
        // `.data`, which stores the zeros in the flat PSX-EXE and copies them
        // off CD at boot. `failed_asset` was 0xFFFF here and cost exactly
        // that, so pin it: the sentinel belongs in `new` and `reset`, which
        // run on the console rather than at link time.
        let zeroed = PersistentAssetStreamer::<1, 2>::zeroed();
        assert_eq!(zeroed.failed_asset(), 0);
        assert_eq!(
            PersistentAssetStreamer::<1, 2>::new().failed_asset(),
            ASSET_ID_UNKNOWN
        );
    }

    #[test]
    fn zeroed_streamer_begins_in_place_and_is_idempotent() {
        let mut streamer = PersistentAssetStreamer::<1, 2>::zeroed();
        streamer.begin(0, &[], &[]);
        assert!(streamer.ready());
        assert!(!streamer.failed());
        assert_eq!(streamer.progress_q12(), 4096);

        // The one-shot guard must leave the completed state untouched.
        streamer.begin(99, &[], &[]);
        assert!(streamer.ready());
        assert!(!streamer.failed());
    }

    /// The uploaded textures and the persistent assets take turns in the same pages: each group
    /// is laid out from byte zero, and only the group the arena holds answers `bytes_for`.
    #[test]
    fn the_upload_group_and_the_persistent_group_share_the_pages() {
        let upload = LevelAssetRecord {
            flags: asset_flags::STREAMED_GAMEPLAY_UPLOAD,
            ..persistent_asset(0, SECTOR_BYTES as u32)
        };
        let kept = persistent_asset_of(1, SECTOR_BYTES as u32, AssetKind::ModelAnimation);
        let assets = [upload, kept];
        let entry = |chunk: u16, sector_offset: u32| LevelWorldPackEntryRecord {
            room: psx_level::RoomIndex(chunk),
            sector_offset,
            sector_count: 1,
            byte_size: SECTOR_BYTES as u32,
            checksum: 0,
        };
        let toc = [entry(0, 0), entry(1, 1)];
        // One page: the two groups fit only because they never hold it together.
        let mut streamer = PersistentAssetStreamer::<1, 2>::new();

        streamer.begin_group(0, &toc, &assets, asset_flags::STREAMED_GAMEPLAY_UPLOAD);
        assert!(!streamer.failed(), "the upload group alone fits the page");
        assert_eq!(streamer.storage.offsets[0], 0);
        assert_eq!(
            streamer.storage.lengths[1], 0,
            "the persistent asset waits its turn"
        );
        streamer.ready = true;
        assert!(streamer.bytes_for(&upload).is_some());
        assert!(streamer.bytes_for(&kept).is_none());

        streamer.reset_for_scene_load();
        streamer.begin(0, &toc, &assets);
        assert!(!streamer.failed(), "the persistent group reuses the page");
        // The second group starts again at local slot zero even though
        // its first record has asset ID one.
        assert_eq!(streamer.ids[0], kept.id.0);
        assert_eq!(streamer.storage.offsets[0], 0);
        assert_eq!(streamer.storage.lengths[0] as usize, SECTOR_BYTES);
        assert_eq!(streamer.storage.lengths[1], 0);
        streamer.ready = true;
        assert!(streamer.bytes_for(&kept).is_some());
        assert!(
            streamer.bytes_for(&upload).is_none(),
            "an uploaded texture has no bytes once the persistent assets own its page"
        );
    }

    #[test]
    fn loading_progress_moves_with_bytes_inside_a_large_asset() {
        let capacities = [8192, 2048];
        assert_eq!(progress_q12_from_bytes(&[0, 0], &capacities, 2), 0);
        assert_eq!(
            progress_q12_from_bytes(&[4096, 0], &capacities, 2),
            1638,
            "half of the dominant asset must visibly advance the bar"
        );
        assert_eq!(progress_q12_from_bytes(&[8192, 2048], &capacities, 2), 4096);
        assert_eq!(
            progress_q12_from_bytes(&[usize::MAX, usize::MAX], &capacities, 2),
            4096,
            "delivered byte counters are clamped to authored capacities"
        );
    }
}
