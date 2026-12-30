//! The chunks and block states an explosion reads, cached for its rays and exposure checks.

use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering::Relaxed},
};

use pumpkin_data::{Block, BlockState, BlockStateId};
use pumpkin_util::math::{position::BlockPos, vector2::Vector2, vector3::Vector3};
use pumpkin_world::chunk::ChunkData;
use pumpkin_world::world::BlockAccessor;

use crate::world::World;

/// A loaded chunk cached for an explosion, together with its snapshot non-air section bitmask.
struct CachedExplosionChunk {
    chunk: Arc<ChunkData>,
    /// `(min_y, section_count, non_air_mask)` when `section_count <= 64`.
    non_air_mask: Option<(i32, usize, u64)>,
}

/// The loaded chunks around an explosion, looked up once. Its rays and exposure checks read
/// blocks through them instead of finding the chunk in the level for every block.
pub(super) struct ExplosionChunks<'w> {
    world: &'w World,
    min_x: i32,
    min_z: i32,
    width: i32,
    depth: i32,
    chunks: Vec<Option<CachedExplosionChunk>>,
    cache: Option<BlockCache>,
}

/// Block states read during one pass, in a cube around the explosion. Each cell holds the
/// pass stamp in its high half and the state in its low half: a cell from an earlier pass is
/// stale, so starting a pass forgets everything without clearing the cube. A pass is a stretch
/// in which nothing can change a block: the ray march, or one entity's exposure.
struct BlockCache {
    origin: [i32; 3],
    side: i32,
    cells: Vec<AtomicU32>,
    stamp: AtomicU32,
}

use std::cell::RefCell;

thread_local! {
    static REUSED_BLOCK_CACHE: RefCell<Option<BlockCache>> = const { RefCell::new(None) };
}

impl BlockCache {
    /// Cubes past this side read the chunks directly, rather than allocate a large cube.
    const MAX_SIDE: i32 = 64;

    fn take_or_new(center: Vector3<f64>, radius: f64) -> Option<Self> {
        let radius = radius.ceil() as i32;
        let side = 2 * radius + 1;
        if side > Self::MAX_SIDE {
            return None;
        }
        let at = |v: f64| v.floor() as i32 - radius;
        let origin = [at(center.x), at(center.y), at(center.z)];
        let needed = (side * side * side) as usize;
        if let Some(mut cached) =
            REUSED_BLOCK_CACHE.with(|cell| cell.try_borrow_mut().ok().and_then(|mut g| g.take()))
            && cached.cells.len() == needed
        {
            cached.origin = origin;
            cached.side = side;
            cached.next_pass();
            return Some(cached);
        }
        Some(Self {
            origin,
            side,
            cells: (0..needed).map(|_| AtomicU32::new(0)).collect(),
            stamp: AtomicU32::new(1),
        })
    }

    fn cell(&self, position: &BlockPos) -> Option<&AtomicU32> {
        let offset = |axis: usize, v: i32| {
            let d = v - self.origin[axis];
            (0..self.side).contains(&d).then_some(d)
        };
        let x = offset(0, position.0.x)?;
        let y = offset(1, position.0.y)?;
        let z = offset(2, position.0.z)?;
        self.cells
            .get(((y * self.side + z) * self.side + x) as usize)
    }

    fn next_pass(&self) {
        let stamp = self.stamp.load(Relaxed) + 1;
        if stamp > u32::from(u16::MAX) {
            for cell in &self.cells {
                cell.store(0, Relaxed);
            }
            self.stamp.store(1, Relaxed);
        } else {
            self.stamp.store(stamp, Relaxed);
        }
    }
}

impl Drop for ExplosionChunks<'_> {
    fn drop(&mut self) {
        if let Some(cache) = self.cache.take() {
            REUSED_BLOCK_CACHE.with(|cell| {
                if let Ok(mut guard) = cell.try_borrow_mut() {
                    *guard = Some(cache);
                }
            });
        }
    }
}

impl<'w> ExplosionChunks<'w> {
    /// The chunks within `radius` blocks of `center`, horizontally.
    pub(super) fn around(world: &'w World, center: Vector3<f64>, radius: f64) -> Self {
        let chunk_of = |v: f64| (v.floor() as i32) >> 4;
        let (min_x, max_x) = (chunk_of(center.x - radius), chunk_of(center.x + radius));
        let (min_z, max_z) = (chunk_of(center.z - radius), chunk_of(center.z + radius));
        let (width, depth) = (max_x - min_x + 1, max_z - min_z + 1);
        let mut chunks = Vec::with_capacity((width * depth).max(0) as usize);
        for z in min_z..=max_z {
            for x in min_x..=max_x {
                let entry = world
                    .level
                    .read_chunk_sync(&Vector2::new(x, z), std::clone::Clone::clone)
                    .map(|chunk| {
                        let non_air_mask = chunk.section.non_air_section_mask();
                        CachedExplosionChunk {
                            chunk,
                            non_air_mask,
                        }
                    });
                chunks.push(entry);
            }
        }
        Self {
            world,
            min_x,
            min_z,
            width,
            depth,
            chunks,
            cache: BlockCache::take_or_new(center, radius),
        }
    }

    /// Starts a pass: blocks may have changed since the previous one, so none of its reads
    /// are reused.
    pub(super) fn next_pass(&self) {
        if let Some(cache) = &self.cache {
            cache.next_pass();
        }
    }

    /// Returns `true` if every 16×16×16 section overlapping `[min_x..=max_x, min_y..=max_y, min_z..=max_z]`
    /// is known to contain only air (no solid blocks, no fluids, no moving pistons).
    /// Returns `false` conservatively if any part of the box extends outside the cached chunks
    /// or has a non-air section.
    #[must_use]
    pub(super) fn is_box_all_air(
        &self,
        min_x: i32,
        min_y: i32,
        min_z: i32,
        max_x: i32,
        max_y: i32,
        max_z: i32,
    ) -> bool {
        if min_x > max_x || min_y > max_y || min_z > max_z {
            return true;
        }
        let world_min_y = self.world.get_bottom_y();
        let world_max_y = self.world.get_top_y();
        if max_y < world_min_y || min_y > world_max_y {
            return true;
        }
        let clamped_min_y = min_y.max(world_min_y);
        let clamped_max_y = max_y.min(world_max_y);

        let c_min_x = (min_x >> 4) - self.min_x;
        let c_max_x = (max_x >> 4) - self.min_x;
        let c_min_z = (min_z >> 4) - self.min_z;
        let c_max_z = (max_z >> 4) - self.min_z;
        if c_min_x < 0 || c_max_x >= self.width || c_min_z < 0 || c_max_z >= self.depth {
            return false;
        }

        for dz in c_min_z..=c_max_z {
            let row = (dz * self.width) as usize;
            for dx in c_min_x..=c_max_x {
                let Some(entry) = &self.chunks[row + dx as usize] else {
                    continue;
                };
                let Some((sec_min_y, sec_count, non_air_mask)) = entry.non_air_mask else {
                    return false;
                };
                if non_air_mask == 0 || sec_count == 0 {
                    continue;
                }
                let sec_top_y = sec_min_y + (sec_count as i32) * 16 - 1;
                if clamped_max_y < sec_min_y || clamped_min_y > sec_top_y {
                    continue;
                }
                let s_min = ((clamped_min_y.max(sec_min_y) - sec_min_y) >> 4) as u32;
                let s_max = ((clamped_max_y.min(sec_top_y) - sec_min_y) >> 4) as u32;
                let width_bits = s_max - s_min + 1;
                let range_mask = if width_bits >= 64 {
                    u64::MAX
                } else {
                    ((1u64 << width_bits) - 1) << s_min
                };
                if (non_air_mask & range_mask) != 0 {
                    return false;
                }
            }
        }
        true
    }

    /// The block state at `position`, air outside the build limit and in unloaded chunks,
    /// like `World::get_block_state_id`.
    pub(super) fn state_id(&self, position: &BlockPos) -> BlockStateId {
        let Some((cache, cell)) = self
            .cache
            .as_ref()
            .and_then(|cache| Some((cache, cache.cell(position)?)))
        else {
            return self.read_state_id(position);
        };
        let stamp = cache.stamp.load(Relaxed);
        let cached = cell.load(Relaxed);
        if cached >> 16 == stamp {
            return BlockStateId::new_or_air(cached as u16);
        }
        let id = self.read_state_id(position);
        cell.store(stamp << 16 | u32::from(id.as_u16()), Relaxed);
        id
    }

    fn read_state_id(&self, position: &BlockPos) -> BlockStateId {
        if !self.world.is_in_build_limit(*position) {
            return Block::AIR.default_state.id;
        }
        let (chunk, relative) = position.chunk_and_chunk_relative_position();
        let (dx, dz) = (chunk.x - self.min_x, chunk.y - self.min_z);
        if !(0..self.width).contains(&dx) || !(0..self.depth).contains(&dz) {
            return self.world.get_block_state_id(position);
        }
        let Some(entry) = &self.chunks[(dz * self.width + dx) as usize] else {
            return Block::AIR.default_state.id;
        };
        if let Some((sec_min_y, sec_count, non_air_mask)) = entry.non_air_mask {
            let rel_y = position.0.y - sec_min_y;
            if rel_y < 0 {
                return Block::AIR.default_state.id;
            }
            let sec_idx = (rel_y >> 4) as usize;
            if sec_idx >= sec_count || (non_air_mask & (1u64 << sec_idx)) == 0 {
                return Block::AIR.default_state.id;
            }
        }
        entry
            .chunk
            .section
            .get_block_absolute_y(relative.x as usize, position.0.y, relative.z as usize)
            .unwrap_or(Block::AIR.default_state.id)
    }
}

impl BlockAccessor for ExplosionChunks<'_> {
    fn get_block(&self, position: &BlockPos) -> &'static Block {
        Block::from_state_id(self.state_id(position))
    }

    fn get_block_state(&self, position: &BlockPos) -> &'static BlockState {
        BlockState::from_id(self.state_id(position))
    }

    fn get_block_state_id(&self, position: &BlockPos) -> BlockStateId {
        self.state_id(position)
    }

    fn get_block_and_state(&self, position: &BlockPos) -> (&'static Block, &'static BlockState) {
        BlockState::from_id_with_block(self.state_id(position))
    }
}
